use std::{collections::HashMap, io, path::PathBuf, process::Stdio, sync::Arc, time::Duration};

use axum::{Extension, Json, Router, extract::{DefaultBodyLimit, Path, State}, http::{HeaderMap, HeaderName, HeaderValue, StatusCode}, response::{IntoResponse, Response}, routing::{delete, get, post}};
use futures::{StreamExt, stream::BoxStream};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use st_core::{AppState, StBody, UserContext, util::atomic_write_json_pretty};
use tokio::{io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines}, process::{Child, ChildStdin, ChildStdout, Command}, sync::{Mutex, watch}, time::{sleep, timeout}};
use url::Url;

const VERSION: &str = "2025-06-18";
const WAIT: Duration = Duration::from_secs(60);
type Api = Result<Json<Value>, Error>;
type Tenant = Arc<Mutex<HashMap<String, Peer>>>;
type User = Extension<UserContext>;
type Service = State<Arc<Mcp>>;

pub(super) struct Mcp {
    http: Client,
    users: parking_lot::Mutex<HashMap<String, Tenant>>,
    stop: watch::Receiver<bool>,
}

pub(super) fn init(http: Client, signal: watch::Receiver<bool>) -> (Router<AppState>, Arc<Mcp>) {
    let state = Arc::new(Mcp { http, users: Default::default(), stop: signal });
    let router = Router::new()
        .route("/servers", get(servers).post(add))
        .route("/servers/disabled", post(disabled_servers))
        .route("/servers/{name}", delete(remove))
        .route("/servers/{name}/start", post(start))
        .route("/servers/{name}/stop", post(stop))
        .route("/servers/{name}/list-tools", get(list_tools))
        .route("/servers/{name}/disabled-tools", post(disabled_tools))
        .route("/servers/{name}/reload-tools", post(reload_tools))
        .route("/servers/{name}/call-tool", post(call_tool))
        .route("/open-settings", post(open_settings))
        .layer(DefaultBodyLimit::max(200 * 1024 * 1024))
        .with_state(state.clone());
    (router, state)
}

impl Mcp {
    fn tenant(&self, user: &UserContext) -> Result<Tenant, Error> {
        let mut users = self.users.lock();
        if *self.stop.borrow() { return Err(Error::new(StatusCode::SERVICE_UNAVAILABLE, "Plugin stopped")); }
        Ok(users.entry(user.profile.handle.clone()).or_default().clone())
    }

    async fn bounded<T>(&self, op: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
        tokio::select! {
            biased;
            _ = crate::stopped(self.stop.clone()) => Err(Error::rpc(-32000, "Plugin stopped", None)),
            value = timeout(WAIT, op) => value.map_err(|_| Error::rpc(-32001, "Request timed out", None))?,
        }
    }

    pub(super) async fn shutdown(&self) {
        let tenants = std::mem::take(&mut *self.users.lock());
        for tenant in tenants.into_values() {
            for peer in tenant.lock().await.drain().map(|(_, p)| p) { peer.close().await; }
        }
    }
}

#[derive(Debug)]
struct Error(StatusCode, Value);
impl Error {
    fn new(status: StatusCode, msg: impl ToString) -> Self { Self(status, json!({"error":msg.to_string()})) }
    fn bad(msg: impl ToString) -> Self { Self::new(StatusCode::BAD_REQUEST, msg) }
    fn internal(msg: impl ToString) -> Self { Self::new(StatusCode::INTERNAL_SERVER_ERROR, msg) }
    fn rpc(code: i64, msg: impl ToString, data: Option<Value>) -> Self {
        let mut e = Self::internal(format!("MCP error {code}: {}", msg.to_string()));
        e.1["code"] = json!(code);
        if let Some(data) = data { e.1["data"] = data; }
        e
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response { (self.0, Json(self.1)).into_response() }
}
impl From<io::Error> for Error { fn from(e: io::Error) -> Self { Self::internal(e) } }
impl From<serde_json::Error> for Error { fn from(e: serde_json::Error) -> Self { Self::internal(e) } }
impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self { Self::rpc(-32000, e.without_url(), None) }
}

