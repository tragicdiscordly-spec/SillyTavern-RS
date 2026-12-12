use std::{collections::{HashMap, HashSet, VecDeque}, fs, hash::{DefaultHasher, Hash, Hasher}, path::{Path, PathBuf}, sync::{Arc, LazyLock}, time::UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use axum::{Extension, Json, Router, body::Bytes, extract::{Request, State}, http::{HeaderValue, StatusCode, header}, response::{Html, IntoResponse, Response}, routing::post};
use dashmap::DashMap;
use parking_lot::Mutex;
use rayon::prelude::*;
use serde::Serialize;
use serde_json::{Value, json};
use st_core::{AppState, NodePersistStore, UploadedFile, UserContext, UserDirectories, state::{extract_form_or_json, ok_text}, util::{atomic_write, deep_merge_json, humanized_date_time, is_valid_filename, sanitize_filename, sanitize_filename_with}};
use crate::{chats::chat_info, groups_worldinfo::{basename, confined, ext, files, iso, js_string, millis, read_doc, stem, truthy}, png_card::{self, BASIC, CropRect, encode_avatar_png, parse_png_card, write_png_card}};

const BAD: StatusCode = StatusCode::BAD_REQUEST;
const SERVER: StatusCode = StatusCode::INTERNAL_SERVER_ERROR;

pub fn router() -> Router<AppState> {
    let mut r = Router::new();
    for route in ["/create","/rename","/edit","/edit-avatar","/edit-attribute","/merge-attributes","/delete","/all","/get","/chats","/import","/duplicate","/export"] {
        r = r.route(route, post(move |State(state): State<AppState>, Extension(user): Extension<UserContext>, req: Request| async move {
            let ua = req.headers().get(header::USER_AGENT).and_then(|v|v.to_str().ok()).unwrap_or_default().to_owned();
            let crop = req.uri().query().and_then(|q|url::form_urlencoded::parse(q.as_bytes()).find(|(k,_)|k=="crop").and_then(|(_,v)|serde_json::from_str::<Value>(&v).ok()));
            let resize = crop.as_ref().is_some_and(|c|truthy(&c["want_resize"]));
            let crop = crop.and_then(|c|serde_json::from_value(c).ok());
            let (body,file) = extract_form_or_json(req).await?;
            let bust = matches!(route,"/edit"|"/edit-avatar") && file.is_some() && state.config.get_bool("cacheBuster.enabled",false)
                && regex::RegexBuilder::new(&state.config.get_string("cacheBuster.userAgentPattern", "")).case_insensitive(true).build().map_or(true,|re|re.is_match(&ua));
            tokio::task::spawn_blocking(move || {
                let mut resp = handle(route,&state,&user.directories,body,file,crop,resize).unwrap_or_else(|e| {
                    tracing::warn!(%route,%e,"character operation failed");
                    match route {"/all"=>error(SERVER,json!({"error":true,"overflow":false})), "/import"|"/duplicate"|"/chats"=>send(json!({"error":true})),
                        "/merge-attributes"=>error(SERVER,json!({"message":"Unexpected error while saving character.","error":e.to_string()})), _=>status(SERVER)}
                });
                if bust && resp.status().is_success() {resp.headers_mut().insert("clear-site-data",HeaderValue::from_static("\"cache\""));} resp
            }).await.map_err(|_|SERVER)
        }));
    }
    r
}

static MEMORY: LazyLock<DashMap<PathBuf,(String, Arc<str>)>> = LazyLock::new(DashMap::new);
#[derive(Default)]
struct Budget { used: usize, order: VecDeque<(PathBuf,usize)> }
static BUDGET: LazyLock<Mutex<Budget>> = LazyLock::new(||Mutex::new(Budget::default()));
static STORES: LazyLock<DashMap<PathBuf,Arc<NodePersistStore>>> = LazyLock::new(DashMap::new);
static LOAD_LOCKS: [Mutex<()>; 128] = [const {Mutex::new(())};128];
fn path_lock(p: &Path) -> &'static Mutex<()> { let mut h = DefaultHasher::new(); p.hash(&mut h); &LOAD_LOCKS[h.finish() as usize % 128] }
fn cache_key(p: &Path) -> std::io::Result<String> { Ok(format!("{}-{}",p.display(),millis(p.metadata()?.modified()?))) }
fn store(state: &AppState) -> Option<Arc<NodePersistStore>> {
    if !state.config.get_bool("performance.useDiskCache",true) {return None;}
    if let Some(v) = STORES.get(&state.data_root) {return Some(v.value().clone());}
    let s = NodePersistStore::open(state.data_root.join("_cache").join("characters")).ok()?;
    Some(STORES.entry(state.data_root.clone()).or_insert_with(||Arc::new(s)).value().clone())
}
fn forget(b: &mut Budget, p: &Path) {
    if MEMORY.remove(p).is_some() && let Some(i) = b.order.iter().position(|(k,_)| k==p) && let Some((_,n)) = b.order.remove(i) { b.used -= n; }
}
fn invalidate(path: &Path) {
    forget(&mut BUDGET.lock(),path);
    if let Some(root) = path.ancestors().nth(3) && let Some(s) = STORES.get(root) && let Ok(k) = cache_key(path) {let _ = s.remove_item(&k);}
}
pub fn invalidate_character_cache(path: &Path) {let _lock = path_lock(path).lock(); invalidate(path);}

pub fn verify_character_cache(state: &AppState) {
    let Some(s) = store(state) else {return};
    let mut keys = HashSet::new();
    for (_,d) in state.users.list_all_directories() {
        for p in files(&d.characters).unwrap_or_default().into_iter().filter(|p|ext(p)=="png") {if let Ok(k) = cache_key(&p) {keys.insert(s.datum_path(&k));}}
    }
    for p in files(s.dir()).unwrap_or_default() {if basename(&p).len()==64 && !keys.contains(&p) {let _ = fs::remove_file(p);}}
}
static ALL_CHARS_CACHE: LazyLock<Mutex<HashMap<(PathBuf, bool), (u64, Bytes)>>> = LazyLock::new(Default::default);
fn remember_memory(state: &AppState, p: &Path, key: String, raw: Arc<str>) {
    let charge = raw.encode_utf16().count()*2;
    let cap = state.config.get_bytes("performance.memoryCacheCapacity",100<<20);
    if !cfg!(target_os="android") && charge<=cap {
        let mut b = BUDGET.lock(); forget(&mut b,p);
        while b.used>cap-charge {let Some((p,n)) = b.order.pop_front() else {break}; MEMORY.remove(&p); b.used-=n;}
        b.used+=charge; b.order.push_back((p.to_owned(),charge)); MEMORY.insert(p.to_owned(),(key,raw));
    }
}
fn hash_meta(h: &mut DefaultHasher, m: &fs::Metadata) {
    m.len().hash(h);
    if let Ok(t) = m.modified().and_then(|t| t.duration_since(UNIX_EPOCH).map_err(|_| std::io::Error::other("time"))) {
        t.as_secs().hash(h); t.subsec_nanos().hash(h);
    }
}
fn chars_all_fingerprint(d: &UserDirectories, paths: &[PathBuf], shallow: bool) -> u64 {
    let mut h = DefaultHasher::new();
    shallow.hash(&mut h);
    let mut pngs: Vec<&PathBuf> = paths.iter().filter(|p| ext(p) == "png").collect();
    pngs.sort();
    pngs.len().hash(&mut h);
    for p in pngs {
        let avatar = basename(p);
        avatar.hash(&mut h);
        if let Ok(m) = fs::metadata(p) { hash_meta(&mut h, &m); }
        let dir = avatar.replacen(".png", "", 1);
        if !dir.is_empty() && dir == sanitize_filename(&dir) && confined(&d.root, &d.chats.join(&dir)) {
            if let Ok(rd) = fs::read_dir(d.chats.join(&dir)) {
                let mut entries: Vec<_> = rd.flatten().collect();
                entries.sort_by_key(|e| e.file_name());
                entries.len().hash(&mut h);
                for e in entries {
                    e.file_name().hash(&mut h);
                    if let Ok(m) = e.metadata() { hash_meta(&mut h, &m); }
                }
            }
        }
    }
    h.finish()
}
fn metadata(state: &AppState,p: &Path) -> Result<Arc<str>> {
    let _lock = path_lock(p).lock();
    let key = cache_key(p)?;
    if let Some(v) = MEMORY.get(p) && v.0==key {return Ok(v.1.clone());}
    let disk = store(state);
    if let Some(Value::String(raw)) = disk.as_ref().and_then(|s|s.get_item(&key)) {
        let raw: Arc<str> = raw.into();
        remember_memory(state, p, key, raw.clone());
        return Ok(raw);
    }
    let raw = png_card::parse_png_card_file(p)?;
    if let Some(s) = disk {let _ = s.set_item(&key,json!(raw));}
    let raw: Arc<str> = raw.into();
    remember_memory(state, p, key, raw.clone());
    Ok(raw)
}
fn write_card(path:&Path,img:&[u8],raw:&str,crop:Option<CropRect>,resize:bool) -> Result<()> {
    let png = encode_avatar_png(img,crop,resize)?;
    let output = write_png_card(&png,raw)?;
    let _lock = path_lock(path).lock(); invalidate(path); atomic_write(path,&output)?; invalidate(path); Ok(())
}

fn now() -> String {iso(chrono::Utc::now().timestamp_millis())}
fn field<'a>(v:&'a Value,k:&str)-> &'a str {v[k].as_str().unwrap_or_default()}
fn fallback(v:&Value, default:Value) -> Value {if truthy(v) {v.clone()} else {default}}
fn remove(v:&mut Value,k:&str) {if let Some(obj)=v.as_object_mut() {obj.remove(k);}}
fn copy(dst:&mut Value,k:&str,v:Option<&Value>) {if let Some(v)=v {dst[k]=v.clone();} else {remove(dst,k);}}
fn object(v:&mut Value) -> &mut Value {if !v.is_object() {*v=json!({});} v}
fn chat_name(c:&Value)->String {format!("{} - {}",c.get("name").map(js_string).unwrap_or_else(||"undefined".into()),humanized_date_time())}

