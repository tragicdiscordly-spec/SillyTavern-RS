use std::{
    convert::Infallible,
    env,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow};
use axum::{
    Json,
    body::Body,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use dashmap::DashMap;
use futures_util::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use st_core::AppState;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{Mutex, mpsc, oneshot},
    time::timeout,
};
use tracing::{debug, info, warn};
use uuid::Uuid;

const RP_SYSTEM_PREAMBLE: &str = "\
You are responding inside SillyTavern, an interactive chat and creative writing interface. \
Do not invoke filesystem, shell, browser, or workspace tools. \
Follow the character, persona, and scene instructions provided below directly and output only the requested reply.";

const MAX_CACHED_SESSIONS: usize = 8;
const RPC_INIT_TIMEOUT: Duration = Duration::from_secs(30);
const RPC_CTRL_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_CONTEXT_LEN: u64 = 1_048_576;

static RUNTIME: LazyLock<AcpRuntime> = LazyLock::new(AcpRuntime::new);

#[derive(Debug, Clone)]
struct RpcError {
    code: i64,
    message: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ACP error {}: {}", self.code, self.message)
    }
}

struct AcpClient {
    stdin: Mutex<ChildStdin>,
    pending: Arc<DashMap<u64, oneshot::Sender<std::result::Result<Value, RpcError>>>>,
    subscribers: Arc<DashMap<String, mpsc::UnboundedSender<Value>>>,
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
    agent_info: Mutex<String>,
    _child: Mutex<Child>,
}

impl AcpClient {
    async fn spawn(server_dir: &Path) -> Result<Arc<Self>> {
        let bin = resolve_agy_binary().ok_or_else(|| {
            anyhow!(
                "Antigravity CLI (agy) not found. Install it with: irm https://antigravity.google/cli/install.ps1 | iex (or set ANTIGRAVITY_ACP_PATH)."
            )
        })?;

        let base_dir = server_dir.join("data").join("_antigravity_acp");
        let workspace_dir = base_dir.join("workspace");
        let gemini_dir = base_dir.join("gemini");
        fs::create_dir_all(&workspace_dir)
            .with_context(|| format!("Creating ACP workspace dir {}", workspace_dir.display()))?;
        fs::create_dir_all(&gemini_dir)
            .with_context(|| format!("Creating ACP isolated gemini dir {}", gemini_dir.display()))?;

        let mut cmd = Command::new(&bin);
        cmd.args([
            "acp",
            "--include-default-customizations=false",
            "--disable-telemetry",
            "--gemini-dir",
        ])
        .arg(&gemini_dir)
        .current_dir(&workspace_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn {}", bin.display()))?;

        let stdin = child.stdin.take().context("ACP child missing stdin")?;
        let stdout = child.stdout.take().context("ACP child missing stdout")?;
        let stderr = child.stderr.take().context("ACP child missing stderr")?;

        let pending: Arc<DashMap<u64, oneshot::Sender<std::result::Result<Value, RpcError>>>> =
            Arc::new(DashMap::new());
        let subscribers: Arc<DashMap<String, mpsc::UnboundedSender<Value>>> =
            Arc::new(DashMap::new());
        let alive = Arc::new(AtomicBool::new(true));

        let client = Arc::new(Self {
            stdin: Mutex::new(stdin),
            pending: pending.clone(),
            subscribers: subscribers.clone(),
            next_id: AtomicU64::new(1),
            alive: alive.clone(),
            agent_info: Mutex::new(String::new()),
            _child: Mutex::new(child),
        });

        // Drain stderr so the OS pipe buffer can never fill up.
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                if !line.trim().is_empty() {
                    debug!(target: "antigravity_acp", "agy stderr: {}", line);
                }
            }
        });

        // Read newline-delimited JSON-RPC frames from stdout.
        let reader_client = Arc::downgrade(&client);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    debug!(target: "antigravity_acp", "Ignoring non-JSON stdout: {}", trimmed);
                    continue;
                };

                let has_method = msg.get("method").and_then(Value::as_str).is_some();
                let id_val = msg.get("id");

                // Response to one of our outgoing requests.
                if !has_method
                    && let Some(id) = id_val.and_then(Value::as_u64)
                    && let Some((_, tx)) = pending.remove(&id)
                {
                    if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
                        let code = err["code"].as_i64().unwrap_or(-32000);
                        let message = err["message"]
                            .as_str()
                            .unwrap_or("Unknown ACP error")
                            .to_owned();
                        let _ = tx.send(Err(RpcError { code, message }));
                    } else {
                        let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
                    }
                    continue;
                }

                // Server-to-client request (expects a JSON-RPC response).
                if let (Some(method), Some(req_id)) = (msg.get("method").and_then(Value::as_str), id_val)
                {
                    if let Some(c) = reader_client.upgrade() {
                        let req_id = req_id.clone();
                        let method = method.to_owned();
                        tokio::spawn(async move {
                            if method == "session/request_permission" {
                                // Deny workspace/tool actions cleanly during RP/chat.
                                let _ = c
                                    .send_response(
                                        req_id,
                                        json!({ "outcome": { "outcome": "cancelled" } }),
                                    )
                                    .await;
                            } else {
                                let _ = c
                                    .send_error(req_id, -32601, &format!("Unsupported client method: {method}"))
                                    .await;
                            }
                        });
                    }
                    continue;
                }

                // Server-to-client notification.
                if msg.get("method").and_then(Value::as_str) == Some("session/update") {
                    if let Some(sid) = msg.pointer("/params/sessionId").and_then(Value::as_str) {
                        if let Some(tx) = subscribers.get(sid) {
                            let _ = tx.send(msg["params"]["update"].clone());
                        }
                    }
                }
            }

            alive.store(false, Ordering::Release);
            let keys: Vec<u64> = pending.iter().map(|e| *e.key()).collect();
            for k in keys {
                if let Some((_, tx)) = pending.remove(&k) {
                    let _ = tx.send(Err(RpcError {
                        code: -32099,
                        message: "Antigravity ACP server exited unexpectedly".into(),
                    }));
                }
            }
            subscribers.clear();
            info!(target: "antigravity_acp", "Antigravity ACP subprocess closed");
        });

        // Perform ACP protocol v1 initialize handshake.
        let init_res = client
            .request_timeout(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientInfo": {
                        "name": "SillyTavern",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "clientCapabilities": {},
                }),
                RPC_INIT_TIMEOUT,
            )
            .await
            .context("ACP initialize handshake failed")?;

        let name = init_res
            .pointer("/agentInfo/name")
            .and_then(Value::as_str)
            .unwrap_or("Antigravity ACP Server");
        let version = init_res
            .pointer("/agentInfo/version")
            .and_then(Value::as_str)
            .unwrap_or("");
        *client.agent_info.lock().await = if version.is_empty() {
            name.to_owned()
        } else {
            format!("{name} {version}")
        };
        info!(
            target: "antigravity_acp",
            "Connected to {} via {}",
            client.agent_info.lock().await,
            bin.display()
        );

        Ok(client)
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    async fn write_frame(&self, frame: &Value) -> Result<()> {
        let mut line = serde_json::to_string(frame)?;
        line.push('\n');
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }

    async fn send_response(&self, id: Value, result: Value) -> Result<()> {
        self.write_frame(&json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            .await
    }

    async fn send_error(&self, id: Value, code: i64, message: &str) -> Result<()> {
        self.write_frame(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        }))
        .await
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.write_frame(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
            .await
    }

    async fn request(&self, method: &str, params: Value) -> std::result::Result<Value, RpcError> {
        if !self.is_alive() {
            return Err(RpcError {
                code: -32099,
                message: "Antigravity ACP process is not running".into(),
            });
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.insert(id, tx);
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(e) = self.write_frame(&frame).await {
            self.pending.remove(&id);
            self.alive.store(false, Ordering::Release);
            return Err(RpcError {
                code: -32099,
                message: format!("Failed writing to ACP server: {e}"),
            });
        }
        match rx.await {
            Ok(res) => res,
            Err(_) => Err(RpcError {
                code: -32099,
                message: "ACP request aborted (server disconnected)".into(),
            }),
        }
    }

    async fn request_timeout(
        &self,
        method: &str,
        params: Value,
        dur: Duration,
    ) -> Result<Value> {
        match timeout(dur, self.request(method, params)).await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(anyhow!("{}", format_rpc_error(&e))),
            Err(_) => Err(anyhow!("Timed out waiting for ACP method '{method}'")),
        }
    }

    async fn close_session(&self, session_id: &str) {
        if !self.is_alive() {
            return;
        }
        let _ = self
            .request_timeout(
                "session/close",
                json!({ "sessionId": session_id }),
                Duration::from_secs(5),
            )
            .await;
    }

    async fn cancel_session(&self, session_id: &str) {
        if !self.is_alive() {
            return;
        }
        let _ = self
            .notify("session/cancel", json!({ "sessionId": session_id }))
            .await;
    }
}

