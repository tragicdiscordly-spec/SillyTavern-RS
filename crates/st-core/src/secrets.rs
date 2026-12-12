use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use uuid::Uuid;

use crate::users::UserDirectories;
use crate::util::{atomic_write, atomic_write_json_pretty};

static SECRETS_LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));

#[allow(non_snake_case)]
pub struct SecretKeys;

pub const SECRET_KEYS: SecretKeys = SecretKeys;

impl SecretKeys {
    pub const HORDE: &'static str = "api_key_horde";
    pub const MANCER: &'static str = "api_key_mancer";
    pub const VLLM: &'static str = "api_key_vllm";
    pub const APHRODITE: &'static str = "api_key_aphrodite";
    pub const TABBY: &'static str = "api_key_tabby";
    pub const OPENAI: &'static str = "api_key_openai";
    pub const NOVEL: &'static str = "api_key_novel";
    pub const CLAUDE: &'static str = "api_key_claude";
    pub const DEEPL: &'static str = "deepl";
    pub const LIBRE: &'static str = "libre";
    pub const LIBRE_URL: &'static str = "libre_url";
    pub const LINGVA_URL: &'static str = "lingva_url";
    pub const ONERING_URL: &'static str = "oneringtranslator_url";
    pub const DEEPLX_URL: &'static str = "deeplx_url";
    pub const OPENROUTER: &'static str = "api_key_openrouter";
    pub const AI21: &'static str = "api_key_ai21";
    pub const MAKERSUITE: &'static str = "api_key_makersuite";
    pub const VERTEXAI: &'static str = "api_key_vertexai";
    pub const VERTEXAI_SERVICE_ACCOUNT: &'static str = "vertexai_service_account_json";
    pub const SERPAPI: &'static str = "api_key_serpapi";
    pub const TOGETHERAI: &'static str = "api_key_togetherai";
    pub const MISTRALAI: &'static str = "api_key_mistralai";
    pub const CUSTOM: &'static str = "api_key_custom";
    pub const OOBA: &'static str = "api_key_ooba";
    pub const INFERMATICAI: &'static str = "api_key_infermaticai";
    pub const DREAMGEN: &'static str = "api_key_dreamgen";
    pub const NOMICAI: &'static str = "api_key_nomicai";
    pub const KOBOLDCPP: &'static str = "api_key_koboldcpp";
    pub const LLAMACPP: &'static str = "api_key_llamacpp";
    pub const COHERE: &'static str = "api_key_cohere";
    pub const PERPLEXITY: &'static str = "api_key_perplexity";
    pub const GROQ: &'static str = "api_key_groq";
    pub const AZURE_TTS: &'static str = "api_key_azure_tts";
    pub const FEATHERLESS: &'static str = "api_key_featherless";
    pub const HUGGINGFACE: &'static str = "api_key_huggingface";
    pub const STABILITY: &'static str = "api_key_stability";
    pub const CUSTOM_OPENAI_TTS: &'static str = "api_key_custom_openai_tts";
    pub const TAVILY: &'static str = "api_key_tavily";
    pub const CHUTES: &'static str = "api_key_chutes";
    pub const ELECTRONHUB: &'static str = "api_key_electronhub";
    pub const NANOGPT: &'static str = "api_key_nanogpt";
    pub const BFL: &'static str = "api_key_bfl";
    pub const COMFY_RUNPOD: &'static str = "api_key_comfy_runpod";
    pub const FALAI: &'static str = "api_key_falai";
    pub const GENERIC: &'static str = "api_key_generic";
    pub const DEEPSEEK: &'static str = "api_key_deepseek";
    pub const SERPER: &'static str = "api_key_serper";
    pub const AIMLAPI: &'static str = "api_key_aimlapi";
    pub const XAI: &'static str = "api_key_xai";
    pub const FIREWORKS: &'static str = "api_key_fireworks";
    pub const MINIMAX: &'static str = "api_key_minimax";
    pub const MINIMAX_GROUP_ID: &'static str = "minimax_group_id";
    pub const MOONSHOT: &'static str = "api_key_moonshot";
    pub const COMETAPI: &'static str = "api_key_cometapi";
    pub const AZURE_OPENAI: &'static str = "api_key_azure_openai";
    pub const ZAI: &'static str = "api_key_zai";
    pub const SILICONFLOW: &'static str = "api_key_siliconflow";
    pub const ELEVENLABS: &'static str = "api_key_elevenlabs";
    pub const POLLINATIONS: &'static str = "api_key_pollinations";
    pub const WORKERS_AI: &'static str = "api_key_workers_ai";
    pub const VOLCENGINE_APP_ID: &'static str = "volcengine_app_id";
    pub const VOLCENGINE_ACCESS_KEY: &'static str = "volcengine_access_key";
}

