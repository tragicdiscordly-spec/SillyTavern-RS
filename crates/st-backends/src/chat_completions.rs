use std::{collections::{HashMap, HashSet}, sync::LazyLock, time::Duration};

use axum::{Extension, Json, Router, extract::{Path, Query, State}, http::{HeaderMap, HeaderName, StatusCode}, response::{IntoResponse, Response}, routing::{get, post}};
use hmac::{Hmac, Mac};
use rand::Rng;
use serde::Serialize;
use serde_json::{Value, json};
use st_core::{AppConfig, AppState, StBody, UserContext, UserDirectories, http_client::forward_fetch_response, secrets::read_secret_by_id, util::flatten_schema};
use url::Url;

use crate::{prompt_converters::*, resumable::handle_generate_with_resumable};

mod responses;

const BAD: StatusCode = StatusCode::BAD_REQUEST;
const FAIL: StatusCode = StatusCode::INTERNAL_SERVER_ERROR;
const STUDIO: &str = "https://generativelanguage.googleapis.com";
const OPENROUTER: &str = "https://openrouter.ai/api/v1";
const FIREWORKS_MODELS: &str = "https://api.fireworks.ai/v1/accounts/fireworks/models?filter=supports_serverless%3Dtrue&pageSize=200";
const AZURE_MISSING: &str = "Azure OpenAI configuration is incomplete. Please provide Base URL, Deployment Name, API Version, and API Key in the connection settings.";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/generate", post(generate))
        .route("/status", post(status))
        .route("/antigravity-usage", get(antigravity_usage))
        .route("/bias", post(bias))
        .route("/process", post(process))
        .route("/multimodal-models/{provider}",post(multimodal))
}

async fn antigravity_usage(Query(q): Query<HashMap<String, String>>) -> Response {
    let refresh = q.get("refresh").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    crate::antigravity_acp::usage(refresh).await
}

