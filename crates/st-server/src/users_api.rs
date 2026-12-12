use std::{
    io::{self, Read, Write},
    net::IpAddr,
    path::{Path as FsPath, PathBuf},
    sync::Mutex,
};

use axum::{
    Extension, Json, Router,
    body::Body,
    extract::{Path, Query, Request, State},
    http::{HeaderValue, StatusCode as S, Uri, header},
    middleware::{Next, from_fn},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use chrono::Utc;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use st_core::{
    AppState, UserContext, UserProfile,
    state::{extract_form_or_json, json_error},
    users::{DEFAULT_USER_HANDLE, generate_salt, hash_password, verify_password},
    util::{backup_timestamp, sanitize_filename, slugify},
};
use bytes::Bytes;
use hyper::body::Frame;
use tokio::sync::mpsc;

use crate::middleware::{
    SessionHandle, basic_credentials, basic_user, matches_ip, rate_key,
    require_login_middleware, retry_after, serve_file, socket_ip,
};

type Reply = Result<Response, Response>;
const LOGIN_LIMIT: &str = "Too many attempts. Try again later or recover your password.";
const CODE_LIMIT: &str = "Too many attempts. Try again later or contact your admin.";

fn now() -> i64 { Utc::now().timestamp_millis() }
fn empty() -> Response { S::NO_CONTENT.into_response() }
fn internal() -> Response { (S::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response() }
fn missing() -> Response { json_error(S::BAD_REQUEST, "Missing required fields") }
fn io_failure(e: io::Error) -> Response { tracing::error!(%e, "Account storage error"); internal() }

fn found(location: &str) -> Response {
    (S::FOUND, [(header::LOCATION, location)]).into_response()
}

fn query_flag(uri: &Uri, key: &str) -> bool {
    Query::<Vec<(String, String)>>::try_from_uri(uri).is_ok_and(|pairs| {
        let mut values = pairs.0.iter().filter(|(k, _)| k == key);
        values.next().is_some_and(|(_, v)| !v.is_empty() || values.next().is_some())
    })
}

pub async fn csrf_token_handler(State(state): State<AppState>, Extension(handle): Extension<SessionHandle>) -> Response {
    if state.config.disable_csrf() { return Json(json!({"token": "disabled"})).into_response(); }
    let mut guard = handle.lock();
    let Some(s) = guard.as_mut() else { return internal() };
    let token = s.csrf_token.get_or_insert_with(|| {
        // Two independent 16-byte random salts supply 256 bits of entropy.
        hex::encode(Sha256::digest(format!("{}{}", generate_salt(), generate_salt())))
    });
    Json(json!({"token": token})).into_response()
}

pub async fn index_handler(State(state): State<AppState>, req: Request) -> Response {
    let user = req.extensions().get::<UserContext>();
    let handle = user.map_or(DEFAULT_USER_HANDLE, |u| &u.profile.handle);
    let ua = req.headers().get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("");
    let bust = state.cache_buster_seen.insert(format!("{handle}-{:x}", Sha256::digest(ua)))
        && state.config.get_bool("cacheBuster.enabled", false)
        && regex::RegexBuilder::new(&state.config.get_string("cacheBuster.userAgentPattern", "")).case_insensitive(true).build().map_or(true, |r| r.is_match(ua));
    let mut r = if state.config.enable_user_accounts() && user.is_none() {
        let query = req.uri().query().and_then(|s| s.split('?').next()).filter(|s| !s.is_empty());
        found(&query.map_or_else(|| "/login".into(), |q| format!("/login?{q}")))
    } else { serve_file(state.server_dir.join("public/index.html"), req).await };
    if bust { r.headers_mut().insert("clear-site-data", HeaderValue::from_static("\"cache\"")); }
    r
}

// URLSearchParams uses application/x-www-form-urlencoded encoding, including '+' for space.
fn form_value(value: &str) -> String {
    const HEX: &[u8] = b"0123456789ABCDEF";
    let mut out = String::new();
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => out.push(b as char),
            b' ' => out.push('+'),
            _ => { out.push('%'); out.push(HEX[(b >> 4) as usize] as char); out.push(HEX[(b & 15) as usize] as char); }
        }
    }
    out
}

