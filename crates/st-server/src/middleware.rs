use std::{
    net::{IpAddr, SocketAddr},
    path::{Path as FsPath, PathBuf},
    sync::{Arc, LazyLock, Mutex, MutexGuard},
    time::Instant,
};

use axum::{
    Router,
    extract::{ConnectInfo, FromRequest, Path, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode as S, header, uri::Authority},
    middleware::Next,
    response::{Html, IntoResponse, Response},
    routing::get,
};
use base64::{Engine, engine::general_purpose::{STANDARD, STANDARD_NO_PAD}};
use chrono::Utc;
use ipnet::IpNet;
use st_core::{
    AppConfig, AppState, SessionData, StBody, UserContext, UserProfile,
    http_client::forward_fetch_response,
    state::{find_compiled_lib_js, maybe_add_firefox_cache_header},
    users::verify_password,
    util::is_path_under_parent,
};
use tokio::{fs, io::AsyncWriteExt};
use tower::ServiceExt;
use tower_http::services::ServeFile;

// st-server does not declare parking_lot. No session guard crosses an await.
#[derive(Clone, Debug)]
pub struct SessionHandle(pub Arc<Mutex<Option<SessionData>>>);

impl SessionHandle {
    pub fn lock(&self) -> MutexGuard<'_, Option<SessionData>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub(crate) fn socket_ip(req: &Request) -> Option<IpAddr> {
    req.extensions().get::<ConnectInfo<SocketAddr>>().map(|addr| addr.0.ip().to_canonical())
}

fn forwarded_ip<'a>(cfg: &AppConfig, headers: &'a HeaderMap) -> Option<&'a str> {
    for (name, key, default) in [("x-real-ip", "forwardedHeaders.xRealIp", true),
        ("cf-connecting-ip", "forwardedHeaders.cfConnectingIp", false),
        ("x-forwarded-for", "forwardedHeaders.xForwardedFor", true)] {
        if cfg.get_bool(key, default) && let Some(s) = headers.get(name).and_then(|v| v.to_str().ok()).filter(|s| !s.is_empty()) {
            return if name == "x-forwarded-for" { s.split(',').next().map(str::trim).filter(|s| !s.is_empty()) } else { Some(s) };
        }
    }
    None
}

fn client_key(socket: Option<IpAddr>, forwarded: Option<&str>) -> String {
    let mut key = socket.map(|ip| ip.to_string()).unwrap_or_else(|| "unknown".into());
    if let Some(ip) = forwarded { key.push_str(&format!(" (forwarded: {ip})")); }
    key
}

pub(crate) fn rate_key(cfg: &AppConfig, req: &Request) -> String {
    client_key(socket_ip(req), if cfg.get_bool("rateLimiting.preferRealIpHeader", false) { forwarded_ip(cfg, req.headers()) } else { None })
}

pub(crate) fn matches_ip(ip: IpAddr, entries: &[String]) -> bool {
    entries.iter().any(|s| s.parse::<IpNet>().is_ok_and(|n| n.contains(&ip))
        || s.parse::<IpAddr>().is_ok_and(|entry| entry.to_canonical() == ip))
}

pub(crate) fn basic_credentials(headers: &HeaderMap) -> Option<(String, String)> {
    let encoded = basic_token(headers)?;
    let raw = STANDARD.decode(encoded).or_else(|_| STANDARD_NO_PAD.decode(encoded)).ok()?;
    let text = String::from_utf8(raw).ok()?;
    let (name, password) = text.split_once(':').unwrap_or((&text, ""));
    Some((name.into(), password.into()))
}

fn basic_token(headers: &HeaderMap) -> Option<&str> {
    let mut fields = headers.get(header::AUTHORIZATION)?.to_str().ok()?.split(' ');
    (fields.next()? == "Basic").then(|| fields.next()).flatten().filter(|s| !s.is_empty())
}

pub(crate) fn basic_user(state: &AppState, name: &str, password: &str) -> Option<UserProfile> {
    state.users.get_profile(name).filter(|u| u.enabled && !u.password.is_empty() && verify_password(password, &u.salt, &u.password))
}

async fn error_page(state: &AppState, name: &str) -> String {
    fs::read_to_string(state.data_root.join("_errors").join(name)).await.unwrap_or_default()
}