fn reply(code: StatusCode, v: Value) -> Response { (code, Json(v)).into_response() }
fn error(code: StatusCode) -> Response { reply(code,json!({"error":true})) }
fn names(state: &AppState, b: &Value) -> PromptNames { PromptNames::from_request(b,state.config.get_string("promptPlaceholder","Let's get started.")) }
fn copy(dst: &mut Value, src: &Value, fields: &str) {
    for key in fields.split_ascii_whitespace() { let (from,to) = key.split_once(':').unwrap_or((key,key)); if let Some(v) = src.get(from) { dst[to] = v.clone(); } }
}
fn pick(src: &Value, fields: &str) -> Value { let mut out = json!({}); copy(&mut out,src,fields); out }
fn positive_logprobs(body: &mut Value, b: &Value) {
    if b["logprobs"].as_f64().is_some_and(|x| x > 0.) { body["top_logprobs"] = b["logprobs"].clone(); body["logprobs"] = json!(true); }
}
fn schema_format(schema: &Value, description: bool) -> Value {
    let mut def = pick(schema, "name value:schema strict");
    if def["strict"].is_null() { def["strict"] = json!(true); }
    if description { copy(&mut def,schema,"description"); }
    json!({"type":"json_schema","json_schema":def})
}
fn object_format(out: &mut Value, messages: &mut Vec<Value>, schema: &Value) {
    out["response_format"] = json!({"type":"json_object"});
    let mut bytes = vec![];
    let mut ser = serde_json::Serializer::with_formatter(&mut bytes,serde_json::ser::PrettyFormatter::with_indent(b"    "));
    schema["value"].serialize(&mut ser).expect("serializing JSON into Vec");
    messages.push(json!({"role":"user","content":format!("JSON schema for the response:\n{}",String::from_utf8_lossy(&bytes))}));
}
fn yaml_merge(out: &mut Value, text: &Value) {
    let Ok(v) = serde_yaml::from_str::<Value>(s(text)) else { return };
    for map in v.as_array().map(Vec::as_slice).unwrap_or_else(|| std::slice::from_ref(&v)).iter().filter_map(Value::as_object) {
        out.as_object_mut().unwrap().extend(map.clone());
    }
}
fn yaml_exclude(out: &mut Value, text: &Value) {
    match serde_yaml::from_str::<Value>(s(text)) {
        Ok(Value::Object(o)) => for k in o.keys() { remove(out,k); },
        Ok(Value::Array(a)) => for k in a { remove(out,&js(&k)); },
        Ok(Value::String(k)) => remove(out,&k), _ => {}
    }
}
fn headers(fields: &Value) -> anyhow::Result<HeaderMap> {
    let mut h = HeaderMap::new();
    if let Some(fields) = fields.as_object() { for (k,v) in fields { h.insert(HeaderName::from_bytes(k.as_bytes())?, js(v).parse()?); } }
    Ok(h)
}
fn has_proxy(source: &str, b: &Value) -> bool {
    matches!(source,"openai"|"claude"|"makersuite"|"mistralai"|"deepseek"|"xai"|"moonshot"|"zai") && !s(&b["reverse_proxy"]).is_empty()
}
fn key(dirs: &UserDirectories, source: &str, b: &Value) -> String {
    if has_proxy(source,b) { return s(&b["proxy_password"]).into(); }
    if source == "pollinations" && b["pollinations_endpoint"] == "anonymous" { return "anonymous".into(); }
    read_secret_by_id(dirs,&format!("api_key_{source}"),b["secret_id"].as_str()).unwrap_or_default()
}
fn workers_base(b: &Value) -> Option<String> {
    let id = s(&b["workers_ai_account_id"]).trim();
    (!id.is_empty()).then(|| format!("https://api.cloudflare.com/client/v4/accounts/{}/ai",urlencoding::encode(id)))
}
fn base(source: &str, b: &Value) -> Option<String> {
    if has_proxy(source,b) { return Some(s(&b["reverse_proxy"]).into()); }
    Some(match source {
        "openai" => "https://api.openai.com/v1", "claude" => "https://api.anthropic.com/v1", "custom" => s(&b["custom_url"]), "openrouter" => OPENROUTER,
        "perplexity" => "https://api.perplexity.ai", "groq" => "https://api.groq.com/openai/v1", "fireworks" => "https://api.fireworks.ai/inference/v1", "nanogpt" => "https://nano-gpt.com/api/v1",
        "pollinations" if b["pollinations_endpoint"] == "anonymous" => "https://text.pollinations.ai/v1", "pollinations" => "https://gen.pollinations.ai/v1",
        "moonshot" => "https://api.moonshot.ai/v1", "cometapi" => "https://api.cometapi.com/v1", "zai" if b["zai_endpoint"] == "coding" => "https://api.z.ai/api/coding/paas/v4", "zai" => "https://api.z.ai/api/paas/v4",
        "siliconflow" if b["siliconflow_endpoint"] == "cn" => "https://api.siliconflow.cn/v1", "siliconflow" => "https://api.siliconflow.com/v1", "workers_ai" => return workers_base(b).map(|p| p+"/v1"),
        "makersuite" => STUDIO, "ai21" => "https://api.ai21.com/studio/v1", "mistralai" => "https://api.mistral.ai/v1", "cohere" => "https://api.cohere.ai/v2", "deepseek" => "https://api.deepseek.com/beta",
        "xai" => "https://api.x.ai/v1", "aimlapi" => "https://api.aimlapi.com/v1", "electronhub" => "https://api.electronhub.ai/v1", "chutes" => "https://llm.chutes.ai/v1",
        "minimax" if b["minimax_endpoint"] == "cn" => "https://api.minimaxi.com/v1", "minimax" => "https://api.minimax.io/v1", "azure_openai" => s(&b["azure_base_url"]), _ => return None,
    }.into())
}
fn auth_headers(source: &str, key: &str, b: &Value) -> Value {
    let mut h = match source { "azure_openai" => json!({"api-key":key}), "claude" => json!({"x-api-key":key,"anthropic-version":"2023-06-01"}), _ => json!({"authorization":format!("Bearer {key}")}) };
    if matches!(source,"openrouter"|"aimlapi") { h["http-referer"] = json!("https://sillytavern.app"); h["x-title"] = json!("SillyTavern"); }
    if source == "custom" {
        let mut extra = json!({}); yaml_merge(&mut extra,&b["custom_include_headers"]);
        for (k,v) in extra.as_object().unwrap() { h[k.to_ascii_lowercase()] = v.clone(); }
    }
    h
}
fn azure_url(b: &Value, models: bool) -> Option<Url> {
    let deployment = s(&b["azure_deployment_name"]); let version = s(&b["azure_api_version"]);
    if deployment.is_empty() || version.is_empty() { return None; }
    let mut u = Url::parse(s(&b["azure_base_url"])).ok()?;
    u.set_path(&if models { "/openai/models".into() } else { format!("/openai/deployments/{}/chat/completions",urlencoding::encode(deployment)) });
    u.set_query(None); u.set_fragment(None); u.query_pairs_mut().append_pair("api-version",version); Some(u)
}
fn reasoning_model(m: &str) -> bool {
    matches!(m,"o1"|"o3-mini"|"o3-mini-2025-01-31"|"o4-mini"|"o4-mini-2025-04-16"|"o3"|"o3-2025-04-16"|"gpt-5"|"gpt-5-2025-08-07"|"gpt-5-mini"|"gpt-5-mini-2025-08-07"|"gpt-5-nano"|"gpt-5-nano-2025-08-07"|"gpt-5.1"|"gpt-5.1-2025-11-13"|"gpt-5.1-chat-latest"|"gpt-5.2"|"gpt-5.2-2025-12-11"|"gpt-5.2-chat-latest"|"gpt-5.3-chat-latest"|"gpt-5.4"|"gpt-5.4-2026-03-05"|"gpt-5.4-mini"|"gpt-5.4-mini-2026-03-17"|"gpt-5.4-nano"|"gpt-5.4-nano-2026-03-17"|"gpt-5.5"|"gpt-5.5-2026-04-23"|"gpt-5.6"|"gpt-5.6-sol"|"gpt-5.6-terra"|"gpt-5.6-luna"|"gpt-6-astra"|"gpt-6-sol"|"gpt-6-luna")
}
fn openai_effort(out: &mut Value, b: &Value) {
    let m = s(&b["model"]);
    if reasoning_model(m) {
        if m == "gpt-5.3-chat-latest" { out["reasoning_effort"] = json!("medium"); }
        else if b["reasoning_effort"] == "min" { out["reasoning_effort"] = json!("minimal"); }
        else { copy(out,b,"reasoning_effort"); }
    }
}
fn cache_options(c: &AppConfig) -> (bool,i64,&'static str) {
    let d = c.get_f64("claude.cachingAtDepth",-1.0);
    (c.get_bool("claude.enableSystemPromptCache",false),if d >= 0. && d.fract() == 0. {d as i64} else {-1},if c.get_bool("claude.extendedTTL",false) {"1h"} else {"5m"})
}
async fn cacheable(state: &AppState, model: &str) -> bool {
    static CACHE: LazyLock<dashmap::DashSet<String>> = LazyLock::new(dashmap::DashSet::new);
    if CACHE.contains(model) { return true; }
    let Ok(r) = state.http_client.get(format!("{OPENROUTER}/models")).header("accept","application/json").timeout(Duration::from_secs(5)).send().await.and_then(reqwest::Response::error_for_status) else { return false };
    let Ok(v) = r.json::<Value>().await else { return false };
    let found = arr(&v["data"]).iter().find(|m| m["id"] == model).is_some_and(|m| !m["pricing"]["input_cache_write"].is_null());
    if found { CACHE.insert(model.into()); } found
}

async fn process(State(state): State<AppState>, StBody(mut b): StBody) -> Response {
    if !b["messages"].is_array() { return reply(BAD,json!({"error":"Invalid messages format"})); }
    let Some(kind) = b["type"].as_str().filter(|t| PROCESSING_TYPES.contains(t)).map(str::to_owned) else { return reply(BAD,json!({"error":"Unknown processing type"})) };
    if !kind.is_empty() && arr(&b["messages"]).iter().any(|m| !m.is_object()) { return FAIL.into_response(); }
    let msgs = post_process_prompt(take_array(&mut b["messages"]),&kind,&names(&state,&b));
    Json(json!({"messages":msgs})).into_response()
}
async fn bias(State(state): State<AppState>, Query(q): Query<HashMap<String,String>>, StBody(b): StBody) -> Response {
    let Value::Array(entries) = b else { return BAD.into_response() };
    let model = q.get("model").cloned().unwrap_or_default();
    if st_tools::get_tokenizer_model(&model) == "claude" { return Json(json!({})).into_response(); }
    let out = tokio::task::spawn_blocking(move || {
        let mut out = json!({});
        for e in entries {
            let Some(text) = e["text"].as_str().filter(|t| !t.is_empty()) else { continue };
            let ids = text.trim().starts_with('[').then(|| serde_json::from_str::<Vec<f64>>(text).ok()).flatten().map(|ns| ns.into_iter().map(|n| n.trunc().rem_euclid(4294967296.) as u32).collect()).unwrap_or_else(|| st_tools::encode_for_bias(&state,&model,text));
            for id in ids { if let Some(v) = e.get("value") { out[id.to_string()] = v.clone(); } else { remove(&mut out,&id.to_string()); } }
        }
        out
    }).await.unwrap_or_else(|_| json!({}));
    Json(out).into_response()
}

