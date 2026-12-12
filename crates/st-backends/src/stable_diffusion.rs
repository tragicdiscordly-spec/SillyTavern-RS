//! SillyTavern's image-generation subrouter. Mount with `.nest("/api/sd", router())`.
use std::{fs, future::Future, path::Path, time::Duration};

use axum::{
    Extension, Json, Router, extract::{DefaultBodyLimit, State}, http::StatusCode,
    response::{IntoResponse, Response}, routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use rand::Rng;
use reqwest::{Client, Method, RequestBuilder, Url, header, multipart::Form};
use serde::Serialize;
use serde_json::{Value, json};
use st_core::{AppState, SecretKeys, StBody, UserContext, secrets::read_secret, state::ok_text, util::{atomic_write, is_valid_filename, sanitize_filename}};

pub fn router() -> Router<AppState> {
    let mut routes = Router::new();
    for (provider, actions) in [
        ("", "ping upscalers vaes samplers schedulers models get-model set-model generate"),
        ("sd-next", "upscalers"),
        ("comfy", "ping samplers schedulers vaes models workflows workflow save-workflow delete-workflow rename-workflow generate"),
        ("comfyrunpod", "ping generate"), ("sdcpp", "ping models generate"),
        ("drawthings", "ping get-model get-upscaler generate"),
        ("together", "models generate"), ("pollinations", "models generate"),
        ("stability", "generate"), ("huggingface", "generate"),
        ("electronhub", "models sizes generate"), ("chutes", "models generate"),
        ("nanogpt", "models generate"), ("bfl", "generate"), ("falai", "models generate"),
        ("xai", "generate"), ("aimlapi", "models generate-image"),
        ("zai", "generate generate-video"), ("workersai", "models generate"),
    ] {
        for action in actions.split_whitespace() {
            let path = if provider.is_empty() { format!("/{action}") } else { format!("/{provider}/{action}") };
            routes = routes.route(&path, post(move |State(state), Extension(user), StBody(body)| {
                dispatch(state, user, provider, action, body)
            }));
        }
    }
    routes.layer(DefaultBodyLimit::max(500 * 1024 * 1024))
}

async fn dispatch(state: AppState, user: UserContext, provider: &str, action: &'static str, body: Value) -> Reply {
    let c = &state.http_client;
    let secret = match provider {
        "" | "sd-next" => return webui(c, provider == "sd-next", action, body).await,
        "drawthings" | "sdcpp" => return local(c, provider, action, body).await,
        "comfy" if action.contains("workflow") => {
            let dir = user.directories.comfy_workflows;
            return tokio::task::spawn_blocking(move || workflow(&dir, action, &body)).await.map_err(|_| INTERNAL)?;
        }
        "comfy" => return comfy(c, action, &body).await,
        "pollinations" | "falai" if action == "models" => return public_models(c, provider).await,
        "electronhub" if action == "sizes" => return electron_sizes(c, &body).await,
        "comfyrunpod" => SecretKeys::COMFY_RUNPOD, "together" => SecretKeys::TOGETHERAI,
        "pollinations" => SecretKeys::POLLINATIONS, "stability" => SecretKeys::STABILITY,
        "huggingface" => SecretKeys::HUGGINGFACE, "electronhub" => SecretKeys::ELECTRONHUB,
        "chutes" => SecretKeys::CHUTES, "nanogpt" => SecretKeys::NANOGPT, "bfl" => SecretKeys::BFL,
        "falai" => SecretKeys::FALAI, "xai" => SecretKeys::XAI, "aimlapi" => SecretKeys::AIMLAPI,
        "zai" => SecretKeys::ZAI, "workersai" => SecretKeys::WORKERS_AI, _ => unreachable!(),
    };
    let key = read_secret(&user.directories, secret).ok_or(StatusCode::BAD_REQUEST)?;
    match provider {
        "comfyrunpod" => runpod(c, action, &body, &key).await,
        "workersai" => workersai(c, action, &body, &key).await,
        "bfl" => bfl(c, &body, &key).await,
        "falai" => fal_generate(c, &body, &key).await,
        "zai" => zai(&state, action, &body, &key).await,
        _ if action == "models" => hosted_models(c, provider, &key).await,
        _ => hosted_generate(c, provider, &body, &key).await,
    }
}

const INTERNAL: StatusCode = StatusCode::INTERNAL_SERVER_ERROR;
const JSON: &str = "application/json";
type Result<T> = std::result::Result<T, Failure>;
type Reply = Result<Response>;
#[derive(Debug)]
struct Failure(Response);

impl IntoResponse for Failure {
    fn into_response(self) -> Response { self.0 }
}
impl From<StatusCode> for Failure {
    fn from(code: StatusCode) -> Self { Self((code, code.canonical_reason().unwrap_or("Error")).into_response()) }
}
impl From<reqwest::Error> for Failure {
    fn from(_: reqwest::Error) -> Self { INTERNAL.into() }
}
impl From<std::io::Error> for Failure {
    fn from(_: std::io::Error) -> Self { INTERNAL.into() }
}
fn message(text: impl Into<String>) -> Failure { Failure((INTERNAL, text.into()).into_response()) }
fn json(value: impl Serialize) -> Response { Json(value).into_response() }
fn send_value(v: &Value) -> Response {
    match v {
        Value::String(s) => s.clone().into_response(), Value::Null => StatusCode::OK.into_response(),
        other => json(other),
    }
}
fn text(v: &Value) -> Result<&str> { v.as_str().ok_or_else(|| INTERNAL.into()) }
fn array(v: &Value) -> Result<&[Value]> { v.as_array().map(Vec::as_slice).ok_or_else(|| INTERNAL.into()) }
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false, Value::Bool(b) => *b, Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0), _ => true,
    }
}
fn js(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(), Value::Object(_) => "[object Object]".into(),
        Value::Array(a) => a.iter().map(|x| if x.is_null() { String::new() } else { js(x) }).collect::<Vec<_>>().join(","),
        Value::Number(n) if n.is_f64() => n.to_string().trim_end_matches(".0").to_owned(),
        _ => v.to_string(),
    }
}
fn field(b: &Value, k: &str) -> String { b.get(k).map(js).unwrap_or_else(|| "undefined".into()) }
fn number(v: &Value) -> f64 {
    match v {
        Value::Null | Value::Bool(false) => 0.0, Value::Bool(true) => 1.0,
        Value::String(s) if s.trim().is_empty() => 0.0,
        _ => js(v).trim().parse().unwrap_or(f64::NAN),
    }
}
fn copy(dst: &mut Value, to: &str, src: &Value, from: &str) {
    if let Some(v) = src.get(from) { dst[to] = v.clone(); }
}
fn pick(b: &Value, keys: &[&str]) -> Value {
    let mut out = json!({});
    for k in keys { copy(&mut out, k, b, k); }
    out
}
fn option(v: &Value, id: &str, name: &str) -> Value {
    let mut opt = json!({});
    copy(&mut opt, "value", v, id);
    copy(&mut opt, "text", v, name);
    opt
}
fn ext(name: &str) -> String {
    Path::new(name).extension().and_then(|e| e.to_str()).filter(|s| !s.is_empty()).unwrap_or("png").to_lowercase()
}
fn basic(b: &Value) -> String { format!("Basic {}", STANDARD.encode(field(b, "auth"))) }
fn endpoint(b: &Value, path: &str, append: bool) -> Result<Url> {
    let mut u = Url::parse(text(&b["url"])?).map_err(|_| INTERNAL)?;
    if append { u.set_path(&format!("{}{path}", u.path().trim_end_matches('/'))); } else { u.set_path(path); }
    Ok(u)
}
async fn send(req: RequestBuilder) -> Result<reqwest::Response> {
    let res = req.send().await?;
    if !res.status().is_success() { return Err(INTERNAL.into()); }
    Ok(res)
}
async fn with_error_text(req: RequestBuilder) -> Result<reqwest::Response> {
    let res = req.send().await?;
    if !res.status().is_success() { return Err(message(res.text().await?)); }
    Ok(res)
}
async fn fetch(req: RequestBuilder) -> Result<Value> { Ok(send(req).await?.json().await?) }
async fn encoded(res: reqwest::Response) -> Result<String> { Ok(STANDARD.encode(res.bytes().await?)) }
async fn wait(ms: u64) { tokio::time::sleep(Duration::from_millis(ms)).await; }

