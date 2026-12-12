use std::{collections::BTreeMap, fs, io::ErrorKind, path::{Path, PathBuf}, time::{SystemTime, UNIX_EPOCH}};
use anyhow::{Context, Result, bail, ensure};
use axum::{Extension, Json, Router, extract::{OriginalUri, State}, http::{HeaderMap, StatusCode, Uri}, response::{IntoResponse, Redirect, Response}, routing::post};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use parking_lot::Mutex;
use reqwest::RequestBuilder;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use st_core::{AppState, SecretKeys as K, StBody, UserContext, UserDirectories, http_client::{apply_header_map, build_additional_headers}, secrets::read_secret, state::{json_error, ok_text}, util::{atomic_write_json_compact, sanitize_filename, trim_v1}};
use url::Url;
use uuid::Uuid;
use crate::tokenizers::js_string;

const SOURCES: &[&str] = &["transformers", "mistral", "openai", "extras", "palm", "togetherai", "nomicai", "cohere", "ollama", "llamacpp", "vllm", "webllm", "koboldcpp", "vertexai", "electronhub", "openrouter", "chutes", "nanogpt", "siliconflow", "workers_ai"];

fn string(b: &Value, k: &str) -> String { b.get(k).map(js_string).unwrap_or_else(|| "undefined".into()) }
fn nonempty<'a>(b: &'a Value,k: &str) -> Option<&'a str> { b[k].as_str().filter(|s| !s.is_empty()) }
fn number(v: &Value) -> Option<f64> { match v {
    Value::Null => Some(0.), Value::Bool(b) => Some(if *b { 1. } else { 0. }),
    Value::String(s) if s.trim().is_empty() => Some(0.), Value::String(s) => s.trim().parse().ok(), _ => v.as_f64(),
} }
fn hash(meta: &Value) -> Value {
    match meta.get("hash") { Some(v) if v.is_number() => v.clone(), Some(v) => json!(number(v)), None => Value::Null }
}

fn scope(s: &AppState, source: &str, b: &Value) -> String {
    let fallback = match source {
        "transformers" => return s.config.get_string("extensions.models.embedding", ""),
        "mistral" => return "mistral-embed".into(), "nomicai" => return "nomic-embed-text-v1.5".into(),
        "electronhub" | "nanogpt" => "text-embedding-3-small", "chutes" => "chutes-qwen-qwen3-embedding-8b",
        "siliconflow" => "Qwen/Qwen3-Embedding-0.6B", "workers_ai" => "@cf/baai/bge-m3", "palm" | "vertexai" => "text-embedding-005",
        "openrouter" if b["model"] == "" => "openai/text-embedding-3-large",
        "openai" | "togetherai" | "vllm" | "ollama" | "webllm" | "koboldcpp" | "cohere" | "openrouter" => return string(b,"model"),
        _ => return String::new(),
    };
    nonempty(b,"model").unwrap_or(fallback).into()
}

struct Provider<'a> { state: &'a AppState, dirs: &'a UserDirectories, source: &'a str, model: &'a str, body: &'a Value }

