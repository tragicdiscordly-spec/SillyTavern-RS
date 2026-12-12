use axum::{Extension, Router, body::Body, extract::{Request, State}, routing::post};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use futures_util::StreamExt;
use http::{HeaderValue, StatusCode};
use serde_json::{Value,json};
use sha2::{Digest,Sha256};
use st_core::{AppState, http_client::forward_fetch_response, state::extract_form_or_json, util::trim_v1};
use crate::provider_aux::wire::{BAD, FAIL, Cancel, Ctx, Reply, array, binary, checked, data, fail, j, need, pick, routes, strv};

pub fn text_completions_router() -> Router<AppState> {
    routes(&["/status","/generate","/props","/ollama/download","/ollama/caption-image","/llamacpp/props","/llamacpp/slots","/tabby/download"], text)
}
fn paths(ty:&str)->(&'static str,&'static str) {
    match ty {
        "generic"|"ooba"|"vllm"|"aphrodite"|"koboldcpp"|"infermaticai"|"featherless"=>("/v1/models","/v1/completions"),
        "llamacpp"=>("/v1/models","/completion"), "openrouter"=>("/v1/models","/v1/chat/completions"),
        "dreamgen"=>("/api/openai/v1/models","/api/openai/v1/completions"), "mancer"=>("/oai/v1/models","/oai/v1/completions"),
        "tabby"=>("/v1/model/list","/v1/completions"), "togetherai"=>("/api/models?&info","/v1/completions"),
        "ollama"=>("/api/tags","/api/generate"), "huggingface"=>("/info","/v1/completions"), _=>("","")
    }
}
fn project(ty: &str, mut b: Value, keep_alive: i64, batch: i64) -> Value {
    let keys=match ty {
        "generic"=>{if let Some(a)=b.get_mut("stop").and_then(Value::as_array_mut){a.truncate(4);} "model prompt stream temperature top_p frequency_penalty presence_penalty stop seed logit_bias logprobs max_tokens n best_of"}
        "togetherai"=>"model prompt max_tokens temperature top_p top_k repetition_penalty min_p presence_penalty frequency_penalty stream stop",
        "infermaticai"=>"model prompt max_tokens temperature top_p top_k repetition_penalty stream stop presence_penalty frequency_penalty min_p seed ignore_eos n best_of min_tokens spaces_between_special_tokens skip_special_tokens logprobs",
        "vllm"|"featherless"=>"model prompt best_of echo frequency_penalty logit_bias logprobs max_tokens n presence_penalty seed stop stream suffix temperature top_p user use_beam_search top_k min_p repetition_penalty length_penalty early_stopping stop_token_ids ignore_eos min_tokens skip_special_tokens spaces_between_special_tokens truncate_prompt_tokens include_stop_str_in_output response_format guided_json guided_regex guided_choice guided_grammar guided_decoding_backend guided_whitespace_pattern",
        "openrouter"=>{let order=b.as_object_mut().and_then(|o|o.remove("provider")).unwrap_or_default();
            if !array(&order).is_empty(){b["provider"]=json!({"order":order,"allow_fallbacks":b["allow_fallbacks"].as_bool().unwrap_or(true)});}
            if !array(&b["quantizations"]).is_empty(){b["provider"]["quantizations"]=b["quantizations"].clone();}
            "max_tokens temperature top_k top_p presence_penalty frequency_penalty repetition_penalty min_p top_a seed logit_bias model stream prompt stop provider include_reasoning"}
        "ollama"=>{if batch>0{b["num_batch"]=json!(batch);}
            let mut out=pick(&b,"model prompt"); out["stream"]=json!(b["stream"].as_bool().unwrap_or(false));out["raw"]=json!(true);out["keep_alive"]=json!(keep_alive);
            out["options"]=pick(&b,"num_predict num_ctx num_batch stop temperature repeat_penalty presence_penalty frequency_penalty top_k top_p tfs_z typical_p seed repeat_last_n min_p");return out;}
        _=>return b,
    };pick(&b,keys)
}
async fn text(c:Ctx,op:&'static str,mut b:Value)->Reply {
    if matches!(op,"/status"|"/generate"){b["api_server"]=json!(need(&b,"api_server")?.replacen("localhost","127.0.0.1",1));}
    let ty=strv(&b,"api_type","").to_owned();
    let server=need(&b,if matches!(op,"/llamacpp/slots"|"/llamacpp/props"|"/ollama/caption-image"){"server_url"}else{"api_server"})?;
    let h=c.http(); let base=trim_v1(server);
    let headers=c.headers(&ty,b["secret_id"].as_str(),server);
    let get=|path:&str| h.get(format!("{base}{path}")).header("Content-Type","application/json").headers(headers.clone());
    match op {
        "/status"=>{
            let r=get(paths(&ty).0).send().await?; if !r.status().is_success(){return Err(BAD.into());}
            let express=r.headers().get("x-powered-by").is_some_and(|v|v=="Express");
            let mut v=r.json::<Value>().await?;
            let rename = (ty == "togetherai" && v.is_array()) || (ty == "ollama" && v["models"].is_array());
            let list = if ty == "huggingface" { Vec::new() } else {
                let rows = if rename && ty == "togetherai" { Some(&mut v) }
                    else { v.get_mut(if rename { "models" } else { "data" }) };
                let mut rows = std::mem::take(rows.and_then(Value::as_array_mut).ok_or(BAD)?);
                if rename { for model in &mut rows {
                    if model.get("id").is_none() && model.get("name").is_some() { model["id"] = model["name"].clone(); }
                } }
                rows
            };
            let mut result=list.first().map(|m|strv(m,"id","Valid")).unwrap_or("Valid").to_owned();let mut tokenize=false;
            if ty=="ooba" && !express {if let Ok(v)=data(get("/v1/internal/model/info")).await{result=strv(&v,"model_name",&result).into(); tokenize=true;}}
            if ty=="tabby" {if let Ok(r)=get("/v1/model").send().await{if !r.status().is_success(){result="None".into();}else if let Ok(v)=r.json::<Value>().await{result=strv(&v,"id",&result).into();}}}
            let mut resp=j(json!({"result":result,"data":list}))?;if tokenize{resp.headers_mut().insert("x-supports-tokenization",HeaderValue::from_static("true"));}Ok(resp)
        }
        "/props"=>{let mut q=h.get(format!("{base}/props")).headers(headers);if ty=="llamacpp" && let Ok(model)=need(&b,"model"){q=q.query(&[("model",model)]);}
            let r=q.send().await?;if !r.status().is_success(){return Err(BAD.into());}let mut v=r.json::<Value>().await?;
            let tmpl=v["chat_template"].as_str().ok_or(FAIL)?;let tmpl=if ty=="llamacpp"{tmpl.strip_suffix('\0').map(|s|format!("{s}\n"))}else{None}.unwrap_or_else(||tmpl.into());
            v["chat_template_hash"]=json!(hex::encode(Sha256::digest(tmpl.as_bytes())));v["chat_template"]=json!(tmpl);j(v)}
        "/generate"=>{let streaming=b["stream"]==true;
            let payload = project(&ty, b, c.s.config.get_i64("ollama.keepAlive", -1), c.s.config.get_i64("ollama.batchSize", -1));
            let mut cancel=Cancel((ty=="koboldcpp").then(||h.post(format!("{base}/api/extra/abort")).headers(headers.clone())));
            let r=h.post(format!("{base}{}",paths(&ty).1)).headers(headers).json(&payload).send().await;
            let r=match r{Ok(r)=>r,Err(e)=>{cancel.0=None;return j(json!({"error":true,"status":"UNKNOWN","response":e.without_url().to_string()}));}};
            if streaming{return stream(r,cancel,ty=="ollama").await;}
            let status=r.status(); if !status.is_success(){let raw=r.text().await.unwrap_or_default();cancel.0=None;return j(json!({"error":true,"status":status.as_u16(),"response":raw}));}
            let v=r.json::<Value>().await;cancel.0=None;let mut v=match v {Ok(v)=>v,Err(e)=>return j(json!({"error":true,"status":"UNKNOWN","response":e.without_url().to_string()}))};
            if ty == "infermaticai" {
                let choices: Vec<_> = array(&v["choices"]).iter().map(|item| {
                    let mut out = pick(item, "text logprobs index");
                    if let Ok(content) = need(&item["message"], "content") { out["text"] = json!(content); }
                    out
                }).collect();
                v.as_object_mut().ok_or(FAIL)?.insert("choices".into(), Value::Array(choices));
            }
            j(v)
        }
        "/ollama/download"=>{checked(h.post(format!("{}/api/pull",server.trim_end_matches('/'))).json(&json!({"name":need(&b,"name")?,"stream":false}))).await?;j(json!({"ok":true}))}
        "/ollama/caption-image"=>{let v=data(h.post(format!("{base}/api/generate")).json(&json!({"model":need(&b,"model")?,"prompt":b["prompt"],"images":[b["image"]],"stream":false}))).await?;j(json!({"caption":need(&v,"response").map_err(|_|FAIL)?}))}
        "/llamacpp/props"=>j(data(h.get(format!("{base}/props"))).await?),
        "/llamacpp/slots"=>{let q=match need(&b,"action")?{"info"=>h.get(format!("{base}/slots")),action@("erase"|"restore"|"save")=>{let id=b["id_slot"].as_str().map(str::to_owned).unwrap_or_else(||b["id_slot"].to_string());if id.is_empty()||!id.bytes().all(|c|c.is_ascii_digit()){return Err(BAD.into());}let payload=if action=="erase"{json!({})}else{json!({"filename":need(&b,"filename")?})};h.post(format!("{base}/slots/{id}?action={action}")).json(&payload)},_=>return Err(BAD.into())};j(data(q).await?)}
        _=>{let base=server.trim_end_matches('/');let perm=data(h.get(format!("{base}/v1/auth/permission")).header("Content-Type","application/json").headers(headers.clone())).await?;
            if perm["permission"]!="admin"{return Err(fail(StatusCode::FORBIDDEN,axum::Json(json!({"error":true}))));}
            checked(h.post(format!("{base}/v1/download")).headers(headers).json(&b)).await?;j(json!({"ok":true}))}
    }
}
fn ollama_event(line: &[u8]) -> std::io::Result<bytes::Bytes> {
    let v: Value = serde_json::from_slice(line)?;
    let chunk = json!({"choices":[{"text":strv(&v,"response",""),"thinking":strv(&v,"thinking","")}]});
    Ok(format!("data: {chunk}\n\n").into())
}
async fn stream(r:reqwest::Response,mut cancel:Cancel,ollama:bool)->Reply {
    if !r.status().is_success(){let out=forward_fetch_response(r).await;cancel.0=None;return Ok(out);}
    let stream=async_stream::try_stream!{
        let mut guard=cancel;let mut s=r.bytes_stream();let mut pending=Vec::new();
        while let Some(chunk)=s.next().await {let chunk=chunk.map_err(std::io::Error::other)?;
            if !ollama {yield chunk;continue;}
            for segment in chunk.split_inclusive(|&b|b==b'\n'){pending.extend_from_slice(segment);if pending.last()==Some(&b'\n'){if !pending.iter().all(u8::is_ascii_whitespace){yield ollama_event(&pending)?;}pending.clear();}}
        }
        if ollama && !pending.iter().all(u8::is_ascii_whitespace){yield ollama_event(&pending)?;}
        guard.0 = None; if ollama{yield bytes::Bytes::from_static(b"data: [DONE]\n\n");}
    };
    binary("text/event-stream",Body::from_stream(stream.map(|v:Result<bytes::Bytes,std::io::Error>|v)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_projections_omit_absent_and_local_fields() {
        let input = json!({"api_server":"http://localhost", "prompt":"abc", "seed":0});
        assert_eq!(project("generic", input.clone(), -1, -1), json!({"prompt":"abc", "seed":0}));
        let ollama = project("ollama", input, 60, 16);
        assert_eq!(ollama, json!({"prompt":"abc", "stream":false, "raw":true, "keep_alive":60,
            "options":{"num_batch":16,"seed":0}}));
        let or = project("openrouter", json!({"provider":["test"], "allow_fallbacks":false,
            "quantizations":["fp8"]}), -1, -1);
        assert_eq!(or, json!({"provider":{"order":["test"], "allow_fallbacks":false, "quantizations":["fp8"]}}));
    }

    #[test]
    fn ollama_record_becomes_one_sse_event() {
        let event = ollama_event("{\"response\":\"€\\n\",\"thinking\":\"x\"}\r\n".as_bytes()).unwrap();
        let text = std::str::from_utf8(&event).unwrap();
        let payload = text.strip_prefix("data: ").unwrap().strip_suffix("\n\n").unwrap();
        let parsed: Value = serde_json::from_str(payload).unwrap();
        assert_eq!(parsed, json!({"choices":[{"text":"€\n", "thinking":"x"}]}));
    }
}

pub fn kobold_router()->Router<AppState>{routes(&["/generate","/status","/embed"],kobold).route("/transcribe-audio",post(transcribe))}
async fn kobold(c:Ctx,op:&'static str,b:Value)->Reply {
    let h=c.http();if op=="/embed"{let server=need(&b,"server")?;let mut url=url::Url::parse(server).map_err(|_|BAD)?;url.set_path("/api/extra/embeddings");
        let mut v=data(h.post(url).headers(c.headers("koboldcpp",None,server)).body(json!({"input":b["items"]}).to_string())).await?;
        let rows = v.get_mut("data").and_then(Value::as_array_mut).ok_or(FAIL)?;
        for row in rows.iter_mut() {
            if let Some(batch) = row.as_array_mut() { *row = batch.first_mut().ok_or(FAIL)?.take(); }
        }
        rows.sort_by_key(|row| row["index"].as_i64().unwrap_or_default());
        let embeddings: Vec<_> = rows.iter_mut().map(|row| row.get_mut("embedding").map(Value::take)).collect();
        return j(json!({"model":strv(&v,"model","unknown"),"embeddings":embeddings}));}
    let base=need(&b,"api_server")?.replacen("localhost","127.0.0.1",1);let base=base.trim_end_matches('/');
    if op=="/status"{let get=|p|data(h.get(format!("{base}/{p}")));let (un,cpp,model)=tokio::join!(get("v1/info/version"),get("extra/version"),get("v1/model"));let mut out=json!({});
        for (k,v) in [("koboldUnitedVersion",un.unwrap_or(json!({"result":"0.0.0"}))),("koboldCppVersion",cpp.unwrap_or_default()),("model",model.unwrap_or(json!({"result":"no_connection"}))) ]{if let Some(v)=v.get("result"){out[k]=if k=="model" && v=="ReadOnly"{json!("no_connection")}else{v.clone()};}}return j(out);}
    let mut body=pick(&b,"prompt max_context_length max_length");for k in ["use_story","use_memory","use_authors_note","use_world_info"]{body[k]=json!(false);}
    if b["gui_settings"]!=true{body.as_object_mut().unwrap().extend(pick(&b,"rep_pen rep_pen_range rep_pen_slope temperature tfs top_a top_k top_p min_p typical sampler_order use_default_badwordsids mirostat mirostat_eta mirostat_tau grammar sampler_seed stop_sequence").as_object().unwrap().clone());body["singleline"]=json!(b["singleline"]==true);}
    let streaming=b["streaming"]==true;let path=if streaming{"extra/generate/stream"}else{"v1/generate"};let mut cancel=Cancel((b["can_abort"]==true).then(||h.post(format!("{base}/extra/abort"))));
    let r=h.post(format!("{base}/{path}")).headers(c.headers("",None,base)).json(&body).send().await;
    let Ok(r)=r else{cancel.0=None;return j(json!({"error":true}));};if streaming{return stream(r,cancel,false).await;}
    if !r.status().is_success(){let raw=r.text().await.unwrap_or_default();cancel.0=None;let v:Value=serde_json::from_str(&raw).unwrap_or_default();return Err(fail(BAD,axum::Json(json!({"error":{"message":strv(&v["detail"],"msg",&raw)}}))));}
    let v=r.json().await;cancel.0=None;j(v.unwrap_or(json!({"error":true})))
}
async fn transcribe(State(s):State<AppState>,Extension(u):Extension<st_core::UserContext>,req:Request)->Reply {
    let c=Ctx{s,u};let (b,file)=extract_form_or_json(req).await?;let server=need(&b,"server")?;let mut url=url::Url::parse(server).map_err(|_|BAD)?;url.set_path("/api/extra/transcribe");
    j(data(c.http().post(url).headers(c.headers("koboldcpp",None,server)).body(json!({"prompt":"","audio_data":B64.encode(file.ok_or(BAD)?.bytes)}).to_string())).await?)
}
