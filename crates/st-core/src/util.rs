use chrono::Local;
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use crate::state::ServerVersion;

pub const UNSET_SENTINEL: &str = "__@@UNSET@@__";

pub static FORBIDDEN_EXTENSIONS: Lazy<HashSet<&'static str>> = Lazy::new(|| {
    [
        ".php", ".exe", ".com", ".dll", ".pif", ".application", ".gadget", ".msi", ".jar",
        ".cmd", ".bat", ".reg", ".sh", ".py", ".js", ".jse", ".jsp", ".pdf", ".html", ".htm",
        ".hta", ".vb", ".vbs", ".vbe", ".cpl", ".msc", ".scr", ".sql", ".iso", ".img", ".dmg",
        ".ps1", ".ps1xml", ".ps2", ".ps2xml", ".psc1", ".psc2", ".msh", ".msh1", ".msh2",
        ".mshxml", ".msh1xml", ".msh2xml", ".scf", ".lnk", ".inf", ".doc", ".docm", ".docx",
        ".dot", ".dotm", ".dotx", ".xls", ".xlsm", ".xlsx", ".xlt", ".xltm", ".xltx", ".xlam",
        ".ppt", ".pptm", ".pptx", ".pot", ".potm", ".potx", ".ppam", ".ppsx", ".ppsm", ".pps",
        ".sldx", ".sldm", ".ws",
    ]
    .into_iter()
    .collect()
});

static ILLEGAL_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r#"[/?<>\\:*|"]"#).unwrap());
static CONTROL_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"[\x00-\x1f\x80-\x9f]").unwrap());
static RESERVED_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\.+$").unwrap());
static WINDOWS_RESERVED_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^(con|prn|aux|nul|com[0-9]|lpt[0-9])(\..*)?$").unwrap());
static WINDOWS_TRAILING_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"[. ]+$").unwrap());
static ASSET_FILENAME_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[a-zA-Z0-9_\-.]+$").unwrap());

/// Exact Rust equivalent of Node's `sanitize-filename` package.
pub fn sanitize_filename(input: &str) -> String {
    sanitize_filename_with(input, "")
}

pub fn sanitize_filename_with(input: &str, replacement: &str) -> String {
    let s = ILLEGAL_RE.replace_all(input, replacement);
    let s = CONTROL_RE.replace_all(&s, replacement);
    let s = RESERVED_RE.replace_all(&s, replacement);
    let s = WINDOWS_RESERVED_RE.replace_all(&s, replacement);
    let s = WINDOWS_TRAILING_RE.replace_all(&s, replacement);
    let mut sanitized = s.into_owned();
    // Truncate to 255 UTF-8 bytes without splitting a char
    if sanitized.len() > 255 {
        let mut idx = 255;
        while idx > 0 && !sanitized.is_char_boundary(idx) {
            idx -= 1;
        }
        sanitized.truncate(idx);
    }
    if !replacement.is_empty() {
        // Second pass without replacement if replacement itself introduced reserved chars
        let s2 = ILLEGAL_RE.replace_all(&sanitized, "");
        let s2 = CONTROL_RE.replace_all(&s2, "");
        let s2 = RESERVED_RE.replace_all(&s2, "");
        let s2 = WINDOWS_RESERVED_RE.replace_all(&s2, "");
        let s2 = WINDOWS_TRAILING_RE.replace_all(&s2, "");
        sanitized = s2.into_owned();
    }
    sanitized
}

/// Matches `middleware/validateFileName.js`: reject `/`, NUL, and `\` on Windows.
pub fn is_valid_filename(name: &str) -> bool {
    if name.contains('/') || name.contains('\0') {
        return false;
    }
    #[cfg(windows)]
    if name.contains('\\') {
        return false;
    }
    true
}

/// Validate upload filename per `assets.js` & `files.js` shared check order.
pub fn validate_upload_filename(name: &str) -> Result<(), &'static str> {
    if !ASSET_FILENAME_RE.is_match(name) {
        return Err("Illegal character in filename; only alphanumeric, '_', '-' are accepted.");
    }
    if let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str()) {
        let dotted = format!(".{}", ext.to_ascii_lowercase());
        if FORBIDDEN_EXTENSIONS.contains(dotted.as_str()) {
            return Err("Forbidden file extension.");
        }
    }
    if name.starts_with('.') {
        return Err("Filename cannot start with '.'");
    }
    if sanitize_filename(name) != name {
        return Err("Reserved or long filename.");
    }
    Ok(())
}

/// Normalize a path lexically (resolving `.` and `..` without requiring filesystem existence).
pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::Normal(c) => out.push(c),
        }
    }
    out
}

