use super::{media::{allowed_get, allowed_host, serve_file}, settings_secrets::{Failure, Reply, confined, field, ms, post, read_json, status, text_error, truth, worker}};
use axum::{Extension, Json, Router, body::Body, extract::{FromRequest, Query, Request, State}, http::{HeaderMap, StatusCode as Code, header}, response::{Html, IntoResponse, Response}, routing::get};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use parking_lot::Mutex;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value,json};
use sha2::{Digest,Sha256};
use st_core::{AppState, StBody, UserContext, UserDirectories, util::{atomic_write,atomic_write_json_compact,format_bytes_size,lexical_normalize,mime_from_path,sanitize_filename}};
use std::{collections::{HashMap,HashSet},fs,io::{self,BufRead,BufReader,Cursor,Read},path::{Path,PathBuf},sync::{Arc,LazyLock},time::{Duration,UNIX_EPOCH}};
use tokio::process::Command;
use url::Url;

fn j(v:Value)->Reply {Ok(Json(v).into_response())}
fn basename(p:&Path)->&str {p.file_name().and_then(|s|s.to_str()).unwrap_or("")}
fn stem(p:&Path)->&str {p.file_stem().and_then(|s|s.to_str()).unwrap_or("")}
fn array(v:&Value)->&[Value] {v.as_array().map(Vec::as_slice).unwrap_or_default()}
fn paths(dir:&Path)->io::Result<Vec<PathBuf>> {
    let mut out=Vec::new();for entry in fs::read_dir(dir)? {let e=entry?;let ty=e.file_type()?;if ty.is_file()||ty.is_dir(){out.push(e.path())}}out.sort();Ok(out)
}
fn files(dir:&Path,ext:&str)->Vec<PathBuf> {paths(dir).unwrap_or_default().into_iter().filter(|p|p.is_file()&&(ext.is_empty()||p.extension().and_then(|s|s.to_str())==Some(ext))).collect()}
fn json_lines(path: &Path) -> impl Iterator<Item = Value> {
    fs::File::open(path).into_iter()
        .flat_map(|f| BufReader::new(f).lines().map_while(Result::ok))
        .filter_map(|line| serde_json::from_str(&line).ok())
        .filter(truth)
}
fn chat_info(path:&Path)->io::Result<Value> {
    let f=fs::File::open(path)?;let m=f.metadata()?;let time=ms(m.modified()?);
    let mut info=json!({"match":false,"file_id":stem(path),"file_name":basename(path),"file_size":format_bytes_size(m.len()),"chat_items":0,"mes":"[The chat is empty]","last_mes":time});
    let mut last=String::new();let mut n=0usize;for line in BufReader::new(f).lines(){last=line?;n+=1;}
    if !last.is_empty(){let msg=serde_json::from_str::<Value>(&last).unwrap_or_default();let valid=["name","character_name","chat_metadata"].iter().any(|&k|truth(&msg[k]));
        info["match"]=json!(true);info["chat_items"]=json!(n.saturating_sub(if valid{1}else{2}));info["mes"]=if valid&&truth(&msg["mes"]){msg["mes"].clone()}else{json!("[The message is empty]")};
        if valid{info["last_mes"]=if truth(&msg["send_date"]){msg["send_date"].clone()}else{json!(DateTime::<Utc>::from_timestamp_millis(time.round() as i64).map(|t|t.to_rfc3339_opts(SecondsFormat::Millis,true)))}}}
    Ok(info)
}
pub fn backups_router() -> Router<AppState> {
    Router::new().route("/chat/get",post(|Extension(u):Extension<UserContext>|async move {worker(move||{let mut out=Vec::new();for p in paths(&u.directories.backups)?{let n=basename(&p);if p.is_file()&&n.starts_with("chat_")&&n.ends_with(".jsonl"){match chat_info(&p){Ok(info)=>out.push(info),Err(e) if e.kind()==io::ErrorKind::NotFound=>(),Err(e)=>return Err(e.into())}}}j(json!(out))}).await}))
        .route("/chat/delete",post(backup::<false>)).route("/chat/download",post(backup::<true>))
}
async fn backup<const DOWNLOAD:bool>(Extension(u):Extension<UserContext>,headers:HeaderMap,StBody(b):StBody)->Reply {
    let n=sanitize_filename(field(&b,"name"));if !n.starts_with("chat_"){return Err(Code::BAD_REQUEST.into())}let p=u.directories.backups.join(&n);if !confined(&u.directories.root,&p)||!p.exists(){return Err(Code::NOT_FOUND.into())}
    if !DOWNLOAD {tokio::fs::remove_file(p).await?;return Ok(status(Code::OK))}
    let mut resp=serve_file(&p,&headers,&mime_from_path(&p)).await?;let name=if n.is_ascii(){format!("attachment; filename=\"{n}\"")}else{format!("attachment; filename=\"{}\"; filename*=UTF-8''{}",n.chars().map(|c|if c.is_ascii(){c}else{'?'}).collect::<String>(),urlencoding::encode(&n))};resp.headers_mut().insert(header::CONTENT_DISPOSITION,name.parse().map_err(|_|Code::INTERNAL_SERVER_ERROR)?);Ok(resp)
}

