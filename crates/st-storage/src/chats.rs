use std::{fs, io::{self, BufRead, BufReader}, path::{Path, PathBuf}, sync::LazyLock, time::{Duration, Instant}};

use axum::{Extension, Json, Router, extract::{Request, State}, http::StatusCode, response::{IntoResponse, Response}, routing::post};
use dashmap::DashMap;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use st_core::{AppState, UploadedFile, UserContext, UserDirectories, state::extract_form_or_json, util::{atomic_write, backup_timestamp, format_bytes_size, humanized_date_time, is_path_under_parent, is_valid_filename, sanitize_filename}};
use crate::groups_worldinfo::{basename, confined, ext, files, iso, js_string, millis, read_doc, stem, truthy};

pub fn router() -> Router<AppState> {
    let mut r = Router::new();
    for route in ["/save","/get","/rename","/delete","/export","/import","/group/import","/group/get","/group/info","/group/delete","/group/save","/search","/recent"] {
        r = r.route(route, post(move |State(state): State<AppState>, Extension(user): Extension<UserContext>, req: Request| async move {
            let (body, upload) = extract_form_or_json(req).await?;
            tokio::task::spawn_blocking(move || handle(route, &state, &user, &body, upload).unwrap_or_else(|code| (code, code.canonical_reason().unwrap_or("")).into_response())).await.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
        }));
    }
    r
}

fn prop(b: &Value, k: &str) -> String { b.get(k).map(js_string).unwrap_or_else(|| "undefined".into()) }
fn jsonl_dir(d: &UserDirectories, card: &str) -> Result<PathBuf, StatusCode> {
    let path = d.chats.join(card);
    if is_path_under_parent(&d.chats,&path) && confined(&d.root,&path) && (card.is_empty() || card == sanitize_filename(card)) { Ok(path) } else { Err(StatusCode::BAD_REQUEST) }
}
fn jsonl_path(dir: &Path, id: &str) -> PathBuf { dir.join(sanitize_filename(&format!("{id}.jsonl"))) }
fn lines(path: &Path) -> io::Result<impl Iterator<Item=io::Result<String>>> { Ok(BufReader::new(fs::File::open(path)?).lines()) }
fn records(path: &Path) -> Vec<Value> {
    lines(path).into_iter().flatten().map_while(Result::ok).filter_map(|s|serde_json::from_str(&s).ok()).filter(truthy).collect()
}
fn serialize(records: &[Value]) -> String {
    let mut buf = Vec::new();
    for (i, record) in records.iter().enumerate() {
        if i != 0 { buf.push(b'\n'); }
        serde_json::to_writer(&mut buf, record).expect("JSON Value is serializable");
    }
    String::from_utf8(buf).expect("JSON is UTF-8")
}

pub fn get_chat_info(path: &Path, additional: Option<Map<String, Value>>, query_fragments: Option<&[String]>) -> Value {
    chat_info(path, additional, query_fragments, false)
}

pub(crate) fn chat_info(path: &Path, additional: Option<Map<String, Value>>, query: Option<&[String]>, metadata: bool) -> Value {
    let miss = || json!({"match":false});
    let Ok(stat) = path.metadata() else { return miss() };
    let mtime = stat.modified().map(millis).unwrap_or_default();
    let mut info = json!({"match":false,"file_id":stem(path),"file_name":basename(path),"file_size":format_bytes_size(stat.len()),
        "chat_items":0,"mes":"[The chat is empty]","last_mes":mtime});
    if let Some(extra) = additional { info.as_object_mut().unwrap().extend(extra); }
    if stat.len() == 0 {return info;}
    let Ok(reader) = lines(path) else {return miss()};
    let fragments = query.unwrap_or_default(); let mut hits = vec![false; fragments.len()];
    let mut matched = query.is_none(); let mut count = 0usize; let mut last = String::new();
    for line in reader {
        let Ok(line) = line else {return miss()};
        if count == 0 && metadata {
            if let Ok(v) = serde_json::from_str::<Value>(&line) && (v["chat_metadata"].is_object() || v["chat_metadata"].is_array()) { info["chat_metadata"] = v["chat_metadata"].clone(); }
        } else if count > 0 && !matched && let Ok(v) = serde_json::from_str::<Value>(&line) && truthy(&v) {
            let text = if truthy(&v["mes"]) { js_string(&v["mes"]).to_lowercase() } else { String::new() };
            for (hit,q) in hits.iter_mut().zip(fragments) { *hit |= text.contains(q); }
            matched = hits.iter().all(|b|*b);
        }
        last = line; count += 1;
    }
    if !last.is_empty() {
        let v = serde_json::from_str::<Value>(&last).unwrap_or_default();
        let valid = ["name","character_name","chat_metadata"].iter().any(|k|truthy(&v[*k]));
        info["match"] = json!(matched); info["chat_items"] = json!(count.saturating_sub(if valid {1} else {2}));
        info["mes"] = if valid && truthy(&v["mes"]) { v["mes"].clone() } else { json!("[The message is empty]") };
        if valid { info["last_mes"] = if truthy(&v["send_date"]) {v["send_date"].clone()} else {json!(iso(mtime.round() as i64))}; }
    }
    info
}

