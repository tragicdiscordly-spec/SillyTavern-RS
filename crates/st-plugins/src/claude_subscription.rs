use std::{convert::Infallible, env, fs, io::{self, Write}, path::{Path, PathBuf}, process::Stdio, sync::{Arc, LazyLock, atomic::{AtomicI64, Ordering}}, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use axum::{Json, Router, body::Body, extract::{DefaultBodyLimit, Request, State}, http::{HeaderMap, StatusCode}, middleware::{self, Next}, response::{IntoResponse, Response}, routing::{get, post}};
use chrono::{DateTime, Utc};
use futures::{StreamExt, stream::BoxStream};
use regex::Regex;
use serde_json::{Value, json};
use st_core::AppState;
use tokio::{io::{AsyncBufReadExt, AsyncWriteExt, BufReader}, net::TcpListener, process::Command, sync::{Mutex, OnceCell, watch}, task::JoinHandle, time::{Instant, sleep, timeout_at}};
use uuid::Uuid;

const PLUGIN: &str = "SillyTavern-ClaudeSubscription";
const NOTE: &str = "Credential expiry is advisory — the CLI can refresh a stale token on the next chat.";
const CLI_MISSING: &str = "Claude CLI not found. Install the native Claude CLI or set CLAUDE_SUBSCRIPTION_CLAUDE_PATH.";
struct Claude {
    http: reqwest::Client,
    refresh: parking_lot::Mutex<Arc<OnceCell<bool>>>,
    quota: Mutex<Option<(Instant, Value)>>,
    cooldown_until: AtomicI64,
    scratch: PathBuf,
    stop: watch::Receiver<bool>,
}
fn variable(key: &str) -> Option<String> { env::var(key).ok().filter(|s| !s.is_empty()) }
fn now() -> i64 { Utc::now().timestamp_millis() }
fn array(v: &Value) -> &[Value] { v.as_array().map(Vec::as_slice).unwrap_or_default() }
fn truthy(v: &Value) -> bool {
    match v { Value::Null => false, Value::Bool(v) => *v, Value::Number(v) => v.as_f64() != Some(0.0), Value::String(v) => !v.is_empty(), _ => true }
}
fn js_string(v: &Value) -> String {
    match v { Value::String(s) => s.clone(), Value::Array(a) => a.iter().map(|v| if v.is_null() { String::new() } else { js_string(v) }).collect::<Vec<_>>().join(","), Value::Object(_) => "[object Object]".into(), _ => v.to_string() }
}
fn read_json(path: &Path) -> Result<Value> { Ok(serde_json::from_slice(&fs::read(path)?)?) }
fn integer_prefix(s: &str) -> f64 {
    let s = s.trim_start();
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    let n = digits.bytes().take_while(u8::is_ascii_digit).count();
    s[..s.len() - digits.len() + n].parse().unwrap_or(0.0)
}
fn newer(a: &str, b: &str) -> bool {
    let mut a = a.split('.').map(integer_prefix);
    let mut b = b.split('.').map(integer_prefix);
    loop {
        let (x,y) = (a.next(), b.next());
        if x.is_none() && y.is_none() { return false; }
        let (x,y) = (x.unwrap_or_default(),y.unwrap_or_default());
        if x != y { return x > y; }
    }
}
fn install_ui(root: &Path) -> Result<()> {
    if matches!(variable("CLAUDE_SUBSCRIPTION_NO_UI_INSTALL").unwrap_or_default().to_ascii_lowercase().as_str(), "1"|"true"|"yes"|"on") { return Ok(()); }
    let src = root.join("plugins").join(PLUGIN);
    let third = root.join("public/scripts/extensions/third-party");
    let dest = third.join("SillyTavern-ClaudeMax");
    if !src.join("manifest.json").exists() || !third.is_dir() || third.join(PLUGIN).join("manifest.json").exists() { return Ok(()); }
    let version = |dir: &Path| -> Result<String> {
        let v = read_json(&dir.join("manifest.json"))?;
        Ok(if v["version"].is_null() { "0.0.0".into() } else { js_string(&v["version"]) })
    };
    let src_version = version(&src)?;
    if version(&dest).is_ok_and(|v| !newer(&src_version, &v)) { return Ok(()); }
    fs::create_dir_all(&dest)?;
    for file in ["index.js", "style.css", "manifest.json"] { fs::copy(src.join(file), dest.join(file))?; }
    Ok(())
}

pub(super) async fn init(app: &AppState, signal: watch::Receiver<bool>) -> (Router<AppState>, Option<JoinHandle<()>>) {
    if let Err(e) = install_ui(&app.server_dir) { tracing::warn!("Claude UI installation failed: {e}"); }
    let state = Arc::new(Claude { http: app.http_client.clone(), refresh: Default::default(), quota: Default::default(), cooldown_until: AtomicI64::new(0), scratch: app.server_dir.join("plugins").join(PLUGIN).join(".scratch-cwd"), stop: signal.clone() });
    let host = Router::new().route("/status", get(status)).route("/quota", get(quota)).with_state(state.clone());
    let standalone = Router::new()
        .route("/status", get(status).options(preflight))
        .route("/v1/models", get(models).options(preflight))
        .route("/v1/usage/quota", get(quota).options(preflight))
        .route_layer(middleware::from_fn(cors))
        .route("/v1/embeddings", post(embeddings))
        .route("/v1/chat/completions", post(chat))
        .layer(DefaultBodyLimit::max(100 * 1024 * 1024)).with_state(state);
    let address = variable("CLAUDE_SUBSCRIPTION_HOST").unwrap_or_else(|| "127.0.0.1".into());
    let port = variable("CLAUDE_SUBSCRIPTION_PORT").map(|v| integer_prefix(&v)).filter(|n| *n != 0.).unwrap_or(8901.);
    let socket = if port >= 1. && port <= u16::MAX as f64 { TcpListener::bind((address.as_str(), port as u16)).await } else { Err(io::Error::other("Invalid Claude listener port")) };
    let task = match socket {
        Ok(socket) => Some(tokio::spawn(async move {
            if let Err(e) = axum::serve(socket, standalone).with_graceful_shutdown(crate::stopped(signal)).await { tracing::warn!("Claude listener: {e}"); }
        })),
        Err(e) => { tracing::warn!("Claude listener unavailable: {e}"); None }
    };
    (host, task)
}
async fn preflight() -> StatusCode { StatusCode::NO_CONTENT }
async fn cors(req: Request, next: Next) -> Response {
    static LOCAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^https?://(?:localhost|127\.0\.0\.1|\[::1\])(?::[0-9]+)?$").unwrap());
    let origin = req.headers().get("origin").filter(|h| h.to_str().is_ok_and(|s| LOCAL.is_match(s))).cloned();
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    if let Some(origin) = origin { h.insert("access-control-allow-origin", origin); h.insert("vary", "Origin".parse().unwrap()); }
    h.insert("access-control-allow-methods", "GET, OPTIONS".parse().unwrap());
    h.insert("access-control-allow-headers", "Content-Type, Authorization".parse().unwrap());
    res
}
fn error(message: impl ToString, kind: &str) -> Value { json!({"error":{"message":message.to_string(),"type":kind}}) }
async fn embeddings() -> Response {
    (StatusCode::NOT_IMPLEMENTED, Json(error("The Claude (Subscription) proxy does not support embeddings. Configure a separate embedding source (OpenAI, Google, or local).", "not_supported"))).into_response()
}
fn cli() -> Option<PathBuf> {
    let name = PathBuf::from(variable("CLAUDE_SUBSCRIPTION_CLAUDE_PATH").unwrap_or_else(|| (if cfg!(windows) { "claude.cmd" } else { "claude" }).into()));
    let executable = |p: &Path| {
        let Ok(m) = p.metadata() else { return false; };
        #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; if m.permissions().mode() & 0o111 == 0 { return false; } }
        m.is_file()
    };
    let lookup = |p: PathBuf| {
        if executable(&p) { return std::path::absolute(p).ok(); }
        #[cfg(windows)]
        if p.extension().is_none() {
            for ext in variable("PATHEXT").unwrap_or_else(|| ".EXE;.CMD;.BAT;.COM".into()).split(';') {
                let file = p.with_extension(ext.trim_start_matches('.'));
                if executable(&file) { return std::path::absolute(file).ok(); }
            }
        }
        None
    };
    if name.components().count() > 1 { return lookup(name); }
    // On Windows, a stray unmatched quote in PATH breaks std::env::split_paths for all subsequent entries.
    #[cfg(windows)]
    {
        if let Some(raw_path) = variable("PATH") {
            for entry in raw_path.split(';') {
                let dir = entry.trim().trim_matches('"');
                if !dir.is_empty() {
                    if let Some(found) = lookup(Path::new(dir).join(&name)) {
                        return Some(found);
                    }
                }
            }
        }
        if let Some(appdata) = variable("APPDATA") {
            if let Some(found) = lookup(Path::new(&appdata).join("npm").join(&name)) {
                return Some(found);
            }
        }
        if let Some(home) = dirs::home_dir() {
            for candidate in [home.join(".local/bin/claude.exe"), home.join(".claude/local/claude.exe")] {
                if let Some(found) = lookup(candidate) {
                    return Some(found);
                }
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        env::split_paths(&env::var_os("PATH")?).find_map(|dir| lookup(dir.join(&name)))
    }
}
fn credentials() -> Option<PathBuf> {
    variable("CLAUDE_CONFIG_DIR").map(PathBuf::from).or_else(|| dirs::home_dir().map(|p| p.join(".claude"))).map(|p| p.join(".credentials.json"))
}
async fn status() -> Response {
    let start = Instant::now();
    let ok = cli().is_some();
    let source = if variable("CLAUDE_CONFIG_DIR").is_some() { "CLAUDE_CONFIG_DIR" } else { "home" };
    let creds = credentials().and_then(|p| read_json(&p).ok()).unwrap_or_default();
    let oauth = &creds["claudeAiOauth"];
    let credential = if truthy(oauth) {
        let expires = oauth["expiresAt"].as_i64().or_else(|| oauth["expiresAt"].as_str()?.parse().ok()).unwrap_or_default();
        json!({"present":true,"source":source,"expiresAt":expires,"expired":expires>0 && expires<now(),"subscriptionType":oauth["subscriptionType"].as_str().unwrap_or("unknown"),"hasRefreshToken":truthy(&oauth["refreshToken"])})
    } else { json!({"present":false,"source":source}) };
    let mut body = json!({"ok":ok,"plugin":"claude-subscription","version":"2.2.0","sdk":if ok {"loaded"} else {"unavailable"},"sdkVersion":"native-cli","credential":credential,"note":NOTE,"latencyMs":start.elapsed().as_millis() as u64});
    if !ok { body["message"] = json!(CLI_MISSING); }
    (if ok { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE }, Json(body)).into_response()
}

fn private_file(path: &Path, write: impl FnOnce(&mut fs::File) -> Result<()>) -> Result<()> {
    let mut opts = fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)] { use std::os::unix::fs::OpenOptionsExt; opts.mode(0o600); }
    let mut f = opts.open(path)?;
    if let Err(e) = write(&mut f).and_then(|()| Ok(f.sync_all()?)) { drop(f); let _ = fs::remove_file(path); return Err(e); }
    Ok(())
}
impl Claude {
    async fn refresh(&self) -> bool {
        let cell = self.refresh.lock().clone();
        let ok = *cell.get_or_init(|| async { self.exchange().await.is_ok() }).await;
        let mut current = self.refresh.lock();
        if Arc::ptr_eq(&cell, &current) { *current = Default::default(); }
        ok
    }
    async fn exchange(&self) -> Result<()> {
        let path = credentials().context("No credentials directory")?;
        let initial = read_json(&path)?;
        let token = initial["claudeAiOauth"]["refreshToken"].as_str().filter(|s| !s.is_empty()).context("No refresh token")?.to_owned();
        let data: Value = self.http.post("https://platform.claude.com/v1/oauth/token").timeout(Duration::from_secs(15))
            .json(&json!({"grant_type":"refresh_token","client_id":"9d1c250a-e61b-44d9-88ed-5944d1962f5e","refresh_token":token}))
            .send().await?.error_for_status()?.json().await?;
        let mut latest = read_json(&path).unwrap_or(initial);
        let oauth = latest.get_mut("claudeAiOauth").and_then(Value::as_object_mut).context("No OAuth record")?;
        if oauth.get("refreshToken").and_then(Value::as_str).is_some_and(|s| !s.is_empty() && s != token) { return Ok(()); }
        if !data["access_token"].is_null() { oauth.insert("accessToken".into(), data["access_token"].clone()); }
        oauth.insert("refreshToken".into(), if data["refresh_token"].is_null() { json!(token) } else { data["refresh_token"].clone() });
        oauth.insert("expiresAt".into(), if data["expires_at"].is_null() { json!(now().saturating_add(data["expires_in"].as_i64().filter(|v| *v != 0).unwrap_or(8*3600).saturating_mul(1000))) } else { data["expires_at"].clone() });
        let tmp = path.with_file_name(format!(".credentials.json.{}.tmp", Uuid::new_v4()));
        private_file(&tmp, |f| Ok(serde_json::to_writer_pretty(f, &latest)?))?;
        if let Err(e) = fs::rename(&tmp, path) { let _ = fs::remove_file(tmp); return Err(e.into()); }
        Ok(())
    }
    async fn usage(&self) -> Option<Value> {
        let mut cache = self.quota.lock().await;
        if let Some((at,v)) = &*cache && at.elapsed() < Duration::from_secs(30) { return Some(v.clone()); }
        for attempt in 0..2 {
            let creds = read_json(&credentials()?).ok()?;
            let token = creds["claudeAiOauth"]["accessToken"].as_str().filter(|t| !t.is_empty())?;
            let res = self.http.get("https://api.anthropic.com/api/oauth/usage").bearer_auth(token).header("anthropic-beta", "oauth-2025-04-20").header("accept", "application/json").timeout(Duration::from_secs(10)).send().await.ok()?;
            if res.status() == StatusCode::UNAUTHORIZED && attempt == 0 && self.refresh().await { continue; }
            let raw = res.error_for_status().ok()?.json::<Value>().await.ok()?;
            let snapshot = quota_snapshot(&raw);
            *cache = Some((Instant::now(), snapshot.clone()));
            return Some(snapshot);
        }
        None
    }
}
fn quota_snapshot(raw: &Value) -> Value {
    let mut windows = vec![];
    for k in ["five_hour","seven_day","seven_day_opus","seven_day_sonnet","seven_day_fable","seven_day_oauth_apps"] {
        let w = &raw[k];
        let utilization = w["utilization"].as_f64().map(|n| n.max(0.)/100.);
        let resets = w["resets_at"].as_str().and_then(|s| DateTime::parse_from_rfc3339(s).ok()).map(|d| d.timestamp_millis()).filter(|n| *n != 0);
        if utilization.is_some() || resets.is_some() { windows.push(json!({"type":k,"utilization":utilization,"resetsAt":resets})); }
    }
    let x = &raw["extra_usage"];
    let value = |k: &str, d: Value| x.get(k).filter(|v| !v.is_null()).cloned().unwrap_or(d);
    let extra = truthy(x).then(|| json!({"isEnabled":truthy(&x["is_enabled"]),"monthlyLimit":value("monthly_limit",json!(0)),"usedCredits":value("used_credits",json!(0)),"currency":value("currency",json!("USD"))}));
    json!({"ok":true,"windows":windows,"extraUsage":extra,"fetchedAt":now()})
}
async fn quota(State(c): State<Arc<Claude>>) -> Response {
    match c.usage().await { Some(v) => Json(v).into_response(), None => (StatusCode::SERVICE_UNAVAILABLE,Json(json!({"ok":false,"message":"Quota unavailable (no OAuth credentials or upstream error)."}))).into_response() }
}

// id, display name, base context, supports 1M alias, adaptive-only
const CATALOG: &[(&str, &str, u32, bool, bool)] = &[
    ("claude-opus-5-5", "Claude Opus 5.5", 1000000, true, true),
    ("claude-sonnet-5-5", "Claude Sonnet 5.5", 1000000, true, true),
    ("claude-haiku-5-5", "Claude Haiku 5.5", 1000000, true, true),
    ("claude-fable-5-1", "Claude Fable 5.1", 200000, true, true),
    ("claude-fable-5", "Claude Fable 5", 200000, true, true),
    ("claude-opus-5", "Claude Opus 5", 200000, true, true),
    ("claude-opus-4-8", "Claude Opus 4.8", 200000, true, true),
    ("claude-opus-4-7", "Claude Opus 4.7", 200000, true, true),
    ("claude-opus-4-6", "Claude Opus 4.6", 200000, true, false),
    ("claude-sonnet-5", "Claude Sonnet 5", 1000000, true, true),
    ("claude-sonnet-4-6", "Claude Sonnet 4.6", 200000, true, false),
    ("claude-opus-4-5", "Claude Opus 4.5", 200000, false, false),
    ("claude-sonnet-4-5", "Claude Sonnet 4.5", 200000, false, false),
    ("claude-haiku-4-5", "Claude Haiku 4.5", 200000, false, false),
];
async fn models() -> Json<Value> {
    let mut data = Vec::new();
    for &(id,name,context,extended,_) in CATALOG {
        let row = |id: &str,name: &str,ctx| json!({"id":id,"object":"model","created":0,"owned_by":"anthropic","display_name":name,"context_window":ctx});
        data.push(row(id,name,context));
        if extended { data.push(row(&format!("{id}[1m]"), &format!("{name} (1M context)"),1000000)); }
    }
    Json(json!({"object":"list","data":data}))
}
struct Model { requested: String, base: String, tier: &'static str, extended: bool, adaptive: bool }
impl Model {
    fn parse(raw: &str) -> Self {
        static ADAPTIVE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"claude-opus-(?:4-(?:[7-9]|[0-9]{2,})|[5-9]|[0-9]{2,})|claude-(?:sonnet|haiku)-(?:[5-9]|[0-9]{2,})").unwrap());
        let requested = raw.trim();
        let base = requested.strip_suffix("[1m]").unwrap_or(requested);
        let low = base.to_ascii_lowercase();
        let normal = low.replace('.', "-");
        let entry = CATALOG.iter().find(|r| r.0 == normal);
        let tier = if low.contains("fable") || low.contains("mythos") {"fable"} else if low.contains("opus") {"opus"} else if low.contains("haiku") {"haiku"} else {"sonnet"};
        Self { requested: requested.into(), base: entry.map_or(base, |r| r.0).into(), tier,
            extended: base != requested && entry.is_none_or(|r| r.3), adaptive: entry.map_or_else(|| tier == "fable" || ADAPTIVE.is_match(&low), |r| r.4) }
    }
    fn guard(&self, served: &Value) -> Result<()> {
        if let Some(s) = served.as_str().filter(|s| !s.is_empty()) && self.tier == "fable" {
            let low = s.to_ascii_lowercase();
            if !low.contains("fable") && !low.contains("mythos") { bail!("Model substitution refused: you requested {} but the upstream resolved to {s}. Fable may be temporarily unavailable on your plan — pick another model explicitly instead of being silently switched. (served-model guard)", self.requested); }
        }
        Ok(())
    }
}