async fn generate(State(state): State<AppState>, Extension(user): Extension<UserContext>, headers: HeaderMap, StBody(b): StBody) -> Response {
    let handle = user.profile.handle.clone();
    handle_generate_with_resumable(&headers,&user.profile.handle,dispatch(state,user.directories,handle,b)).await
}

async fn dispatch(state: AppState, dirs: UserDirectories, user_handle: String, mut b: Value) -> Response {
    let source = s(&b["chat_completion_source"]).to_owned(); let source = source.as_str();
    let names = names(&state,&b);
    if b["messages"].is_array() && truth(&b["custom_prompt_post_processing"]) {
        let msgs = take_array(&mut b["messages"]); b["messages"] = post_process_prompt(msgs,s(&b["custom_prompt_post_processing"]),&names).into();
    }
    if truth(&b["json_schema"]["value"]) { b["json_schema"]["value"] = flatten_schema(&b["json_schema"]["value"],matches!(source,"makersuite"|"vertexai")); }
    if arr(&b["messages"]).iter().any(|m| !m.is_object()) { return error(BAD); }
    if source == "antigravity_acp" { return crate::antigravity_acp::generate(&state,&user_handle,b).await; }
    if matches!(source,"makersuite"|"vertexai") { return google(&state,&dirs,b,&names).await; }
    let Some(base) = base(source,&b) else { return error(BAD) };
    if source == "cometapi" { return reply(StatusCode::BAD_GATEWAY,json!({"error":{"message":"This provider is temporarily disabled."}})); }
    let key = key(&dirs,source,&b);
    if source == "azure_openai" && (key.is_empty() || azure_url(&b,false).is_none()) { return reply(BAD,json!({"error":{"message":AZURE_MISSING}})); }
    if key.is_empty() && source != "custom" && (!has_proxy(source,&b) || matches!(source,"mistralai"|"claude")) { return error(BAD); }
    let mut h = auth_headers(source,&key,&b);
    let stream = truth(&b["stream"]);
    let responses_url = responses::endpoint(source, &base, &b, "responses");
    let mut messages = b.as_object_mut().and_then(|o| o.remove("messages")).unwrap_or_default();
    let schema = &b["json_schema"]; let model = s(&b["model"]);
    let dedicated = matches!(source,"claude"|"ai21"|"mistralai"|"cohere"|"deepseek"|"xai"|"aimlapi"|"electronhub"|"chutes"|"minimax"|"azure_openai");
    let text = !dedicated && (st_tools::is_text_completion_model(model) || messages.is_string());
    let use_responses = responses_url.is_some();
    let mut url = responses_url.unwrap_or_else(|| match source {
        "claude" => format!("{base}/messages"), "cohere" => format!("{base}/chat"), "azure_openai" => azure_url(&b,false).unwrap().to_string(),
        _ if text && source != "openrouter" => format!("{base}/completions"), _ => format!("{base}/chat/completions"),
    });
    let body = if use_responses {
        match responses::request(source, &b, messages, &names) {
            Ok(body) => body,
            Err(e) => return reply(BAD, json!({"error":{"message":e.to_string()}})),
        }
    } else if source == "claude" {
        match claude_body(&state.config,&b,take_array(&mut messages),&names) {
            Ok((body,betas)) => { h["anthropic-beta"] = json!(betas); body }, Err(_) => return error(FAIL),
        }
    } else if dedicated {
        if source == "ai21" { h["accept"] = json!("application/json"); }
        dedicated_body(&state.config,source,&b,messages,&names)
    } else {
        let mut out = pick(&b,"model temperature max_tokens max_completion_tokens stream presence_penalty frequency_penalty top_p top_k logit_bias seed n");
        if !text { copy(&mut out,&b,"stop"); }
        let effort = &b["reasoning_effort"];
        let (system,depth,ttl) = cache_options(&state.config);
        match source {
            "openai"|"custom" => {
                copy(&mut out,&b,"logprobs"); if !text { positive_logprobs(&mut out,&b); }
                if source == "openai" && state.config.get_bool("openai.randomizeUserId",false) { out["user"] = json!(uuid::Uuid::new_v4().to_string()); }
                if let Some(ms) = messages.as_array_mut() { embed_openrouter_media(ms); }
            }
            "openrouter" => {
                out["plugins"] = if truth(&b["enable_web_search"]) { json!([{"id":"web"}]) } else { json!([]) };
                match s(&b["middleout"]) { "on" => out["transforms"] = json!(["middle-out"]), "off" => out["transforms"] = json!([]), _ => {} }
                out["reasoning"] = json!({"exclude":!truth(&b["include_reasoning"])});
                if truth(effort) { out["reasoning"]["effort"] = effort.clone(); }
                if truth(&b["verbosity"]) { copy(&mut out,&b,"verbosity"); }
                if !arr(&b["provider"]).is_empty() { out["provider"] = json!({"order":b["provider"],"allow_fallbacks":b["allow_fallbacks"].as_bool().unwrap_or(true)}); }
                if !arr(&b["quantizations"]).is_empty() { out["provider"]["quantizations"] = b["quantizations"].clone(); }
                if truth(&b["use_fallback"]) { out["route"] = json!("fallback"); }
                positive_logprobs(&mut out,&b); copy(&mut out,&b,"min_p top_a repetition_penalty");
                let gemini = model.contains("google/gemini");
                if gemini { out["safety_settings"] = json!(&*GEMINI_SAFETY); }
                if let Some(ms) = messages.as_array_mut() {
                    embed_openrouter_media(ms); add_openrouter_signatures(ms,model,state.config.get_bool("gemini.thoughtSignatures",true));
                    if model.starts_with("anthropic/claude") { apply_openrouter_claude_cache(ms,depth,system,Some(ttl)); }
                    if gemini && state.config.get_bool("gemini.enableSystemPromptCache",false) && cacheable(&state,model).await { apply_openrouter_claude_cache(ms,-1,true,None); }
                }
            }
            "perplexity" => {
                messages = post_process_prompt(take_array(&mut messages),"strict",&names).into(); copy(&mut out,&b,"reasoning_effort");
                if truth(schema) { out["response_format"] = json!({"type":"json_schema","json_schema":pick(schema,"value:schema")}); }
            }
            "groq"|"fireworks" => {
                if truth(schema) { out["response_format"] = schema_format(schema,true); }
                if source == "fireworks" {
                    if truth(effort) { copy(&mut out,&b,"reasoning_effort"); }
                    if let Some(chat) = b["chat_id"].as_str().filter(|id| !id.is_empty()) {
                        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(state.cookie_codec.secret.as_bytes()).expect("HMAC accepts any key");
                        mac.update(chat.as_bytes()); h["x-session-affinity"] = json!(hex::encode(&mac.finalize().into_bytes()[..8]));
                    }
                }
            }
            "nanogpt" => {
                if truth(&b["nanogpt_provider"]) { h["x-provider"] = b["nanogpt_provider"].clone(); }
                if truth(&b["nanogpt_payg_override"]) { h["x-billing-mode"] = json!("paygo"); out["billing_mode"] = json!("paygo"); }
                if truth(&b["enable_web_search"]) && !model.ends_with(":online") { out["model"] = json!(format!("{model}:online")); }
                copy(&mut out,&b,"min_p top_a repetition_penalty");
                if truth(effort) { out["reasoning"] = json!({}); if let Some(level) = [("min","none"),("low","minimal"),("medium","low"),("high","medium"),("max","high")].iter().find_map(|(k,v)| (effort == *k).then_some(*v)) { out["reasoning"]["effort"] = json!(level); } }
                if system && model.split('/').any(|p| p.starts_with("claude-") || p.starts_with("claude_")) { out["cache_control"] = json!({"enabled":true,"ttl":ttl}); }
            }
            "pollinations" => {
                if b["seed"].is_null() { out["seed"] = json!(rand::thread_rng().gen_range(0..99999999)); }
                if b["pollinations_endpoint"] != "anonymous" { copy(&mut out,&b,"reasoning_effort"); if truth(schema) { out["response_format"] = json!({"type":"json_schema","json_schema":pick(schema,"value:schema")}); } }
            }
            "moonshot"|"zai"|"siliconflow" => {
                if source != "siliconflow" { out["thinking"] = thinking(&b); }
                if source == "zai" { h["accept-language"] = json!("en-US,en"); }
                if truth(schema) {
                    let Some(ms) = messages.as_array_mut() else { return error(BAD) }; object_format(&mut out,ms,schema);
                } else if source == "moonshot" { if let Some(ms) = messages.as_array_mut() { add_assistant_prefix(ms,&[],"partial"); } }
            }
            "workers_ai" => { copy(&mut out,&b,"repetition_penalty"); if truth(schema) { out["response_format"] = json!({"type":"json_schema","json_schema":schema["value"]}); } }
            _ => return error(BAD),
        }
        if text { out["prompt"] = json!(convert_text_completion_prompt(&messages)); } else if !messages.is_null() { out["messages"] = messages; }
        if source == "custom" { yaml_merge(&mut out,&b["custom_include_body"]); }
        if matches!(source,"openai"|"custom") {
            if truth(effort) { openai_effort(&mut out,&b); if source == "custom" && model.strip_prefix("koboldcpp/").is_some_and(|v| !v.is_empty()) { copy(&mut out,&b,"reasoning_effort"); } }
            if truth(&b["verbosity"]) && (model.starts_with("gpt-5") || model.starts_with("gpt-6-")) { copy(&mut out,&b,"verbosity"); }
        }
        if !arr(&b["stop"]).is_empty() { copy(&mut out,&b,"stop"); }
        if !text && !arr(&b["tools"]).is_empty() { copy(&mut out,&b,"tools tool_choice"); }
        if truth(schema) && (source == "custom" || !truth(&out["response_format"])) { out["response_format"] = schema_format(schema,false); }
        if source == "custom" { yaml_exclude(&mut out,&b["custom_exclude_body"]); }
        out
    };
    let Ok(h) = headers(&h) else { return error(BAD) };
    let upstream = state.http_client.post(std::mem::take(&mut url)).headers(h).json(&body).send().await;
    let r = match upstream {
        Ok(r) => r, Err(e) if !dedicated || source == "azure_openai" => return reply(if dedicated {FAIL} else {StatusCode::BAD_GATEWAY},json!({"error":{"message":e.without_url().to_string()}})),
        Err(_) => return error(if source == "claude" {FAIL} else {StatusCode::OK}),
    };
    if use_responses { return responses::convert(r, stream).await; }
    if stream { return forward_fetch_response(r).await; }
    let status = r.status(); let fallback = json!({"error":true});
    let reason = status.canonical_reason().unwrap_or("Unknown error occurred");
    let value = r.json::<Value>().await;
    if !status.is_success() {
        if source == "claude" { return error(FAIL); }
        if dedicated { return reply(FAIL,value.unwrap_or_else(|_| if source == "azure_openai" {json!({"error":{"message":reason}})} else {fallback})); }
        let quota = status == StatusCode::TOO_MANY_REQUESTS && value.is_ok_and(|v| v["error"]["type"] == "insufficient_quota");
        return Json(json!({"error":{"message":reason},"quota_error":quota})).into_response();
    }
    let Ok(v) = value else { return error(if dedicated { if matches!(source,"claude"|"azure_openai") {FAIL} else {StatusCode::OK} } else {StatusCode::BAD_GATEWAY}) };
    if source == "claude" { let mut out = json!({"choices":[{"message":{"content":s(&v["content"][0]["text"])}}]}); copy(&mut out,&v,"content"); Json(out).into_response() } else { Json(v).into_response() }
}