struct Backup { dir: PathBuf, prefix: String, data: String, per_key: usize, total: i64 }
impl Backup {
    fn write(self) -> io::Result<()> {
        atomic_write(&self.dir.join(format!("{}{}.jsonl", self.prefix, backup_timestamp())), self.data.as_bytes())?;
        let prune = |prefix: &str, max: usize| -> io::Result<()> {
            let mut list: Vec<_> = files(&self.dir)?.into_iter().filter(|p| basename(p).starts_with(prefix))
                .filter_map(|p| Some((p.metadata().ok()?.modified().ok()?,p))).collect();
            list.sort_by_key(|(t,_)|*t);
            let n = list.len().saturating_sub(max); for (_,p) in list.into_iter().take(n) { fs::remove_file(p)?; } Ok(())
        };
        prune(&self.prefix,self.per_key)?;
        if self.total >= 0 {prune("chat_", self.total as usize)?;} Ok(())
    }
    fn run(self) { if let Err(e) = self.write() {tracing::warn!(%e,"chat backup failed");} }
}

struct Throttle { last: Instant, pending: Option<Backup>, scheduled: bool }
type BackupKey = (PathBuf, String);
static BACKUPS: LazyLock<DashMap<BackupKey, Mutex<Throttle>>> = LazyLock::new(DashMap::new);
fn backup(state: &AppState, d: &UserDirectories, name: &str, data: String) {
    if !state.config.get_bool("backups.chat.enabled",true) || !confined(&d.root,&d.backups) {return;}
    let mut key: String = sanitize_filename(name).encode_utf16().map(|u| u8::try_from(u).ok().filter(u8::is_ascii_alphanumeric).map_or('_',|c|c.to_ascii_lowercase() as char)).collect();
    if name.bytes().any(|b| !(32..=126).contains(&b)) {key.push('_'); key.push_str(&hex::encode(Sha256::digest(name.as_bytes()))[..8]);}
    let job = Backup { dir:d.backups.clone(),prefix:format!("chat_{key}_"),data, per_key:state.config.get_i64("backups.common.numberOfBackups",50).max(0) as usize, total:state.config.get_i64("backups.chat.maxTotalBackups",-1) };
    let wait = Duration::from_millis(state.config.get_i64("backups.chat.throttleInterval",10000).max(0) as u64);
    let key: BackupKey = (d.root.clone(), name.to_owned());
    let slot = BACKUPS.entry(key.clone()).or_insert_with(||Mutex::new(Throttle {last:Instant::now().checked_sub(wait).unwrap_or_else(Instant::now),pending:None,scheduled:false}));
    let mut slot = slot.lock();
    if !slot.scheduled && slot.last.elapsed() >= wait { slot.last = Instant::now(); slot.pending = None; job.run(); return; }
    slot.pending = Some(job);
    if !slot.scheduled {
        slot.scheduled = true;
        let delay = wait.saturating_sub(slot.last.elapsed());
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = tokio::task::spawn_blocking(move || {
                if let Some(entry) = BACKUPS.get(&key) { let mut s = entry.lock(); s.scheduled = false; if let Some(job) = s.pending.take() {s.last = Instant::now();job.run();} }
            }).await;
        });
    }
}