// A dropped handler future corresponds to a disconnected client. Don't interrupt on
// ordinary upstream errors, or once the job has finished and we're downloading it.
async fn interruptible<T>(interrupt: RequestBuilder, work: impl Future<Output = T>) -> T {
    struct OnDrop(Option<RequestBuilder>);
    impl Drop for OnDrop {
        fn drop(&mut self) {
            if let Some(req) = self.0.take() { tokio::spawn(async move { let _ = req.send().await; }); }
        }
    }
    let mut guard = OnDrop(Some(interrupt));
    let result = work.await;
    guard.0 = None;
    result
}

async fn webui(c: &Client, sd_next: bool, action: &str, mut b: Value) -> Reply {
    let base = endpoint(&b, "/", false)?;
    let auth = basic(&b);
    let req = |method, path: &str| {
        let mut u = base.clone();
        u.set_path(&format!("/sdapi/v1/{path}"));
        c.request(method, u).header(header::AUTHORIZATION, auth.as_str())
    };
    let get = |path: &str| fetch(req(Method::GET, path));
    let names = |v: &Value, key: &str| -> Result<Vec<Value>> { Ok(array(v)?.iter().map(|m| m[key].clone()).collect()) };
    Ok(match action {
        "ping" => { send(req(Method::GET, "options")).await?; ok_text() }
        "upscalers" => {
            let (mut models, latent) = if sd_next {
                (names(&get("upscalers").await?, "name")?, ["Latent", "Latent (antialiased)", "Latent (bicubic)", "Latent (bicubic antialiased)", "Latent (nearest)", "Latent (nearest-exact)"].map(Value::from).to_vec())
            } else {
                let (a, l) = tokio::try_join!(get("upscalers"), get("latent-upscale-modes"))?;
                (names(&a, "name")?, names(&l, "name")?)
            };
            let i = models.len().min(1);
            models.splice(i..i, latent);
            json(models)
        }
        "vaes" => {
            let (a, f) = tokio::join!(get("sd-vae"), get("sd-modules"));
            json(names(&a.or(f)?, "model_name")?)
        }
        "samplers" | "schedulers" => json(names(&get(action).await?, "name")?),
        "models" => json(array(&get("sd-models").await?)?.iter().map(|m| option(m, "title", "title")).collect::<Vec<_>>()),
        "get-model" => {
            let data: Value = req(Method::GET, "options").send().await?.json().await?;
            send_value(&data["sd_model_checkpoint"])
        }
        "set-model" => {
            let mut options = json!({});
            copy(&mut options, "sd_model_checkpoint", &b, "model");
            send(req(Method::POST, "options").json(&options)).await?;
            for _ in 0..10 {
                let p: Value = req(Method::GET, "progress").send().await?.json().await?;
                if p.get("state").is_none_or(Value::is_null) { return Err(INTERNAL.into()); }
                if p["progress"].as_f64() == Some(0.0) && p["state"]["job_count"].as_f64() == Some(0.0) { break; }
                wait(2000).await;
            }
            ok_text()
        }
        "generate" => {
            if let Ok(options) = get("options").await {
                if options.is_object() && options.get("forge_preset").is_none() {
                    if let Some(o) = b.get_mut("override_settings").and_then(Value::as_object_mut) { o.remove("forge_additional_modules"); }
                }
            }
            json(interruptible(req(Method::POST, "interrupt"), fetch(req(Method::POST, "txt2img").json(&b))).await?)
        }
        _ => unreachable!(),
    })
}

