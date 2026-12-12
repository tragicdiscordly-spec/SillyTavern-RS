use axum::{Extension, Json, Router, extract::State, http::{StatusCode, header}, response::{Html, IntoResponse, Response}, extract::DefaultBodyLimit, handler::Handler, routing::MethodRouter};
use bytes::Bytes;
use parking_lot::Mutex;
use rayon::prelude::*;
use serde_json::{Value, json};
use st_core::{AppState, StBody, UserContext, UserDirectories, secrets, util::{atomic_write, atomic_write_json_pretty, backup_timestamp, is_valid_filename, sanitize_filename}};
use std::{collections::{HashMap, hash_map::DefaultHasher}, fs, hash::{Hash, Hasher}, io, path::{Component, Path, PathBuf}, sync::LazyLock, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};

// Express accepts large JSON documents and multipart forms; Axum otherwise caps them at 2 MiB.
pub(super) fn post<H, T>(handler: H) -> MethodRouter<AppState>
where
    H: Handler<T, AppState>,
    T: 'static,
{
    axum::routing::post(handler).layer(DefaultBodyLimit::max(500 * 1024 * 1024))
}

// Shared Express response conventions and filesystem boundary for these routers.
#[derive(Debug)]
pub(super) struct Failure(pub Response);
pub(super) type Reply = Result<Response, Failure>;
pub(super) fn status(code: StatusCode) -> Response {
    if code == StatusCode::NO_CONTENT { return code.into_response(); }
    (code, code.canonical_reason().unwrap_or("")).into_response()
}
impl From<StatusCode> for Failure {
    fn from(code: StatusCode) -> Self { Self(status(code)) }
}
impl From<io::Error> for Failure {
    fn from(_: io::Error) -> Self { StatusCode::INTERNAL_SERVER_ERROR.into() }
}
impl IntoResponse for Failure { fn into_response(self) -> Response { self.0 } }
pub(super) fn text_error(code: StatusCode, msg: impl Into<String>) -> Failure { Failure((code, Html(msg.into())).into_response()) }
pub(super) fn json_error(code: StatusCode, msg: impl Into<String>) -> Failure { Failure((code, Json(json!({"error":msg.into()}))).into_response()) }
pub(super) fn field<'a>(b: &'a Value, key: &str) -> &'a str { b[key].as_str().unwrap_or("") }
pub(super) fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a.iter().map(|v| if v.is_null() { String::new() } else { js_string(Some(v)) }).collect::<Vec<_>>().join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
        Some(v) => v.to_string(),
    }
}
pub(super) fn truth(v: &Value) -> bool { match v { Value::Null => false, Value::Bool(b) => *b, Value::Number(n) => n.as_f64() != Some(0.), Value::String(s) => !s.is_empty(), _ => true } }
pub(super) fn read_json(path: &Path) -> Option<Value> { serde_json::from_slice(&fs::read(path).ok()?).ok() }
pub(super) fn ms(time: SystemTime) -> f64 {
    let t = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    t.as_secs() as f64 * 1000.0 + f64::from(t.subsec_nanos()) / 1e6
}
pub(super) fn confined(root: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else { return false };
    let mut p = root.to_owned();
    for c in rel.components() {
        let Component::Normal(name) = c else { return false };
        p.push(name);
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => return false,
            Err(e) if e.kind() != io::ErrorKind::NotFound => return false,
            _ => (),
        }
    }
    true
}
pub(super) async fn worker(f: impl FnOnce() -> Reply + Send + 'static) -> Reply {
    tokio::task::spawn_blocking(f).await.map_err(|_| Failure::from(StatusCode::INTERNAL_SERVER_ERROR))?
}
fn regular_files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for e in fs::read_dir(dir)? { let e = e?; if e.file_type()?.is_file() { paths.push(e.path()); } }
    paths.sort();
    Ok(paths)
}
fn stem(p: &Path) -> &str { p.file_stem().and_then(|s| s.to_str()).unwrap_or("") }
fn ext(p: &Path) -> &str { p.extension().and_then(|s| s.to_str()).unwrap_or("") }
static SETTINGS_CACHE: LazyLock<Mutex<HashMap<PathBuf, (u64, Bytes)>>> = LazyLock::new(Default::default);