pub(crate) fn hoist(c:&mut Value) {
    if !c.is_object() || c.get("data").is_none() {return;}
    remove(c,"json_data");
    for key in BASIC.into_iter().chain(["tags"]) {if let Some(v)=c["data"].get(key).cloned() {c[key]=v;}}
    for key in ["fav","talkativeness"] {let v=c["data"]["extensions"].get(key).cloned();copy(c,key,v.as_ref());}
    if c["chat"].is_null() {c["chat"]=json!(chat_name(c));}
}
pub(crate) fn private_fields(c:&mut Value) {
    object(c)["fav"]=json!(false); object(&mut c["data"]); object(&mut c["data"]["extensions"])["fav"]=json!(false); remove(c,"chat");
}
pub(crate) fn unique_stem(d:&UserDirectories,name:&str) -> String {
    let base=sanitize_filename(name);
    (0..10000).map(|i|if i==0 {base.clone()} else {format!("{base}{i}")}).find(|s|!d.characters.join(format!("{s}.png")).exists()).unwrap_or(base)
}

fn book_entry(e:&Value) -> Value {
    let mut v=json!({"enabled":!truthy(&e["disable"]),"position":if e["position"]==0 || e["position"]=="0" {"before_char"} else {"after_char"},"use_regex":true,
        "extensions":e["extensions"].as_object().cloned().unwrap_or_default()});
    for (from,to) in [("uid","id"),("key","keys"),("keysecondary","secondary_keys"),("comment","comment"),("content","content"),("constant","constant"),("selective","selective"),("order","insertion_order")] {copy(&mut v,to,e.get(from));}
    let x=&mut v["extensions"];
    for (from,to) in [("position","position"),("excludeRecursion","exclude_recursion"),("displayIndex","display_index")] {copy(x,to,e.get(from));}
    for (from,to,default) in [
        ("probability","probability",Value::Null),("useProbability","useProbability",json!(false)),("depth","depth",json!(4)),("selectiveLogic","selectiveLogic",json!(0)),
        ("outletName","outlet_name",json!("")),("group","group",json!("")),("groupOverride","group_override",json!(false)),("groupWeight","group_weight",Value::Null),
        ("preventRecursion","prevent_recursion",json!(false)),("delayUntilRecursion","delay_until_recursion",json!(false)),("scanDepth","scan_depth",Value::Null),
        ("matchWholeWords","match_whole_words",Value::Null),("useGroupScoring","use_group_scoring",json!(false)),("caseSensitive","case_sensitive",Value::Null),
        ("automationId","automation_id",json!("")),("role","role",json!(0)),("vectorized","vectorized",json!(false)),("sticky","sticky",Value::Null),
        ("cooldown","cooldown",Value::Null),("delay","delay",Value::Null),("matchPersonaDescription","match_persona_description",json!(false)),
        ("matchCharacterDescription","match_character_description",json!(false)),("matchCharacterPersonality","match_character_personality",json!(false)),
        ("matchCharacterDepthPrompt","match_character_depth_prompt",json!(false)),("matchScenario","match_scenario",json!(false)),("matchCreatorNotes","match_creator_notes",json!(false)),
        ("triggers","triggers",json!([])),("ignoreBudget","ignore_budget",json!(false))] {x[to]=e.get(from).filter(|v|!v.is_null()).cloned().unwrap_or(default);}
    v
}
fn format_card(b:&Value,d:&UserDirectories) -> Value {
    let mut c:Value=serde_json::from_str(field(b,"json_data")).unwrap_or_default(); object(&mut c);remove(&mut c,"json_data");object(&mut c["data"]);
    copy(&mut c,"name",b.get("ch_name")); copy(&mut c["data"],"name",b.get("ch_name"));
    for k in &BASIC[1..] {let v=fallback(&b[*k],json!(""));c[*k]=v.clone();c["data"][*k]=v;}
    for k in ["creator_notes","system_prompt","post_history_instructions","creator","character_version"] {c["data"][k]=fallback(&b[k],json!(""));}
    c["creatorcomment"]=c["data"]["creator_notes"].clone(); c["avatar"]=json!("none"); c["chat"]=json!(chat_name(&c));
    c["spec"]=json!("chara_card_v2");c["spec_version"]=json!("2.0");
    c["tags"]=if let Some(tags)=b["tags"].as_str() {json!(tags.split(',').map(str::trim).filter(|s|!s.is_empty()).collect::<Vec<_>>())} else {fallback(&b["tags"],json!([]))};
    c["data"]["tags"]=c["tags"].clone(); c["data"]["alternate_greetings"]=match &b["alternate_greetings"] {v@Value::Array(_)=>v.clone(),v@Value::String(_)=>json!([v]),_=>json!([])};
    let fav=json!(b["fav"]=="true");let talk=fallback(&b["talkativeness"],json!(0.5));c["fav"]=fav.clone();c["talkativeness"]=talk.clone();
    let x=object(&mut c["data"]["extensions"]);x["fav"]=fav;x["talkativeness"]=talk;x["world"]=fallback(&b["world"],json!(""));
    let depth=b.get("depth_prompt_depth").and_then(|v| if v.is_null() || v.as_str().is_some_and(|s|s.trim().is_empty()) {Some(0.)} else {js_string(v).trim().parse::<f64>().ok()}).unwrap_or(4.);
    let prompt=object(&mut x["depth_prompt"]);prompt["prompt"]=b.get("depth_prompt_prompt").filter(|v|!v.is_null()).cloned().unwrap_or(json!(""));prompt["depth"]=json!(depth);
    prompt["role"]=b.get("depth_prompt_role").filter(|v|!v.is_null()).cloned().unwrap_or(json!("system"));
    if let Ok(patch)=serde_json::from_str::<Value>(field(b,"extensions")) && patch.is_object() {deep_merge_json(x,&patch);}
    let world=field(b,"world");
    let world_path=d.worlds.join(sanitize_filename(&format!("{world}.json")));
    if !world.is_empty() && confined(&d.root,&world_path) && let Ok(w)=read_doc(&world_path) {
        if truthy(&w["originalData"]) {c["data"]["character_book"]=w["originalData"].clone();}
        if truthy(&w["entries"]) {
            let entries:Vec<_>=if let Some(o)=w["entries"].as_object() {let mut rows:Vec<_>=o.iter().collect();rows.sort_by_key(|(k,_)|k.parse::<u32>().unwrap_or(u32::MAX));rows.into_iter().map(|(_,e)|book_entry(e)).collect()}
                else {w["entries"].as_array().into_iter().flatten().map(book_entry).collect()};
            c["data"]["character_book"]=json!({"name":world,"entries":entries});
        }
    } c
}
fn convert(mut c:Value,d:&UserDirectories,add_date:bool) -> Result<Value> {
    ensure!(c.is_object(),"Invalid character object");
    if c.get("spec").is_some() {hoist(&mut c);return Ok(c);}
    let mut b=json!({"json_data":c.to_string()});
    for k in BASIC.into_iter().chain(["creatorcomment","talkativeness","fav","creator","tags","depth_prompt_prompt","depth_prompt_depth","depth_prompt_role"]) {
        copy(&mut b,match k {"name"=>"ch_name","creatorcomment"=>"creator_notes",_=>k},c.get(k));
    }
    let mut out=format_card(&b,d); if !c["chat"].is_null() {out["chat"]=c["chat"].clone();}
    copy(&mut out,"create_date",c.get("create_date")); if add_date && !truthy(&out["create_date"]) {out["create_date"]=json!(now());} Ok(out)
}
fn model(state:&AppState,d:&UserDirectories,path:&Path,shallow:bool) -> Result<Value> {
    let raw=metadata(state,path)?;let mut c=convert(serde_json::from_str(&raw)?,d,false)?;let stat=path.metadata()?;
    #[cfg(unix)] let date={use std::os::unix::fs::MetadataExt; stat.ctime() as f64*1000.+stat.ctime_nsec() as f64/1e6};
    #[cfg(not(unix))] let date=millis(stat.created().or_else(|_|stat.modified())?);
    let avatar=basename(path);c["avatar"]=json!(avatar);c["date_added"]=json!(date);
    if !truthy(&c["create_date"]) {c["create_date"]=json!(iso(date.round() as i64));}
    let mut size=0u64;let mut last=0.0_f64;let dir=avatar.replacen(".png","",1);
    if !dir.is_empty() && dir==sanitize_filename(&dir) && confined(&d.root,&d.chats.join(&dir)) && let Ok(entries)=fs::read_dir(d.chats.join(dir)) {for e in entries.flatten() {let m=e.metadata()?;size+=m.len();last=last.max(millis(m.modified()?));}}
    c["chat_size"]=json!(size);c["date_last_chat"]=json!(last);
    c["data_size"]=json!(c["data"].as_object().into_iter().flat_map(|o|o.values()).map(|v|js_string(v).encode_utf16().count()).sum::<usize>());
    if !shallow {c["json_data"]=json!(raw.as_ref());return Ok(c);}
    let mut out=json!({"shallow":true,"data":{"name":"","character_version":"","creator":"","creator_notes":"","tags":[],"extensions":{"fav":false,"world":""}}});
    for k in ["name","avatar","chat","fav","date_added","create_date","date_last_chat","chat_size","data_size","tags"] {copy(&mut out,k,c.get(k));}
    for k in ["name","character_version","creator","creator_notes","tags"] {if let Some(v)=c["data"].get(k) {out["data"][k]=v.clone();}}
    for k in ["fav","world"] {if let Some(v)=c["data"]["extensions"].get(k) {out["data"]["extensions"][k]=v.clone();}} Ok(out)
}

