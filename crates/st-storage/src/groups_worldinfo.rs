use std::{fs, io, path::{Path, PathBuf}, time::{SystemTime, UNIX_EPOCH}};

use axum::{Extension, Json, Router, extract::Request, http::StatusCode, response::{IntoResponse, Response}, routing::post};
use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};
use st_core::{AppState, StBody, UserContext, UserDirectories, state::{extract_form_or_json, ok_text}, util::{atomic_write, atomic_write_json_pretty, is_valid_filename, sanitize_filename}};

pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false, Value::Bool(b) => *b, Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(), _ => true,
    }
}

pub(crate) fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(), Value::Object(_) => "[object Object]".into(),
        Value::Array(a) => a.iter().map(|v| if v.is_null() { String::new() } else { js_string(v) }).collect::<Vec<_>>().join(","),
        _ => v.to_string(),
    }
}

pub(crate) fn millis(t: SystemTime) -> f64 {
    let ms = |d: std::time::Duration| d.as_secs() as f64 * 1000.0 + f64::from(d.subsec_nanos()) / 1e6;
    t.duration_since(UNIX_EPOCH).map(ms).unwrap_or_else(|e| -ms(e.duration()))
}

pub(crate) fn iso(ms: i64) -> String {
    chrono::DateTime::<Utc>::from_timestamp_millis(ms).map(|d| d.to_rfc3339_opts(SecondsFormat::Millis, true)).unwrap_or_default()
}

pub(crate) fn files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    Ok(fs::read_dir(dir)?.filter_map(Result::ok).filter(|e| e.file_type().is_ok_and(|t| t.is_file())).map(|e| e.path()).collect())
}

pub(crate) fn confined(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else { return false };
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else { return false };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(m) if m.file_type().is_symlink() => return false,
            Err(e) if e.kind() != io::ErrorKind::NotFound => return false,
            _ => (),
        }
    }
    true
}

pub(crate) fn read_doc(path: &Path) -> io::Result<Value> {
    serde_json::from_reader(io::BufReader::new(fs::File::open(path)?)).map_err(io::Error::other)
}

pub(crate) fn stem(path: &Path) -> &str { path.file_stem().and_then(|s| s.to_str()).unwrap_or("") }
pub(crate) fn basename(path: &Path) -> &str { path.file_name().and_then(|s| s.to_str()).unwrap_or("") }
pub(crate) fn ext(path: &Path) -> &str { path.extension().and_then(|s| s.to_str()).unwrap_or("") }

pub fn groups_router() -> Router<AppState> {
    Router::new().route("/all", post(groups_all)).route("/create", post(groups_create))
        .route("/edit", post(groups_edit)).route("/delete", post(groups_delete))
}

pub fn worldinfo_router() -> Router<AppState> {
    Router::new().route("/list", post(world_list)).route("/get", post(world_get))
        .route("/delete", post(world_delete)).route("/import", post(world_import)).route("/edit", post(world_edit))
}

fn document(dir: &Path, id: &Value, suffix: &str) -> PathBuf {
    dir.join(sanitize_filename(&format!("{}.{suffix}", js_string(id))))
}

fn strip_metadata(group: &mut Value) {
    if let Some(obj) = group.as_object_mut() { obj.remove("chat_metadata"); obj.remove("past_metadata"); }
}

const SERVER: StatusCode = StatusCode::INTERNAL_SERVER_ERROR;
const BAD: StatusCode = StatusCode::BAD_REQUEST;
type Reply = Result<Json<Value>, StatusCode>;

async fn groups_all(Extension(user): Extension<UserContext>) -> Reply {
    let dirs = user.directories;
    if !confined(&dirs.root,&dirs.groups) || !confined(&dirs.root,&dirs.group_chats) {return Err(BAD);}
    fs::create_dir_all(&dirs.groups).map_err(|_| SERVER)?;
    let mut chats = std::collections::HashMap::new();
    for path in files(&dirs.group_chats).map_err(|_| SERVER)? {
        if ext(&path) == "jsonl" && let Ok(m) = path.metadata() {
            chats.insert(stem(&path).to_owned(), (m.len(), m.modified().map(millis).unwrap_or_default()));
        }
    }
    let mut out = Vec::new();
    for path in files(&dirs.groups).map_err(|_| SERVER)? {
        if ext(&path) != "json" { continue; }
        let Ok(mut g @ Value::Object(_)) = read_doc(&path) else { continue };
        let Ok(m) = path.metadata() else { continue };
        let date = m.created().map(millis).unwrap_or_default();
        let mut size = 0;
        let mut last = 0.0_f64;
        if let Some(ids) = g["chats"].as_array() {
            let mut seen = std::collections::HashSet::new();
            for id in ids.iter().filter_map(Value::as_str).filter(|id| seen.insert(*id)) {
                if let Some(&(n, t)) = chats.get(id) { size += n; last = last.max(t); }
            }
        }
        g["date_added"] = json!(date); g["create_date"] = json!(iso(date as i64));
        g["chat_size"] = json!(size); g["date_last_chat"] = json!(last); out.push(g);
    }
    Ok(Json(json!(out)))
}