pub(crate) fn retry_after(mut response: Response, seconds: u64) -> Response {
    response.headers_mut().insert(header::RETRY_AFTER, seconds.into());
    response
}

async fn basic_gate(state: &AppState, headers: &HeaderMap, key: &str) -> Option<Response> {
    let limiter = &state.rate_limiters.basic_auth;
    let limited = |secs| retry_after((S::TOO_MANY_REQUESTS, "Too Many Requests").into_response(), secs);
    if basic_token(headers).is_some() {
        if let Err(secs) = limiter.check(key) { return Some(limited(secs)); }
        if let Some((name, password)) = basic_credentials(headers) {
            let cfg = &state.config;
            let valid = if cfg.enable_user_accounts() && cfg.get_bool("perUserBasicAuth", false) {
                let state = state.clone();
                match tokio::task::spawn_blocking(move || basic_user(&state, &name, &password).is_some()).await {
                    Ok(valid) => valid,
                    Err(_) => return Some(S::INTERNAL_SERVER_ERROR.into_response()),
                }
            } else {
                cfg.get_opt_string("basicAuthUser.username").as_deref() == Some(name.as_str())
                    && cfg.get_opt_string("basicAuthUser.password").as_deref() == Some(password.as_str())
            };
            if valid { limiter.delete(key); return None; }
        }
        if let Err(secs) = limiter.consume(key) { return Some(limited(secs)); }
    }
    Some((S::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, "Basic realm=\"SillyTavern\", charset=\"UTF-8\"")], Html(error_page(state, "unauthorized.html").await)).into_response())
}

async fn whitelist_gate(state: &AppState, socket: Option<IpAddr>, forwarded: Option<&str>) -> Option<Response> {
    let mut list = match fs::read_to_string(state.server_dir.join("whitelist.txt")).await {
        Ok(txt) => txt.lines().map(|s| s.trim().to_owned()).collect(),
        Err(_) => state.config.get_string_vec("whitelist", vec![]),
    };
    if state.config.get_bool("whitelistDockerHosts", true) {
        static HOSTS: tokio::sync::OnceCell<Vec<String>> = tokio::sync::OnceCell::const_new();
        let hosts = HOSTS.get_or_init(|| async {
            let mut hosts = Vec::new();
            if fs::try_exists("/.dockerenv").await.unwrap_or(false) {
                for name in ["host.docker.internal", "gateway.docker.internal"] {
                    if let Ok(mut addrs) = tokio::net::lookup_host((name, 0)).await && let Some(addr) = addrs.next() { hosts.push(addr.ip().to_string()); }
                }
            }
            hosts
        }).await;
        list.extend_from_slice(hosts);
    }
    if socket.is_some_and(|ip| matches_ip(ip, &list))
        && forwarded.is_none_or(|s| s.parse::<IpAddr>().is_ok_and(|ip| matches_ip(ip.to_canonical(), &list))) { return None; }
    let mut details = client_key(socket, None);
    if let Some(ip) = forwarded {
        let escaped = ip.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;");
        details.push_str(&format!(" (forwarded from {escaped})"));
    }
    let page = error_page(state, "forbidden-by-whitelist.html").await.replace("{{ipDetails}}", &details);
    Some((S::FORBIDDEN, Html(page)).into_response())
}

fn allowed_host(raw: &str, hosts: &[String]) -> bool {
    let Ok(authority) = raw.parse::<Authority>() else { return false };
    if raw.contains('@') { return false; }
    let host = authority.host().to_ascii_lowercase();
    if host == "localhost" || host.trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>().is_ok() { return true; }
    hosts.iter().any(|entry| {
        let entry = entry.to_ascii_lowercase();
        host == entry || raw.eq_ignore_ascii_case(&entry) || entry.strip_prefix("*.").or_else(|| entry.strip_prefix('.')).is_some_and(|suffix| host.strip_suffix(suffix).is_some_and(|p| p.ends_with('.')))
    })
}

