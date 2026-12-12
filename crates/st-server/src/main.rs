mod middleware;
mod redirects;
mod tls;
mod users_api;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::from_fn_with_state;
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use clap::Parser;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tower_http::CompressionLevel;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::{error, info, warn};

use st_core::config::{AppConfig, CliArgs};
use st_core::secrets::migrate_flat_secrets;
use st_core::state::{AppState, AppStateInner};
use st_core::util::{atomic_write, is_path_under_parent, mime_from_path};

fn resolve_server_dir(cli: &CliArgs) -> PathBuf {
    if let Some(ref dir) = cli.server_dir {
        return dir.clone();
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if cwd.join("public").join("index.html").is_file() {
        return cwd;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            if parent.join("public").join("index.html").is_file() {
                return parent.to_path_buf();
            }
        }
    }
    cwd
}

fn build_cors_layer(config: &AppConfig) -> Option<CorsLayer> {
    if !config.get_bool("cors.enabled", true) {
        return None;
    }
    let origins = config.get_string_vec("cors.origin", vec!["null".to_string()]);
    let mut layer = CorsLayer::new();
    if origins.iter().any(|o| o == "*") {
        layer = layer.allow_origin(AllowOrigin::any());
    } else {
        let parsed: Vec<HeaderValue> = origins
            .iter()
            .filter_map(|o| HeaderValue::from_str(o).ok())
            .collect();
        if !parsed.is_empty() {
            layer = layer.allow_origin(AllowOrigin::list(parsed));
        }
    }
    let methods: Vec<Method> = config
        .get_string_vec("cors.methods", vec!["OPTIONS".to_string()])
        .iter()
        .filter_map(|m| Method::from_bytes(m.as_bytes()).ok())
        .collect();
    if !methods.is_empty() {
        layer = layer.allow_methods(methods);
    }
    let allowed_headers: Vec<HeaderName> = config
        .get_string_vec("cors.allowedHeaders", vec![])
        .iter()
        .filter_map(|h| HeaderName::from_bytes(h.as_bytes()).ok())
        .collect();
    if !allowed_headers.is_empty() {
        layer = layer.allow_headers(allowed_headers);
    }
    let exposed_headers: Vec<HeaderName> = config
        .get_string_vec("cors.exposedHeaders", vec![])
        .iter()
        .filter_map(|h| HeaderName::from_bytes(h.as_bytes()).ok())
        .collect();
    if !exposed_headers.is_empty() {
        layer = layer.expose_headers(exposed_headers);
    }
    if config.get_bool("cors.credentials", false) {
        layer = layer.allow_credentials(true);
    }
    let max_age = config.get_i64("cors.maxAge", -1);
    if max_age >= 0 {
        layer = layer.max_age(Duration::from_secs(max_age as u64));
    }
    Some(layer)
}

async fn not_found_handler(State(state): State<AppState>) -> Response {
    let err_page = state.data_root.join("_errors").join("url-not-found.html");
    let body = std::fs::read_to_string(&err_page).unwrap_or_default();
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        body,
    )
        .into_response()
}