pub fn flush_chat_backups() {
    for entry in BACKUPS.iter() { let mut s = entry.lock(); if let Some(job) = s.pending.take() {s.last = Instant::now();job.run();} }
}

fn intact(path: &Path, slug: &Value) -> io::Result<bool> {
    let f = match fs::File::open(path) { Ok(f) => f, Err(e) if e.kind()==io::ErrorKind::NotFound => return Ok(true), Err(e) => return Err(e) };
    if f.metadata()?.len()==0 {return Ok(true);}
    let mut line = Vec::new(); BufReader::new(f).read_until(b'\n', &mut line)?;
    let header = serde_json::from_slice::<Value>(line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line)).unwrap_or_default();
    let old = &header["chat_metadata"]["integrity"];
    Ok(header.is_object() && (!truthy(old) || (!old.is_array() && !old.is_object() && (old == slug || old.is_number() && old.as_f64() == slug.as_f64()))))
}

const BAD: StatusCode = StatusCode::BAD_REQUEST;
const SERVER: StatusCode = StatusCode::INTERNAL_SERVER_ERROR;
fn send(v: Value) -> Response { Json(v).into_response() }
fn error(status: StatusCode, v: Value) -> Response { (status,Json(v)).into_response() }
fn save(state: &AppState, d: &UserDirectories, path: &Path, name: &str, b: &Value) -> Response {
    let Some(chat) = b["chat"].as_array() else {return error(BAD,json!({"error":"The request's body.chat is not an array."}));};
    use std::hash::{DefaultHasher, Hash, Hasher};
    static LOCKS: [Mutex<()>; 64] = [const {Mutex::new(())};64];
    let mut h = DefaultHasher::new(); path.hash(&mut h); let _guard = LOCKS[h.finish() as usize % 64].lock();
    let io_error = ||error(SERVER,json!({"error":"An error has occurred, see the console logs for more information."}));
    if state.config.get_bool("backups.chat.checkIntegrity",true) && !truthy(&b["force"]) && let Some(slug) = chat.first().and_then(|v|v.pointer("/chat_metadata/integrity")).filter(|v|truthy(v)) {
        match intact(path,slug) {Ok(true)=>{},Ok(false)=>return error(BAD,json!({"error":"integrity"})),Err(_)=>return io_error()}
    }
    let data = serialize(chat);
    if atomic_write(path,data.as_bytes()).is_err() {return io_error();}
    backup(state,d,name,data); send(json!({"ok":true}))
}