async fn gates(state: &AppState, req: Request, next: Next) -> Response {
    let cfg = &state.config;
    if cfg.listen() && cfg.basic_auth_mode() && let Some(r) = basic_gate(state, req.headers(), &rate_key(cfg, &req)).await { return r; }
    let socket = socket_ip(&req);
    let forwarded = forwarded_ip(cfg, req.headers());
    if cfg.whitelist_mode() && let Some(r) = whitelist_gate(state, socket, forwarded.filter(|_| cfg.get_bool("enableForwardedWhitelist", false))).await { return r; }
    let enforce = cfg.get_bool("hostWhitelist.enabled", false);
    let scan = cfg.get_bool("hostWhitelist.scan", false);
    if enforce || scan {
        let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).or_else(|| req.uri().authority().map(|a| a.as_str())).unwrap_or("");
        if !allowed_host(host, &cfg.get_string_vec("hostWhitelist.hosts", vec![])) {
            if scan && state.host_warn_seen.len() < 1000 && state.host_warn_seen.insert(host.into()) { tracing::warn!(host, "Request from untrusted host"); }
            if enforce { return (S::FORBIDDEN, Html(error_page(state, "host-not-allowed.html").await)).into_response(); }
        }
    }
    if cfg.listen() {
        let key = client_key(socket, forwarded);
        if state.access_log_seen.insert(key.clone()) && cfg.get_bool("logging.enableAccessLog", true) {
            let ua = req.headers().get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("undefined");
            tracing::info!(client = %key, user_agent = ua, "New connection");
            let line = format!("{} {key} {ua}\n", Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
            let path = state.data_root.join("access.log");
            tokio::spawn(async move {
                let result = async { fs::OpenOptions::new().append(true).create(true).open(path).await?.write_all(line.as_bytes()).await }.await;
                if let Err(err) = result { tracing::warn!(%err, "Failed to append access log"); }
            });
        }
    }
    session_layer(state, req, next).await
}

async fn session_layer(state: &AppState, mut req: Request, next: Next) -> Response {
    let cookies = req.headers().get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).collect::<Vec<_>>().join("; ");
    let original = state.cookie_codec.decode(&cookies).unwrap_or_default();
    let mut session = original.clone();
    let profile = if state.config.enable_user_accounts() {
        session.handle.as_deref().and_then(|h| state.users.get_profile(h)).filter(|u| u.enabled)
    } else {
        static DEFAULT: LazyLock<UserProfile> = LazyLock::new(UserProfile::default_user);
        Some(DEFAULT.clone())
    };
    if let Some(profile) = profile {
        if state.config.enable_user_accounts() {
            let version = profile.session_version();
            if session.version.as_ref().is_some_and(|v| v != &version) {
                let mut r = (S::FORBIDDEN, "Forbidden").into_response();
                set_cookies(state, None, &mut r);
                return r;
            }
            session.version = Some(version);
            if req.method() == Method::GET && req.uri().path() == "/" { session.touch = Some(Utc::now().timestamp_millis()); }
        }
        let directories = state.users.get_directories(&profile.handle);
        req.extensions_mut().insert(UserContext { profile, directories });
    }
    let csrf_failed = !state.config.disable_csrf() && !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS)
        && !(state.config.enable_cors_proxy() && req.uri().path().starts_with("/proxy/"))
        && !session.csrf_token.as_deref().is_some_and(|t| !t.is_empty() && req.headers().get("x-csrf-token").is_some_and(|v| v.as_bytes() == t.as_bytes()));
    let handle = SessionHandle(Arc::new(Mutex::new(Some(session))));
    req.extensions_mut().insert(handle.clone());
    let mut r = if csrf_failed { (S::FORBIDDEN, "Invalid CSRF token. Please refresh the page and try again.").into_response() } else { next.run(req).await };
    let current = handle.lock();
    if current.as_ref().is_none_or(|s| s.handle != original.handle || s.version != original.version || s.csrf_token != original.csrf_token || s.touch != original.touch) {
        set_cookies(state, current.as_ref(), &mut r);
    }
    r
}