impl Provider<'_> {
    fn key(&self, name: &str) -> Result<String> { read_secret(self.dirs,name).with_context(|| format!("Missing {} embedding credential", self.source)) }

    fn additional(&self, base: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        apply_header_map(&mut h,&build_additional_headers(&self.state.config,self.dirs,self.source,None,Some(base))); h
    }

    fn compatible(&self, texts: &[&str]) -> Result<RequestBuilder> {
        let model = self.model;
        let (base,key,default) = match self.source {
            "openai" => ("https://api.openai.com/v1".into(), K::OPENAI, "text-embedding-ada-002"),
            "mistral" => ("https://api.mistral.ai/v1".into(), K::MISTRALAI, "mistral-embed"),
            "togetherai" => ("https://api.together.xyz/v1".into(), K::TOGETHERAI, "togethercomputer/m2-bert-80M-32k-retrieval"),
            "electronhub" => ("https://api.electronhub.ai/v1".into(), K::ELECTRONHUB, "text-embedding-3-small"),
            "nanogpt" => ("https://nano-gpt.com/api/v1".into(), K::NANOGPT, "text-embedding-3-small"),
            "openrouter" => ("https://openrouter.ai/api/v1".into(), K::OPENROUTER, "openai/text-embedding-3-large"),
            "chutes" => {
                ensure!(!model.is_empty() && model.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'), "Invalid Chutes deployment name");
                (format!("https://{model}.chutes.ai/v1"), K::CHUTES, "")
            }
            "siliconflow" => ((if self.body["siliconflow_endpoint"] == "cn" { "https://api.siliconflow.cn/v1" } else { "https://api.siliconflow.com/v1" }).into(), K::SILICONFLOW, ""),
            "workers_ai" => {
                let account = self.body["workers_ai_account_id"].as_str().unwrap_or("").trim();
                ensure!(!account.is_empty() && account != "." && account != "..", "Missing Workers AI account ID");
                let mut url = Url::parse("https://api.cloudflare.com/client/v4/accounts")?;
                url.path_segments_mut().unwrap().extend([account,"ai","v1"]);
                (url.to_string(), K::WORKERS_AI, "")
            }
            _ => bail!("Unknown vector source: {}", self.source),
        };
        let mut req = self.state.http_client.post(format!("{base}/embeddings")).bearer_auth(self.key(key)?);
        if self.source == "openrouter" { req = req.header("HTTP-Referer","https://sillytavern.app").header("X-Title","SillyTavern"); }
        let model = if self.source == "chutes" { Value::Null } else { json!(if model.is_empty() { default } else { model }) };
        Ok(req.json(&json!({"input":texts,"model":model})))
    }

    async fn google(&self, texts: &[&str]) -> Result<RequestBuilder> {
        let (s,b,model) = (self.state,self.body,self.model);
        let (method,payload) = if self.source == "palm" {
            ("batchEmbedContents",json!({"requests":texts.iter().map(|text| json!({"model":format!("models/{model}"),"content":{"parts":[{"text":text}]}})).collect::<Vec<_>>()}))
        } else { ("predict",json!({"instances":texts.iter().map(|text| json!({"content":text})).collect::<Vec<_>>()})) };
        let proxy = nonempty(b,"reverse_proxy").map(|v| v.trim_end_matches('/'));
        let req = if b["api"] != "vertexai" {
            let base = proxy.unwrap_or("https://generativelanguage.googleapis.com");
            let version = s.config.get_string("gemini.apiVersion","v1beta");
            let key = if proxy.is_some() { string(b,"proxy_password") } else { self.key(K::MAKERSUITE)? };
            s.http_client.post(format!("{base}/{version}/models/{model}:{method}")).header("x-goog-api-key",key)
        } else if let Some(base) = proxy {
            s.http_client.post(format!("{base}/v1/publishers/google/models/{model}:{method}")).bearer_auth(string(b,"proxy_password"))
        } else {
            let region = match nonempty(b,"vertexai_region").unwrap_or("us-central1") { "all" => "global", r => r };
            ensure!(region.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'), "Invalid Vertex region");
            let host = match region {
                "global" => "aiplatform.googleapis.com".into(), "us" | "eu" => format!("aiplatform.{region}.rep.googleapis.com"),
                _ => format!("{region}-aiplatform.googleapis.com"),
            };
            let url = |project: Option<&str>| {
                let scope = project.map(|p| format!("/projects/{p}/locations/{region}")).unwrap_or_default();
                format!("https://{host}/v1{scope}/publishers/google/models/{model}:{method}")
            };
            match nonempty(b,"vertexai_auth_mode").unwrap_or("express") {
                "express" => s.http_client.post(url(nonempty(b,"vertexai_express_project_id"))).header("x-goog-api-key", self.key(K::VERTEXAI)?),
                "full" => {
                    let sa: Value = serde_json::from_str(&self.key(K::VERTEXAI_SERVICE_ACCOUNT)?)?;
                    let project = nonempty(&sa,"project_id").context("Missing service account project_id")?;
                    s.http_client.post(url(Some(project))).bearer_auth(service_token(s,&sa).await?)
                }
                _ => bail!("Unsupported Vertex auth mode"),
            }
        };
        Ok(req.json(&payload))
    }

    async fn batch(&self, texts: &[&str], query: bool) -> Result<Vec<Vec<f64>>> {
        let (s,b,model) = (self.state,self.body,self.model);
        if matches!(self.source,"webllm" | "koboldcpp") {
            return texts.iter().map(|t| vector(&b["embeddings"][*t])).collect();
        }
        let req = match self.source {
            "cohere" => s.http_client.post("https://api.cohere.ai/v2/embed").bearer_auth(self.key(K::COHERE)?)
                .json(&json!({"texts":texts,"model":model,"embedding_types":["float"],"input_type":if query {"search_query"} else {"search_document"},"truncate":"END"})),
            "nomicai" => s.http_client.post("https://api-atlas.nomic.ai/v1/embedding/text").bearer_auth(self.key(K::NOMICAI)?)
                .json(&json!({"texts":texts,"model":model})),
            "vllm" | "llamacpp" => {
                let base = nonempty(b,"apiUrl").context("Missing apiUrl")?;
                let mut payload = json!({"input":texts});
                if self.source == "vllm" { payload["model"] = json!(model); }
                s.http_client.post(format!("{}/v1/embeddings",trim_v1(base))).headers(self.additional(base)).json(&payload)
            }
            "ollama" => {
                let base = nonempty(b,"apiUrl").context("Missing apiUrl")?;
                let mut url = Url::parse(base)?; url.set_path("/api/embed");
                let mut payload = json!({"input":texts,"model":model,"truncate":true});
                if b["keep"].as_bool().unwrap_or_else(|| nonempty(b,"keep").is_some()) { payload["keep_alive"] = json!(-1); }
                s.http_client.post(url).headers(self.additional(base)).json(&payload)
            }
            "extras" => {
                let mut url = Url::parse(nonempty(b,"extrasUrl").context("Missing extrasUrl")?)?; url.set_path("/api/embeddings/compute");
                let mut req = s.http_client.post(url);
                let key = string(b,"extrasKey"); if !key.is_empty() { req = req.bearer_auth(key); }
                req.json(&json!({"text":if query { json!(texts[0]) } else { json!(texts) }}))
            }
            "palm" | "vertexai" => self.google(texts).await?,
            "transformers" => {
                if let Some(base) = s.config.get_opt_string("extensions.models.serverUrl").filter(|s| !s.is_empty()) {
                    s.http_client.post(format!("{}/v1/embeddings", trim_v1(&base))).json(&json!({"input":texts,"model":model}))
                } else {
                    let owned: Vec<String> = texts.iter().map(|t| (*t).to_owned()).collect();
                    let vecs = crate::onnx_ml::embed_texts(s, &owned).await?;
                    return Ok(vecs.into_iter().map(|row| row.into_iter().map(f64::from).collect()).collect());
                }
            }
            _ => self.compatible(texts)?,
        };
        let data: Value = req.send().await.map_err(reqwest::Error::without_url)?.error_for_status().map_err(reqwest::Error::without_url)?.json().await?;
        let rows: Vec<_> = match self.source {
            "extras" if query => vec![&data["embedding"]],
            "extras" => array(&data["embedding"])?.iter().collect(),
            "cohere" => array(&data["embeddings"]["float"])?.iter().collect(),
            "nomicai" | "ollama" => array(&data["embeddings"])?.iter().collect(),
            "palm" => array(&data["embeddings"])?.iter().map(|v| &v["values"]).collect(),
            "vertexai" => array(&data["predictions"])?.iter().map(|v| &v["embeddings"]["values"]).collect(),
            _ => {
                let mut rows: Vec<_> = array(&data["data"])?.iter().collect();
                rows.sort_by_key(|r| r["index"].as_u64().unwrap_or(0));
                rows.into_iter().map(|v| &v["embedding"]).collect()
            }
        };
        ensure!(rows.len() == texts.len(), "Wrong number of embeddings returned");
        rows.into_iter().map(vector).collect()
    }
}

async fn service_token(s: &AppState, sa: &Value) -> Result<String> {
    let key = nonempty(sa, "private_key").context("Missing service account private key")?;
    let iss = nonempty(sa, "client_email").context("Missing service account client email")?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let aud = "https://oauth2.googleapis.com/token";
    let claims = json!({"iss":iss,"scope":"https://www.googleapis.com/auth/cloud-platform","aud":aud,"iat":now,"exp":now+3600});
    let encoding_key = EncodingKey::from_rsa_pem(key.as_bytes()).context("Invalid RSA private key PEM")?;
    let assertion = jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &encoding_key)
        .context("Vertex RS256 signing failed")?;
    let data: Value = s.http_client.post(aud).form(&[("grant_type","urn:ietf:params:oauth:grant-type:jwt-bearer"),("assertion",&assertion)]).send().await?.error_for_status()?.json().await?;
    Ok(nonempty(&data,"access_token").context("Missing Vertex access token")?.into())
}