fn hash_file_meta(h: &mut DefaultHasher, path: &Path) -> io::Result<()> {
    let m = fs::metadata(path)?;
    m.len().hash(h);
    if let Ok(t) = m.modified().and_then(|t| t.duration_since(UNIX_EPOCH).map_err(|_| io::Error::other("time"))) {
        t.as_secs().hash(h);
        t.subsec_nanos().hash(h);
    }
    Ok(())
}

fn hash_dir_meta(h: &mut DefaultHasher, dir: &Path) -> io::Result<Vec<PathBuf>> {
    let files = regular_files(dir)?;
    files.len().hash(h);
    for p in &files {
        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
            name.hash(h);
        }
        let _ = hash_file_meta(h, p);
    }
    Ok(files)
}

fn settings(s: &AppState, d: &UserDirectories) -> Reply {
    let c = &s.config;
    let settings_file = d.root.join("settings.json");
    for path in [&settings_file, &d.worlds, &d.koboldai_settings, &d.novelai_settings, &d.openai_settings, &d.textgen_settings, &d.themes, &d.moving_ui, &d.quickreplies, &d.instruct, &d.context, &d.sysprompt, &d.reasoning] {
        if !confined(&d.root, path) { return Err(StatusCode::FORBIDDEN.into()); }
    }
    let ext_en = c.get_bool("extensions.enabled", true);
    let ext_upd = c.get_bool("extensions.autoUpdate", false);
    let acc_en = c.enable_user_accounts();
    let rc_en = c.get_bool("performance.requestCompression.enabled", false);
    let rc_min = c.get_bytes("performance.requestCompression.minPayloadSize", 262144);
    let rc_max = c.get_bytes("performance.requestCompression.maxPayloadSize", 8388608);
    let rc_to = c.get_i64("performance.requestCompression.timeout", 3000);

    let mut hasher = DefaultHasher::new();
    (ext_en, ext_upd, acc_en, rc_en, rc_min, rc_max, rc_to).hash(&mut hasher);
    hash_file_meta(&mut hasher, &settings_file)?;
    let mut worlds = hash_dir_meta(&mut hasher, &d.worlds)?;
    let raw_dirs = [
        (hash_dir_meta(&mut hasher, &d.koboldai_settings)?, "koboldai_settings", "koboldai_setting_names"),
        (hash_dir_meta(&mut hasher, &d.novelai_settings)?, "novelai_settings", "novelai_setting_names"),
        (hash_dir_meta(&mut hasher, &d.openai_settings)?, "openai_settings", "openai_setting_names"),
        (hash_dir_meta(&mut hasher, &d.textgen_settings)?, "textgenerationwebui_presets", "textgenerationwebui_preset_names"),
    ];
    let json_dirs = [
        (hash_dir_meta(&mut hasher, &d.themes)?, "themes"),
        (hash_dir_meta(&mut hasher, &d.moving_ui)?, "movingUIPresets"),
        (hash_dir_meta(&mut hasher, &d.quickreplies)?, "quickReplyPresets"),
        (hash_dir_meta(&mut hasher, &d.instruct)?, "instruct"),
        (hash_dir_meta(&mut hasher, &d.context)?, "context"),
        (hash_dir_meta(&mut hasher, &d.sysprompt)?, "sysprompt"),
        (hash_dir_meta(&mut hasher, &d.reasoning)?, "reasoning"),
    ];
    let fp = hasher.finish();
    if let Some((cached_fp, payload)) = SETTINGS_CACHE.lock().get(&d.root) && *cached_fp == fp {
        return Ok((StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], payload.clone()).into_response());
    }

    worlds.sort_by_cached_key(|p| stem(p).to_lowercase());
    let mut out = json!({"settings":fs::read_to_string(&settings_file)?,
        "world_names":worlds.iter().filter(|p|ext(p).eq_ignore_ascii_case("json")).map(|p|stem(p)).collect::<Vec<_>>(),
        "enable_extensions":ext_en,"enable_extensions_auto_update":ext_upd,
        "enable_accounts":acc_en,"request_compression":{
            "enabled":rc_en,"minPayloadSize":rc_min,
            "maxPayloadSize":rc_max,"timeout":rc_to}});
    for (mut files, key, names) in raw_dirs {
        files.sort_by_cached_key(|p| stem(p).to_lowercase());
        let parsed: Vec<(String, String)> = files.into_par_iter()
            .filter(|p| ext(p) == "json")
            .filter_map(|p| {
                let v = fs::read_to_string(&p).ok()?;
                serde_json::from_str::<Value>(&v).ok()?;
                Some((v, stem(&p).to_owned()))
            })
            .collect();
        let (raw, ids): (Vec<_>, Vec<_>) = parsed.into_iter().unzip();
        out[key] = json!(raw);
        out[names] = json!(ids);
    }
    for (files, key) in json_dirs {
        let vals: Vec<Value> = files.into_par_iter()
            .filter(|p| ext(p) == "json")
            .filter_map(|p| read_json(&p))
            .collect();
        out[key] = Value::Array(vals);
    }
    let bytes = Bytes::from(serde_json::to_vec(&out).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?);
    SETTINGS_CACHE.lock().insert(d.root.clone(), (fp, bytes.clone()));
    Ok((StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], bytes).into_response())
}
fn change_time(m: &fs::Metadata) -> f64 {
    #[cfg(unix)] { use std::os::unix::fs::MetadataExt; m.ctime() as f64*1000. + m.ctime_nsec() as f64/1e6 }
    #[cfg(not(unix))] { ms(m.created().or_else(|_|m.modified()).unwrap_or(UNIX_EPOCH)) }
}
fn snapshots(d: &UserDirectories, handle: &str) -> io::Result<Vec<(PathBuf,fs::Metadata)>> {
    let prefix = format!("settings_{handle}_");
    regular_files(&d.backups)?.into_iter().filter(|p|p.file_name().unwrap_or_default().to_string_lossy().starts_with(&prefix)).map(|p|Ok((p.clone(),p.metadata()?))).collect()
}
fn snapshot(s: &AppState, d: &UserDirectories, h: &str, dedup: bool) -> io::Result<()> {
    let src=d.root.join("settings.json");
    if !src.is_file() { return Ok(()) }
    if !confined(&d.root, &src) || !confined(&d.root, &d.backups) { return Err(io::Error::other("Invalid settings backup path")); }
    let data=fs::read(src)?;
    if dedup { if let Some((p,_))=snapshots(d,h)?.into_iter().max_by(|a,b|change_time(&a.1).total_cmp(&change_time(&b.1))) { if fs::read(p)?==data {return Ok(())} } }
    atomic_write(&d.backups.join(format!("settings_{h}_{}.json",backup_timestamp())),&data)?;
    let prefix = format!("settings_{h}");
    let mut files = regular_files(&d.backups)?;
    files.retain(|p| p.file_name().unwrap_or_default().to_string_lossy().starts_with(&prefix));
    files.sort_by_cached_key(|p| p.metadata().and_then(|m| m.modified()).ok());
    let quota = s.config.get_i64("backups.common.numberOfBackups", 50).max(0) as usize;
    let n = files.len().saturating_sub(quota);
    for p in files.into_iter().take(n) { fs::remove_file(p)?; }
    Ok(())
}
pub fn init_settings(state: &AppState) {
    for (h,d) in state.users.list_all_directories() {
        if let Err(e)=snapshot(state,&d,&h,true) { tracing::warn!("Settings backup failed: {e}"); }
        if let Err(e)=secrets::migrate_flat_secrets(&d) { tracing::warn!("Secret migration failed: {e}"); }
    }
}
static AUTOSAVE: LazyLock<Mutex<HashMap<PathBuf,(Instant,bool)>>> = LazyLock::new(Default::default);
fn autosave(s: AppState,u: UserContext) -> io::Result<()> {
    const PERIOD: Duration=Duration::from_secs(600);
    let mut timers=AUTOSAVE.lock(); let now=Instant::now();
    let entry=timers.entry(u.directories.root.clone()).or_insert((now,false));
    if entry.1 { return Ok(()) }
    if entry.0<=now { entry.0=now+PERIOD; drop(timers); return snapshot(&s,&u.directories,&u.profile.handle,true) }
    let deadline=entry.0; entry.1=true;
    tokio::spawn(async move {
        tokio::time::sleep_until(deadline.into()).await;
        AUTOSAVE.lock().insert(u.directories.root.clone(),(Instant::now()+PERIOD,false));
        if let Err(e)=snapshot(&s,&u.directories,&u.profile.handle,true) { tracing::warn!("Settings backup failed: {e}"); }
    });
    Ok(())
}
pub fn settings_router() -> Router<AppState> {
    Router::new().route("/get",post(|State(s):State<AppState>,Extension(u):Extension<UserContext>|async move {worker(move||settings(&s,&u.directories)).await}))
        .route("/save",post(|State(s):State<AppState>,Extension(u):Extension<UserContext>,StBody(b):StBody|async move {
            let result=atomic_write_json_pretty(&u.directories.root.join("settings.json"),&b).and_then(|_|autosave(s,u));
            Json(match result {Ok(())=>json!({"result":"ok"}),Err(e)=>json!({"errno":e.raw_os_error()})})
        }))
        .route("/get-snapshots",post(|Extension(u):Extension<UserContext>|async move {
            let rows=snapshots(&u.directories,&u.profile.handle)?.into_iter().map(|(p,m)|json!({"date":change_time(&m),"name":p.file_name().unwrap_or_default().to_string_lossy(),"size":m.len()})).collect::<Vec<_>>();
            Ok::<_,Failure>(Json(rows))
        }))
        .route("/make-snapshot",post(|State(s):State<AppState>,Extension(u):Extension<UserContext>|async move {snapshot(&s,&u.directories,&u.profile.handle,false)?; Ok::<_,Failure>(StatusCode::NO_CONTENT)}))
        .route("/load-snapshot",post(snapshot_file::<false>)).route("/restore-snapshot",post(snapshot_file::<true>))
}
async fn snapshot_file<const RESTORE:bool>(Extension(u):Extension<UserContext>,StBody(b):StBody)->Reply {
    let name=field(&b,"name"); let d=&u.directories;
    if !is_valid_filename(name) {return Err(StatusCode::BAD_REQUEST.into())}
    if !name.starts_with(&format!("settings_{}_",u.profile.handle)) {return Err(json_error(StatusCode::BAD_REQUEST,"Invalid snapshot name"))}
    let path=d.backups.join(name); if !confined(&d.root,&path)||!path.is_file(){return Err(StatusCode::NOT_FOUND.into())}
    if RESTORE {atomic_write(&d.root.join("settings.json"),&fs::read(path)?)?; Ok(StatusCode::NO_CONTENT.into_response())} else {Ok(Html(fs::read_to_string(path)?).into_response())}
}
pub fn secrets_router() -> Router<AppState> {
    let mut router=Router::new();
    for op in ["write","read","view","find","delete","rotate","rename","settings"] {
        router = router.route(&format!("/{op}"), post(move |State(s): State<AppState>, Extension(u): Extension<UserContext>, StBody(b): StBody| async move {
            worker(move || secret_op(op, s.config.allow_keys_exposure(), &u.directories, &b)).await
        }));
    }
    router
}
fn secret_op(op: &str, allow: bool, d: &UserDirectories, b: &Value) -> Reply {
    if !confined(&d.root, &d.root.join("secrets.json")) { return Err(StatusCode::FORBIDDEN.into()); }
    let key = field(b, "key");
    let id = field(b, "id");
    let label = field(b, "label");
    let bad=|msg|text_error(StatusCode::BAD_REQUEST,msg);
    match op {
        "read" => {
            let mut state = secrets::read_all_secrets_state(d, allow);
            for entries in state.values_mut() {
                if entries.as_ref().is_some_and(Vec::is_empty) { *entries = None; }
            }
            return Ok(Json(state).into_response());
        }
        "settings"=>return Ok(Json(json!({"allowKeysExposure":allow})).into_response()),
        "view"=>{if !allow{return Err(StatusCode::FORBIDDEN.into())}return Ok(Json(secrets::read_all_active_flat(d)).into_response())},
        "write"=>{let v=b["value"].as_str().filter(|_|!key.is_empty()).ok_or_else(||bad("Invalid key or value"))?;
            return Ok(Json(json!({"id":secrets::write_secret(d,key,v,Some(label))?})).into_response())},
        "find"=>{if key.is_empty(){return Err(bad("Key is required"))} if !secrets::is_key_exposable(key,allow){return Err(StatusCode::FORBIDDEN.into())}
            if !secrets::ALL_SECRET_KEYS.contains(&key) || !secrets::has_key_entries(d,key){return Err(StatusCode::NOT_FOUND.into())}return Ok(Json(json!({"value":secrets::read_secret_by_id(d,key,Some(id)).unwrap_or_default()})).into_response())},
        "rename" if key.is_empty()||id.is_empty()||label.is_empty()=>return Err(bad("Key, ID, and label are required")),
        _ if key.is_empty() || (op=="rotate" && id.is_empty())=>return Err(bad("Key and ID are required")),
        "rename"=>secrets::rename_secret(d,key,id,label)?,"rotate"=>secrets::rotate_secret(d,key,id)?,
        "delete"=>secrets::delete_secret(d,key,Some(id))?, _=>unreachable!(),
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}
pub fn presets_router() -> Router<AppState> {
    let mut r=Router::new();
    for op in ["save","delete","restore"] {r=r.route(&format!("/{op}"),post(move|State(s):State<AppState>,Extension(u):Extension<UserContext>,StBody(b):StBody|async move {
        let api=field(&b,"apiId"); let name=sanitize_filename(field(&b,"name")); let d=u.directories.preset_dir(api);
        if op=="restore" {return Ok(Json(super::management::default_preset(&s,api,&name)).into_response())}
        let dir=d.filter(|_|!name.is_empty()).ok_or(StatusCode::BAD_REQUEST)?;
        let p=dir.join(format!("{name}.json"));
        if !confined(&u.directories.root,&p) {return Err(StatusCode::FORBIDDEN.into())}
        if op=="save" { if !truth(&b["preset"]){return Err(Failure::from(StatusCode::BAD_REQUEST))} atomic_write_json_pretty(&p,&b["preset"])?; Ok(Json(json!({"name":name})).into_response()) }
        else {if !p.exists(){return Err(StatusCode::NOT_FOUND.into())} fs::remove_file(p)?; Ok(status(StatusCode::OK))}
    }));} r
}
fn named_router(dir:fn(&UserDirectories)->&Path, delete:Option<bool>) -> Router<AppState> {
    let path = move |u: &UserContext, b: &Value| {
        let n = field(b, "name");
        if n.is_empty() { return Err(StatusCode::BAD_REQUEST); }
        let p = dir(&u.directories).join(sanitize_filename(&format!("{n}.json")));
        confined(&u.directories.root, &p).then_some(p).ok_or(StatusCode::FORBIDDEN)
    };
    let mut r=Router::new().route("/save",post(move|Extension(u):Extension<UserContext>,StBody(b):StBody|async move {atomic_write_json_pretty(&path(&u,&b)?,&b)?; Ok::<_,Failure>(status(StatusCode::OK))}));
    if let Some(required)=delete {r=r.route("/delete",post(move|Extension(u):Extension<UserContext>,StBody(b):StBody|async move {
        let p=path(&u,&b)?; if p.exists(){fs::remove_file(p)?} else if required{return Err(Failure::from(StatusCode::NOT_FOUND))} Ok(status(StatusCode::OK))
    }));} r
}
pub fn themes_router() -> Router<AppState> {named_router(|d|&d.themes,Some(true))}
pub fn quick_replies_router() -> Router<AppState> {named_router(|d|&d.quickreplies,Some(false))}
pub fn moving_ui_router() -> Router<AppState> {named_router(|d|&d.moving_ui,None)}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn secret_reads_obey_exposure_switch() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let d = UserDirectories::for_handle(&root, "alice");
        let data = json!({"key":"api_key_openai", "value":"not-a-real-credential"});
        assert_eq!(secret_op("write", false, &d, &data).unwrap().status(), StatusCode::OK);
        assert_eq!(secret_op("view", false, &d, &data).unwrap_err().0.status(), StatusCode::FORBIDDEN);
        assert_eq!(secret_op("find", false, &d, &data).unwrap_err().0.status(), StatusCode::FORBIDDEN);
        let state = secret_op("read", false, &d, &data).unwrap();
        let bytes = axum::body::to_bytes(state.into_body(), 65536).await.unwrap();
        let values: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(values["api_key_openai"][0]["value"], "*******ial");
        assert!(values["api_key_horde"].is_null());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn snapshot_prefix_does_not_authorize_traversal() {
        let root = std::env::temp_dir();
        assert!(!confined(&root, &root.join("settings_alice_1/../secret")));
        assert!(confined(&root, &root.join("settings_alice_1.json")));
    }

    #[test]
    fn truthiness_and_string_coercion_preserve_js_wire_types() {
        assert!(truth(&json!([])) && truth(&json!({})));
        assert!(!truth(&json!(0)) && !truth(&Value::Null));
        assert_eq!(js_string(None), "undefined");
        assert_eq!(js_string(Some(&json!(["a", null, [2,3], {}]))), "a,,2,3,[object Object]");
    }
}
