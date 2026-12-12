use clap::Parser;
use serde_yaml::Value as YamlValue;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tracing::warn;

use crate::util::parse_bytes_size;

#[derive(Debug, Clone, Parser)]
#[command(name = "sillytavern-rs", about = "SillyTavern drop-in Rust backend")]
pub struct CliArgs {
    /// Path to SillyTavern root containing public/, default/, src/tokenizers/, plugins/
    #[arg(long = "serverDir")]
    pub server_dir: Option<PathBuf>,

    #[arg(long = "global")]
    pub global: Option<bool>,

    #[arg(long = "configPath")]
    pub config_path: Option<PathBuf>,

    #[arg(long = "dataRoot")]
    pub data_root: Option<PathBuf>,

    #[arg(long = "enableIPv6")]
    pub enable_ipv6: Option<String>,

    #[arg(long = "enableIPv4")]
    pub enable_ipv4: Option<String>,

    #[arg(long = "port")]
    pub port: Option<u16>,

    #[arg(long = "dnsPreferIPv6")]
    pub dns_prefer_ipv6: Option<bool>,

    #[arg(long = "browserLaunchEnabled", alias = "autorun")]
    pub browser_launch_enabled: Option<bool>,

    #[arg(long = "browserLaunchHostname", alias = "autorunHostname")]
    pub browser_launch_hostname: Option<String>,

    #[arg(long = "browserLaunchPort", alias = "autorunPortOverride")]
    pub browser_launch_port: Option<i32>,

    #[arg(long = "browserLaunchAvoidLocalhost", alias = "avoidLocalhost")]
    pub browser_launch_avoid_localhost: Option<bool>,

    #[arg(long = "listen")]
    pub listen: Option<bool>,

    #[arg(long = "listenAddressIPv6")]
    pub listen_address_ipv6: Option<String>,

    #[arg(long = "listenAddressIPv4")]
    pub listen_address_ipv4: Option<String>,

    #[arg(long = "corsProxy")]
    pub cors_proxy: Option<bool>,

    #[arg(long = "disableCsrf")]
    pub disable_csrf: Option<bool>,

    #[arg(long = "ssl")]
    pub ssl: Option<bool>,

    #[arg(long = "certPath")]
    pub cert_path: Option<PathBuf>,

    #[arg(long = "keyPath")]
    pub key_path: Option<PathBuf>,

    #[arg(long = "keyPassphrase")]
    pub key_passphrase: Option<String>,

    #[arg(long = "whitelist")]
    pub whitelist: Option<bool>,

    #[arg(long = "basicAuthMode")]
    pub basic_auth_mode: Option<bool>,

    #[arg(long = "enableKeepAlive")]
    pub enable_keep_alive: Option<bool>,

    #[arg(long = "requestProxyEnabled")]
    pub request_proxy_enabled: Option<bool>,

    #[arg(long = "requestProxyUrl")]
    pub request_proxy_url: Option<String>,

    #[arg(long = "requestProxyBypass", num_args = 0..)]
    pub request_proxy_bypass: Option<Vec<String>>,

    #[arg(long = "heartbeatInterval")]
    pub heartbeat_interval: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub raw: YamlValue,
    pub path: PathBuf,
    pub cli: CliArgs,
}

impl AppConfig {
    pub fn load(cli: CliArgs, server_dir: &Path) -> anyhow::Result<Self> {
        let is_global = std::env::var("FORCE_GLOBAL_MODE")
            .ok()
            .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
            .or(cli.global)
            .unwrap_or(false);

        let config_path = if is_global {
            let base = dirs::data_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("SillyTavern");
            let _ = std::fs::create_dir_all(&base);
            base.join("config.yaml")
        } else if let Some(ref p) = cli.config_path {
            p.clone()
        } else {
            let candidate = server_dir.join("config.yaml");
            if candidate.exists() {
                candidate
            } else {
                PathBuf::from("./config.yaml")
            }
        };

        let raw = if config_path.exists() {
            let txt = std::fs::read_to_string(&config_path)?;
            serde_yaml::from_str::<YamlValue>(&txt)?
        } else {
            let default_path = server_dir.join("default").join("config.yaml");
            if default_path.exists() {
                let txt = std::fs::read_to_string(&default_path)?;
                let val = serde_yaml::from_str::<YamlValue>(&txt)?;
                if let Some(parent) = config_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(&config_path, &txt);
                val
            } else {
                YamlValue::Mapping(Default::default())
            }
        };

        Ok(Self {
            raw,
            path: config_path,
            cli,
        })
    }

