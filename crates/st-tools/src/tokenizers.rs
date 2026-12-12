use std::{io::Read, path::{Path, PathBuf}, sync::{Arc, LazyLock}};
use anyhow::{Result, ensure};
use axum::{Extension, Json, Router, extract::{Path as Param, Query, State}, http::{HeaderMap, StatusCode}, response::{IntoResponse, Response}, routing::post};
use dashmap::DashMap;
use flate2::read::GzDecoder;
use serde::{Deserialize, Deserializer, de::{MapAccess, Visitor}};
use serde_json::{Value, json};
use st_core::{AppState, StBody, UserContext, http_client::{apply_header_map, build_additional_headers}, util::{atomic_write, trim_v1}};
use tiktoken_rs::{CoreBPE, cl100k_base, o200k_base, p50k_base, p50k_edit, r50k_base};
use ::tokenizers::Tokenizer;
use crate::sentencepiece::SentencePiece;

const SP: &[&str] = &["llama", "nerdstash", "nerdstash_v2", "mistral", "yi", "gemma", "jamba"];
const WEB: &[&str] = &["claude", "llama3", "command-r", "command-a", "qwen2", "nemo", "deepseek"];
const LEGACY: &[&str] = &[
    "gpt-3.5-turbo-instruct", "gpt-3.5-turbo-instruct-0914", "text-davinci-003", "text-davinci-002", "text-davinci-001",
    "text-curie-001", "text-babbage-001", "text-ada-001", "code-davinci-002", "code-davinci-001", "code-cushman-002",
    "code-cushman-001", "text-davinci-edit-001", "code-davinci-edit-001", "text-embedding-ada-002", "text-similarity-davinci-001",
    "text-similarity-curie-001", "text-similarity-babbage-001", "text-similarity-ada-001", "text-search-davinci-doc-001",
    "text-search-curie-doc-001", "text-search-babbage-doc-001", "text-search-ada-doc-001", "code-search-babbage-code-001", "code-search-ada-code-001",
];

pub fn is_text_completion_model(model: &str) -> bool { LEGACY.contains(&model) }

pub fn get_tokenizer_model(model: &str) -> String {
    if model == "o1" || ["o1-preview", "o1-mini", "gpt-5", "gpt-6-", "o3", "o4-mini"].iter().any(|s| model.contains(*s)) || model == "gpt-6" { return "o1".into(); }
    if ["gpt-4o", "gpt-4.1", "gpt-4.5"].iter().any(|s| model.contains(*s)) { return "gpt-4o".into(); }
    for id in ["gpt-4-32k", "gpt-4", "gpt-3.5-turbo-0301", "gpt-3.5-turbo"] {
        if model.contains(id) { return id.into(); }
    }
    if is_text_completion_model(model) { return model.into(); }
    for (needle, id) in [("claude","claude"), ("llama3","llama3"), ("llama-3","llama3"), ("llama","llama"), ("mistral","mistral"), ("yi","yi"),
        ("deepseek","deepseek"), ("gemma","gemma"), ("gemini","gemma"), ("learnlm","gemma"), ("jamba","jamba"), ("qwen2","qwen2"),
        ("command-r","command-r"), ("command-a","command-a"), ("nemo","nemo")] {
        if model.contains(needle) { return id.into(); }
    }
    "gpt-3.5-turbo".into()
}

fn openai_codec(model: &str) -> String {
    for id in ["llama3", "llama-3", "llama", "mistral", "yi", "claude", "gemma", "gemini", "jamba", "qwen2", "command-r", "command-a", "nemo", "deepseek"] {
        if model.contains(id) { return match id { "llama-3" => "llama3", "gemini" => "gemma", _ => id }.into(); }
    }
    let id = get_tokenizer_model(model);
    // learnlm maps to gemma in /count but isn't intercepted in /openai/encode or /decode.
    if id == "gemma" { "unsupported".into() } else { id }
}

