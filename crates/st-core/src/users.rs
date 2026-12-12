use base64::Engine;
use base64::engine::general_purpose::{STANDARD as B64_STD, URL_SAFE_NO_PAD as B64_URL};
use dashmap::DashMap;
use hmac::{Hmac, Mac};
use parking_lot::Mutex;
use rand::Rng;
use scrypt::{Params as ScryptParams, scrypt};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use sha3::Shake256;
use sha3::digest::{ExtendableOutput, Update, XofReader};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use unicode_normalization::UnicodeNormalization;

use crate::storage::NodePersistStore;
use crate::util::{atomic_write, mime_from_path, sanitize_filename};

pub const DEFAULT_USER_HANDLE: &str = "default-user";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserProfile {
    pub handle: String,
    pub name: String,
    pub created: i64,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub admin: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub salt: String,
}

fn default_true() -> bool {
    true
}

impl UserProfile {
    pub fn default_user() -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        Self {
            handle: DEFAULT_USER_HANDLE.to_string(),
            name: "User".to_string(),
            created: now,
            password: String::new(),
            admin: true,
            enabled: true,
            salt: String::new(),
        }
    }

    /// 16 lowercase hex chars of SHAKE256(JSON.stringify([handle, password, salt]), 8 bytes).
    pub fn session_version(&self) -> String {
        let payload = serde_json::to_string(&(&self.handle, &self.password, &self.salt))
            .unwrap_or_default();
        let mut hasher = Shake256::default();
        hasher.update(payload.as_bytes());
        let mut reader = hasher.finalize_xof();
        let mut out = [0u8; 8];
        reader.read(&mut out);
        hex::encode(out)
    }
}

/// All 30 directory keys from `USER_DIRECTORY_TEMPLATE`.
#[derive(Debug, Clone)]
pub struct UserDirectories {
    pub root: PathBuf,
    pub thumbnails: PathBuf,
    pub thumbnails_bg: PathBuf,
    pub thumbnails_avatar: PathBuf,
    pub thumbnails_persona: PathBuf,
    pub worlds: PathBuf,
    pub user: PathBuf,
    pub avatars: PathBuf,
    pub user_images: PathBuf,
    pub groups: PathBuf,
    pub group_chats: PathBuf,
    pub chats: PathBuf,
    pub characters: PathBuf,
    pub backgrounds: PathBuf,
    pub novelai_settings: PathBuf,
    pub koboldai_settings: PathBuf,
    pub openai_settings: PathBuf,
    pub textgen_settings: PathBuf,
    pub themes: PathBuf,
    pub moving_ui: PathBuf,
    pub extensions: PathBuf,
    pub instruct: PathBuf,
    pub context: PathBuf,
    pub quickreplies: PathBuf,
    pub assets: PathBuf,
    pub comfy_workflows: PathBuf,
    pub files: PathBuf,
    pub vectors: PathBuf,
    pub backups: PathBuf,
    pub sysprompt: PathBuf,
    pub reasoning: PathBuf,
}

impl UserDirectories {
    pub fn for_handle(data_root: &Path, handle: &str) -> Self {
        let u = data_root.join(handle);
        Self {
            thumbnails: u.join("thumbnails"),
            thumbnails_bg: u.join("thumbnails").join("bg"),
            thumbnails_avatar: u.join("thumbnails").join("avatar"),
            thumbnails_persona: u.join("thumbnails").join("persona"),
            worlds: u.join("worlds"),
            user: u.join("user"),
            avatars: u.join("User Avatars"),
            user_images: u.join("user").join("images"),
            groups: u.join("groups"),
            group_chats: u.join("group chats"),
            chats: u.join("chats"),
            characters: u.join("characters"),
            backgrounds: u.join("backgrounds"),
            novelai_settings: u.join("NovelAI Settings"),
            koboldai_settings: u.join("KoboldAI Settings"),
            openai_settings: u.join("OpenAI Settings"),
            textgen_settings: u.join("TextGen Settings"),
            themes: u.join("themes"),
            moving_ui: u.join("movingUI"),
            extensions: u.join("extensions"),
            instruct: u.join("instruct"),
            context: u.join("context"),
            quickreplies: u.join("QuickReplies"),
            assets: u.join("assets"),
            comfy_workflows: u.join("user").join("workflows"),
            files: u.join("user").join("files"),
            vectors: u.join("vectors"),
            backups: u.join("backups"),
            sysprompt: u.join("sysprompt"),
            reasoning: u.join("reasoning"),
            root: u,
        }
    }