    /// Resolve effective DATA_ROOT path.
    pub fn resolve_data_root(&self, server_dir: &Path) -> PathBuf {
        let is_global = std::env::var("FORCE_GLOBAL_MODE")
            .ok()
            .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
            .or(self.cli.global)
            .unwrap_or(false);

        if is_global {
            let base = dirs::data_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("SillyTavern")
                .join("data");
            let _ = std::fs::create_dir_all(&base);
            return base;
        }

        let raw_path = if let Some(ref p) = self.cli.data_root {
            p.clone()
        } else {
            let cfg_val = self.get_string("dataRoot", "./data");
            PathBuf::from(cfg_val)
        };

        let resolved = if raw_path.is_absolute() {
            raw_path
        } else {
            server_dir.join(raw_path)
        };
        if let Err(e) = std::fs::create_dir_all(&resolved) {
            warn!("Failed to create dataRoot {:?}: {}", resolved, e);
        }
        resolved
    }

    pub fn key_to_env(key: &str) -> String {
        format!("SILLYTAVERN_{}", key.to_uppercase().replace('.', "_"))
    }

    pub fn lookup_yaml(&self, dotted_key: &str) -> Option<&YamlValue> {
        let mut cur = &self.raw;
        for part in dotted_key.split('.') {
            match cur {
                YamlValue::Mapping(map) => {
                    cur = map.get(YamlValue::String(part.to_string()))?;
                }
                _ => return None,
            }
        }
        Some(cur)
    }

    pub fn get_bool(&self, key: &str, default: bool) -> bool {
        let env_key = Self::key_to_env(key);
        if let Ok(env_val) = std::env::var(&env_key) {
            let t = env_val.trim().to_ascii_lowercase();
            return match t.as_str() {
                "true" => true,
                "false" => false,
                "" => false,
                _ => true,
            };
        }
        match self.lookup_yaml(key) {
            Some(YamlValue::Bool(b)) => *b,
            Some(YamlValue::String(s)) => {
                let t = s.trim().to_ascii_lowercase();
                match t.as_str() {
                    "true" => true,
                    "false" => false,
                    "" => false,
                    _ => true,
                }
            }
            Some(YamlValue::Number(n)) => n.as_f64().map(|v| v != 0.0).unwrap_or(false),
            Some(YamlValue::Null) | None => default,
            Some(_) => true,
        }
    }

    pub fn get_f64(&self, key: &str, default: f64) -> f64 {
        let env_key = Self::key_to_env(key);
        if let Ok(env_val) = std::env::var(&env_key) {
            return env_val.trim().parse::<f64>().unwrap_or(default);
        }
        match self.lookup_yaml(key) {
            Some(YamlValue::Number(n)) => n.as_f64().unwrap_or(default),
            Some(YamlValue::String(s)) => s.trim().parse::<f64>().unwrap_or(default),
            _ => default,
        }
    }

    pub fn get_i64(&self, key: &str, default: i64) -> i64 {
        self.get_f64(key, default as f64) as i64
    }

    pub fn get_string(&self, key: &str, default: &str) -> String {
        let env_key = Self::key_to_env(key);
        if let Ok(env_val) = std::env::var(&env_key) {
            return env_val;
        }
        match self.lookup_yaml(key) {
            Some(YamlValue::String(s)) => s.clone(),
            Some(YamlValue::Number(n)) => n.to_string(),
            Some(YamlValue::Bool(b)) => b.to_string(),
            _ => default.to_string(),
        }
    }