fn set_cookies(state: &AppState, session: Option<&SessionData>, r: &mut Response) {
    let codec = &state.cookie_codec;
    let (value, sig) = session.map(|s| codec.encode(s)).unwrap_or_default();
    let age = if session.is_none() { Some(0) } else { state.config.session_timeout_ms().map(|ms| ms / 1000) };
    let age = age.map(|n| format!("; Max-Age={n}")).unwrap_or_default();
    let secure = if state.config.ssl_enabled() { "; Secure" } else { "" };
    for (name, value) in [(&codec.cookie_name, value), (&codec.sig_name, sig)] {
        r.headers_mut().append(header::SET_COOKIE, format!("{name}={value}; Path=/; HttpOnly; SameSite=Lax{age}{secure}").parse().expect("encoded cookie"));
    }
}

pub async fn security_and_session_middleware(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let start = Instant::now();
    let mut r = gates(&state, req, next).await;
    for (name, value) in [
        ("x-content-type-options", "nosniff"),
        ("x-dns-prefetch-control", "off"),
        ("x-frame-options", "SAMEORIGIN"),
        ("referrer-policy", "no-referrer"),
        ("cross-origin-opener-policy", "same-origin"),
        ("cross-origin-resource-policy", "same-origin"),
        ("origin-agent-cluster", "?1"),
        ("x-permitted-cross-domain-policies", "none"),
    ] {
        r.headers_mut().insert(name, HeaderValue::from_static(value));
    }
    r.headers_mut().insert("x-response-time", format!("{:.3}ms", start.elapsed().as_secs_f64()*1000.).parse().unwrap());
    r
}

pub async fn require_login_middleware(req: Request, next: Next) -> Response {
    if req.extensions().get::<UserContext>().is_none() { return (S::FORBIDDEN, "Forbidden").into_response(); }
    next.run(req).await
}

pub(crate) async fn serve_file(path: PathBuf, req: Request) -> Response {
    let response = ServeFile::new(path).oneshot(req).await.expect("infallible file service");
    response.map(axum::body::Body::new)
}

pub async fn serve_lib_js(State(state): State<AppState>, req: Request) -> Response {
    let source = state.server_dir.join("public/lib.js");
    if req.method() == Method::HEAD { return serve_file(source, req).await; }
    let Some(path) = find_compiled_lib_js(&state.server_dir, &state.data_root).filter(|p| p != &source) else { return S::NOT_FOUND.into_response() };
    let etag = fs::metadata(&path).await.ok().map(|m| {
        let mtime = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        match mtime {
            Some(d) => format!("\"{:x}-{:x}-{:x}\"", m.len(), d.as_secs(), d.subsec_nanos()),
            None => format!("\"{:x}\"", m.len()),
        }
    });
    if let Some(ref tag) = etag {
        if req.headers().get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).is_some_and(|inm| {
            inm.split(',').any(|t| { let t = t.trim().trim_start_matches("W/"); t == "*" || t == tag.as_str() })
        }) {
            return (S::NOT_MODIFIED, [(header::ETAG, tag.clone()), (header::CACHE_CONTROL, "public, max-age=86400".to_string())]).into_response();
        }
    }
    let mut r = serve_file(path, req).await;
    if r.status().is_success() {
        r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/javascript; charset=utf-8"));
        r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=86400"));
        if let Some(tag) = etag && let Ok(hv) = HeaderValue::from_str(&tag) {
            r.headers_mut().insert(header::ETAG, hv);
        }
    }
    r
}

pub async fn serve_user_css(State(state): State<AppState>, req: Request) -> Response {
    let path = state.data_root.join("_css/user.css");
    let path = if req.method() == Method::GET && fs::try_exists(&path).await.unwrap_or(false) { path } else { state.server_dir.join("public/css/user.css") };
    serve_file(path, req).await
}

// Express decodes the wildcard once and users.js calls decodeURIComponent again.
fn decode_component(path: String) -> Result<String, S> {
    if !path.contains('%') { return Ok(path); }
    let mut bytes = path.bytes();
    let mut out = Vec::with_capacity(path.len());
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let mut digit = || bytes.next().and_then(|b| (b as char).to_digit(16)).ok_or(S::INTERNAL_SERVER_ERROR);
            out.push((16 * digit()? + digit()?) as u8);
        } else { out.push(b); }
    }
    String::from_utf8(out).map_err(|_| S::INTERNAL_SERVER_ERROR)
}