/// Exact normalized path containment check (equality passes, prevents `../` escapes).
pub fn is_path_under_parent(parent: &Path, child: &Path) -> bool {
    let abs_parent = if parent.is_absolute() {
        lexical_normalize(parent)
    } else {
        lexical_normalize(&std::env::current_dir().unwrap_or_default().join(parent))
    };
    let abs_child = if child.is_absolute() {
        lexical_normalize(child)
    } else {
        lexical_normalize(&std::env::current_dir().unwrap_or_default().join(child))
    };
    #[cfg(windows)]
    {
        let p_comps: Vec<String> = abs_parent
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        let c_comps: Vec<String> = abs_child
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        c_comps.len() >= p_comps.len() && c_comps[..p_comps.len()] == p_comps[..]
    }
    #[cfg(not(windows))]
    {
        abs_child.starts_with(&abs_parent)
    }
}

/// Client-relative POSIX URL path with leading `/`, matching `clientRelativePath`.
pub fn client_relative_path(user_root: &Path, full_path: &Path) -> String {
    let norm_root = lexical_normalize(user_root);
    let norm_full = lexical_normalize(full_path);
    if let Ok(rel) = norm_full.strip_prefix(&norm_root) {
        let s = rel.to_string_lossy().replace('\\', "/");
        if s.starts_with('/') {
            s
        } else {
            format!("/{}", s)
        }
    } else {
        let root_str = norm_root.to_string_lossy().replace('\\', "/");
        let full_str = norm_full.to_string_lossy().replace('\\', "/");
        let stripped = full_str
            .strip_prefix(&root_str)
            .unwrap_or(&full_str)
            .trim_start_matches('/');
        format!("/{}", stripped)
    }
}

/// Atomic file write: writes to a temp file in the same directory then renames over target.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file"),
        uuid::Uuid::new_v4().simple()
    );
    let tmp_path = path.with_file_name(tmp_name);
    std::fs::write(&tmp_path, bytes)?;
    // On Windows std::fs::rename replaces existing target atomically via MoveFileExW(MOVEFILE_REPLACE_EXISTING)
    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

/// Atomic 4-space pretty JSON write without trailing newline (matches ST `A4`).
pub fn atomic_write_json_pretty<T: serde::Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
    value
        .serialize(&mut ser)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    atomic_write(path, &buf)
}

/// Atomic compact JSON write without trailing newline.
pub fn atomic_write_json_compact<T: serde::Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    atomic_write(path, &bytes)
}

/// Local `YYYY-MM-DD@HHhMMmSSsmmmms` (SillyTavern `humanizedDateTime` / `H`).
pub fn humanized_date_time() -> String {
    let now = Local::now();
    format!(
        "{}@{}h{}m{}s{:03}ms",
        now.format("%Y-%m-%d"),
        now.format("%H"),
        now.format("%M"),
        now.format("%S"),
        now.timestamp_subsec_millis()
    )
}

/// Local `YYYYMMDD-HHMMSS` (SillyTavern `T`).
pub fn backup_timestamp() -> String {
    Local::now().format("%Y%m%d-%H%M%S").to_string()
}

/// Parse byte size strings like `"100mb"`, `"256kb"`, `"8mb"`, `"1024"`.
pub fn parse_bytes_size(s: &str) -> Option<usize> {
    let trimmed = s.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    let idx = trimmed
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(trimmed.len());
    let num: f64 = trimmed[..idx].parse().ok()?;
    let unit = trimmed[idx..].trim();
    let mult: f64 = match unit {
        "" | "b" => 1.0,
        "kb" | "k" => 1024.0,
        "mb" | "m" => 1024.0 * 1024.0,
        "gb" | "g" => 1024.0 * 1024.0 * 1024.0,
        "tb" | "t" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((num * mult) as usize)
}

/// Format byte sizes matching Node `bytes.format` (`123B`, `1.23KB`, `4.5MB`).
pub fn format_bytes_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    let format_num = |val: f64, unit: &str| {
        let s = format!("{:.2}", val);
        let s = s.trim_end_matches('0').trim_end_matches('.');
        format!("{}{}", s, unit)
    };
    if b >= GB {
        format_num(b / GB, "GB")
    } else if b >= MB {
        format_num(b / MB, "MB")
    } else if b >= KB {
        format_num(b / KB, "KB")
    } else {
        format!("{}B", bytes)
    }
}

/// Slugify handle matching `users-admin.js`.
pub fn slugify(text: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let deburred: String = text
        .nfd()
        .filter(|c| !unicode_normalization::char::is_combining_mark(*c))
        .collect();
    let lower = deburred.trim().to_ascii_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut last_dash = false;
    for ch in lower.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

/// `trimV1(s) = String(s).replace(/\/$/, '').replace(/\/v1$/, '')`
pub fn trim_v1(s: &str) -> String {
    let s = s.strip_suffix('/').unwrap_or(s);
    s.strip_suffix("/v1").unwrap_or(s).to_string()
}

/// Deep merge JSON objects (`util.js:503-523`), overwriting arrays/scalars/null.
pub fn deep_merge_json(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(tmap), Value::Object(pmap)) => {
            for (k, v) in pmap {
                if v.is_object() {
                    if let Some(existing) = tmap.get_mut(k) {
                        if existing.is_object() {
                            deep_merge_json(existing, v);
                            continue;
                        }
                    }
                }
                tmap.insert(k.clone(), v.clone());
            }
        }
        (t, p) => *t = p.clone(),
    }
}