fn thinking(b: &Value) -> Value { json!({"type":if truth(&b["include_reasoning"]) {"enabled"} else {"disabled"}}) }
fn dedicated_body(config: &AppConfig, source: &str, b: &Value, mut messages: Value, names: &PromptNames) -> Value {
    let fields = match source {
        "ai21" => "model max_tokens temperature top_p stop stream tools", "minimax" => "model temperature max_tokens stream top_p stop",
        "mistralai" => "model temperature top_p frequency_penalty presence_penalty max_tokens stream safe_prompt",
        "cohere" => "model temperature max_tokens top_k:k top_p:p seed stop:stop_sequences frequency_penalty presence_penalty",
        "azure_openai" => "temperature frequency_penalty presence_penalty top_p max_tokens max_completion_tokens stream logit_bias stop n logprobs seed tools tool_choice",
        _ => "model temperature max_tokens stream presence_penalty frequency_penalty top_p seed",
    };
    let mut out = pick(b,fields);
    let schema = &b["json_schema"]; let model = s(&b["model"]);
    let use_schema = truth(schema); let effort = truth(&b["reasoning_effort"]);
    if !arr(&b["tools"]).is_empty() && !matches!(source,"ai21"|"cohere") { copy(&mut out,b,"tools tool_choice"); }
    if use_schema {
        if matches!(source,"deepseek"|"ai21") { if let Some(ms) = messages.as_array_mut() { object_format(&mut out,ms,schema); } }
        else if source == "cohere" { out["response_format"] = json!({"type":"json_schema","schema":schema["value"]}); }
        else if source != "minimax" { out["response_format"] = schema_format(schema,!matches!(source,"xai"|"azure_openai")); }
    }
    if matches!(source,"deepseek"|"xai"|"aimlapi"|"chutes"|"azure_openai") { positive_logprobs(&mut out,b); }
    if matches!(source,"mistralai"|"xai"|"aimlapi") && !arr(&b["stop"]).is_empty() { copy(&mut out,b,"stop"); }
    match source {
        "ai21" => messages = convert_ai21_messages(take_array(&mut messages),names).into(),
        "mistralai" => {
            if b["seed"] != -1 { copy(&mut out,b,"seed:random_seed"); }
            messages = convert_mistral_messages(take_array(&mut messages),names,config.get_bool("mistral.enablePrefix",false)).into();
        }
        "cohere" => {
            messages = convert_cohere_messages(take_array(&mut messages),names).into(); out["stream"] = json!(truth(&b["stream"])); out["documents"] = json!([]);
            let mut tools = arr(&b["tools"]).to_vec();
            for t in &mut tools { if let Some(p) = t.pointer_mut("/function/parameters") { remove(p,"$schema"); } } out["tools"] = tools.into();
            if model.ends_with("08-2024") { out["safety_mode"] = json!("OFF"); }
        }
        "deepseek" => {
            if let Some(tools) = out.get_mut("tools").and_then(Value::as_array_mut) { for t in tools { if let Some(p) = t.pointer_mut("/function/parameters") { if p["required"].as_array().is_some_and(Vec::is_empty) { remove(p,"required"); } } } }
            let mut ms = post_process_prompt(take_array(&mut messages),"semi_tools",names); add_assistant_prefix(&mut ms,arr(&out["tools"]),"prefix"); add_reasoning_content_to_tool_calls(&mut ms); messages = ms.into();
            copy(&mut out,b,"stop"); out["thinking"] = thinking(b); if truth(&b["include_reasoning"]) && effort { copy(&mut out,b,"reasoning_effort"); }
        }
        "xai" => { messages = convert_xai_messages(take_array(&mut messages),names).into(); copy(&mut out,b,"n max_completion_tokens"); if effort { out["reasoning_effort"] = json!(if b["reasoning_effort"] == "high" {"high"} else {"low"}); } }
        "aimlapi" => { copy(&mut out,b,"n"); if effort { copy(&mut out,b,"reasoning_effort"); } }
        "electronhub" => {
            copy(&mut out,b,"top_k logit_bias"); if effort { copy(&mut out,b,"reasoning_effort"); } if truth(&b["enable_web_search"]) { out["web_search"] = json!(true); }
            let (sys,depth,ttl) = cache_options(config); if let Some(ms) = messages.as_array_mut().filter(|_| model.starts_with("claude-")) { apply_openrouter_claude_cache(ms,depth,sys,Some(ttl)); }
        }
        "chutes" => copy(&mut out,b,"repetition_penalty min_p top_k stop reasoning_effort logit_bias"),
        "minimax" => { messages = post_process_prompt(take_array(&mut messages),"merge_tools",names).into(); if model == "M2-her" && b["max_tokens"].as_i64().is_some_and(|v| v > 2048) { out["max_tokens"] = json!(2048); } }
        "azure_openai" => openai_effort(&mut out,b), _ => {}
    }
    if !messages.is_null() { out["messages"] = messages; } out
}