pub async fn callback_handler(source: Option<Path<String>>, uri: Uri) -> Response {
    let mut params = Vec::new();
    if let Some(Path(s)) = source && !s.is_empty() { params.push(format!("source={}", form_value(&s))); }
    if let Some(q) = uri.query().and_then(|s| s.split('?').next()).filter(|s| !s.is_empty()) { params.push(format!("query={}", form_value(q))); }
    Redirect::temporary(&format!("/?{}", params.join("&"))).into_response()
}

fn sign_in(handle: &SessionHandle, user: &UserProfile) -> Result<(), Response> {
    let mut guard = handle.lock();
    let session = guard.as_mut().ok_or_else(internal)?;
    session.handle = Some(user.handle.clone());
    session.version = Some(user.session_version());
    Ok(())
}

fn auto_user(state: &AppState, remote: Option<IpAddr>, headers: &http::HeaderMap) -> Option<UserProfile> {
    if let [handle] = state.users.list_handles().as_slice() && let Some(u) = state.users.get_profile(handle).filter(|u| u.password.is_empty()) { return Some(u); }
    let proxies = state.config.get_string_vec("sso.trustedProxies", vec!["127.0.0.1".into(), "::1".into()]);
    if (proxies.len() == 1 && proxies[0] == "*") || remote.is_some_and(|ip| matches_ip(ip, &proxies)) {
        for (flag, name) in [("sso.autheliaAuth", "remote-user"), ("sso.authentikAuth", "x-authentik-username")] {
            if state.config.get_bool(flag, false) && let Some(id) = headers.get(name).and_then(|v| v.to_str().ok()) && let Some(u) = state.users.get_profile(&id.to_lowercase()).filter(|u| u.enabled) { return Some(u); }
        }
    }
    if state.config.basic_auth_mode() && state.config.get_bool("perUserBasicAuth", false) {
        let (name, pass) = basic_credentials(headers)?;
        return basic_user(state, &name, &pass);
    }
    None
}

pub async fn login_page_handler(State(state): State<AppState>, req: Request) -> Response {
    if !state.config.enable_user_accounts() { return found("/"); }
    if req.extensions().get::<UserContext>().is_none() && !query_flag(req.uri(), "noauto") && let Some(handle) = req.extensions().get::<SessionHandle>().cloned() {
        let (app, ip, headers) = (state.clone(), socket_ip(&req), req.headers().clone());
        if let Ok(Some(user)) = tokio::task::spawn_blocking(move || auto_user(&app, ip, &headers)).await && sign_in(&handle, &user).is_ok() { return found("/"); }
    }
    serve_file(state.server_dir.join("public/login.html"), req).await
}

pub async fn ping_handler(Extension(handle): Extension<SessionHandle>, uri: Uri) -> Response {
    if query_flag(&uri, "extend") && let Some(s) = handle.lock().as_mut() { s.touch = Some(now()); }
    empty()
}

pub async fn version_handler(State(state): State<AppState>) -> Response { Json(&state.version).into_response() }

fn truthy(v: &Value) -> bool {
    match v { Value::Null => false, Value::Bool(b) => *b, Value::Number(n) => n.as_f64() != Some(0.), Value::String(s) => !s.is_empty(), _ => true }
}

fn required<'a>(b: &'a Value, key: &str) -> Result<&'a str, Response> { b[key].as_str().filter(|s| !s.is_empty()).ok_or_else(missing) }
fn profile(state: &AppState, id: &str) -> Result<UserProfile, Response> { state.users.get_profile(id).ok_or_else(|| json_error(S::NOT_FOUND, "User not found")) }
fn enabled(p: &UserProfile) -> Result<(), Response> { if p.enabled { Ok(()) } else { Err(json_error(S::FORBIDDEN, "User is disabled")) } }
fn limit(result: Result<(), u64>, msg: &str) -> Result<(), Response> { result.map_err(|secs| retry_after(json_error(S::TOO_MANY_REQUESTS, msg), secs)) }
fn authorize(user: &UserProfile, id: &str) -> Result<(), Response> { if user.admin || user.handle == id { Ok(()) } else { Err(json_error(S::FORBIDDEN, "Unauthorized")) } }