async fn local(c: &Client, provider: &str, action: &str, mut b: Value) -> Reply {
    let cpp = provider == "sdcpp";
    Ok(match action {
        "ping" => {
            let (method, path) = if cpp { (Method::OPTIONS, "/v1/images/generations") } else { (Method::HEAD, "/") };
            send(c.request(method, endpoint(&b, path, cpp)?)).await?;
            ok_text()
        }
        "models" => json(fetch(c.get(endpoint(&b, "/v1/models", true)?)).await?),
        "get-model" | "get-upscaler" => {
            let data: Value = c.get(endpoint(&b, "/", false)?).send().await?.json().await?;
            send_value(&data[&action[4..]])
        }
        "generate" => {
            let mut req = c.post(endpoint(&b, "/sdapi/v1/txt2img", cpp)?);
            if cpp {
                let mut payload = pick(&b, &["model", "prompt", "negative_prompt", "width", "height", "steps", "cfg_scale", "seed", "batch_size", "sampler_name", "scheduler"]);
                if number(&b["clip_skip"]) > 1.0 { copy(&mut payload, "clip_skip", &b, "clip_skip"); }
                payload.as_object_mut().unwrap().retain(|_, v| !v.is_null() && v.as_str() != Some(""));
                b = payload;
            } else {
                req = req.header(header::AUTHORIZATION, basic(&b));
                let fields = b.as_object_mut().ok_or(INTERNAL)?;
                fields.remove("url");
                fields.remove("auth");
            }
            json(fetch(req.json(&b)).await?)
        }
        _ => unreachable!(),
    })
}

fn workflow(dir: &Path, action: &str, b: &Value) -> Reply {
    // Preserve the reference's indivisible exists/rename and save/list operations.
    static LOCK: parking_lot::Mutex<()> = parking_lot::const_mutex(());
    let _guard = LOCK.lock();
    let list = || -> Reply {
        let mut names = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with('.') && name.to_ascii_lowercase().ends_with(".json") && entry.file_type()?.is_file() { names.push(name); }
        }
        names.sort_by_cached_key(|s| s.to_lowercase());
        Ok(json(names))
    };
    if action == "workflows" { return list(); }
    if action == "rename-workflow" {
        let filename = |k| -> Result<_> {
            let name = field(b, k);
            if !is_valid_filename(&name) { return Err(StatusCode::BAD_REQUEST.into()); }
            let name = sanitize_filename(&name);
            let path = dir.join(name);
            if !path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("json")) {
                return Err(Failure((StatusCode::BAD_REQUEST, "Only JSON workflow files are allowed").into_response()));
            }
            Ok(path)
        };
        let old = filename("old_name")?;
        let new = filename("new_name")?;
        if !old.is_file() { return Err(Failure((StatusCode::NOT_FOUND, "Workflow not found").into_response())); }
        if new.exists() { return Err(Failure((StatusCode::CONFLICT, "A workflow with that name already exists").into_response())); }
        fs::rename(old, new)?;
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let mut path = dir.join(sanitize_filename(&field(b, "file_name")));
    match action {
        "workflow" => {
            if !path.exists() { path = dir.join("Default_Comfy_Workflow.json"); }
            if !fs::symlink_metadata(&path)?.is_file() { return Err(INTERNAL.into()); }
            Ok(json(fs::read_to_string(path)?))
        }
        "save-workflow" => { atomic_write(&path, text(&b["workflow"])?.as_bytes())?; list() }
        "delete-workflow" => {
            match fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(ok_text()),
            }
        }
        _ => unreachable!(),
    }
}

fn fast_local_url(mut url: Url) -> Url {
    #[cfg(windows)]
    if url.host_str().is_some_and(|h| h.eq_ignore_ascii_case("localhost")) {
        let _ = url.set_host(Some("127.0.0.1"));
    }
    url
}