pub const ALL_SECRET_KEYS: &[&str] = &[
    "api_key_horde",
    "api_key_mancer",
    "api_key_vllm",
    "api_key_aphrodite",
    "api_key_tabby",
    "api_key_openai",
    "api_key_novel",
    "api_key_claude",
    "deepl",
    "libre",
    "libre_url",
    "lingva_url",
    "oneringtranslator_url",
    "deeplx_url",
    "api_key_openrouter",
    "api_key_ai21",
    "api_key_makersuite",
    "api_key_vertexai",
    "vertexai_service_account_json",
    "api_key_serpapi",
    "api_key_togetherai",
    "api_key_mistralai",
    "api_key_custom",
    "api_key_ooba",
    "api_key_infermaticai",
    "api_key_dreamgen",
    "api_key_nomicai",
    "api_key_koboldcpp",
    "api_key_llamacpp",
    "api_key_cohere",
    "api_key_perplexity",
    "api_key_groq",
    "api_key_azure_tts",
    "api_key_featherless",
    "api_key_huggingface",
    "api_key_stability",
    "api_key_custom_openai_tts",
    "api_key_tavily",
    "api_key_chutes",
    "api_key_electronhub",
    "api_key_nanogpt",
    "api_key_bfl",
    "api_key_comfy_runpod",
    "api_key_falai",
    "api_key_generic",
    "api_key_deepseek",
    "api_key_serper",
    "api_key_aimlapi",
    "api_key_xai",
    "api_key_fireworks",
    "api_key_minimax",
    "minimax_group_id",
    "api_key_moonshot",
    "api_key_cometapi",
    "api_key_azure_openai",
    "api_key_zai",
    "api_key_siliconflow",
    "api_key_elevenlabs",
    "api_key_pollinations",
    "api_key_workers_ai",
    "volcengine_app_id",
    "volcengine_access_key",
];

pub static EXPORTABLE_SECRET_KEYS: Lazy<HashSet<&'static str>> = Lazy::new(|| {
    [
        "libre_url",
        "lingva_url",
        "oneringtranslator_url",
        "deeplx_url",
    ]
    .into_iter()
    .collect()
});

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretEntry {
    pub id: String,
    pub value: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub active: bool,
}

fn secrets_path(dirs: &UserDirectories) -> std::path::PathBuf {
    dirs.root.join("secrets.json")
}