fn format_rpc_error(err: &RpcError) -> String {
    if err.code == -32000 || err.message.to_ascii_lowercase().contains("authentication") {
        format!(
            "{} — run `agy` or `agy acp --login` once in a terminal to sign in with your Google account.",
            err.message
        )
    } else {
        err.to_string()
    }
}

#[derive(Clone)]
struct CachedSession {
    session_id: String,
    system_hash: String,
    model: String,
    requested_effort: Option<String>,
    config_options: Vec<Value>,
    sent_fingerprints: Vec<String>,
    last_used: Instant,
}

struct AcpRuntime {
    client: Mutex<Option<Arc<AcpClient>>>,
    chat_locks: DashMap<String, Arc<Mutex<Option<CachedSession>>>>,
    model_catalog: Mutex<Vec<Value>>,
    usage_cache: Mutex<Option<(Instant, Value)>>,
}

impl AcpRuntime {
    fn new() -> Self {
        Self {
            client: Mutex::new(None),
            chat_locks: DashMap::new(),
            model_catalog: Mutex::new(Vec::new()),
            usage_cache: Mutex::new(None),
        }
    }

    async fn get_client(&self, server_dir: &Path) -> Result<Arc<AcpClient>> {
        let mut guard = self.client.lock().await;
        if let Some(c) = guard.as_ref()
            && c.is_alive()
        {
            return Ok(c.clone());
        }
        // Clear stale sessions whenever we restart the ACP subprocess.
        self.chat_locks.clear();
        let fresh = AcpClient::spawn(server_dir).await?;
        *guard = Some(fresh.clone());
        Ok(fresh)
    }

    fn chat_slot(&self, key: &str) -> Arc<Mutex<Option<CachedSession>>> {
        self.chat_locks
            .entry(key.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone()
    }

    async fn evict_old_sessions(&self, client: &AcpClient) {
        if self.chat_locks.len() <= MAX_CACHED_SESSIONS {
            return;
        }
        let mut ages: Vec<(String, Instant)> = Vec::new();
        for entry in self.chat_locks.iter() {
            if let Ok(g) = entry.value().try_lock() {
                if let Some(sess) = g.as_ref() {
                    ages.push((entry.key().clone(), sess.last_used));
                }
            }
        }
        if ages.len() <= MAX_CACHED_SESSIONS {
            return;
        }
        ages.sort_by_key(|(_, ts)| *ts);
        let to_drop = ages.len() - MAX_CACHED_SESSIONS;
        for (key, _) in ages.into_iter().take(to_drop) {
            if let Some((_, lock)) = self.chat_locks.remove(&key) {
                if let Ok(mut g) = lock.try_lock() {
                    if let Some(old) = g.take() {
                        client.close_session(&old.session_id).await;
                    }
                }
            }
        }
    }
}

pub fn resolve_agy_binary() -> Option<PathBuf> {
    let is_exec = |p: &Path| {
        let Ok(m) = p.metadata() else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if m.permissions().mode() & 0o111 == 0 {
                return false;
            }
        }
        m.is_file()
    };

    let lookup = |p: PathBuf| -> Option<PathBuf> {
        if is_exec(&p) {
            return std::path::absolute(p).ok();
        }
        #[cfg(windows)]
        if p.extension().is_none() {
            let pathext = env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT".into());
            for ext in pathext.split(';') {
                let candidate = p.with_extension(ext.trim_start_matches('.'));
                if is_exec(&candidate) {
                    return std::path::absolute(candidate).ok();
                }
            }
        }
        None
    };

    for var in ["ANTIGRAVITY_ACP_PATH", "AGY_PATH"] {
        if let Ok(val) = env::var(var)
            && !val.trim().is_empty()
            && let Some(found) = lookup(PathBuf::from(val.trim()))
        {
            return Some(found);
        }
    }

    let bin_name = if cfg!(windows) { "agy.exe" } else { "agy" };

    #[cfg(windows)]
    {
        if let Ok(raw_path) = env::var("PATH") {
            for entry in raw_path.split(';') {
                let dir = entry.trim().trim_matches('"');
                if !dir.is_empty()
                    && let Some(found) = lookup(Path::new(dir).join(bin_name))
                {
                    return Some(found);
                }
            }
        }
        if let Ok(local_app) = env::var("LOCALAPPDATA")
            && let Some(found) = lookup(Path::new(&local_app).join("agy").join("bin").join(bin_name))
        {
            return Some(found);
        }
        if let Some(home) = dirs::home_dir() {
            for candidate in [
                home.join("AppData/Local/agy/bin/agy.exe"),
                home.join(".local/bin/agy.exe"),
            ] {
                if let Some(found) = lookup(candidate) {
                    return Some(found);
                }
            }
        }
        None
    }