/// Serve existing static files under `S/public/` BEFORE the login guard,
/// while letting everything else (API routes, user data mounts, 404) pass to private routes.
async fn public_static_middleware(
    State(state): State<AppState>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    if matches!(*req.method(), Method::GET | Method::HEAD) {
        let raw_path = req.uri().path();
        if raw_path != "/"
            && raw_path != "/login"
            && raw_path != "/lib.js"
            && raw_path != "/css/user.css"
            && raw_path != "/csrf-token"
            && !raw_path.starts_with("/api/")
            && !raw_path.starts_with("/callback")
            && !raw_path.starts_with("/thumbnail")
            && !raw_path.starts_with("/proxy/")
            && !raw_path.starts_with("/scripts/extensions/third-party/")
            && raw_path != "/version"
        {
            let decoded = url_decode_path(raw_path.trim_start_matches('/'));
            let public_root = state.server_dir.join("public");
            let candidate = public_root.join(&decoded);
            if is_path_under_parent(&public_root, &candidate) {
                if let Ok(meta) = tokio::fs::metadata(&candidate).await {
                    if meta.is_file() {
                        let len = meta.len();
                        let mtime = meta
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok());
                        let etag = match mtime {
                            Some(d) => format!("\"{:x}-{:x}-{:x}\"", len, d.as_secs(), d.subsec_nanos()),
                            None => format!("\"{:x}\"", len),
                        };
                        let cache_ctrl = if raw_path.starts_with("/lib/")
                            || raw_path.starts_with("/webfonts/")
                            || raw_path.starts_with("/img/")
                            || raw_path.starts_with("/wasm/")
                        {
                            "public, max-age=86400"
                        } else {
                            "public, max-age=300, stale-while-revalidate=86400"
                        };
                        if req
                            .headers()
                            .get(header::IF_NONE_MATCH)
                            .and_then(|v| v.to_str().ok())
                            .is_some_and(|inm| {
                                inm.split(',').any(|t| {
                                    let t = t.trim().trim_start_matches("W/");
                                    t == "*" || t == etag
                                })
                            })
                        {
                            return Response::builder()
                                .status(StatusCode::NOT_MODIFIED)
                                .header(header::ETAG, etag)
                                .header(header::CACHE_CONTROL, cache_ctrl)
                                .body(axum::body::Body::empty())
                                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                        }
                        if let Ok(bytes) = tokio::fs::read(&candidate).await {
                            let mime = mime_from_path(&candidate);
                            let builder = Response::builder()
                                .status(StatusCode::OK)
                                .header(header::CONTENT_TYPE, mime)
                                .header(header::CONTENT_LENGTH, bytes.len())
                                .header(header::ETAG, etag)
                                .header(header::CACHE_CONTROL, cache_ctrl);
                            if *req.method() == Method::HEAD {
                                return builder
                                    .body(axum::body::Body::empty())
                                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                            }
                            return builder
                                .body(axum::body::Body::from(bytes))
                                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                        }
                    }
                }
            }
        }
    }
    next.run(req).await
}