fn read_store_unlocked(path: &Path) -> Map<String, Value> {
    if !path.exists() {
        let _ = atomic_write(path, b"{}");
        return Map::new();
    }
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub fn is_key_exposable(key: &str, allow_keys_exposure: bool) -> bool {
    allow_keys_exposure || EXPORTABLE_SECRET_KEYS.contains(key)
}

pub fn mask_secret(value: &str) -> String {
    let utf16_len: usize = value.encode_utf16().count();
    if utf16_len <= 10 {
        "*".repeat(10)
    } else {
        let tail: String = value
            .chars()
            .rev()
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("*******{}", tail)
    }
}

/// Read active (or specific id) secret value. Returns `None` if absent/empty.
pub fn read_secret(dirs: &UserDirectories, key: &str) -> Option<String> {
    read_secret_by_id(dirs, key, None)
}

pub fn read_secret_by_id(dirs: &UserDirectories, key: &str, id: Option<&str>) -> Option<String> {
    let _g = SECRETS_LOCK.lock();
    let store = read_store_unlocked(&secrets_path(dirs));
    let val = store.get(key)?;
    if let Some(s) = val.as_str() {
        return if s.is_empty() { None } else { Some(s.to_string()) };
    }
    let arr = val.as_array()?;
    let entries: Vec<SecretEntry> = arr
        .iter()
        .filter_map(|v| serde_json::from_value(v.clone()).ok())
        .collect();
    let chosen = if let Some(target_id) = id.filter(|s| !s.is_empty()) {
        entries.iter().find(|e| e.id == target_id)
    } else {
        entries.iter().find(|e| e.active)
    };
    chosen
        .map(|e| e.value.clone())
        .filter(|s| !s.is_empty())
}

pub fn read_all_secrets_state(
    dirs: &UserDirectories,
    allow_keys_exposure: bool,
) -> HashMap<String, Option<Vec<SecretEntry>>> {
    let _g = SECRETS_LOCK.lock();
    let store = read_store_unlocked(&secrets_path(dirs));
    let mut out = HashMap::new();
    for &k in ALL_SECRET_KEYS {
        let entry = store.get(k).and_then(|v| v.as_array()).map(|arr| {
            arr.iter()
                .filter_map(|item| serde_json::from_value::<SecretEntry>(item.clone()).ok())
                .map(|mut e| {
                    if !is_key_exposable(k, allow_keys_exposure) {
                        e.value = mask_secret(&e.value);
                    }
                    e
                })
                .collect::<Vec<_>>()
        });
        out.insert(k.to_string(), entry);
    }
    out
}

pub fn read_all_active_flat(dirs: &UserDirectories) -> Map<String, Value> {
    let _g = SECRETS_LOCK.lock();
    let store = read_store_unlocked(&secrets_path(dirs));
    let mut out = Map::new();
    for (k, v) in store {
        if k == "_migrated" {
            continue;
        }
        if let Some(arr) = v.as_array() {
            if let Some(active) = arr
                .iter()
                .filter_map(|i| serde_json::from_value::<SecretEntry>(i.clone()).ok())
                .find(|e| e.active)
            {
                out.insert(k, Value::String(active.value));
            }
        }
    }
    out
}

pub fn has_key_entries(dirs: &UserDirectories, key: &str) -> bool {
    let _g = SECRETS_LOCK.lock();
    let store = read_store_unlocked(&secrets_path(dirs));
    store
        .get(key)
        .and_then(|v| v.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false)
}

pub fn write_secret(
    dirs: &UserDirectories,
    key: &str,
    value: &str,
    label: Option<&str>,
) -> std::io::Result<String> {
    let _g = SECRETS_LOCK.lock();
    let path = secrets_path(dirs);
    let mut store = read_store_unlocked(&path);
    let mut entries: Vec<SecretEntry> = store
        .get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|i| serde_json::from_value::<SecretEntry>(i.clone()).ok())
                .collect()
        })
        .unwrap_or_default();

    for e in &mut entries {
        e.active = false;
    }
    let id = Uuid::new_v4().to_string();
    entries.push(SecretEntry {
        id: id.clone(),
        value: value.to_string(),
        label: label
            .filter(|l| !l.is_empty())
            .unwrap_or("Unlabeled")
            .to_string(),
        active: true,
    });
    store.insert(
        key.to_string(),
        serde_json::to_value(&entries).unwrap_or(Value::Array(vec![])),
    );
    atomic_write_json_pretty(&path, &store)?;
    Ok(id)
}