    #[cfg(not(windows))]
    {
        if let Some(path_os) = env::var_os("PATH") {
            for dir in env::split_paths(&path_os) {
                if let Some(found) = lookup(dir.join(bin_name)) {
                    return Some(found);
                }
            }
        }
        if let Some(home) = dirs::home_dir() {
            for candidate in [home.join(".local/bin/agy"), PathBuf::from("/usr/local/bin/agy")] {
                if let Some(found) = lookup(candidate) {
                    return Some(found);
                }
            }
        }
        None
    }
}

fn workspace_dir_str(server_dir: &Path) -> String {
    server_dir
        .join("data")
        .join("_antigravity_acp")
        .join("workspace")
        .to_string_lossy()
        .into_owned()
}

fn parse_models_from_session(sess: &Value) -> Vec<Value> {
    // Prefer ACP configOptions[id="model"] (clean base models, paired with ST's Reasoning Effort dropdown).
    if let Some(cfg) = sess.get("configOptions").and_then(Value::as_array) {
        if let Some(model_opt) = cfg
            .iter()
            .find(|c| c["id"] == "model" || c["category"] == "model")
        {
            if let Some(options) = model_opt.get("options").and_then(Value::as_array) {
                let mut out = Vec::with_capacity(options.len());
                for o in options {
                    let Some(id) = o["value"].as_str().filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    let name = o["name"].as_str().filter(|s| !s.is_empty()).unwrap_or(id);
                    out.push(json!({
                        "id": id,
                        "name": name,
                        "context_length": DEFAULT_CONTEXT_LEN,
                    }));
                }
                if !out.is_empty() {
                    return out;
                }
            }
        }
    }

    // Fallback to legacy models.availableModels.
    if let Some(avail) = sess
        .pointer("/models/availableModels")
        .and_then(Value::as_array)
    {
        return avail
            .iter()
            .filter_map(|m| {
                let id = m["modelId"].as_str().filter(|s| !s.is_empty())?;
                let name = m["name"].as_str().filter(|s| !s.is_empty()).unwrap_or(id);
                Some(json!({
                    "id": id,
                    "name": name,
                    "context_length": DEFAULT_CONTEXT_LEN,
                }))
            })
            .collect();
    }

    Vec::new()
}

/// Handle `POST /api/backends/chat-completions/status` for `chat_completion_source == "antigravity_acp"`.
pub async fn status(state: &AppState) -> Response {
    let client = match RUNTIME.get_client(&state.server_dir).await {
        Ok(c) => c,
        Err(e) => {
            warn!(target: "antigravity_acp", "ACP status failed: {e}");
            return (
                StatusCode::OK,
                Json(json!({
                    "error": { "message": e.to_string() },
                    "data": [],
                })),
            )
                .into_response();
        }
    };

    let cwd = workspace_dir_str(&state.server_dir);
    let sess = match client
        .request_timeout(
            "session/new",
            json!({ "cwd": cwd, "mcpServers": [] }),
            RPC_CTRL_TIMEOUT,
        )
        .await
    {
        Ok(s) => s,
        Err(e) => {
            warn!(target: "antigravity_acp", "ACP probe session failed: {e}");
            return (
                StatusCode::OK,
                Json(json!({
                    "error": { "message": e.to_string() },
                    "data": [],
                })),
            )
                .into_response();
        }
    };

    let sid = sess["sessionId"].as_str().unwrap_or("").to_owned();
    let models = parse_models_from_session(&sess);
    let tier = sess.pointer("/_meta/antigravity/tier/name").cloned();
    if !sid.is_empty() {
        client.close_session(&sid).await;
    }

    *RUNTIME.model_catalog.lock().await = models.clone();
    let agent = client.agent_info.lock().await.clone();

    Json(json!({
        "data": models,
        "agent": agent,
        "tier": tier,
    }))
    .into_response()
}

const USAGE_CACHE_TTL: Duration = Duration::from_secs(30);
const USAGE_CMD_TIMEOUT: Duration = Duration::from_secs(15);

fn parse_usage_output(raw: &Value) -> Result<Value> {
    let data = raw
        .pointer("/command/data")
        .or_else(|| raw.get("data"))
        .filter(|v| v.is_object())
        .context("Missing usage command data")?;

    let groups_in = data["groups"]
        .as_array()
        .context("Missing usage groups array")?;

    let mut groups_out = Vec::with_capacity(groups_in.len());
    for g in groups_in {
        let name = g["name"].as_str().unwrap_or("Models");
        let desc = g["description"].as_str().unwrap_or("");
        let buckets_in = g["buckets"].as_array().map(Vec::as_slice).unwrap_or_default();

        let lower_name = name.to_ascii_lowercase();
        let group_id = if lower_name.contains("claude")
            || lower_name.contains("gpt")
            || buckets_in
                .iter()
                .any(|b| b["id"].as_str().unwrap_or("").starts_with("3p-"))
        {
            "claude".to_owned()
        } else if lower_name.contains("gemini")
            || buckets_in
                .iter()
                .any(|b| b["id"].as_str().unwrap_or("").starts_with("gemini-"))
        {
            "gemini".to_owned()
        } else {
            lower_name.replace(' ', "_")
        };

        let mut buckets_out = Vec::with_capacity(buckets_in.len());
        for b in buckets_in {
            let frac = b["remaining_fraction"]
                .as_f64()
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            let pct = (frac * 100.0).round() as u64;
            buckets_out.push(json!({
                "id": b["id"].as_str().unwrap_or(""),
                "name": b["name"].as_str().unwrap_or(""),
                "window": b["window"].as_str().unwrap_or(""),
                "remainingFraction": frac,
                "remainingPercent": pct,
                "resetTime": b["reset_time"].as_str().unwrap_or(""),
                "description": b["description"].as_str().unwrap_or(""),
            }));
        }

        groups_out.push(json!({
            "id": group_id,
            "name": name,
            "description": desc,
            "buckets": buckets_out,
        }));
    }

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    Ok(json!({
        "ok": true,
        "description": data["description"].as_str().unwrap_or(""),
        "groups": groups_out,
        "fetchedAt": now_ms,
    }))
}