fn handle(route: &str, state: &AppState, user: &UserContext, b: &Value, upload: Option<UploadedFile>) -> Result<Response,StatusCode> {
    let d = &user.directories;
    let avatar = prop(b,"avatar_url");
    if !route.starts_with("/group/") && route != "/recent" && !is_valid_filename(&avatar) {return Err(BAD);}
    let card = avatar.replacen(".png","",1);
    let fail = || send(json!({"error":true})); let ok = || send(json!({"ok":true}));
    if (route.starts_with("/group/") || truthy(&b["is_group"])) && !confined(&d.root,&d.group_chats) {return Err(BAD);}
    if route == "/group/import" { let f = upload.ok_or(BAD)?; let id = humanized_date_time(); return Ok(if atomic_write(&jsonl_path(&d.group_chats,&id),&f.bytes).is_ok() {send(json!({"res":id}))} else {fail()}); }
    if route.starts_with("/group/") {
        if !truthy(&b["id"]) {return Err(BAD);}
        let id = js_string(&b["id"]); let path = jsonl_path(&d.group_chats,&id);
        if !confined(&d.root,&path) {return Err(BAD);}
        return Ok(match route {
            "/group/info" => send(get_chat_info(&path,None,None)), "/group/get" => send(json!(records(&path))),
            "/group/save" => save(state,d,&path,&id,b), "/group/delete" => {fs::remove_file(path).map_err(|_|BAD)?;ok()}, _=>return Err(BAD),
        });
    }
    if route == "/recent" {return Ok(send(recent(d,b)));}
    if route == "/search" {return Ok(match search(d,b,&card) {Ok(v)=>send(v),Err(_)=>error(SERVER,json!({"error":"Search failed"}))});}
    let dir = if matches!(route,"/rename"|"/export") && truthy(&b["is_group"]) { d.group_chats.clone() } else {jsonl_dir(d,&card)?};
    let path = jsonl_path(&dir,&prop(b,"file_name"));
    if matches!(route,"/save"|"/get") && !confined(&d.root,&path) {return Err(BAD);}
    Ok(match route {
        "/save" => save(state,d,&path,&card,b),
        "/get" => {if !dir.exists() {let _ = fs::create_dir_all(dir);send(json!({}))} else if !truthy(&b["file_name"]) {send(json!({}))} else {send(json!(records(&path))) }},
        "/delete" => {let mut f = b["chatfile"].as_str().ok_or(SERVER)?.to_owned(); if ext(Path::new(&f)).is_empty() {f.push_str(".jsonl");} fs::remove_file(dir.join(sanitize_filename(&f))).map_err(|_|BAD)?;ok()},
        "/rename" => {
            if !truthy(&b["original_file"]) || !truthy(&b["renamed_file"]) {return Err(BAD);}
            let old = dir.join(sanitize_filename(&prop(b,"original_file"))); let new = dir.join(sanitize_filename(&prop(b,"renamed_file")));
            if !confined(&d.root,&old) || !confined(&d.root,&new) {return Err(BAD);}
            if !old.is_file() || new.exists() {error(BAD,json!({"error":true}))} else if fs::rename(old,&new).is_err() {error(SERVER,json!({"error":true}))} else {send(json!({"ok":true,"sanitizedFileName":stem(&new)}))}
        },
        "/export" => {
            if !truthy(&b["file"]) || !truthy(&b["avatar_url"]) && b["is_group"] == false {return Err(BAD);}
            let path = dir.join(sanitize_filename(&prop(b,"file")));
            if !confined(&d.root,&path) {return Err(BAD);}
            let err = |status: StatusCode, verb: &str|error(status,json!({"message":format!("Could not {verb} JSONL file to export. Source chat file: {}.",path.display())}));
            if !path.exists() {return Ok(err(StatusCode::NOT_FOUND,"find"));}
            let raw = if b["format"] == "jsonl" {match fs::read(&path) {Ok(buf)=>String::from_utf8_lossy(&buf).into_owned(),Err(_)=>return Ok(err(SERVER,"read"))}} else {
                let mut out = String::new();
                for line in lines(&path).map_err(|_|BAD)? {let m: Value = serde_json::from_str(&line.map_err(|_|BAD)?).map_err(|_|BAD)?;
                    if truthy(&m["is_system"]) || !truthy(&m["mes"]) {continue;}
                    let text = m["extra"]["display_text"].as_str().filter(|s|!s.is_empty()).or_else(||m["mes"].as_str()).ok_or(BAD)?;
                    out.push_str(&format!("{}: {}\n\n",prop(&m,"name"),text.replace("\r\n","\n")));
                } out
            }; send(json!({"message":format!("Chat saved to {}",prop(b,"exportfilename")),"result":raw}))
        },
        "/import" => {
            let f = upload.ok_or(BAD)?; if b["avatar_url"].as_str().is_none() {return Err(BAD);}
            let sanitized = |key: &str, default: &str| {let s = sanitize_filename(b[key].as_str().unwrap_or(""));if s.is_empty() {default.to_owned()} else {s}};
            let name = sanitized("character_name","Character"); let user = sanitized("user_name","User");
            let raw = String::from_utf8_lossy(&f.bytes); let chats = match b["file_type"].as_str() {
                Some("jsonl") => flatten_chub(&raw).map(|s|vec![s]),
                Some("json") => serde_json::from_str(&raw).ok().and_then(|v|convert_chat(&v,&user,&name)), _=>None,
            };
            let Some(chats) = chats else {return Ok(fail())}; let mut names: Vec<String> = Vec::new();
            for data in chats { let mut file = format!("{name} - {} imported.jsonl", humanized_date_time());
                while names.contains(&file) || dir.join(&file).exists() {
                    std::thread::sleep(Duration::from_millis(1));
                    file = format!("{name} - {} imported.jsonl", humanized_date_time());
                }
                if atomic_write(&dir.join(&file),data.as_bytes()).is_err() {return Ok(fail());} names.push(file);
            } send(json!({"res":true,"fileNames":names}))
        }, _=>return Err(BAD),
    })
}