async fn comfy(c: &Client, action: &str, b: &Value) -> Reply {
    if action == "ping" {
        send(c.get(fast_local_url(endpoint(b, "/system_stats", true)?)).timeout(Duration::from_secs(3))).await?;
        return Ok(ok_text());
    }
    if action == "generate" { return comfy_generate(c, b).await; }
    let info = fetch(c.get(fast_local_url(endpoint(b, "/object_info", true)?)).timeout(Duration::from_secs(3))).await?;
    if action == "models" {
        let mut models = Vec::new();
        for (node, field, prefix) in [("CheckpointLoaderSimple", "ckpt_name", ""), ("UNETLoader", "unet_name", "UNet: "), ("UnetLoaderGGUF", "unet_name", "GGUF: ")] {
            if node == "UnetLoaderGGUF" && info[node].is_null() { continue; }
            for v in array(&info[node]["input"]["required"][field][0])? {
                let name = text(v)?;
                let display = name.rsplit_once('.').map_or(name, |(stem, _)| stem).replace('_', " ");
                models.push(json!({"value":name,"text":format!("{prefix}{display}")}));
            }
        }
        return Ok(json(models));
    }
    let path = match action {
        "samplers" => "/KSampler/input/required/sampler_name/0", "schedulers" => "/KSampler/input/required/scheduler/0",
        "vaes" => "/VAELoader/input/required/vae_name/0", _ => unreachable!(),
    };
    Ok(json(info.pointer(path).ok_or(INTERNAL)?))
}

async fn comfy_generate(c: &Client, b: &Value) -> Reply {
    let interrupt = c.post(endpoint(b, "/interrupt", true)?).header(header::AUTHORIZATION, basic(b));
    let failure = || message("ComfyUI returned an error.");
    let item: Value = interruptible(interrupt, async {
        let req = c.post(endpoint(b, "/prompt", true)?).header(header::CONTENT_TYPE, "text/plain;charset=UTF-8").body(text(&b["prompt"])?.to_owned());
        let job = fetch(req).await.map_err(|_| failure())?;
        let id = text(&job["prompt_id"])?;
        let url = endpoint(b, &format!("/history/{}", urlencoding::encode(id)), true)?;
        loop {
            let mut history = fetch(c.get(url.clone())).await.map_err(|_| failure())?;
            if truthy(&history[id]) { break Ok::<_, Failure>(history[id].take()); }
            wait(100).await;
        }
    }).await?;
    if item["status"]["status_str"] == "error" {
        let mut msg = String::from("ComfyUI generation did not succeed.\n");
        for entry in item["status"]["messages"].as_array().into_iter().flatten().filter(|v| v[0] == "execution_error") {
            let e = &entry[1];
            msg.push_str(&format!("\n{} [{}] {}: {}", field(e, "node_type"), field(e, "node_id"), field(e, "exception_type"), field(e, "exception_message")));
        }
        return Err(message(msg.trim()));
    }
    let outputs = item["outputs"].as_object().ok_or(INTERNAL)?;
    // JS Object.keys enumerates integer node IDs numerically, not lexicographically.
    let mut nodes: Vec<_> = outputs.iter().collect();
    nodes.sort_by_key(|(id, _)| id.parse::<u32>().ok().filter(|n| n.to_string() == id.as_str()).unwrap_or(u32::MAX));
    let img = ["images", "gifs"].iter().find_map(|k| nodes.iter().find_map(|(_, node)| node[*k].as_array()?.first()))
        .ok_or_else(|| message("ComfyUI did not return any recognizable outputs."))?;
    let name = text(&img["filename"])?;
    let mut url = endpoint(b, "/view", true)?;
    url.set_query(None);
    let req = c.get(url).query(&[("filename", name.to_owned()), ("subfolder", field(img, "subfolder")), ("type", field(img, "type"))]);
    let data = encoded(send(req).await.map_err(|_| failure())?).await?;
    Ok(json(json!({"format":ext(name),"data":data})))
}

async fn runpod(c: &Client, action: &str, b: &Value, key: &str) -> Reply {
    let req = |method, path: &str| -> Result<_> { Ok(c.request(method, endpoint(b, path, true)?).bearer_auth(key)) };
    if action == "ping" {
        let health = fetch(req(Method::GET, "/health")?).await?;
        if health["workers"].is_null() { return Err(INTERNAL.into()); }
        if health["workers"]["ready"].as_i64().is_some_and(|n| n <= 0) { tracing::warn!("RunPod has no ready workers"); }
        return Ok(ok_text());
    }
    let mut prompt: Value = serde_json::from_str(text(&b["prompt"])?).map_err(|e| message(e.to_string()))?;
    let workflow = prompt.get_mut("prompt").ok_or_else(|| message("Missing ComfyUI prompt"))?.take();
    let payload = if truthy(&workflow["input"]["workflow"]) { workflow } else { json!({"input":{"workflow":workflow}}) };
    let failure = || message("ComfyUI returned an error.");
    let job = fetch(req(Method::POST, "/run")?.header(header::CONTENT_TYPE, "text/plain;charset=UTF-8").body(payload.to_string())).await.map_err(|_| failure())?;
    let id = urlencoding::encode(text(&job["id"])?);
    let cancel = req(Method::POST, &format!("/cancel/{id}"))?;
    let path = format!("/status/{id}");
    interruptible(cancel, async {
        loop {
            let status = fetch(req(Method::GET, &path)?).await.map_err(|_| failure())?;
            if let Some(img) = status.pointer("/output/images/0").filter(|v| truthy(v)) {
                let mut out = json!({"format":ext(text(&img["filename"])?) });
                copy(&mut out, "data", img, "data");
                return Ok(json(out));
            }
            if matches!(status["status"].as_str(), Some("FAILED" | "CANCELLED" | "TIMED_OUT")) { return Err(failure()); }
            wait(500).await;
        }
    }).await
}