async fn groups_create(Extension(user): Extension<UserContext>, StBody(b): StBody) -> Reply {
    if !b.is_object() { return Err(BAD); }
    let id = Utc::now().timestamp_millis().to_string();
    let mut g = json!({"id":id,"name":"New Group","members":[],"allow_self_responses":truthy(&b["allow_self_responses"]),
        "activation_strategy":0,"generation_mode":0,"disabled_members":[],"chat_id":id,"chats":[id],"auto_mode_delay":5,
        "generation_mode_join_prefix":"","generation_mode_join_suffix":""});
    for k in ["name","members","activation_strategy","generation_mode","disabled_members","chat_id","chats","auto_mode_delay","generation_mode_join_prefix","generation_mode_join_suffix"] {
        if !b[k].is_null() { g[k] = b[k].clone(); }
    }
    for k in ["avatar_url", "fav"] { if let Some(v) = b.get(k) { g[k] = v.clone(); } }
    let path = group_path(&user.directories,&g)?;
    atomic_write_json_pretty(&path, &g).map_err(|_| SERVER)?;
    Ok(Json(g))
}

fn group_path(dirs: &UserDirectories, b: &Value) -> Result<PathBuf, StatusCode> {
    let id = &b["id"];
    if !truthy(id) || !is_valid_filename(&js_string(id)) { return Err(BAD); }
    let path = document(&dirs.groups, id, "json");
    if !confined(&dirs.root, &path) {return Err(BAD);}
    Ok(path)
}

async fn groups_edit(Extension(user): Extension<UserContext>, StBody(mut b): StBody) -> Reply {
    let path = group_path(&user.directories, &b)?;
    strip_metadata(&mut b); atomic_write_json_pretty(&path, &b).map_err(|_| SERVER)?;
    Ok(Json(json!({"ok":true})))
}

async fn groups_delete(Extension(user): Extension<UserContext>, StBody(b): StBody) -> Reply {
    let dirs = user.directories;
    let path = group_path(&dirs, &b)?;
    if let Ok(g) = read_doc(&path) && let Some(ids) = g["chats"].as_array() {
        for id in ids { let path = document(&dirs.group_chats, id, "jsonl"); if confined(&dirs.root,&path) {let _ = fs::remove_file(path);} }
    }
    if path.exists() { fs::remove_file(path).map_err(|_| SERVER)?; }
    Ok(Json(json!({"ok":true})))
}

pub fn migrate_group_chats_metadata_format(dirs: &[UserDirectories]) {
    for d in dirs {
        let backup = d.backups.join("_group_metadata_update");
        for path in files(&d.groups).unwrap_or_default() {
            if ext(&path) != "json" || !confined(&d.root,&path) || !confined(&d.root,&backup.join(basename(&path))) { continue; }
            let Ok(mut g) = read_doc(&path) else { continue };
            if g.get("chat_metadata").is_none() && g.get("past_metadata").is_none() { continue; }
            if fs::create_dir_all(&backup).and_then(|_| fs::copy(&path, backup.join(basename(&path)))).is_err() { continue; }
            let Some(ids) = g["chats"].as_array() else { continue };
            for id in ids {
                let chat = document(&d.group_chats, id, "jsonl");
                if !confined(&d.root,&chat) || !confined(&d.root,&backup.join(basename(&chat))) {continue;}
                let Ok(raw) = fs::read_to_string(&chat) else { continue };
                let mut records = raw.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()).filter(truthy).peekable();
                if records.peek().and_then(|v| v.get("chat_metadata")).is_some() { continue; }
                if fs::copy(&chat, backup.join(basename(&chat))).is_err() { continue; }
                let m = if js_string(id) == js_string(&g["chat_id"]) { &g["chat_metadata"] } else { &g["past_metadata"][js_string(id)] };
                let mut text = json!({"chat_metadata":if truthy(m) {m.clone()} else {json!({})}, "user_name":"unused", "character_name":"unused"}).to_string();
                for record in records { text.push('\n'); text.push_str(&record.to_string()); }
                if let Err(e) = atomic_write(&chat, text.as_bytes()) { tracing::warn!(%e, path=%chat.display(), "group chat migration failed"); }
            }
            strip_metadata(&mut g);
            if let Err(e) = atomic_write_json_pretty(&path, &g) { tracing::warn!(%e, path=%path.display(), "group migration failed"); }
        }
    }
}