// serde_json's default map sorts keys. Keep the submitted server order, including on disk.
mod ordered {
    use super::*;
    use serde::de::{MapAccess, Visitor};
    pub fn serialize<S: serde::Serializer>(servers: &[(String, Value)], s: S) -> Result<S::Ok, S::Error> {
        s.collect_map(servers.iter().map(|(k, v)| (k, v)))
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<(String, Value)>, D::Error> {
        struct Entries;
        impl<'de> Visitor<'de> for Entries {
            type Value = Vec<(String, Value)>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("a server dictionary") }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while let Some(kv) = map.next_entry()? { entries.push(kv); }
                Ok(entries)
            }
        }
        d.deserialize_map(Entries)
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Settings {
    #[serde(with = "ordered")]
    mcp_servers: Vec<(String, Value)>,
    disabled_tools: Value,
    disabled_servers: Value,
    cached_tools: Value,
    #[serde(flatten)]
    other: serde_json::Map<String, Value>,
}
impl Settings {
    fn path(user: &UserContext) -> PathBuf { user.directories.root.join("mcp_settings.json") }
    fn read(user: &UserContext) -> Result<Self, Error> {
        let path = Self::path(user);
        let (mut s, create): (Self, _) = match std::fs::read(&path) {
            Ok(bytes) => (serde_json::from_slice(&bytes)?, false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (Self::default(), true),
            Err(e) => return Err(e.into()),
        };
        for (v, default) in [(&mut s.disabled_tools, json!({})), (&mut s.cached_tools, json!({})), (&mut s.disabled_servers, json!([]))] {
            if v.is_null() || *v == false || *v == 0 || *v == "" { *v = default; }
        }
        if !s.disabled_tools.is_object() || !s.cached_tools.is_object() || !s.disabled_servers.is_array() {
            return Err(Error::internal("Invalid MCP settings"));
        }
        if create { s.save(user)?; }
        Ok(s)
    }
    fn save(&self, user: &UserContext) -> Result<(), Error> {
        Ok(atomic_write_json_pretty(&Self::path(user), self)?)
    }
    fn config(&self, name: &str) -> Result<&Value, Error> {
        self.mcp_servers.iter().find(|(k, _)| k == name).map(|(_, v)| v)
            .ok_or_else(|| Error::new(StatusCode::NOT_FOUND, "Server not found"))
    }
}
fn array(v: &Value) -> &[Value] { v.as_array().map(Vec::as_slice).unwrap_or_default() }
fn contains(v: &Value, name: &str) -> bool { array(v).iter().any(|v| v == name) }
fn nonempty(v: &Value) -> Option<&str> { v.as_str().filter(|s| !s.is_empty()) }
fn transport(c: &Value) -> &str {
    match &c["type"] {
        Value::Null | Value::Bool(false) => "stdio",
        Value::String(s) if s.is_empty() => "stdio",
        Value::String(s) => s,
        Value::Number(n) if n.as_f64() == Some(0.) => "stdio",
        _ => "invalid",
    }
}
fn ok() -> Api { Ok(Json(json!({}))) }
fn check_spawn(user: &UserContext, c: &Value) -> Result<(), Error> {
    if transport(c) == "stdio" && !user.profile.admin {
        return Err(Error::new(StatusCode::FORBIDDEN, "Only administrators may configure or launch host processes"));
    }
    Ok(())
}

async fn servers(State(m): Service, Extension(u): User) -> Api {
    let tenant = m.tenant(&u)?;
    let peers = tenant.lock().await;
    let s = Settings::read(&u)?;
    let rows = s.mcp_servers.iter().map(|(name, c)| {
        let peer = peers.get(name);
        let mut config = json!({});
        for key in ["args", "command"] { if let Some(v) = c.get(key) { config[key] = v.clone(); } }
        let mut item = json!({"name":name, "isRunning":peer.is_some(), "config":config,
            "disabledTools":array(&s.disabled_tools[name]), "enabled":!contains(&s.disabled_servers, name),
            "cachedTools":array(&s.cached_tools[name])});
        if let Some(caps) = peer.and_then(|p| p.capabilities.as_ref()) { item["capabilities"] = caps.clone(); }
        item
    }).collect();
    Ok(Json(Value::Array(rows)))
}
async fn add(State(m): Service, Extension(u): User, StBody(b): StBody) -> Api {
    let name = nonempty(&b["name"]).ok_or_else(|| Error::bad("Server name is required"))?;
    let c = &b["config"];
    if !c.is_object() { return Err(Error::bad("Server configuration is required")); }
    match transport(c) {
        "stdio" if nonempty(&c["command"]).is_none() => return Err(Error::bad("Server command is required for stdio transport")),
        t @ ("sse" | "streamableHttp") if nonempty(&c["url"]).is_none() => return Err(Error::bad(format!("Server URL is required for {t} transport"))),
        "stdio" | "sse" | "streamableHttp" => (),
        t => return Err(Error::bad(format!("Unsupported transport type: {t}"))),
    }
    check_spawn(&u, c)?;
    let tenant = m.tenant(&u)?;
    let _guard = tenant.lock().await;
    let mut s = Settings::read(&u)?;
    if s.config(name).is_ok() { return Err(Error::new(StatusCode::CONFLICT, format!("Server \"{name}\" already exists"))); }
    s.mcp_servers.push((name.into(), c.clone()));
    s.save(&u)?;
    ok()
}
async fn remove(State(m): Service, Extension(u): User, Path(name): Path<String>) -> Api {
    let tenant = m.tenant(&u)?;
    let mut peers = tenant.lock().await;
    if let Some(p) = peers.remove(&name) { p.close().await; }
    let mut s = Settings::read(&u)?;
    if s.config(&name).is_ok() {
        s.mcp_servers.retain(|(n, _)| n != &name);
        for v in [&mut s.disabled_tools, &mut s.cached_tools] { if let Some(obj) = v.as_object_mut() { obj.remove(&name); } }
        s.save(&u)?;
    }
    ok()
}
async fn disabled_servers(State(m): Service, Extension(u): User, StBody(b): StBody) -> Api {
    if !b["disabledServers"].is_array() { return Err(Error::bad("disabledServers must be an array of server names")); }
    let tenant = m.tenant(&u)?;
    let _guard = tenant.lock().await;
    let mut s = Settings::read(&u)?;
    s.disabled_servers = b["disabledServers"].clone();
    s.save(&u)?;
    ok()
}
async fn disabled_tools(State(m): Service, Extension(u): User, Path(name): Path<String>, StBody(b): StBody) -> Api {
    if !b["disabledTools"].is_array() { return Err(Error::bad("disabledTools must be an array of tool names")); }
    let tenant = m.tenant(&u)?;
    let _guard = tenant.lock().await;
    let mut s = Settings::read(&u)?;
    s.config(&name)?;
    s.disabled_tools[name] = b["disabledTools"].clone();
    s.save(&u)?;
    ok()
}
async fn start(State(m): Service, Extension(u): User, Path(name): Path<String>) -> Api {
    let tenant = m.tenant(&u)?;
    let mut peers = tenant.lock().await;
    let s = Settings::read(&u)?;
    let config = s.config(&name)?;
    if contains(&s.disabled_servers, &name) { return Err(Error::new(StatusCode::FORBIDDEN, "Server is disabled")); }
    check_spawn(&u, config)?;
    if !peers.contains_key(&name) {
        let peer = m.bounded(Peer::connect(&m.http, &name, config)).await.map_err(|e| Error::internal(format!("MCP error -32000: Failed to connect to server: {}", e.1["error"].as_str().unwrap_or("Connection failed"))))?;
        peers.insert(name, peer);
    }
    ok()
}
async fn stop(State(m): Service, Extension(u): User, Path(name): Path<String>) -> Api {
    let tenant = m.tenant(&u)?;
    let mut peers = tenant.lock().await;
    let p = peers.remove(&name).ok_or_else(|| Error::bad("Server is not running"))?;
    p.close().await;
    ok()
}
async fn list_tools(State(m): Service, Extension(u): User, Path(name): Path<String>) -> Api { tools(m, u, name, false).await }
async fn reload_tools(State(m): Service, Extension(u): User, Path(name): Path<String>) -> Api { tools(m, u, name, true).await }
async fn tools(m: Arc<Mcp>, u: UserContext, name: String, reload: bool) -> Api {
    let tenant = m.tenant(&u)?;
    let mut peers = tenant.lock().await;
    let mut s = Settings::read(&u)?;
    let config = s.config(&name)?;
    let mut tools = array(&s.cached_tools[&name]).to_vec();
    if reload || tools.is_empty() {
        let mut temporary = None;
        let p = if let Some(p) = peers.get_mut(&name) { p } else {
            check_spawn(&u, config)?;
            let Ok(p) = m.bounded(Peer::connect(&m.http, &name, config)).await else { return Ok(Json(json!([]))); };
            temporary.insert(p)
        };
        let result = m.bounded(p.request("tools/list", json!({}))).await;
        if let Some(peer) = temporary { peer.close().await; }
        let Ok(res) = result else { return Ok(Json(json!([]))); };
        tools = res.as_ref().map(|r| array(&r["tools"]).to_vec()).unwrap_or_default();
        s.cached_tools[&name] = json!(tools);
        if s.save(&u).is_err() { return Ok(Json(json!([]))); }
    }
    tools.retain(Value::is_object);
    for t in &mut tools { t["_enabled"] = json!(!array(&s.disabled_tools[&name]).contains(&t["name"])); }
    Ok(Json(Value::Array(tools)))
}
async fn call_tool(State(m): Service, Extension(u): User, Path(name): Path<String>, StBody(b): StBody) -> Api {
    let tenant = m.tenant(&u)?;
    let mut peers = tenant.lock().await;
    let p = peers.get_mut(&name).ok_or_else(|| Error::bad("Server is not running"))?;
    let tool = nonempty(&b["toolName"]).ok_or_else(|| Error::bad("Tool name is required"))?;
    let args = &b["arguments"];
    if !(args.is_object() || args.is_array()) { return Err(Error::bad("Tool arguments must be an object")); }
    let s = Settings::read(&u)?;
    if contains(&s.disabled_tools[&name], tool) { return Err(Error::new(StatusCode::FORBIDDEN, "This tool is disabled")); }
    let def = array(&s.cached_tools[&name]).iter().find(|t| t["name"] == tool).ok_or_else(|| Error::new(StatusCode::NOT_FOUND, "Tool not found"))?;
    let invalid = |msg: String| Error(StatusCode::INTERNAL_SERVER_ERROR, json!({"error":msg,"code":-32603}));
    let validator = jsonschema::validator_for(&def["inputSchema"]).map_err(|e| invalid(e.to_string()))?;
    if !validator.is_valid(args) { return Err(invalid("Tool arguments do not match inputSchema".into())); }
    let data = m.bounded(p.request("tools/call", json!({"name":tool,"arguments":args}))).await?;
    let mut result = json!({"toolName":tool,"status":"executed"});
    if let Some(data) = data { result["data"] = data; }
    Ok(Json(json!({"result":result})))
}
async fn open_settings(State(m): Service, Extension(u): User) -> Api {
    let tenant = m.tenant(&u)?;
    { let _guard = tenant.lock().await; Settings::read(&u)?; }
    let path = std::path::absolute(Settings::path(&u))?;
    #[cfg(target_os = "macos")]
    let child = Command::new("open").arg("-R").arg(path).spawn();
    #[cfg(windows)]
    let child = Command::new("explorer.exe").arg("/select,").arg(path).spawn();
    #[cfg(not(any(windows, target_os = "macos")))]
    let child = Command::new("xdg-open").arg(path.parent().unwrap_or(&path)).spawn();
    if let Ok(mut c) = child { tokio::spawn(async move { let _ = c.wait().await; }); }
    ok()
}

// One in-flight RPC per peer; its reader and partial-line buffer outlive individual requests.
type Events = BoxStream<'static, Result<(String, String), Error>>;
struct Remote { http: Client, url: Url, headers: HeaderMap, session: Option<HeaderValue>, version: String }
enum Wire {
    Stdio(Child, ChildStdin, Lines<BufReader<ChildStdout>>),
    Sse(Remote, Events),
    Http(Remote),
}
struct Peer { wire: Wire, id: u64, init_params: Value, capabilities: Option<Value> }

impl Remote {
    fn new(http: Client, c: &Value) -> Result<Self, Error> {
        let url = Url::parse(nonempty(&c["url"]).unwrap_or("")).map_err(Error::bad)?;
        let mut headers = HeaderMap::new();
        for (k, v) in c["headers"].as_object().into_iter().flatten() {
            headers.insert(HeaderName::from_bytes(k.as_bytes()).map_err(Error::bad)?, HeaderValue::from_str(v.as_str().ok_or_else(|| Error::bad("Invalid MCP header"))?).map_err(Error::bad)?);
        }
        Ok(Self { http, url, headers, session: None, version: VERSION.into() })
    }
    async fn send(&self, body: &Value, notification: bool) -> Result<reqwest::Response, Error> {
        let mut h = HeaderMap::new();
        h.insert("accept", HeaderValue::from_static("application/json, text/event-stream"));
        h.insert("content-type", HeaderValue::from_static("application/json"));
        h.insert("mcp-protocol-version", HeaderValue::from_str(&self.version).map_err(Error::bad)?);
        if !notification { for (k,v) in &self.headers { h.insert(k, v.clone()); } }
        if let Some(id) = &self.session { h.insert("mcp-session-id", id.clone()); }
        Ok(self.http.post(self.url.clone()).headers(h).json(body).send().await?)
    }
}

fn events(response: reqwest::Response, legacy: bool) -> Events {
    Box::pin(async_stream::try_stream! {
        let mut chunks = response.bytes_stream();
        let mut line = Vec::new();
        let mut event = String::new();
        let mut data = String::new();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk?;
            for part in chunk.split_inclusive(|&b| b == b'\n') {
                line.extend_from_slice(part);
                if line.len() + data.len() > 64 * 1024 * 1024 { Err(Error::rpc(-32700,"MCP event too large",None))?; }
                if line.last() != Some(&b'\n') { continue; }
                let text = std::str::from_utf8(&line).map_err(Error::internal)?.trim_end_matches(['\r','\n']);
                if legacy && text.is_empty() {
                    if !data.is_empty() {
                        data.pop();
                        yield (std::mem::take(&mut event), std::mem::take(&mut data));
                    }
                    event.clear();
                } else if let Some(field) = text.strip_prefix("event:") { event = field.trim().into(); }
                else if let Some(field) = text.trim_start().strip_prefix("data:") {
                    let field = field.strip_prefix(' ').unwrap_or(field);
                    if legacy { data.push_str(field); data.push('\n'); } else { yield (String::new(), field.to_owned()); }
                }
                line.clear();
            }
        }
    })
}

fn envelope(id: u64, method: &str, params: &Value) -> Value { json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}) }
fn decode(msg: Value, method: &str) -> Result<Option<Value>, Error> {
    if method == "tools/call" && let Some(mut v) = msg.get("result") {
        while v.get("content").is_none() && v.get("isError").is_none() {
            match v {
                Value::Object(m) if m.len() == 1 => v = m.values().next().unwrap(),
                Value::Array(a) if a.len() == 1 => v = &a[0],
                _ => break,
            }
        }
        if v["isError"] == true { return Err(Error::rpc(-32603, nonempty(&v["content"][0]["text"]).unwrap_or("Tool call failed"), Some(v.clone()))); }
        return Ok(Some(v.clone()));
    }
    if let Some(e) = msg.get("error").filter(|e| !e.is_null()) {
        return Err(Error::rpc(e["code"].as_i64().unwrap_or(-32603), e["message"].as_str().unwrap_or("RPC error"), e.get("data").cloned()));
    }
    Ok(msg.get("result").cloned())
}
async fn read_events(stream: &mut Events, id: u64) -> Result<Option<Value>, Error> {
    while let Some(ev) = stream.next().await {
        let (name, data) = ev?;
        if (name.is_empty() || name == "message") && let Ok(v) = serde_json::from_str::<Value>(&data) && v["id"] == id { return Ok(Some(v)); }
    }
    Ok(None)
}
async fn read_stdio(lines: &mut Lines<BufReader<ChildStdout>>, id: u64) -> Result<Value, Error> {
    while let Some(line) = lines.next_line().await? {
        if let Ok(v) = serde_json::from_str::<Value>(&line) && v["id"] == id { return Ok(v); }
    }
    Err(Error::rpc(-32000, "MCP process closed stdout", None))
}
async fn write_line(stdin: &mut ChildStdin, msg: &Value) -> Result<(), Error> {
    let mut bytes = serde_json::to_vec(msg)?;
    bytes.push(b'\n');
    Ok(stdin.write_all(&bytes).await?)
}
async fn check_response(response: reqwest::Response) -> Result<reqwest::Response, Error> {
    if response.status().is_success() { return Ok(response); }
    Err(Error::rpc(-32000, format!("HTTP error: {} - {}", response.status().as_u16(), response.text().await.unwrap_or_default()), None))
}
impl Peer {
    async fn connect(http: &Client, name: &str, c: &Value) -> Result<Self, Error> {
        let wire = match transport(c) {
            "stdio" => {
                let exe = nonempty(&c["command"]).ok_or_else(|| Error::bad("Missing MCP command"))?;
                let mut cmd = if cfg!(windows) && !exe.to_ascii_lowercase().contains("cmd") {
                    let mut cmd = Command::new("cmd.exe"); cmd.args(["/D", "/C", exe]); cmd
                } else { Command::new(exe) };
                for arg in array(&c["args"]) { cmd.arg(arg.as_str().ok_or_else(|| Error::bad("Invalid MCP argument"))?); }
                for (k,v) in c["env"].as_object().into_iter().flatten() { cmd.env(k, v.as_str().ok_or_else(|| Error::bad("Invalid MCP environment"))?); }
                let mut child = cmd.kill_on_drop(true).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
                let stdin = child.stdin.take().unwrap();
                let stdout = BufReader::new(child.stdout.take().unwrap()).lines();
                sleep(Duration::from_millis(100)).await;
                Wire::Stdio(child, stdin, stdout)
            }
            "streamableHttp" => Wire::Http(Remote::new(http.clone(), c)?),
            "sse" => {
                let mut remote = Remote::new(http.clone(), c)?;
                let res = http.get(remote.url.clone()).header("accept", "text/event-stream").send().await?;
                let mut stream = events(check_response(res).await?, true);
                let endpoint = loop {
                    let (kind, data) = stream.next().await.ok_or_else(|| Error::rpc(-32000,"Endpoint stream closed",None))??;
                    if kind == "endpoint" { break data; }
                };
                remote.url.set_query(None); remote.url.set_fragment(None);
                let url = remote.url.join(&endpoint).map_err(Error::bad)?;
                if url.origin() != remote.url.origin() { return Err(Error::bad("Cross-origin MCP endpoint")); }
                if !url.query_pairs().any(|(k,v)| k == "sessionId" && !v.is_empty()) { return Err(Error::rpc(-32600,"No sessionId found in endpoint event data",None)); }
                remote.url = url;
                Wire::Sse(remote, stream)
            }
            t => return Err(Error::rpc(-32600, format!("Unsupported transport type: {t}"), None)),
        };
        let mut p = Self { wire, id: 0, capabilities: None, init_params: json!({"protocolVersion":VERSION,"capabilities":{"tools":{"listChanged":true}},"clientInfo":{"name":format!("sillytavern-{name}-client"),"version":"1.0.0"}}) };
        if !matches!(p.wire, Wire::Sse(..)) { p.initialize().await?; }
        Ok(p)
    }
    async fn initialize(&mut self) -> Result<(), Error> {
        self.id += 1;
        let req = envelope(self.id, "initialize", &self.init_params);
        let note = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        let result = match &mut self.wire {
            Wire::Stdio(_, stdin, stdout) => {
                write_line(stdin, &req).await?;
                let result = decode(read_stdio(stdout, self.id).await?, "initialize")?;
                write_line(stdin, &note).await?;
                result
            }
            Wire::Http(remote) => {
                remote.version = VERSION.into();
                let res = check_response(remote.send(&req, false).await?).await?;
                remote.session = res.headers().get("mcp-session-id").cloned();
                let body = res.text().await?;
                let msg = match serde_json::from_str::<Value>(&body) {
                    Ok(msg) => msg,
                    Err(_) => body.lines().filter_map(|s| s.trim().strip_prefix("data:"))
                        .filter_map(|s| serde_json::from_str::<Value>(s.trim()).ok()).find(|v| v["id"] == self.id)
                        .ok_or_else(|| Error::rpc(-32700,"Failed to parse initialization response as JSON or SSE",None))?,
                };
                if msg["id"] != self.id { return Err(Error::rpc(-32600,"Mismatched initialize response id",None)); }
                let result = decode(msg, "initialize")?;
                remote.version = result.as_ref().and_then(|v| nonempty(&v["protocolVersion"])).unwrap_or(VERSION).into();
                remote.send(&note, true).await?;
                result
            }
            Wire::Sse(..) => return Ok(()),
        };
        self.capabilities = result.and_then(|r| r.get("capabilities").cloned());
        Ok(())
    }
    async fn request(&mut self, method: &str, params: Value) -> Result<Option<Value>, Error> {
        for attempt in 0..2 {
            self.id += 1;
            let req = envelope(self.id, method, &params);
            let msg = match &mut self.wire {
                Wire::Stdio(_, stdin, stdout) => { write_line(stdin, &req).await?; read_stdio(stdout, self.id).await? }
                Wire::Sse(remote, stream) => {
                    check_response(remote.send(&req, false).await?).await?;
                    read_events(stream, self.id).await?.ok_or_else(|| Error::rpc(-32000,"Event stream closed",None))?
                }
                Wire::Http(remote) => {
                    let res = remote.send(&req, false).await?;
                    if res.status() == StatusCode::NOT_FOUND && remote.session.is_some() && attempt == 0 {
                        remote.session = None;
                        self.initialize().await.map_err(|_| Error::rpc(-32000,"Session expired and re-initialization failed",None))?;
                        continue;
                    }
                    let ct = res.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("");
                    if ct.contains("application/json") { res.json().await? }
                    else if ct.contains("text/event-stream") {
                        let Some(v) = read_events(&mut events(res, false), self.id).await? else { return Ok(None); }; v
                    } else { return Err(Error::rpc(-32000,format!("Unexpected content-type: {ct}"),None)); }
                }
            };
            if msg["id"] != self.id { return Err(Error::rpc(-32600,"Mismatched response id",None)); }
            return decode(msg, method);
        }
        Err(Error::rpc(-32000,"Session expired",None))
    }
    async fn close(self) {
        if let Wire::Stdio(mut child, stdin, _) = self.wire { drop(stdin); let _ = child.kill().await; }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn http_session_reinitializes_before_retrying_tool_request() {
        use axum::extract::State;
        use std::sync::atomic::{AtomicUsize, Ordering};
        async fn mock(State(step): State<Arc<AtomicUsize>>, h: HeaderMap, Json(msg): Json<Value>) -> Response {
            let n = step.fetch_add(1, Ordering::SeqCst);
            let id = &msg["id"];
            match n {
                0 | 3 => {
                    assert_eq!(msg["method"], "initialize"); assert_eq!(id.as_u64(), Some(if n == 0 { 1 } else { 3 }));
                    assert!(h.get("mcp-session-id").is_none()); assert_eq!(h["x-mcp-test"], "custom");
                    ([("mcp-session-id",if n == 0 {"old"} else {"new"})], Json(json!({"jsonrpc":"2.0","id":id,"result":{"capabilities":{"tools":{}},"protocolVersion":VERSION}}))).into_response()
                }
                1 | 4 => {
                    assert_eq!(msg["method"],"notifications/initialized"); assert!(msg.get("id").is_none());
                    assert!(h.get("x-mcp-test").is_none()); StatusCode::ACCEPTED.into_response()
                }
                2 => { assert_eq!(h["mcp-session-id"],"old"); StatusCode::NOT_FOUND.into_response() }
                5 => {
                    assert_eq!(msg["method"], "tools/list"); assert_eq!(id.as_u64(), Some(4)); assert_eq!(h["mcp-session-id"],"new");
                    ([("content-type","text/event-stream")], format!("data: {}\n\n",json!({"jsonrpc":"2.0","id":id,"result":{"tools":[]}}))).into_response()
                }
                _ => StatusCode::BAD_REQUEST.into_response(),
            }
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let step = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route("/",post(mock)).with_state(step.clone());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let cfg = json!({"type":"streamableHttp","url":format!("http://{addr}/"),"headers":{"x-mcp-test":"custom"}});
        let mut peer = Peer::connect(&Client::new(), "fixture", &cfg).await.unwrap();
        assert_eq!(peer.request("tools/list",json!({})).await.unwrap(),Some(json!({"tools":[]})));
        assert_eq!(step.load(Ordering::SeqCst),6);
        peer.close().await; task.abort();
    }
    #[test]
    fn tool_results_keep_content_and_report_peer_errors() {
        let data = json!({"content":[{"type":"text","text":"ok"}]});
        assert_eq!(decode(json!({"result":{"wrapped":{"toolResults":data}}}), "tools/call").unwrap(), Some(data));
        let err = decode(json!({"result":{"wrapped":{"isError":true,"content":[{"text":"failed"}]}}}), "tools/call").unwrap_err();
        assert_eq!(err.1["error"], "MCP error -32603: failed");
        assert_eq!(err.1["data"]["isError"], true);
    }
}