fn check_password(p: &UserProfile, supplied: &Value, status: S, message: &str) -> Result<(), Response> {
    if p.password.is_empty() || verify_password(supplied.as_str().ok_or_else(internal)?, &p.salt, &p.password) { Ok(()) } else { Err(json_error(status, message)) }
}

fn change_password(state: &AppState, p: &mut UserProfile, password: &Value, session: &SessionHandle) -> Result<(), Response> {
    if truthy(password) {
        p.salt = generate_salt();
        p.password = hash_password(password.as_str().ok_or_else(internal)?, &p.salt);
    } else { p.salt.clear(); p.password.clear(); }
    state.users.save_profile(p).map_err(io_failure)?;
    if let Some(s) = session.lock().as_mut() && s.handle.as_deref() == Some(p.handle.as_str()) { s.version = Some(p.session_version()); }
    Ok(())
}

fn view(state: &AppState, p: &UserProfile) -> Value {
    json!({"handle":p.handle, "name":p.name, "created":p.created, "password":!p.password.is_empty(), "avatar":state.users.get_user_avatar(&p.handle)})
}

// Store operations are synchronous. Serialize read-modify-write transactions (including
// code verification and consumption) off the executor, not just individual file writes.
static ACCOUNT_WRITE: Mutex<()> = Mutex::new(());

type Operation = fn(&AccountRequest) -> Reply;
struct AccountRequest {
    state: AppState,
    user: Option<UserContext>,
    session: SessionHandle,
    ip: String,
    body: Value,
}
impl AccountRequest {
    fn user(&self) -> Result<&UserContext, Response> { self.user.as_ref().ok_or_else(|| S::FORBIDDEN.into_response()) }
}

fn endpoint(op: Operation, write: bool) -> axum::routing::MethodRouter<AppState> {
    post(move |State(state): State<AppState>, Extension(session): Extension<SessionHandle>, req: Request| async move {
        let ip = rate_key(&state.config, &req);
        let user = req.extensions().get::<UserContext>().cloned();
        let body = match extract_form_or_json(req).await { Ok((b, _)) => b, Err(s) => return s.into_response() };
        tokio::task::spawn_blocking(move || {
            let _guard = write.then(|| ACCOUNT_WRITE.lock().unwrap_or_else(|e| e.into_inner()));
            op(&AccountRequest { state, user, session, ip, body }).unwrap_or_else(|r| r)
        }).await.unwrap_or_else(|_| internal())
    })
}

fn list(r: &AccountRequest) -> Reply {
    if r.state.config.get_bool("enableDiscreetLogin", false) { return Ok(empty()); }
    Ok(Json(r.state.users.list_profiles().iter().filter(|p| p.enabled).map(|p| view(&r.state, p)).collect::<Vec<_>>()).into_response())
}

fn login(r: &AccountRequest) -> Reply {
    let id = required(&r.body, "handle")?;
    let limiter = &r.state.rate_limiters.login;
    limit(limiter.consume(&r.ip), LOGIN_LIMIT)?;
    let p = r.state.users.get_profile(id).ok_or_else(|| json_error(S::FORBIDDEN, "Incorrect credentials"))?;
    enabled(&p)?;
    check_password(&p, &r.body["password"], S::FORBIDDEN, "Incorrect credentials")?;
    sign_in(&r.session, &p)?;
    limiter.delete(&r.ip);
    Ok(Json(json!({"handle":p.handle})).into_response())
}

fn recover_step1(r: &AccountRequest) -> Reply {
    let id = required(&r.body, "handle")?;
    limit(r.state.rate_limiters.recover.consume(&r.ip), CODE_LIMIT)?;
    let p = profile(&r.state, id)?;
    enabled(&p)?;
    println!("{}, your password recovery code is: {}", p.name, r.state.recovery_codes.generate(id));
    Ok(empty())
}

