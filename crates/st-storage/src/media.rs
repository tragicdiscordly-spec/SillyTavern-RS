use super::settings_secrets::{Failure, Reply, confined, field, js_string, json_error, ms, post, read_json, status, text_error, truth, worker};
use axum::{Extension, Json, Router, body::Body, extract::{Path as Param, Query, Request, State}, http::{HeaderMap, StatusCode as Code, header}, response::{Html, IntoResponse, Response}, routing::get};
use base64::Engine;
use chrono::{DateTime, Utc};
use image::{DynamicImage, ImageFormat, ImageReader, imageops::FilterType};
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest,Sha256};
use st_core::{AppState, StBody, UserContext, UserDirectories, state::{extract_form_or_json, maybe_add_firefox_cache_header}, util::{atomic_write, atomic_write_json_pretty, client_relative_path, is_valid_filename, lexical_normalize, mime_from_path, sanitize_filename, validate_upload_filename}};
use std::{collections::HashMap, fs, hash::{Hash,Hasher}, io::{self, Cursor, Read}, path::{Path,PathBuf}, time::UNIX_EPOCH};
use tokio::io::{AsyncReadExt,AsyncSeekExt,AsyncWriteExt};
use tokio_util::io::ReaderStream;
use url::Url;
use walkdir::WalkDir;