struct MaidToken {token:String, paths:HashMap<String,PathBuf>}
static REPORTS:LazyLock<Mutex<HashMap<PathBuf,MaidToken>>>=LazyLock::new(Default::default);
fn remember(used:&mut HashSet<PathBuf>,root:&Path,v:&Value){if let Some(s)=v.as_str(){if !s.starts_with("http")&&!s.starts_with("data:"){used.insert(lexical_normalize(&root.join(s.trim_start_matches('/'))));}}}
fn remember_urls(used:&mut HashSet<PathBuf>,root:&Path,list:&Value){for a in array(list){remember(used,root,&a["url"])}}
fn remember_meta(used:&mut HashSet<PathBuf>,root:&Path,m:&Value){remember_urls(used,root,&m["attachments"]);for p in array(&m["chat_backgrounds"]){remember(used,root,p)}}
fn maid_report(u:UserContext)->Reply {
    let d=u.directories;let mut used=HashSet::new();let mut group_ids=HashSet::new();let mut loose_chats=Vec::new();let mut loose_groups=Vec::new();let mut scan=Vec::new();
    for p in files(&d.groups,"json"){if let Some(g)=read_json(&p){if let Some(id)=g["chat_id"].as_str(){group_ids.insert(id.to_owned());}group_ids.extend(array(&g["chats"]).iter().filter_map(Value::as_str).map(str::to_owned));remember_meta(&mut used,&d.root,&g["chat_metadata"]);if let Some(old)=g["past_metadata"].as_object(){for m in old.values(){remember_meta(&mut used,&d.root,m)}}}}
    for p in files(&d.group_chats,"jsonl"){if !group_ids.contains(stem(&p)){loose_groups.push(p.clone())}scan.push(p)}
    for folder in paths(&d.chats)?.into_iter().filter(|p|p.is_dir()){let has_card=d.characters.join(format!("{}.png",basename(&folder))).is_file();for p in files(&folder,"jsonl"){if !has_card{loose_chats.push(p.clone())}scan.push(p)}}
    for p in scan{for(i,m)in json_lines(&p).enumerate(){if i==0{remember_meta(&mut used,&d.root,&m["chat_metadata"])}let e=&m["extra"];for v in [&e["image"],&e["video"],&e["file"]["url"]]{remember(&mut used,&d.root,v)}for v in array(&e["image_swipes"]){remember(&mut used,&d.root,v)}for list in [&e["media"],&e["files"]]{remember_urls(&mut used,&d.root,list)}}}
    if let Some(settings)=read_json(&d.root.join("settings.json")){let e=&settings["extension_settings"];remember_urls(&mut used,&d.root,&e["attachments"]);if let Some(by_char)=e["character_attachments"].as_object(){for v in by_char.values(){remember_urls(&mut used,&d.root,v)}}}
    let mut images=files(&d.user_images,"");for p in paths(&d.user_images)?.into_iter().filter(|p|p.is_dir()){images.extend(files(&p,""))}images.retain(|p|!used.contains(&lexical_normalize(p)));
    let thumbs=|dir:&Path,orig:&Path|files(dir,"").into_iter().filter(|p|!orig.join(basename(p)).is_file()).collect::<Vec<_>>();let backups=files(&d.backups,"");let prefix=format!("settings_{}_",u.profile.handle);
    let groups=[("images",images),("files",files(&d.files,"").into_iter().filter(|p|!used.contains(&lexical_normalize(p))).collect()),("chats",loose_chats),("groupChats",loose_groups),
        ("avatarThumbnails",thumbs(&d.thumbnails_avatar,&d.characters)),("backgroundThumbnails",thumbs(&d.thumbnails_bg,&d.backgrounds)),("personaThumbnails",thumbs(&d.thumbnails_persona,&d.avatars)),
        ("chatBackups",backups.iter().filter(|p|basename(p).starts_with("chat_")).cloned().collect()),("settingsBackups",backups.into_iter().filter(|p|basename(p).starts_with(&prefix)).collect())];
    let token=hex::encode(rand::random::<[u8;32]>());let mut report=json!({});let mut issued=HashMap::new();for(k,paths)in groups{let mut rows=Vec::new();for p in paths{if !confined(&d.root,&p){continue}let hash=hex::encode(Sha256::digest(p.to_string_lossy().as_bytes()));let mut row=json!({"name":basename(&p),"hash":hash});if let Ok(m)=p.metadata(){row["size"]=json!(m.len());row["mtime"]=json!(ms(m.modified().unwrap_or(UNIX_EPOCH)))}if matches!(k,"images"|"chats"){row["parent"]=json!(p.parent().map(basename))}issued.insert(hash,p);rows.push(row)}report[k]=Value::Array(rows)}
    REPORTS.lock().insert(d.root,MaidToken{token:token.clone(),paths:issued});j(json!({"report":report,"token":token}))
}
pub fn data_maid_router() -> Router<AppState> {
    Router::new().route("/report",post(|u:Option<Extension<UserContext>>|async move {let Extension(u)=u.ok_or(Code::FORBIDDEN)?;worker(move||maid_report(u)).await}))
        .route("/view",get(|u:Option<Extension<UserContext>>,Query(q):Query<HashMap<String,String>>|async move {
            let Extension(u)=u.ok_or(Code::FORBIDDEN)?;let token=q.get("token").filter(|s|!s.is_empty()).ok_or(Code::BAD_REQUEST)?;let hash=q.get("hash").filter(|s|!s.is_empty()).ok_or(Code::BAD_REQUEST)?;let root=u.directories.root;
            let p={let reports=REPORTS.lock();let entry=reports.get(&root).filter(|r|&r.token==token).ok_or(Code::FORBIDDEN)?;entry.paths.get(hash).cloned().ok_or(Code::NOT_FOUND)?};if !confined(&root,&p){return Err(Code::FORBIDDEN.into())}if !p.is_file(){return Err(Code::NOT_FOUND.into())}let mime=mime_guess::from_path(&p).first_raw().unwrap_or("text/plain");Ok::<_,Failure>(([(header::CONTENT_TYPE,mime)],tokio::fs::read(p).await?).into_response())
        })).route("/delete",post(maid_action::<false>)).route("/finalize",post(maid_action::<true>))
}
async fn maid_action<const FINAL:bool>(u:Option<Extension<UserContext>>,StBody(b):StBody)->Reply {
    let Extension(u)=u.ok_or(Code::FORBIDDEN)?;let token=field(&b,"token");let hashes=array(&b["hashes"]);if token.is_empty()||(!FINAL&&hashes.is_empty()){return Err(Code::BAD_REQUEST.into())}let root=u.directories.root;
    let mut reports=REPORTS.lock();let entry=reports.get(&root).filter(|e|e.token==token).ok_or(Code::FORBIDDEN)?;if FINAL{reports.remove(&root);}else{for hash in hashes.iter().filter_map(Value::as_str){if let Some(p)=entry.paths.get(hash){if confined(&root,p)&&p.is_file(){fs::remove_file(p)?}}}}Ok(Code::NO_CONTENT.into_response())
}