/// Recursively remove object keys equal to `__@@UNSET@@__` (does not recurse into arrays).
pub fn remove_unset_sentinels(val: &mut Value) {
    if let Value::Object(map) = val {
        let mut to_remove = Vec::new();
        for (k, v) in map.iter_mut() {
            if v.as_str() == Some(UNSET_SENTINEL) {
                to_remove.push(k.clone());
            } else if v.is_object() {
                remove_unset_sentinels(v);
            }
        }
        for k in to_remove {
            map.remove(&k);
        }
    }
}

/// Flatten local `#/$defs/...` references in JSON Schema (`util.js:1459-1507`).
pub fn flatten_schema(schema: &Value, is_google: bool) -> Value {
    let mut root = schema.clone();
    let defs = root
        .as_object_mut()
        .and_then(|o| o.remove("$defs"))
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    fn resolve(
        node: &Value,
        defs: &Map<String, Value>,
        is_google: bool,
        visited: &mut HashSet<String>,
    ) -> Value {
        match node {
            Value::Object(map) => {
                if let Some(ref_str) = map.get("$ref").and_then(|v| v.as_str()) {
                    if let Some(def_name) = ref_str.strip_prefix("#/$defs/") {
                        if visited.contains(def_name) {
                            return Value::Object(Map::new());
                        }
                        if let Some(def_val) = defs.get(def_name) {
                            visited.insert(def_name.to_string());
                            let res = resolve(def_val, defs, is_google, visited);
                            visited.remove(def_name);
                            return res;
                        }
                        return Value::Object(Map::new());
                    }
                }
                let mut out = Map::new();
                for (k, v) in map {
                    if is_google
                        && matches!(
                            k.as_str(),
                            "default" | "additionalProperties" | "exclusiveMinimum" | "propertyNames"
                        )
                    {
                        continue;
                    }
                    out.insert(k.clone(), resolve(v, defs, is_google, visited));
                }
                Value::Object(out)
            }
            Value::Array(arr) => Value::Array(
                arr.iter()
                    .map(|item| resolve(item, defs, is_google, visited))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    let mut visited = HashSet::new();
    let mut res = resolve(&root, &defs, is_google, &mut visited);
    if let Some(obj) = res.as_object_mut() {
        obj.remove("$schema");
    }
    res
}

/// Normalize ZIP entry path (`util.js:266-289`).
pub fn normalize_zip_entry_path(raw: &str) -> Option<String> {
    let replaced = raw.replace('\\', "/");
    let trimmed = replaced.trim().trim_start_matches("./");
    let mut parts: Vec<&str> = Vec::new();
    for seg in trimmed.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

pub fn mime_from_path(path: &Path) -> String {
    mime_guess::from_path(path)
        .first_raw()
        .unwrap_or("application/octet-stream")
        .to_string()
}

pub fn get_version(server_dir: &Path) -> ServerVersion {
    let mut pkg_version = env!("CARGO_PKG_VERSION").to_string();
    let pkg_path = server_dir.join("package.json");
    if let Ok(txt) = std::fs::read_to_string(&pkg_path) {
        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
            if let Some(ver) = v.get("version").and_then(|s| s.as_str()) {
                pkg_version = ver.to_string();
            }
        }
    }
    let git_out = |args: &[&str]| -> Option<String> {
        let output = Command::new("git")
            .arg("-C")
            .arg(server_dir)
            .args(args)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    };

    let git_revision = git_out(&["rev-parse", "--short", "HEAD"]);
    let git_branch = git_out(&["rev-parse", "--abbrev-ref", "HEAD"]);
    let commit_date = git_revision
        .as_deref()
        .and_then(|rev| git_out(&["show", "-s", "--format=%ci", rev]));
    let is_latest = match (
        git_out(&["rev-parse", "HEAD"]),
        git_out(&["rev-parse", "--abbrev-ref", "@{u}"])
            .and_then(|u| git_out(&["rev-parse", &u])),
    ) {
        (Some(local), Some(remote)) => local == remote,
        _ => true,
    };

    ServerVersion {
        agent: format!("SillyTavern:{}:Cohee#1207", pkg_version),
        pkg_version,
        git_revision,
        git_branch,
        commit_date,
        is_latest,
    }
}