type Params=HashMap<String,String>;
fn j(v:Value)->Reply {Ok(Json(v).into_response())}
fn ok()->Reply {Ok(status(Code::OK))}
fn checked(root:&Path,p:PathBuf)->Result<PathBuf,Failure> {if confined(root,&p){Ok(p)}else{Err(Code::FORBIDDEN.into())}}
fn basename(p:&Path)->&str {p.file_name().and_then(|s|s.to_str()).unwrap_or("")}
fn stem(p:&Path)->&str {p.file_stem().and_then(|s|s.to_str()).unwrap_or("")}
fn ext(p:&Path)->&str {p.extension().and_then(|s|s.to_str()).unwrap_or("")}
fn entries(dir:&Path)->io::Result<Vec<fs::DirEntry>> {let mut rows=fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;rows.sort_by_key(|e|e.file_name());Ok(rows)}
fn media_list(dir:&Path,sort:&str,mask:i64)->io::Result<Vec<String>> {
    let mut files=Vec::new();
    for e in entries(dir)? {let p=e.path();let mime=mime_from_path(&p);let ty=match mime.split('/').next(){Some("image")=>1,Some("video")=>2,Some("audio")=>4,_=>0};if ty&mask!=0 && e.file_type()?.is_file(){files.push(p)}}
    match sort {"name"=>files.sort_by_cached_key(|p|(basename(p).to_lowercase(),basename(p).chars().map(char::is_uppercase).collect::<Vec<_>>())),"date"=>files.sort_by_cached_key(|p|p.metadata().and_then(|m|m.modified()).ok()),_=>()}
    Ok(files.iter().map(|p|basename(p).to_owned()).collect())
}
fn decode64(s:&str)->Vec<u8> {
    use base64::{alphabet,engine::{GeneralPurpose,GeneralPurposeConfig,DecodePaddingMode}};
    let mut data=s.bytes().take_while(|&b|b!=b'=').filter_map(|b|match b{b'-'=>Some(b'+'),b'_'=>Some(b'/'),b'A'..=b'Z'|b'a'..=b'z'|b'0'..=b'9'|b'+'|b'/'=>Some(b),_=>None}).collect::<Vec<_>>();
    if data.len()%4==1{data.pop();}
    GeneralPurpose::new(&alphabet::STANDARD,GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true).with_decode_padding_mode(DecodePaddingMode::Indifferent)).decode(data).unwrap_or_default()
}
fn requested_file(d:&UserDirectories,dir:&Path,name:&str)->Option<PathBuf>{
    let p=lexical_normalize(&d.root.join(name.trim_start_matches('/')));
    // Compare normalized roots even when dataRoot is relative to ./.
    let root=lexical_normalize(&d.root);let dir=lexical_normalize(dir);
    (p.starts_with(dir) && confined(&root,&p)).then_some(p)
}
fn delete_media(d:&UserDirectories,dir:&Path,b:&Value)->Reply {
    let name=field(b,"path");if name.is_empty(){return Err(text_error(Code::BAD_REQUEST,"No path specified"))}
    let p=requested_file(d,dir,name).ok_or_else(||text_error(Code::BAD_REQUEST,"Invalid path"))?;
    if !p.exists(){return Err(text_error(Code::NOT_FOUND,"File not found"))} fs::remove_file(p)?;ok()
}
fn png_bytes(img:&DynamicImage)->image::ImageResult<Vec<u8>> {let mut c=Cursor::new(Vec::new());img.write_to(&mut c,ImageFormat::Png)?;Ok(c.into_inner())}
pub fn avatars_router() -> Router<AppState> {
    Router::new().route("/get",post(|Extension(u):Extension<UserContext>|async move {Ok::<_,Failure>(Json(media_list(&u.directories.avatars,"name",1)?))}))
        .route("/upload",post(avatar_upload)).route("/delete",post(|Extension(u):Extension<UserContext>,StBody(b):StBody|async move {
            let n=field(&b,"avatar");if !is_valid_filename(n){return Err(Code::BAD_REQUEST.into())}if n.is_empty()||sanitize_filename(n)!=n{return Err(Code::FORBIDDEN.into())}
            let d=u.directories;let p=checked(&d.root,d.avatars.join(n))?;if !p.exists(){return Err(Code::NOT_FOUND.into())} fs::remove_file(p)?;invalidate_thumbnail(&d,"persona",n);j(json!({"result":"ok"}))
        }))
}
async fn avatar_upload(State(s):State<AppState>,Extension(u):Extension<UserContext>,Query(q):Query<Params>,h:HeaderMap,req:Request)->Reply {
    let (b,f)=extract_form_or_json(req).await?;let file=f.ok_or(Code::BAD_REQUEST)?;
    worker(move||{
        let invalid=||text_error(Code::BAD_REQUEST,"Is not a valid image");let n=field(&b,"overwrite_name");if !is_valid_filename(n){return Err(Code::BAD_REQUEST.into())}
        let mut img=image::load_from_memory(&file.bytes).map_err(|_|invalid())?;
        if let Some(c)=q.get("crop").and_then(|s|serde_json::from_str::<Value>(s).ok()) {
            if let [Some(x),Some(y),Some(w),Some(h)]=["x","y","width","height"].map(|k|c[k].as_f64()) {
                let (x,y,w,h)=(x.round() as u32,y.round() as u32,w.round() as u32,h.round() as u32);
                if w==0||h==0||w>img.width().saturating_sub(x)||h>img.height().saturating_sub(y){return Err(invalid())}
                img=img.crop_imm(x,y,w,h);if truth(&c["want_resize"]){img=img.resize_to_fill(512,768,FilterType::Triangle)}
            }
        }
        let d=u.directories;let filename=if n.is_empty(){format!("{}.png",Utc::now().timestamp_millis())}else{sanitize_filename(n)};
        let p=checked(&d.root,d.avatars.join(&filename))?;atomic_write(&p,&png_bytes(&img).map_err(|_|invalid())?).map_err(|_|invalid())?;
        let mut resp=Json(json!({"path":filename})).into_response();if !n.is_empty(){invalidate_thumbnail(&d,"persona",&filename);
            let pattern=s.config.get_string("cacheBuster.userAgentPattern","");if s.config.get_bool("cacheBuster.enabled",false)&&regex::RegexBuilder::new(&pattern).case_insensitive(true).build().map_or(true,|r|r.is_match(h.get(header::USER_AGENT).and_then(|v|v.to_str().ok()).unwrap_or(""))){resp.headers_mut().insert("clear-site-data",header::HeaderValue::from_static("\"cache\""));}}
        Ok(resp)
    }).await
}
fn thumb_dirs<'a>(d:&'a UserDirectories,t:&str)->Option<(&'a Path,&'a Path)> {Some(match t{"bg"=>(&d.backgrounds,&d.thumbnails_bg),"avatar"=>(&d.characters,&d.thumbnails_avatar),"persona"=>(&d.avatars,&d.thumbnails_persona),_=>return None})}
pub fn invalidate_thumbnail(dirs: &UserDirectories, thumb_type: &str, file: &str) {
    if let Some((_,dir))=thumb_dirs(dirs,thumb_type){let p=dir.join(sanitize_filename(file));if confined(&dirs.root,&p){let _=fs::remove_file(p);}}
}
fn dimensions(s:&AppState,t:&str)->(u32,u32) {
    let defaults=match t{"bg"=>(160,90),"avatar"|"persona"=>(96,144),_=>(0,0)};
    let dims=s.config.lookup_yaml(&format!("thumbnails.dimensions.{t}")).and_then(|v|v.as_sequence());
    let get=|i:usize,default|dims.and_then(|a|a.get(i)).and_then(|v|v.as_u64()).filter(|n|(1..=8192).contains(n)).map(|n|n as u32).unwrap_or(default);(get(0,defaults.0),get(1,defaults.1))
}
fn animated(data:&[u8])->bool {let head=&data[..data.len().min(200)];match image::guess_format(data){Ok(ImageFormat::Gif)=>true,Ok(ImageFormat::Png)=>head.windows(4).any(|w|w==b"acTL"),Ok(ImageFormat::WebP)=>head.windows(4).any(|w|w==b"ANIM"||w==b"ANMF"),_=>false}}
fn make_thumb(s:&AppState,t:&str,src:&Path,dst:&Path)->Option<()> {
    let data=fs::read(src).ok()?;if animated(&data){return None}let img=image::load_from_memory(&data).ok()?;let(w,h)=dimensions(s,t);
    let thumb=if t=="bg"{let area=f64::from(w)*f64::from(h);let r=f64::from(img.width())/f64::from(img.height());img.resize_exact(((area*r).sqrt().round() as u32).max(1),((area/r).sqrt().round() as u32).max(1),FilterType::Triangle)}else{img.resize_to_fill(w,h,FilterType::Triangle)};
    let data=if s.config.get_string("thumbnails.format","jpg").trim().eq_ignore_ascii_case("png"){png_bytes(&thumb).ok()?}else{let mut buf=Vec::new();image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf,s.config.get_i64("thumbnails.quality",95).clamp(1,100) as u8).encode_image(&thumb.to_rgb8()).ok()?;buf};
    atomic_write(dst,&data).ok()
}
// sendFile: stream bytes, preserve the filename-derived MIME (regardless of cache codec).
pub(super) async fn serve_file(path:&Path,h:&HeaderMap,mime:&str)->Reply {
    let mut file=tokio::fs::File::open(path).await.map_err(|e|if e.kind()==io::ErrorKind::NotFound{Failure::from(Code::NOT_FOUND)}else{e.into()})?;
    let meta=file.metadata().await?;if !meta.is_file(){return Err(Code::NOT_FOUND.into())}
    let len=meta.len();let mtime=meta.modified().unwrap_or(UNIX_EPOCH);let date=DateTime::<Utc>::from(mtime).format("%a, %d %b %Y %H:%M:%S GMT").to_string();let tag=format!("W/\"{:x}-{:x}\"",len,ms(mtime) as u64);
    let header=|key|h.get(key).and_then(|v|v.to_str().ok());
    let mut builder=Response::builder().header(header::LAST_MODIFIED,date.as_str()).header(header::ETAG,tag.as_str()).header(header::CACHE_CONTROL,"public, max-age=300, stale-while-revalidate=86400").header(header::ACCEPT_RANGES,"bytes");
    if header(header::IF_NONE_MATCH).map_or_else(||header(header::IF_MODIFIED_SINCE).and_then(|v|DateTime::parse_from_rfc2822(v).ok()).is_some_and(|v|v.timestamp()>=DateTime::<Utc>::from(mtime).timestamp()),|v|v.split(',').any(|a|a.trim()==tag||a.trim()=="*")){return Ok(builder.status(Code::NOT_MODIFIED).body(Body::empty()).map_err(|_|Code::INTERNAL_SERVER_ERROR)?)}
    let mut count=len;
    if let Some((a,b))=header(header::RANGE).and_then(|v|v.strip_prefix("bytes=")).filter(|v|!v.contains(',')).and_then(|v|v.split_once('-')).filter(|_|header(header::IF_RANGE).is_none_or(|v|v==date||v==tag)) {
        let range=if a.is_empty(){b.parse::<u64>().ok().map(|n|(len.saturating_sub(n),len.saturating_sub(1)))}else{a.parse::<u64>().ok().zip(if b.is_empty(){Some(len.saturating_sub(1))}else{b.parse().ok()})};
        if let Some((lo,hi))=range {if lo>hi||lo>=len{return Ok(builder.status(Code::RANGE_NOT_SATISFIABLE).header(header::CONTENT_RANGE,format!("bytes */{len}")).body(Body::empty()).map_err(|_|Code::INTERNAL_SERVER_ERROR)?)}let hi=hi.min(len-1);count=hi-lo+1;file.seek(io::SeekFrom::Start(lo)).await?;builder=builder.status(Code::PARTIAL_CONTENT).header(header::CONTENT_RANGE,format!("bytes {lo}-{hi}/{len}"));}
    }
    Ok(builder.header(header::CONTENT_TYPE,mime).header(header::CONTENT_LENGTH,count).body(Body::from_stream(ReaderStream::new(file.take(count)))).map_err(|_|Code::INTERNAL_SERVER_ERROR)?)
}
pub fn thumbnails_router() -> Router<AppState>{Router::new().route("/",get(thumbnail))}
async fn thumbnail(State(s):State<AppState>,Extension(u):Extension<UserContext>,Query(q):Query<Params>,headers:HeaderMap)->Reply {
    let t=q.get("type").ok_or(Code::BAD_REQUEST)?;let file=q.get("file").ok_or(Code::BAD_REQUEST)?;let d=u.directories;
    let (orig,cache)=thumb_dirs(&d,t).ok_or(Code::BAD_REQUEST)?;if sanitize_filename(file)!=*file{return Err(Code::FORBIDDEN.into())}
    let src=checked(&d.root,orig.join(file))?;let dst=checked(&d.root,cache.join(file))?;let extension=ext(&src).to_ascii_lowercase();let skip=matches!(extension.as_str(),"apng"|"mp4"|"webm"|"avi"|"mkv"|"flv"|"gif");
    let use_cache=s.config.get_bool("thumbnails.enabled",true)&&extension!="gif"&&!(skip&&q.get("animated").is_some_and(|s|s=="true"));
    let mut path=src.clone();if use_cache {if dst.is_file(){path=dst}else if !skip{let t=t.clone();let out=dst.clone();if tokio::task::spawn_blocking(move||make_thumb(&s,&t,&src,&out)).await.ok().flatten().is_some(){path=dst}}}
    let mut resp=serve_file(&path,&headers,&mime_from_path(&path)).await?;maybe_add_firefox_cache_header(&headers,resp.headers_mut());Ok(resp)
}

