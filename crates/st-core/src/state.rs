use axum::body::Bytes;
use axum::extract::{FromRequest, Multipart, Request};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use dashmap::DashSet;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::broadcast;

use crate::config::AppConfig;
use crate::http_client::{build_http_client, build_untrusted_http_client};
use crate::users::{
    CookieSessionCodec, RateLimiter, RateLimiters, TempCodeCache, UserStore,
    load_or_create_cookie_secret,
};
use crate::util::get_version;

pub type AppState = Arc<AppStateInner>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerVersion {
    pub agent: String,
    pub pkg_version: String,
    pub git_revision: Option<String>,
    pub git_branch: Option<String>,
    pub commit_date: Option<String>,
    pub is_latest: bool,
}

pub struct AppStateInner {
    pub server_dir: PathBuf,
    pub data_root: PathBuf,
    pub config: Arc<AppConfig>,
    pub users: Arc<UserStore>,
    pub cookie_codec: CookieSessionCodec,
    pub http_client: reqwest::Client,
    pub untrusted_http_client: reqwest::Client,
    pub rate_limiters: RateLimiters,
    pub recovery_codes: TempCodeCache,
    pub reset_codes: TempCodeCache,
    pub cache_buster_seen: DashSet<String>,
    pub access_log_seen: DashSet<String>,
    pub host_warn_seen: DashSet<String>,
    pub version: ServerVersion,
    pub shutdown_tx: broadcast::Sender<()>,
}

impl AppStateInner {
    pub fn init(config: AppConfig, server_dir: PathBuf) -> anyhow::Result<AppState> {
        let data_root = config.resolve_data_root(&server_dir);
        let users = Arc::new(UserStore::open(&data_root)?);
        users.ensure_all_directories(&server_dir)?;

        let cookie_secret = load_or_create_cookie_secret(&data_root)?;
        let cookie_codec = CookieSessionCodec::new(cookie_secret);

        let http_client = build_http_client(&config);
        let untrusted_http_client = build_untrusted_http_client();

        let rate_limiters = RateLimiters {
            basic_auth: RateLimiter::new(config.get_i64("rateLimiting.basicAuthMaxAttempts", 5), 60),
            login: RateLimiter::new(
                config.get_i64("rateLimiting.accountsLoginMaxAttempts", 5),
                60,
            ),
            recover: RateLimiter::new(
                config.get_i64("rateLimiting.accountsRecoverMaxAttempts", 5),
                300,
            ),
            reset: RateLimiter::new(
                config.get_i64("rateLimiting.accountsResetMaxAttempts", 5),
                300,
            ),
        };

        let version = get_version(&server_dir);
        let (shutdown_tx, _) = broadcast::channel(16);

        Ok(Arc::new(Self {
            server_dir,
            data_root,
            config: Arc::new(config),
            users,
            cookie_codec,
            http_client,
            untrusted_http_client,
            rate_limiters,
            recovery_codes: TempCodeCache::default(),
            reset_codes: TempCodeCache::default(),
            cache_buster_seen: DashSet::new(),
            access_log_seen: DashSet::new(),
            host_warn_seen: DashSet::new(),
            version,
            shutdown_tx,
        }))
    }
}

/// Express-compatible body extractor: accepts JSON, `application/x-www-form-urlencoded`,
/// or empty body (producing `{}`), without Axum's 415/422 rejections.
#[derive(Debug, Clone)]
pub struct StBody(pub Value);

impl StBody {
    pub fn as_obj(&self) -> Option<&Map<String, Value>> {
        self.0.as_object()
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.as_str())
    }

    pub fn get_bool(&self, key: &str) -> Option<bool> {
        match self.0.get(key)? {
            Value::Bool(b) => Some(*b),
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => Some(true),
                "false" | "0" | "" => Some(false),
                _ => None,
            },
            Value::Number(n) => Some(n.as_f64().unwrap_or(0.0) != 0.0),
            _ => None,
        }
    }
}

impl<S: Send + Sync> FromRequest<S> for StBody {
    type Rejection = StatusCode;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let ct = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
        if bytes.is_empty() {
            return Ok(StBody(Value::Object(Map::new())));
        }
        if ct.contains("application/x-www-form-urlencoded") {
            let pairs: Vec<(String, String)> =
                serde_urlencoded::from_bytes(&bytes).unwrap_or_default();
            let mut map = Map::new();
            for (k, v) in pairs {
                if let Some(existing) = map.get_mut(&k) {
                    if let Value::Array(arr) = existing {
                        arr.push(Value::String(v));
                    } else {
                        let prev = existing.clone();
                        *existing = Value::Array(vec![prev, Value::String(v)]);
                    }
                } else {
                    map.insert(k, Value::String(v));
                }
            }
            return Ok(StBody(Value::Object(map)));
        }
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(val) => Ok(StBody(val)),
            Err(_) => Ok(StBody(Value::Object(Map::new()))),
        }
    }
}