fn header() -> Value {json!({"chat_metadata":{},"user_name":"unused","character_name":"unused"})}
fn message(user: bool, name: &str, mes: Option<&Value>) -> Value {
    let mut v = json!({"name":name,"is_user":user,"send_date":iso(chrono::Utc::now().timestamp_millis()),"extra":{}});
    if let Some(s) = mes {v["mes"] = s.clone();} v
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bom_integrity_and_corrupt_tail() {
        let path = std::env::temp_dir().join(format!("{}.jsonl", uuid::Uuid::new_v4()));
        let header = json!({"chat_metadata":{"integrity":"old"}});
        fs::write(&path, format!("\u{feff}{header}\r\n{{\"name\":\"A\",\"mes\":\"alpha\"}}\r\n{{\"name\":\"B\",\"mes\":\"beta\"}}\r\n{{")).unwrap();
        assert!(intact(&path, &json!("old")).unwrap());
        assert!(!intact(&path, &json!("new")).unwrap());
        let info = get_chat_info(&path, None, Some(&["alpha".into(), "beta".into()]));
        assert_eq!(info["match"], true);
        assert_eq!(info["chat_items"], 2);
        assert_eq!(info["mes"], "[The message is empty]");
        fs::write(&path, "[]").unwrap();
        assert!(!intact(&path, &json!("old")).unwrap());
        fs::remove_file(path).unwrap();
    }
}

fn convert_chat(v: &Value, user: &str, name: &str) -> Option<Vec<String>> {
    let mut chat = vec![header()];
    let make = |u: bool, mes: Option<&Value>|message(u,if u {user} else {name},mes);
    if let Some(s) = v.get("savedsettings") {
        let user = prop(s,"chatname"); let names = prop(s,"chatopponent"); let name = names.split("||$||").next()?;
        for m in v.get("prompt").filter(|p|truthy(p)).into_iter().chain(v["actions"].as_array()?) {
            let s = m.as_str()?; let u = s.contains("{{[INPUT]}}");
            chat.push(message(u,if u {&user} else {name},Some(&json!(s.replace("{{[INPUT]}}", "").replace("{{[OUTPUT]}}", "").trim()))));
        }
    } else if let Some(h) = v.get("histories") {
        let mut out = Vec::new();
        for history in h["histories"].as_array().into_iter().flatten() {let mut one = vec![header()];
            for m in history["msgs"].as_array()? {one.push(make(truthy(&m["src"]["is_human"]),m.get("text")));} out.push(serialize(&one));
        } return Some(out);
    } else if let Some(rows) = v["data_visible"].as_array() {
        for row in rows {for i in 0..2 {if truthy(&row[i]) {chat.push(make(i==0,row.get(i)));}}}
    } else if let Some(rows) = v["messages"].as_array() {
        for m in rows {chat.push(make(truthy(&m["userId"]),m.get("msg")));}
    } else if v["type"] == "risuChat" {
        for m in v["data"]["message"].as_array()? {let u = m["role"]=="user";
            let mut row = message(u,m["name"].as_str().unwrap_or(if u {user} else {name}),Some(&m["data"]));
            if m["data"].is_null() {row["mes"]=json!("");}
            if !m["time"].is_null() {let ms = js_string(&m["time"]).parse::<f64>().ok()?; let date = iso(ms as i64); if date.is_empty() {return None;} row["send_date"]=json!(date);}
            chat.push(row);
        }
    } else {return None;} Some(vec![serialize(&chat)])
}
fn flatten_chub(raw: &str) -> Option<String> {
    let header: Value = serde_json::from_str(raw.split('\n').next()?).ok()?;
    if !["user_name","name","chat_metadata"].iter().any(|k| header.get(*k).is_some()) {return None;}
    Some(raw.split('\n').map(|line| {
        let Ok(mut v) = serde_json::from_str::<Value>(line) else {return line.to_owned()};
        let mut changed = false;
        if truthy(&v["mes"]["message"]) {v["mes"]=v["mes"]["message"].clone();changed=true;}
        if let Some(swipes) = v.get_mut("swipes").and_then(Value::as_array_mut) {for s in swipes {if truthy(&s["message"]) {*s=s["message"].clone();changed=true;}}}
        if changed {v.to_string()} else {line.to_owned()}
    }).collect::<Vec<_>>().join("\n"))
}