    pub fn ensure_all(&self) -> std::io::Result<()> {
        let all = [
            &self.root,
            &self.thumbnails,
            &self.thumbnails_bg,
            &self.thumbnails_avatar,
            &self.thumbnails_persona,
            &self.worlds,
            &self.user,
            &self.avatars,
            &self.user_images,
            &self.groups,
            &self.group_chats,
            &self.chats,
            &self.characters,
            &self.backgrounds,
            &self.novelai_settings,
            &self.koboldai_settings,
            &self.openai_settings,
            &self.textgen_settings,
            &self.themes,
            &self.moving_ui,
            &self.extensions,
            &self.instruct,
            &self.context,
            &self.quickreplies,
            &self.assets,
            &self.comfy_workflows,
            &self.files,
            &self.vectors,
            &self.backups,
            &self.sysprompt,
            &self.reasoning,
        ];
        for d in all {
            std::fs::create_dir_all(d)?;
        }
        Ok(())
    }

    pub fn preset_dir(&self, api_id: &str) -> Option<&PathBuf> {
        match api_id {
            "kobold" | "koboldhorde" => Some(&self.koboldai_settings),
            "novel" => Some(&self.novelai_settings),
            "openai" => Some(&self.openai_settings),
            "textgenerationwebui" => Some(&self.textgen_settings),
            "instruct" => Some(&self.instruct),
            "context" => Some(&self.context),
            "sysprompt" => Some(&self.sysprompt),
            "reasoning" => Some(&self.reasoning),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct UserContext {
    pub profile: UserProfile,
    pub directories: UserDirectories,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionData {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(rename = "csrfToken", skip_serializing_if = "Option::is_none")]
    pub csrf_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub touch: Option<i64>,
}

/// Wire-compatible with Node `cookie-session` + `keygrip` (SHA-1 HMAC base64url).
#[derive(Debug, Clone)]
pub struct CookieSessionCodec {
    pub cookie_name: String,
    pub sig_name: String,
    pub secret: String,
}

impl CookieSessionCodec {
    pub fn new(secret: String) -> Self {
        let host = hostname::get()
            .ok()
            .and_then(|s| s.into_string().ok())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "localhost".to_string());
        let mut h = Sha256::new();
        Digest::update(&mut h, host.as_bytes());
        let hex_hash = hex::encode(h.finalize());
        let cookie_name = format!("session-{}", &hex_hash[..8]);
        let sig_name = format!("{}.sig", cookie_name);
        Self {
            cookie_name,
            sig_name,
            secret,
        }
    }

    pub fn sign(&self, data: &str) -> String {
        let mut mac =
            Hmac::<Sha1>::new_from_slice(self.secret.as_bytes()).expect("HMAC accepts any key");
        hmac::Mac::update(&mut mac, data.as_bytes());
        let result = mac.finalize().into_bytes();
        B64_URL.encode(result)
    }

    pub fn verify(&self, value: &str, sig: &str) -> bool {
        let input = format!("{}={}", self.cookie_name, value);
        let expected = self.sign(&input);
        constant_time_eq(expected.as_bytes(), sig.as_bytes())
    }

    pub fn encode(&self, session: &SessionData) -> (String, String) {
        let json = serde_json::to_string(session).unwrap_or_else(|_| "{}".to_string());
        let val = B64_STD.encode(json.as_bytes());
        let sig = self.sign(&format!("{}={}", self.cookie_name, val));
        (val, sig)
    }

    pub fn decode(&self, cookie_header: &str) -> Option<SessionData> {
        let mut val = None;
        let mut sig = None;
        for part in cookie_header.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                let k = k.trim();
                let v = v.trim();
                if k == self.cookie_name {
                    val = Some(v);
                } else if k == self.sig_name {
                    sig = Some(v);
                }
            }
        }
        let (val, sig) = (val?, sig?);
        if !self.verify(val, sig) {
            return None;
        }
        let decoded = B64_STD.decode(val).ok()?;
        serde_json::from_slice(&decoded).ok()
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn load_or_create_cookie_secret(data_root: &Path) -> std::io::Result<String> {
    let path = data_root.join("cookie-secret.txt");
    if path.exists() {
        let txt = std::fs::read_to_string(&path)?;
        if !txt.is_empty() {
            return Ok(txt);
        }
    }
    let mut bytes = [0u8; 64];
    rand::thread_rng().fill(&mut bytes);
    let secret = B64_STD.encode(bytes);
    atomic_write(&path, secret.as_bytes())?;
    Ok(secret)
}

/// Generate 16-byte random salt encoded as standard Base64 (matching Node `users.js`).
pub fn generate_salt() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill(&mut bytes);
    B64_STD.encode(bytes)
}

/// Password hash 100% compatible with Node `crypto.scryptSync(password.normalize(), salt, 64).toString('base64')`.
pub fn hash_password(password: &str, salt: &str) -> String {
    let normalized: String = password.nfc().collect();
    // Node default scrypt params: N=16384 (log_n=14), r=8, p=1, output=64
    let params = ScryptParams::new(14, 8, 1, 64).expect("valid scrypt params");
    let mut out = [0u8; 64];
    scrypt(normalized.as_bytes(), salt.as_bytes(), &params, &mut out)
        .expect("scrypt computation failed");
    B64_STD.encode(out)
}

pub fn verify_password(password: &str, salt: &str, expected_hash: &str) -> bool {
    let computed = hash_password(password, salt);
    constant_time_eq(computed.as_bytes(), expected_hash.as_bytes())
}

#[derive(Debug)]
pub struct UserStore {
    pub data_root: PathBuf,
    storage: NodePersistStore,
    dir_cache: DashMap<String, UserDirectories>,
}

impl UserStore {
    pub fn open(data_root: impl Into<PathBuf>) -> std::io::Result<Self> {
        let data_root = data_root.into();
        let storage = NodePersistStore::open(data_root.join("_storage"))?;
        let store = Self {
            data_root,
            storage,
            dir_cache: DashMap::new(),
        };
        let existing_users = store.list_handles();
        if existing_users.is_empty() {
            let def = UserProfile::default_user();
            store.save_profile(&def)?;
        }
        Ok(store)
    }