fn recover_step2(r: &AccountRequest) -> Reply {
    let id = required(&r.body, "handle")?;
    let code = &r.body["code"];
    if !truthy(code) { return Err(missing()); }
    let p = profile(&r.state, id);
    let limiter = &r.state.rate_limiters.recover;
    limit(limiter.check(&r.ip), CODE_LIMIT)?;
    let mut p = p?;
    enabled(&p)?;
    if !code.as_str().is_some_and(|s| r.state.recovery_codes.verify(id, s)) {
        limit(limiter.consume(&r.ip), CODE_LIMIT)?;
        return Err(json_error(S::FORBIDDEN, "Incorrect code"));
    }
    change_password(&r.state, &mut p, &r.body["newPassword"], &r.session)?;
    r.state.recovery_codes.remove(id);
    limiter.delete(&r.ip);
    Ok(empty())
}

/// Both users routers have their /api/users prefix already applied; merge them.
pub fn users_public_router() -> Router<AppState> {
    Router::new().nest("/api/users", Router::new()
        .route("/list", endpoint(list, false)).route("/login", endpoint(login, false))
        .route("/recover-step1", endpoint(recover_step1, true)).route("/recover-step2", endpoint(recover_step2, true)))
}

async fn me(State(state): State<AppState>, Extension(user): Extension<UserContext>) -> Response {
    tokio::task::spawn_blocking(move || {
        let mut v = view(&state, &user.profile);
        v["admin"] = user.profile.admin.into();
        Json(v).into_response()
    }).await.unwrap_or_else(|_| internal())
}

fn logout(r: &AccountRequest) -> Reply {
    r.session.lock().take().ok_or_else(internal)?;
    Ok(empty())
}

fn avatar(r: &AccountRequest) -> Reply {
    let id = required(&r.body, "handle")?;
    authorize(&r.user()?.profile, id)?;
    let url = r.body["avatar"].as_str().ok_or_else(internal)?;
    if !url.is_empty() && !url.starts_with("data:image/") { return Err(json_error(S::BAD_REQUEST, "Invalid data URL")); }
    profile(&r.state, id)?;
    r.state.users.set_avatar(id, url).map_err(io_failure)?;
    Ok(empty())
}

fn password(r: &AccountRequest) -> Reply {
    let id = required(&r.body, "handle")?;
    let actor = &r.user()?.profile;
    authorize(actor, id)?;
    let mut p = profile(&r.state, id)?;
    enabled(&p)?;
    if !actor.admin { check_password(&p, &r.body["oldPassword"], S::FORBIDDEN, "Incorrect password")?; }
    change_password(&r.state, &mut p, &r.body["newPassword"], &r.session)?;
    Ok(empty())
}

fn name(r: &AccountRequest) -> Reply {
    let id = required(&r.body, "handle")?;
    let name = required(&r.body, "name")?;
    authorize(&r.user()?.profile, id)?;
    let mut p = profile(&r.state, id)?;
    p.name = name.into();
    r.state.users.save_profile(&p).map_err(io_failure)?;
    Ok(empty())
}

fn force(result: io::Result<()>) -> Result<(), Response> {
    match result { Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()), other => other.map_err(io_failure) }
}

// Never treat an arbitrary admin-supplied path, an internal directory (_storage),
// a Windows device, or a root symlink as a user data directory.
fn account_root(state: &AppState, id: &str) -> Result<PathBuf, Response> {
    let invalid = || json_error(S::BAD_REQUEST, "Invalid handle");
    if id.is_empty() || slugify(id) != id || sanitize_filename(id) != id { return Err(invalid()); }
    let root = state.data_root.join(id);
    match std::fs::symlink_metadata(&root) {
        Ok(m) if !m.is_dir() || m.is_symlink() => Err(invalid()),
        Ok(_) => Ok(root),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(root),
        Err(e) => Err(io_failure(e)),
    }
}