/// Handle `GET /api/backends/chat-completions/antigravity-usage` using the official `agy usage --json` CLI command.
pub async fn usage(force_refresh: bool) -> Response {
    let mut cache = RUNTIME.usage_cache.lock().await;
    if !force_refresh
        && let Some((at, cached)) = cache.as_ref()
        && at.elapsed() < USAGE_CACHE_TTL
    {
        return Json(cached.clone()).into_response();
    }

    let Some(bin) = resolve_agy_binary() else {
        return Json(json!({
            "ok": false,
            "error": "Antigravity CLI (agy) not found.",
        }))
        .into_response();
    };

    let mut cmd = Command::new(&bin);
    cmd.args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = match timeout(USAGE_CMD_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            return Json(json!({
                "ok": false,
                "error": format!("Failed running agy usage: {e}"),
            }))
            .into_response();
        }
        Err(_) => {
            return Json(json!({
                "ok": false,
                "error": "Timed out fetching Antigravity usage.",
            }))
            .into_response();
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Json(json!({
            "ok": false,
            "error": if detail.is_empty() { "agy usage exited with an error".into() } else { detail },
        }))
        .into_response();
    }

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let parsed_raw = serde_json::from_str::<Value>(stdout_str.trim()).or_else(|_| {
        stdout_str
            .find('{')
            .ok_or_else(|| anyhow!("No JSON object in agy usage output"))
            .and_then(|idx| Ok(serde_json::from_str::<Value>(&stdout_str[idx..])?))
    });

    match parsed_raw.and_then(|v| parse_usage_output(&v)) {
        Ok(snapshot) => {
            *cache = Some((Instant::now(), snapshot.clone()));
            Json(snapshot).into_response()
        }
        Err(e) => {
            warn!(target: "antigravity_acp", "Failed parsing agy usage output: {e}");
            Json(json!({
                "ok": false,
                "error": format!("Failed to parse Antigravity usage: {e}"),
            }))
            .into_response()
        }
    }
}

fn sha256_hex(input: &str) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    hex::encode(h.finalize())
}

fn turn_fingerprint(role: &str, name: Option<&str>, text: &str, media_count: usize) -> String {
    // SillyTavern trims saved replies and may attach character names depending on names_behavior;
    // omit name on assistant turns and trim whitespace so linear multi-turn reuse stays warm.
    let effective_name = if role == "assistant" {
        ""
    } else {
        name.unwrap_or("")
    };
    sha256_hex(&format!(
        "{role}\0{effective_name}\0{}\0{media_count}",
        text.trim()
    ))
}

fn extract_text_and_media(content: &Value) -> (String, Vec<Value>) {
    match content {
        Value::String(s) => (s.clone(), Vec::new()),
        Value::Array(parts) => {
            let mut texts = Vec::new();
            let mut media = Vec::new();
            for p in parts {
                match p["type"].as_str().unwrap_or("") {
                    "text" => {
                        if let Some(t) = p["text"].as_str() {
                            texts.push(t.to_owned());
                        }
                    }
                    "image_url" => {
                        let url = p.pointer("/image_url/url").and_then(Value::as_str).unwrap_or("");
                        if let Some(block) = parse_data_url_to_acp(url, "image") {
                            media.push(block);
                        } else if !url.is_empty() {
                            texts.push(format!("[Image: {url}]"));
                        }
                    }
                    "input_audio" => {
                        let data = p.pointer("/input_audio/data").and_then(Value::as_str).unwrap_or("");
                        let fmt = p.pointer("/input_audio/format").and_then(Value::as_str).unwrap_or("mp3");
                        if !data.is_empty() {
                            let mime = match fmt.to_ascii_lowercase().as_str() {
                                "wav" => "audio/wav",
                                "ogg" => "audio/ogg",
                                "flac" => "audio/flac",
                                "m4a" | "mp4" => "audio/mp4",
                                "webm" => "audio/webm",
                                _ => "audio/mpeg",
                            };
                            media.push(json!({
                                "type": "audio",
                                "mimeType": mime,
                                "data": data,
                            }));
                        }
                    }
                    "audio_url" => {
                        let url = p.pointer("/audio_url/url").and_then(Value::as_str).unwrap_or("");
                        if let Some(block) = parse_data_url_to_acp(url, "audio") {
                            media.push(block);
                        }
                    }
                    _ => {}
                }
            }
            (texts.join("\n"), media)
        }
        _ => (String::new(), Vec::new()),
    }
}

fn parse_data_url_to_acp(url: &str, default_kind: &str) -> Option<Value> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    if !meta.to_ascii_lowercase().contains(";base64") || data.is_empty() {
        return None;
    }
    let mime = meta.split(';').next().unwrap_or("").trim();
    if mime.is_empty() {
        return None;
    }
    let kind = if mime.starts_with("audio/") {
        "audio"
    } else if mime.starts_with("image/") {
        "image"
    } else {
        default_kind
    };
    Some(json!({
        "type": kind,
        "mimeType": mime,
        "data": data.trim(),
    }))
}

#[derive(Debug, Clone)]
struct ParsedTurn {
    role: String,
    name: Option<String>,
    text: String,
    media: Vec<Value>,
    fingerprint: String,
}

struct SplitPrompt {
    leading_system: String,
    turns: Vec<ParsedTurn>,
    trailing_system: String,
}

fn split_messages(messages: &[Value]) -> SplitPrompt {
    let mut leading_parts: Vec<String> = Vec::new();
    let mut idx = 0;
    while idx < messages.len() && messages[idx]["role"].as_str() == Some("system") {
        let (txt, _) = extract_text_and_media(&messages[idx]["content"]);
        if !txt.trim().is_empty() {
            leading_parts.push(txt);
        }
        idx += 1;
    }

    let mut end = messages.len();
    let mut trailing_rev: Vec<String> = Vec::new();
    while end > idx && messages[end - 1]["role"].as_str() == Some("system") {
        let (txt, _) = extract_text_and_media(&messages[end - 1]["content"]);
        if !txt.trim().is_empty() {
            trailing_rev.push(txt);
        }
        end -= 1;
    }
    trailing_rev.reverse();

    let mut turns = Vec::with_capacity(end.saturating_sub(idx));
    for m in &messages[idx..end] {
        let role = m["role"].as_str().unwrap_or("user").to_owned();
        let name = m["name"].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        let (text, media) = extract_text_and_media(&m["content"]);
        let fp = turn_fingerprint(&role, name.as_deref(), &text, media.len());
        turns.push(ParsedTurn {
            role,
            name,
            text,
            media,
            fingerprint: fp,
        });
    }

    SplitPrompt {
        leading_system: leading_parts.join("\n\n"),
        turns,
        trailing_system: trailing_rev.join("\n\n"),
    }
}

fn compose_system_append(leading_system: &str) -> String {
    if leading_system.trim().is_empty() {
        RP_SYSTEM_PREAMBLE.to_owned()
    } else {
        format!("{RP_SYSTEM_PREAMBLE}\n\n{leading_system}")
    }
}