async fn confined_file(root: &FsPath, relative: &str, anchor: &FsPath) -> Result<PathBuf, S> {
    let path = root.join(relative);
    if !is_path_under_parent(root, &path) { return Err(S::FORBIDDEN); }
    let real = fs::canonicalize(path).await.map_err(file_status)?;
    let parent = fs::canonicalize(root).await.map_err(file_status)?;
    let anchor = fs::canonicalize(anchor).await.map_err(file_status)?;
    if !is_path_under_parent(&anchor, &parent) || !is_path_under_parent(&parent, &real) { return Err(S::FORBIDDEN); }
    if !fs::metadata(&real).await.map_err(file_status)?.is_file() { return Err(S::NOT_FOUND); }
    Ok(real)
}

fn file_status(e: std::io::Error) -> S {
    match e.kind() { std::io::ErrorKind::NotFound => S::NOT_FOUND, std::io::ErrorKind::PermissionDenied => S::FORBIDDEN, _ => S::INTERNAL_SERVER_ERROR }
}

pub fn user_data_router() -> Router<AppState> {
    let mut router = Router::new();
    for (mount, dir) in [
        ("backgrounds", "backgrounds"),
        ("characters", "characters"),
        ("User%20Avatars", "User Avatars"),
        ("User Avatars", "User Avatars"),
        ("assets", "assets"),
        ("user/images", "user/images"),
        ("user/files", "user/files"),
        ("scripts/extensions/third-party", "extensions"),
    ] {
        router = router.route(&format!("/{mount}/{{*path}}"), get(move |State(state): State<AppState>, Path(relative): Path<String>, req: Request| async move {
            let Some(user) = req.extensions().get::<UserContext>() else { return S::FORBIDDEN.into_response() };
            let ext = dir == "extensions";
            if ext && !state.config.extensions_enabled() { return S::NOT_FOUND.into_response(); }
            let relative = match decode_component(relative) { Ok(s) => s, Err(status) => return status.into_response() };
            let root = &user.directories.root;
            let mut path = confined_file(&root.join(dir), &relative, root).await;
            if ext && path == Err(S::NOT_FOUND) {
                let public = state.server_dir.join("public");
                path = confined_file(&public.join(mount), &relative, &public).await;
            }
            let path = match path { Ok(p) => p, Err(status) => return status.into_response() };
            let mut cache = HeaderMap::new();
            if !ext && mime_guess::from_path(&path).first_raw().is_some_and(|s| s.starts_with("image/")) { maybe_add_firefox_cache_header(req.headers(), &mut cache); }
            let mut r = serve_file(path, req).await;
            r.headers_mut().extend(cache);
            r
        }));
    }
    router
}

pub async fn cors_proxy_handler(State(state): State<AppState>, Path(target_url): Path<String>, req: Request) -> Response {
    if !state.config.enable_cors_proxy() { return (S::NOT_FOUND, "CORS proxy is disabled. Enable it in config.yaml or use the --corsProxy flag.").into_response(); }
    let scheme = if state.config.ssl_enabled() { "https" } else { "http" };
    if let Some(host) = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).or_else(|| req.uri().authority().map(|a| a.as_str())) && target_url.starts_with(&format!("{scheme}://{host}")) {
        return (S::BAD_REQUEST, "Circular requests are not allowed").into_response();
    }
    let mut headers = req.headers().clone();
    // The parsed body is re-serialized, so the inbound framing no longer applies.
    for name in ["x-csrf-token", "host", "referer", "origin", "cookie", "x-forwarded-for", "x-forwarded-protocol", "x-forwarded-proto", "x-forwarded-host", "x-real-ip", "sec-fetch-mode", "sec-fetch-site", "sec-fetch-dest", "connection", "transfer-encoding", "content-length"] { headers.remove(name); }
    headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip, deflate, br"));
    let method = req.method().clone();
    let mut out = state.http_client.request(method.clone(), target_url).headers(headers);
    if matches!(method, Method::POST | Method::PUT | Method::PATCH) {
        match StBody::from_request(req, &state).await { Ok(body) => out = out.body(body.0.to_string()), Err(status) => return status.into_response() }
    }
    match out.send().await { Ok(upstream) => forward_fetch_response(upstream).await, Err(_) => S::INTERNAL_SERVER_ERROR.into_response() }
}