fn reset_settings(r: &AccountRequest) -> Reply {
    let p = &r.user()?.profile;
    check_password(p, &r.body["password"], S::FORBIDDEN, "Incorrect password")?;
    force(std::fs::remove_file(account_root(&r.state, &p.handle)?.join("settings.json")))?;
    Ok(empty())
}

fn reset_step1(r: &AccountRequest) -> Reply {
    let p = &r.user()?.profile;
    limit(r.state.rate_limiters.reset.check(&r.ip), CODE_LIMIT)?;
    println!("{}, your account reset code is: {}", p.name, r.state.reset_codes.generate(&p.handle));
    Ok(empty())
}

fn reset_step2(r: &AccountRequest) -> Reply {
    let p = &r.user()?.profile;
    let code = &r.body["code"];
    if !truthy(code) { return Err(missing()); }
    check_password(p, &r.body["password"], S::BAD_REQUEST, "Incorrect password")?;
    let limiter = &r.state.rate_limiters.reset;
    limit(limiter.check(&r.ip), CODE_LIMIT)?;
    if !code.as_str().is_some_and(|c| r.state.reset_codes.verify(&p.handle, c)) {
        limit(limiter.consume(&r.ip), CODE_LIMIT)?;
        return Err(json_error(S::BAD_REQUEST, "Incorrect code"));
    }
    force(std::fs::remove_dir_all(account_root(&r.state, &p.handle)?))?;
    r.user()?.directories.ensure_all().map_err(io_failure)?;
    r.state.reset_codes.remove(&p.handle);
    limiter.delete(&r.ip);
    Ok(empty())
}

fn admin_get(r: &AccountRequest) -> Reply {
    let rows = r.state.users.list_profiles().iter().map(|p| {
        let mut v = view(&r.state, p);
        v["admin"] = p.admin.into(); v["enabled"] = p.enabled.into(); v
    }).collect::<Vec<_>>();
    Ok(Json(rows).into_response())
}

fn admin_flag(r: &AccountRequest, action: &str) -> Reply {
    let id = required(&r.body, "handle")?;
    if matches!(action, "disable" | "demote") && id == r.user()?.profile.handle { return Err(json_error(S::BAD_REQUEST, format!("Cannot {action} yourself"))); }
    let mut p = profile(&r.state, id)?;
    match action { "enable" | "disable" => p.enabled = action == "enable", "promote" | "demote" => p.admin = action == "promote", _ => unreachable!() }
    r.state.users.save_profile(&p).map_err(io_failure)?;
    Ok(empty())
}

fn create(r: &AccountRequest) -> Reply {
    let handle = slugify(required(&r.body, "handle")?);
    let name = required(&r.body, "name")?.to_owned();
    account_root(&r.state, &handle)?;
    if r.state.users.get_profile(&handle).is_some() { return Err(json_error(S::CONFLICT, "User already exists")); }
    let salt = generate_salt();
    let password = if truthy(&r.body["password"]) { hash_password(r.body["password"].as_str().ok_or_else(internal)?, &salt) } else { String::new() };
    let p = UserProfile { handle, name, created: now(), password, salt, admin: truthy(&r.body["admin"]), enabled: true };
    r.state.users.get_directories(&p.handle).ensure_all().map_err(io_failure)?;
    r.state.users.save_profile(&p).map_err(io_failure)?;
    Ok(Json(json!({"handle": p.handle})).into_response())
}

fn delete(r: &AccountRequest) -> Reply {
    let id = required(&r.body, "handle")?;
    if id == r.user()?.profile.handle { return Err(json_error(S::BAD_REQUEST, "Cannot delete yourself")); }
    if id == DEFAULT_USER_HANDLE { return Err(json_error(S::BAD_REQUEST, "Sorry, but the default user cannot be deleted. It is required as a fallback.")); }
    let root = truthy(&r.body["purge"]).then(|| account_root(&r.state, id)).transpose()?;
    r.state.users.delete_profile(id).map_err(io_failure)?;
    if let Some(root) = root { force(std::fs::remove_dir_all(root))?; }
    Ok(empty())
}

