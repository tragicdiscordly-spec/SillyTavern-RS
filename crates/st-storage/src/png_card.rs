use std::{collections::HashMap, fs, io::{Cursor, Read}, path::{Path, PathBuf}, sync::LazyLock};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use image::{ImageFormat, imageops::FilterType};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use st_core::{UserDirectories, util::{atomic_write, client_relative_path, humanized_date_time, normalize_zip_entry_path, sanitize_filename, sanitize_filename_with}};
use zip::ZipArchive;

use crate::{characters::{hoist, private_fields, unique_stem}, groups_worldinfo::{confined, ext, files, iso, js_string, stem, truthy}};

#[derive(Debug, Clone, Deserialize)]
pub struct CropRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

fn chunks<'a>(png: &'a [u8], mut visit: impl FnMut(&'a [u8], &'a [u8], &'a [u8]) -> Result<()>) -> Result<()> {
    let mut rest = png.strip_prefix(PNG).context("Invalid PNG signature")?;
    loop {
        let head = rest.get(..8).context("Truncated PNG chunk")?;
        let len = u32::from_be_bytes(head[..4].try_into()?) as usize;
        let chunk = rest.get(..len.checked_add(12).context("PNG length overflow")?).context("Truncated PNG payload")?;
        let crc = &chunk[8 + len..];
        ensure!(crc == crc32fast::hash(&chunk[4..8 + len]).to_be_bytes(), "Invalid PNG CRC");
        visit(&head[4..], &chunk[8..8 + len], chunk)?;
        if &head[4..] == b"IEND" { ensure!(len == 0, "Invalid IEND"); return Ok(()); }
        rest = &rest[chunk.len()..];
    }
}

fn card_text<'a>(kind: &[u8], payload: &'a [u8]) -> Option<(bool, &'a [u8])> {
    if kind != b"tEXt" { return None; }
    let n = payload.iter().position(|b| *b == 0)?;
    let key = &payload[..n];
    let v3 = key.eq_ignore_ascii_case(b"ccv3");
    (v3 || key.eq_ignore_ascii_case(b"chara")).then_some((v3, &payload[n+1..]))
}

pub fn parse_png_card(bytes: &[u8]) -> Result<String> {
    let mut found = [None, None];
    chunks(bytes, |kind, data, _| {
        if let Some((v3, text)) = card_text(kind, data) { found[v3 as usize].get_or_insert(text); }
        Ok(())
    })?;
    let encoded = found[1].take().or_else(|| found[0].take()).context("No PNG metadata.")?;
    Ok(String::from_utf8_lossy(&decode_base64(encoded)).into_owned())
}

/// Fast seek-based PNG card reader: skips IDAT/pixel chunks without reading them into RAM.
pub fn parse_png_card_file(path: &Path) -> Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = fs::File::open(path)?;
    let mut sig = [0u8; 8];
    f.read_exact(&mut sig)?;
    ensure!(sig == PNG, "Invalid PNG signature");
    let mut found: [Option<Vec<u8>>; 2] = [None, None];
    let mut head = [0u8; 8];
    while f.read_exact(&mut head).is_ok() {
        let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as u64;
        let kind = &head[4..8];
        if kind == b"tEXt" && len <= 64 * 1024 * 1024 {
            let mut buf = vec![0u8; len as usize];
            f.read_exact(&mut buf)?;
            let mut crc = [0u8; 4];
            f.read_exact(&mut crc)?;
            if let Some((v3, text)) = card_text(kind, &buf) {
                if found[v3 as usize].is_none() {
                    found[v3 as usize] = Some(text.to_vec());
                }
            }
        } else if kind == b"IEND" {
            break;
        } else {
            f.seek(SeekFrom::Current((len + 4) as i64))?;
        }
    }
    let encoded = found[1].take().or_else(|| found[0].take()).context("No PNG metadata.")?;
    Ok(String::from_utf8_lossy(&decode_base64(&encoded)).into_owned())
}

// Buffer.from(s, 'base64') also accepts the URL alphabet, missing padding and whitespace.
pub(crate) fn decode_base64(encoded: &[u8]) -> Vec<u8> {
    let mut s: Vec<_> = encoded.iter().copied().take_while(|b| *b != b'=').filter_map(|b| match b {
        b'-' => Some(b'+'), b'_' => Some(b'/'), b'+' | b'/' => Some(b), b if b.is_ascii_alphanumeric() => Some(b), _ => None,
    }).collect();
    if s.len() % 4 == 1 { s.pop(); }
    let config = base64::engine::general_purpose::GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent);
    base64::engine::general_purpose::GeneralPurpose::new(&base64::alphabet::STANDARD, config).decode(s).unwrap_or_default()
}