fn url_decode_path(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn clean_uploads(data_root: &Path) {
    let uploads = data_root.join("_uploads");
    if let Ok(rd) = std::fs::read_dir(&uploads) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file() {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}

fn parse_proto_flag(val: &str, default_bool: bool) -> bool {
    match val.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "auto" => true,
        "false" | "0" => false,
        _ => default_bool,
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = CliArgs::parse();
    let server_dir = resolve_server_dir(&cli);
    let config = AppConfig::load(cli, &server_dir)?;

    let level_filter = match config.get_i64("logging.minLogLevel", 0) {
        0 => "info,st_core=debug,st_server=debug",
        1 => "info",
        2 => "warn",
        _ => "error",
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(level_filter)),
        )
        .init();

    let state = AppStateInner::init(config, server_dir.clone())?;

    println!();
    println!("SillyTavern-RS {}", state.version.pkg_version);
    if let (Some(branch), Some(rev)) = (&state.version.git_branch, &state.version.git_revision) {
        println!(
            "Source '{}' ({}) - {}",
            branch,
            rev,
            state.version.commit_date.as_deref().unwrap_or("")
        );
    }
    println!("Server directory: {}", state.server_dir.display());
    println!("Data root: {}", state.data_root.display());
    println!();

    // Startup migrations & initialization matching preSetupTasks
    let all_dirs: Vec<_> = state
        .users
        .list_all_directories()
        .into_iter()
        .map(|(_, d)| d)
        .collect();
    st_storage::migrate_group_chats_metadata_format(&all_dirs);
    st_storage::check_for_new_content(&state, &all_dirs, None);
    st_storage::verify_character_cache(&state);
    for d in &all_dirs {
        if let Err(e) = migrate_flat_secrets(d) {
            warn!("Flat secrets migration failed for {:?}: {}", d.root, e);
        }
    }
    clean_uploads(&state.data_root);
    st_storage::init_settings(&state);
    st_storage::init_stats(&state);

    let (plugin_router, plugin_handle) = st_plugins::init_plugins(state.clone()).await;

    // Private routes (guarded by require_login_middleware)
    let private_routes = Router::new()
        .route("/api/ping", post(users_api::ping_handler))
        .route("/version", get(users_api::version_handler))
        .route("/proxy/{*url}", any(middleware::cors_proxy_handler))
        .merge(redirects::legacy_redirects_router())
        .merge(middleware::user_data_router())
        .merge(users_api::users_private_and_admin_router())
        .nest("/api/moving-ui", st_storage::moving_ui_router())
        .nest("/api/images", st_storage::images_router())
        .nest("/api/quick-replies", st_storage::quick_replies_router())
        .nest("/api/avatars", st_storage::avatars_router())
        .nest("/api/themes", st_storage::themes_router())
        .nest("/api/openai", st_backends::openai_router())
        .nest("/api/google", st_backends::google_router())
        .nest("/api/anthropic", st_backends::anthropic_router())
        .nest("/api/tokenizers", st_tools::tokenizers_router())
        .nest("/api/presets", st_storage::presets_router())
        .nest("/api/secrets", st_storage::secrets_router())
        .nest("/thumbnail", st_storage::thumbnails_router())
        .nest("/api/novelai", st_backends::novelai_router())
        .nest("/api/extensions", st_storage::extensions_router())
        .nest("/api/assets", st_storage::assets_router())
        .nest("/api/files", st_storage::files_router())
        .nest("/api/characters", st_storage::characters_router())
        .nest("/api/chats", st_storage::chats_router())
        .nest("/api/groups", st_storage::groups_router())
        .nest("/api/worldinfo", st_storage::worldinfo_router())
        .nest("/api/stats", st_storage::stats_router())
        .nest("/api/backgrounds", st_storage::backgrounds_router())
        .nest("/api/sprites", st_storage::sprites_router())
        .nest("/api/content", st_storage::content_router())
        .nest("/api/settings", st_storage::settings_router())
        .nest("/api/sd", st_backends::stable_diffusion_router())
        .nest("/api/horde", st_backends::horde_router())
        .nest("/api/vector", st_tools::vectors_router())
        .nest("/api/translate", st_backends::translate_router())
        .nest("/api/extra/classify", st_tools::classify_router())
        .nest("/api/extra/caption", st_tools::caption_router())
        .nest("/api/search", st_backends::search_router())
        .nest(
            "/api/backends/text-completions",
            st_backends::text_completions_router(),
        )
        .nest("/api/openrouter", st_backends::openrouter_router())
        .nest("/api/nanogpt", st_backends::nanogpt_router())
        .nest("/api/backends/kobold", st_backends::kobold_router())
        .nest(
            "/api/backends/chat-completions",
            st_backends::chat_completions_router(),
        )
        .nest("/api/backends/resumable", st_backends::resumable_router())
        .nest("/api/speech", st_backends::speech_router())
        .nest("/api/azure", st_backends::azure_router())
        .nest("/api/volcengine", st_backends::volcengine_router())
        .nest("/api/minimax", st_backends::minimax_router())
        .nest("/api/data-maid", st_storage::data_maid_router())
        .nest("/api/backups", st_storage::backups_router())
        .nest("/api/image-metadata", st_storage::image_metadata_router())
        .merge(plugin_router)
        .fallback(not_found_handler)
        .layer(axum::middleware::from_fn(
            middleware::require_login_middleware,
        ));

    // Public routes (served before login guard)
    let mut app = Router::new()
        .route("/csrf-token", get(users_api::csrf_token_handler))
        .route("/", get(users_api::index_handler))
        .route("/callback", get(users_api::callback_handler))
        .route("/callback/{source}", get(users_api::callback_handler))
        .route("/login", get(users_api::login_page_handler))
        .route("/lib.js", get(middleware::serve_lib_js))
        .route("/css/user.css", get(middleware::serve_user_css))
        .merge(users_api::users_public_router())
        .merge(private_routes)
        .layer(from_fn_with_state(state.clone(), public_static_middleware))
        .layer(from_fn_with_state(
            state.clone(),
            middleware::security_and_session_middleware,
        ))
        .layer(CompressionLayer::new().quality(CompressionLevel::Fastest))
        .layer(DefaultBodyLimit::max(500 * 1024 * 1024));

    if let Some(cors) = build_cors_layer(&state.config) {
        app = app.layer(cors);
    }

    let app = app.with_state(state.clone());

    // Resolve bind addresses
    let port = state.config.port();
    let listen = state.config.listen();
    let use_v4 = parse_proto_flag(&state.config.enable_ipv4(), true);
    let use_v6 = parse_proto_flag(&state.config.enable_ipv6(), false);

    if !use_v4 && !use_v6 {
        error!("You can't disable all internet protocols: at least IPv6 or IPv4 must be enabled.");
        std::process::exit(1);
    }

    let mut listeners = Vec::new();
    if use_v6 {
        let host_str = if listen {
            state
                .config
                .listen_address_ipv6()
                .trim_matches(|c| c == '[' || c == ']')
                .to_string()
        } else {
            "::1".to_string()
        };
        let ip: Ipv6Addr = host_str.parse().unwrap_or(Ipv6Addr::UNSPECIFIED);
        let addr = SocketAddr::new(IpAddr::V6(ip), port);
        match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => {
                info!("Listening on IPv6: {}", addr);
                listeners.push(l);
            }
            Err(e) => warn!("Failed to bind IPv6 {}: {}", addr, e),
        }
    }

    if use_v4 {
        let host_str = if listen {
            state.config.listen_address_ipv4()
        } else {
            "127.0.0.1".to_string()
        };
        let ip: Ipv4Addr = host_str.parse().unwrap_or(Ipv4Addr::UNSPECIFIED);
        let addr = SocketAddr::new(IpAddr::V4(ip), port);
        match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => {
                info!("Listening on IPv4: {}", addr);
                listeners.push(l);
            }
            Err(e) => warn!("Failed to bind IPv4 {}: {}", addr, e),
        }
    }

    if listeners.is_empty() {
        error!("Failed to bind on any configured address (port {}).", port);
        std::process::exit(1);
    }

    // Heartbeat background writer
    let hb_secs = state.config.heartbeat_interval();
    if hb_secs > 0 {
        let hb_path = state.data_root.join("heartbeat.json");
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(hb_secs));
            loop {
                interval.tick().await;
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let payload = format!(r#"{{"timestamp":{}}}"#, now_ms);
                let _ = atomic_write(&hb_path, payload.as_bytes());
            }
        });
    }

    // Periodic stats flush every 5 minutes
    {
        let stats_state = state.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(300));
            interval.tick().await;
            loop {
                interval.tick().await;
                st_storage::flush_stats(&stats_state);
            }
        });
    }

    // Compute launch URL
    let launch_host = {
        let cfg_host = state.config.browser_launch_hostname();
        if cfg_host != "auto" && !cfg_host.is_empty() {
            cfg_host
        } else if use_v4 && use_v6 {
            if state.config.browser_launch_avoid_localhost() {
                "[::1]".to_string()
            } else {
                "localhost".to_string()
            }
        } else if use_v6 {
            "[::1]".to_string()
        } else {
            "127.0.0.1".to_string()
        }
    };
    let launch_port = {
        let p = state.config.browser_launch_port();
        if p >= 0 { p as u16 } else { port }
    };
    let scheme = if state.config.ssl_enabled() {
        "https"
    } else {
        "http"
    };
    let launch_url = format!("{}://{}:{}/", scheme, launch_host, launch_port);
    println!("Go to: {} to open SillyTavern-RS", launch_url);

    if state.config.browser_launch_enabled() {
        let _ = open::that(&launch_url);
    }

    // Optional native rustls TLS configuration
    let tls_config = if state.config.ssl_enabled() {
        let cert_raw = state.config.ssl_cert_path();
        let key_raw = state.config.ssl_key_path();
        let cert_path = if cert_raw.is_absolute() {
            cert_raw
        } else {
            state.server_dir.join(cert_raw)
        };
        let key_path = if key_raw.is_absolute() {
            key_raw
        } else {
            state.server_dir.join(key_raw)
        };
        match tls::load_tls_config(&cert_path, &key_path) {
            Ok(cfg) => Some(cfg),
            Err(e) => {
                error!("SSL configuration failed: {}", e);
                std::process::exit(1);
            }
        }
    } else {
        None
    };

    // Spawn server tasks with graceful shutdown
    let (shutdown_done_tx, _) = tokio::sync::broadcast::channel::<()>(1);
    let mut handles = Vec::new();
    for listener in listeners {
        let app_clone = app.clone();
        let rx = shutdown_done_tx.subscribe();
        let tls_clone = tls_config.clone();
        handles.push(tokio::spawn(async move {
            if let Some(cfg) = tls_clone {
                if let Err(e) = tls::serve_https(listener, cfg, app_clone, rx).await {
                    error!("HTTPS server error: {}", e);
                }
            } else {
                let mut rx = rx;
                let svc = app_clone.into_make_service_with_connect_info::<SocketAddr>();
                if let Err(e) = axum::serve(listener, svc)
                    .with_graceful_shutdown(async move {
                        let _ = rx.recv().await;
                    })
                    .await
                {
                    error!("HTTP server error: {}", e);
                }
            }
        }));
    }

    tokio::signal::ctrl_c().await?;
    info!("Shutting down SillyTavern-RS...");
    let _ = shutdown_done_tx.send(());
    st_storage::flush_chat_backups();
    st_storage::flush_stats(&state);
    plugin_handle.shutdown().await;
    for h in handles {
        let _ = h.await;
    }
    Ok(())
}