fn claude_body(config: &AppConfig, b: &Value, messages: Vec<Value>, names: &PromptNames) -> anyhow::Result<(Value,String)> {
    let model = s(&b["model"]); let sys = truth(&b["use_sysprompt"]); let tools = arr(&b["tools"]);
    let mut prompt = convert_claude_messages(messages,s(&b["assistant_prefill"]),sys,!tools.is_empty(),names)?;
    let mut out = pick(b,"model max_tokens stream temperature top_p top_k"); out["stop_sequences"] = json!(arr(&b["stop"]));
    let mut betas = vec!["output-128k-2025-02-19","context-1m-2025-08-07"];
    let (cache,depth,ttl) = cache_options(config); let marker = json!({"type":"ephemeral","ttl":ttl});
    if sys {
        let mut blocks = take_array(&mut prompt["systemPrompt"]);
        if let Some(p) = blocks.last_mut().filter(|_| cache) { p["cache_control"] = marker.clone(); } out["system"] = blocks.into();
    }
    let mut defs = Vec::new();
    if !tools.is_empty() {
        betas.push("tools-2024-05-16"); out["tool_choice"] = pick(b,"tool_choice:type");
        for f in tools.iter().filter(|t| t["type"] == "function").map(|t| &t["function"]) {
            let mut def = pick(f,"name description"); def["input_schema"] = flatten_schema(&f["parameters"],false); defs.push(def);
        }
        if let Some(def) = defs.last_mut().filter(|_| cache) { def["cache_control"] = marker; }
    }
    let starts = |ids: &[&str]| model.strip_prefix("claude-").is_some_and(|m| ids.iter().any(|p| m.starts_with(p)));
    let five = ["claude-fable","claude-opus-5","claude-sonnet-5"].iter().any(|p| model.contains(p));
    let supports_thinking = five || starts(&["3-7","opus-4","sonnet-4","haiku-4-5"]);
    let no_sampling = five || starts(&["opus-4-7","opus-4-8"]);
    let four_six = starts(&["opus-4-6","sonnet-4-6"]);
    let adaptive = no_sampling || (four_six && config.get_bool("claude.enableAdaptiveThinking",true));
    let schema = &b["json_schema"];
    if truth(schema) {
        if model.contains("claude-fable-5-1") || model.contains("claude-opus-5-5") { out["output_config"]["format"] = json!({"type":"json_schema","schema":schema["value"]}); }
        else {
            let mut def = pick(schema,"name description value:input_schema"); if !truth(&def["description"]) { def["description"] = json!("Well-formed JSON object"); }
            defs.push(def); out["tool_choice"] = pick(schema,"name"); out["tool_choice"]["type"] = json!("tool");
        }
    }
    if truth(&b["enable_web_search"]) && (supports_thinking || starts(&["3-5"])) { defs.insert(0,json!({"type":"web_search_20250305","name":"web_search"})); }
    if !tools.is_empty() || !defs.is_empty() { out["tools"] = defs.into(); }
    let mut ms = take_array(&mut prompt["messages"]); apply_claude_cache(&mut ms,depth,ttl);
    if cache || depth >= 0 { betas.extend(["prompt-caching-2024-07-31","extended-cache-ttl-2025-04-11"]); }
    if starts(&["opus-4-1","sonnet-4-5","haiku-4-5","opus-4-5","opus-4-6","sonnet-4-6"]) { remove(&mut out,if b["top_p"].as_f64().is_some_and(|p| p < 1.) {"temperature"} else {"top_p"}); }
    let max = b["max_tokens"].as_i64().unwrap_or_default(); let effort = s(&b["reasoning_effort"]);
    let budget = calculate_claude_budget_tokens(max,effort,truth(&b["stream"]),adaptive);
    if supports_thinking {
        if budget.is_string() { out["thinking"] = json!({"type":"adaptive"}); out["output_config"]["effort"] = budget; remove(&mut out,"top_k"); }
        else if five && effort == "auto" && truth(&b["include_reasoning"]) { out["thinking"] = json!({"type":"adaptive"}); }
        else if budget.is_i64() { out["thinking"] = json!({"type":"enabled","budget_tokens":budget}); if b["max_tokens"].is_i64() && max <= 1024 { out["max_tokens"] = json!(max+1024); } }
    }
    if no_sampling && out["thinking"]["type"] == "adaptive" && truth(&b["include_reasoning"]) { out["thinking"]["display"] = json!("summarized"); }
    if no_sampling || out["thinking"]["type"] == "enabled" { for k in ["temperature","top_p","top_k"] { remove(&mut out,k); } }
    if no_sampling || four_six || truth(&out["thinking"]) { if let Some(m) = ms.last_mut().filter(|m| m["role"] == "assistant") { m["role"] = json!("user"); } }
    if (no_sampling || four_six || starts(&["opus-4-5"])) && truth(&b["verbosity"]) && !truth(&out["output_config"]["effort"]) { betas.push("effort-2025-11-24"); out["output_config"]["effort"] = b["verbosity"].clone(); }
    out["messages"] = ms.into(); Ok((out,betas.join(",")))
}