fn build_prompt_blocks(
    turns: &[ParsedTurn],
    trailing_system: &str,
    json_schema: Option<&Value>,
    is_continuation_turn: bool,
) -> Vec<Value> {
    let mut blocks: Vec<Value> = Vec::new();
    let mut text_out = String::new();

    if turns.is_empty() {
        if !trailing_system.is_empty() {
            text_out.push_str(trailing_system);
        } else {
            text_out.push_str("Continue.");
        }
    } else if is_continuation_turn && turns.len() == 1 && turns[0].role == "user" {
        // Live multi-turn session reuse: send the single new user turn directly.
        if let Some(name) = &turns[0].name {
            text_out.push_str(&format!("{name}: {}", turns[0].text));
        } else {
            text_out.push_str(&turns[0].text);
        }
        blocks.extend(turns[0].media.iter().cloned());
    } else if turns.len() == 1 && turns[0].role == "user" {
        if let Some(name) = &turns[0].name {
            text_out.push_str(&format!("{name}: {}", turns[0].text));
        } else {
            text_out.push_str(&turns[0].text);
        }
        blocks.extend(turns[0].media.iter().cloned());
    } else {
        // Multi-turn transcript for a fresh session (first load, swipe, edit, or continue).
        let ends_with_assistant = turns.last().is_some_and(|t| t.role == "assistant");
        text_out.push_str("<conversation>\n");
        for (i, t) in turns.iter().enumerate() {
            let label = match (t.role.as_str(), t.name.as_deref()) {
                ("system", _) => "System Note".to_owned(),
                ("assistant", Some(n)) => format!("Assistant ({n})"),
                ("assistant", None) => "Assistant".to_owned(),
                ("user", Some(n)) => format!("User ({n})"),
                (_, Some(n)) => n.to_owned(),
                _ => "User".to_owned(),
            };
            if i > 0 {
                text_out.push_str("\n\n");
            }
            text_out.push_str(&format!("[{label}]\n{}", t.text));
            blocks.extend(t.media.iter().cloned());
        }
        text_out.push_str("\n</conversation>");
        if ends_with_assistant {
            text_out.push_str(
                "\n\nContinue seamlessly from the exact end of the final Assistant message above without repeating any of its existing text.",
            );
        }
    }

    if !trailing_system.trim().is_empty() {
        if !text_out.is_empty() {
            text_out.push_str("\n\n");
        }
        text_out.push_str(&format!("[System Note]\n{}", trailing_system.trim()));
    }

    if let Some(schema) = json_schema.filter(|v| !v.is_null()) {
        if let Ok(pretty) = serde_json::to_string_pretty(schema) {
            if !text_out.is_empty() {
                text_out.push_str("\n\n");
            }
            text_out.push_str(&format!(
                "Respond ONLY with valid JSON matching this JSON schema:\n{pretty}"
            ));
        }
    }

    let mut final_blocks = Vec::with_capacity(blocks.len() + 1);
    if !text_out.is_empty() {
        final_blocks.push(json!({ "type": "text", "text": text_out }));
    }
    final_blocks.extend(blocks);
    if final_blocks.is_empty() {
        final_blocks.push(json!({ "type": "text", "text": "Continue." }));
    }
    final_blocks
}

fn effort_candidates(effort: &str) -> &'static [&'static str] {
    match effort.trim().to_ascii_lowercase().as_str() {
        "min" | "minimal" => &["minimal", "low"],
        "low" => &["low"],
        "medium" => &["medium", "high", "low"],
        "high" => &["high", "medium"],
        "xhigh" | "extra" => &["xhigh", "max", "high"],
        "max" => &["max", "xhigh", "high"],
        _ => &[],
    }
}