    pub fn get_opt_string(&self, key: &str) -> Option<String> {
        let env_key = Self::key_to_env(key);
        if let Ok(env_val) = std::env::var(&env_key) {
            return Some(env_val);
        }
        match self.lookup_yaml(key) {
            Some(YamlValue::String(s)) => Some(s.clone()),
            Some(YamlValue::Number(n)) => Some(n.to_string()),
            Some(YamlValue::Bool(b)) => Some(b.to_string()),
            _ => None,
        }
    }

    pub fn get_string_vec(&self, key: &str, default: Vec<String>) -> Vec<String> {
        let env_key = Self::key_to_env(key);
        if let Ok(env_val) = std::env::var(&env_key) {
            if let Ok(parsed) = serde_json::from_str::<Vec<String>>(&env_val) {
                return parsed;
            }
            return default;
        }
        match self.lookup_yaml(key) {
            Some(YamlValue::Sequence(seq)) => seq
                .iter()
                .filter_map(|v| match v {
                    YamlValue::String(s) => Some(s.clone()),
                    YamlValue::Number(n) => Some(n.to_string()),
                    _ => None,
                })
                .collect(),
            Some(YamlValue::String(s)) => vec![s.clone()],
            _ => default,
        }
    }

    pub fn get_bytes(&self, key: &str, default_bytes: usize) -> usize {
        let env_key = Self::key_to_env(key);
        if let Ok(env_val) = std::env::var(&env_key) {
            return parse_bytes_size(&env_val).unwrap_or(default_bytes);
        }
        match self.lookup_yaml(key) {
            Some(YamlValue::Number(n)) => n.as_u64().map(|v| v as usize).unwrap_or(default_bytes),
            Some(YamlValue::String(s)) => parse_bytes_size(s).unwrap_or(default_bytes),
            _ => default_bytes,
        }
    }

    pub fn get_request_overrides(&self) -> Vec<(Vec<String>, BTreeMap<String, String>)> {
        let mut out = Vec::new();
        let Some(YamlValue::Sequence(seq)) = self.lookup_yaml("requestOverrides") else {
            return out;
        };
        for item in seq {
            if let YamlValue::Mapping(m) = item {
                let hosts = match m.get(YamlValue::String("hosts".into())) {
                    Some(YamlValue::Sequence(h)) => h
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect::<Vec<_>>(),
                    _ => continue,
                };
                let mut headers = BTreeMap::new();
                if let Some(YamlValue::Mapping(hm)) = m.get(YamlValue::String("headers".into())) {
                    for (k, v) in hm {
                        if let (Some(ks), Some(vs)) = (k.as_str(), v.as_str()) {
                            headers.insert(ks.to_string(), vs.to_string());
                        }
                    }
                }
                if !hosts.is_empty() && !headers.is_empty() {
                    out.push((hosts, headers));
                }
            }
        }
        out
    }

    // Effective CLI > config > default accessors
    pub fn port(&self) -> u16 {
        self.cli
            .port
            .unwrap_or_else(|| self.get_i64("port", 8000).clamp(1, 65535) as u16)
    }

    pub fn listen(&self) -> bool {
        self.cli.listen.unwrap_or_else(|| self.get_bool("listen", false))
    }

    pub fn listen_address_ipv4(&self) -> String {
        self.cli
            .listen_address_ipv4
            .clone()
            .unwrap_or_else(|| self.get_string("listenAddress.ipv4", "0.0.0.0"))
    }

    pub fn listen_address_ipv6(&self) -> String {
        self.cli
            .listen_address_ipv6
            .clone()
            .unwrap_or_else(|| self.get_string("listenAddress.ipv6", "[::]"))
    }

    pub fn enable_ipv4(&self) -> String {
        self.cli
            .enable_ipv4
            .clone()
            .unwrap_or_else(|| self.get_string("protocol.ipv4", "true"))
    }

    pub fn enable_ipv6(&self) -> String {
        self.cli
            .enable_ipv6
            .clone()
            .unwrap_or_else(|| self.get_string("protocol.ipv6", "false"))
    }

