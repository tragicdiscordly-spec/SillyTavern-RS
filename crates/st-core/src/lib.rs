pub mod config;
pub mod http_client;
pub mod secrets;
pub mod state;
pub mod storage;
pub mod users;
pub mod util;

pub use config::{AppConfig, CliArgs};
pub use secrets::{SecretEntry, SecretKeys};
pub use state::{AppState, AppStateInner, ServerVersion, StBody, StMultipart, UploadedFile};
pub use storage::NodePersistStore;
pub use users::{SessionData, UserContext, UserDirectories, UserProfile, UserStore};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::users::{CookieSessionCodec, hash_password};
    use crate::util::{flatten_schema, is_path_under_parent, sanitize_filename, slugify};
    use std::path::Path;

    #[test]
    fn node_persist_sha256_matches_real_st_file() {
        let dir = std::env::temp_dir().join(format!("st_test_{}", uuid::Uuid::new_v4()));
        let store = NodePersistStore::open(&dir).unwrap();
        let p = store.datum_path("user:default-user");
        assert_eq!(
            p.file_name().unwrap().to_str().unwrap(),
            "3a5bb37ab86ac047d8ef481ee2e7bd3683d694ff8502a7cfe6951af849015dcc"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cookie_session_roundtrip_and_tamper_reject() {
        let codec = CookieSessionCodec::new("super-secret-key".to_string());
        let sess = SessionData {
            handle: Some("default-user".to_string()),
            version: Some("0123456789abcdef".to_string()),
            csrf_token: Some("tok123".to_string()),
            touch: Some(1700000000000),
        };
        let (val, sig) = codec.encode(&sess);
        let header = format!("{}={}; {}={}", codec.cookie_name, val, codec.sig_name, sig);
        let decoded = codec.decode(&header).expect("valid cookie");
        assert_eq!(decoded.handle.as_deref(), Some("default-user"));
        assert_eq!(decoded.csrf_token.as_deref(), Some("tok123"));

        let bad_header = format!("{}={}; {}=bad", codec.cookie_name, val, codec.sig_name);
        assert!(codec.decode(&bad_header).is_none());
    }

    #[test]
    fn scrypt_nfc_equivalence() {
        // Composed é (U+00E9) vs decomposed e + combining acute (U+0065 U+0301)
        let h1 = hash_password("caf\u{00e9}", "testsalt");
        let h2 = hash_password("cafe\u{0301}", "testsalt");
        assert_eq!(h1, h2);
        // Exact byte-for-byte match against Node v24 crypto.scryptSync('café'.normalize(), 'testsalt', 64)
        assert_eq!(
            h1,
            "kvgDmUFmkTxAVXwLgml3W11fmLS9qLrgu71tkVPL1/TtvnNfratV7O2dh38QX5Tn5AC97C5hypKgI3jzGmStkg=="
        );
    }

    #[test]
    fn sanitize_and_path_confinement() {
        assert_eq!(sanitize_filename("../evil/card?.png"), "..evilcard.png");
        assert_eq!(sanitize_filename("CON.txt"), "");
        assert_eq!(slugify("  Café User! 42 "), "cafe-user-42");
        assert!(is_path_under_parent(Path::new("/a/b"), Path::new("/a/b/c.png")));
        assert!(!is_path_under_parent(Path::new("/a/b"), Path::new("/a/b/../secret")));
        assert!(!is_path_under_parent(Path::new("/a/b"), Path::new("/a/bc/file")));
    }

    #[test]
    fn schema_flatten_strips_google_fields() {
        let s = serde_json::json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$defs": { "item": { "type": "string", "default": "x" } },
            "type": "object",
            "additionalProperties": false,
            "properties": { "a": { "$ref": "#/$defs/item" } }
        });
        let flat = flatten_schema(&s, true);
        assert!(flat.get("$schema").is_none());
        assert!(flat.get("additionalProperties").is_none());
        assert_eq!(flat["properties"]["a"]["type"], "string");
        assert!(flat["properties"]["a"].get("default").is_none());
    }
}