pub fn delete_secret(dirs: &UserDirectories, key: &str, id: Option<&str>) -> std::io::Result<()> {
    let _g = SECRETS_LOCK.lock();
    let path = secrets_path(dirs);
    let mut store = read_store_unlocked(&path);
    let Some(arr) = store.get(key).and_then(|v| v.as_array()) else {
        return Ok(());
    };
    let mut entries: Vec<SecretEntry> = arr
        .iter()
        .filter_map(|i| serde_json::from_value::<SecretEntry>(i.clone()).ok())
        .collect();
    if let Some(target_id) = id.filter(|s| !s.is_empty()) {
        entries.retain(|e| e.id != target_id);
    } else if let Some(pos) = entries.iter().position(|e| e.active) {
        entries.remove(pos);
    }
    if entries.is_empty() {
        store.remove(key);
    } else {
        if !entries.iter().any(|e| e.active) {
            entries[0].active = true;
        }
        store.insert(
            key.to_string(),
            serde_json::to_value(&entries).unwrap_or(Value::Array(vec![])),
        );
    }
    atomic_write_json_pretty(&path, &store)
}

pub fn rotate_secret(dirs: &UserDirectories, key: &str, id: &str) -> std::io::Result<()> {
    let _g = SECRETS_LOCK.lock();
    let path = secrets_path(dirs);
    let mut store = read_store_unlocked(&path);
    let Some(arr) = store.get(key).and_then(|v| v.as_array()) else {
        return Ok(());
    };
    let mut entries: Vec<SecretEntry> = arr
        .iter()
        .filter_map(|i| serde_json::from_value::<SecretEntry>(i.clone()).ok())
        .collect();
    if !entries.iter().any(|e| e.id == id) {
        return Ok(());
    }
    for e in &mut entries {
        e.active = e.id == id;
    }
    store.insert(
        key.to_string(),
        serde_json::to_value(&entries).unwrap_or(Value::Array(vec![])),
    );
    atomic_write_json_pretty(&path, &store)
}

pub fn rename_secret(
    dirs: &UserDirectories,
    key: &str,
    id: &str,
    label: &str,
) -> std::io::Result<()> {
    let _g = SECRETS_LOCK.lock();
    let path = secrets_path(dirs);
    let mut store = read_store_unlocked(&path);
    let Some(arr) = store.get(key).and_then(|v| v.as_array()) else {
        return Ok(());
    };
    let mut entries: Vec<SecretEntry> = arr
        .iter()
        .filter_map(|i| serde_json::from_value::<SecretEntry>(i.clone()).ok())
        .collect();
    for e in &mut entries {
        if e.id == id {
            e.label = label.to_string();
        }
    }
    store.insert(
        key.to_string(),
        serde_json::to_value(&entries).unwrap_or(Value::Array(vec![])),
    );
    atomic_write_json_pretty(&path, &store)
}

/// Migrate legacy `{key: string}` secrets store to array format with backup (`secrets.js`).
pub fn migrate_flat_secrets(dirs: &UserDirectories) -> std::io::Result<()> {
    let _g = SECRETS_LOCK.lock();
    let path = secrets_path(dirs);
    if !path.exists() {
        return Ok(());
    }
    let raw = std::fs::read_to_string(&path)?;
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
        return Ok(());
    };
    if map.is_empty() || map.contains_key("_migrated") || map.values().any(|v| v.is_array()) {
        return Ok(());
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let backup_path = dirs
        .backups
        .join(format!("secrets_migration_{}.json", now_ms));
    let _ = std::fs::create_dir_all(&dirs.backups);
    let _ = std::fs::write(&backup_path, raw.as_bytes());

    let mut migrated = Map::new();
    for (k, v) in map {
        if let Some(s) = v.as_str() {
            if !s.trim().is_empty() {
                let entry = SecretEntry {
                    id: Uuid::new_v4().to_string(),
                    value: s.to_string(),
                    label: k.clone(),
                    active: true,
                };
                migrated.insert(k, serde_json::to_value(vec![entry]).unwrap());
            }
        }
    }
    migrated.insert("_migrated".to_string(), Value::Array(vec![]));
    atomic_write_json_pretty(&path, &migrated)
}