pub fn write_png_card(png_bytes: &[u8], card_json_str: &str) -> Result<Vec<u8>> {
    let mut out = PNG.to_vec();
    chunks(png_bytes, |kind, data, raw| {
        if card_text(kind, data).is_some() { return Ok(()); }
        if kind == b"IEND" {
            let mut add = |keyword: &[u8], text: &str| -> Result<()> {
                let encoded = STANDARD.encode(text);
                out.extend_from_slice(&u32::try_from(keyword.len() + 1 + encoded.len())?.to_be_bytes());
                let start = out.len(); out.extend_from_slice(b"tEXt"); out.extend_from_slice(keyword); out.push(0);
                out.extend_from_slice(encoded.as_bytes());
                out.extend_from_slice(&crc32fast::hash(&out[start..]).to_be_bytes()); Ok(())
            };
            add(b"chara", card_json_str)?;
            if let Ok(mut card) = serde_json::from_str::<Value>(card_json_str) {
                if card.is_object() { card["spec"] = json!("chara_card_v3"); card["spec_version"] = json!("3.0"); }
                if card.is_object() || card.is_array() { add(b"ccv3", &card.to_string())?; }
            }
        }
        out.extend_from_slice(raw); Ok(())
    })?;
    Ok(out)
}

pub fn encode_avatar_png(img_bytes: &[u8], crop: Option<CropRect>, want_resize: bool) -> Result<Vec<u8>> {
    let mut img = match image::load_from_memory(img_bytes) {
        Ok(img) => img,
        Err(e) => {
            let mut animated = false;
            if img_bytes.starts_with(PNG) && chunks(img_bytes, |k, _, _| { animated |= k == b"acTL"; Ok(()) }).is_ok() && animated { return Ok(img_bytes.to_vec()); }
            return Err(e.into());
        }
    };
    if let Some(c) = crop {
        let (x,y,w,h) = (c.x.round() as u32, c.y.round() as u32, c.width.round() as u32, c.height.round() as u32);
        ensure!(c.x >= 0. && c.y >= 0. && w > 0 && h > 0 && x.checked_add(w).is_some_and(|end| end <= img.width()) && y.checked_add(h).is_some_and(|end| end <= img.height()), "Invalid crop rectangle");
        img = img.crop_imm(x,y,w,h);
    }
    if want_resize { img = img.resize_to_fill(512, 768, FilterType::Triangle); }
    let mut out = Cursor::new(Vec::new()); img.write_to(&mut out, ImageFormat::Png)?; Ok(out.into_inner())
}

pub(crate) const BASIC: [&str; 6] = ["name","description","personality","scenario","first_mes","mes_example"];

fn js_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN, Some(Value::Bool(b)) => u8::from(*b) as f64, Some(Value::Null) => 0.,
        Some(v) => { let s = js_string(v); let s = s.trim(); if s.is_empty() { return 0.; }
            for (p,radix) in [("0x",16),("0X",16),("0b",2),("0B",2),("0o",8),("0O",8)] {
                if let Some(n) = s.strip_prefix(p) {return u64::from_str_radix(n,radix).map(|n|n as f64).unwrap_or(f64::NAN);}
            }
            if s.eq_ignore_ascii_case("inf") || s.eq_ignore_ascii_case("+inf") || s.eq_ignore_ascii_case("-inf") {f64::NAN} else {s.parse().unwrap_or(f64::NAN)} }
    }
}

pub fn validate_tavern_card(card: &Value) -> Result<(), String> {
    if BASIC.iter().all(|k| card.get(*k).is_some()) { return Ok(()); }
    let d = &card["data"];
    let object = |v: &Value| v.is_object() || v.is_array() || v.is_null();
    let book = &d["character_book"];
    if card["spec"] == "chara_card_v2" && card["spec_version"] == "2.0" && BASIC.iter().chain(
        ["creator_notes","system_prompt","post_history_instructions","alternate_greetings","tags","creator","character_version","extensions"].iter()).all(|k| d.get(*k).is_some())
        && d["alternate_greetings"].is_array() && d["tags"].is_array() && object(&d["extensions"])
        && (!truthy(book) || book.get("extensions").is_some_and(object) && book["entries"].is_array()) { return Ok(()); }
    if card["spec"] != "chara_card_v3" { return Err("spec".into()); }
    let n = js_number(card.get("spec_version"));
    if n < 3. || n >= 4. { return Err("spec_version".into()); }
    if !(d.is_object() || d.is_array()) { return Err("No tavern card data found".into()); }
    Ok(())
}