fn groups(d: &UserDirectories) -> impl Iterator<Item=Value> {files(&d.groups).unwrap_or_default().into_iter().filter(|p|ext(p)=="json" && confined(&d.root,p)).filter_map(|p|read_doc(&p).ok())}
fn group_files(d: &UserDirectories, g: &Value) -> Vec<PathBuf> {
    g["chats"].as_array().into_iter().flatten().map(js_string).filter(|id|!id.is_empty() && *id == sanitize_filename(id)).map(|id|jsonl_path(&d.group_chats,&id)).filter(|p|p.is_file() && confined(&d.root,p)).collect()
}
fn search(d: &UserDirectories,b:&Value,card:&str) -> Result<Value,StatusCode> {
    let paths = if truthy(&b["group_id"]) {groups(d).find(|g|g["id"]==b["group_id"]).map(|g|group_files(d,&g)).unwrap_or_default()}
    else { if !b["avatar_url"].is_string() {return Err(BAD);} files(&jsonl_dir(d,card)?).unwrap_or_default().into_iter().filter(|p|ext(p)=="jsonl").collect() };
    let q: Vec<String> = b["query"].as_str().unwrap_or("").split_whitespace().map(str::to_lowercase).collect();
    let mut out = Vec::new();
    for p in paths { let v = get_chat_info(&p,None,(!q.is_empty()).then_some(q.as_slice()));
        if v["file_name"].is_null() || v["match"] != true && !q.iter().all(|s|stem(&p).to_lowercase().contains(s)) {continue;}
        let msg = v["mes"].as_str().unwrap_or(""); let units: Vec<_> = msg.encode_utf16().collect();
        let preview = if units.len()>400 {format!("...{}",String::from_utf16_lossy(&units[units.len()-400..]))} else {msg.to_owned()};
        out.push(json!({"file_name":v["file_id"],"file_size":v["file_size"],"message_count":v["chat_items"],"last_mes":v["last_mes"],"preview_message":preview}));
    } Ok(json!(out))
}
fn recent(d:&UserDirectories,b:&Value) -> Value {
    let pinned = b["pinned"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut paths = Vec::new();
    let mut add = |p: PathBuf, extra: Value| {
        if confined(&d.root,&p) && let Ok(time) = p.metadata().and_then(|m|m.modified()) {
            let pin = pinned.iter().any(|v|v["file_name"]==basename(&p) && (v.get("avatar")==extra.get("avatar") || v.get("group")==extra.get("group")));
            paths.push((pin,time,p,extra));
        }
    };
    for p in files(&d.characters).unwrap_or_default().iter().filter(|p|ext(p)=="png") {
        let name = basename(p); let Ok(dir) = jsonl_dir(d,&name.replacen(".png","",1)) else {continue};
        for p in files(&dir).unwrap_or_default().into_iter().filter(|p|ext(p)=="jsonl") {add(p,json!({"avatar":name}));}
    }
    for g in groups(d) {for p in group_files(d,&g) {add(p,json!({"group":g["id"]}));}}
    for p in files(&d.chats).unwrap_or_default().into_iter().filter(|p|ext(p)=="jsonl") {add(p,json!({}));}
    paths.sort_by(|a,b|(b.0,b.1).cmp(&(a.0,a.1)));
    let limit = if b["max"].is_null() {paths.len()} else {
        let raw = prop(b,"max"); let s = raw.trim_start(); let n = s.trim_start_matches(['+','-']).chars().take_while(char::is_ascii_digit).collect::<String>().parse::<i64>();
        match n {Ok(n)=>{let end = (if s.starts_with('-') {-n} else {n}).saturating_add(pinned.len() as i64); if end<0 {paths.len().saturating_sub(end.unsigned_abs() as usize)} else {end as usize}},Err(_)=>0}
    };
    json!(paths.into_iter().take(limit).map(|(_,_,p,extra)|chat_info(&p,extra.as_object().cloned(),None,truthy(&b["metadata"]))).filter(|v|!v["file_name"].is_null()).collect::<Vec<_>>())
}