async fn admin_gate(req: Request, next: Next) -> Response {
    if !req.extensions().get::<UserContext>().is_some_and(|u| u.profile.admin) { return (S::FORBIDDEN, "Forbidden").into_response(); }
    next.run(req).await
}

pub fn users_private_and_admin_router() -> Router<AppState> {
    let admin = Router::new()
        .route("/get", endpoint(admin_get, false))
        .route("/disable", endpoint(|r| admin_flag(r, "disable"), true))
        .route("/enable", endpoint(|r| admin_flag(r, "enable"), true))
        .route("/promote", endpoint(|r| admin_flag(r, "promote"), true))
        .route("/demote", endpoint(|r| admin_flag(r, "demote"), true))
        .route("/create", endpoint(create, true))
        .route("/delete", endpoint(delete, true))
        .route("/slugify", endpoint(|r| Ok(slugify(required(&r.body, "text")?).into_response()), false))
        .route_layer(from_fn(admin_gate));
    let private = Router::new()
        .route("/logout", endpoint(logout, false))
        .route("/me", get(me))
        .route("/change-avatar", endpoint(avatar, true))
        .route("/change-password", endpoint(password, true))
        .route("/backup", endpoint(backup, false))
        .route("/reset-settings", endpoint(reset_settings, true))
        .route("/change-name", endpoint(name, true))
        .route("/reset-step1", endpoint(reset_step1, true))
        .route("/reset-step2", endpoint(reset_step2, true));
    Router::new().nest("/api/users", private.merge(admin).route_layer(from_fn(require_login_middleware)))
}

// Stored ZIP32 with data descriptors: only the central directory and one file chunk
// are buffered. Offsets and sizes are checked; never silently truncate a ZIP64 size.
fn zip_err() -> io::Error { io::Error::other("Archive exceeds stored ZIP32 limits") }
fn u16le(out: &mut impl Write, n: u16) -> io::Result<()> { out.write_all(&n.to_le_bytes()) }
fn u32le(out: &mut impl Write, n: u32) -> io::Result<()> { out.write_all(&n.to_le_bytes()) }

struct StoredZip<W> { out: W, offset: u32, count: u16, central: Vec<u8> }
impl<W: Write> StoredZip<W> {
    fn entry(&mut self, name: &str, file: Option<std::fs::File>) -> io::Result<()> {
        const CRC_TABLE: [u32; 256] = {
            let mut table = [0; 256]; let mut i = 0;
            while i < 256 { let mut c = i as u32; let mut k = 0; while k < 8 { c = (c >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(c & 1)); k += 1; } table[i] = c; i += 1; } table
        };
        let len = u16::try_from(name.len()).map_err(|_| zip_err())?;
        self.count = self.count.checked_add(1).ok_or_else(zip_err)?;
        let dir = file.is_none();
        let mut local = Vec::with_capacity(30);
        u32le(&mut local, 0x04034b50)?;
        for n in [20, 0x0808, 0, 0, 0x21] { u16le(&mut local, n)?; }
        local.extend_from_slice(&[0; 12]); u16le(&mut local, len)?; u16le(&mut local, 0)?;
        self.out.write_all(&local)?; self.out.write_all(name.as_bytes())?;
        let (mut crc, mut size) = (!0u32, 0u32);
        if let Some(mut f) = file {
            let mut buf = [0u8; 32 * 1024];
            loop { let n = f.read(&mut buf)?; if n == 0 { break; }
                size = size.checked_add(n as u32).ok_or_else(zip_err)?;
                for &b in &buf[..n] { crc = CRC_TABLE[((crc as u8) ^ b) as usize] ^ (crc >> 8); }
                self.out.write_all(&buf[..n])?;
            }
        }
        for n in [0x08074b50, !crc, size, size] { u32le(&mut self.out, n)?; }
        let c = &mut self.central;
        u32le(c, 0x02014b50)?; u16le(c, 20)?; c.write_all(&local[4..14])?;
        for n in [!crc, size, size] { u32le(c, n)?; }
        for n in [len, 0, 0, 0, 0] { u16le(c, n)?; }
        u32le(c, if dir { 0x10 } else { 0 })?; u32le(c, self.offset)?; c.write_all(name.as_bytes())?;
        self.offset = self.offset.checked_add(46 + u32::from(len)).and_then(|n| n.checked_add(size)).ok_or_else(zip_err)?;
        Ok(())
    }