type Archive<'a> = ZipArchive<Cursor<&'a [u8]>>;
fn member(zip: &mut Archive<'_>, path: &str, suffix: bool) -> Result<Vec<u8>> {
    let path = normalize_zip_entry_path(path).context("Invalid ZIP path")?;
    let name = zip.file_names().find(|s| !s.ends_with('/') && !s.starts_with("__MACOSX") && normalize_zip_entry_path(s).is_some_and(|n| if suffix { n.ends_with(&path) } else { n == path })).context("Missing ZIP entry")?.to_owned();
    let file = zip.by_name(&name)?;
    const LIMIT: u64 = 512 << 20;
    ensure!(!file.is_dir() && file.size() <= LIMIT, "Invalid ZIP entry size");
    let mut out = Vec::new(); file.take(LIMIT+1).read_to_end(&mut out)?; ensure!(out.len() as u64 <= LIMIT, "Oversize ZIP entry"); Ok(out)
}
fn doc(zip: &mut Archive<'_>, path: &str) -> Result<Value> { Ok(serde_json::from_slice(&member(zip,path,true)?)?) }
fn array(v: &Value) -> &[Value] { v.as_array().map(Vec::as_slice).unwrap_or_default() }
fn text(v: &Value) -> &str { v.as_str().unwrap_or_default() }
fn image_ext(s: &str) -> bool { matches!(s,"png"|"jpg"|"jpeg"|"webp"|"gif"|"apng"|"avif"|"bmp"|"jfif") }
const DEFAULT: &str = "public/img/ai4.png";

pub fn import_charx(bytes: &[u8], dirs: &UserDirectories, preserved_name: Option<&str>) -> Result<(Value, Vec<u8>)> {
    import_charx_at(bytes, dirs, preserved_name, Path::new(DEFAULT))
}

pub(crate) fn import_charx_at(bytes: &[u8], dirs: &UserDirectories, _preserved_name: Option<&str>, default: &Path) -> Result<(Value, Vec<u8>)> {
    let offset = bytes.windows(4).position(|w| w == b"PK\x03\x04").unwrap_or(0);
    let mut zip = Archive::new(Cursor::new(&bytes[offset..]))?;
    let mut card = doc(&mut zip, "card.json")?;
    ensure!(card.get("spec").is_some(), "Missing CharX spec");
    let name = sanitize_filename(card["data"]["name"].as_str().filter(|s| !s.is_empty()).or(card["name"].as_str()).unwrap_or_default());
    ensure!(!name.is_empty(), "Missing character name");
    if card["data"].is_object() { card["data"]["name"] = json!(name); }
    card["name"] = json!(name); hoist(&mut card); private_fields(&mut card);
    card["create_date"] = json!(iso(chrono::Utc::now().timestamp_millis()));
    let mut icon = None; let mut main = false;
    for (i,a) in array(&card["data"]["assets"]).iter().enumerate() {
        let uri = text(&a["uri"]).trim();
        let Some(prefix) = ["embeded://", "embedded://", "__asset:"].into_iter().find(|p| uri.get(..p.len()).is_some_and(|s| s.eq_ignore_ascii_case(p))) else { continue };
        let Some(path) = normalize_zip_entry_path(&uri[prefix.len()..]) else { continue };
        let mut extension = text(&a["ext"]).trim().trim_start_matches('.').to_ascii_lowercase();
        if extension.is_empty() { extension = ext(Path::new(&path)).to_ascii_lowercase(); }
        if !image_ext(&extension) { continue; }
        let label = text(&a["name"]); let kind = text(&a["type"]).to_ascii_lowercase();
        if kind == "icon" {
            if icon.is_none() || !main && label.eq_ignore_ascii_case("main") { icon = Some(path); main = label.eq_ignore_ascii_case("main"); }
            continue;
        }
        if kind == "user_icon" { continue; }
        let (category, dir, separator) = match kind.as_str() {
            "emotion"|"expression" => ("sprite", dirs.characters.join(&name), "-"),
            "background" => ("background", dirs.characters.join(&name).join("backgrounds"), "_"),
            _ => ("misc", dirs.user_images.join(&name), "_"),
        };
        let label = label.to_ascii_lowercase();
        let label = label.rsplit_once('.').filter(|(_,e)| image_ext(e)).map_or(label.as_str(), |(s,_)| s);
        let mut base = sanitize_filename(&label.split(|c: char| !c.is_ascii_alphanumeric()).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(separator));
        if base.is_empty() { base = format!("{category}-{i}"); }
        if !confined(&dirs.root,&dir) {continue;}
        let Ok(data) = member(&mut zip,&path,false) else { continue };
        if category != "misc" { for p in files(&dir).unwrap_or_default() { if stem(&p) == base { let _ = fs::remove_file(p); } } }
        if let Err(e) = atomic_write(&dir.join(format!("{base}.{extension}")),&data) { tracing::warn!(%e, "cannot store CharX asset"); }
    }
    let avatar = icon.and_then(|p| member(&mut zip,&p,false).ok()).map_or_else(||fs::read(default),Ok)?;
    Ok((card, avatar))
}

fn macros(v: &Value) -> String {
    static TOKENS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)#\{(user|character)\}:|\{(user|character)\}").unwrap());
    let s = text(v);
    TOKENS.replace_all(s, |c: &regex::Captures<'_>| {
        let m = c.get(0).unwrap();
        if c.get(1).is_none() && s[m.end()..].starts_with('}') { return m.as_str().to_owned(); }
        let role = if c.get(1).or(c.get(2)).unwrap().as_str().eq_ignore_ascii_case("user") {"{{user}}"} else {"{{char}}"};
        if c.get(1).is_some() {format!("{role}:")} else {role.into()}
    }).into_owned()
}
fn examples(s: &Value) -> String {
    array(&s["exampleMessages"]).iter().filter(|e|truthy(&e["text"])).map(|e|format!("<START>\n{}\n",macros(&e["text"]))).collect::<String>().trim_end().into()
}
fn unique_asset(dir: &Path, base: &str, source: &str) -> Result<PathBuf> {
    let extension = sanitize_filename(ext(Path::new(source)));
    let extension = if extension.is_empty() {"png"} else {&extension};
    (1..=1000).map(|i|dir.join(format!("{base} ({i}).{extension}"))).find(|p| !p.exists()).context("No available asset filename")
}
pub(crate) fn encode_uri(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() { if b.is_ascii_alphanumeric() || b"-_.!~*'();/?:@&=+$,#".contains(&b) { out.push(b as char); } else { use std::fmt::Write; let _ = write!(out,"%{b:02X}"); } }
    out
}