const ELECTRONHUB: &str = "https://api.electronhub.ai/v1";
const NANOGPT: &str = "https://nano-gpt.com/api";
const AIMLAPI: &str = "https://api.aimlapi.com/v1";
const POLLINATIONS: &str = "https://gen.pollinations.ai/image";

async fn public_models(c: &Client, provider: &str) -> Reply {
    if provider == "pollinations" {
        let data = fetch(c.get(format!("{POLLINATIONS}/models"))).await?;
        return Ok(json(array(&data)?.iter().map(|m| option(m, "name", "name")).collect::<Vec<_>>()));
    }
    let mut page = 1u64;
    let mut models = Vec::new();
    loop {
        let data = fetch(c.get("https://fal.ai/api/models?categories=text-to-image").query(&[("page", page)])).await?;
        for m in array(&data["items"])? {
            let title = text(&m["title"])?;
            let lower = title.to_lowercase();
            if ["inpainting", "control", "upscale", "lora"].iter().any(|s| lower.contains(*s)) { continue; }
            let id = text(&m["modelUrl"])?.split("fal-ai/").nth(1);
            let mut opt = json!({"text":format!("{title} ({})", id.unwrap_or("undefined"))});
            if let Some(id) = id { opt["value"] = json!(id); }
            models.push((lower, opt));
        }
        let Some(next) = data["page"].as_u64().and_then(|n| n.checked_add(1)) else { break; };
        if next >= data["pages"].as_u64().unwrap_or(0) { break; }
        if next <= page { return Err(INTERNAL.into()); }
        page = next;
    }
    models.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(json(models.into_iter().map(|(_, m)| m).collect::<Vec<_>>()))
}

async fn electron_sizes(c: &Client, b: &Value) -> Reply {
    let data = fetch(c.get(format!("{ELECTRONHUB}/models/{}", field(b, "model"))).header(header::CONTENT_TYPE, JSON)).await?;
    if !truthy(&data["sizes"]) { return Err(INTERNAL.into()); }
    Ok(json(pick(&data, &["sizes"])))
}

async fn hosted_models(c: &Client, provider: &str, key: &str) -> Reply {
    let req = match provider {
        "together" => c.get("https://api.together.xyz/api/models").bearer_auth(key),
        "electronhub" => c.get(format!("{ELECTRONHUB}/models")).header(header::CONTENT_TYPE, JSON).bearer_auth(key),
        "chutes" => c.get("https://api.chutes.ai/chutes/?template=diffusion&include_public=true&limit=999").header(header::CONTENT_TYPE, JSON).bearer_auth(key),
        "nanogpt" => c.get(format!("{NANOGPT}/models")).header(header::CONTENT_TYPE, JSON).header("x-api-key", key),
        "aimlapi" => c.get(format!("{AIMLAPI}/models")).bearer_auth(key),
        _ => unreachable!(),
    };
    let data = fetch(req).await?;
    let models: Vec<_> = match provider {
        "together" => array(&data)?.iter().filter(|m| m["type"] == "image").map(|m| option(m, "id", "display_name")).collect(),
        "electronhub" => array(&data["data"])?.iter().filter(|m| m["endpoints"].as_array().is_some_and(|a| a.iter().any(|v| v == "/v1/images/generations")))
            .map(|m| { let mut opt = m.clone(); copy(&mut opt, "value", m, "id"); copy(&mut opt, "text", m, "name"); opt }).collect(),
        "chutes" => {
            let mut opts: Vec<_> = array(&data["items"])?.iter().map(|m| option(m, "name", "name")).collect();
            opts.sort_by_cached_key(|m| field(m, "text").to_lowercase());
            opts
        }
        "nanogpt" => match &data["models"]["image"] {
            Value::Object(o) => o.values().map(|m| option(m, "model", "name")).collect(),
            Value::Array(a) => a.iter().map(|m| option(m, "model", "name")).collect(),
            _ => return Err(INTERNAL.into()),
        },
        "aimlapi" => {
            let mut opts = Vec::new();
            if truthy(&data["data"]) {
                for m in array(&data["data"])? {
                    if m["type"] != "image" || matches!(m["id"].as_str(), Some("triposr" | "flux/dev/image-to-image")) { continue; }
                    let mut opt = option(m, "id", "id");
                    if truthy(&m["info"]["name"]) { opt["text"] = m["info"]["name"].clone(); }
                    opts.push(opt);
                }
            }
            return Ok(json(json!({"data":opts})));
        }
        _ => unreachable!(),
    };
    Ok(json(models))
}

fn seed(b: &Value) -> Value {
    b.get("seed").filter(|v| number(v) >= 0.0).cloned().unwrap_or_else(|| json!(rand::thread_rng().gen_range(0..10_000_000)))
}