fn google_body(b: &Value, messages: Vec<Value>, names: &PromptNames, signatures: bool, safety: &[Value]) -> Value {
    let model = s(&b["model"]); let vertex = b["chat_completion_source"] == "vertexai";
    let image = truth(&b["request_images"]) && matches!(model,"gemini-2.0-flash-exp"|"gemini-2.0-flash-exp-image-generation"|"gemini-2.0-flash-preview-image-generation"|"gemini-2.5-flash-image-preview"|"gemini-2.5-flash-image"|"gemini-3-pro-image"|"gemini-3.1-flash-image");
    let tools_allowed = !image && !model.contains("gemma-3");
    let sys = tools_allowed && truth(&b["use_sysprompt"]);
    let mut prompt = convert_google_prompt(messages,model,sys,names,signatures);
    let mut gen_cfg = pick(b,"max_tokens:maxOutputTokens temperature top_p:topP seed");
    gen_cfg["candidateCount"] = json!(1);
    if truth(&b["top_k"]) { copy(&mut gen_cfg,b,"top_k:topK"); }
    if !arr(&b["stop"]).is_empty() { copy(&mut gen_cfg,b,"stop:stopSequences"); }
    if no_google_sampling(model) { for k in ["candidateCount","temperature","topP","topK"] { remove(&mut gen_cfg,k); } }
    if truth(&b["json_schema"]) { gen_cfg["responseMimeType"] = json!("application/json"); copy(&mut gen_cfg,&b["json_schema"],"value:responseSchema"); }
    for k in ["responseSchema","responseMimeType"] { if !b[k].is_null() { copy(&mut gen_cfg,b,k); } }
    if image {
        gen_cfg["responseModalities"] = json!(["text","image"]);
        for (src,dst) in [("request_image_aspect_ratio","aspectRatio"),("request_image_resolution","imageSize")] {
            let val = b.get(src).map(js).unwrap_or_else(|| "undefined".into());
            if !val.is_empty() && (dst != "imageSize" || model.starts_with("gemini-3")) { gen_cfg["imageConfig"][dst] = json!(val); }
        }
    }
    let think = (model.starts_with("gemini-3") && ["pro","flash"].iter().any(|k| gemini3_family(model).starts_with(k))) || (model.starts_with("gemini-4-") && gemini4(model)) || ((model.starts_with("gemini-2.5-flash") || model.starts_with("gemini-2.5-pro")) && !model.ends_with("-image") && !model.ends_with("-image-preview"));
    if think {
        let budget = calculate_google_budget_tokens(b["max_tokens"].as_i64().unwrap_or_default(),s(&b["reasoning_effort"]),model);
        let mut config = json!({"includeThoughts":truth(&b["include_reasoning"]) && !(vertex && budget == 0)});
        if budget.is_number() { config["thinkingBudget"] = budget; } else if budget.is_string() { config["thinkingLevel"] = budget; }
        gen_cfg["thinkingConfig"] = config;
    }
    let mut out = json!({"contents":prompt["contents"].take(),"generationConfig":gen_cfg,"safetySettings":safety});
    if sys && !arr(&prompt["system_instruction"]["parts"]).is_empty() { out["systemInstruction"] = prompt["system_instruction"].take(); }
    if tools_allowed {
        let mut functions = Vec::new(); let mut custom = Vec::new();
        for t in arr(&b["tools"]) {
            let ty = s(&t["type"]);
            if ty == "function" {
                let mut f = t["function"].clone();
                if let Some(p) = f.get_mut("parameters") { remove(p,"$schema"); if p["properties"].as_object().is_some_and(|o| o.is_empty()) { remove(&mut f,"parameters"); } }
                functions.push(f);
            } else if truth(&t[ty]) { custom.push(json!({(ty):t[ty]})); }
        }
        let tools = if functions.is_empty() {
            if truth(&b["enable_web_search"]) && !model.contains("learnlm") && !matches!(model,"gemini-2.0-flash-lite"|"gemini-2.0-flash-lite-001"|"gemini-2.0-flash-lite-preview-02-05"|"gemini-robotics-er-1.5-preview") { custom.push(json!({"google_search":{}})); }
            custom
        } else { vec![json!({"function_declarations":functions})] };
        if !tools.is_empty() {
            out["tools"] = tools.into(); let choice = &b["tool_choice"];
            let config = match s(choice) {
                "none" => json!({"mode":"NONE"}), "required" => json!({"mode":"ANY"}), "auto" => json!({"mode":"AUTO"}),
                _ if truth(&choice["function"]["name"]) => json!({"mode":"ANY","allowedFunctionNames":[choice["function"]["name"]]}), _ => Value::Null,
            };
            if !config.is_null() { out["toolConfig"] = json!({"functionCallingConfig":config}); }
        }
    }
    out
}