fn byaf_chat(s: &Value, user: &str, name: &str, bg: &str) -> Result<String> {
    let mut settings = json!({"model":"","temperature":1.2,"top_k":40,"top_p":0.9,"min_p":0.1,"min_p_enabled":true,"repeat_penalty":1.05,"repeat_penalty_tokens":256,"by_prompt_template":"general","grammar":null});
    for (from,to) in [("model","model"),("temperature","temperature"),("topK","top_k"),("topP","top_p"),("minP","min_p"),("minPEnabled","min_p_enabled"),("repeatPenalty","repeat_penalty"),("repeatLastN","repeat_penalty_tokens"),("promptTemplate","by_prompt_template"),("grammar","grammar")] {
        if !s[from].is_null() { settings[to] = s[from].clone(); }
    }
    let mut records = vec![json!({"user_name":"unused","character_name":"unused","chat_metadata":{
        "scenario":text(&s["narrative"]),"mes_example":examples(s),"system_prompt":macros(&s["formattingInstructions"]),
        "mes_examples_optional":s["canDeleteExampleMessages"].as_bool().unwrap_or(false),"byaf_model_settings":settings,
        "chat_backgrounds":if bg.is_empty() {json!([])} else {json!([bg])},"custom_background":if bg.is_empty() {String::new()} else {format!("url(\"{}\")",encode_uri(bg))}}})];
    let msgs = array(&s["messages"]);
    if truthy(&s["firstMessages"][0]["text"]) {
        let mut m = json!({"name":name,"is_user":false,"mes":s["firstMessages"][0]["text"]});
        if s["messages"].is_array() && msgs.is_empty() { m["send_date"] = json!(iso(chrono::Utc::now().timestamp_millis())); }
        else if let Some(date) = msgs.iter().find_map(|m|m.get("createdAt")) {m["send_date"]=date.clone();}
        records.push(m);
    }
    let humans: Vec<_> = msgs.iter().filter(|m| m["type"] == "human").collect();
    let bots: Vec<_> = msgs.iter().filter(|m| m["type"] == "ai").collect();
    let ordered: Vec<_> = if humans.len()==bots.len() {humans.into_iter().zip(bots).flat_map(|(a,b)|[a,b]).collect()} else {msgs.iter().collect()};
    for m in ordered {
        let human = m["type"] == "human";
        let outputs = array(&m["outputs"]);
        let time = |o: &Value| o["activeTimestamp"].as_i64().or_else(||chrono::DateTime::parse_from_rfc3339(text(&o["activeTimestamp"])).ok().map(|d|d.timestamp_millis())).unwrap_or_default();
        let selected = if human {m} else {outputs.iter().reduce(|a,b|if time(a)>=time(b) {a} else {b}).context("Missing BYAF outputs")?};
        let mut rec = json!({"name":if human {user} else {name},"is_user":human,"send_date":js_number(selected.get("createdAt"))});
        if let Some(v) = selected.get("text") { rec["mes"] = v.clone(); }
        if !human { rec["swipes"] = json!(outputs.iter().map(|o| &o["text"]).collect::<Vec<_>>()); rec["swipe_id"] = json!(outputs.iter().position(|o|o["text"]==selected["text"])); }
        records.push(rec);
    }
    Ok(records.iter().map(Value::to_string).collect::<Vec<_>>().join("\n"))
}