async fn world_list(Extension(user): Extension<UserContext>) -> Reply {
    if !confined(&user.directories.root,&user.directories.worlds) {return Err(BAD);}
    let mut paths = files(&user.directories.worlds).map_err(|_| SERVER)?;
    paths.sort_by_cached_key(|p| basename(p).to_lowercase());
    let mut out = Vec::new();
    for p in paths.into_iter().filter(|p| ext(p).eq_ignore_ascii_case("json")) {
        let Ok(raw) = fs::read(p.as_path()) else { continue };
        let v = serde_json::from_slice::<Value>(&raw).unwrap_or_default();
        let e = &v["extensions"];
        out.push(json!({"file_id":stem(&p),"name":if truthy(&v["name"]) {v["name"].clone()} else {json!(stem(&p))},
            "extensions":if e.is_object() || e.is_array() {e.clone()} else {json!({})}}));
    }
    Ok(Json(json!(out)))
}

async fn world_get(Extension(user): Extension<UserContext>, StBody(b): StBody) -> Reply {
    if !truthy(&b["name"]) { return Err(BAD); }
    let path = document(&user.directories.worlds, &b["name"], "json");
    if !confined(&user.directories.root,&path) { return Err(BAD); }
    match read_doc(&path) {
        Ok(v) => Ok(Json(v)), Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Json(json!({"entries":{}}))), Err(_) => Err(SERVER),
    }
}

async fn world_delete(Extension(user): Extension<UserContext>, StBody(b): StBody) -> Result<Response, StatusCode> {
    if !truthy(&b["name"]) { return Err(BAD); }
    let path = document(&user.directories.worlds, &b["name"], "json");
    if !confined(&user.directories.root,&path) { return Err(BAD); }
    fs::remove_file(path).map_err(|_| SERVER)?;
    Ok(ok_text())
}

const INVALID: &str = "Is not a valid world info file";
const NO_NAME: &str = "World file must have a name";

async fn world_import(Extension(user): Extension<UserContext>, req: Request) -> Result<Response, StatusCode> {
    let (b, f) = extract_form_or_json(req).await?;
    let f = f.ok_or(BAD)?;
    let raw = b["convertedData"].as_str().filter(|s| !s.is_empty()).map(str::as_bytes).unwrap_or(&f.bytes);
    if !serde_json::from_slice::<Value>(raw).is_ok_and(|v| v.get("entries").is_some()) { return Ok((BAD, INVALID).into_response()); }
    let safe = sanitize_filename(&f.original_name);
    let name = stem(Path::new(&safe));
    if name.is_empty() { return Ok((BAD, NO_NAME).into_response()); }
    let path = user.directories.worlds.join(format!("{name}.json"));
    if !confined(&user.directories.root,&path) { return Err(BAD); }
    atomic_write(&path, raw).map_err(|_| SERVER)?;
    Ok(Json(json!({"name":name})).into_response())
}

async fn world_edit(Extension(user): Extension<UserContext>, StBody(b): StBody) -> Result<Response, StatusCode> {
    if !b.is_object() { return Err(BAD); }
    if !truthy(&b["name"]) { return Ok((BAD, NO_NAME).into_response()); }
    if b["data"].get("entries").is_none() { return Ok((BAD, INVALID).into_response()); }
    let path = document(&user.directories.worlds, &b["name"], "json");
    if !confined(&user.directories.root,&path) { return Err(BAD); }
    atomic_write_json_pretty(&path, &b["data"]).map_err(|_| SERVER)?;
    Ok(Json(json!({"ok":true})).into_response())
}
