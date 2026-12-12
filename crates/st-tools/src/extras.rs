use anyhow::Result;
use axum::{Json, Router, extract::State, http::{StatusCode, header}, response::{IntoResponse, Response}, routing::post};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use st_core::{AppState, StBody, http_client::forward_fetch_response, state::json_error};

use crate::onnx_ml;

// Only the operator's configuration can select a destination for private inputs.
async fn sidecar(state: &AppState, path: &str, body: &Value) -> Option<Response> {
    let base = state.config.get_opt_string("extensions.models.serverUrl").filter(|s| !s.trim().is_empty())?;
    let url = format!("{}{path}", base.trim().trim_end_matches('/'));
    let Ok(upstream) = state.http_client.post(url).json(body).send().await else {
        return Some(json_error(StatusCode::BAD_GATEWAY, "Cannot reach local model server"));
    };
    let content_type = upstream.headers().get(header::CONTENT_TYPE).cloned();
    let mut response = forward_fetch_response(upstream).await;
    if let Some(value) = content_type { response.headers_mut().insert(header::CONTENT_TYPE, value); }
    Some(response)
}

fn respond<T: IntoResponse>(result: Result<T>) -> Response {
    match result {
        Ok(value) => value.into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")),
    }
}

fn invalid(message: &str) -> Response { json_error(StatusCode::BAD_REQUEST, message) }

fn optional_string(body: &Value, key: &str) -> bool { body[key].is_null() || body[key].is_string() }

fn binary(value: &Value) -> Option<Vec<u8>> {
    let input = value.as_str()?;
    let encoded = if input.starts_with("data:") {
        let (header, data) = input.split_once(',')?;
        header.ends_with(";base64").then_some(data)?
    } else { input };
    STANDARD.decode(encoded).ok().filter(|b| !b.is_empty())
}

pub fn classify_router() -> Router<AppState> {
    Router::new().route("/labels", post(|State(s): State<AppState>| async move {
        if let Some(r) = sidecar(&s, "/api/extra/classify/labels", &json!({})).await { return r; }
        respond(onnx_ml::classify_labels(&s).await.map(|labels| Json(json!({"labels": labels}))))
    })).route("/", post(|State(s): State<AppState>, StBody(body): StBody| async move {
        let Some(text) = body["text"].as_str().filter(|s| !s.is_empty()) else { return invalid("Expected a text string"); };
        if let Some(r) = sidecar(&s, "/api/extra/classify", &body).await { return r; }
        respond(onnx_ml::classify_text(&s, text).await.map(|scores| {
            let classification: Vec<_> = scores.into_iter().map(|(label, score)| json!({"label": label, "score": score})).collect();
            Json(json!({"classification": classification}))
        }))
    }))
}

pub fn caption_router() -> Router<AppState> {
    Router::new().route("/", post(|State(s): State<AppState>, StBody(body): StBody| async move {
        let Some(bytes) = binary(&body["image"]) else { return invalid("Expected a base64-encoded image"); };
        if let Some(r) = sidecar(&s, "/api/extra/caption", &body).await { return r; }
        respond(onnx_ml::caption_image(&s, &bytes).await.map(|caption| Json(json!({"caption": caption}))))
    }))
}

pub async fn local_speech_recognize(State(s): State<AppState>, StBody(body): StBody) -> Response {
    if !optional_string(&body, "model") || !optional_string(&body, "lang") { return invalid("model and lang must be strings"); }
    let Some(wav) = binary(&body["audio"]).filter(|b| body["audio"].as_str().is_some_and(|s| s.starts_with("data:")) && b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WAVE")) else {
        return invalid("Expected a WAV data URI in audio");
    };
    if let Some(r) = sidecar(&s, "/api/speech/recognize", &body).await { return r; }
    respond(onnx_ml::recognize_speech(&s, &wav, body["model"].as_str(), body["lang"].as_str()).await.map(|text| Json(json!({"text": text}))))
}

pub async fn local_speech_synthesize(State(s): State<AppState>, StBody(body): StBody) -> Response {
    let Some(text) = body["text"].as_str().filter(|s| !s.is_empty()) else { return invalid("Expected a text string"); };
    if !optional_string(&body, "model") { return invalid("model must be a string"); }
    let speaker = if body["speaker"].is_null() || body["speaker"] == "" { None } else {
        let Some(bytes) = binary(&body["speaker"]).filter(|b| b.len() % 4 == 0) else { return invalid("Expected a base64 float32 speaker embedding"); };
        Some(bytes.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect::<Vec<_>>())
    };
    if let Some(r) = sidecar(&s, "/api/speech/synthesize", &body).await { return r; }
    respond(onnx_ml::synthesize_speech(&s, text, body["model"].as_str(), speaker.as_deref()).await.map(|wav| ([(header::CONTENT_TYPE, "audio/wav")], wav)))
}