fn risu_sprites(c:&mut Value,d:&UserDirectories) {
    let name=sanitize_filename(field(&c["data"],"name"));if name.is_empty() {return;}
    let Some(r)=c.pointer_mut("/data/extensions/risuai") else {return};let dir=d.characters.join(name);
    if !confined(&d.root,&dir) {return;}
    let mut any=false;let existing=files(&dir).unwrap_or_default();
    for v in ["additionalAssets","emotions"].iter().filter_map(|k|r[*k].as_array()).flatten() {
        let (Some(label),Some(data))=(v[0].as_str(),v[1].as_str()) else {continue};any=true;
        if existing.iter().any(|p|stem(p)==label) {continue;}
        let path=dir.join(sanitize_filename(&format!("{label}.png")));if atomic_write(&path,&png_card::decode_base64(data.as_bytes())).is_err() {return;}
    }
    if any {remove(r,"additionalAssets");remove(r,"emotions");}
}
fn import(state:&AppState,d:&UserDirectories,b:&Value,f:UploadedFile) -> Result<Response> {
    let default=state.server_dir.join("public/img/ai4.png"); let kind=field(b,"file_type");
    let kept=field(b,"preserved_name");let kept=stem(Path::new(kept));let kept=(!kept.is_empty()).then_some(kept);
    if kept.is_some_and(|s|s!=sanitize_filename(s)) {return Ok(status(BAD));}
    let (c,img)=match kind {
        "byaf"=>png_card::import_byaf_at(&f.bytes,d,kept,field(b,"user_name"),&default)?,
        "charx"=>png_card::import_charx_at(&f.bytes,d,kept,&default)?,
        "png"|"json"|"yaml"|"yml"=>{
            let mut v:Value=match kind {"png"=>serde_json::from_str(&parse_png_card(&f.bytes)?)?,"json"=>serde_json::from_slice(&f.bytes)?,_=>{
                let y:Value=serde_yaml::from_slice(&f.bytes)?;json!({"name":y["name"],"description":y["context"],"first_mes":y["greeting"]})}};
            ensure!(v.is_object(),"Invalid card");
            let mut c=if v.get("spec").is_some() {
                risu_sprites(&mut v,d);private_fields(&mut v);
                let name=sanitize_filename(v["data"]["name"].as_str().filter(|s|!s.is_empty()).unwrap_or(field(&v,"name")));
                if truthy(&v["data"]["name"]) {v["data"]["name"]=json!(name);}v["name"]=json!(name);hoist(&mut v);v
            } else {
                let gradio=v.get("name").is_none() && v.get("char_name").is_some();
                if !gradio && v.get("name").is_none() {return Ok(status(BAD));}
                let name=sanitize_filename(field(&v,if gradio {"char_name"} else {"name"}));
                let mut c=json!({"name":name,"creatorcomment":v["creatorcomment"].as_str().map(str::to_owned).unwrap_or_else(||field(&v,"creator_notes").replacen("Creator's notes go here.","",1)),"avatar":"none"});
                for (to,from) in [("description","char_persona"),("first_mes","char_greeting"),("scenario","world_scenario"),("mes_example","example_dialogue")] {c[to]=fallback(&v[if gradio {from} else {to}],json!(""));}
                for k in ["creator","tags","personality"] {c[k]=fallback(&v[k],json!(""));} c["talkativeness"]=v.get("talkativeness").cloned().unwrap_or(json!(0.5));
                if gradio {c["chat"]=json!(chat_name(&v));}convert(c,d,false)?
            };
            c["create_date"]=json!(now());let img=if kind=="png" {f.bytes} else {fs::read(&default)?};(c,img)
        }, _=>anyhow::bail!("Unsupported character format"),
    };
    let base=if kind=="byaf" {sanitize_filename_with(c.pointer("/data/extensions/display_name").and_then(Value::as_str).filter(|s|!s.is_empty()).unwrap_or(field(&c,"name")),"_")} else {sanitize_filename(field(&c,"name"))};
    let file=kept.map(str::to_owned).unwrap_or_else(||unique_stem(d,&base));if file.is_empty() {return Ok(status(BAD));}
    let avatar=format!("{file}.png");let path=d.characters.join(&avatar);
    let raw=c.to_string();let result=write_card(&path,&img,&raw,None,false);
    if result.is_err() && !(matches!(kind,"byaf"|"charx") && fs::read(&default).ok().is_some_and(|img|write_card(&path,&img,&raw,None,false).is_ok())) {return Ok(status(BAD));}
    if kept.is_some() && confined(&d.root,&d.thumbnails_avatar) {let _=fs::remove_file(d.thumbnails_avatar.join(avatar));}Ok(send(json!({"file_name":file})))
}