static STATS:LazyLock<Mutex<HashMap<PathBuf,(Value,bool)>>>=LazyLock::new(Default::default);
fn timestamp(v:&Value)->i64 {if let Some(n)=v.as_i64(){return n.max(0)}let Some(s)=v.as_str() else{return 0};if let Ok(n)=s.parse::<i64>(){return n.max(0)}if let Ok(t)=DateTime::parse_from_rfc3339(s){return t.timestamp_millis()}
    if let Ok(t)=NaiveDateTime::parse_from_str(s,"%B %e, %Y %I:%M%P"){return chrono::Local.from_local_datetime(&t).earliest().map_or(0,|t|t.timestamp_millis())}
    let compact=s.replace(' ',"");if let Some((ymd,ms))=compact.split_once('s'){if let Ok(t)=NaiveDateTime::parse_from_str(ymd,"%Y-%m-%d@%Hh%Mm%S"){return t.and_utc().timestamp_millis()+ms.trim_end_matches("ms").parse::<i64>().unwrap_or(0)}}0
}
fn rebuild(d:&UserDirectories)->io::Result<Value> {
    let mut stats=json!({});for p in paths(&d.characters)?.into_iter().filter(|p|basename(p).ends_with(".png")){
        let mut words=[0usize;2];let mut msgs=[0usize;2];let mut swipes=0usize;let mut gen_time=0i64;let mut size=0u64;let mut last=0i64;let mut first=253402300799999i64;let mut seen=HashSet::new();
        let folder=d.chats.join(basename(&p).replacen(".png","",1));if confined(&d.root,&folder)&&folder.is_dir(){for chat in paths(&folder)?{let m=chat.metadata()?;size+=m.len();last=last.max(ms(m.modified()?) as i64);if !m.is_file(){continue}
            for v in json_lines(&chat){let mes=field(&v,"mes");if !mes.is_empty()&&!seen.insert(Sha256::digest(mes.as_bytes())){continue}let user=truth(&v["is_user"]) as usize;let alts=array(&v["swipes"]);swipes+=alts.len().saturating_sub(1);
                for text in Some(mes).into_iter().filter(|s|!s.is_empty()).chain(alts.iter().skip(1).filter_map(Value::as_str)){words[user]+=text.split(|c:char|!c.is_ascii_alphanumeric()&&c!='_').filter(|s|!s.is_empty()).count();msgs[user]+=1;}
                let elapsed=|m:&Value|if truth(&m["gen_finished"])&&truth(&m["gen_started"]){timestamp(&m["gen_finished"]).saturating_sub(timestamp(&m["gen_started"]))}else{0};
                let t=elapsed(&v);gen_time=gen_time.saturating_add(if !truth(&v["swipe_info"]){t.saturating_mul(1+alts.len() as i64)}else{t});for item in array(&v["swipe_info"]).iter().skip(1){gen_time=gen_time.saturating_add(elapsed(item))}if user==1{first=first.min(timestamp(&v["send_date"]))}
            }
        }}stats[basename(&p)]=json!({"total_gen_time":gen_time,"user_word_count":words[1],"non_user_word_count":words[0],"user_msg_count":msgs[1],"non_user_msg_count":msgs[0],"total_swipe_count":swipes,"chat_size":size,"date_last_chat":last,"date_first_chat":first});
    }stats["timestamp"]=json!(Utc::now().timestamp_millis());Ok(stats)
}
pub fn init_stats(state: &AppState){
    for (_,d) in state.users.list_all_directories(){let path=d.root.join("stats.json");if let Some(v)=read_json(&path){STATS.lock().insert(d.root,(v,false));}else{match rebuild(&d){Ok(v)=>{STATS.lock().insert(d.root,(v,true));},Err(e)=>tracing::warn!("Stats initialization failed: {e}")}}}flush_stats(state);
    if let Ok(rt)=tokio::runtime::Handle::try_current(){let weak=Arc::downgrade(state);let mut shutdown=state.shutdown_tx.subscribe();rt.spawn(async move{loop{let done=tokio::select!{_=tokio::time::sleep(Duration::from_secs(300))=>false,_=shutdown.recv()=>true};let Some(s)=weak.upgrade()else{break};let _=tokio::task::spawn_blocking(move||flush_stats(&s)).await;if done{break}}});}
}
pub fn flush_stats(state: &AppState) {
    for (_, dirs) in state.users.list_all_directories() {
        let mut stats = STATS.lock();
        let Some((value, dirty)) = stats.get_mut(&dirs.root) else { continue };
        if *dirty {
            match atomic_write_json_compact(&dirs.root.join("stats.json"), value) {
                Ok(()) => *dirty = false,
                Err(e) => tracing::warn!("Stats flush failed: {e}"),
            }
        }
    }
}
pub fn stats_router() -> Router<AppState>{Router::new()
    .route("/get",post(|Extension(u):Extension<UserContext>|async move{Json(STATS.lock().get(&u.directories.root).map(|(v,_)|v.clone()).unwrap_or_else(||json!({})))}))
    .route("/update",post(|Extension(u):Extension<UserContext>,StBody(mut b):StBody|async move{if !b.is_object(){return status(Code::BAD_REQUEST)}b["timestamp"]=json!(Utc::now().timestamp_millis());STATS.lock().insert(u.directories.root,(b,true));status(Code::OK)}))
    .route("/recreate",post(|State(s):State<AppState>,Extension(u):Extension<UserContext>|async move{worker(move||{let v=rebuild(&u.directories)?;STATS.lock().insert(u.directories.root,(v,true));flush_stats(&s);Ok(status(Code::OK))}).await}))}