pub fn import_byaf(bytes: &[u8], dirs: &UserDirectories, preserved_name: Option<&str>, user_name: &str) -> Result<(Value, Vec<u8>)> {
    import_byaf_at(bytes,dirs,preserved_name,user_name,Path::new(DEFAULT))
}

pub(crate) fn import_byaf_at(bytes: &[u8], dirs: &UserDirectories, preserved_name: Option<&str>, user_name: &str, default: &Path) -> Result<(Value, Vec<u8>)> {
    let mut zip = Archive::new(Cursor::new(bytes))?;
    let manifest = doc(&mut zip,"manifest.json")?;
    let path = manifest["characters"][0].as_str().context("Missing BYAF character")?;
    let ch = doc(&mut zip,path)?;
    let name = ch["name"].as_str().filter(|s|!s.is_empty()).unwrap_or(text(&ch["displayName"]));
    ensure!(!sanitize_filename(name).is_empty(), "Empty character name");
    let mut scenarios: Vec<_> = array(&manifest["scenarios"]).iter().filter_map(|p|doc(&mut zip,p.as_str()?).ok()).collect();
    if scenarios.is_empty() { scenarios.push(json!({})); }
    let s = &scenarios[0]; let first = &s["firstMessages"][0]["text"];
    let mut greetings = Vec::new();
    for s in &scenarios[1..] { let v = &s["firstMessages"][0]["text"]; if truthy(v) && v != first { let t = macros(v); if !greetings.contains(&t) {greetings.push(t);} } }
    let author = &manifest["author"];
    let mut data = json!({"name":name,"description":macros(&ch["persona"]),"personality":"","scenario":macros(&s["narrative"]),
        "first_mes":macros(first),"mes_example":examples(s),"creator_notes":text(&author["backyardURL"]),"system_prompt":macros(&s["formattingInstructions"]),
        "post_history_instructions":"","alternate_greetings":greetings,"tags":if truthy(&ch["isNSFW"]) {json!(["nsfw"])} else {json!([])},
        "creator":text(&author["name"]),"character_version":"","extensions":{}});
    if truthy(&ch["displayName"]) {data["extensions"]["display_name"] = ch["displayName"].clone();}
    if !array(&ch["loreItems"]).is_empty() {
        let entries: Vec<_> = array(&ch["loreItems"]).iter().enumerate().filter(|(_,v)|truthy(v)).map(|(i,v)| json!({
            "keys":macros(&v["key"]).split(',').map(str::trim).filter(|s|!s.is_empty()).collect::<Vec<_>>(),"content":macros(&v["value"]),"extensions":{},"enabled":true,"insertion_order":i})).collect();
        data["character_book"] = json!({"entries":entries,"extensions":{}});
    }
    let mut card = json!({"spec":"chara_card_v2","spec_version":"2.0","data":data,"create_date":iso(chrono::Utc::now().timestamp_millis())});
    hoist(&mut card);
    let new = preserved_name.is_none_or(str::is_empty);
    let mut avatar = None;
    let prefix = path.rsplit_once('/').map_or("",|(p,_)|p);
    for image in array(&ch["images"]) {
        let Some(p) = image["path"].as_str() else {continue};
        let Ok(buf) = member(&mut zip,&format!("{prefix}/{p}"),true) else {continue};
        if avatar.is_none() {avatar = Some(buf);} else if new {
            let label = sanitize_filename_with(text(&image["label"]),"_");
            let directory = dirs.characters.join(sanitize_filename(name));
            ensure!(confined(&dirs.root,&directory), "Invalid alternate icon directory");
            let file = unique_asset(&directory,if label.is_empty() {"alt"} else {&label},p)?;
            atomic_write(&file,&buf)?;
        }
    }
    let avatar = avatar.map_or_else(||fs::read(default),Ok)?;
    if new {
        let base = ch["displayName"].as_str().filter(|s|!s.is_empty()).unwrap_or(name);
        let file = unique_stem(dirs,&sanitize_filename_with(base,"_"));
        ensure!(!file.is_empty() && confined(&dirs.root,&dirs.chats.join(&file)) && confined(&dirs.root,&dirs.user_images.join(&file)), "Invalid BYAF destination");
        let mut backgrounds = HashMap::new(); let mut by_hash = HashMap::new();
        for (i,s) in scenarios.iter().enumerate() {
            let source = text(&s["backgroundImage"]);
            if !source.is_empty() && !backgrounds.contains_key(source) && let Ok(buf) = member(&mut zip,source,true) {
                use sha2::Digest;
                let digest = sha2::Sha256::digest(&buf);
                let rel = match by_hash.get(&digest) {Some(v) => String::clone(v), None => {
                    let path = unique_asset(&dirs.user_images.join(&file),&format!("{file}_bg"),source)?;
                    atomic_write(&path,&buf)?; let rel = client_relative_path(&dirs.root,&path); by_hash.insert(digest,rel.clone()); rel
                }}; backgrounds.insert(source,rel);
            }
            let title = s["title"].as_str().filter(|s|!s.is_empty()).unwrap_or(name);
            let dir = dirs.chats.join(&file);
            let path = loop {
                let suffix = format!(" - {} imported.jsonl", humanized_date_time());
                let filename = sanitize_filename_with(&format!("{title}{suffix}"),"_");
                ensure!(filename.ends_with(&suffix), "BYAF chat filename is too long");
                let path = dir.join(filename);
                if !path.exists() {break path;}
                std::thread::sleep(std::time::Duration::from_millis(1));
            };
            atomic_write(&path,byaf_chat(s,user_name,name,backgrounds.get(source).map_or("",String::as_str))?.as_bytes())?;
            if i == 0 {card["chat"] = json!(stem(&path));}
        }
    }
    Ok((card,avatar))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_metadata_without_decoding_pixels() {
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(1, 1).write_to(&mut png, ImageFormat::Png).unwrap();
        let first = write_png_card(png.get_ref(), r#"{"name":"old"}"#).unwrap();
        let raw = r#"{ "name": "新" }"#;
        let second = write_png_card(&first, raw).unwrap();
        let mut keywords = Vec::new();
        chunks(&second, |kind, data, _| {
            if let Some((v3, text)) = card_text(kind, data) {
                keywords.push(v3);
                if !v3 { assert_eq!(decode_base64(text), raw.as_bytes()); }
            }
            Ok(())
        }).unwrap();
        assert_eq!(keywords, [false, true]);
        let card: Value = serde_json::from_str(&parse_png_card(&second).unwrap()).unwrap();
        assert_eq!(card, json!({"name":"新","spec":"chara_card_v3","spec_version":"3.0"}));
        assert!(parse_png_card(&second[..second.len()-1]).is_err());
    }

    #[test]
    fn validator_matches_the_order_and_coercions_of_the_reference() {
        let mut v1 = json!({});
        for k in BASIC { v1[k] = Value::Null; }
        assert!(validate_tavern_card(&v1).is_ok());
        assert!(validate_tavern_card(&json!({"spec":"chara_card_v3","data":[]})).is_ok());
        assert_eq!(validate_tavern_card(&json!({"spec":"chara_card_v3","spec_version":"4"})), Err("spec_version".into()));
        assert_eq!(validate_tavern_card(&json!({"spec":"chara_card_v2","data":{}})), Err("spec".into()));
    }
}
