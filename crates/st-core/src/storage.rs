use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

use crate::util::atomic_write;

/// 100% file-format compatible with `node-persist` v4 (`SHA256(key)` filenames + `{"key","value"}`).
#[derive(Debug)]
pub struct NodePersistStore {
    dir: PathBuf,
    lock: Mutex<()>,
}

#[derive(Debug, Serialize, Deserialize)]
struct DatumEnvelope {
    key: String,
    value: Value,
}

impl NodePersistStore {
    pub fn open(dir: impl Into<PathBuf>) -> std::io::Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            lock: Mutex::new(()),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn datum_path(&self, key: &str) -> PathBuf {
        let mut hasher = Sha256::new();
        hasher.update(key.as_bytes());
        let name = hex::encode(hasher.finalize());
        self.dir.join(name)
    }

    pub fn get_item(&self, key: &str) -> Option<Value> {
        let _g = self.lock.lock();
        let path = self.datum_path(key);
        let txt = std::fs::read_to_string(&path).ok()?;
        let env: DatumEnvelope = serde_json::from_str(&txt).ok()?;
        if env.key == key {
            Some(env.value)
        } else {
            None
        }
    }

    pub fn set_item(&self, key: &str, value: Value) -> std::io::Result<()> {
        let _g = self.lock.lock();
        let env = DatumEnvelope {
            key: key.to_string(),
            value,
        };
        let bytes = serde_json::to_vec(&env)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        atomic_write(&self.datum_path(key), &bytes)
    }

    pub fn remove_item(&self, key: &str) -> std::io::Result<()> {
        let _g = self.lock.lock();
        let path = self.datum_path(key);
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
        Ok(())
    }

    pub fn entries(&self) -> Vec<(String, Value)> {
        let _g = self.lock.lock();
        let mut out = Vec::new();
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return out;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if let Ok(txt) = std::fs::read_to_string(&path) {
                if let Ok(env) = serde_json::from_str::<DatumEnvelope>(&txt) {
                    out.push((env.key, env.value));
                }
            }
        }
        out
    }

    pub fn keys(&self) -> Vec<String> {
        self.entries().into_iter().map(|(k, _)| k).collect()
    }
}