#[derive(Deserialize)]
struct ContentItem {filename:String,#[serde(rename="type")] kind:String,#[serde(skip)] folder:PathBuf}
fn content_index(s:&AppState)->Vec<ContentItem>{let mut out=Vec::new();for name in ["scaffold","content"]{let dir=s.server_dir.join("default").join(name);if let Ok(data)=fs::read(dir.join("index.json")){if let Ok(mut items)=serde_json::from_slice::<Vec<ContentItem>>(&data){for item in &mut items{item.folder=dir.clone()}out.extend(items)}}}out}
fn preset_api(kind:&str)->Option<&str>{Some(match kind{"kobold_preset"=>"kobold","openai_preset"=>"openai","textgen_preset"=>"textgenerationwebui","novel_preset"=>"novel","instruct"|"context"|"sysprompt"|"reasoning"=>kind,_=>return None})}
pub(super) fn default_preset(s:&AppState,api:&str,name:&str)->Value {
    let api=if api=="koboldhorde"{"kobold"}else{api};for item in content_index(s){if preset_api(&item.kind)==Some(api)&&stem(Path::new(&item.filename))==name{let dir=s.server_dir.join("default/content");let p=dir.join(item.filename);let preset=confined(&dir,&p).then(||read_json(&p)).flatten().filter(truth).unwrap_or_else(||json!({}));return json!({"isDefault":true,"preset":preset})}}json!({"isDefault":false,"preset":{}})
}
fn user_target<'a>(d:&'a UserDirectories,k:&str)->Option<&'a PathBuf>{Some(match k{"settings"=>&d.root,"character"|"sprites"=>&d.characters,"background"=>&d.backgrounds,"world"=>&d.worlds,"avatar"=>&d.avatars,"theme"=>&d.themes,"workflow"=>&d.comfy_workflows,"moving_ui"=>&d.moving_ui,"quick_replies"=>&d.quickreplies,_=>d.preset_dir(preset_api(k)?)?})}
fn copy_tree(src:&Path,dst:&Path,writable:bool)->io::Result<()> {
    let meta=fs::symlink_metadata(src)?;if meta.is_dir(){fs::create_dir_all(dst)?;for e in fs::read_dir(src)?{let e=e?;copy_tree(&e.path(),&dst.join(e.file_name()),writable)?}}else if meta.is_file(){fs::copy(src,dst)?;}else{return Err(io::Error::other("Unsupported file type"))}
    if writable{let mut perm=dst.metadata()?.permissions();if perm.readonly(){#[cfg(unix)] {use std::os::unix::fs::PermissionsExt;perm.set_mode(perm.mode()|0o200);}#[cfg(not(unix))]perm.set_readonly(false);fs::set_permissions(dst,perm)?}}Ok(())
}
fn seed(s:&AppState,d:Option<&UserDirectories>,items:&[ContentItem],force:&[&str])->io::Result<()> {
    let root=d.map_or(s.data_root.as_path(),|d|&d.root);let log_path=root.join("content.log");let mut log=fs::read_to_string(&log_path).unwrap_or_default().lines().map(str::to_owned).collect::<Vec<_>>();
    for item in items {if log.contains(&item.filename)&&!force.contains(&item.kind.as_str()){continue}let dst=match d{Some(d)=>user_target(d,&item.kind).cloned(),None=>match item.kind.as_str(){"error_page"=>Some(root.join("_errors")),"stylesheet"=>Some(root.join("_css")),_=>None}};let Some(dst)=dst else{continue};let src=item.folder.join(&item.filename);if !confined(&item.folder,&src)||!src.exists(){continue}let target=dst.join(basename(&src));if !confined(root,&target){continue}if !target.exists(){fs::create_dir_all(dst)?;copy_tree(&src,&target,true)?}log.push(item.filename.clone());}atomic_write(&log_path,log.join("\n").as_bytes())
}
pub fn check_for_new_content(state: &AppState, dirs: &[UserDirectories], force_categories: Option<&[&str]>) {
    let force=force_categories.unwrap_or_default();if force.is_empty()&&state.config.get_bool("skipContentCheck",false){return}let items=content_index(state);if let Err(e)=seed(state,None,&items,&[]){tracing::warn!("Global content seeding failed: {e}")}for d in dirs{if let Err(e)=seed(state,Some(d),&items,force){tracing::warn!("User content seeding failed: {e}")}}
}

const GIT_ERROR:&str="Internal Server Error. Check the server logs for more details.";
fn git_error()->Failure{text_error(Code::INTERNAL_SERVER_ERROR,GIT_ERROR)}
async fn git(dir:&Path,args:&[&str])->Result<String,Failure> {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "http:https")
        .args(["-c", "core.hooksPath=/dev/null", "-c", "core.symlinks=false"])
        .args(args).kill_on_drop(true);
    let out=tokio::time::timeout(Duration::from_secs(300),cmd.output()).await.map_err(|_|git_error())?.map_err(|_|git_error())?;
    if !out.status.success(){tracing::warn!(operation=args.first().copied(),code=out.status.code(),"Extension git operation failed");return Err(git_error())}Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_owned())
}
fn system_extensions(s:&AppState)->PathBuf{s.server_dir.join("public/scripts/extensions")}
fn ext_io<T>(r:io::Result<T>)->Result<T,Failure>{r.map_err(|_|git_error())}
fn ext_guard(s:&AppState)->Result<(),Failure>{if s.config.extensions_enabled(){Ok(())}else{Err(Code::NOT_FOUND.into())}}
fn ext_path(root:&Path,dir:&Path,n:&str)->Result<PathBuf,Failure>{let path=dir.join(n);if !confined(root,&path)||n.eq_ignore_ascii_case(".git"){return Err(git_error())}Ok(path)}
pub fn extensions_router() -> Router<AppState> {
    let mut router = Router::new().route("/discover", get(discover));
    for op in ["install", "update", "branches", "switch", "move", "version", "delete"] {
        router = router.route(&format!("/{op}"), post(move |State(state): State<AppState>, req: Request| async move {
            ext_guard(&state)?;
            let user = req.extensions().get::<UserContext>().cloned().ok_or(Code::FORBIDDEN)?;
            let StBody(body) = StBody::from_request(req, &state).await?;
            extension_op(op, &state, &user, &body).await
        }));
    }
    router
}
async fn discover(State(s): State<AppState>, user: Option<Extension<UserContext>>) -> Reply {
    ext_guard(&s)?;
    let Extension(u) = user.ok_or(Code::FORBIDDEN)?;
    let sys = system_extensions(&s);
    let global = sys.join("third-party");
    let local = u.directories.extensions;
    if !confined(&s.server_dir,&global)||!confined(&u.directories.root,&local){return Err(Code::FORBIDDEN.into())}fs::create_dir_all(&local)?;fs::create_dir_all(&global)?;
    let mut seen=HashSet::new();let mut out=Vec::new();for(ty,dir)in [("system",sys),("local",local),("global",global)]{for p in paths(&dir)?{let n=basename(&p);let mpath=p.join("manifest.json");if !p.is_dir()||(ty=="system"&&n=="third-party")||!confined(&dir,&mpath)||!mpath.exists(){continue}let name=if ty=="system"{n.to_owned()}else{format!("third-party/{n}")};if seen.insert(name.clone()){let mut item=json!({"type":ty,"name":name});if let Ok(raw)=fs::read_to_string(&mpath)&&let Ok(manifest)=serde_json::from_str::<Value>(&raw){item["manifest"]=manifest;}out.push(item)}}}j(json!(out))
}
async fn extension_op(op:&str,s:&AppState,u:&UserContext,b:&Value)->Reply {
    let local = &u.directories.extensions;
    let global = system_extensions(s).join("third-party");
    let dir = |g: bool| if g { (&s.server_dir, &global) } else { (&u.directories.root, local) };
    let is_global = truth(&b["global"]);
    let (root, base) = dir(is_global);
    let admin = u.profile.admin;
    let deny=|verb:&str|text_error(Code::FORBIDDEN,format!("Forbidden: No permission to {verb} global extensions."));let bad=|msg|text_error(Code::BAD_REQUEST,msg);
    let branch=field(b,"branch");if op=="install" {
        if is_global&&!admin{return Err(deny(op))}let url=Url::parse(field(b,"url")).map_err(|_|bad("Bad Request: A valid URL is required in the request body."))?;if !matches!(url.scheme(),"https"|"http"){return Err(bad("Bad Request: Only HTTP and HTTPS protocols are supported for the Extension URL."))}
        let basename=url.path().trim_end_matches('/').rsplit('/').next().unwrap_or("");let n=sanitize_filename(basename.strip_suffix(".git").unwrap_or(basename));if n.is_empty(){return Err(bad("Could not determine the extension name from the URL. Please provide a valid git repository URL."))}
        if !confined(&u.directories.root,local)||!confined(&s.server_dir,&global){return Err(git_error())}ext_io(fs::create_dir_all(local))?;ext_io(fs::create_dir_all(&global))?;let p=ext_path(root,base,&n)?;if p.exists(){return Err(text_error(Code::CONFLICT,format!("Directory already exists at {}",p.display())))}
        let mut args=vec!["clone","--depth","1"];if !branch.is_empty(){args.extend(["--branch",branch])}args.extend(["--",url.as_str(),&n]);git(base,&args).await?;
        let manifest=p.join("manifest.json");let Some(v)=confined(&p,&manifest).then(||read_json(&manifest)).flatten().filter(Value::is_object)else{ext_io(fs::remove_dir_all(&p))?;return Err(git_error())};let mut out=json!({"extensionPath":p,"folderName":n});for k in ["version","author","display_name"]{if let Some(value)=v.get(k){out[k]=value.clone()}}return j(out)
    }
    let invalid="Bad Request: A valid extensionName is required in the request body.";let name=sanitize_filename(b["extensionName"].as_str().ok_or_else(||bad(invalid))?);
    if op=="move" {if name.is_empty()||!truth(&b["source"])||!truth(&b["destination"]){return Err(bad("Bad Request: A valid extensionName, source, and destination are required in the request body."))}if !admin{return Err(text_error(Code::FORBIDDEN,"Forbidden: No permission to move extensions."))}
        let (r,src)=dir(b["source"]=="global");let from=ext_path(r,src,&name)?;let (r,dst)=dir(b["destination"]=="global");let to=ext_path(r,dst,&name)?;if !from.is_dir(){return Err(text_error(Code::NOT_FOUND,"Source directory does not exist."))}if to.exists(){return Err(text_error(Code::CONFLICT,"Destination directory already exists."))}ext_io(fs::create_dir_all(dst))?;
        if fs::rename(&from,&to).is_err(){ext_io(copy_tree(&from,&to,false))?;ext_io(fs::remove_dir_all(from))?}return Ok(Code::NO_CONTENT.into_response())
    }
    if op=="switch"&&(name.is_empty()||branch.is_empty()){return Err(bad("Bad Request: A valid extensionName and branch are required in the request body."))}if name.is_empty(){return Err(bad(invalid))}
    if is_global&&!admin&&op!="version"{return Err(deny(match op{"switch"=>"switch branches of","branches"=>"list branches of",v=>v}))}let p=ext_path(root,base,&name)?;if !p.exists(){return Err(text_error(Code::NOT_FOUND,format!("Directory does not exist at {}",p.display())))}
    if op=="delete"{ext_io(if p.is_dir(){fs::remove_dir_all(&p)}else{fs::remove_file(&p)})?;return Ok(Html(format!("Extension has been deleted at {}",p.display())).into_response())}
    // Do not let git walk up to the SillyTavern checkout for a non-repository extension.
    let repo=p.join(".git");let head=if repo.is_dir()&&confined(&p,&repo){git(&p,&["rev-parse","--verify","HEAD"]).await.ok()}else{None};
    let Some(head)=head else{if op=="version"{return j(json!({"currentBranchName":"","currentCommitHash":"","isUpToDate":true,"remoteUrl":""}))}return Err(git_error())};
    let current=git(&p,&["branch","--show-current"]).await?;
    if op=="branches"{if git(&p,&["rev-parse","--is-shallow-repository"]).await?=="true"{git(&p,&["fetch","--unshallow","origin"]).await?;}git(&p,&["remote","set-branches","origin","*"]).await?;git(&p,&["fetch","origin"]).await?;
        let listing=git(&p,&["for-each-ref","--format=%(HEAD)%09%(objectname:short)%09%(refname:short)%09%(subject)%09%(symref)","refs/heads/","refs/remotes/origin/"]).await?;let mut rows=Vec::new();for l in listing.lines(){let parts=l.splitn(5,'\t').collect::<Vec<_>>();if parts.len()>=4&&parts.get(4).is_none_or(|s|s.is_empty()){rows.push(json!({"current":parts[0]=="*","commit":parts[1],"name":parts[2],"label":parts[3]}))}}return j(json!(rows))
    }
    if op=="switch"{let target=branch.strip_prefix("origin/").unwrap_or(branch);if target.starts_with('-')||target.is_empty()||target.starts_with('@')||git(&p,&["check-ref-format",&format!("refs/heads/{target}")]).await.is_err(){return Err(git_error())}
        let local=git(&p,&["show-ref","--verify","--quiet",&format!("refs/heads/{target}")]).await.is_ok();if local{if target!=current{git(&p,&["switch","--",target]).await?;}}else if branch.starts_with("origin/"){git(&p,&["switch","-c",target,"--",branch]).await?;}else{return Err(text_error(Code::NOT_FOUND,format!("Branch {branch} does not exist locally")))}return Ok(Code::NO_CONTENT.into_response())
    }
    git(&p,&["fetch","origin"]).await?;let up=git(&p,&["rev-list","--count",&format!("HEAD..refs/remotes/origin/{current}")]).await?=="0";let remote=git(&p,&["remote","get-url","origin"]).await?;
    if op=="version"{return j(json!({"currentBranchName":current,"currentCommitHash":head,"isUpToDate":up,"remoteUrl":remote}))}
    if !up{git(&p,&["pull","--","origin",&current]).await?;}git(&p,&["fetch","origin"]).await?;let commit=git(&p,&["rev-parse","HEAD"]).await?;j(json!({"shortCommitHash":commit.get(..7).unwrap_or(&commit),"extensionPath":p,"isUpToDate":up,"remoteUrl":remote}))
}