struct Tik { bpe: CoreBPE, last: u32, specials: &'static [u32] }
impl std::ops::Deref for Tik {
    type Target = CoreBPE;
    fn deref(&self) -> &CoreBPE { &self.bpe }
}
fn tik(model: &str) -> Option<&'static Tik> {
    static CL: LazyLock<Option<Tik>> = LazyLock::new(|| Some(Tik { bpe: cl100k_base().ok()?, last: 100_255, specials: &[100_257,100_258,100_259,100_260,100_276] }));
    static O: LazyLock<Option<Tik>> = LazyLock::new(|| Some(Tik { bpe: o200k_base().ok()?, last: 199_997, specials: &[199_999,200_018] }));
    static R: LazyLock<Option<Tik>> = LazyLock::new(|| Some(Tik { bpe: r50k_base().ok()?, last: 50_256, specials: &[] }));
    static P: LazyLock<Option<Tik>> = LazyLock::new(|| Some(Tik { bpe: p50k_base().ok()?, last: 50_280, specials: &[] }));
    static EDIT: LazyLock<Option<Tik>> = LazyLock::new(|| Some(Tik { bpe: p50k_edit().ok()?, last: 50_283, specials: &[] }));
    match model {
        "o1" | "gpt-4o" => O.as_ref(),
        "gpt-4" | "gpt-4-32k" | "gpt-3.5-turbo" | "gpt-3.5-turbo-0301" | "text-embedding-ada-002" => CL.as_ref(),
        "text-davinci-edit-001" | "code-davinci-edit-001" => EDIT.as_ref(),
        "text-davinci-003" | "text-davinci-002" | "code-davinci-001" | "code-davinci-002" | "code-cushman-001" | "code-cushman-002" => P.as_ref(),
        "gpt2" => R.as_ref(),
        s if is_text_completion_model(s) => R.as_ref(),
        _ => None,
    }
}