fn mime_ext(mime: &str) -> &'static str {
    let mime = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match mime.as_str() {
        "image/jpeg" => "jpg", "image/png" => "png", "image/svg+xml" => "svg",
        _ => mime_guess::get_mime_extensions_str(&mime).and_then(|a| a.first().copied()).unwrap_or("jpg"),
    }
}
fn multipart(v: &Value) -> Result<Form> {
    let mut form = Form::new();
    for (k, v) in v.as_object().ok_or(INTERNAL)? { form = form.text(k.clone(), js(v)); }
    Ok(form)
}
async fn hosted_generate(c: &Client, provider: &str, b: &Value, key: &str) -> Reply {
    match provider {
        "together" => {
            let mut p = pick(b, &["prompt", "negative_prompt", "height", "width", "model", "steps"]);
            p["n"] = json!(1);
            p["seed"] = seed(b);
            let data = fetch(c.post("https://api.together.xyz/v1/images/generations").bearer_auth(key).json(&p)).await?;
            let img = &data["data"][0];
            let image = match img["b64_json"].as_str().filter(|s| !s.is_empty()) {
                Some(s) => s.to_owned(), None => encoded(send(c.get(text(&img["url"])?)).await?).await?,
            };
            Ok(json(json!({"format":"jpg","data":image})))
        }
        "pollinations" => {
            let prompt = field(b, "prompt");
            let mut req = c.get(format!("{POLLINATIONS}/{}", urlencoding::encode(&prompt))).bearer_auth(key).query(&[
                ("model", field(b, "model")), ("negative_prompt", field(b, "negative_prompt")), ("seed", js(&seed(b))),
                ("width", if b["width"].is_null() { "1024".into() } else { field(b, "width") }),
                ("height", if b["height"].is_null() { "1024".into() } else { field(b, "height") }),
            ]);
            if truthy(&b["enhance"]) { req = req.query(&[("enhance", "true")]); }
            let res = send(req).await?;
            let format = mime_ext(res.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("image/jpeg"));
            Ok(json(json!({"image":encoded(res).await?,"format":format})))
        }
        "stability" => {
            let model = match b["model"].as_str() {
                Some("stable-image-ultra") => "ultra", Some("stable-image-core") => "core", Some("stable-diffusion-3") => "sd3", _ => return Err(INTERNAL.into()),
            };
            let req = c.post(format!("https://api.stability.ai/v2beta/stable-image/generate/{model}"))
                .bearer_auth(key).header(header::ACCEPT, "image/*").multipart(multipart(&b["payload"])?);
            Ok(encoded(send(req).await?).await?.into_response())
        }
        "huggingface" | "chutes" => {
            let mut p = json!({});
            let url = if provider == "huggingface" {
                copy(&mut p, "inputs", b, "prompt");
                format!("https://api-inference.huggingface.co/models/{}", field(b, "model"))
            } else {
                p = pick(b, &["model", "prompt", "negative_prompt"]);
                for (to, from, default) in [("guidance_scale", "guidance_scale", 7), ("width", "width", 1024), ("height", "height", 1024), ("num_inference_steps", "steps", 10)] {
                    p[to] = if truthy(&b[from]) { b[from].clone() } else { json!(default) };
                }
                "https://image.chutes.ai/generate".into()
            };
            let image = encoded(send(c.post(url).bearer_auth(key).json(&p)).await?).await?;
            Ok(json(json!({"image":image})))
        }
        "electronhub" | "nanogpt" | "xai" => {
            let req = match provider {
                "nanogpt" => c.post(format!("{NANOGPT}/generate-image")).header("x-api-key", key).json(b),
                "electronhub" => {
                    let mut p = pick(b, &["prompt", "model"]);
                    p["response_format"] = json!("b64_json");
                    for k in ["quality", "size"] { if truthy(&b[k]) { p[k] = b[k].clone(); } }
                    c.post(format!("{ELECTRONHUB}/images/generations")).bearer_auth(key).json(&p)
                }
                _ => {
                    let mut p = pick(b, &["prompt", "model", "aspect_ratio", "resolution"]);
                    p["response_format"] = json!("b64_json");
                    c.post("https://api.x.ai/v1/images/generations").bearer_auth(key).json(&p)
                }
            };
            let data = fetch(req).await?;
            let image = data["data"][0]["b64_json"].as_str().filter(|s| !s.is_empty()).ok_or(INTERNAL)?;
            if provider != "xai" { return Ok(json(json!({"image":image}))); }
            let (mime, image) = image.strip_prefix("data:").and_then(|s| s.split_once(";base64,"))
                .filter(|(m, d)| !m.is_empty() && !d.is_empty()).unwrap_or(("image/jpeg", image));
            Ok(json(json!({"image":image,"format":mime_ext(mime)})))
        }
        "aimlapi" => {
            let req = c.post(format!("{AIMLAPI}/images/generations")).bearer_auth(key)
                .header("HTTP-Referer", "https://sillytavern.app").header("X-Title", "SillyTavern").json(b);
            let res = req.send().await.map_err(|_| message("Internal error"))?;
            if !res.status().is_success() { return Err(message(res.text().await?)); }
            let data: Value = res.json().await.map_err(|_| message("Internal error"))?;
            let images = if data["images"].is_array() { &data["images"] } else { &data["data"] };
            let img = images.get(0).filter(|v| truthy(v)).ok_or_else(|| message("No image returned"))?;
            let image = if let Some(s) = ["b64_json", "base64"].iter().find_map(|k| img[*k].as_str().filter(|s| !s.is_empty())) { s.to_owned() }
                else {
                    let url = img["url"].as_str().ok_or_else(|| message("Internal error"))?;
                    encoded(send(c.get(url)).await.map_err(|_| message("Internal error"))?).await.map_err(|_| message("Internal error"))?
                };
            Ok(json(json!({"format":"png","data":image})))
        }
        _ => unreachable!(),
    }
}