#[derive(Clone, Copy, PartialEq)]
enum Provider { Pygmalion, Janitor, Aicc, Chub, Lorebook, Risu, Perchance, Generic }
struct Import { provider: Provider, id: String, kind: &'static str }
static UUID_PATTERN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}").unwrap());
static PERCHANCE_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_]+~[a-f0-9]{32}\.gz$").unwrap());
static RISU_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^https?://realm\.risuai\.net/character/([a-f0-9-]+)/?$").unwrap());
fn import_target(s:&AppState, raw:&str, uuid:bool)->Option<Import> {
    use Provider::*;
    if uuid {
        let kind=if raw.contains("lorebook"){"lorebook"}else{"character"};
        let (provider,id)=if raw.contains("_character"){(Janitor,raw.split('_').next()?)}
            else if raw.encode_utf16().count()==36{(Pygmalion,raw)}else if let Some(id)=raw.strip_prefix("AICC/"){(Aicc,id)}
            else if PERCHANCE_ID.is_match(raw){(Perchance,raw.split('~').nth(1)?)}else if kind=="lorebook"{(Lorebook,raw)}else{(Chub,raw)};
        return Some(Import{provider,id:id.to_owned(),kind})
    }
    let url=Url::parse(raw).ok()?;let host=url.host_str()?;let parts=url.path().split('/').filter(|s|!s.is_empty()).collect::<Vec<_>>();
    let (provider,id)=if host.contains("pygmalion.chat")||host.contains("janitorai"){(if host.contains("pygmalion.chat"){Pygmalion}else{Janitor},UUID_PATTERN.find(raw)?.as_str().to_owned())}
        else if host.contains("aicharactercards.com"){(Aicc,parts.get(parts.len().checked_sub(2)?..)?.join("/"))}
        else if host.contains("chub.ai")||host.contains("characterhub.org"){match parts.as_slice(){[p,a,b,..] if p.eq_ignore_ascii_case("characters")=>(Chub,format!("{a}/{b}")),[p,a,b,..] if p.eq_ignore_ascii_case("lorebooks")=>(Lorebook,format!("lorebooks/{a}/{b}")),[a,b]=>(Chub,format!("{a}/{b}")),_=>return None}}
        else if host.contains("realm.risuai.net"){(Risu,RISU_URL.captures(raw)?.get(1)?.as_str().to_owned())}
        else if host.contains("perchance.org"){(Perchance,raw.split('~').nth(1)?.to_owned())}
        else if allowed_host(s,&url){(Generic,raw.to_owned())}else{return None};
    if id.is_empty(){return None}Some(Import{provider,id,kind:if provider==Lorebook{"lorebook"}else{"character"}})
}
struct Download {bytes:Vec<u8>,name:String,mime:String}
impl Download {
    fn png(name:&str,bytes:Vec<u8>)->Self {Self{bytes,name:format!("{}.png",sanitize_filename(name)),mime:"image/png".into()}}
    async fn from_response(res:reqwest::Response,name:String,default:&str)->Result<Self,Failure>{let mime=res.headers().get(header::CONTENT_TYPE).and_then(|v|v.to_str().ok()).unwrap_or(default).to_owned();let bytes=res.bytes().await.map_err(|_|Code::INTERNAL_SERVER_ERROR)?.to_vec();Ok(Self{bytes,name,mime})}
}
// Provider-supplied avatar URLs are not trusted. Pin the validated addresses for the
// connection and repeat validation at each redirect. Configured import hosts are explicit exceptions.
async fn provider_get(s:&AppState,raw:&str)->Result<reqwest::Response,Failure> {
    let mut url=Url::parse(raw).map_err(|_|Code::INTERNAL_SERVER_ERROR)?;
    for _ in 0..=10 {
        if !matches!(url.scheme(),"http"|"https")||!url.username().is_empty()||url.password().is_some(){return Err(Code::BAD_REQUEST.into())}
        let host=url.host_str().ok_or(Code::BAD_REQUEST)?;
        let client=if allowed_host(s,&url){s.untrusted_http_client.clone()}else {
            if url.port().is_some()||host.parse::<std::net::IpAddr>().is_ok()||host.starts_with('['){return Err(Code::BAD_REQUEST.into())}
            let addrs=tokio::net::lookup_host((host,url.port_or_known_default().ok_or(Code::BAD_REQUEST)?)).await?.collect::<Vec<_>>();
            let public=|a:std::net::IpAddr|{use std::net::IpAddr;match a{IpAddr::V4(ip)=>!ip.is_private()&&!ip.is_loopback()&&!ip.is_link_local()&&!ip.is_multicast()&&!ip.is_broadcast()&&ip.octets()[0]!=0&&ip.octets()[0]<240&&!(ip.octets()[0]==100&&(64..128).contains(&ip.octets()[1])),IpAddr::V6(ip)=>(ip.segments()[0]&0xe000)==0x2000}};
            if addrs.is_empty()||!addrs.iter().all(|a|public(a.ip())){return Err(Code::BAD_REQUEST.into())}
            reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).resolve_to_addrs(host,&addrs).timeout(Duration::from_secs(30)).build().map_err(|_|Code::INTERNAL_SERVER_ERROR)?
        };
        let res=client.get(url.clone()).header(header::USER_AGENT,"SillyTavern").header(header::ACCEPT,"application/json").send().await.map_err(|_|Code::INTERNAL_SERVER_ERROR)?;
        if !res.status().is_redirection(){return Ok(res)}let loc=res.headers().get(header::LOCATION).and_then(|v|v.to_str().ok()).ok_or(Code::INTERNAL_SERVER_ERROR)?;url=url.join(loc).map_err(|_|Code::INTERNAL_SERVER_ERROR)?;
    }
    Err(Code::INTERNAL_SERVER_ERROR.into())
}
async fn fetch(s:&AppState,url:&str)->Result<reqwest::Response,Failure>{provider_get(s,url).await?.error_for_status().map_err(|_|Code::INTERNAL_SERVER_ERROR.into())}
async fn remote_json(s:&AppState,url:&str)->Result<Value,Failure>{fetch(s,url).await?.json().await.map_err(|_|Code::INTERNAL_SERVER_ERROR.into())}
fn card_bytes(image:&[u8],mut card:Value)->Option<Vec<u8>> {
    let sig=b"\x89PNG\r\n\x1a\n";if !image.starts_with(sig)||!card.is_object(){return None}let mut out=sig.to_vec();let mut data=&image[8..];
    while data.len()>=12{let len=u32::from_be_bytes(data[..4].try_into().ok()?) as usize;let total=len.checked_add(12)?;let chunk=data.get(..total)?;let kind=&chunk[4..8];let payload=&chunk[8..total-4];if crc32fast::hash(&chunk[4..total-4])!=u32::from_be_bytes(chunk[total-4..].try_into().ok()?){return None}
        if kind==b"IEND" {for key in ["chara","ccv3"]{if key=="ccv3"{card["spec"]=json!("chara_card_v3");card["spec_version"]=json!("3.0")}let b64=STANDARD.encode(serde_json::to_vec(&card).ok()?);let size=key.len()+1+b64.len();out.extend(u32::try_from(size).ok()?.to_be_bytes());let mark=out.len();out.extend(b"tEXt");out.extend(key.as_bytes());out.push(0);out.extend(b64.bytes());let crc=crc32fast::hash(&out[mark..]);out.extend(crc.to_be_bytes())}out.extend(chunk);return Some(out)}
        let key=payload.split(|b|*b==0).next().unwrap_or_default();if kind!=b"tEXt"||!(key.eq_ignore_ascii_case(b"chara")||key.eq_ignore_ascii_case(b"ccv3")){out.extend(chunk)}data=&data[total..];
    }None
}
async fn avatar_bytes(s:&AppState,url:&str)->Result<Vec<u8>,Failure>{fetch(s,url).await?.bytes().await.map(|b|b.to_vec()).map_err(|_|Code::INTERNAL_SERVER_ERROR.into())}
fn default_avatar(s:&AppState)->io::Result<Vec<u8>>{fs::read(s.server_dir.join("public/img/ai4.png"))}
fn v2(data:Value)->Value{json!({"data":data,"spec":"chara_card_v2","spec_version":"2.0"})}
fn seg(s:&str)->String{urlencoding::encode(s).into_owned()}
async fn download(s:&AppState,target:&Import,uuid:bool)->Result<Download,Failure> {
    use Provider::*;let id=target.id.as_str();let parts=id.split('/').collect::<Vec<_>>();let name=format!("{}.png",sanitize_filename(id));let err=Code::INTERNAL_SERVER_ERROR;
    match target.provider {
        Generic=>{let res=allowed_get(s,Url::parse(id).map_err(|_|err)?).await?;if !res.status().is_success(){return Err(Code::NOT_FOUND.into())}let n=sanitize_filename(res.url().path().rsplit('/').next().unwrap_or(""));let mut dl=Download::from_response(res,n,"image/png").await?;if dl.mime=="image/png"&&!dl.name.rsplit_once('.').is_some_and(|(_,s)|!s.is_empty()&&s.bytes().all(|c|c==b'_'||c.is_ascii_alphanumeric())){dl.name.push_str(".png")}Ok(dl)},
        Aicc=>{let (a,b)=(parts.first().ok_or(err)?,parts.get(1).ok_or(err)?);let res=fetch(s,&format!("https://aicharactercards.com/wp-json/pngapi/v1/image/{}/{}",seg(a),seg(b))).await?;Download::from_response(res,name,"image/png").await},
        Risu=>{let bytes=avatar_bytes(s,&format!("https://realm.risuai.net/api/v1/download/png-v3/{}?non_commercial=true",seg(id))).await?;Ok(Download::png(id,bytes))},
        Janitor=>{let res=s.untrusted_http_client.post("https://api.jannyai.com/api/v1/download").json(&json!({"characterId":id})).send().await.map_err(|_|err)?.error_for_status().map_err(|_|err)?;let v:Value=res.json().await.map_err(|_|err)?;if v["status"]!="ok"{return Err(err.into())}Download::from_response(fetch(s,field(&v,"downloadUrl")).await?,name,"application/octet-stream").await},
        Pygmalion=>{let v=remote_json(s,&format!("https://server.pygmalion.chat/api/export/character/{}/v2",seg(id))).await?;let card=&v["character"];if !card.is_object(){return Err(err.into())}if let Ok(bytes)=avatar_bytes(s,field(&card["data"],"avatar")).await{if let Some(bytes)=card_bytes(&bytes,card.clone()){return Ok(Download::png(id,bytes))}}Ok(Download{bytes:v.to_string().into_bytes(),name:format!("{}.json",sanitize_filename(id)),mime:"application/json".into()})},
        Lorebook=>{let [cat,author,project,..]=parts.as_slice()else{return Err(err.into())};let v=remote_json(s,&format!("https://api.chub.ai/api/{}/{}/{}",seg(cat),seg(author),seg(project))).await?;let node=&v["node"]["id"];if !truth(node){return Err(err.into())}let id=node.as_str().map_or_else(||node.to_string(),str::to_owned);let res=fetch(s,&format!("https://api.chub.ai/api/v4/projects/{}/repository/files/raw%252Fsillytavern_raw.json/raw",seg(&id))).await?;Download::from_response(res,format!("{}.json",sanitize_filename(project)),"application/octet-stream").await},
        Chub=>{let [author,project,..]=parts.as_slice()else{return Err(err.into())};let v=remote_json(s,&format!("https://api.chub.ai/api/characters/{}/{}?full=true",seg(author),seg(project))).await?;let node=&v["node"];let def=&node["definition"];let mut data=json!({"creator":author,"character_version":""});if let Some(tags)=node.get("topics"){data["tags"]=tags.clone()}
            for (dst,src) in [("name","name"),("description","personality"),("personality","tavern_personality"),("scenario","scenario"),("first_mes","first_message"),("mes_example","example_dialogs"),("creator_notes","description"),("system_prompt","system_prompt"),("post_history_instructions","post_history_instructions"),("alternate_greetings","alternate_greetings"),("character_book","embedded_lorebook"),("extensions","extensions")]{if let Some(x)=def.get(src){data[dst]=x.clone()}}let bytes=match avatar_bytes(s,field(node,"max_res_url")).await{Ok(b)=>b,Err(_)=>default_avatar(s)?};Ok(Download::png(field(def,"name"),card_bytes(&bytes,v2(data)).ok_or(err)?))},
        Perchance=>{
            let url=format!("https://user.uploads.dev/file/{}",seg(id));let res=provider_get(s,&url).await?;if !res.status().is_success(){return Err(if uuid{err}else{Code::NOT_FOUND}.into())}let compressed=res.bytes().await.map_err(|_|err)?;
            let v:Value=serde_json::from_reader(flate2::read::GzDecoder::new(compressed.as_ref()).take(128*1024*1024)).map_err(|_|err)?;let c=&v["addCharacter"];if !c.is_object(){return Err(err.into())}let avatar=field(&c["avatar"],"url");let embedded=avatar.starts_with("data:image/");let name=c["name"].as_str().filter(|s|!s.is_empty()).unwrap_or("Unnamed Perchance Character");
            let data=json!({"name":name,"first_mes":"","tags":[],"description":field(c,"roleInstruction"),"creator":field(c,"metaTitle"),"creator_notes":field(c,"metaDescription"),"alternate_greetings":[],"character_version":"","mes_example":"","post_history_instructions":"","system_prompt":"","scenario":"","personality":field(c,"reminderMessage"),"extensions":{"perchance_data":{"slug":id,"char_url":url,"uuid":c["uuid"],"avatar_url":(!embedded&&!avatar.is_empty()).then_some(avatar),"folder_path":c["folderPath"],"folder_name":c["folderName"],"custom_data":c.get("customData").filter(|v|truth(v)).cloned().unwrap_or_else(||json!({}))}}});
            let bytes=if embedded{STANDARD.decode(avatar.split_once(',').ok_or(err)?.1).map_err(|_|err)?}else{match avatar_bytes(s,avatar).await{Ok(b)=>b,Err(_)=>default_avatar(s)?}};
            let png=if bytes.starts_with(b"\x89PNG\r\n\x1a\n"){bytes}else{let mut buf=Cursor::new(Vec::new());image::load_from_memory(&bytes).map_err(|_|err)?.write_to(&mut buf,image::ImageFormat::Png).map_err(|_|err)?;buf.into_inner()};Ok(Download::png(name,card_bytes(&png,v2(data)).ok_or(err)?))
        }
    }
}
fn encode_uri(s:&str)->String {
    let mut out=String::new();for b in s.bytes(){if b.is_ascii_alphanumeric()||b"-_.!~*'();,/?:@&=+$#".contains(&b){out.push(b as char)}else{use std::fmt::Write;let _=write!(out,"%{b:02X}");}}out
}
async fn import<const UUID:bool>(State(s):State<AppState>,StBody(b):StBody)->Reply {
    let raw=field(&b,"url");if raw.is_empty(){return Err(Code::BAD_REQUEST.into())}let target=import_target(&s,raw,UUID).ok_or(Code::NOT_FOUND)?;let dl=download(&s,&target,UUID).await?;let name=if UUID{dl.name}else{encode_uri(&dl.name)};
    Ok(Response::builder().header(header::CONTENT_TYPE,dl.mime).header(header::CONTENT_DISPOSITION,format!("attachment; filename=\"{name}\"")).header("x-custom-content-type",target.kind).body(Body::from(dl.bytes)).map_err(|_|Code::INTERNAL_SERVER_ERROR)?)
}
pub fn content_router() -> Router<AppState> {
    Router::new()
        .route("/importURL", post(import::<false>))
        .route("/importUUID", post(import::<true>))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recreate_counts_swipes_and_deduplicates_across_chat_files() -> io::Result<()> {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let d = UserDirectories::for_handle(&root, "alice");
        d.ensure_all()?;
        fs::write(d.characters.join("Sample.png"), [])?;
        let chat = d.chats.join("Sample");
        fs::create_dir(&chat)?;
        let line = json!({"mes":"one two", "is_user":true, "send_date":42, "swipes":["one two", "three"], "gen_started":10, "gen_finished":15}).to_string();
        fs::write(chat.join("a.jsonl"), format!("{{}}\n{line}"))?;
        fs::write(chat.join("b.jsonl"), &line)?;
        let data = rebuild(&d)?;
        fs::remove_dir_all(&root)?;
        let stat = &data["Sample.png"];
        assert_eq!(stat["user_word_count"], 3);
        assert_eq!(stat["user_msg_count"], 2);
        assert_eq!(stat["total_swipe_count"], 1);
        assert_eq!(stat["total_gen_time"], 15);
        assert_eq!(stat["date_first_chat"], 42);
        Ok(())
    }

    #[test]
    fn timestamp_formats_match_across_chat_generations() {
        let reference = timestamp(&json!("2024-06-05T14:56:50.682Z"));
        assert_eq!(timestamp(&json!("2024-6-5 @14h 56m 50s 682ms")), reference);
        assert_eq!(timestamp(&json!("2024-06-05@14h56m50s")), reference - 682);
    }

    #[test]
    fn backup_preview_degrades_on_a_truncated_last_record() -> io::Result<()> {
        let p = std::env::temp_dir().join(format!("chat_{}.jsonl", uuid::Uuid::new_v4()));
        fs::write(&p, "{}\r\n{\"name\":\"A\",\"mes\":\"ok\"}\r\n{")?;
        let summary = chat_info(&p)?;
        fs::remove_file(p)?;
        assert_eq!(summary["match"], true);
        assert_eq!(summary["chat_items"], 1);
        assert_eq!(summary["mes"], "[The message is empty]");
        Ok(())
    }
}