fn find_option_values(config_options: &[Value], id: &str) -> Vec<String> {
    config_options
        .iter()
        .find(|c| c["id"] == id || c["category"] == id)
        .and_then(|c| c.get("options"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|o| o["value"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

async fn apply_model_and_effort(
    client: &AcpClient,
    session_id: &str,
    config_options: &mut Vec<Value>,
    model: &str,
    effort: Option<&str>,
) -> Result<Option<String>> {
    if !model.is_empty() {
        let base_models = find_option_values(config_options, "model");
        if base_models.iter().any(|m| m == model) {
            let res = client
                .request_timeout(
                    "session/set_config_option",
                    json!({
                        "sessionId": session_id,
                        "configId": "model",
                        "value": model,
                    }),
                    RPC_CTRL_TIMEOUT,
                )
                .await?;
            if let Some(updated) = res.get("configOptions").and_then(Value::as_array) {
                *config_options = updated.clone();
            }
        } else {
            // Allow combined modelIds (e.g. gemini-4-neon-xhigh) via session/set_model.
            let _ = client
                .request_timeout(
                    "session/set_model",
                    json!({
                        "sessionId": session_id,
                        "modelId": model,
                    }),
                    RPC_CTRL_TIMEOUT,
                )
                .await?;
        }
    }

    let mut applied_effort: Option<String> = None;
    if let Some(eff) = effort.filter(|e| !e.is_empty() && !e.eq_ignore_ascii_case("auto")) {
        let supported = find_option_values(config_options, "thought_level");
        let chosen = effort_candidates(eff)
            .iter()
            .find(|cand| supported.is_empty() || supported.iter().any(|s| s == *cand))
            .map(|s| (*s).to_owned());

        if let Some(val) = chosen {
            match client
                .request_timeout(
                    "session/set_config_option",
                    json!({
                        "sessionId": session_id,
                        "configId": "thought_level",
                        "value": val,
                    }),
                    RPC_CTRL_TIMEOUT,
                )
                .await
            {
                Ok(res) => {
                    if let Some(updated) = res.get("configOptions").and_then(Value::as_array) {
                        *config_options = updated.clone();
                    }
                    applied_effort = Some(val);
                }
                Err(e) => {
                    debug!(target: "antigravity_acp", "Ignoring thought_level '{val}' error: {e}");
                }
            }
        }
    }

    Ok(applied_effort)
}

/// Streaming stop-sequence scanner that holds back at most `max_stop_len - 1` bytes
/// so a stop string split across chunk boundaries never leaks to the client.
struct StopScanner {
    stops: Vec<String>,
    max_len: usize,
    pending: String,
    stopped: bool,
}

impl StopScanner {
    fn new(stops: Vec<String>) -> Self {
        let stops: Vec<String> = stops.into_iter().filter(|s| !s.is_empty()).collect();
        let max_len = stops.iter().map(|s| s.len()).max().unwrap_or(0);
        Self {
            stops,
            max_len,
            pending: String::new(),
            stopped: false,
        }
    }

    fn push(&mut self, chunk: &str) -> (String, bool) {
        if self.stopped || chunk.is_empty() {
            return (String::new(), self.stopped);
        }
        if self.stops.is_empty() {
            return (chunk.to_owned(), false);
        }
        self.pending.push_str(chunk);

        let mut earliest: Option<usize> = None;
        for stop in &self.stops {
            if let Some(pos) = self.pending.find(stop.as_str()) {
                earliest = Some(match earliest {
                    Some(cur) => cur.min(pos),
                    None => pos,
                });
            }
        }

        if let Some(pos) = earliest {
            let emitted = self.pending[..pos].to_owned();
            self.pending.clear();
            self.stopped = true;
            return (emitted, true);
        }

        let keep = self.max_len.saturating_sub(1);
        if self.pending.len() <= keep {
            return (String::new(), false);
        }
        let mut cut = self.pending.len() - keep;
        while cut > 0 && !self.pending.is_char_boundary(cut) {
            cut -= 1;
        }
        let emitted = self.pending[..cut].to_owned();
        self.pending.drain(..cut);
        (emitted, false)
    }

    fn finish(&mut self) -> String {
        if self.stopped {
            return String::new();
        }
        std::mem::take(&mut self.pending)
    }
}

struct SessionCleanupGuard {
    client: Arc<AcpClient>,
    session_id: String,
    active: bool,
    close_on_drop: bool,
}

impl SessionCleanupGuard {
    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for SessionCleanupGuard {
    fn drop(&mut self) {
        if self.active {
            let client = self.client.clone();
            let sid = self.session_id.clone();
            let close = self.close_on_drop;
            tokio::spawn(async move {
                client.cancel_session(&sid).await;
                if close {
                    client.close_session(&sid).await;
                }
            });
        }
    }
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn sse_chunk(id: &str, created: u64, model: &str, delta: Value, finish: Option<&str>) -> Bytes {
    let payload = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish,
        }],
    });
    Bytes::from(format!("data: {payload}\n\n"))
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": { "message": message.into() } }))).into_response()
}

/// Handle `POST /api/backends/chat-completions/generate` for `chat_completion_source == "antigravity_acp"`.
pub async fn generate(state: &AppState, user_handle: &str, b: Value) -> Response {
    let stream_mode = b["stream"].as_bool().unwrap_or(false);
    let include_reasoning = b["include_reasoning"].as_bool().unwrap_or(true);
    let model = b["model"].as_str().unwrap_or("gemini-4-neon").to_owned();
    let effort = b["reasoning_effort"]
        .as_str()
        .map(str::to_owned)
        .filter(|s| !s.is_empty());
    let req_type = b["type"].as_str().unwrap_or("").to_owned();
    let chat_id = b["chat_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let stops: Vec<String> = b["stop"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let json_schema = b
        .pointer("/json_schema/value")
        .filter(|v| !v.is_null())
        .cloned();
    let messages = b["messages"].as_array().cloned().unwrap_or_default();

    let split = split_messages(&messages);
    let system_append = compose_system_append(&split.leading_system);
    let system_hash = sha256_hex(&system_append);

    let can_cache_session =
        chat_id.is_some() && req_type != "quiet" && json_schema.is_none();
    let cache_key = chat_id
        .as_ref()
        .map(|cid| format!("{user_handle}:{cid}"))
        .unwrap_or_default();

    let client = match RUNTIME.get_client(&state.server_dir).await {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
    };

    // Acquire per-chat lock (for stateful reuse) or run an independent one-shot session.
    let slot_arc = can_cache_session.then(|| RUNTIME.chat_slot(&cache_key));
    let mut slot_guard = match slot_arc.as_ref() {
        Some(arc) => Some(arc.clone().lock_owned().await),
        None => None,
    };

    let cwd = workspace_dir_str(&state.server_dir);

    // Check if we can reuse the cached live ACP session cleanly.
    let ends_with_assistant = split.turns.last().is_some_and(|t| t.role == "assistant");
    let mut reused_session: Option<CachedSession> = None;
    let mut delta_turns_start: usize = 0;

    let normalized_effort = effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        .map(|s| s.to_ascii_lowercase());

    if let Some(guard) = slot_guard.as_mut() {
        if let Some(cached) = guard.take() {
            // If the user switched from an explicit effort back to Auto, reset the session so the model default applies.
            let reset_to_auto = cached.requested_effort.is_some() && normalized_effort.is_none();
            let prefix_matches = !reset_to_auto
                && cached.system_hash == system_hash
                && !ends_with_assistant
                && split.turns.len() > cached.sent_fingerprints.len()
                && cached
                    .sent_fingerprints
                    .iter()
                    .enumerate()
                    .all(|(i, fp)| split.turns[i].fingerprint == *fp);

            if prefix_matches {
                delta_turns_start = cached.sent_fingerprints.len();
                reused_session = Some(cached);
            } else {
                // History diverged (swipe, edit, delete, new character, or reset to auto) -> close old session.
                let old_sid = cached.session_id.clone();
                let c_close = client.clone();
                tokio::spawn(async move { c_close.close_session(&old_sid).await });
            }
        }
    }

    let (session_id, config_options, is_reused) = if let Some(mut sess) = reused_session {
        let model_changed = sess.model != model;
        let effort_changed = normalized_effort != sess.requested_effort;
        if model_changed || effort_changed {
            if let Err(e) = apply_model_and_effort(
                &client,
                &sess.session_id,
                &mut sess.config_options,
                if model_changed { &model } else { "" },
                if model_changed || effort_changed {
                    normalized_effort.as_deref()
                } else {
                    None
                },
            )
            .await
            {
                return json_error(StatusCode::BAD_GATEWAY, e.to_string());
            }
        }
        (sess.session_id, sess.config_options, true)
    } else {
        let params = json!({
            "cwd": cwd,
            "mcpServers": [],
            "_meta": {
                "antigravity": {
                    "systemPrompt": {
                        "append": system_append,
                    }
                }
            }
        });
        let sess_res = match client
            .request_timeout("session/new", params, RPC_CTRL_TIMEOUT)
            .await
        {
            Ok(v) => v,
            Err(e) => return json_error(StatusCode::BAD_GATEWAY, e.to_string()),
        };
        let sid = match sess_res["sessionId"].as_str().filter(|s| !s.is_empty()) {
            Some(s) => s.to_owned(),
            None => {
                return json_error(
                    StatusCode::BAD_GATEWAY,
                    "Antigravity ACP server returned no sessionId",
                );
            }
        };
        let mut cfg_opts = sess_res["configOptions"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if let Err(e) =
            apply_model_and_effort(&client, &sid, &mut cfg_opts, &model, normalized_effort.as_deref()).await
        {
            client.close_session(&sid).await;
            return json_error(StatusCode::BAD_GATEWAY, e.to_string());
        }
        (sid, cfg_opts, false)
    };

    let applied_thought_level = normalized_effort;

    let prompt_turns = if is_reused {
        &split.turns[delta_turns_start..]
    } else {
        &split.turns[..]
    };
    let prompt_blocks = build_prompt_blocks(
        prompt_turns,
        &split.trailing_system,
        json_schema.as_ref(),
        is_reused,
    );

    let all_input_fps: Vec<String> = split.turns.iter().map(|t| t.fingerprint.clone()).collect();

    // Register update subscriber BEFORE sending `session/prompt` so we never miss early chunks.
    let (upd_tx, mut upd_rx) = mpsc::unbounded_channel::<Value>();
    client.subscribers.insert(session_id.clone(), upd_tx);

    let prompt_client = client.clone();
    let prompt_sid = session_id.clone();
    let (done_tx, done_rx) = oneshot::channel::<std::result::Result<Value, RpcError>>();
    tokio::spawn(async move {
        let res = prompt_client
            .request(
                "session/prompt",
                json!({
                    "sessionId": prompt_sid,
                    "prompt": prompt_blocks,
                }),
            )
            .await;
        let _ = done_tx.send(res);
    });

    if !stream_mode {
        // Non-streaming path (Test Message, quiet prompts, summarization).
        let mut guard = SessionCleanupGuard {
            client: client.clone(),
            session_id: session_id.clone(),
            active: true,
            close_on_drop: !can_cache_session,
        };
        let mut scanner = StopScanner::new(stops);
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut done_rx = done_rx;
        let mut final_res: Option<std::result::Result<Value, RpcError>> = None;

        loop {
            tokio::select! {
                biased;
                maybe_upd = upd_rx.recv() => {
                    match maybe_upd {
                        Some(upd) => {
                            match upd["sessionUpdate"].as_str().unwrap_or("") {
                                "agent_thought_chunk" if include_reasoning => {
                                    if let Some(t) = upd.pointer("/content/text").and_then(Value::as_str) {
                                        reasoning.push_str(t);
                                    }
                                }
                                "agent_message_chunk" => {
                                    if let Some(t) = upd.pointer("/content/text").and_then(Value::as_str) {
                                        let (emit, hit) = scanner.push(t);
                                        content.push_str(&emit);
                                        if hit {
                                            client.cancel_session(&session_id).await;
                                            break;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        None => break,
                    }
                }
                res = &mut done_rx => {
                    final_res = res.ok();
                    // Drain any buffered update notifications queued right before prompt completion.
                    while let Ok(upd) = upd_rx.try_recv() {
                        match upd["sessionUpdate"].as_str().unwrap_or("") {
                            "agent_thought_chunk" if include_reasoning => {
                                if let Some(t) = upd.pointer("/content/text").and_then(Value::as_str) {
                                    reasoning.push_str(t);
                                }
                            }
                            "agent_message_chunk" => {
                                if let Some(t) = upd.pointer("/content/text").and_then(Value::as_str) {
                                    let (emit, hit) = scanner.push(t);
                                    content.push_str(&emit);
                                    if hit {
                                        break;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    break;
                }
            }
        }

        client.subscribers.remove(&session_id);
        content.push_str(&scanner.finish());
        guard.disarm();

        let hit_stop = scanner.stopped;
        let mut usage = Value::Null;
        if let Some(Err(rpc_err)) = final_res {
            if !hit_stop {
                client.close_session(&session_id).await;
                return json_error(StatusCode::BAD_GATEWAY, format_rpc_error(&rpc_err));
            }
        } else if let Some(Ok(v)) = final_res {
            usage = map_usage(&v["usage"]);
        }

        finalize_session_cache(
            &client,
            slot_guard,
            can_cache_session && !hit_stop && !content.is_empty(),
            session_id,
            system_hash,
            model.clone(),
            applied_thought_level,
            config_options,
            all_input_fps,
            &content,
        )
        .await;

        let mut msg = json!({
            "role": "assistant",
            "content": content,
        });
        if include_reasoning && !reasoning.is_empty() {
            msg["reasoning_content"] = json!(reasoning);
        }
        let mut resp = json!({
            "id": format!("acp-{}", Uuid::new_v4()),
            "object": "chat.completion",
            "created": unix_secs(),
            "model": model,
            "choices": [{
                "index": 0,
                "message": msg,
                "finish_reason": "stop",
            }],
        });
        if !usage.is_null() {
            resp["usage"] = usage;
        }
        return Json(resp).into_response();
    }

    // Streaming SSE path.
    let completion_id = format!("acp-{}", Uuid::new_v4());
    let created = unix_secs();

    let sse_stream = async_stream::stream! {
        let mut guard = SessionCleanupGuard {
            client: client.clone(),
            session_id: session_id.clone(),
            active: true,
            close_on_drop: true,
        };
        let mut scanner = StopScanner::new(stops);
        let mut full_content = String::new();
        let mut done_rx = done_rx;
        let mut rpc_error: Option<RpcError> = None;

        // Initial role delta frame.
        yield Ok::<Bytes, Infallible>(sse_chunk(
            &completion_id,
            created,
            &model,
            json!({ "role": "assistant" }),
            None,
        ));

        loop {
            tokio::select! {
                biased;
                maybe_upd = upd_rx.recv() => {
                    match maybe_upd {
                        Some(upd) => {
                            match upd["sessionUpdate"].as_str().unwrap_or("") {
                                "agent_thought_chunk" if include_reasoning => {
                                    if let Some(t) = upd.pointer("/content/text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                        yield Ok(sse_chunk(
                                            &completion_id,
                                            created,
                                            &model,
                                            json!({ "reasoning_content": t }),
                                            None,
                                        ));
                                    }
                                }
                                "agent_message_chunk" => {
                                    if let Some(t) = upd.pointer("/content/text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                        let (emit, hit) = scanner.push(t);
                                        if !emit.is_empty() {
                                            full_content.push_str(&emit);
                                            yield Ok(sse_chunk(
                                                &completion_id,
                                                created,
                                                &model,
                                                json!({ "content": emit }),
                                                None,
                                            ));
                                        }
                                        if hit {
                                            client.cancel_session(&session_id).await;
                                            break;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        None => break,
                    }
                }
                res = &mut done_rx => {
                    match res {
                        Ok(Err(e)) => rpc_error = Some(e),
                        Err(_) => rpc_error = Some(RpcError {
                            code: -32099,
                            message: "Antigravity ACP prompt task terminated".into(),
                        }),
                        Ok(Ok(_)) => {}
                    }
                    // Drain any trailing queued updates.
                    while let Ok(upd) = upd_rx.try_recv() {
                        match upd["sessionUpdate"].as_str().unwrap_or("") {
                            "agent_thought_chunk" if include_reasoning => {
                                if let Some(t) = upd.pointer("/content/text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                    yield Ok(sse_chunk(
                                        &completion_id,
                                        created,
                                        &model,
                                        json!({ "reasoning_content": t }),
                                        None,
                                    ));
                                }
                            }
                            "agent_message_chunk" => {
                                if let Some(t) = upd.pointer("/content/text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                    let (emit, hit) = scanner.push(t);
                                    if !emit.is_empty() {
                                        full_content.push_str(&emit);
                                        yield Ok(sse_chunk(
                                            &completion_id,
                                            created,
                                            &model,
                                            json!({ "content": emit }),
                                            None,
                                        ));
                                    }
                                    if hit {
                                        break;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    break;
                }
            }
        }

        client.subscribers.remove(&session_id);
        let tail = scanner.finish();
        if !tail.is_empty() {
            full_content.push_str(&tail);
            yield Ok(sse_chunk(
                &completion_id,
                created,
                &model,
                json!({ "content": tail }),
                None,
            ));
        }

        guard.disarm();
        let hit_stop = scanner.stopped;

        if let Some(err) = rpc_error
            && !hit_stop
        {
            client.close_session(&session_id).await;
            let err_payload = json!({ "error": { "message": format_rpc_error(&err) } });
            yield Ok(Bytes::from(format!("data: {err_payload}\n\n")));
            yield Ok(Bytes::from_static(b"data: [DONE]\n\n"));
            return;
        }

        finalize_session_cache(
            &client,
            slot_guard,
            can_cache_session && !hit_stop && !full_content.is_empty(),
            session_id,
            system_hash,
            model.clone(),
            applied_thought_level,
            config_options,
            all_input_fps,
            &full_content,
        )
        .await;

        yield Ok(sse_chunk(&completion_id, created, &model, json!({}), Some("stop")));
        yield Ok(Bytes::from_static(b"data: [DONE]\n\n"));
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"))
        .header(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"))
        .header("x-accel-buffering", HeaderValue::from_static("no"))
        .body(Body::from_stream(sse_stream.boxed()))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[allow(clippy::too_many_arguments)]
async fn finalize_session_cache(
    client: &AcpClient,
    slot_guard: Option<tokio::sync::OwnedMutexGuard<Option<CachedSession>>>,
    keep_session: bool,
    session_id: String,
    system_hash: String,
    model: String,
    thought_level: Option<String>,
    config_options: Vec<Value>,
    mut sent_fingerprints: Vec<String>,
    assistant_reply: &str,
) {
    if keep_session && let Some(mut guard) = slot_guard {
        let reply_fp = turn_fingerprint("assistant", None, assistant_reply, 0);
        sent_fingerprints.push(reply_fp);
        *guard = Some(CachedSession {
            session_id,
            system_hash,
            model,
            requested_effort: thought_level,
            config_options,
            sent_fingerprints,
            last_used: Instant::now(),
        });
        drop(guard);
        RUNTIME.evict_old_sessions(client).await;
    } else {
        drop(slot_guard);
        client.close_session(&session_id).await;
    }
}

fn map_usage(u: &Value) -> Value {
    if !u.is_object() {
        return Value::Null;
    }
    json!({
        "prompt_tokens": u["inputTokens"].as_u64().unwrap_or(0),
        "completion_tokens": u["outputTokens"].as_u64().unwrap_or(0),
        "total_tokens": u["totalTokens"].as_u64().unwrap_or(0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_scanner_handles_split_utf8_and_earliest_match() {
        let mut sc = StopScanner::new(vec!["\nUser:".into(), "STOP".into()]);
        let (a, hit) = sc.push("Hello world\nUs");
        assert!(!hit);
        assert_eq!(a, "Hello wor");
        let (b, hit) = sc.push("er: ignored");
        assert!(hit);
        assert_eq!(b, "ld");
        assert_eq!(sc.finish(), "");

        let mut sc2 = StopScanner::new(vec!["XYZ".into()]);
        let (c, hit) = sc2.push("héllo 🌍");
        assert!(!hit);
        let tail = sc2.finish();
        assert_eq!(format!("{c}{tail}"), "héllo 🌍");
    }

    #[test]
    fn split_messages_extracts_leading_and_trailing_system() {
        let msgs = vec![
            json!({"role":"system","content":"Persona"}),
            json!({"role":"system","content":"World Info"}),
            json!({"role":"user","content":"Hi"}),
            json!({"role":"assistant","content":"Hello!"}),
            json!({"role":"user","content":"How are you?"}),
            json!({"role":"system","content":"Post-history note"}),
        ];
        let sp = split_messages(&msgs);
        assert_eq!(sp.leading_system, "Persona\n\nWorld Info");
        assert_eq!(sp.trailing_system, "Post-history note");
        assert_eq!(sp.turns.len(), 3);
        assert_eq!(sp.turns[2].text, "How are you?");
    }

    #[test]
    fn parse_models_prefers_config_options() {
        let sess = json!({
            "configOptions": [{
                "id": "model",
                "options": [
                    {"value": "gemini-4-neon", "name": "Gemini 4 Neon"},
                    {"value": "claude-opus-5-5", "name": "Claude Opus 5.5"}
                ]
            }]
        });
        let ms = parse_models_from_session(&sess);
        assert_eq!(ms.len(), 2);
        assert_eq!(ms[0]["id"], "gemini-4-neon");
        assert_eq!(ms[0]["name"], "Gemini 4 Neon");
    }

    #[test]
    fn parse_usage_output_extracts_groups_and_percentages() {
        let raw = json!({
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "description": "Shared quota",
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "description": "Gemini group",
                            "buckets": [
                                { "id": "gemini-weekly", "name": "Weekly Limit Remaining", "window": "weekly", "remaining_fraction": 0.894, "reset_time": "2026-12-16T13:24:37Z", "description": "Weekly" },
                                { "id": "gemini-5h", "name": "Five Hour Limit Remaining", "window": "5h", "remaining_fraction": 0.639, "reset_time": "2026-12-09T18:24:37Z", "description": "5h" }
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "description": "3P group",
                            "buckets": [
                                { "id": "3p-weekly", "name": "Weekly Limit Remaining", "window": "weekly", "remaining_fraction": 0.986, "reset_time": "2026-12-16T13:34:17Z", "description": "Weekly" },
                                { "id": "3p-5h", "name": "Five Hour Limit Remaining", "window": "5h", "remaining_fraction": 0.973, "reset_time": "2026-12-09T18:34:17Z", "description": "5h" }
                            ]
                        }
                    ]
                }
            }
        });
        let parsed = parse_usage_output(&raw).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["groups"][0]["id"], "gemini");
        assert_eq!(parsed["groups"][0]["buckets"][0]["remainingPercent"], 89);
        assert_eq!(parsed["groups"][0]["buckets"][1]["remainingPercent"], 64);
        assert_eq!(parsed["groups"][1]["id"], "claude");
        assert_eq!(parsed["groups"][1]["buckets"][0]["remainingPercent"], 99);
        assert_eq!(parsed["groups"][1]["buckets"][1]["remainingPercent"], 97);
    }
}
