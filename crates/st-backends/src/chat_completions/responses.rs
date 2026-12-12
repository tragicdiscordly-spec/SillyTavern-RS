//! Adapt Responses at the provider boundary. The UI, extensions and resumable
//! transport continue to consume the same Chat Completions shapes.
use std::{convert::Infallible, io};

use anyhow::{Result, bail, ensure};
use axum::{
    body::Body,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::io::AsyncBufReadExt;
use tokio_util::io::StreamReader;

use super::{arr, copy, embed_openrouter_media, pick, reply, s, truth, yaml_exclude, yaml_merge};

pub(super) fn endpoint(source: &str, base: &str, b: &Value, route: &str) -> Option<String> {
    if !matches!(source, "openai" | "custom") {
        return None;
    }
    let base = base.trim();
    let (path, suffix) = base.split_at(base.find(['?', '#']).unwrap_or(base.len()));
    let path = path.trim_end_matches('/');
    let root = path.strip_suffix("/responses");
    if root.is_none() && b["use_responses_api"] != true {
        return None;
    }
    let root = root
        .or_else(|| path.strip_suffix("/chat/completions"))
        .unwrap_or(path);
    Some(format!("{root}/{route}{suffix}"))
}

fn content(value: &Value) -> Result<Value> {
    if value.is_string() {
        return Ok(value.clone());
    }
    ensure!(value.is_array(), "Missing message content");
    let mut parts = Vec::new();
    for part in arr(value) {
        parts.push(match s(&part["type"]) {
            "text" => json!({"type":"input_text", "text":part["text"]}),
            "image_url" => {
                let image = &part["image_url"];
                let url = image.as_str().or_else(|| image["url"].as_str());
                ensure!(url.is_some(), "Missing image URL");
                json!({"type":"input_image", "image_url":url, "detail":image["detail"].as_str().unwrap_or("auto")})
            }
            "input_image" | "input_text" | "input_audio" | "input_file" => part.clone(),
            _ => bail!("Unsupported media type for Responses"),
        });
    }
    Ok(parts.into())
}

fn input(mut messages: Value, names: &super::PromptNames) -> Result<Value> {
    if messages.is_string() {
        return Ok(messages);
    }
    let Some(messages) = messages.as_array_mut() else {
        bail!("Expected messages for Responses")
    };
    embed_openrouter_media(messages);
    let mut items = Vec::new();
    for msg in messages {
        // Responses does not accept a message name. Preserve example and speaker labels in text.
        if msg["role"] != "tool" {
            names.rename(msg);
        }
        let role = s(&msg["role"]);
        if role == "tool" {
            items.push(
                json!({"type":"function_call_output", "call_id":msg["tool_call_id"],
                "output":content(&msg["content"])?}),
            );
            continue;
        }
        ensure!(
            matches!(role, "user" | "assistant" | "system" | "developer"),
            "Unsupported message role for Responses"
        );
        let calls = arr(&msg["tool_calls"]);
        if calls.is_empty() || truth(&msg["content"]) {
            items.push(json!({"role":role, "content":content(&msg["content"])?}));
        }
        for call in calls {
            let function = &call["function"];
            items.push(json!({"type":"function_call", "call_id":call["id"],
                "name":function["name"], "arguments":function["arguments"]}));
        }
    }
    Ok(items.into())
}

pub(super) fn request(
    source: &str,
    b: &Value,
    messages: Value,
    names: &super::PromptNames,
) -> Result<Value> {
    let mut out = json!({"model":b["model"],"input":input(messages, names)?});
    for key in ["max_output_tokens", "max_completion_tokens", "max_tokens"] {
        if !b[key].is_null() {
            out["max_output_tokens"] = b[key].clone();
            break;
        }
    }
    let model = s(&b["model"]).trim_start_matches("openai/");
    let reasoning = ["o1", "o3", "o4", "gpt-5", "gpt-6"]
        .iter()
        .any(|p| model.starts_with(p));
    if !reasoning {
        copy(&mut out, b, "temperature top_p");
    }
    let effort = s(&b["reasoning_effort"]);
    if reasoning || (source == "custom" && !model.starts_with("gpt-")) {
        if !matches!(effort, "" | "auto") {
            out["reasoning"]["effort"] = json!(if effort == "min" { "minimal" } else { effort });
        }
        if b["include_reasoning"] == true && effort != "none" && (reasoning || !effort.is_empty()) {
            out["reasoning"]["summary"] = json!("auto");
        }
    }
    if truth(&b["verbosity"]) && (model.starts_with("gpt-5") || model.starts_with("gpt-6")) {
        out["text"]["verbosity"] = b["verbosity"].clone();
    }
    let schema = &b["json_schema"];
    if schema["value"].is_object() {
        let mut format = pick(schema, "name description value:schema");
        format["type"] = json!("json_schema");
        format["strict"] = json!(schema["strict"].as_bool().unwrap_or(true));
        if !truth(&format["name"]) {
            format["name"] = json!("response");
        }
        out["text"]["format"] = format;
    }
    let mut tools = Vec::new();
    for tool in arr(&b["tools"]) {
        if tool["type"] == "function" && tool["function"].is_object() {
            let mut def = pick(&tool["function"], "name description parameters strict");
            def["type"] = json!("function");
            tools.push(def);
        } else {
            tools.push(tool.clone());
        }
    }
    if !tools.is_empty() {
        out["tools"] = tools.into();
        copy(&mut out, b, "tool_choice parallel_tool_calls");
        if let Some(name) = b["tool_choice"]["function"]["name"].as_str() {
            out["tool_choice"] = json!({"type":"function","name":name});
        }
    }
    if source == "custom" {
        yaml_merge(&mut out, &b["custom_include_body"]);
        yaml_exclude(&mut out, &b["custom_exclude_body"]);
    }
    out["stream"] = json!(truth(&b["stream"]));
    out["store"] = json!(false);
    Ok(out)
}

fn tool_call(item: &Value) -> Value {
    json!({"id":item["call_id"],"type":"function","function":pick(item,"name arguments")})
}

fn failure(v: &Value) -> Value {
    let message = v["error"]["message"]
        .as_str()
        .or_else(|| v["error"].as_str())
        .or_else(|| v["message"].as_str())
        .unwrap_or("Responses request failed");
    json!({"error":{"message":message},"quota_error":v["error"]["type"]=="insufficient_quota"})
}

fn completion(v: &Value) -> Value {
    if !v["error"].is_null() || matches!(s(&v["status"]), "failed" | "cancelled") {
        return failure(v);
    }
    let mut text = String::new();
    let mut summary = String::new();
    let mut calls = Vec::new();
    for item in arr(&v["output"]) {
        match s(&item["type"]) {
            "message" => {
                for part in arr(&item["content"]) {
                    match s(&part["type"]) {
                        "output_text" => text.push_str(s(&part["text"])),
                        "refusal" => text.push_str(s(&part["refusal"])),
                        _ => {}
                    }
                }
            }
            "reasoning" => {
                for part in arr(&item["summary"]) {
                    summary.push_str(s(&part["text"]));
                }
            }
            "function_call" => calls.push(tool_call(item)),
            _ => {}
        }
    }
    if text.is_empty() {
        text.push_str(s(&v["output_text"]));
    }
    let mut msg = json!({"role":"assistant","content":text});
    if !summary.is_empty() {
        msg["reasoning_content"] = summary.into();
    }
    let finish = if v["status"] == "incomplete" {
        if v["incomplete_details"]["reason"] == "content_filter" {
            "content_filter"
        } else {
            "length"
        }
    } else if !calls.is_empty() {
        msg["tool_calls"] = calls.into();
        "tool_calls"
    } else {
        "stop"
    };
    let mut out = json!({"object":"chat.completion","choices":[{"index":0,"message":msg,"finish_reason":finish}]});
    copy(&mut out, v, "id model created_at:created");
    if v["usage"].is_object() {
        out["usage"] = pick(
            &v["usage"],
            "input_tokens:prompt_tokens output_tokens:completion_tokens total_tokens input_tokens_details:prompt_tokens_details output_tokens_details:completion_tokens_details",
        );
    }
    out
}

fn chunk(delta: Value, finish: Value) -> Value {
    json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
}

#[derive(Default)]
struct StreamState {
    text: bool,
    summary: bool,
    calls: usize,
    done: bool,
}

impl StreamState {
    fn event(&mut self, event: Value) -> Option<Value> {
        let delta = match s(&event["type"]) {
            "response.output_text.delta" | "response.refusal.delta" => {
                self.text = true;
                json!({"content":event["delta"]})
            }
            "response.reasoning_summary_text.delta" => {
                self.summary = true;
                json!({"reasoning_content":event["delta"]})
            }
            // A complete call avoids exposing partial or malformed arguments to extensions.
            "response.output_item.done" if event["item"]["type"] == "function_call" => {
                let mut call = tool_call(&event["item"]);
                call["index"] = json!(self.calls);
                self.calls += 1;
                json!({"tool_calls":[call]})
            }
            "response.completed" | "response.incomplete" => {
                self.done = true;
                let mut result = completion(&event["response"]);
                if result["error"].is_object() {
                    return Some(result);
                }
                let choice = &mut result["choices"][0];
                let msg = &choice["message"];
                let mut tail = json!({});
                // Some compatible servers send a final snapshot without any deltas.
                if !self.text && truth(&msg["content"]) {
                    copy(&mut tail, msg, "content");
                }
                if !self.summary {
                    copy(&mut tail, msg, "reasoning_content");
                }
                let pending: Vec<_> = arr(&msg["tool_calls"])
                    .iter()
                    .enumerate()
                    .skip(self.calls)
                    .map(|(i, call)| {
                        let mut call = call.clone();
                        call["index"] = json!(i);
                        call
                    })
                    .collect();
                if !pending.is_empty() {
                    tail["tool_calls"] = pending.into();
                }
                let mut last = chunk(tail, choice["finish_reason"].take());
                copy(&mut last, &result, "usage");
                return Some(last);
            }
            "response.failed" | "response.cancelled" | "error" => {
                self.done = true;
                return Some(failure(event.get("response").unwrap_or(&event)));
            }
            _ if !event["error"].is_null() => {
                self.done = true;
                return Some(failure(&event));
            }
            _ => return None,
        };
        Some(chunk(delta, Value::Null))
    }
}

fn sse(v: Value) -> Result<String, Infallible> {
    Ok(format!("data: {v}\n\n"))
}

pub(super) async fn convert(r: reqwest::Response, stream: bool) -> Response {
    let status = r.status();
    let is_json = r
        .headers()
        .get("content-type")
        .and_then(|h| h.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    if !status.is_success() || !stream || is_json {
        let value = r.json::<Value>().await.unwrap_or_default();
        if !status.is_success() {
            return reply(status, failure(&value));
        }
        if !value["output"].is_array() && !value["output_text"].is_string() {
            return reply(StatusCode::BAD_GATEWAY, failure(&value));
        }
        if !value["error"].is_null() || matches!(s(&value["status"]), "failed" | "cancelled") {
            return reply(StatusCode::BAD_GATEWAY, failure(&value));
        }
        if !stream {
            return reply(status, completion(&value));
        }
        let single = StreamState::default()
            .event(json!({"type":"response.completed","response":value}))
            .expect("a completed response always produces a final chunk");
        return (
            [("content-type", "text/event-stream")],
            format!("data: {single}\n\ndata: [DONE]\n\n"),
        )
            .into_response();
    }

    let bytes = r.bytes_stream().map(|part| part.map_err(io::Error::other));
    let mut lines = StreamReader::new(bytes).lines();
    let body = async_stream::stream! {
        let mut state = StreamState::default();
        let mut data = String::new();
        loop {
            let Ok(line) = lines.next_line().await else { break };
            if let Some(line) = &line {
                if let Some(part) = line.strip_prefix("data:") {
                    if !data.is_empty() { data.push('\n'); }
                    data.push_str(part.trim_start());
                }
                if !line.is_empty() { continue; }
            }
            if !data.is_empty() {
                if data.trim() == "[DONE]" { state.done = true; break; }
                let Ok(event) = serde_json::from_str(&data) else { break };
                data.clear();
                if let Some(v) = state.event(event) { yield sse(v); }
            }
            if state.done || line.is_none() { break; }
        }
        if !state.done {
            yield sse(json!({"error":{"message":"Responses stream ended unexpectedly or contained invalid data"}}));
        }
        yield Ok("data: [DONE]\n\n".to_string());
    };
    (
        [
            ("content-type", "text/event-stream; charset=utf-8"),
            ("cache-control", "no-store"),
        ],
        Body::from_stream(body),
    )
        .into_response()
}