fn aspect_ratio(mut w: u64, mut h: u64) -> Result<String> {
    if w == 0 || h == 0 { return Err(INTERNAL.into()); }
    // Round the adjusted dimension before reducing; a fixed 3:7 or 7:3 isn't equivalent.
    let (a, b) = (u128::from(w), u128::from(h));
    if a * 7 < b * 3 { h = ((a * 7 + 1) / 3) as u64; }
    if a * 3 > b * 7 { w = ((b * 7 + 1) / 3) as u64; }
    let (mut x, mut y) = (w, h);
    while y != 0 { (x, y) = (y, x % y); }
    Ok(format!("{}:{}", w / x, h / x))
}

async fn bfl(c: &Client, b: &Value, key: &str) -> Reply {
    let model = text(&b["model"])?;
    let mut p = pick(b, &["prompt"]);
    p["seed"] = b["seed"].clone();
    p["safety_tolerance"] = json!(6);
    p["output_format"] = json!("jpeg");
    if model.ends_with("-ultra") {
        let dim = |k: &str| b[k].as_u64().or_else(|| b[k].as_str()?.parse().ok()).ok_or(INTERNAL);
        p["aspect_ratio"] = json!(aspect_ratio(dim("width")?, dim("height")?)?);
    } else {
        for k in ["width", "height", "prompt_upsampling"] { copy(&mut p, k, b, k); }
        if !model.ends_with("-pro-1.1") { for k in ["steps", "guidance"] { copy(&mut p, k, b, k); } }
    }
    let task = fetch(c.post(format!("https://api.bfl.ai/v1/{model}")).header("x-key", key).json(&p)).await?;
    let poll = match task["polling_url"].as_str() {
        Some(url) => c.get(url), None => c.get("https://api.bfl.ai/v1/get_result").query(&[("id", text(&task["id"])?)]),
    }.header("x-key", key);
    for _ in 0..100 {
        wait(2500).await;
        let status = fetch(poll.try_clone().ok_or(INTERNAL)?).await?;
        match status["status"].as_str() {
            Some("Pending") => continue,
            Some("Ready") => {
                let image = encoded(send(c.get(text(&status["result"]["sample"])?)).await?).await?;
                return Ok(json(json!({"image":image})));
            }
            _ => break,
        }
    }
    Err(INTERNAL.into())
}

async fn fal_generate(c: &Client, b: &Value, key: &str) -> Reply {
    let auth = format!("Key {key}");
    let get = |url: &str| c.get(url).header(header::AUTHORIZATION, auth.as_str());
    let mut p = pick(b, &["prompt"]);
    p["image_size"] = pick(b, &["width", "height"]);
    copy(&mut p, "num_inference_steps", b, "steps");
    copy(&mut p, "guidance_scale", b, "guidance");
    p["seed"] = b["seed"].clone();
    p["enable_safety_checker"] = json!(false);
    p["safety_tolerance"] = json!(6);
    let url = format!("https://queue.fal.run/fal-ai/{}", field(b, "model"));
    let task = fetch(c.post(url).header(header::AUTHORIZATION, auth.as_str()).json(&p)).await?;
    let poll = text(&task["status_url"])?;
    for _ in 0..100 {
        wait(2500).await;
        let status = fetch(get(poll)).await?;
        match status["status"].as_str() {
            Some("IN_QUEUE" | "IN_PROGRESS") => continue,
            Some("COMPLETED") => {
                let data: Value = get(text(&status["response_url"])?).send().await?.json().await?;
                if !data["detail"].is_null() {
                    let e = &data["detail"][0];
                    return Err(message(format!("{}: {}", js(&e["loc"][1]), field(e, "msg"))));
                }
                let image = encoded(send(get(text(&data["images"][0]["url"])?)).await?).await?;
                return Ok(json(json!({"image":image})));
            }
            _ => return Err(Failure((INTERNAL, Json(status)).into_response())),
        }
    }
    Err(INTERNAL.into())
}

fn zai_media_url(v: &Value) -> Result<Url> {
    let url = Url::parse(text(v)?).map_err(|_| INTERNAL)?;
    if !matches!(url.scheme(), "http" | "https") || !url.host_str().is_some_and(|h| h.ends_with(".z.ai") || h.ends_with(".ufileos.com")) {
        return Err(INTERNAL.into());
    }
    Ok(url)
}
async fn zai(state: &AppState, action: &str, b: &Value, key: &str) -> Reply {
    const BASE: &str = "https://api.z.ai/api/paas/v4";
    let c = &state.http_client;
    // This client does not follow redirects off the validated media host.
    let media = &state.untrusted_http_client;
    let video = action == "generate-video";
    let mut p = pick(b, &["prompt", "model", "quality", "size"]);
    if video { copy(&mut p, "aspect_ratio", b, "aspect_ratio"); }
    let kind = if video { "videos" } else { "images" };
    let job = fetch(c.post(format!("{BASE}/{kind}/generations")).bearer_auth(key).json(&p)).await?;
    if video {
        let id = urlencoding::encode(text(&job["id"])?);
        let poll = format!("{BASE}/async-result/{id}");
        for i in 0..30 {
            wait(5000 + i * 1000).await;
            let status: Value = with_error_text(c.get(poll.as_str()).bearer_auth(key)).await?.json().await?;
            match status["task_status"].as_str() {
                Some("FAIL") => return Err(message("Video generation failed")),
                Some("SUCCESS") => {
                    let url = zai_media_url(&status["video_result"][0]["url"])?;
                    let video = encoded(with_error_text(media.get(url)).await?).await?;
                    return Ok(json(json!({"format":"mp4","video":video})));
                }
                _ => continue,
            }
        }
    } else {
        let url = zai_media_url(&job["data"][0]["url"])?;
        for _ in 0..5 {
            let res = media.get(url.clone()).send().await?;
            if res.status() == StatusCode::NOT_FOUND { wait(1000).await; continue; }
            if !res.status().is_success() { break; }
            return Ok(json(json!({"image":encoded(res).await?, "format":ext(url.path())})));
        }
    }
    Err(INTERNAL.into())
}