async fn google(state: &AppState, dirs: &UserDirectories, mut b: Value, names: &PromptNames) -> Response {
    let stream = truth(&b["stream"]); let endpoint = if stream {"streamGenerateContent"} else {"generateContent"};
    let targets = match google_targets(state,dirs,&b,s(&b["model"]),endpoint,true).await {
        Ok(ts) => ts, Err(e) if b["chat_completion_source"] == "vertexai" => return reply(BAD,json!({"error":true,"message":e.to_string()})), Err(_) => return error(BAD),
    };
    let ms = take_array(&mut b["messages"]);
    let body = google_body(&b,ms,names,state.config.get_bool("gemini.thoughtSignatures",true),&targets[0].safety_settings);
    let count = targets.len();
    for (i,t) in targets.into_iter().enumerate() {
        let next = i+1 < count;
        let r = match state.http_client.post(t.url).headers(t.headers).json(&body).send().await {
            Ok(r) if next && matches!(r.status().as_u16(),404|408|429|500|502|503|504) => continue,
            Ok(r) => r, Err(_) if next => continue, Err(_) => return error(FAIL),
        };
        if stream { return forward_fetch_response(r).await; }
        let ok = r.status().is_success(); let Ok(data) = r.json::<Value>().await else { return error(FAIL) };
        if !ok { return reply(FAIL,data); }
        let name = t.api_name;
        let Some(c) = arr(&data["candidates"]).first() else {
            let mut message = format!("{name} API returned no candidate");
            if let Some(reason) = data["promptFeedback"]["blockReason"].as_str().filter(|s| !s.is_empty()) { message.push_str("\nPrompt was blocked due to : "); message.push_str(reason); }
            return Json(json!({"error":{"message":message}})).into_response();
        };
        let content = if c["content"].is_null() { &c["output"] } else { &c["content"] };
        let text = content.as_str().map(str::to_owned).unwrap_or_else(|| arr(&content["parts"]).iter().filter(|p| !truth(&p["thought"])).map(|p| s(&p["text"])).collect::<Vec<_>>().join("\n\n"));
        if text.is_empty() && !arr(&c["content"]["parts"]).iter().any(|p| truth(&p["functionCall"]) || truth(&p["inlineData"])) { return Json(json!({"error":{"message":format!("{name} Candidate text empty")}})).into_response(); }
        return Json(json!({"choices":[{"message":{"content":text}}],"responseContent":content})).into_response();
    }
    error(FAIL)
}

async fn google_models(state: &AppState, base: &str, key: &str) -> Option<Value> {
    let url = format!("{}/{}/models",base.trim_end_matches('/'),state.config.get_string("gemini.apiVersion","v1beta"));
    let mut models = Vec::new(); let mut seen = HashSet::new(); let mut page = String::new();
    loop {
        let mut req = state.http_client.get(&url).query(&[("pageSize","1000")]);
        if !key.is_empty() { req = req.query(&[("key",key)]); }
        if !page.is_empty() { req = req.query(&[("pageToken",&page)]); }
        let mut v = req.send().await.ok()?.error_for_status().ok()?.json::<Value>().await.ok()?;
        for mut m in v.get_mut("models")?.as_array_mut()?.drain(..) {
            if arr(&m["supportedGenerationMethods"]).iter().any(|x| x == "generateContent") { m["id"] = json!(m["name"].as_str()?.replacen("models/","",1)); models.push(m); }
        }
        match v.get("nextPageToken") {
            None => break, Some(t) if t == "" => break, Some(t) => { page = t.as_str()?.to_owned(); if !seen.insert(page.clone()) { return None; } }
        }
    }
    Some(json!({"data":models}))
}
fn fireworks_models(v: &Value) -> Value {
    let mut models: Vec<_> = arr(&v["models"]).iter().filter(|m| m["contextLength"].as_f64().unwrap_or_default() > 0. && m["kind"] != "EMBEDDING_MODEL")
        .map(|m| pick(m,"name:id displayName:name contextLength:context_length supportsTools:supports_tools supportsImageInput:supports_image_input")).collect();
    for id in ["glm-5p2","kimi-k2p6","kimi-k2p7-code","kimi-k3"] {
        let standard = format!("accounts/fireworks/models/{id}");
        if let Some(mut item) = models.iter().find(|m| m["id"] == standard).cloned() {
            item["id"] = json!(format!("accounts/fireworks/routers/{id}-fast")); item["name"] = json!(format!("{} (fast)",item["name"].as_str().unwrap_or("undefined"))); models.push(item);
        }
    }
    json!({"data":models})
}
async fn azure_probe(state: &AppState, b: &Value, key: &str) -> Response {
    let Some(url) = azure_url(b,true).filter(|_| !key.is_empty()) else { return reply(BAD,json!({"error":true,"message":"Azure configuration is incomplete."})) };
    let network = || reply(FAIL,json!({"error":true,"message":"Failed to connect to the Azure endpoint."}));
    let Ok(r) = state.http_client.get(url).header("api-key",key).header("accept","application/json").send().await else { return network() };
    if !r.status().is_success() {
        let code = r.status(); let default = format!("Azure Models endpoint error: {}",code.canonical_reason().unwrap_or(""));
        let message = match code.as_u16() { 400 => "API version may be invalid for this resource.", 401|403 => "Invalid API key or insufficient permissions.", 404 => "Endpoint URL appears incorrect (404).", _ => &default };
        return reply(code,json!({"error":true,"message":message}));
    }
    let probe = json!({"messages":[{"role":"user","content":"Say word Hi"}],"stream":false,"max_completion_tokens":5});
    let Ok(r) = state.http_client.post(azure_url(b,false).unwrap()).header("api-key",key).header("accept","application/json").json(&probe).send().await else { return network() };
    let m = r.json::<Value>().await.unwrap_or_default();
    Json(if truth(&m["model"]) { json!({"data":[{"id":m["model"]}]}) } else { json!({"data":[]}) }).into_response()
}