static INDEX_LOCKS:[Mutex<()>;32]=[const {Mutex::new(())};32];
fn index_lock(root:&Path)->parking_lot::MutexGuard<'static,()> {let mut h=std::collections::hash_map::DefaultHasher::new();root.hash(&mut h);INDEX_LOCKS[h.finish() as usize%32].lock()}
fn index(root:&Path)->Value {
    let p=root.join("image-metadata.json");let mut v=if confined(root,&p){read_json(&p)}else{None}.filter(|v|v["images"].is_object()).unwrap_or_else(||json!({"version":1,"images":{}}));
    if !v["folders"].is_array(){v["folders"]=json!([])}v
}
fn save_index(root:&Path,v:&Value)->Result<(),Failure>{atomic_write_json_pretty(&root.join("image-metadata.json"),v).map_err(|_|json_error(Code::INTERNAL_SERVER_ERROR,"Internal server error."))}
fn metadata_batch(s:&AppState,d:&UserDirectories,names:&[&str],t:&str)->Result<Value,Failure> {
    let _lock=index_lock(&d.root);let mut idx=index(&d.root);let mut results=json!({});let mut changed=false;let (w,h)=dimensions(s,t);
    for &name in names {let key=name.replace(std::path::MAIN_SEPARATOR,"/");let path=d.root.join(name);
        if !confined(&d.root,&path){results[name]=json!({"error":format!("Path \"{name}\" is outside the user data directory.")});continue}
        let missing=json!({"error":"File not found or could not process."});let Ok(stat)=path.metadata()else{results[name]=missing;continue};
        let mtime=ms(stat.modified().unwrap_or(UNIX_EPOCH));let cached=&idx["images"][&key];if cached["mtime"].as_f64()==Some(mtime){results[name]=cached.clone();continue}
        let Some((data,(iw,ih)))=fs::read(path).ok().and_then(|data|{let dims=ImageReader::new(Cursor::new(&data)).with_guessed_format().ok()?.into_dimensions().ok()?;Some((data,dims))})else{results[name]=missing;continue};
        let anim=animated(&data);let mut color="#808080".to_owned();if !anim {if let Ok(img)=image::load_from_memory(&data){let rgb=img.resize_exact(1,1,FilterType::Triangle).to_rgb8();let [r,g,b]=rgb.get_pixel(0,0).0;color=format!("#{r:02x}{g:02x}{b:02x}")}}
        let meta=json!({"hash":hex::encode(Sha256::digest(&data)),"aspectRatio":((iw as f64/ih as f64)*10000.).round()/10000.,"isAnimated":anim,"dominantColor":color,"folderIds":cached["folderIds"].as_array().cloned().unwrap_or_default(),"addedTimestamp":stat.created().map(ms).unwrap_or(mtime) as i64,"thumbnailResolution":w*h,"mtime":mtime});
        idx["images"][&key]=meta.clone();results[name]=meta;changed=true;
    }
    if changed{save_index(&d.root,&idx)?}Ok(results)
}
pub fn image_metadata_router() -> Router<AppState> {
    let mut r=Router::new();for op in ["/","/all","/cleanup","/folders/get","/folders/create","/folders/set-thumbnails","/folders/update","/folders/delete","/folders/assign","/folders/unassign"]{
        r=r.route(op,post(move|State(s):State<AppState>,Extension(u):Extension<UserContext>,StBody(b):StBody|async move {worker(move||metadata_op(&s,&u.directories,op,&b)).await}));}r
}
fn remove_id(m:&mut Value,id:&Value){if let Some(ids)=m.get_mut("folderIds").and_then(Value::as_array_mut){if let Some(i)=ids.iter().position(|v|v==id){ids.remove(i);}}}
fn metadata_op(s:&AppState,d:&UserDirectories,op:&str,b:&Value)->Reply {
    let bad=|msg|json_error(Code::BAD_REQUEST,msg);let internal=||json_error(Code::INTERNAL_SERVER_ERROR,"Internal server error.");
    if op=="/"{let t=field(b,"type");if let Some(paths)=b["paths"].as_array(){let names=paths.iter().filter_map(Value::as_str).collect::<Vec<_>>();return j(metadata_batch(s,d,&names,t)?)}
        if !truth(&b["paths"]) {let n=field(b,"path");if n.is_empty(){return Err(bad("Either \"path\" or \"paths\" is required."))}let p=d.root.join(n);if !confined(&d.root,&p){return Err(internal())}if !p.exists(){return Err(json_error(Code::NOT_FOUND,"File not found."))}
            let result=metadata_batch(s,d,&[n],t)?;if result[n].get("error").is_some(){return Err(json_error(Code::NOT_FOUND,"Could not generate metadata for file."))}return j(result[n].clone())}return Err(bad("Invalid request format."))
    }
    let _lock=index_lock(&d.root);let mut idx=index(&d.root);let mut result=json!({"ok":true});
    match op {
        "/all"=>{let prefix = if truth(&b["prefix"]) { js_string(b.get("prefix")) } else { String::new() };if prefix.is_empty(){return j(idx)}let mut images=idx["images"].take();images.as_object_mut().unwrap().retain(|k,_|k.starts_with(&prefix));return j(json!({"version":idx["version"],"images":images}))},
        "/cleanup"=>{let mut removed=Vec::new();idx["images"].as_object_mut().unwrap().retain(|n,_|{let p=d.root.join(n);let keep=confined(&d.root,&p)&&p.exists();if !keep{removed.push(n.clone())}keep});result=json!({"removed":removed,"count":removed.len()});if removed.is_empty(){return j(result)}},
        "/folders/get"=>return j(idx["folders"].take()),
        "/folders/create"=>{let name=field(b,"name");if name.is_empty(){return Err(bad("\"name\" is required."))}result=json!({"id":uuid::Uuid::new_v4().to_string(),"name":name.trim(),"thumbnailFile":""});idx["folders"].as_array_mut().unwrap().push(result.clone());},
        "/folders/set-thumbnails"=>{let updates=b["updates"].as_array().filter(|a|a.iter().all(|v|truth(&v["id"])&&v["thumbnailFile"].is_string())).ok_or_else(||bad("\"updates\" must be an array of {id, thumbnailFile}."))?;
            for v in updates{if let Some(f)=idx["folders"].as_array_mut().unwrap().iter_mut().find(|f|f["id"]==v["id"]){f["thumbnailFile"]=v["thumbnailFile"].clone()}}},
        _=>{let id=field(b,"id");if id.is_empty(){return Err(bad("\"id\" is required."))}let paths=b["paths"].as_array();if matches!(op,"/folders/assign"|"/folders/unassign")&&paths.is_none(){return Err(bad("\"paths\" array is required."))}
            let pos=idx["folders"].as_array().unwrap().iter().position(|f|f["id"]==id);if pos.is_none()&&op!="/folders/unassign"{return Err(json_error(Code::NOT_FOUND,format!("Folder '{id}' not found.")))}
            match op {"/folders/update"=>{let f=&mut idx["folders"][pos.unwrap()];for k in ["name","thumbnailFile"]{if let Some(v)=b.get(k){f[k]=v.clone()}}result=f.clone()},
                "/folders/delete"=>{idx["folders"].as_array_mut().unwrap().remove(pos.unwrap());for m in idx["images"].as_object_mut().unwrap().values_mut(){remove_id(m,&b["id"]) }},
                _=>for v in paths.unwrap(){let n=v.as_str().ok_or_else(internal)?.replace(std::path::MAIN_SEPARATOR,"/");if op=="/folders/unassign"{if let Some(m)=idx["images"].get_mut(&n){remove_id(m,&b["id"])}continue}
                    let rel=lexical_normalize(Path::new(&n));let p=d.root.join(&rel);let key=rel.to_string_lossy().replace('\\',"/");if !key.starts_with("backgrounds/")||!confined(&d.root,&p){return Err(internal())}if !p.is_file(){continue}
                    let m=&mut idx["images"][&key];if !m["folderIds"].is_array(){m["folderIds"]=json!([])}let ids=m["folderIds"].as_array_mut().unwrap();if !ids.contains(&b["id"]){ids.push(b["id"].clone())}
                }
            }
        }
    }
    save_index(&d.root,&idx)?;j(result)
}
pub fn backgrounds_router() -> Router<AppState> {
    let mut r=Router::new().route("/upload",post(|State(s):State<AppState>,Extension(u):Extension<UserContext>,req:Request|async move {
        let (_,f)=extract_form_or_json(req).await?;let f=f.ok_or(Code::BAD_REQUEST)?;worker(move||{let d=u.directories;let n=sanitize_filename(&f.original_name);atomic_write(&checked(&d.root,d.backgrounds.join(&n))?,&f.bytes)?;invalidate_thumbnail(&d,"bg",&n);let _=metadata_batch(&s,&d,&[&format!("backgrounds/{n}")],"bg");Ok(Html(n).into_response())}).await
    }));for op in ["all","folders","delete","rename"]{r=r.route(&format!("/{op}"),post(move|State(s):State<AppState>,Extension(u):Extension<UserContext>,StBody(b):StBody|async move{worker(move||background_op(op,&s,&u.directories,&b)).await}));}r
}
fn background_op(op:&str,s:&AppState,d:&UserDirectories,b:&Value)->Reply {
    if op=="all" {let files=media_list(&d.backgrounds,"name",1).map_err(|_|json_error(Code::INTERNAL_SERVER_ERROR,"Failed to fetch backgrounds"))?;let names=files.iter().map(|n|format!("backgrounds/{n}")).collect::<Vec<_>>();let keys=names.iter().map(String::as_str).collect::<Vec<_>>();let meta=metadata_batch(s,d,&keys,"bg")?;let(w,h)=dimensions(s,"bg");let images=files.iter().zip(keys).map(|(n,k)|json!({"filename":n,"isAnimated":meta[k]["isAnimated"].as_bool().unwrap_or(false)})).collect::<Vec<_>>();return j(json!({"images":images,"config":{"width":w,"height":h}}))}
    let _lock=index_lock(&d.root);let mut idx=index(&d.root);
    if op=="folders"{let mut map=json!({});for(k,v)in idx["images"].as_object().unwrap(){if v["folderIds"].as_array().is_some_and(|a|!a.is_empty()){map[k.rsplit('/').next().unwrap_or(k)]=v["folderIds"].clone()}}return j(json!({"folders":idx["folders"],"imageFolderMap":map}))}
    let old=field(b,if op=="delete"{"bg"}else{"old_bg"});let name=sanitize_filename(old);if op=="delete"{if !is_valid_filename(old){return Err(Code::BAD_REQUEST.into())}if old!=name{return Err(Code::FORBIDDEN.into())}}
    let from=checked(&d.root,d.backgrounds.join(&name))?;if !from.is_file(){return Err(Code::BAD_REQUEST.into())}let new=sanitize_filename(field(b,"new_bg"));
    if op=="rename"{let to=checked(&d.root,d.backgrounds.join(&new))?;if to.exists()||new.is_empty(){return Err(Code::BAD_REQUEST.into())}fs::copy(&from,to)?;}fs::remove_file(from)?;invalidate_thumbnail(d,"bg",&name);
    if let Some(meta)=idx["images"].as_object_mut().unwrap().remove(&format!("backgrounds/{name}")){if op=="rename"{idx["images"][format!("backgrounds/{new}")]=meta}for f in idx["folders"].as_array_mut().unwrap(){if f["thumbnailFile"]==name{f["thumbnailFile"]=json!(if op=="rename"{new.as_str()}else{""})}}let _=save_index(&d.root,&idx);}
    Ok(Html("ok").into_response())
}