    pub fn get_directories(&self, handle: &str) -> UserDirectories {
        if let Some(entry) = self.dir_cache.get(handle) {
            return entry.clone();
        }
        let dirs = UserDirectories::for_handle(&self.data_root, handle);
        self.dir_cache.insert(handle.to_string(), dirs.clone());
        dirs
    }

    pub fn list_handles(&self) -> Vec<String> {
        self.storage
            .keys()
            .into_iter()
            .filter_map(|k| k.strip_prefix("user:").map(|s| s.to_string()))
            .collect()
    }

    pub fn list_profiles(&self) -> Vec<UserProfile> {
        let mut profiles: Vec<UserProfile> = self
            .storage
            .entries()
            .into_iter()
            .filter(|(k, _)| k.starts_with("user:"))
            .filter_map(|(_, v)| serde_json::from_value::<UserProfile>(v).ok())
            .collect();
        profiles.sort_by_key(|p| p.created);
        profiles
    }

    pub fn list_all_directories(&self) -> Vec<(String, UserDirectories)> {
        self.list_handles()
            .into_iter()
            .map(|h| {
                let d = self.get_directories(&h);
                (h, d)
            })
            .collect()
    }

    pub fn get_profile(&self, handle: &str) -> Option<UserProfile> {
        let val = self.storage.get_item(&format!("user:{}", handle))?;
        serde_json::from_value(val).ok()
    }

    pub fn save_profile(&self, profile: &UserProfile) -> std::io::Result<()> {
        let val = serde_json::to_value(profile)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        self.storage
            .set_item(&format!("user:{}", profile.handle), val)
    }

    pub fn delete_profile(&self, handle: &str) -> std::io::Result<()> {
        self.storage.remove_item(&format!("user:{}", handle))
    }

    pub fn set_avatar(&self, handle: &str, data_url: &str) -> std::io::Result<()> {
        self.storage.set_item(
            &format!("avatar:{}", handle),
            serde_json::Value::String(data_url.to_string()),
        )
    }