fn array(v: &Value) -> Result<&Vec<Value>> { v.as_array().context("Expected embedding array") }
fn vector(v: &Value) -> Result<Vec<f64>> {
    let row = array(v)?; ensure!(!row.is_empty(), "Empty embedding");
    row.iter().map(|x| x.as_f64().filter(|n| n.is_finite()).context("Invalid embedding coordinate")).collect()
}
fn norm(v: &[f64]) -> f64 { v.iter().map(|n| n*n).sum::<f64>().sqrt() }

#[derive(Serialize,Deserialize)]
struct Item { id: String, metadata: Value, vector: Vec<f64>, norm: f64, #[serde(flatten)] extra: Map<String,Value> }
#[derive(Serialize,Deserialize)]
struct LocalIndex {
    version: u32, #[serde(default)] metadata_config: Map<String,Value>, items: Vec<Item>, #[serde(flatten)] extra: Map<String,Value>,
}
impl LocalIndex {
    fn empty() -> Self { Self { version: 1, metadata_config: Map::new(), items: vec![], extra: Map::new() } }
    fn open(path: &Path, retry: bool) -> Result<Self> {
        match fs::read(path) {
            Ok(bytes) => match serde_json::from_slice::<Self>(&bytes) {
                Ok(index) => { ensure!(index.version == 1, "Unsupported Vectra index version"); Ok(index) }
                Err(e) if retry && (e.is_syntax() || e.is_eof()) => {
                    fs::remove_dir_all(path.parent().context("Invalid index path")?)?;
                    Err(anyhow::Error::new(Regenerate))
                }
                Err(e) => Err(e.into()),
            },
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let index = Self::empty(); atomic_write_json_compact(path,&index)?; Ok(index)
            }
            Err(e) => Err(e.into()),
        }
    }
}
#[derive(Debug)]
struct Regenerate;
impl std::fmt::Display for Regenerate { fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("Corrupt Vectra index removed") } }
impl std::error::Error for Regenerate {}