fn sprite_dir(d:&UserDirectories,n:&str)->Result<PathBuf,Failure>{let mut p=d.characters.clone();for comp in n.split('/').take(2){let part=sanitize_filename(comp);if part.is_empty(){return Err(Code::BAD_REQUEST.into())}p.push(part)}checked(&d.root,p)}
fn unlink_stem(dir:&Path,label:&str)->io::Result<()> {for e in entries(dir)?{if stem(&e.path())==label{fs::remove_file(e.path())?}}Ok(())}
pub fn sprites_router() -> Router<AppState> {
    Router::new().route("/get",get(|Extension(u):Extension<UserContext>,Query(q):Query<Params>|async move {
        let n=q.get("name").map_or("undefined",String::as_str);let mut out=Vec::new();if let Ok(dir)=sprite_dir(&u.directories,n){for file in media_list(&dir,"",1).unwrap_or_default(){let path=dir.join(&file);let base=stem(&path).to_lowercase();let label=base.char_indices().skip(1).find(|&(_,c)|matches!(c,'-'|'.'|'\\')).map_or(base.as_str(),|(i,_)|&base[..i]);let ts=path.metadata().and_then(|m|m.modified()).ok().map_or_else(String::new,|m|format!("?t={}",DateTime::<Utc>::from(m).format("%Y%m%d%H%M%S")));out.push(json!({"label":label,"path":format!("/characters/{n}/{file}{ts}")}));}}Json(out)
    })).route("/delete",post(|Extension(u):Extension<UserContext>,StBody(b):StBody|async move {
        let n=b["name"].as_str().unwrap_or("undefined");let label=b["spriteName"].as_str().filter(|s|!s.is_empty()).unwrap_or(field(&b,"label"));if n.is_empty()||label.is_empty(){return Err(Code::BAD_REQUEST.into())}let dir=sprite_dir(&u.directories,n).map_err(|_|Code::NOT_FOUND)?;if !dir.is_dir(){return Err(Code::NOT_FOUND.into())}unlink_stem(&dir,label)?;ok()
    })).route("/upload",post(sprite_upload::<false>)).route("/upload-zip",post(sprite_upload::<true>))
}
async fn sprite_upload<const ZIP:bool>(Extension(u):Extension<UserContext>,req:Request)->Reply {
    let (b,f)=extract_form_or_json(req).await?;let file=f.ok_or(Code::BAD_REQUEST)?;
    worker(move||{let dir=sprite_dir(&u.directories,b["name"].as_str().unwrap_or("undefined"))?;let label=field(&b,"label");if !ZIP&&label.is_empty(){return Err(Code::BAD_REQUEST.into())}if dir.exists()&&!dir.is_dir(){return Err(Code::NOT_FOUND.into())}fs::create_dir_all(&dir)?;
        if ZIP {let mut zip=zip::ZipArchive::new(Cursor::new(&file.bytes)).map_err(|_|Code::INTERNAL_SERVER_ERROR)?;let mut existing=entries(&dir)?;let mut count=0;let mut remaining=500u64*1024*1024;
            for i in 0..zip.len(){let f=zip.by_index(i).map_err(|_|Code::INTERNAL_SERVER_ERROR)?;let path=f.name().replace('\\',"/");if f.is_dir()||path.starts_with("__MACOSX")||!mime_from_path(Path::new(&path)).starts_with("image/"){continue}let n=sanitize_filename(basename(Path::new(&path)));if n.is_empty(){continue}if f.size()>remaining{return Err(Code::PAYLOAD_TOO_LARGE.into())}let mut data=Vec::new();f.take(remaining+1).read_to_end(&mut data)?;remaining=remaining.checked_sub(data.len() as u64).ok_or(Code::PAYLOAD_TOO_LARGE)?;
                if let Some(i)=existing.iter().position(|e|stem(&e.path())==stem(Path::new(&n))){fs::remove_file(existing.remove(i).path())?}atomic_write(&dir.join(n),&data)?;count+=1;
            }return j(json!({"ok":true,"count":count}))}
        let name=b["spriteName"].as_str().filter(|s|!s.is_empty()).unwrap_or(label);let extension=ext(Path::new(&file.original_name));let n=if extension.is_empty(){name.to_owned()}else{format!("{name}.{extension}")};unlink_stem(&dir,name)?;atomic_write(&dir.join(sanitize_filename(&n)),&file.bytes)?;j(json!({"ok":true}))
    }).await
}
pub fn images_router() -> Router<AppState> {
    Router::new().route("/upload",post(|Extension(u):Extension<UserContext>,StBody(b):StBody|async move {worker(move||{
        let bad=|msg|json_error(Code::BAD_REQUEST,msg);if !truth(&b){return Err(bad("No data provided"))}let input=field(&b,"image");if input.is_empty(){return Err(bad("No image data provided"))}let format=field(&b,"format");if !matches!(format,"bmp"|"png"|"jpg"|"webp"|"jpeg"|"jfif"|"gif"|"mp4"|"avi"|"mov"|"wmv"|"flv"|"webm"|"3gp"|"mkv"|"mpg"|"mp3"|"wav"|"ogg"|"flac"|"aac"|"m4a"|"aiff"){return Err(bad("Invalid image format"))}
        let name=field(&b,"filename");let base=if name.is_empty(){Utc::now().timestamp_millis().to_string()}else{name.rsplit_once('.').filter(|(_,s)|!s.is_empty()).map_or(name,|(s,_)|s).to_owned()};let d=u.directories;let p=checked(&d.root,d.user_images.join(sanitize_filename(field(&b,"ch_name"))).join(sanitize_filename(&format!("{base}.{format}"))))?;
        atomic_write(&p,&decode64(input)).map_err(|_|json_error(Code::INTERNAL_SERVER_ERROR,"Failed to save the image"))?;j(json!({"path":client_relative_path(&d.root,&p)}))}).await
    })).route("/list",post(|Extension(u):Extension<UserContext>,StBody(b):StBody|async move {image_list(&u.directories,&b,None)}))
        .route("/list/{folder}",post(|Extension(u):Extension<UserContext>,Param(n):Param<String>,StBody(b):StBody|async move {image_list(&u.directories,&b,Some(&n))}))
        .route("/delete",post(|Extension(u):Extension<UserContext>,StBody(b):StBody|async move {delete_media(&u.directories,&u.directories.user_images,&b)}))
        .route("/folders",post(|Extension(u):Extension<UserContext>|async move {let dir=u.directories.user_images;let dirs=fs::create_dir_all(&dir).and_then(|_|entries(&dir)).map_err(|_|json_error(Code::INTERNAL_SERVER_ERROR,"Unable to retrieve folders"))?;j(json!(dirs.into_iter().filter(|e|e.file_type().is_ok_and(|t|t.is_dir())).map(|e|e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>()))}))
}
fn image_list(d:&UserDirectories,b:&Value,param:Option<&str>)->Reply {
    let n=field(b,"folder");if param.is_some()&&!n.is_empty(){return Err(json_error(Code::BAD_REQUEST,"Folder specified in both URL and body"))}let n=param.unwrap_or(n);if n.is_empty(){return Err(json_error(Code::BAD_REQUEST,"No folder specified"))}let dir=checked(&d.root,d.user_images.join(sanitize_filename(n)))?;
    let mask=if b["type"].is_null(){1}else{b["type"].as_i64().or_else(||field(b,"type").parse().ok()).unwrap_or(0)};
    let mut files=fs::create_dir_all(&dir).and_then(|_|media_list(&dir,b["sortField"].as_str().unwrap_or("date"),mask)).map_err(|_|json_error(Code::INTERNAL_SERVER_ERROR,"Unable to retrieve files"))?;if b["sortOrder"]=="desc"{files.reverse()}j(json!(files))
}
pub fn files_router() -> Router<AppState> {
    Router::new().route("/sanitize-filename",post(|StBody(b):StBody|async move {let name = js_string(b.get("fileName"));if name.is_empty(){return Err(text_error(Code::BAD_REQUEST,"No fileName specified"))}j(json!({"fileName":sanitize_filename(&name)}))}))
        .route("/delete",post(|Extension(u):Extension<UserContext>,StBody(b):StBody|async move {delete_media(&u.directories,&u.directories.files,&b)}))
        .route("/verify",post(|Extension(u):Extension<UserContext>,StBody(b):StBody|async move {let urls=b["urls"].as_array().ok_or_else(||text_error(Code::BAD_REQUEST,"No URLs specified"))?;let d=u.directories;let mut v=json!({});for n in urls.iter().filter_map(Value::as_str){if let Some(p)=requested_file(&d,&d.files,n){v[n]=json!(p.exists())}}j(v)}))
        .route("/upload",post(|Extension(u):Extension<UserContext>,StBody(b):StBody|async move {worker(move||{let bad=|m|text_error(Code::BAD_REQUEST,m);let n=field(&b,"name");let data=field(&b,"data");if n.is_empty(){return Err(bad("No upload name specified"))}if data.is_empty(){return Err(bad("No upload data specified"))}validate_upload_filename(n).map_err(bad)?;let d=u.directories;let p=checked(&d.root,d.files.join(n))?;atomic_write(&p,&decode64(data))?;j(json!({"path":client_relative_path(&d.root,&p)}))}).await}))
}
const CATEGORIES:[&str;7]=["bgm","ambient","blip","live2d","vrm","character","temp"];
fn ensure_assets(d:&UserDirectories)->Result<(),Failure>{for cat in CATEGORIES{let p=checked(&d.root,d.assets.join(cat))?;if p.exists()&&!p.is_dir(){fs::remove_file(&p)?}fs::create_dir_all(p)?;}Ok(())}
fn asset_path(d:&UserDirectories,b:&Value)->Result<PathBuf,Failure>{let c=field(b,"category");if !CATEGORIES.contains(&c){return Err(Code::BAD_REQUEST.into())}let n=field(b,"filename");validate_upload_filename(n).map_err(|m|text_error(Code::BAD_REQUEST,m))?;checked(&d.root,d.assets.join(c).join(n))}
fn asset_tree(root:&Path,dir:&Path,live2d:bool)->Value{json!(WalkDir::new(dir).follow_root_links(false).sort_by_file_name().into_iter().flatten().filter(|e|e.file_type().is_file()).map(|e|client_relative_path(root,e.path())).filter(|p|if live2d{p.contains("model")&&p.ends_with(".json")}else{!p.ends_with(".placeholder")}).collect::<Vec<_>>())}
pub fn assets_router() -> Router<AppState> {
    Router::new().route("/get",post(|Extension(u):Extension<UserContext>|async move {let d=u.directories;let mut out=json!({});if d.assets.is_dir()&&ensure_assets(&d).is_ok(){for e in entries(&d.assets).unwrap_or_default(){if !e.file_type().is_ok_and(|t|t.is_dir()){continue}let p=e.path();let cat=basename(&p);out[cat]=match cat{"temp"=>continue,"live2d"=>asset_tree(&d.root,&p,true),"vrm"=>json!({"model":asset_tree(&d.root,&p.join("model"),false),"animation":asset_tree(&d.root,&p.join("animation"),false)}),_=>json!(entries(&p).unwrap_or_default().iter().filter(|e|e.file_name()!=".placeholder").map(|e|format!("assets/{cat}/{}",basename(&e.path()))).collect::<Vec<_>>())}}}Json(out)}))
        .route("/delete",post(|Extension(u):Extension<UserContext>,StBody(b):StBody|async move {let p=asset_path(&u.directories,&b)?;if !p.exists(){return Err(Code::BAD_REQUEST.into())}fs::remove_file(p)?;ok()}))
        .route("/download",post(download_asset)).route("/character",post(|Extension(u):Extension<UserContext>,Query(q):Query<Params>|async move {
            let n=sanitize_filename(q.get("name").ok_or(Code::BAD_REQUEST)?);let cat=q.get("category").filter(|c|CATEGORIES.contains(&c.as_str())).ok_or(Code::BAD_REQUEST)?;let d=u.directories;let dir=checked(&d.root,d.characters.join(&n).join(cat))?;let mut out=Vec::new();if dir.is_dir(){for e in entries(&dir)? {let p=e.path();if cat=="live2d"{if e.file_type()?.is_dir(){for f in entries(&p)?{let path=f.path();if basename(&path).contains("model")&&basename(&path).ends_with(".json"){out.push(path.strip_prefix(&d.root).unwrap_or(&path).to_string_lossy().into_owned())}}}}else if basename(&p)!=".placeholder"{out.push(client_relative_path(&d.root,&p))}}}j(json!(out))}))
}
pub(super) fn allowed_host(s:&AppState,url:&Url)->bool {url.host_str().is_some_and(|h|s.config.get_string_vec("whitelistImportDomains",Vec::new()).iter().any(|v|v==h))}
// Never let an automatic redirect escape the import domain whitelist.
pub(super) async fn allowed_get(s:&AppState,mut url:Url)->Result<reqwest::Response,Failure> {
    for _ in 0..=10 {if !matches!(url.scheme(),"http"|"https")||!allowed_host(s,&url){return Err(Code::NOT_FOUND.into())}let res=s.untrusted_http_client.get(url.clone()).send().await.map_err(|_|Code::INTERNAL_SERVER_ERROR)?;
        if !res.status().is_redirection(){return Ok(res)}url=url.join(res.headers().get(header::LOCATION).and_then(|v|v.to_str().ok()).ok_or(Code::INTERNAL_SERVER_ERROR)?).map_err(|_|Code::INTERNAL_SERVER_ERROR)?;
    }Err(Code::INTERNAL_SERVER_ERROR.into())
}
async fn download_asset(State(s):State<AppState>,Extension(u):Extension<UserContext>,StBody(b):StBody)->Reply {
    let url=Url::parse(field(&b,"url")).map_err(|_|Code::BAD_REQUEST)?;if !allowed_host(&s,&url){return Err(Code::NOT_FOUND.into())}let d=u.directories;let dst=asset_path(&d,&b)?;ensure_assets(&d)?;
    let mut res=allowed_get(&s,url).await?.error_for_status().map_err(|_|Code::INTERNAL_SERVER_ERROR)?;let tmp=d.assets.join("temp").join(format!(".{}.tmp",uuid::Uuid::new_v4()));
    struct Temp(PathBuf);impl Drop for Temp{fn drop(&mut self){let _=fs::remove_file(&self.0);}}
    let output=tokio::fs::OpenOptions::new().write(true).create_new(true).open(&tmp).await?;let _cleanup=Temp(tmp.clone());let mut file=output;while let Some(chunk)=res.chunk().await.map_err(|_|Code::INTERNAL_SERVER_ERROR)?{file.write_all(&chunk).await?}file.flush().await?;drop(file);
    if b["category"]=="character"{let bytes=tokio::fs::read(&tmp).await?;return Ok(([(header::CONTENT_TYPE,mime_from_path(&dst))],bytes).into_response())}if b["category"]!="temp"{tokio::fs::rename(tmp,dst).await?}ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_base64_matches_node_padding_and_url_alphabet() {
        assert_eq!(decode64("Zm 9v\n"), b"foo");
        assert_eq!(decode64("_-4"), vec![255, 238]);
        assert_eq!(decode64("Zg==ignored"), b"f");
    }

    #[test]
    fn attachment_urls_are_confined_by_component_not_prefix() {
        let d = UserDirectories::for_handle(&std::env::temp_dir(), "media-fixture");
        assert_eq!(requested_file(&d, &d.files, "/user/files/one.txt"), Some(d.files.join("one.txt")));
        assert!(requested_file(&d, &d.files, "/user/files-other/one.txt").is_none());
        assert!(requested_file(&d, &d.files, "/user/files/../../secrets.json").is_none());
    }

    #[test]
    fn animation_sniff_stops_at_byte_200() {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.resize(196, 0);
        data.extend_from_slice(b"acTL");
        assert!(animated(&data));
        data.insert(196, 0);
        assert!(!animated(&data));
    }
}