fn has_path(c:&Value,path:&str)->bool {
    if c.get(path).is_some() {return true;}
    static PARTS:LazyLock<regex::Regex>=LazyLock::new(||regex::Regex::new(r#"[^.\[\]]+|\[(?:'([^']*)'|"([^"]*)"|(\d+))\]"#).unwrap());
    let mut v=c;for cap in PARTS.captures_iter(path) {let k=(1..=3).find_map(|i|cap.get(i)).unwrap_or_else(||cap.get(0).unwrap()).as_str();
        let next=if v.is_array() {k.parse::<usize>().ok().and_then(|i|v.get(i))} else {v.get(k)};let Some(n)=next else {return false};v=n;
    } !path.is_empty()
}
fn unset(target:&mut Value,source:&Value) {
    if let Some(o)=source.as_object() {for (k,v) in o {if v==st_core::util::UNSET_SENTINEL {remove(target,k);} else if v.is_object() && let Some(t)=target.get_mut(k) {unset(t,v);}}}
}
fn merge_one(state:&AppState,p:&Path,patch:&Value,filter:Option<&str>)->Result<Result<bool,String>> {
    ensure!(confined(&state.data_root,p), "Invalid character path");
    let mut c:Value=serde_json::from_str(metadata(state,p)?.as_ref())?;
    if filter.is_some_and(|s|!has_path(&c,s)) {return Ok(Ok(false));}
    remove(&mut c,"json_data");let mut patch=patch.clone();remove(&mut patch,"json_data");deep_merge_json(&mut c,&patch);unset(&mut c,&patch);
    if let Err(e)=png_card::validate_tavern_card(&c) {return Ok(Err(e));}
    write_card(p,&fs::read(p)?,&c.to_string(),None,false)?;Ok(Ok(true))
}
fn merge(state:&AppState,d:&UserDirectories,b:&Value)->Result<Response> {
    if let Some(arr)=b["avatars"].as_array() {
        if !b["data"].is_object() {return Ok(error(BAD,json!({"message":"No valid update data provided."})));}
        let mut names=Vec::new();for v in arr {let s=v.as_str().unwrap_or("");if s!=sanitize_filename(s) || !ext(Path::new(s)).eq_ignore_ascii_case("png") {return Ok(error(BAD,json!({"message":format!("Invalid avatar filename: {}",js_string(v))})));}names.push(s.to_owned());}
        if arr.is_empty() {names=files(&d.characters)?.into_iter().filter(|p|ext(p).eq_ignore_ascii_case("png")).map(|p|basename(&p).to_owned()).collect();}
        let mut out=json!({"updated":[],"skipped":[],"failed":[]});let filter=b["filter"]["path"].as_str();
        for batch in names.chunks(10) {let results:Vec<_>=batch.par_iter().map(|s|match merge_one(state,&d.characters.join(s),&b["data"],filter) {Ok(Ok(true))=>"updated",Ok(Ok(false))=>"skipped",_=>"failed"}).collect();
            for (s,key) in batch.iter().zip(results) {out[key].as_array_mut().unwrap().push(json!(s));}}
        return Ok(send(out));
    }
    let name=b["avatar"].as_str().context("Missing avatar")?;if name!=sanitize_filename(name) || name.is_empty() {return Ok(status(BAD));}
    match merge_one(state,&d.characters.join(name),b,None)? {Ok(_)=>Ok(ok_text()),Err(e)=>Ok(error(BAD,json!({"message":format!("Validation failed for {name}"),"error":e})))}
}

fn send(v:Value)->Response {Json(v).into_response()}
fn error(code:StatusCode,v:Value)->Response {(code,Json(v)).into_response()}
fn status(code:StatusCode)->Response {(code,code.canonical_reason().unwrap_or("")).into_response()}
fn bad(text:&'static str)->Response {(BAD,Html(text)).into_response()}
fn handle(route:&str,state:&AppState,d:&UserDirectories,mut b:Value,file:Option<UploadedFile>,crop:Option<CropRect>,resize:bool)->Result<Response> {
    let avatar=field(&b,"avatar_url").to_owned();
    if !matches!(route,"/create"|"/import"|"/all"|"/merge-attributes") && !is_valid_filename(&avatar) {return Ok(status(BAD));}
    let path=d.characters.join(&avatar);let base=avatar.replacen(".png","",1);
    let fallback=||fs::read(state.server_dir.join("public/img/ai4.png"));
    let thumb=||{let p=d.thumbnails_avatar.join(&avatar); if confined(&d.root,&p) {let _=fs::remove_file(p);}};
    if !confined(&d.root,&d.characters) || !confined(&d.root,&d.chats) {return Ok(status(BAD));}
    match route {
        "/all"=>{
            let shallow=state.config.get_bool("performance.lazyLoadCharacters",false);
            let paths=files(&d.characters)?;
            let fp=chars_all_fingerprint(d,&paths,shallow);
            let cache_k=(d.root.clone(),shallow);
            if let Some((cached_fp,payload))=ALL_CHARS_CACHE.lock().get(&cache_k) && *cached_fp==fp {
                return Ok((StatusCode::OK,[(header::CONTENT_TYPE,"application/json")],payload.clone()).into_response());
            }
            let cards:Vec<_>=paths.par_iter().filter(|p|ext(p)=="png").filter_map(|p|model(state,d,p,shallow).ok()).filter(|v|truthy(&v["name"])).collect();
            let bytes=Bytes::from(serde_json::to_vec(&cards)?);
            ALL_CHARS_CACHE.lock().insert(cache_k,(fp,bytes.clone()));
            return Ok((StatusCode::OK,[(header::CONTENT_TYPE,"application/json")],bytes).into_response());
        },
        "/create"=>{
            let name=sanitize_filename(field(&b,"ch_name"));if !b.is_object() {return Ok(status(BAD));}b["ch_name"]=json!(name);
            let fname=field(&b,"file_name");let base=if fname.is_empty() {unique_stem(d,&name)} else {fname.into()};if base.is_empty() || base!=sanitize_filename(&base) {return Ok(status(BAD));}
            let c=format_card(&b,d);let avatar=format!("{base}.png");if !confined(&d.root,&d.chats.join(&base)) {return Ok(status(BAD));}fs::create_dir_all(d.chats.join(&base))?;
            let resize=crop.is_some() && resize;let img=match file {Some(f)=>f.bytes,None=>fallback()?};
            let _=write_card(&d.characters.join(&avatar),&img,&c.to_string(),crop,resize);return Ok(Html(avatar).into_response());
        },
        "/import"=>return match file {Some(f)=>import(state,d,&b,f),None=>Ok(status(BAD))},
        "/merge-attributes"=>return merge(state,d,&b), _=>{},
    }
    if matches!(route,"/edit"|"/edit-attribute") {if !b.is_object() {return Ok(bad("Error: no response body detected"));}if matches!(field(&b,"ch_name"),""|".") {return Ok(bad("Error: invalid name."));}}
    if route=="/edit-avatar" {if file.is_none() {return Ok(bad("Error: no file uploaded"));}if avatar.is_empty() {return Ok(bad("Error: no avatar_url in request body"));}}
    if avatar.is_empty() {return Ok(status(BAD));}if !confined(&d.root,&path) || avatar!=sanitize_filename(&avatar) {return Ok(status(if route=="/delete" {StatusCode::FORBIDDEN} else {BAD}));}
    let resize=crop.is_some() && resize;
    Ok(match route {
        "/get"=>{if !path.is_file() {return Ok(status(StatusCode::NOT_FOUND));}send(model(state,d,&path,false).unwrap_or_else(|_|json!({"date_added":0,"date_last_chat":0,"chat_size":0})))},
        "/rename"=>{
            let name=sanitize_filename(field(&b,"new_name"));if name.is_empty() {return Ok(status(BAD));}let new=unique_stem(d,&name);let filename=format!("{new}.png");
            let mut c=convert(serde_json::from_str(metadata(state,&path)?.as_ref())?,d,true)?;c["name"]=json!(name);object(&mut c["data"])["name"]=json!(name);
            write_card(&d.characters.join(&filename),&fs::read(&path)?,&c.to_string(),None,false)?;
            let old=stem(&path); if !old.is_empty() && old==sanitize_filename(old) {let chat=d.chats.join(old);let dest=d.chats.join(new);if chat.is_dir() && !dest.exists() {fs::rename(chat,dest)?;}}
            invalidate_character_cache(&path);fs::remove_file(&path)?;send(json!({"avatar":filename}))
        },
        "/edit"=>{let mut c=format_card(&b,d);copy(&mut c,"chat",b.get("chat"));copy(&mut c,"create_date",b.get("create_date"));
            let img=if let Some(f)=file {thumb();f.bytes} else {fs::read(&path)?};write_card(&path,&img,&c.to_string(),crop,resize)?;ok_text()},
        "/edit-avatar"=>{if !path.is_file() {return Ok(bad("Error: character file does not exist"));}let Ok(raw)=metadata(state,&path) else {return Ok(bad("Error: failed to read character data"));};
            write_card(&path,&file.context("Missing upload")?.bytes,&raw,crop,resize)?;thumb();ok_text()},
        "/edit-attribute"=>{let k=field(&b,"field");if k=="json_data" {return Ok(bad("Error: cannot edit json_data field."));}
            let mut c:Value=serde_json::from_str(metadata(state,&path)?.as_ref())?;if c.get(k).is_none() && c["data"].get(k).is_none() {return Ok(bad("Error: invalid field."));}
            copy(&mut c,k,b.get("value"));copy(object(&mut c["data"]),k,b.get("value"));write_card(&path,&fs::read(&path)?,&c.to_string(),None,false)?;ok_text()},
        "/delete"=>{if !path.is_file() {return Ok(status(BAD));}if base.is_empty() || base!=sanitize_filename(&base) {return Ok(status(StatusCode::FORBIDDEN));}
            invalidate_character_cache(&path);fs::remove_file(&path)?;thumb();if b["delete_chats"]==true || b["delete_chats"]==1 || b["delete_chats"]=="1" {let dir=d.chats.join(base);if dir.exists() {fs::remove_dir_all(dir)?;}}ok_text()},
        "/chats"=>{if !confined(&d.root,&d.chats.join(&base)) || (!base.is_empty() && base!=sanitize_filename(&base)) {return Ok(status(BAD));}let paths=files(&d.chats.join(base))?;let simple=truthy(&b["simple"]);let meta=truthy(&b["metadata"]);
            let infos:Vec<_>=paths.par_iter().filter(|p|ext(p)=="jsonl").map(|p|if simple {json!({"file_name":basename(p),"file_id":stem(p)})} else {chat_info(p,None,None,meta)}).filter(|v|v.get("file_name").is_some()).collect();send(json!(infos))},
        "/duplicate"=>{if !path.exists() {return Ok(status(StatusCode::NOT_FOUND));}let s=stem(&path);let (prefix,n)=s.rsplit_once('_').and_then(|(p,n)|Some((p,n.parse::<u64>().ok()?.checked_add(1)?))).unwrap_or((s,1));
            let suffix=avatar.strip_prefix(s).unwrap_or("");let dest=(n..).map(|i|d.characters.join(format!("{prefix}_{i}{suffix}"))).find(|p|!p.exists()).context("No duplicate filename")?;fs::copy(&path,&dest)?;send(json!({"path":basename(&dest)}))},
        "/export"=>{if !truthy(&b["format"]) {return Ok(status(BAD));}if !path.exists() {return Ok(status(StatusCode::NOT_FOUND));}
            match field(&b,"format") {"png"=>{let bytes=fs::read(&path)?;let raw=parse_png_card(&bytes)?;let raw=if let Ok(mut c)=serde_json::from_str::<Value>(&raw) {private_fields(&mut c);c.to_string()} else {raw};
                let mut resp=write_png_card(&bytes,&raw)?.into_response();resp.headers_mut().insert(header::CONTENT_TYPE,HeaderValue::from_static("image/png"));resp.headers_mut().insert(header::CONTENT_DISPOSITION,HeaderValue::from_str(&format!("attachment; filename=\"{}\"",png_card::encode_uri(&avatar)))?);resp},
                "json"=>{let Ok(mut c)=metadata(state,&path).and_then(|s|convert(serde_json::from_str(&s)?,d,true)) else {return Ok(status(BAD));};private_fields(&mut c);let mut buf=Vec::new();c.serialize(&mut serde_json::Serializer::with_formatter(&mut buf,serde_json::ser::PrettyFormatter::with_indent(b"    ")))?;([(header::CONTENT_TYPE,"application/json; charset=utf-8")],buf).into_response()},_=>status(BAD)}
        },_=>status(BAD),
    })
}