/// Uploaded file matching Multer `.single('avatar')` + Latin-1 -> UTF-8 filename fixup.
#[derive(Debug, Clone)]
pub struct UploadedFile {
    pub original_name: String,
    pub content_type: Option<String>,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct StMultipart {
    pub fields: HashMap<String, Vec<String>>,
    pub file: Option<UploadedFile>,
}

impl StMultipart {
    pub fn first(&self, key: &str) -> Option<&str> {
        self.fields.get(key).and_then(|v| v.first()).map(|s| s.as_str())
    }

    pub fn all(&self, key: &str) -> Vec<String> {
        self.fields.get(key).cloned().unwrap_or_default()
    }

    pub fn into_json_value(&self) -> Value {
        let mut map = Map::new();
        for (k, v) in &self.fields {
            if v.len() == 1 {
                map.insert(k.clone(), Value::String(v[0].clone()));
            } else {
                map.insert(
                    k.clone(),
                    Value::Array(v.iter().map(|s| Value::String(s.clone())).collect()),
                );
            }
        }
        Value::Object(map)
    }
}

/// Parse multipart form with single file part named `avatar` (falling back to first file part if any).
pub async fn extract_multipart_avatar(mut mp: Multipart) -> Result<StMultipart, StatusCode> {
    let mut out = StMultipart::default();
    while let Some(field) = mp.next_field().await.map_err(|_| StatusCode::BAD_REQUEST)? {
        let name = field.name().unwrap_or("").to_string();
        if field.file_name().is_some() || name == "avatar" {
            let raw_name = field.file_name().unwrap_or("upload").to_string();
            let content_type = field.content_type().map(|s| s.to_string());
            let data = field.bytes().await.map_err(|_| StatusCode::BAD_REQUEST)?;
            // If name == "avatar" or no file captured yet
            if name == "avatar" || out.file.is_none() {
                out.file = Some(UploadedFile {
                    original_name: raw_name,
                    content_type,
                    bytes: data.to_vec(),
                });
            }
        } else {
            let text = field.text().await.unwrap_or_default();
            out.fields.entry(name).or_default().push(text);
        }
    }
    Ok(out)
}

/// Parse either multipart/form-data OR JSON/urlencoded into `(Value, Option<UploadedFile>)`.
pub async fn extract_form_or_json(req: Request) -> Result<(Value, Option<UploadedFile>), StatusCode> {
    let ct = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ct.contains("multipart/form-data") {
        let mp = Multipart::from_request(req, &())
            .await
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        let parsed = extract_multipart_avatar(mp).await?;
        let val = parsed.into_json_value();
        Ok((val, parsed.file))
    } else {
        let StBody(val) = StBody::from_request(req, &()).await?;
        Ok((val, None))
    }
}

/// Express `res.sendStatus(200)` -> status 200 with body `"OK"`.
pub fn ok_text() -> Response {
    (StatusCode::OK, "OK").into_response()
}

pub fn json_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, axum::Json(serde_json::json!({ "error": msg.into() }))).into_response()
}

/// Apply Firefox image cache-invalidation header if UA matches `/firefox/i`.
pub fn maybe_add_firefox_cache_header(req_headers: &HeaderMap, resp_headers: &mut HeaderMap) {
    if let Some(ua) = req_headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()) {
        if ua.to_ascii_lowercase().contains("firefox") {
            resp_headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("must-understand, no-store"),
            );
        }
    }
}

/// Resolve compiled `lib.js` path matching SillyTavern's `_webpack/<hash>/output/lib.js` or `dist/_webpack/...`.
pub fn find_compiled_lib_js(server_dir: &Path, data_root: &Path) -> Option<PathBuf> {
    for base in [
        data_root.join("_webpack"),
        server_dir.join("dist").join("_webpack"),
    ] {
        if let Ok(rd) = std::fs::read_dir(&base) {
            let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
            for entry in rd.flatten() {
                let p = entry.path().join("output").join("lib.js");
                if p.is_file() {
                    let mtime = std::fs::metadata(&p)
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    candidates.push((mtime, p));
                }
            }
            candidates.sort_by(|a, b| b.0.cmp(&a.0));
            if let Some((_, best)) = candidates.into_iter().next() {
                return Some(best);
            }
        }
    }
    let fallback = server_dir.join("public").join("lib.js");
    if fallback.is_file() {
        Some(fallback)
    } else {
        None
    }
}