    pub fn whitelist_mode(&self) -> bool {
        self.cli
            .whitelist
            .unwrap_or_else(|| self.get_bool("whitelistMode", true))
    }

    pub fn basic_auth_mode(&self) -> bool {
        self.cli
            .basic_auth_mode
            .unwrap_or_else(|| self.get_bool("basicAuthMode", false))
    }

    pub fn disable_csrf(&self) -> bool {
        self.cli
            .disable_csrf
            .unwrap_or_else(|| self.get_bool("disableCsrfProtection", false))
    }

    pub fn enable_cors_proxy(&self) -> bool {
        self.cli
            .cors_proxy
            .unwrap_or_else(|| self.get_bool("enableCorsProxy", false))
    }

    pub fn enable_user_accounts(&self) -> bool {
        self.get_bool("enableUserAccounts", false)
    }

    pub fn enable_keep_alive(&self) -> bool {
        self.cli
            .enable_keep_alive
            .unwrap_or_else(|| self.get_bool("enableKeepAlive", false))
    }

    pub fn heartbeat_interval(&self) -> u64 {
        self.cli
            .heartbeat_interval
            .unwrap_or_else(|| self.get_i64("heartbeatInterval", 0).max(0) as u64)
    }

    pub fn browser_launch_enabled(&self) -> bool {
        self.cli
            .browser_launch_enabled
            .unwrap_or_else(|| self.get_bool("browserLaunch.enabled", false))
    }

    pub fn browser_launch_hostname(&self) -> String {
        self.cli
            .browser_launch_hostname
            .clone()
            .unwrap_or_else(|| self.get_string("browserLaunch.hostname", "auto"))
    }

    pub fn browser_launch_port(&self) -> i32 {
        self.cli
            .browser_launch_port
            .unwrap_or_else(|| self.get_i64("browserLaunch.port", -1) as i32)
    }

    pub fn browser_launch_avoid_localhost(&self) -> bool {
        self.cli
            .browser_launch_avoid_localhost
            .unwrap_or_else(|| self.get_bool("browserLaunch.avoidLocalhost", false))
    }

    pub fn request_proxy_enabled(&self) -> bool {
        self.cli
            .request_proxy_enabled
            .unwrap_or_else(|| self.get_bool("requestProxy.enabled", false))
    }

    pub fn request_proxy_url(&self) -> String {
        self.cli
            .request_proxy_url
            .clone()
            .unwrap_or_else(|| self.get_string("requestProxy.url", ""))
    }

    pub fn request_proxy_bypass(&self) -> Vec<String> {
        self.cli
            .request_proxy_bypass
            .clone()
            .unwrap_or_else(|| self.get_string_vec("requestProxy.bypass", vec![]))
    }

    pub fn ssl_enabled(&self) -> bool {
        self.cli.ssl.unwrap_or_else(|| self.get_bool("ssl.enabled", false))
    }

    pub fn ssl_cert_path(&self) -> PathBuf {
        self.cli
            .cert_path
            .clone()
            .unwrap_or_else(|| PathBuf::from(self.get_string("ssl.certPath", "certs/cert.pem")))
    }

    pub fn ssl_key_path(&self) -> PathBuf {
        self.cli
            .key_path
            .clone()
            .unwrap_or_else(|| PathBuf::from(self.get_string("ssl.keyPath", "certs/privkey.pem")))
    }

    pub fn allow_keys_exposure(&self) -> bool {
        self.get_bool("allowKeysExposure", false)
    }

    pub fn extensions_enabled(&self) -> bool {
        self.get_bool("extensions.enabled", true)
    }

    pub fn enable_server_plugins(&self) -> bool {
        self.get_bool("enableServerPlugins", false)
    }

    pub fn session_timeout_ms(&self) -> Option<i64> {
        let secs = self.get_i64("sessionTimeout", -1);
        if secs > 0 {
            Some(secs * 1000)
        } else if secs < 0 {
            Some(34_560_000_000) // 400 days
        } else {
            None // session cookie
        }
    }
}