    pub fn get_user_avatar(&self, handle: &str) -> String {
        if let Some(val) = self.storage.get_item(&format!("avatar:{}", handle)) {
            if let Some(s) = val.as_str() {
                if !s.is_empty() {
                    return s.to_string();
                }
            }
        }
        let dirs = self.get_directories(handle);
        let settings_path = dirs.root.join("settings.json");
        if let Ok(txt) = std::fs::read_to_string(&settings_path) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                let chosen = v
                    .get("power_user")
                    .and_then(|p| p.get("default_persona"))
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        v.get("user_avatar")
                            .and_then(|s| s.as_str())
                            .filter(|s| !s.is_empty())
                    });
                if let Some(filename) = chosen {
                    let safe = sanitize_filename(filename);
                    let path = dirs.avatars.join(&safe);
                    if let Ok(bytes) = std::fs::read(&path) {
                        let mime = mime_from_path(&path);
                        return format!("data:{};base64,{}", mime, B64_STD.encode(bytes));
                    }
                }
            }
        }
        "/img/default-user.png".to_string()
    }

    pub fn ensure_all_directories(&self, server_dir: &Path) -> std::io::Result<()> {
        let public_dirs = [
            server_dir.join("public").join("img"),
            server_dir.join("backups"),
            server_dir.join("public").join("sounds"),
            server_dir.join("public").join("scripts").join("extensions"),
            server_dir
                .join("public")
                .join("scripts")
                .join("extensions")
                .join("third-party"),
            self.data_root.join("_uploads"),
            self.data_root.join("_cache"),
            self.data_root.join("_errors"),
            self.data_root.join("_css"),
        ];
        for d in &public_dirs {
            let _ = std::fs::create_dir_all(d);
        }
        for (_, dirs) in self.list_all_directories() {
            dirs.ensure_all()?;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct RateLimiter {
    max_points: u64,
    window: Duration,
    entries: Mutex<HashMap<String, (u64, Instant)>>,
}

impl RateLimiter {
    pub fn new(max_points: i64, window_secs: u64) -> Self {
        let max_points = if max_points <= 0 {
            u64::MAX
        } else {
            max_points as u64
        };
        Self {
            max_points,
            window: Duration::from_secs(window_secs),
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Pre-check: rejects only if consumed > max_points (matching `rate-limiter-flexible`).
    pub fn check(&self, key: &str) -> Result<(), u64> {
        let mut map = self.entries.lock();
        if let Some((points, start)) = map.get(key).copied() {
            if start.elapsed() >= self.window {
                map.remove(key);
                return Ok(());
            }
            if points > self.max_points {
                let rem = self.window.saturating_sub(start.elapsed());
                return Err(rem.as_secs().max(1));
            }
        }
        Ok(())
    }

    /// Consume 1 point. Returns Err(retry_after_secs) if limit exceeded.
    pub fn consume(&self, key: &str) -> Result<(), u64> {
        let mut map = self.entries.lock();
        let now = Instant::now();
        let entry = map.entry(key.to_string()).or_insert((0, now));
        if entry.1.elapsed() >= self.window {
            *entry = (0, now);
        }
        entry.0 = entry.0.saturating_add(1);
        if entry.0 > self.max_points {
            let rem = self.window.saturating_sub(entry.1.elapsed());
            return Err(rem.as_secs().max(1));
        }
        Ok(())
    }

    pub fn delete(&self, key: &str) {
        self.entries.lock().remove(key);
    }
}

#[derive(Debug)]
pub struct RateLimiters {
    pub basic_auth: RateLimiter,
    pub login: RateLimiter,
    pub recover: RateLimiter,
    pub reset: RateLimiter,
}

#[derive(Debug, Default)]
pub struct TempCodeCache {
    entries: Mutex<HashMap<String, (String, Instant)>>,
}

impl TempCodeCache {
    pub fn generate(&self, handle: &str) -> String {
        let mut rng = rand::thread_rng();
        let code: String = (0..6).map(|_| char::from(b'0' + rng.gen_range(0..10))).collect();
        self.entries.lock().insert(
            handle.to_string(),
            (code.clone(), Instant::now() + Duration::from_secs(300)),
        );
        code
    }

    pub fn verify(&self, handle: &str, code: &str) -> bool {
        let map = self.entries.lock();
        if let Some((stored, exp)) = map.get(handle) {
            if *exp > Instant::now() && stored == code {
                return true;
            }
        }
        false
    }

    pub fn remove(&self, handle: &str) {
        self.entries.lock().remove(handle);
    }
}