struct Settings {
    effort: Option<String>, thinking: &'static str, budget: Option<u64>, cap: Option<u64>,
    show: bool, identity: bool, resume: bool, stops: Vec<String>,
}
impl Settings {
    fn parse(b: &Value, model: &Model) -> Self {
        let ns = &b["claude_subscription"];
        let positive = |v: &Value| v.as_f64().filter(|n| *n > 0.).map(|n| n.floor() as u64);
        let cap = positive(&b["max_tokens"]).or_else(|| positive(&b["max_completion_tokens"])).filter(|n| *n > 0);
        let effort = [&ns["effort"], &b["reasoning_effort"], &b["reasoning"]["effort"]].into_iter().filter_map(Value::as_str).find(|s| matches!(*s,"low"|"medium"|"high"|"xhigh"|"max")).map(str::to_owned);
        let thinking = if model.adaptive { "adaptive" } else if ns["thinking"] == "off" || cap.is_some_and(|n| n < 2048) { "disabled" } else if ns["thinking"] == "on" { "enabled" } else { "adaptive" };
        let budget = positive(&ns["thinking_budget"]).filter(|n| *n > 0 && thinking == "enabled").map(|n| n.min(cap.unwrap_or(u64::MAX).saturating_sub(512)).max(1024));
        let stops = b["stop"].as_str().into_iter().chain(array(&b["stop"]).iter().filter_map(Value::as_str)).filter(|s| !s.is_empty()).take(16).map(str::to_owned).collect();
        Self { effort, cap, thinking, budget, stops, show: ns["show_reasoning"] != false, identity: ns["identity_mode"] == true,
            resume: ns["use_resume"] != false && !matches!(variable("CLAUDE_SUBSCRIPTION_USE_RESUME").unwrap_or_default().to_ascii_lowercase().as_str(), "0"|"false"|"no"|"off") }
    }
}
struct Scanner<'a> { stops: &'a [String], hold: usize, tail: String, done: bool }
impl<'a> Scanner<'a> {
    fn new(stops: &'a [String]) -> Self { Self { stops, hold: stops.iter().map(|s| s.encode_utf16().count()).max().unwrap_or(0).saturating_sub(1), tail: String::new(), done: false } }
    fn feed(&mut self, text: &str) -> String {
        if self.done { return String::new(); }
        self.tail.push_str(text);
        if let Some(i) = self.stops.iter().filter_map(|s| self.tail.find(s.as_str())).min() {
            self.tail.truncate(i); self.done = true; return std::mem::take(&mut self.tail);
        }
        let mut keep = self.hold;
        let mut i = self.tail.len();
        for (off, ch) in self.tail.char_indices().rev() {
            if keep == 0 { break; }
            i = off; keep = keep.saturating_sub(ch.len_utf16());
        }
        self.tail.drain(..i).collect()
    }
}
fn text(v: &Value) -> String {
    if let Some(s) = v.as_str() { return s.into(); }
    array(v).iter().filter(|p| p["type"] == "text").filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n")
}
fn images(m: &Value) -> bool { array(&m["content"]).iter().any(|p| p["type"] == "image_url") }
fn user_content(m: &Value) -> Value {
    static IMAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^data:(image/[^;]+);base64,([A-Za-z0-9+/]+=*)$").unwrap());
    let t = text(&m["content"]);
    if m["role"] == "tool" { return json!([{"type":"tool_result","tool_use_id":m["tool_call_id"].as_str().unwrap_or(""),"content":t}]); }
    let mut parts = array(&m["content"]).iter().filter(|p| p["type"] == "image_url").filter_map(|p| IMAGE.captures(p["image_url"]["url"].as_str()?)).map(|c| json!({"type":"image","source":{"type":"base64","media_type":&c[1],"data":&c[2]}})).collect::<Vec<_>>();
    if parts.is_empty() { return json!(t); }
    if !t.is_empty() { parts.push(json!({"type":"text","text":t})); }
    Value::Array(parts)
}
fn fold(turns: &[&Value]) -> Value {
    let mut lines = vec![];
    for m in turns {
        let t = text(&m["content"]);
        if !t.trim().is_empty() { lines.push(format!("{}: {}", if m["role"] == "user" {"User"} else {"Assistant"}, t.trim())); }
    }
    if lines.is_empty() { lines.push("User: [Start]".into()); }
    json!(lines.join("\n\n"))
}
fn prefill(m: &Value) -> Value {
    let t = text(&m["content"]);
    let t = t.trim_end().replace("</assistant_prefill>", "&lt;/assistant_prefill&gt;");
    if t.is_empty() { return json!("Continue the assistant's reply."); }
    json!(format!("Continue the assistant's reply as if it already began with the prefill below.\nThe prefill is already part of the assistant message, so do not repeat it.\nStart with the very next text that should follow it, preserving the same voice, format, and momentum.\n\n<assistant_prefill>\n{t}\n</assistant_prefill>"))
}
fn uuid() -> String { Uuid::new_v4().to_string() }
fn short_id(prefix: &str) -> String { format!("{prefix}_{}", &Uuid::new_v4().simple().to_string()[..24]) }
fn history_entry(m: &Value, model: &str, cwd: &Path, session: &str, parent: &Value) -> Option<Value> {
    let t = text(&m["content"]);
    let assistant = m["role"] == "assistant";
    let calls = array(&m["tool_calls"]);
    if m["role"] != "tool" && t.trim().is_empty() && !images(m) && !(assistant && !calls.is_empty()) { return None; }
    let mut e = json!({"parentUuid":parent,"isSidechain":false,"uuid":uuid(),"timestamp":Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis,true),"userType":"external","entrypoint":"cli","cwd":cwd,"sessionId":session,"version":"native-cli","gitBranch":""});
    if assistant {
        let mut blocks = vec![];
        if !t.is_empty() || calls.is_empty() { blocks.push(json!({"type":"text","text":t})); }
        for c in calls {
            let input = c["function"]["arguments"].as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()).filter(Value::is_object).unwrap_or_else(|| json!({}));
            let mut b = json!({"type":"tool_use","name":c["function"]["name"].as_str().unwrap_or("unknown"),"input":input});
            if let Some(id) = c.get("id") { b["id"] = id.clone(); } blocks.push(b);
        }
        e["type"] = json!("assistant"); e["requestId"] = json!(short_id("req"));
        e["message"] = json!({"model":model,"id":short_id("msg"),"type":"message","role":"assistant","content":blocks,"stop_reason":if calls.is_empty(){"end_turn"}else{"tool_use"},"stop_sequence":null,"usage":{"input_tokens":0,"output_tokens":0}});
    } else {
        e["type"] = json!("user"); e["promptId"] = json!(uuid()); e["permissionMode"] = json!("bypassPermissions");
        e["message"] = json!({"role":"user","content":user_content(m)});
    }
    Some(e)
}
struct Transcript(PathBuf);
impl Drop for Transcript { fn drop(&mut self) { let _ = fs::remove_file(&self.0); } }
fn prepare(turns: &[&Value], cwd: &Path, model: &str, resume: bool) -> (Value, Option<Transcript>) {
    if resume && let Some((&last, previous)) = turns.split_last() {
        let session = uuid();
        let path = cwd.join(format!("{session}.jsonl"));
        let mut parent = Value::Null;
        let mut entries = previous.iter().filter_map(|m| {
            let entry = history_entry(m, model, cwd, &session, &parent)?; parent = entry["uuid"].clone(); Some(entry)
        }).peekable();
        if entries.peek().is_some() {
            if private_file(&path, |f| {
                for e in entries { serde_json::to_writer(&mut *f, &e)?; f.write_all(b"\n")?; } Ok(())
            }).is_ok() { return (if last["role"] == "assistant" { prefill(last) } else { user_content(last) }, Some(Transcript(path))); }
        } else if last["role"] != "assistant" && images(last) { return (user_content(last), None); }
    }
    (fold(turns), None)
}
struct Query {
    exe: PathBuf, model: Model, opts: Settings, api_key: Option<String>, system: String, messages: Vec<Value>, stream: bool,
}
impl Query {
    fn command(&self, extended: bool) -> Command {
        let mut cmd = Command::new(&self.exe);
        let opts = &self.opts;
        cmd.args(["-p", "--output-format", "stream-json", "--input-format", "stream-json", "--include-partial-messages", "--verbose", "--model"])
            .arg(if extended { format!("{}[1m]", self.model.tier) } else { self.model.base.clone() })
            .args(["--permission-mode","bypassPermissions","--allow-dangerously-skip-permissions","--tools","","--disable-slash-commands","--setting-sources","","--no-session-persistence"]);
        cmd.arg("--max-turns").arg(variable("CLAUDE_SUBSCRIPTION_MAX_TURNS").and_then(|s| s.parse::<u32>().ok()).filter(|n| *n > 0).unwrap_or(1).to_string());
        if let Some(e) = &opts.effort { cmd.arg("--effort").arg(e); }
        if !opts.identity || !self.system.is_empty() { cmd.arg(if opts.identity { "--append-system-prompt" } else { "--system-prompt" }).arg(&self.system); }
        // Use the CLI's settings/environment interface, not Agent SDK option names as flags.
        cmd.arg("--settings").arg(json!({"alwaysThinkingEnabled":opts.thinking != "disabled"}).to_string());
        cmd.env_remove("MAX_THINKING_TOKENS").env_remove("CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING");
        if opts.thinking == "disabled" { cmd.env("MAX_THINKING_TOKENS", "0"); }
        if opts.thinking == "enabled" {
            cmd.env("CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING", "1");
            if let Some(n) = opts.budget { cmd.env("MAX_THINKING_TOKENS", n.to_string()); }
        }
        for k in ["ANTHROPIC_API_KEY","ANTHROPIC_AUTH_TOKEN","ANTHROPIC_BASE_URL","ANTHROPIC_MODEL"] { cmd.env_remove(k); }
        for (tier, pin) in [("fable","claude-fable-5-1"),("opus","claude-opus-5"),("sonnet","claude-sonnet-4-6"),("haiku","claude-haiku-4-5")] {
            cmd.env(format!("ANTHROPIC_DEFAULT_{}_MODEL",tier.to_ascii_uppercase()), if tier == self.model.tier { self.model.base.as_str() } else { pin });
        }
        cmd.arg("--strict-mcp-config");
        cmd.env("ENABLE_CLAUDEAI_MCP_SERVERS", "false");
        if let Some(n) = opts.cap { cmd.env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", n.to_string()); }
        if let Some(k) = &self.api_key { cmd.env("ANTHROPIC_API_KEY", k); }
        cmd.kill_on_drop(true).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd
    }
}

fn map_usage(v: &Value) -> Option<Value> {
    if v.is_null() { return None; }
    let n = |k: &str| v[k].as_u64().unwrap_or_default();
    let (read, create, output) = (n("cache_read_input_tokens"), n("cache_creation_input_tokens"), n("output_tokens"));
    let input = n("input_tokens").saturating_add(read).saturating_add(create);
    Some(json!({"prompt_tokens":input,"completion_tokens":output,"total_tokens":input.saturating_add(output),"prompt_tokens_details":{"cached_tokens":read,"cache_creation_tokens":create}}))
}
fn expired(s: &str) -> bool {
    ["oauth token has expired","token_expired","invalid_token","not logged in","authentication expired","authentication_failed"].iter().any(|w| s.contains(w)) || (s.contains("401") && ["authentication","unauthorized","invalid"].iter().any(|w| s.contains(w)))
}
enum Piece { Text(String), Reason(String), Done(Option<Value>) }
struct AbortTask(JoinHandle<String>);
impl Drop for AbortTask { fn drop(&mut self) { self.0.abort(); } }
fn attempt<'a>(q: &'a Query, c: &'a Claude, extended: bool, resume: bool) -> BoxStream<'a, Result<Piece>> {
    Box::pin(async_stream::try_stream! {
        let mut cmd = q.command(extended);
        let cwd = fs::create_dir_all(&c.scratch).and_then(|_| std::path::absolute(&c.scratch)).ok();
        if let Some(cwd) = &cwd { cmd.current_dir(cwd); }
        let turns = q.messages.iter().filter(|m| m["role"] != "system").collect::<Vec<_>>();
        let (prompt, transcript) = match &cwd { Some(path) => prepare(&turns, path, &q.model.base, resume), None => (fold(&turns), None) };
        if let Some(t) = &transcript { cmd.arg("--resume").arg(&t.0); }
        let mut child = cmd.spawn().context("Failed to start Claude CLI")?;
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        let stderr = child.stderr.take().unwrap();
        let mut diagnostic = AbortTask(tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut reader = BufReader::new(stderr);
            let mut buf = [0; 4096]; let mut tail = Vec::new();
            while let Ok(n) = reader.read(&mut buf).await { if n == 0 { break; } tail.extend_from_slice(&buf[..n]); let excess = tail.len().saturating_sub(8192); tail.drain(..excess); }
            String::from_utf8_lossy(&tail).trim().to_owned()
        }));
        let window = Duration::from_secs(if q.stream { 90 } else { 600 });
        let mut deadline = Instant::now() + window;
        let mut input = serde_json::to_vec(&json!({"type":"user","message":{"role":"user","content":prompt},"parent_tool_use_id":null}))?;
        input.push(b'\n');
        timeout_at(deadline, stdin.write_all(&input)).await.context("Claude CLI input deadline exceeded")??;
        drop(stdin);
        let mut scanner = Scanner::new(&q.opts.stops);
        let mut saw_reason = false;
        let mut usage = None;
        loop {
            let line = timeout_at(deadline, stdout.next_line()).await.context("Claude CLI output deadline exceeded")??;
            let Some(line) = line else {
                let exit = timeout_at(deadline, child.wait()).await??;
                if !exit.success() {
                    let detail = timeout_at(deadline, &mut diagnostic.0).await.ok().and_then(Result::ok).unwrap_or_default();
                    Err(anyhow!("Claude CLI exited with {exit}: {detail}"))?;
                }
                break;
            };
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue; };
            if q.stream { deadline = Instant::now() + window; }
            let msg = &v["message"];
            let main = !truthy(&v["parent_tool_use_id"]);
            match v["type"].as_str() {
                Some("system") if v["subtype"] == "init" => q.model.guard(&v["model"] )?,
                Some("stream_event") if q.stream && main && v["event"]["type"] == "content_block_delta" => {
                    let d = &v["event"]["delta"];
                    if d["type"] == "text_delta" && let Some(s) = d["text"].as_str() {
                        let emit = scanner.feed(s); if !emit.is_empty() { yield Piece::Text(emit); }
                        if scanner.done { break; }
                    } else if d["type"] == "thinking_delta" && q.opts.show && let Some(s) = d["thinking"].as_str().filter(|s| !s.is_empty()) {
                        saw_reason = true; yield Piece::Reason(s.into());
                    }
                }
                Some("assistant") => {
                    if main { q.model.guard(&msg["model"])?; }
                    let blocks = array(&msg["content"]);
                    if truthy(&v["error"]) {
                        let t = blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join(" ");
                        let code = js_string(&v["error"]);
                        Err(anyhow!(code.clone()).context(if t.is_empty() { format!("assistant error: {code}") } else { t }))?;
                    }
                    for b in blocks {
                        if !q.stream && b["type"] == "text" && let Some(t) = b["text"].as_str() {
                            let emit = scanner.feed(t); if !emit.is_empty() { yield Piece::Text(emit); }
                            if scanner.done { break; }
                        } else if q.opts.show && !saw_reason && b["type"] == "thinking" && let Some(s) = b["thinking"].as_str().filter(|s| !s.is_empty()) { yield Piece::Reason(s.into()); }
                    }
                }
                Some("result") => {
                    if v["subtype"] != "success" || v["is_error"] == true {
                        let mut detail = array(&v["errors"]).iter().map(js_string).collect::<Vec<_>>().join("; ");
                        if detail.is_empty() { detail = v["result"].as_str().unwrap_or("").into(); }
                        let reason = v["subtype"].as_str().unwrap_or("error");
                        Err(anyhow!("Claude (Subscription) request failed ({reason}){}", if detail.is_empty() { String::new() } else { format!(" — {detail}") }))?;
                    }
                    usage = map_usage(&v["usage"]); break;
                }
                _ => ()
            }
        }
        drop(child); drop(transcript);
        if !scanner.tail.is_empty() { yield Piece::Text(scanner.tail); }
        yield Piece::Done(usage);
    })
}
fn generate(q: Query, c: Arc<Claude>) -> BoxStream<'static, Result<Piece>> {
    Box::pin(async_stream::try_stream! {
        let mut extended = q.model.extended && c.cooldown_until.load(Ordering::Relaxed) <= now();
        let mut refreshed = false;
        let mut retries = 0;
        let mut resume = q.opts.resume;
        loop {
            let mut run = attempt(&q, &c, extended, resume);
            let mut emitted = false;
            let err = loop {
                let ev = tokio::select! { biased; _ = crate::stopped(c.stop.clone()) => Some(Err(anyhow!("Claude listener stopped"))), ev = run.next() => ev };
                match ev { Some(Ok(p)) => { emitted = true; yield p; }, Some(Err(e)) => break e, None => return }
            };
            drop(run);
            let classifier = format!("{err:#}").to_ascii_lowercase();
            if !emitted && !classifier.ends_with("(served-model guard)") && !*c.stop.borrow() {
                if extended && ((classifier.contains("extra usage") && classifier.contains("1m")) || classifier.contains("out of extra usage")) {
                    extended = false; c.cooldown_until.store(now() + 3600000, Ordering::Relaxed); continue;
                }
                if !refreshed && expired(&classifier) { refreshed = true; if c.refresh().await { continue; } }
                if retries < 2 && ["429","rate limit","too many requests"].iter().any(|w| classifier.contains(w)) {
                    retries += 1; extended = false; sleep(Duration::from_secs(retries)).await; continue;
                }
                if resume && classifier.contains("no conversation found") { resume = false; continue; }
            }
            let hint = if expired(&err.to_string().to_ascii_lowercase()) { " — run `claude login` on the SillyTavern host, then retry." } else { "" };
            Err(anyhow!("{err}{hint}"))?;
        }
    })
}
fn base36(mut n: u64) -> String {
    let mut digits = vec![];
    loop { digits.push(char::from_digit((n%36) as u32, 36).unwrap()); n /= 36; if n == 0 { break; } }
    digits.into_iter().rev().collect()
}
async fn chat(State(c): State<Arc<Claude>>, headers: HeaderMap, Json(mut b): Json<Value>) -> Response {
    if array(&b["messages"]).is_empty() || !truthy(&b["model"]) { return (StatusCode::BAD_REQUEST, Json(error("messages[] (non-empty) and model are required", "invalid_request_error"))).into_response(); }
    let Some(exe) = cli() else { return (StatusCode::INTERNAL_SERVER_ERROR, Json(error(CLI_MISSING, "sdk_unavailable"))).into_response(); };
    let model = Model::parse(&js_string(&b["model"]));
    let opts = Settings::parse(&b, &model);
    let api_key = headers.get("authorization").and_then(|v| v.to_str().ok()).and_then(|s| s.split_once(char::is_whitespace)).filter(|(scheme,_)| scheme.eq_ignore_ascii_case("bearer")).map(|(_,key)| key.trim()).filter(|s| s.get(..7).is_some_and(|k| k.eq_ignore_ascii_case("sk-ant-"))).map(str::to_owned);
    let stream = b["stream"] != false;
    let messages = std::mem::take(b["messages"].as_array_mut().unwrap());
    let system = messages.iter().filter(|m| m["role"] == "system").map(|m| text(&m["content"])).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n\n");
    let time = now() as u64;
    let id = format!("chatcmpl-{}-{}", base36(time), &Uuid::new_v4().simple().to_string()[..8]);
    let shell = json!({"id":id,"object":if stream {"chat.completion.chunk"} else {"chat.completion"},"created":time/1000,"model":model.requested});
    let mut pieces = generate(Query { exe, model, opts, api_key, system, messages, stream }, c);
    let fail = |e| (StatusCode::INTERNAL_SERVER_ERROR, Json(error(e, "server_error"))).into_response();
    if !stream {
        let (mut text, mut reason) = (String::new(),String::new());
        let mut res = shell;
        while let Some(p) = pieces.next().await { match p {
            Ok(Piece::Text(s)) => text += &s, Ok(Piece::Reason(s)) => reason += &s,
            Ok(Piece::Done(usage)) => { if let Some(v) = usage { res["usage"] = v; } break; }, Err(e) => return fail(e),
        } }
        let mut msg = json!({"role":"assistant","content":text}); if !reason.is_empty() { msg["reasoning_content"] = json!(reason); }
        res["choices"] = json!([{"index":0,"message":msg,"finish_reason":"stop"}]);
        return Json(res).into_response();
    }
    let first = match pieces.next().await { Some(Ok(v)) => v, Some(Err(e)) => return fail(e), None => Piece::Done(None) };
    let body = async_stream::stream! {
        let chunk = |delta: Value, finish: Option<&str>, usage: Option<Value>| {
            let mut v = shell.clone(); v["choices"] = json!([{"index":0,"delta":delta,"finish_reason":finish}]);
            if let Some(u) = usage { v["usage"] = u; } format!("data: {v}\n\n")
        };
        yield Ok::<_, Infallible>(chunk(json!({"role":"assistant","content":""}),None,None));
        let mut event = Some(Ok(first));
        while let Some(p) = event {
            match p {
                Ok(Piece::Text(s)) => yield Ok(chunk(json!({"content":s}),None,None)),
                Ok(Piece::Reason(s)) => yield Ok(chunk(json!({"reasoning_content":s}),None,None)),
                Ok(Piece::Done(u)) => { yield Ok(chunk(json!({}),Some("stop"),u)); break; }
                Err(e) => { yield Ok(format!("data: {}\n\n",error(e,"server_error"))); break; }
            }
            event = pieces.next().await;
        }
        yield Ok("data: [DONE]\n\n".to_owned());
    };
    ([("content-type","text/event-stream"),("cache-control","no-cache"),("connection","keep-alive")], Body::from_stream(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn catalog_and_model_resolution() {
        let list = models().await.0;
        assert_eq!(array(&list["data"]).len(), 25);
        assert_eq!(list["data"][1]["id"], "claude-opus-5-5[1m]");
        let m = Model::parse(" CLAUDE-OPUS-4.8[1m] ");
        assert_eq!(m.base, "claude-opus-4-8"); assert!(m.extended && m.adaptive);
        assert!(!Model::parse("claude-haiku-4-5[1m]").extended);
        assert!(Model::parse("mythos").guard(&json!("opus")).is_err());
    }
    #[test]
    fn request_options_preserve_billing_and_cap_boundaries() {
        let model = Model::parse("claude-opus-4-6[1m]");
        let mut b = json!({"reasoning_effort":"high","max_tokens":2047,"claude_subscription":{"effort":"HIGH","thinking":"on","thinking_budget":8000,"use_resume":false,"identity_mode":true,"show_reasoning":false}});
        assert_eq!(Settings::parse(&b, &model).thinking, "disabled");
        b["max_tokens"] = json!(2048);
        let opts = Settings::parse(&b, &model);
        assert_eq!(opts.budget, Some(1536)); assert_eq!(opts.effort.as_deref(), Some("high"));
        assert!(!opts.resume && !opts.show && opts.identity);
        let q = Query { model, opts, api_key: None, system: "system".into(), messages: vec![], stream: true, exe: "claude".into() };
        let cmd = q.command(true);
        let args: Vec<_> = cmd.as_std().get_args().filter_map(|s| s.to_str()).collect();
        assert!(args.windows(2).any(|w| w == ["--model", "opus[1m]"]));
        assert!(args.windows(2).any(|w| w == ["--append-system-prompt", "system"]));
        let env: std::collections::HashMap<_,_> = cmd.as_std().get_envs().filter_map(|(k,v)| Some((k.to_str()?,v.and_then(|s| s.to_str())))).collect();
        assert_eq!(env["ANTHROPIC_API_KEY"], None);
        assert_eq!(env["ANTHROPIC_DEFAULT_OPUS_MODEL"], Some("claude-opus-4-6"));
    }
    #[test]
    fn quota_windows_keep_order_and_nulls() {
        let value = quota_snapshot(&json!({"seven_day":{"resets_at":"2024-01-01T00:00:00Z"},"five_hour":{"utilization":125},"seven_day_opus":{},"extra_usage":{"is_enabled":true,"monthly_limit":50}}));
        assert_eq!(value["windows"],json!([{"type":"five_hour","utilization":1.25,"resetsAt":null},{"type":"seven_day","utilization":null,"resetsAt":1704067200000_i64}]));
        assert_eq!(value["extraUsage"],json!({"isEnabled":true,"monthlyLimit":50,"usedCredits":0,"currency":"USD"}));
    }
    #[test]
    fn stops_usage_and_versions() {
        let stops = vec!["STOP".to_owned()]; let mut scan = Scanner::new(&stops);
        let a = scan.feed("olé ST"); let b = scan.feed("OPnever");
        assert_eq!(a + &b, "olé "); assert!(scan.done && scan.tail.is_empty());
        let u = map_usage(&json!({"input_tokens":2,"output_tokens":3,"cache_read_input_tokens":5,"cache_creation_input_tokens":7})).unwrap();
        assert_eq!(u["total_tokens"], 17);
        assert!(newer("2.10-beta", "2.9.9")); assert!(!newer("2.2", "2.2.0"));
    }
}