    fn tree(&mut self, dir: &FsPath, prefix: &str, keys: bool) -> io::Result<()> {
        for child in std::fs::read_dir(dir)? {
            let child = child?; let ty = child.file_type()?;
            if !ty.is_file() && !ty.is_dir() { continue; }
            let leaf = child.file_name().into_string().map_err(|_| io::Error::other("Non-UTF8 backup filename"))?;
            if leaf.contains(['\\', ':']) { return Err(io::Error::other("Nonportable backup filename")); }
            let mut name = format!("{prefix}{leaf}");
            if !keys && (name == "secrets.json" || (prefix == "backups/" && leaf.starts_with("secrets_migration_") && leaf.ends_with(".json"))) { continue; }
            if ty.is_dir() { name.push('/'); self.entry(&name, None)?; self.tree(&child.path(), &name, keys)?; }
            else { self.entry(&name, Some(std::fs::File::open(child.path())?))?; }
        }
        Ok(())
    }

    fn finish(mut self) -> io::Result<()> {
        let len = u32::try_from(self.central.len()).map_err(|_| zip_err())?;
        self.offset.checked_add(len).and_then(|v| v.checked_add(22)).ok_or_else(zip_err)?;
        self.out.write_all(&self.central)?; u32le(&mut self.out, 0x06054b50)?;
        for n in [0, 0, self.count, self.count] { u16le(&mut self.out, n)?; }
        u32le(&mut self.out, len)?; u32le(&mut self.out, self.offset)?; u16le(&mut self.out, 0)?;
        self.out.flush()
    }
}

fn backup(r: &AccountRequest) -> Reply {
    if !r.state.config.get_bool("backups.allowFullDataBackup", true) { return Err(json_error(S::FORBIDDEN, "Full data backup is disabled")); }
    let id = required(&r.body, "handle")?;
    authorize(&r.user()?.profile, id)?;
    let root = account_root(&r.state, id)?;
    let keys = r.state.config.allow_keys_exposure();
    let archive_error = |e: io::Error| json_error(S::INTERNAL_SERVER_ERROR, e.to_string());
    std::fs::read_dir(&root).map_err(archive_error)?;
    let (tx, rx) = mpsc::channel(2);
    tokio::task::spawn_blocking(move || {
        let out = io::BufWriter::with_capacity(32 * 1024, ArchiveWriter(tx.clone()));
        let mut zip = StoredZip { out, offset: 0, count: 0, central: Vec::new() };
        if let Err(e) = zip.tree(&root, "", keys).and_then(|_| zip.finish()) {
            let _ = tx.blocking_send(Err(e));
        }
    });
    let disposition = format!("attachment; filename=\"{id}-{}.zip\"", backup_timestamp());
    Ok(([(header::CONTENT_TYPE, "application/zip"), (header::CONTENT_DISPOSITION, disposition.as_str())], Body::new(ArchiveBody(rx))).into_response())
}

struct ArchiveWriter(mpsc::Sender<io::Result<Bytes>>);
impl Write for ArchiveWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.blocking_send(Ok(Bytes::copy_from_slice(data))).map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

struct ArchiveBody(mpsc::Receiver<io::Result<Bytes>>);
impl hyper::body::Body for ArchiveBody {
    type Data = Bytes;
    type Error = io::Error;
    fn poll_frame(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<io::Result<Frame<Bytes>>>> {
        self.0.poll_recv(cx).map(|item| item.map(|chunk| chunk.map(Frame::data)))
    }
}