fn component(s: &str) -> Result<String> {
    let s = sanitize_filename(s);
    ensure!(!s.is_empty() && s != "." && s != "..", "Empty or invalid vector path component");
    Ok(s)
}
fn index_path(root: &Path, source: &str, id: &str, model: &str) -> Result<PathBuf> {
    let mut path = root.join(component(source)?).join(component(id)?);
    if !model.is_empty() { path.push(component(model)?); }
    Ok(path.join("index.json"))
}
fn confined(root: &Path, path: &Path) -> Result<()> {
    ensure!(path.starts_with(root), "Index outside user's vector store");
    for p in path.ancestors().take_while(|p| p.starts_with(root)) {
        match fs::symlink_metadata(p) {
            Ok(m) => ensure!(!m.is_symlink(), "Symlink in vector store"),
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

// No network awaits under the storage lock. Each mutation re-reads the latest
// index and atomically replaces it; purges serialize with these transactions.
static STORAGE: Mutex<()> = Mutex::new(());
async fn disk<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(move || { let _guard = STORAGE.lock(); f() }).await?
}

struct Hit { score: f64, id: String, meta: Value }
fn ranked(index: LocalIndex, query: &[f64], query_norm: f64, id: &str, top: usize) -> Result<Vec<Hit>> {
    let mut hits = Vec::with_capacity(index.items.len());
    for item in index.items {
        ensure!(item.vector.len() == query.len(), "Embedding dimension mismatch");
        let dot = query.iter().zip(item.vector).map(|(a,b)| a*b).sum::<f64>();
        let score = dot / (query_norm * item.norm);
        hits.push(Hit { score, id: id.into(), meta: item.metadata });
    }
    sort_hits(&mut hits); hits.truncate(top); Ok(hits)
}
fn sort_hits(h: &mut [Hit]) {
    let key = |n: f64| if n.is_nan() { f64::NEG_INFINITY } else { n };
    h.sort_by(|a,b| key(b.score).total_cmp(&key(a.score)));
}
fn results(mut hits: Vec<Hit>, top: usize, threshold: f64, multi: bool) -> Value {
    if !multi {
        return json!({"hashes":hits.iter().map(|h| hash(&h.meta)).collect::<Vec<_>>(),"metadata":hits.into_iter().filter(|h| h.score>=threshold).map(|h| h.meta).collect::<Vec<_>>()});
    }
    sort_hits(&mut hits);
    #[derive(Serialize,Default)] struct Group { hashes: Vec<Value>, metadata: Vec<Value> }
    let mut groups = BTreeMap::<String,Group>::new();
    for h in hits.into_iter().filter(|h| h.score >= threshold).take(top) {
        let g = groups.entry(h.id).or_default(); g.hashes.push(hash(&h.meta)); g.metadata.push(h.meta);
    }
    json!(groups)
}

async fn run(s: &AppState, dirs: &UserDirectories, op: &str, b: Value, uri: &Uri) -> Result<Response> {
    let root = dirs.vectors.clone();
    let bad = || StatusCode::BAD_REQUEST.into_response();
    let id = nonempty(&b,"collectionId");
    if !matches!(op,"purge-all" | "query-multi") && id.is_none() { return Ok(bad()); }
    if matches!(op,"purge" | "purge-all") {
        let id = if op == "purge" { Some(component(id.unwrap())?) } else { None };
        disk(move || {
            for source in SOURCES {
                let path = root.join(source); let path = if let Some(id) = &id { path.join(id) } else { path };
                confined(&root,&path)?;
                if let Err(e) = fs::remove_dir_all(path) { if e.kind() != ErrorKind::NotFound { return Err(e.into()); } }
            } Ok(())
        }).await?;
        return Ok(ok_text());
    }
    let source = string(&b,"source"); let source = if source.is_empty() { "transformers" } else { source.as_str() };
    let model = scope(s,source,&b);
    let provider = Provider { state:s, dirs, source, model:&model, body:&b };
    let retry = !url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()).any(|(k,v)| k == "regenerated" && !v.is_empty());
    if matches!(op,"query" | "query-multi") {
        let Some(text) = nonempty(&b,"searchText") else { return Ok(bad()) };
        let multi = op == "query-multi";
        let ids = if multi { let Some(ids) = b["collectionIds"].as_array() else { return Ok(bad()) }; ids.iter().map(js_string).collect() }
            else { vec![id.unwrap().into()] };
        let paths = ids.into_iter().map(|id| Ok((index_path(&root,source,&id,&model)?,id))).collect::<Result<Vec<_>>>()?;
        let top = number(&b["topK"]).filter(|n| *n != 0.).unwrap_or(10.) as usize;
        let threshold = number(&b["threshold"]).unwrap_or(0.);
        if !multi {
            let (path,id) = paths.into_iter().next().unwrap();
            let idx = disk(move || { confined(&root,&path)?; LocalIndex::open(&path,retry) }).await?;
            let q = provider.batch(&[text],true).await?.pop().context("Missing query embedding")?;
            return Ok(Json(disk(move || Ok(results(ranked(idx,&q,norm(&q),&id,top)?,top,threshold,false))).await?).into_response());
        }
        let q = provider.batch(&[text],true).await?.pop().context("Missing query embedding")?;
        let value = disk(move || {
            let mut hits = Vec::new(); let n = norm(&q);
            for (p,id) in paths { confined(&root,&p)?; hits.extend(ranked(LocalIndex::open(&p,retry)?,&q,n,&id,top)?); }
            Ok(results(hits,top,threshold,multi))
        }).await?;
        return Ok(Json(value).into_response());
    }
    let path = index_path(&root,source,id.unwrap(),&model)?;
    match op {
        "list" => Ok(Json(disk(move || {
            confined(&root,&path)?;
            Ok(LocalIndex::open(&path,retry)?.items.iter().map(|i| hash(&i.metadata)).collect::<Vec<_>>())
        }).await?).into_response()),
        "delete" => {
            let Some(hashes) = b["hashes"].as_array() else { return Ok(bad()) };
            let hashes: Vec<_> = hashes.iter().filter_map(number).collect();
            disk(move || {
                confined(&root,&path)?; let mut idx = LocalIndex::open(&path,retry)?;
                idx.items.retain(|i| !i.metadata["hash"].as_f64().is_some_and(|h| hashes.contains(&h)));
                Ok(atomic_write_json_compact(&path,&idx)?)
            }).await?; Ok(ok_text())
        }
        "insert" => {
            let Some(items) = b["items"].as_array() else { return Ok(bad()) };
            let Some(texts) = items.iter().map(|v| v["text"].as_str()).collect::<Option<Vec<_>>>() else { return Ok(bad()) };
            let (r,p) = (root.clone(),path.clone());
            disk(move || { confined(&r,&p)?; LocalIndex::open(&p,retry)?; Ok(()) }).await?;
            let mut rows = Vec::with_capacity(items.len());
            for batch in texts.chunks(10) { rows.extend(provider.batch(batch,false).await?); }
            let additions = items.iter().zip(rows).map(|(v,vec)| {
                let metadata = ["hash","text","index"].into_iter().filter_map(|k| v.get(k).map(|v| (k.to_owned(),v.clone()))).collect();
                Item { id:Uuid::new_v4().to_string(), metadata:Value::Object(metadata), norm:norm(&vec), vector:vec, extra:Map::new() }
            }).collect::<Vec<_>>();
            disk(move || {
                confined(&root,&path)?; let mut idx = LocalIndex::open(&path,retry)?;
                idx.items.extend(additions); Ok(atomic_write_json_compact(&path,&idx)?)
            }).await?; Ok(ok_text())
        }
        _ => Ok(StatusCode::NOT_FOUND.into_response()),
    }
}

async fn handle(State(s): State<AppState>, Extension(user): Extension<UserContext>, OriginalUri(uri): OriginalUri, StBody(body): StBody) -> Response {
    let op = uri.path().trim_end_matches('/').rsplit('/').next().unwrap_or("");
    match run(&s,&user.directories,op,body,&uri).await {
        Ok(r) => r,
        Err(e) if e.is::<Regenerate>() => {
            let sep = if uri.query().is_some() { '&' } else { '?' };
            Redirect::temporary(&format!("{}{sep}regenerated=true",uri.path_and_query().map_or(uri.path(),|p| p.as_str()))).into_response()
        }
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR,e.to_string()),
    }
}

