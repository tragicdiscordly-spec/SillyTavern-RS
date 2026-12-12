use std::{collections::HashMap, sync::LazyLock};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};
use sha2::{Digest, Sha512};
use st_core::{AppState, SecretKeys, UserDirectories, secrets::read_secret_by_id};

pub(crate) fn s(v: &Value) -> &str { v.as_str().unwrap_or("") }
pub(crate) fn arr(v: &Value) -> &[Value] { v.as_array().map(Vec::as_slice).unwrap_or_default() }
pub(crate) fn truth(v: &Value) -> bool {
    match v { Value::Null => false, Value::Bool(b) => *b, Value::String(s) => !s.is_empty(), Value::Number(n) => n.as_f64() != Some(0.), _ => true }
}
pub(crate) fn js(v: &Value) -> String {
    match v {
        Value::Array(a) => a.iter().map(|x| if x.is_null() { String::new() } else { js(x) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(), Value::String(s) => s.clone(), x => x.to_string(),
    }
}
pub(crate) fn remove(v: &mut Value, k: &str) { if let Some(o) = v.as_object_mut() { o.remove(k); } }
pub(crate) fn take_array(v: &mut Value) -> Vec<Value> { v.as_array_mut().map(std::mem::take).unwrap_or_default() }
fn append(v: &mut Value, suffix: &str) {
    if let Value::String(text) = v { text.push_str("\n\n"); text.push_str(suffix); }
    else { *v = json!(format!("{}\n\n{suffix}", js(v))); }
}

pub struct PromptNames {
    pub character: String, pub user: String, pub group: Vec<String>, pub placeholder: String,
}
impl PromptNames {
    pub fn from_request(body: &Value, placeholder: String) -> Self {
        let name = |k: &str| if truth(&body[k]) { js(&body[k]) } else { String::new() };
        Self { character: name("char_name"), user: name("user_name"), group: arr(&body["group_names"]).iter().map(js).collect(), placeholder }
    }
    fn prefix(&self, v: &mut Value, name: &str, group: bool) -> bool {
        let Some(text) = v.as_str() else { return false };
        let prefixed = |n: &str| text.strip_prefix(n).is_some_and(|t| t.starts_with(": "));
        if name.is_empty() || prefixed(name) || (group && self.group.iter().any(|n| prefixed(n))) { return false; }
        *v = json!(format!("{name}: {text}")); true
    }
    fn named(&self, v: &mut Value, name: &str, example: bool) -> bool {
        match (example, name) {
            (true, "example_assistant") => self.prefix(v, &self.character, true),
            (true, "example_user") => self.prefix(v, &self.user, false),
            (true, _) => false, (false, _) => self.prefix(v, name, false),
        }
    }
    fn placeholder(&self) -> Value { json!({"role":"user","content":self.placeholder}) }
    pub(crate) fn rename(&self, m: &mut Value) {
        let system = m["role"] == "system";
        if let Some(name) = m.as_object_mut().and_then(|o| o.remove("name")) { self.named(&mut m["content"], s(&name), system); }
    }
}

pub const PROCESSING_TYPES: &[&str] = &["", "claude", "merge", "merge_tools", "semi", "semi_tools", "strict", "strict_tools", "single"];

pub fn post_process_prompt(messages: Vec<Value>, kind: &str, names: &PromptNames) -> Vec<Value> {
    if kind.is_empty() || !PROCESSING_TYPES.contains(&kind) { return messages; }
    merge_messages(messages, names, matches!(kind.trim_end_matches("_tools"), "semi"|"strict"|"single"), kind.starts_with("strict"), kind == "single", kind.ends_with("_tools"))
}

pub fn merge_messages(messages: Vec<Value>, names: &PromptNames, strict: bool, placeholders: bool, single: bool, tools: bool) -> Vec<Value> {
    let mut media = HashMap::new();
    let mut out: Vec<Value> = Vec::new();
    for mut m in messages.into_iter().filter(Value::is_object) {
        if !truth(&m["content"]) { m["content"] = json!(""); }
        if m["content"].is_array() {
            let text = take_array(&mut m["content"]).into_iter().map(|p| match s(&p["type"]) {
                "text" => s(&p["text"]).to_owned(),
                "image_url"|"video_url"|"audio_url" => { let token = STANDARD.encode(rand::random::<[u8;32]>()); media.insert(token.clone(), p); token },
                _ => String::new(),
            }).collect::<Vec<_>>().join("\n\n");
            m["content"] = json!(text);
        }
        names.rename(&mut m);
        if !tools {
            if m["role"] == "tool" { m["role"] = json!("user"); }
            remove(&mut m, "tool_calls"); remove(&mut m, "tool_call_id");
        }
        if single {
            if m["role"] == "assistant" { names.prefix(&mut m["content"], &names.character, true); }
            if m["role"] == "user" { names.prefix(&mut m["content"], &names.user, false); }
            m["role"] = json!("user");
        }
        if let Some(last) = out.last_mut().filter(|l| l["role"] == m["role"] && m["role"] != "tool" && truth(&m["content"])) {
            append(&mut last["content"], &js(&m["content"]));
        } else { out.push(m); }
    }
    if out.is_empty() { out.push(names.placeholder()); }
    if !media.is_empty() {
        for m in &mut out {
            let text = s(&m["content"]);
            if !media.keys().any(|k| text.contains(k.as_str())) { continue; }
            let mut parts: Vec<Value> = Vec::new();
            for seg in text.split("\n\n") {
                if let Some(p) = media.remove(seg) { parts.push(p); }
                else if let Some(p) = parts.last_mut().filter(|p| p["type"] == "text") { append(&mut p["text"], seg); }
                else { parts.push(json!({"type":"text","text":seg})); }
            }
            m["content"] = parts.into();
        }
    }
    if strict {
        for m in out.iter_mut().skip(1) { if m["role"] == "system" { m["role"] = json!("user"); } }
        if placeholders && out[0]["role"] == "system" && !out.get(1).is_some_and(|m| m["role"] == "user") { out.insert(1, names.placeholder()); }
        else if placeholders && !matches!(s(&out[0]["role"]), "system"|"user") { out.insert(0, names.placeholder()); }
        return merge_messages(out, names, false, false, false, tools);
    }
    out
}

pub fn add_assistant_prefix(messages: &mut [Value], tools: &[Value], property: &str) {
    if tools.is_empty() && !messages.iter().any(|m| m["role"] == "tool") {
        if let Some(m) = messages.last_mut().filter(|m| m["role"] == "assistant") { m[property] = json!(true); }
    }
}
pub fn add_reasoning_content_to_tool_calls(messages: &mut [Value]) {
    for m in messages { if m["tool_calls"].is_array() && m.get("reasoning_content").is_none() { m["reasoning_content"] = json!(""); } }
}
pub fn convert_text_completion_prompt(messages: &Value) -> String {
    if let Some(t) = messages.as_str() { return t.into(); }
    arr(messages).iter().map(|m| {
        let role = if m["role"] == "system" { m["name"].as_str().unwrap_or("System") } else { s(&m["role"]) };
        format!("{role}: {}", js(&m["content"]))
    }).collect::<Vec<_>>().join("\n") + "\nassistant:"
}

pub fn convert_claude_prompt(mut messages: Vec<Value>, postfix: bool, prefill: &str, supports_system: bool, system: bool, human: &str, exclude: bool) -> String {
    let n = messages.len();
    if n == 0 { return String::new(); }
    for (i, m) in messages.iter_mut().enumerate() {
        if !truth(&m["content"]) { m["content"] = json!(""); }
        if truth(&m["tool_calls"]) { m["content"] = json!(format!("{}{}", js(&m["content"]), m["tool_calls"])); }
        if (exclude && i+1 < n) || (!exclude && i == 0) { m["role"] = json!("system"); }
    }
    if postfix { messages.push(json!({"role":"assistant","content":prefill})); }
    let first = messages.iter().enumerate().skip(1).find(|(_,m)| m["role"] == "assistant").map(|(i,_)| i);
    if supports_system && system {
        if let Some(i) = first.filter(|i| !human.is_empty() && !messages[..=*i].iter().any(|m| m["role"] == "user" || s(&m["content"]).contains("\n\nHuman: "))) {
            messages.insert(i, json!({"role":"user","content":human}));
        }
        messages[0]["role"] = json!("system");
    } else {
        messages[0]["role"] = json!("user");
        if let Some(i) = first.filter(|&i| i > 1 && !exclude && messages[i-1]["role"] == "user") { messages[i-1]["role"] = json!("FixHumMsg"); }
    }
    let mut out = String::new();
    for (i,m) in messages.iter().enumerate() {
        let name = s(&m["name"]);
        out.push_str(match s(&m["role"]) {
            "user" => "\n\nHuman: ", "assistant" => "\n\nAssistant: ", "FixHumMsg" => "\n\nFirst message: ",
            "system" if i == 0 => "", "system" if name == "example_assistant" => "\n\nA: ", "system" if name == "example_user" => "\n\nH: ", "system" => "\n\n", _ => "",
        });
        if !name.is_empty() && (m["role"] != "system" || (exclude && i > 0 && !matches!(name,"example_assistant"|"example_user"))) { out.push_str(name); out.push_str(": "); }
        out.push_str(&js(&m["content"]));
    }
    out
}

fn leading_system(messages: &mut Vec<Value>, names: &PromptNames, keep_one: bool) -> Vec<Value> {
    let n = messages.iter().take(messages.len().saturating_sub(usize::from(keep_one))).take_while(|m| m["role"] == "system").count();
    messages.drain(..n).map(|mut m| { names.rename(&mut m); m["content"].take() }).collect()
}

fn data_url<'a>(url: &'a str, fallback: &'static str) -> Option<(&'a str,&'a str)> {
    let (meta, data) = url.strip_prefix("data:")?.split_once(',')?;
    let mime = meta.split(';').next().filter(|s| !s.is_empty()).unwrap_or(fallback);
    Some((mime, data))
}

pub fn convert_claude_messages(mut messages: Vec<Value>, prefill: &str, use_system: bool, tools: bool, names: &PromptNames) -> Result<Value> {
    let mut system = Vec::new();
    if use_system {
        system = leading_system(&mut messages, names, false).into_iter().map(|text| json!({"type":"text","text":text})).collect();
        if messages.is_empty() { messages.push(names.placeholder()); }
    }
    for m in &mut messages {
        ensure!(m.is_object(), "Invalid message");
        match s(&m["role"]) {
            "assistant" if m["tool_calls"].is_array() => {
                let mut blocks = Vec::new();
                for tc in arr(&m["tool_calls"]) {
                    let f = &tc["function"];
                    let input = match f["arguments"].as_str() { Some(t) => serde_json::from_str(t)?, None => f["arguments"].clone() };
                    blocks.push(json!({"type":"tool_use","id":tc["id"],"name":f["name"],"input":input}));
                }
                m["content"] = blocks.into();
            }
            "tool" => { m["content"] = json!([{"type":"tool_result","tool_use_id":m["tool_call_id"],"content":m["content"]}]); m["role"] = json!("user"); }
            "system" => { names.rename(m); m["role"] = json!("user"); }
            _ => {}
        }
        let name = m.as_object_mut().unwrap().remove("name").unwrap_or_default();
        let named = |text: &str| if s(&name).is_empty() { text.to_owned() } else { format!("{}: {text}", s(&name)) };
        if let Some(text) = m["content"].as_str() { m["content"] = json!([{"type":"text","text":named(text)}]); }
        else { for p in m["content"].as_array_mut().context("Invalid Claude message content")? {
            match s(&p["type"]) {
                "image_url" => {
                    let mut source = json!({"type":"base64"});
                    if let Some((mime,data)) = data_url(s(&p["image_url"]["url"]), "image/png") { source["media_type"] = json!(mime); source["data"] = json!(data); }
                    *p = json!({"type":"image","source":source});
                }
                "text" => { let t = named(s(&p["text"])); *p = json!({"type":"text","text":if t.is_empty() { "\u{200b}" } else { &t }}); }
                "tool_use" if !tools => *p = json!({"type":"text","text":p["input"].to_string()}),
                "tool_result" if !tools => *p = json!({"type":"text","text":p["content"]}), _ => {}
            }
        }}
        remove(m,"tool_calls"); remove(m,"tool_call_id");
    }
    let mut i = 0;
    while i < messages.len() {
        if messages[i]["role"] == "assistant" && arr(&messages[i]["content"]).iter().any(|p| p["type"] == "image") {
            let (images, rest): (Vec<_>, Vec<_>) = take_array(&mut messages[i]["content"]).into_iter().partition(|p| p["type"] == "image");
            messages[i]["content"] = rest.into();
            let j = messages[i+1..].iter().position(|m| m["role"] == "user").map(|n| i+1+n).unwrap_or_else(|| { messages.insert(i+1, json!({"role":"user","content":[]})); i+1 });
            messages[j]["content"].as_array_mut().unwrap().extend(images);
        }
        i += 1;
    }
    if !prefill.is_empty() { messages.push(json!({"role":"assistant","content":[{"type":"text","text":prefill.trim_end()}]})); }
    let mut out: Vec<Value> = Vec::new();
    for mut m in messages {
        if let Some(last) = out.last_mut().filter(|l| l["role"] == m["role"]) { last["content"].as_array_mut().unwrap().extend(take_array(&mut m["content"])); }
        else { out.push(m); }
    }
    Ok(json!({"messages":out,"systemPrompt":system}))
}

pub fn convert_cohere_messages(mut messages: Vec<Value>, names: &PromptNames) -> Vec<Value> {
    if messages.is_empty() { messages.push(names.placeholder()); }
    let mut i = 0;
    while i < messages.len() {
        let tool = messages[i]["tool_calls"].is_array();
        let consumed = tool && i > 0 && messages[i-1]["role"] == "assistant";
        if consumed { let mut prev = messages.remove(i-1); i -= 1; messages[i]["content"] = prev["content"].take(); }
        else if tool { messages[i]["content"] = json!(format!("I'm going to call a tool for that: {}", arr(&messages[i]["tool_calls"]).iter().map(|c| s(&c["function"]["name"])).collect::<Vec<_>>().join(", "))); }
        names.rename(&mut messages[i]); i += if consumed { 2 } else { 1 };
    }
    messages
}
pub fn convert_ai21_messages(mut messages: Vec<Value>, names: &PromptNames) -> Vec<Value> {
    let system = leading_system(&mut messages, names, false);
    if messages.is_empty() { messages.push(names.placeholder()); }
    let mut out = Vec::new();
    if !system.is_empty() { out.push(json!({"role":"system","content":system.iter().map(js).collect::<Vec<_>>().join("\n\n").trim()})); }
    for mut m in messages {
        if m["role"] != "system" { names.rename(&mut m); } else { remove(&mut m,"name"); }
        if let Some(last) = out.last_mut().filter(|l| l["role"] == m["role"]) { append(&mut last["content"], &js(&m["content"])); } else { out.push(m); }
    }
    out
}
pub fn convert_mistral_messages(mut messages: Vec<Value>, names: &PromptNames, prefix: bool) -> Vec<Value> {
    if let Some(last) = messages.last_mut().filter(|l| prefix && l["role"] == "assistant") { last["prefix"] = json!(true); }
    let hash = |id: &Value| json!(&hex::encode(Sha512::digest(s(id).as_bytes()))[..9]);
    for m in &mut messages {
        if let Some(calls) = m.get_mut("tool_calls").and_then(Value::as_array_mut) { for c in calls { c["id"] = hash(&c["id"]); } }
        if m["role"] == "tool" && m.get("tool_call_id").is_some() { m["tool_call_id"] = hash(&m["tool_call_id"]); }
        let name = s(&m["name"]).to_owned(); let sys = m["role"] == "system";
        if (sys && matches!(name.as_str(), "example_user"|"example_assistant")) || (!sys && !name.is_empty()) {
            if names.named(&mut m["content"], &name, sys) || sys { remove(m,"name"); }
        }
    }
    let mut i = 1;
    while i < messages.len() {
        if messages[i-1]["role"] == "tool" && messages[i]["role"] == "user" {
            if let Some(j) = messages[..i-1].iter().rposition(|m| m["role"] == "user" && truth(&m["content"])) {
                let m = messages.remove(i); append(&mut messages[j]["content"], &js(&m["content"])); continue;
            }
        }
        i += 1;
    }
    for i in 1..messages.len() { if messages[i-1]["role"] == "assistant" && messages[i]["role"] == "system" { messages[i]["role"] = json!("user"); } }
    messages
}
pub fn convert_xai_messages(mut messages: Vec<Value>, names: &PromptNames) -> Vec<Value> {
    for m in &mut messages {
        if !truth(&m["name"]) || m["role"] == "user" { continue; }
        if m["role"] == "assistant" { names.prefix(&mut m["content"], &names.character, true); }
        if m["role"] == "system" { names.rename(m); }
        remove(m,"name");
    }
    messages
}

pub(crate) fn gemini4(model: &str) -> bool { ["gemini-4-argon","gemini-4-carbon","gemini-4-neon"].iter().any(|p| model.contains(p)) }
pub(crate) fn no_google_sampling(model: &str) -> bool { ["gemini-3.6-flash","gemini-3.7-flash","gemini-3.8-flash","gemini-3.5-flash-lite"].iter().any(|p| model.contains(p)) }
pub(crate) fn gemini3_family(model: &str) -> &str {
    model.split_once("gemini-3").and_then(|(_,v)| v.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.').strip_prefix('-')).unwrap_or("")
}
pub fn convert_google_prompt(mut messages: Vec<Value>, model: &str, system: bool, names: &PromptNames, signatures: bool) -> Value {
    let sys = if system { leading_system(&mut messages, names, true) } else { vec![] };
    let mut contents: Vec<Value> = Vec::new();
    let mut tool_names = HashMap::new();
    let modern = gemini4(model) || model.contains("gemini-3");
    let n = messages.len();
    for (i, mut m) in messages.into_iter().enumerate() {
        let role = match s(&m["role"]) { "system"|"tool" => "user", "assistant" if i+1 == n && (gemini4(model) || no_google_sampling(model)) => "user", "assistant" => "model", role => role }.to_owned();
        let raw = if m["content"].is_array() { take_array(&mut m["content"]) }
        else if !arr(&m["tool_calls"]).is_empty() { vec![json!({"type":"tool_calls","tool_calls":m["tool_calls"].take()})] }
        else {
            let text = if m["content"].is_null() { String::new() } else { js(&m["content"]) };
            if s(&m["tool_call_id"]).is_empty() { vec![json!({"type":"text","text":text})] }
            else { vec![json!({"type":"tool_call_id","tool_call_id":m["tool_call_id"],"content":text})] }
        };
        let mut parts = Vec::new();
        for mut p in raw {
            match s(&p["type"]) {
                "text" => { let name = s(&m["name"]); names.named(&mut p["text"], name, matches!(name,"example_user"|"example_assistant")); parts.push(json!({"text":p["text"]})); }
                "tool_calls" => for tc in arr(&p["tool_calls"]) {
                    let f = &tc["function"];
                    let a = &f["arguments"];
                    let args = a.as_str().and_then(|t| serde_json::from_str::<Value>(t).ok()).filter(|v| !v.is_null()).unwrap_or_else(|| a.clone());
                    let mut part = json!({"functionCall":{"name":f["name"],"args":args}});
                    if truth(&tc["signature"]) { part["thoughtSignature"] = tc["signature"].clone(); }
                    parts.push(part); tool_names.insert(s(&tc["id"]).to_owned(), s(&f["name"]).to_owned());
                },
                "tool_call_id" => { let name = tool_names.get(s(&p["tool_call_id"])).map_or("unknown", String::as_str); parts.push(json!({"functionResponse":{"name":name,"response":{"name":name,"content":p["content"]}}})); }
                kind @ ("image_url"|"video_url"|"audio_url") => {
                    let fallback = match kind { "image_url" => "image/png", "video_url" => "video/mp4", _ => "audio/mpeg" };
                    if let Some((mime,data)) = data_url(s(&p[kind]["url"]), fallback) {
                        let mut part = json!({"inlineData":{"mimeType":mime,"data":data}});
                        let detail = s(&p[kind]["detail"]);
                        if modern && kind != "audio_url" && matches!(detail,"low"|"high") { part["mediaResolution"] = json!({"level":format!("media_resolution_{detail}")}); }
                        parts.push(part);
                    }
                }
                _ => {}
            }
        }
        for p in &mut parts {
            if (modern || model.contains("gemini-2.5")) && signatures && p["text"].is_string() && truth(&m["signature"]) { p["thoughtSignature"] = m["signature"].clone(); }
            else if modern && ((p["functionCall"].is_object() && !truth(&p["thoughtSignature"])) || (model.contains("-image") && role == "model" && (p["text"].is_string() || p["inlineData"].is_object()))) { p["thoughtSignature"] = json!("skip_thought_signature_validator"); }
        }
        if let Some(turn) = contents.last_mut().filter(|v| v["role"] == role) {
            let prev = turn["parts"].as_array_mut().unwrap();
            for p in parts {
                if truth(&p["text"]) {
                    if let Some(t) = prev.iter_mut().find(|t| t["text"].is_string()) { append(&mut t["text"], s(&p["text"])); } else { prev.push(p.clone()); }
                }
                if ["inlineData","functionCall","functionResponse","thoughtSignature","mediaResolution"].iter().any(|k| truth(&p[*k])) { prev.push(p); }
            }
        } else { contents.push(json!({"role":role,"parts":parts})); }
    }
    if gemini4(model) { for turn in contents.iter_mut().filter(|v| v["role"] == "user") { turn["parts"].as_array_mut().unwrap().sort_by_key(|p| p.get("functionResponse").is_some()); } }
    json!({"contents":contents,"system_instruction":{"parts":sys.into_iter().map(|text| json!({"text":text})).collect::<Vec<_>>()}})
}

pub fn embed_openrouter_media(messages: &mut [Value]) {
    for p in messages.iter_mut().filter_map(|m| m.get_mut("content")?.as_array_mut()).flatten() {
        if p["type"] == "audio_url" { if let Some((mime,data)) = data_url(s(&p["audio_url"]["url"]),"audio/mpeg") {
            p["input_audio"] = json!({"format":if mime == "audio/wav" {"wav"} else {"mp3"},"data":data}); p["type"] = json!("input_audio"); remove(p,"audio_url");
        }}
    }
}
pub fn add_openrouter_signatures(messages: &mut [Value], model: &str, enabled: bool) {
    let format = [("google/gemini","google-gemini-v1"),("anthropic/claude","anthropic-claude-v1"),("openai/gpt","openai-responses-v1"),("x-ai/grok","xai-responses-v1")].into_iter().find(|(k,_)| model.contains(k)).map_or("unknown", |(_,f)| f);
    for m in messages {
        let mut details = Vec::new();
        let mut extract = |v: &mut Value, use_sig: bool, tool: bool| {
            if let Some(sig) = v["signature"].as_str() {
                if use_sig && !sig.is_empty() {
                    let i = details.len(); let id = if tool && truth(&v["id"]) { v["id"].clone() } else { json!(format!("signature-{i}")) };
                    details.push(json!({"index":i,"id":id,"type":"reasoning.encrypted","data":sig,"format":format}));
                }
                remove(v,"signature");
            }
        };
        extract(m, enabled, false);
        if let Some(calls) = m.get_mut("tool_calls").and_then(Value::as_array_mut) { for tc in calls { extract(tc,true,true); } }
        if !details.is_empty() { m["reasoning_details"] = details.into(); }
    }
}

fn cache_marker(ttl: Option<&str>) -> Value {
    let mut v = json!({"type":"ephemeral"}); if let Some(t) = ttl { v["ttl"] = json!(t); } v
}
fn depth_cache(messages: &mut [Value], at: i64, ttl: Option<&str>, router: bool) {
    if at < 0 { return; }
    let (mut depth, mut prev, mut prefill) = (0, String::new(), true);
    for m in messages.iter_mut().rev() {
        let role = s(&m["role"]);
        if prefill && role == "assistant" { continue; } prefill = false;
        if (router && role == "system") || role == prev { continue; }
        prev = role.into();
        if depth == at || depth == at.saturating_add(2) {
            if router && m["content"].is_string() { m["content"] = json!([{"type":"text","text":m["content"]}]); }
            if let Some(p) = m.get_mut("content").and_then(Value::as_array_mut).and_then(|a| a.last_mut()) { p["cache_control"] = cache_marker(ttl); }
        }
        if depth == at.saturating_add(2) { break; } depth += 1;
    }
}
pub fn apply_claude_cache(messages: &mut [Value], depth: i64, ttl: &str) { depth_cache(messages,depth,Some(ttl),false); }
pub fn apply_openrouter_claude_cache(messages: &mut [Value], depth: i64, system: bool, ttl: Option<&str>) {
    if let Some(m) = messages.iter_mut().find(|m| m["role"] == "system").filter(|m| system && !truth(&m["cache_control"]) && !arr(&m["content"]).iter().any(|p| truth(&p["cache_control"]))) {
        if m["content"].is_string() { m["content"] = json!([{"type":"text","text":m["content"]}]); }
        if let Some(t) = m.get_mut("content").and_then(Value::as_array_mut).and_then(|a| a.iter_mut().rfind(|p| p["type"] == "text")) { t["cache_control"] = cache_marker(ttl); }
    }
    depth_cache(messages,depth,ttl,true);
}

fn scaled(max: i64, effort: &str, max_ratio: f64) -> i64 {
    ((max as f64) * match effort { "low" => 0.1, "medium" => 0.25, "high" => 0.5, "max" => max_ratio, _ => 0.0 }).floor() as i64
}
pub fn calculate_claude_budget_tokens(max: i64, effort: &str, stream: bool, adaptive: bool) -> Value {
    if adaptive { return match effort { "min"|"low" => json!("low"), "medium"|"high"|"max" => json!(effort), _ => Value::Null }; }
    if effort == "auto" { Value::Null } else { json!(scaled(max,effort,0.95).clamp(1024, if stream {i64::MAX} else {21333})) }
}
pub fn calculate_google_budget_tokens(max: i64, effort: &str, model: &str) -> Value {
    let g3 = gemini3_family(model);
    if g3.starts_with("pro") { return match effort { "min"|"low"|"medium" => json!("low"), "high"|"max" => json!("high"), _ => Value::Null }; }
    if g3.starts_with("flash") || gemini4(model) { return match effort {
        "min" if gemini4(model) || model.contains("gemini-3.7-flash") || model.contains("gemini-3.8-flash") => json!("low"),
        "min" => json!("minimal"), "max" if model.contains("gemini-4-neon") => json!("xhigh"), "max" => json!("high"), "low"|"medium"|"high" => json!(effort), _ => Value::Null,
    }; }
    let (min, cap) = if model.contains("flash-lite") {(512,24576)} else if model.contains("flash") {(i64::MIN,24576)} else if model.contains("pro") {(128,32768)} else { return Value::Null };
    json!(match effort { "auto" => -1, "min" if cap == 24576 => 0, _ => scaled(max,effort,1.0).clamp(min,cap) })
}

// Vertex settings extend (rather than replace) the Studio settings.
fn safety(categories: &[&str]) -> Vec<Value> { categories.iter().map(|c| json!({"category":format!("HARM_CATEGORY_{c}"),"threshold":"OFF"})).collect() }
pub static GEMINI_SAFETY: LazyLock<Vec<Value>> = LazyLock::new(|| safety(&["HARASSMENT","HATE_SPEECH","SEXUALLY_EXPLICIT","DANGEROUS_CONTENT","CIVIC_INTEGRITY"]));
pub static VERTEX_SAFETY: LazyLock<Vec<Value>> = LazyLock::new(|| safety(&["IMAGE_HATE","IMAGE_DANGEROUS_CONTENT","IMAGE_HARASSMENT","IMAGE_SEXUALLY_EXPLICIT","JAILBREAK"]));
pub fn get_vertex_host(region: &str) -> String {
    match region { "global" => "https://aiplatform.googleapis.com".into(), "eu"|"us" => format!("https://aiplatform.{region}.rep.googleapis.com"), _ => format!("https://{region}-aiplatform.googleapis.com") }
}

pub struct GoogleApiConfig {
    pub url: String, pub base_url: String, pub api_name: &'static str, pub headers: http::HeaderMap, pub safety_settings: Vec<Value>,
}

async fn access_token(state: &AppState, account: &Value) -> Result<String> {
    const TOKEN: &str = "https://oauth2.googleapis.com/token";
    let now = chrono::Utc::now().timestamp();
    let claims = json!({"iss":account["client_email"].as_str().context("Missing client_email")?,"scope":"https://www.googleapis.com/auth/cloud-platform","aud":TOKEN,"iat":now,"exp":now+3600});
    let jwt = encode(&Header::new(Algorithm::RS256), &claims, &EncodingKey::from_rsa_pem(s(&account["private_key"]).as_bytes())?)?;
    let token: Value = state.http_client.post(TOKEN).form(&[("grant_type","urn:ietf:params:oauth:grant-type:jwt-bearer"),("assertion",jwt.as_str())]).send().await?.error_for_status()?.json().await?;
    Ok(token["access_token"].as_str().context("Missing access token")?.to_owned())
}

pub async fn get_google_api_config(state: &AppState, dirs: &UserDirectories, b: &Value, model: &str, endpoint: &str) -> Result<GoogleApiConfig> {
    Ok(google_targets(state,dirs,b,model,endpoint,false).await?.remove(0))
}

pub(crate) async fn google_targets(state: &AppState, dirs: &UserDirectories, b: &Value, model: &str, endpoint: &str, chat: bool) -> Result<Vec<GoogleApiConfig>> {
    let vertex = b[if chat {"chat_completion_source"} else {"api"}] == "vertexai";
    let selected = b["vertexai_region"].as_str().filter(|s| !s.is_empty()).unwrap_or("us-central1");
    let proxy = b["reverse_proxy"].as_str().filter(|s| !s.is_empty());
    let id = if chat { b["secret_id"].as_str() } else { None };
    let read = |key,id| read_secret_by_id(dirs,key,id);
    let mut settings = GEMINI_SAFETY.clone();
    let mut headers = http::HeaderMap::new(); headers.insert("content-type", http::HeaderValue::from_static("application/json"));
    let mut project = String::new(); let mut key = None;
    if !vertex {
        key = Some(if proxy.is_some() { s(&b["proxy_password"]).to_owned() } else { read(SecretKeys::MAKERSUITE,id).unwrap_or_default() });
        ensure!(!chat || proxy.is_some() || key.as_ref().is_some_and(|s| !s.is_empty()), "Google AI Studio API key is missing.");
    } else {
        settings.extend(VERTEX_SAFETY.iter().cloned());
        if proxy.is_some() { headers.insert("authorization", format!("Bearer {}",s(&b["proxy_password"])).parse()?); }
        else { match b["vertexai_auth_mode"].as_str().unwrap_or("express") {
            ""|"express" => { key = Some(read(SecretKeys::VERTEXAI,None).context("API key is required for Vertex AI Express mode")?); project = s(&b["vertexai_express_project_id"]).to_owned(); }
            "full" => {
                let raw = read(SecretKeys::VERTEXAI_SERVICE_ACCOUNT,None).context("Service Account JSON is required for Vertex AI Full mode")?;
                let account: Value = serde_json::from_str(&raw)?;
                let token = access_token(state,&account).await?;
                headers.insert("authorization",format!("Bearer {token}").parse()?);
                let selected_account = if id.is_some() { serde_json::from_str(&read(SecretKeys::VERTEXAI_SERVICE_ACCOUNT,id).context("Vertex AI Service Account JSON is missing.")?)? } else { account };
                project = selected_account["project_id"].as_str().filter(|s| !s.is_empty()).context("Project ID not found in service account JSON")?.to_owned();
            }
            other => bail!("Unsupported Vertex AI authentication mode: {other}"),
        }}
    }
    let regions: &[&str] = if vertex && selected == "all" && chat && proxy.is_none() { &["global","eu","us"] } else if selected == "all" { &["global"] } else { std::slice::from_ref(&selected) };
    let mut targets = Vec::new();
    for &region in regions {
        let (base_url,path) = if vertex {
            ensure!(proxy.is_some() || region.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'), "Invalid Vertex AI region");
            let host = proxy.map(str::to_owned).unwrap_or_else(|| get_vertex_host(if chat && key.is_some() && !project.is_empty() && !matches!(region,"eu"|"us") {"global"} else {region}));
            let prefix = if project.is_empty() { String::new() } else { format!("/projects/{}/locations/{region}",urlencoding::encode(&project)) };
            (format!("{}/v1",host.trim_end_matches('/')), format!("{prefix}/publishers/google/models"))
        } else { (format!("{}/{}",proxy.unwrap_or("https://generativelanguage.googleapis.com").trim_end_matches('/'),state.config.get_string("gemini.apiVersion","v1beta")), "/models".into()) };
        let mut url = url::Url::parse(&format!("{base_url}{path}/{model}:{endpoint}"))?;
        if let Some(key) = &key { if chat { url.query_pairs_mut().append_pair("key",key); } else { headers.insert("x-goog-api-key",key.parse()?); } }
        if chat && endpoint == "streamGenerateContent" { url.query_pairs_mut().append_pair("alt","sse"); }
        targets.push(GoogleApiConfig { url:url.into(), base_url, headers:headers.clone(), safety_settings:settings.clone(), api_name:if vertex {"Google Vertex AI"} else {"Google AI Studio"} });
    }
    Ok(targets)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gemini4_tool_result_before_prefill() {
        let names = PromptNames::from_request(&Value::Null,String::new());
        for model in ["gemini-4-argon","gemini-4-carbon","gemini-4-neon"] {
            let messages = vec![json!({"role":"assistant","tool_calls":[{"id":"a","function":{"name":"f","arguments":"{}"}}]}),json!({"role":"tool","tool_call_id":"a","content":"1"}),json!({"role":"assistant","content":"prefill"})];
            let p = convert_google_prompt(messages,model,false,&names,true);
            assert_eq!(p["contents"][0]["parts"][0]["thoughtSignature"],"skip_thought_signature_validator");
            assert_eq!(p["contents"][1]["parts"][0]["text"],"prefill");
            assert_eq!(p["contents"][1]["parts"][1]["functionResponse"]["name"],"f");
            assert_eq!(calculate_google_budget_tokens(100,"min",model),"low");
            assert_eq!(calculate_google_budget_tokens(100,"max",model),if model.ends_with("neon") {"xhigh"} else {"high"});
        }
    }
}