fn workers_payload(b: &Value) -> Value {
    let mut p = pick(b, &["prompt"]);
    if truthy(&b["negative_prompt"]) { copy(&mut p, "negative_prompt", b, "negative_prompt"); }
    for (to, from) in [("width", "width"), ("height", "height"), ("num_steps", "steps"), ("guidance", "scale"), ("seed", "seed")] {
        let Some(v) = b.get(from) else { continue; };
        let n = number(v);
        let include = if from == "seed" { n >= 0.0 } else { truthy(v) };
        if include {
            p[to] = if let Some(i) = v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()) { json!(i) } else { json!(n) };
        }
    }
    p
}
async fn workersai(c: &Client, action: &str, b: &Value, key: &str) -> Reply {
    let required = |k: &str| b[k].as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or(StatusCode::BAD_REQUEST);
    let base = format!("https://api.cloudflare.com/client/v4/accounts/{}/ai", urlencoding::encode(required("account_id")?));
    if action == "models" {
        let data = fetch(c.get(format!("{base}/models/search?task=Text-to-Image&per_page=1000")).bearer_auth(key)).await?;
        if !truthy(&data["success"]) { return Err(INTERNAL.into()); }
        return Ok(json(array(&data["result"])?.iter().map(|m| option(m, "name", "name")).collect::<Vec<_>>()));
    }
    let model = required("model")?;
    let p = workers_payload(b);
    let req = c.post(format!("{base}/run/{model}")).bearer_auth(key);
    let req = if model.contains("flux-2") { req.multipart(multipart(&p)?) } else { req.json(&p) };
    let res = with_error_text(req).await?;
    let image = if res.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|s| s.contains(JSON)) {
        let mut data: Value = res.json().await?;
        if truthy(&data["result"]["image"]) { data["result"]["image"].take() }
        else if truthy(&data["image"]) { data["image"].take() }
        else { return Err(INTERNAL.into()); }
    } else { json!(encoded(res).await?) };
    Ok(json(json!({"format":"png","image":image})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_backends_treat_url_prefixes_differently() {
        let b = json!({"url":"http://localhost:7860/proxy/?token=abc"});
        assert_eq!(endpoint(&b, "/options", false).unwrap().as_str(), "http://localhost:7860/options?token=abc");
        assert_eq!(endpoint(&b, "/prompt", true).unwrap().as_str(), "http://localhost:7860/proxy/prompt?token=abc");
        assert_eq!(basic(&b), "Basic dW5kZWZpbmVk");
    }

    #[test]
    fn ultra_clamps_then_reduces() {
        assert_eq!(aspect_ratio(1920, 1080).unwrap(), "16:9");
        assert_eq!(aspect_ratio(1000, 100).unwrap(), "233:100");
        assert_eq!(aspect_ratio(100, 1000).unwrap(), "100:233");
        assert!(aspect_ratio(0, 0).is_err());
    }

    #[test]
    fn workers_keeps_zero_seed_and_omits_unset_parameters() {
        let b = json!({"model":"test", "account_id":"acct", "prompt":"sky", "width":"512", "height":0, "negative_prompt":"", "steps":"12", "seed":0});
        assert_eq!(workers_payload(&b), json!({"prompt":"sky", "width":512, "num_steps":12, "seed":0}));
        assert_eq!(workers_payload(&json!({"seed":-1})), json!({}));
    }

    #[test]
    fn zai_media_checks_the_parsed_host() {
        assert!(zai_media_url(&json!("https://images.z.ai/result")).is_ok());
        assert!(zai_media_url(&json!("https://cdn.ufileos.com/movie.mp4")).is_ok());
        assert!(zai_media_url(&json!("https://images.z.ai.example.org/result")).is_err());
        assert!(zai_media_url(&json!("https://images.z.ai@example.org/result")).is_err());
    }

    #[tokio::test]
    async fn workflows_return_quoted_text_and_do_not_clobber_a_rename_target() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let contents = "{\n  \"prompt\": {}\n}";
        let default = json!({"file_name":"Default_Comfy_Workflow.json","workflow":contents});
        workflow(&dir, "save-workflow", &default).unwrap();
        let res = workflow(&dir, "workflow", &json!({"file_name":"missing.json"})).unwrap();
        let bytes = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(serde_json::from_slice::<String>(&bytes).unwrap(), contents);
        let rename = json!({"old_name":default["file_name"],"new_name":"copy.JSON"});
        workflow(&dir, "save-workflow", &json!({"file_name":"copy.JSON","workflow":"{}"})).unwrap();
        assert_eq!(workflow(&dir, "rename-workflow", &rename).unwrap_err().0.status(), StatusCode::CONFLICT);
        assert_eq!(fs::read_to_string(dir.join("copy.JSON")).unwrap(), "{}");
        workflow(&dir, "delete-workflow", &json!({"file_name":"copy.JSON"})).unwrap();
        assert_eq!(workflow(&dir, "rename-workflow", &rename).unwrap().status(), StatusCode::NO_CONTENT);
        fs::remove_dir_all(dir).unwrap();
    }
}