pub fn router() -> Router<AppState> {
    ["/insert","/list","/delete","/query","/query-multi","/purge","/purge-all"].into_iter()
        .fold(Router::new(), |r,p| r.route(p,post(handle)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn query_asymmetry_and_global_top_k() {
        let hits = || [(1.,"a",1), (0.,"a",2), (1.,"b",3)].into_iter().map(|(score,id,h)| Hit{score,id:id.into(),meta:json!({"hash":h})}).collect();
        let single = results(hits(),3,0.5,false); assert_eq!(single["hashes"],json!([1,2,3])); assert_eq!(single["metadata"].as_array().unwrap().len(),2);
        let multi = results(hits(),1,0.5,true); assert_eq!(multi,json!({"a":{"hashes":[1],"metadata":[{"hash":1}]}}));
    }
    #[test]
    fn index_format_recovery_and_scope() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let p = index_path(&root,"webllm","chat:1","acme/m").unwrap();
        assert_eq!(p,root.join("webllm/chat1/acmem/index.json")); assert!(index_path(&root,"webllm","..","").is_err());
        LocalIndex::open(&p,true).unwrap();
        let v: Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap(); assert_eq!(v,json!({"version":1,"metadata_config":{},"items":[]}));
        fs::write(&p,b"{").unwrap(); assert!(LocalIndex::open(&p,false).is_err() && p.exists());
        assert!(LocalIndex::open(&p,true).err().unwrap().is::<Regenerate>() && !p.exists());
        fs::remove_dir_all(root).unwrap();
    }
}