async fn status(State(state): State<AppState>, Extension(user): Extension<UserContext>, StBody(b): StBody) -> Response {
    let source = s(&b["chat_completion_source"]);
    if source == "antigravity_acp" { return crate::antigravity_acp::status(&state).await; }
    if source == "cometapi" { return error(StatusCode::OK); }
    let Some(base) = base(source,&b) else { return error(BAD) };
    if matches!(source,"claude"|"ai21"|"perplexity"|"zai"|"minimax") { return error(BAD); }
    let key = key(&user.directories,source,&b);
    if source == "azure_openai" { return azure_probe(&state,&b,&key).await; }
    if key.is_empty() && !matches!(source,"custom"|"fireworks") && !has_proxy(source,&b) { return error(BAD); }
    if source == "makersuite" { return Json(google_models(&state,&base,&key).await.unwrap_or_else(|| json!({"error":true,"bypass":true,"data":{"data":[]}}))).into_response(); }
    let models_url = responses::endpoint(source, &base, &b, "models").unwrap_or_else(|| match source {
        "fireworks" => FIREWORKS_MODELS.into(), "pollinations" => "https://gen.pollinations.ai/text/models".into(),
        "workers_ai" => format!("{}/models/search?task=Text+Generation&per_page=1000",base.trim_end_matches("/v1")),
        "deepseek" if !has_proxy(source,&b) => "https://api.deepseek.com/models".into(), "cohere" => "https://api.cohere.ai/v1/models".into(),
        "nanogpt" => format!("{base}/models?detailed=true"), "siliconflow" => format!("{base}/models?type=text&sub_type=chat"), _ => format!("{}/models",base.trim_end_matches('/')),
    });
    let empty = || Json(json!({"error":true,"data":{"data":[]}})).into_response();
    let failed = || match source { "fireworks" => empty(), "workers_ai" => error(FAIL), _ => error(StatusCode::OK) };
    let Ok(h) = headers(&auth_headers(source,&key,&b)) else { return failed() };
    let Ok(r) = state.http_client.get(models_url).headers(h).send().await else { return failed() };
    if !r.status().is_success() { return if source == "workers_ai" {error(r.status())} else {empty()}; }
    let Ok(mut v) = r.json::<Value>().await else { return failed() };
    match source {
        "fireworks" => v = fireworks_models(&v),
        "workers_ai" => { let mut models = take_array(&mut v["result"]); for m in &mut models { if m.is_object() { remove(m,"id"); if let Some(name) = m.get("name") { m["id"] = name.clone(); } } } v = json!({"data":models}); }
        "pollinations" if v.is_array() => { let mut models = take_array(&mut v); for m in &mut models { if m.is_object() && m.get("id").is_none() { if let Some(n) = m.get("name") { m["id"] = n.clone(); } } } v = json!({"data":models}); }
        "chutes" => if let Some(models) = v.get_mut("data").and_then(Value::as_array_mut) {
            models.retain(|m| truth(&m["id"]));
            for m in models { if let Some(p) = m.get_mut("pricing").filter(|p| p.get("prompt").is_some() && p.get("completion").is_some()) { p["input"] = p["prompt"].clone(); p["output"] = p["completion"].clone(); } }
        }, _ => {}
    }
    Json(v).into_response()
}

async fn multimodal(State(state): State<AppState>, Extension(user): Extension<UserContext>, Path(source): Path<String>, StBody(b): StBody) -> Response {
    let source = source.as_str(); let empty = || Json(json!([])).into_response();
    let url = match source {
        "pollinations" => "https://gen.pollinations.ai/models".into(), "nanogpt" => "https://nano-gpt.com/api/v1/models?detailed=true".into(),
        "aimlapi"|"electronhub"|"chutes"|"moonshot" => format!("{}/models",base(source,&Value::Null).unwrap()), "mistral" => "https://api.mistral.ai/v1/models".into(),
        "xai" => "https://api.x.ai/v1/language-models".into(), "workers_ai" => match workers_base(&b) { Some(p) => format!("{p}/models/search?task=Text+Generation&per_page=1000"), None => return empty() },
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let mut req = state.http_client.get(url);
    if matches!(source,"chutes"|"moonshot"|"workers_ai"|"mistral"|"xai") {
        let key = key(&user.directories,if source == "mistral" {"mistralai"} else {source},&Value::Null);
        if key.is_empty() { return empty(); } req = req.bearer_auth(key);
    }
    let Ok(r) = req.send().await else { return FAIL.into_response() }; if !r.status().is_success() { return empty(); }
    let Ok(v) = r.json::<Value>().await else { return FAIL.into_response() };
    let list = match source { "pollinations" => &v, "xai" => &v["models"], "workers_ai" => &v["result"], _ => &v["data"] };
    if !list.is_array() && matches!(source,"xai"|"mistral"|"chutes"|"moonshot"|"electronhub") { return FAIL.into_response(); }
    let mut models: Vec<_> = arr(list).iter().filter(|m| match source {
        "pollinations"|"xai"|"chutes" => arr(&m["input_modalities"]).iter().any(|x| x == "image"), "aimlapi" => arr(&m["features"]).iter().any(|x| x == "openai/chat-completion.vision"),
        "nanogpt"|"mistral" => truth(&m["capabilities"]["vision"]), "electronhub" => truth(&m["metadata"]["vision"]), "moonshot" => truth(&m["supports_image_in"]),
        "workers_ai" => arr(&m["properties"]).iter().any(|p| p["property_id"] == "vision" && p["value"] == "true"), _ => false,
    }).map(|m| m[if matches!(source,"workers_ai"|"pollinations") {"name"} else {"id"}].clone()).collect();
    if source == "xai" && !models.iter().any(|m| m == "grok-4-0709") { models.push(json!("grok-4-0709")); }
    Json(models).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn discovery_only_advertises_fast_router_with_base() {
        let v = fireworks_models(&json!({"models":[{"contextLength":123,"name":"accounts/fireworks/models/kimi-k3","displayName":"Kimi"},{"contextLength":42,"kind":"EMBEDDING_MODEL"}]}));
        assert_eq!(arr(&v["data"]).len(),2); assert_eq!(v["data"][1]["id"],"accounts/fireworks/routers/kimi-k3-fast"); assert_eq!(v["data"][1]["name"],"Kimi (fast)");
    }
    #[test]
    fn custom_yaml_order_and_nulls() {
        let mut out = json!({"a":1,"b":2}); yaml_merge(&mut out,&json!("- a: 2\n- a: null\n- c: false")); yaml_exclude(&mut out,&json!("[b]"));
        assert_eq!(out,json!({"a":null,"c":false}));
    }
    #[test]
    fn vertex_zero_budget_and_studio_neon_level() {
        let b = json!({"chat_completion_source":"vertexai","model":"gemini-2.5-flash","reasoning_effort":"min","include_reasoning":true});
        let n = PromptNames::from_request(&b,String::new());
        assert_eq!(google_body(&b,vec![],&n,true,&[])["generationConfig"]["thinkingConfig"],json!({"includeThoughts":false,"thinkingBudget":0}));
        let b = json!({"model":"gemini-4-neon","reasoning_effort":"max","temperature":1});
        let v = google_body(&b,vec![],&n,true,&[]); assert_eq!(v["generationConfig"]["thinkingConfig"]["thinkingLevel"],"xhigh"); assert_eq!(v["generationConfig"]["temperature"],1);
    }
}
