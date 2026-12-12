use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use futures::StreamExt;
use ipnet::IpNet;
use reqwest::Client;
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::str::FromStr;
use std::time::Duration;
use url::Url;

use crate::config::AppConfig;
use crate::secrets::{SecretKeys, read_secret_by_id};
use crate::users::UserDirectories;

pub fn build_http_client(config: &AppConfig) -> Client {
    let mut builder = Client::builder()
        .pool_max_idle_per_host(if config.enable_keep_alive() { 32 } else { 0 })
        .connect_timeout(Duration::from_secs(30));

    if config.request_proxy_enabled() {
        let proxy_url = config.request_proxy_url();
        if !proxy_url.is_empty() {
            if let Ok(mut proxy) = reqwest::Proxy::all(&proxy_url) {
                let bypass = config.request_proxy_bypass();
                if !bypass.is_empty() {
                    let no_proxy_str = bypass.join(",");
                    if let Some(np) = reqwest::NoProxy::from_string(&no_proxy_str) {
                        proxy = proxy.no_proxy(Some(np));
                    }
                }
                builder = builder.proxy(proxy);
            }
        }
    }

    builder.build().expect("Failed to construct HTTP client")
}

pub fn build_untrusted_http_client() -> Client {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(0)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .build()
        .expect("Failed to construct untrusted HTTP client")
}

/// Checks private IP ranges matching `src/private-request-filter.js`.
pub fn is_private_ip(ip: IpAddr) -> bool {
    const PRIVATE_CIDRS: &[&str] = &[
        "127.0.0.0/8",
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "169.254.0.0/16",
        "::1/128",
        "fc00::/7",
        "fe80::/10",
    ];
    for cidr in PRIVATE_CIDRS {
        if let Ok(net) = IpNet::from_str(cidr) {
            if net.contains(&ip) {
                return true;
            }
        }
    }
    false
}

/// Validate URL for untrusted fetching (`/api/search/visit`, etc.).
pub async fn validate_untrusted_url(raw_url: &str) -> Result<Url, String> {
    let url = Url::parse(raw_url).map_err(|e| format!("Invalid URL: {}", e))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("Only HTTP/HTTPS URLs are allowed".to_string());
    }
    if url.port().is_some() {
        return Err("Explicit ports are not allowed".to_string());
    }
    let host = url.host_str().ok_or("Missing host")?;
    let stripped = host.trim_start_matches('[').trim_end_matches(']');
    if stripped.eq_ignore_ascii_case("localhost") || stripped.ends_with(".localhost") {
        return Err("Localhost is not allowed".to_string());
    }
    if IpAddr::from_str(stripped).is_ok() {
        return Err("Direct IP literals are not allowed".to_string());
    }
    let addrs = tokio::net::lookup_host((stripped, 80))
        .await
        .map_err(|e| format!("DNS resolution failed: {}", e))?;
    for addr in addrs {
        if is_private_ip(addr.ip()) {
            return Err("Resolved to private address".to_string());
        }
    }
    Ok(url)
}

/// Match `src/additional-headers.js` (`setAdditionalHeaders` & `setAdditionalHeadersByType`).
pub fn build_additional_headers(
    config: &AppConfig,
    dirs: &UserDirectories,
    api_type: &str,
    secret_id: Option<&str>,
    server_url: Option<&str>,
) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();

    if matches!(api_type, "openrouter" | "featherless" | "aimlapi") {
        headers.insert(
            "HTTP-Referer".to_string(),
            "https://sillytavern.app".to_string(),
        );
        headers.insert("X-Title".to_string(), "SillyTavern".to_string());
    }

    let secret_key = match api_type {
        "mancer" => Some(SecretKeys::MANCER),
        "vllm" => Some(SecretKeys::VLLM),
        "aphrodite" => Some(SecretKeys::APHRODITE),
        "tabby" => Some(SecretKeys::TABBY),
        "togetherai" => Some(SecretKeys::TOGETHERAI),
        "ooba" => Some(SecretKeys::OOBA),
        "infermaticai" => Some(SecretKeys::INFERMATICAI),
        "dreamgen" => Some(SecretKeys::DREAMGEN),
        "openrouter" => Some(SecretKeys::OPENROUTER),
        "koboldcpp" => Some(SecretKeys::KOBOLDCPP),
        "llamacpp" => Some(SecretKeys::LLAMACPP),
        "featherless" => Some(SecretKeys::FEATHERLESS),
        "huggingface" => Some(SecretKeys::HUGGINGFACE),
        "generic" => Some(SecretKeys::GENERIC),
        _ => None,
    };

    if let Some(sk) = secret_key {
        if let Some(val) = read_secret_by_id(dirs, sk, secret_id) {
            headers.insert("Authorization".to_string(), format!("Bearer {}", val));
            if matches!(api_type, "mancer" | "aphrodite") {
                headers.insert("X-API-KEY".to_string(), val);
            } else if api_type == "tabby" {
                headers.insert("x-api-key".to_string(), val);
            }
        }
    }

    if let Some(u_str) = server_url.filter(|s| !s.is_empty()) {
        if let Ok(parsed) = Url::parse(u_str) {
            if let Some(host) = parsed.host_str() {
                let host_with_port = match parsed.port() {
                    Some(p) => format!("{}:{}", host, p),
                    None => host.to_string(),
                };
                for (hosts, overrides) in config.get_request_overrides() {
                    if hosts.iter().any(|h| h == &host_with_port) {
                        for (k, v) in overrides {
                            headers.insert(k, v);
                        }
                        break;
                    }
                }
            }
        }
    }

    headers
}

pub fn apply_header_map(target: &mut HeaderMap, extras: &BTreeMap<String, String>) {
    for (k, v) in extras {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            target.insert(hn, hv);
        }
    }
}

/// Match `src/util.js:732-779` `forwardFetchResponse`:
/// copies status (mapping 401 -> 400), does not blindly copy upstream headers,
/// returns text on non-OK and streams raw bytes on OK.
pub async fn forward_fetch_response(upstream: reqwest::Response) -> Response {
    let raw_status = upstream.status();
    let status = if raw_status == reqwest::StatusCode::UNAUTHORIZED {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::from_u16(raw_status.as_u16()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
    };

    if !raw_status.is_success() {
        let text = upstream.text().await.unwrap_or_default();
        return Response::builder()
            .status(status)
            .body(Body::from(text))
            .unwrap_or_else(|_| Response::new(Body::empty()));
    }

    let is_sse = upstream
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("text/event-stream"));

    let stream = upstream
        .bytes_stream()
        .map(|chunk| chunk.map_err(|e| std::io::Error::other(e)));
    let mut builder = Response::builder().status(status);
    if is_sse {
        builder = builder
            .header(axum::http::header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
            .header(axum::http::header::CACHE_CONTROL, "no-cache")
            .header("x-accel-buffering", "no");
    }
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}