#[derive(Clone)]
enum Codec { Sp(Arc<SentencePiece>), Web(Arc<Tokenizer>), Tik(&'static Tik) }

static MODELS: LazyLock<DashMap<PathBuf, Codec>> = LazyLock::new(DashMap::new);
fn local(path: &Path) -> Option<Codec> {
    if let Some(c) = MODELS.get::<Path>(path) { return Some(c.value().clone()); }
    if !path.is_file() { return None; }
    let entry = MODELS.entry(path.to_owned());
    match entry {
        dashmap::mapref::entry::Entry::Occupied(e) => Some(e.get().clone()),
        dashmap::mapref::entry::Entry::Vacant(e) => {
            let c = if path.extension()?.to_str()? == "model" { Codec::Sp(Arc::new(SentencePiece::load(path).ok()?)) }
                else { Codec::Web(Arc::new(Tokenizer::from_file(path).ok()?)) };
            e.insert(c.clone()); Some(c)
        }
    }
}

fn inflate(data: &[u8], target: &Path) -> Result<()> {
    let mut json = Vec::new();
    GzDecoder::new(data).take(128 * 1024 * 1024 + 1).read_to_end(&mut json)?;
    ensure!(json.len() <= 128 * 1024 * 1024, "tokenizer too large");
    atomic_write(target, &json)?;
    Ok(())
}

async fn acquire(state: &AppState, name: &str, cached: &Path) -> Result<()> {
    if cached.is_file() { return Ok(()); }
    let gz = cached.with_extension("json.gz");
    let manual = gz.is_file();
    let data = if manual { tokio::fs::read(&gz).await? } else {
        ensure!(state.config.get_bool("enableDownloadableTokenizers", true), "tokenizer downloads disabled");
        let url = format!("https://github.com/SillyTavern/SillyTavern-Tokenizers/raw/main/{name}.json.gz");
        state.http_client.get(url).send().await?.error_for_status()?.bytes().await?.to_vec()
    };
    let path = cached.to_owned();
    tokio::task::spawn_blocking(move || inflate(&data, &path)).await??;
    if manual { let _ = tokio::fs::remove_file(gz).await; }
    Ok(())
}

async fn load(state: &AppState, model: &str) -> Option<Codec> {
    let dir = state.server_dir.join("src/tokenizers");
    let path = if SP.contains(&model) { dir.join(format!("{model}.model")) }
    else if WEB.contains(&model) {
        let bundled = dir.join(format!("{model}.json"));
        if bundled.is_file() || matches!(model, "claude" | "llama3") { bundled } else {
            let cached = state.data_root.join("_cache").join(format!("{model}.json"));
            if acquire(state, model, &cached).await.is_ok() { cached } else { dir.join("llama3.json") }
        }
    } else { let model = model.to_owned(); return tokio::task::spawn_blocking(move || tik(&model).map(Codec::Tik)).await.ok().flatten(); };
    tokio::task::spawn_blocking(move || local(&path)).await.ok().flatten()
}

pub fn encode_for_bias(state: &AppState, model: &str, text: &str) -> Vec<u32> {
    let model = get_tokenizer_model(model);
    if text.is_empty() || model == "claude" { return vec![]; }
    // The public bridge is synchronous, including the cold-download path. A separate
    // runtime avoids nested block_on panics even on a current-thread Axum runtime.
    let dir = state.server_dir.join("src/tokenizers");
    let codec = if SP.contains(&model.as_str()) { local(&dir.join(format!("{model}.model"))) }
        else if WEB.contains(&model.as_str()) {
            let file = format!("{model}.json");
            let bundled = dir.join(&file);
            let cached = state.data_root.join("_cache").join(file);
            if bundled.is_file() { local(&bundled) } else if cached.is_file() { local(&cached) }
            else { std::thread::scope(|s| s.spawn(|| {
                tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?.block_on(load(state, &model))
            }).join().ok().flatten()) }
        } else { tik(&model).map(Codec::Tik) };
    codec.and_then(|c| c.ids(text)).unwrap_or_default()
}

fn tik_ids(t: &CoreBPE, text: &str) -> Option<Vec<u32>> {
    // JS tiktoken rejects literal encodings of disallowed special tokens by default.
    let ids = t.encode_ordinary(text);
    if text.contains("<|") && ids != t.encode_with_special_tokens(text) { return None; }
    Some(ids)
}

// Match a fresh non-streaming TextDecoder (including BOM handling).
fn tik_text(t: &Tik, ids: &[u32]) -> Result<String> {
    ensure!(ids.iter().all(|id| *id <= t.last || t.specials.contains(id)), "Unknown token id");
    let text = match t.decode(ids.to_vec()) {
        Ok(text) => text,
        Err(err) => match err.downcast_ref::<std::string::FromUtf8Error>() {
            Some(utf8) => String::from_utf8_lossy(utf8.as_bytes()).into_owned(),
            None => {
                let mut bytes = Vec::new();
                for &id in ids { bytes.extend(token_bytes(t, id).ok_or_else(|| anyhow::anyhow!("Unknown token id {id}"))?); }
                String::from_utf8_lossy(&bytes).into_owned()
            },
        },
    };
    Ok(match text.strip_prefix('\u{feff}') { Some(s) => s.into(), None => text })
}

// CoreBPE's public decoder returns UTF-8, while JS returns bytes. All five
// rank tables start with the GPT-2 byte alphabet. Complete a split scalar on
// either end, then remove exactly the bytes added (not whole characters).
fn token_bytes(t: &CoreBPE, id: u32) -> Option<Vec<u8>> {
    static BYTES: LazyLock<Vec<u8>> = LazyLock::new(|| (33..=126).chain(161..=172).chain(174..=255)
        .chain(0..=32).chain(127..=160).chain([173]).collect());
    if let Some(&b) = BYTES.get(id as usize) { return Some(vec![b]); }
    if let Ok(s) = t.decode(vec![id]) { return Some(s.into_bytes()); }
    let rank = |byte: u8| BYTES.iter().position(|&b| b == byte).unwrap() as u32;
    for lead in [&[][..], &[0xc2][..], &[0xe1][..], &[0xf1][..]] {
        let prefix: Vec<_> = lead.iter().copied().map(rank).collect();
        for (byte, len) in [(0,0),(0x80,1),(0xa0,1),(0x80,2),(0xa0,2),(0x80,3),(0xa0,3)] {
            let mut ids = prefix.clone(); ids.push(id); ids.resize(ids.len()+len, rank(byte));
            if let Ok(s) = t.decode(ids) { return Some(s.as_bytes()[prefix.len()..s.len()-len].to_vec()); }
        }
    }
    None
}

fn web_chunks(t: &Tokenizer, ids: &[u32]) -> Option<Vec<String>> {
    let mut chunks = vec![];
    let mut start = 0;
    for i in 0..ids.len() {
        let text = t.decode(&ids[start..=i], false).ok()?;
        if text != "�" { chunks.push(text); start = i + 1; }
    }
    Some(chunks)
}

impl Codec {
    fn ids(&self, text: &str) -> Option<Vec<u32>> { match self {
        Self::Sp(s) => Some(s.encode_ids(text)),
        Self::Web(t) => Some(t.encode(text, false).ok()?.get_ids().to_vec()),
        Self::Tik(t) => tik_ids(t, text),
    } }
    fn encode(&self, text: &str) -> Option<Value> {
        let (ids,chunks) = match self {
            Self::Sp(s) => s.encode_with_pieces(text),
            Self::Web(t) => { let ids = self.ids(text)?; let chunks = web_chunks(t,&ids)?; (ids,chunks) }
            Self::Tik(t) => { let ids = self.ids(text)?; let chunks = ids.iter().map(|id| tik_text(t,std::slice::from_ref(id))).collect::<Result<_>>().ok()?; (ids,chunks) }
        };
        Some(json!({"ids":ids,"count":ids.len(),"chunks":chunks}))
    }
    fn decode(&self, ids: &[u32]) -> Option<Value> { Some(match self {
        Self::Sp(s) => { let chunks = ids.iter().map(|&id| s.decode_id(id)).collect::<Option<Vec<_>>>()?; json!({"text":chunks.concat(),"chunks":chunks}) }
        Self::Web(t) => json!({"text":t.decode(ids,false).ok()?,"chunks":web_chunks(t,ids)?}),
        Self::Tik(t) => json!({"text":tik_text(t,ids).ok()?}),
    }) }
}

fn estimate(s: &str) -> usize { (s.len() as f64 / 3.35).ceil() as usize }

#[derive(Default, Deserialize)]
struct ModelQuery { #[serde(default)] model: String }

async fn convert(State(state): State<AppState>, Param((family, op)): Param<(String, String)>, Query(q): Query<ModelQuery>, StBody(b): StBody) -> Response {
    let model = match family.as_str() {
        "openai" => openai_codec(&q.model),
        f if f == "gpt2" || SP.contains(&f) || WEB.contains(&f) => family,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    if !matches!(op.as_str(), "encode" | "decode") { return StatusCode::NOT_FOUND.into_response(); }
    let codec = load(&state,&model).await;
    let encode = op == "encode";
    let fallback = if encode {
        if SP.contains(&model.as_str()) && codec.is_none() { json!({"ids":[],"count":estimate(b["text"].as_str().unwrap_or(""))}) }
        else { json!({"ids":[],"count":0,"chunks":[]}) }
    } else if SP.contains(&model.as_str()) || WEB.contains(&model.as_str()) { json!({"text":"","chunks":[]}) } else { json!({"text":""}) };
    let value = tokio::task::spawn_blocking(move || {
        let codec = codec?;
        if encode { codec.encode(b["text"].as_str().unwrap_or("")) }
        else if b["ids"].is_null() { codec.decode(&[]) } else { codec.decode(&serde_json::from_value::<Vec<u32>>(b["ids"].clone()).ok()?) }
    }).await.ok().flatten().unwrap_or(fallback);
    Json(value).into_response()
}

// serde_json::Value alone would alphabetize fields, changing the text fed to SP/Web.
struct Message(Vec<(String, Value)>);
impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self,D::Error> {
        struct Fields;
        impl<'de> Visitor<'de> for Fields {
            type Value = Message;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("a message object") }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> std::result::Result<Message,A::Error> {
                let mut fields = vec![];
                while let Some(kv) = a.next_entry::<String,Value>()? { fields.push(kv); }
                fields.sort_by_key(|(k,_)| k.parse::<u32>().ok().filter(|n| n.to_string() == *k).unwrap_or(u32::MAX));
                Ok(Message(fields))
            }
        }
        d.deserialize_map(Fields)
    }
}

pub(crate) fn js_string(v: &Value) -> String { match v {
    Value::String(s) => s.clone(), Value::Object(_) => "[object Object]".into(),
    Value::Array(a) => a.iter().map(join_string).collect::<Vec<_>>().join(","), _ => v.to_string(),
} }
fn join_string(v: &Value) -> String { if v.is_null() { String::new() } else { js_string(v) } }

async fn count(State(state): State<AppState>, Query(q): Query<ModelQuery>, raw: bytes::Bytes) -> Json<Value> {
    let model = get_tokenizer_model(&q.model);
    let codec = load(&state, &model).await;
    let n = tokio::task::spawn_blocking(move || {
        let fallback = || {
            let mut out = Vec::new();
            // Compact the original JSON without losing JS object property order.
            let mut string = false; let mut escaped = false;
            for &b in &raw { if string || !b.is_ascii_whitespace() { out.push(b); }
                if b == b'"' && !escaped { string = !string; } escaped = string && b == b'\\' && !escaped;
            }
            estimate(&String::from_utf8_lossy(&out))
        };
        let Ok(messages) = serde_json::from_slice::<Vec<Message>>(&raw) else { return fallback() };
        if SP.contains(&model.as_str()) || WEB.contains(&model.as_str()) {
            let text = messages.iter().flat_map(|m| m.0.iter().map(|(_,v)| join_string(v))).collect::<Vec<_>>().join("\n\n");
            return codec.and_then(|c| c.ids(&text)).map(|ids| ids.len()).unwrap_or_else(|| if SP.contains(&model.as_str()) { estimate(&text) } else { fallback() });
        }
        let Some(Codec::Tik(t)) = codec else { return fallback() };
        let old = q.model.contains("gpt-3.5-turbo-0301");
        let mut n: i64 = if old { 12 } else { 3 };
        for Message(fields) in messages {
            n += if old { 4 } else { 3 };
            for (key,value) in fields {
                let Some(ids) = value.as_str().and_then(|v| tik_ids(t, v)) else { break };
                n += ids.len() as i64;
                if key == "name" { n += if old { -1 } else { 1 }; }
            }
        }
        n as usize
    }).await.unwrap_or_default();
    Json(json!({"token_count":n}))
}

async fn remote_json(req: reqwest::RequestBuilder) -> Result<Value> {
    Ok(req.send().await?.error_for_status()?.json().await?)
}
fn remote_response(data: Result<Value>, kobold: bool) -> Json<Value> {
    let Ok(data) = data else { return Json(json!({"error":true})) };
    let mut body = json!({"ids":data.get("ids").filter(|v| !v.is_null()).cloned().unwrap_or(json!([]))});
    let count = if kobold { data.get("value").cloned() } else {
        if !data["tokens"].is_null() { body["ids"] = data["tokens"].clone(); }
        data.as_array().map(|a| json!(a.len())).or_else(|| ["length","count","value"].iter().find_map(|k| data.get(*k).filter(|v| !v.is_null()).cloned()))
            .or_else(|| data["tokens"].as_array().map(|a| json!(a.len())))
    };
    if let Some(count) = count { body["count"] = count; }
    Json(body)
}
fn field(b: &Value,k: &str) -> String { b.get(k).map(js_string).unwrap_or_else(|| "undefined".into()) }
async fn kobold(State(s): State<AppState>, StBody(b): StBody) -> Json<Value> {
    let url = format!("{}/extra/tokencount", field(&b,"url").trim_end_matches('/'));
    remote_response(remote_json(s.http_client.post(url).json(&json!({"prompt":field(&b,"text")}))).await, true)
}
async fn textgen(State(s): State<AppState>, Extension(user): Extension<UserContext>, StBody(b): StBody) -> Response {
    let base = field(&b,"url"); let text = field(&b,"text"); let model = field(&b,"model");
    let kind = b["api_type"].as_str().unwrap_or("");
    let (path, body) = match kind {
        "tabby" => ("/v1/token/encode", json!({"text":text,"add_bos_token":false,"encode_special_tokens":false})),
        "koboldcpp" => ("/api/extra/tokencount",json!({"prompt":text,"special":false})),
        "llamacpp" => ("/tokenize",json!({"model":model,"content":text})),
        "vllm" | "aphrodite" => (if kind == "vllm" { "/tokenize" } else { "/v1/tokenize" },json!({"model":model,"prompt":text})),
        "ooba" => ("/v1/internal/encode",json!({"text":text})),
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    let mut headers = HeaderMap::new();
    apply_header_map(&mut headers,&build_additional_headers(&s.config,&user.directories,kind,b["secret_id"].as_str(),Some(&base)));
    let req = s.http_client.post(format!("{}{path}",trim_v1(&base))).headers(headers).json(&body);
    remote_response(remote_json(req).await,false).into_response()
}

pub fn router() -> Router<AppState> {
    Router::new().route("/{family}/{op}",post(convert)).route("/openai/count",post(count))
        .route("/remote/kobold/count",post(kobold)).route("/remote/textgenerationwebui/encode",post(textgen))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dispatch_and_codecs() {
        assert_eq!(get_tokenizer_model("gpt-5-mini"), "o1");
        assert_eq!(get_tokenizer_model("gpt-4.1-nano"), "gpt-4o");
        assert_eq!(get_tokenizer_model("gpt-3.5-turbo-instruct"), "gpt-3.5-turbo");
        assert_eq!(openai_codec("claude-llama-3"), "llama3");
        let t = tik("gpt2").unwrap();
        assert_eq!(tik_ids(t,"Hello world").unwrap(), vec![15496,995]);
        assert_eq!(tik_text(t,&[15496,995]).unwrap(), "Hello world");
        let ids = tik_ids(t,"😀").unwrap();
        assert_eq!(tik_text(t,&ids).unwrap(), "😀");
        assert_eq!(tik_text(t,&ids[..1]).unwrap(), "�");
    }
}
