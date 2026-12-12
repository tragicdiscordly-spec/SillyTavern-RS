use axum::{Extension, Router, body::Body, extract::{Request, State}, response::{IntoResponse,Response}, routing::post};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use http::StatusCode;
use regex::Regex;
use reqwest::multipart::{Form,Part};
use serde_json::{Value,json};
use st_core::{AppState, SecretKeys as K, UserContext, http_client::validate_untrusted_url, state::extract_form_or_json, util::trim_v1};
use st_tools::extras::{local_speech_recognize,local_speech_synthesize};
use url::Url;
use urlencoding::encode;
use crate::provider_aux::wire::{BAD,FAIL,Ctx,R,Reply,array,binary,checked,data,data_url,fail,j,label,media,need,num,routes,strv};

const ELEVEN:&str="https://api.elevenlabs.io/v1";
pub fn speech_router()->Router<AppState> {
    routes(&["/pollinations/voices","/pollinations/generate","/elevenlabs/voices","/elevenlabs/voice-settings","/elevenlabs/synthesize","/elevenlabs/history","/elevenlabs/history-audio","/elevenlabs/voices/add"],speech)
        .route("/recognize",post(local_speech_recognize)).route("/synthesize",post(local_speech_synthesize)).route("/elevenlabs/recognize",post(eleven_recognize))
}
async fn eleven_recognize(State(s):State<AppState>,Extension(u):Extension<UserContext>,req:Request)->Reply {
    let c=Ctx{s,u};let key=c.key(K::ELEVENLABS)?;let(b,f)=extract_form_or_json(req).await?;
    let form=Form::new().part("file",Part::bytes(f.ok_or(BAD)?.bytes).file_name("audio.wav").mime_str("audio/wav")?).text("model_id",need(&b,"model")?.to_owned());
    j(data(c.http().post(format!("{ELEVEN}/speech-to-text")).header("xi-api-key",key).multipart(form)).await?)
}
async fn speech(c:Ctx,op:&'static str,b:Value)->Reply {
    let h=c.http();let model=strv(&b,"model","openai-audio");
    if op=="/pollinations/voices"{let v=data(h.get("https://gen.pollinations.ai/text/models")).await?;let m=array(&v).iter().find(|m|m["name"]==model || array(&m["aliases"]).iter().any(|a|a==model)).ok_or(FAIL)?;return j(json!(m["voices"].as_array().ok_or(FAIL)?));}
    if op=="/pollinations/generate"{let v=data(h.post("https://gen.pollinations.ai/v1/chat/completions").bearer_auth(c.key(K::POLLINATIONS)?).json(&json!({"model":model,"stream":false,"modalities":["text","audio"],"seed":rand::random::<u32>(),"audio":{"format":"mp3","voice":strv(&b,"voice","alloy")},"messages":[{"role":"user","content":b["text"]}]}))).await?;
        return binary("audio/mpeg",B64.decode(v.pointer("/choices/0/message/audio/data").and_then(Value::as_str).ok_or(FAIL)?).map_err(|_|FAIL)?);}
    let key=c.key(K::ELEVENLABS)?;
    let q=match op {
        "/elevenlabs/synthesize"=>{let id=encode(need(&b,"voiceId")?);return media(h.post(format!("{ELEVEN}/text-to-speech/{id}")).header("xi-api-key",key).json(b.get("request").filter(|v|v.is_object()).ok_or(BAD)?),"audio/mpeg").await;}
        "/elevenlabs/history-audio"=>{let id=encode(need(&b,"historyItemId")?);return media(h.get(format!("{ELEVEN}/history/{id}/audio")).header("xi-api-key",key),"audio/mpeg").await;}
        "/elevenlabs/voices/add"=>{let mut f=Form::new().text("name",strv(&b,"name","Custom Voice").to_owned()).text("description",strv(&b,"description","Uploaded via SillyTavern").to_owned()).text("labels",strv(&b,"labels","").to_owned());
            for file in array(&b["files"]){if let Some((mime,raw))=file.as_str().and_then(data_url) && let Ok(bytes)=B64.decode(raw){let ext=mime_guess::get_mime_extensions_str(mime).and_then(|a|a.first().copied()).unwrap_or("wav");if let Ok(p)=Part::bytes(bytes).file_name(format!("audio.{ext}")).mime_str(mime){f=f.part("files",p);}}}h.post(format!("{ELEVEN}/voices/add")).multipart(f)}
        _=>h.get(format!("{ELEVEN}/{}",match op{"/elevenlabs/voice-settings"=>"voices/settings/default","/elevenlabs/history"=>"history",_=>"voices"})),
    };j(data(q.header("xi-api-key",key)).await?)
}
pub fn azure_router()->Router<AppState>{routes(&["/list","/generate"],|c,op,b|async move{
    let key=c.secret(K::AZURE_TTS).ok_or(StatusCode::FORBIDDEN)?;let region=label(need(&b,"region")?)?;let base=format!("https://{region}.tts.speech.microsoft.com/cognitiveservices");
    if op=="/list"{return j(data(c.http().get(format!("{base}/voices/list")).header("Ocp-Apim-Subscription-Key",key)).await?);}
    let voice=html_escape::encode_single_quoted_attribute(need(&b,"voice")?);let lang=voice.split('-').take(2).collect::<Vec<_>>().join("-");let text=html_escape::encode_text(need(&b,"text")?);
    let ssml=format!("<speak version='1.0' xmlns='http://www.w3.org/2001/10/synthesis' xml:lang='{lang}'><voice xml:lang='{lang}' name='{voice}'>{text}</voice></speak>");
    media(c.http().post(format!("{base}/v1")).header("Ocp-Apim-Subscription-Key",key).header("Content-Type","application/ssml+xml").header("X-Microsoft-OutputFormat","webm-24khz-16bit-mono-opus").body(ssml),"audio/ogg").await
})}
pub fn minimax_router()->Router<AppState>{routes(&["/generate-voice"],|c,_,b|async move{
    let error=|s:&str|fail(FAIL,axum::Json(json!({"error":s})));
    let (Ok(key),Ok(text),Ok(voice))=(c.key(K::MINIMAX),need(&b,"text"),need(&b,"voiceId"))else{return Err(fail(BAD,axum::Json(json!({"error":"Missing required parameters: text, voiceId, and apiKey are required"}))));};
    let format=strv(&b,"format","mp3");let mut body=json!({"model":strv(&b,"model","speech-02-hd"),"text":text,"stream":false,"voice_setting":{"voice_id":voice,"speed":num(&b["speed"],1.),"vol":num(&b["volume"],1.),"pitch":num(&b["pitch"],1.)},"audio_setting":{"sample_rate":num(&b["audioSampleRate"],32000.),"bitrate":num(&b["bitrate"],128000.),"format":format,"channel":1}});
    if let Ok(lang)=need(&b,"language"){body["lang"]=json!(lang);}
    let host=strv(&b,"apiHost","https://api.minimax.io").trim_end_matches('/');let r=c.http().post(format!("{host}/v1/t2a_v2")).bearer_auth(key).header("MM-API-Source","SillyTavern-TTS").json(&body).send().await?;
    let status=r.status();let v:Value=r.json().await.map_err(|_|error("Invalid response format from MiniMax API"))?;
    let code=v["base_resp"]["status_code"].as_i64().unwrap_or(0);if code==1004{return Err(error("Authentication failed - Please check your API key and API host"));}if code!=0 || !status.is_success(){return Err(error(strv(&v["base_resp"],"status_msg",strv(&v,"message","MiniMax TTS request failed"))));}
    let bytes=if let Ok(raw)=need(&v["data"],"audio"){let mut hex:String=raw.strip_prefix("0x").unwrap_or(raw).chars().filter(|c|!c.is_whitespace()).collect();if hex.is_empty(){return Err(error("Invalid audio data format"));}if hex.len()%2!=0{hex.insert(0,'0');}hex::decode(hex).map_err(|_|error("Invalid audio data format"))?}else{let url=need(&v["data"],"url").map_err(|_|error("No valid audio data"))?;checked(c.http().get(url)).await?.bytes().await?.to_vec()};
    Response::builder().header("Content-Type",match format{"wav"=>"audio/wav","pcm"=>"audio/pcm","flac"=>"audio/flac","aac"=>"audio/aac",_=>"audio/mpeg"}).header("Content-Length",bytes.len()).body(bytes.into()).map_err(|_|FAIL.into())
})}
pub fn volcengine_router()->Router<AppState>{routes(&["/generate-voice"],|c,_,b|async move{
    let app=c.secret(K::VOLCENGINE_APP_ID).ok_or(StatusCode::FORBIDDEN)?;let key=c.secret(K::VOLCENGINE_ACCESS_KEY).ok_or(StatusCode::FORBIDDEN)?;
    let additions=json!({"mute_cut_threshold":"400","mute_cut_remain_ms":"1","explicit_language":"crosslingual","enable_language_detector":true,"disable_markdown_filter":true,"cache_config":{"use_cache":true,"text_type":1}}).to_string();
    let r=c.http().post(strv(&b,"provider_endpoint","https://openspeech.bytedance.com/api/v3/tts/unidirectional")).header("X-Api-App-Id",app).header("X-Api-Access-Key",key).header("X-Api-Resource-Id",need(&b,"resource_id")?).json(&json!({"req_params":{"text":need(&b,"text")?,"speaker":need(&b,"voice_speaker")?,"audio_params":{"format":"mp3","speech_rate":num(&b["speed"],0.) as i64},"additions":additions}})).send().await?;
    if !r.status().is_success(){let log=r.headers().get("X-Tt-Logid").cloned().unwrap_or(http::HeaderValue::from_static(""));return Err(fail(FAIL,([("X-Tt-Logid",log)],format!("TTS Generation Failed: {}",r.status().canonical_reason().unwrap_or("")))));}
    let mut r = r;
    let mut audio = Vec::new();
    let mut pending = Vec::new();
    while let Some(chunk) = r.chunk().await? {
        for segment in chunk.split_inclusive(|&byte|byte == b'\n') {
            pending.extend_from_slice(segment);
            if pending.last() == Some(&b'\n') {
                volc_record(&pending, false, &mut audio)?;
                pending.clear();
            }
        }
    }
    volc_record(&pending, true, &mut audio)?;
    binary("audio/mpeg", audio)
})}

fn volc_record(line: &[u8], last: bool, out: &mut Vec<u8>) -> R<()> {
    if line.iter().all(u8::is_ascii_whitespace) { return Ok(()); }
    let v = match serde_json::from_slice::<Value>(line) {
        Ok(v) => v,
        Err(_) if !last => return Ok(()),
        Err(_) => return Err(FAIL.into()),
    };
    if !matches!(v["code"].as_i64(), Some(0 | 20000000)) {
        return Err(fail(FAIL, format!("TTS Generation Failed: {}",strv(&v,"message","stream error"))));
    }
    if let Some(raw) = v["data"].as_str() { out.extend(B64.decode(raw).map_err(|_| FAIL)?); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volcengine_handles_final_record_without_newline() {
        let mut audio = Vec::new();
        volc_record(b"invalid\n", false, &mut audio).unwrap();
        volc_record(br#"{"code":0,"data":"AQI="}"#, false, &mut audio).unwrap();
        volc_record(br#"{"code":20000000,"data":"Aw=="}"#, true, &mut audio).unwrap();
        assert_eq!(audio, [1,2,3]);
        assert!(volc_record(b"invalid", true, &mut audio).is_err());
        assert!(volc_record(br#"{"code":1}"#, false, &mut audio).is_err());
    }
}

pub fn translate_router()->Router<AppState>{routes(&["/libre","/google","/yandex","/lingva","/deepl","/onering","/deeplx","/bing"],translate)}
async fn translate(c:Ctx,op:&'static str,b:Value)->Reply {
    let h=c.http();let lang=if op=="/onering"{""}else{need(&b,"lang")?};let text=if op=="/yandex"{""}else{need(&b,"text")?};
    let lang=match (op,lang){("/libre","zh-TW")=>"zt",("/deepl"|"/deeplx","zh-CN"|"zh-TW")=>"ZH",("/bing","zh-TW")=>"zh-Hant",("/bing","zh-CN")=>"zh-Hans",("/lingva"|"/libre"|"/yandex","zh-CN"|"zh-TW")=>"zh",("/google"|"/bing"|"/libre"|"/lingva","pt-BR")|("/libre"|"/lingva"|"/yandex","pt-PT")=>"pt",_=>lang};
    let (q,ptr)=match op {
        "/libre"=>{let mut body=json!({"q":text,"source":"auto","target":lang,"format":"text"});if let Some(key)=c.secret(K::LIBRE){body["api_key"]=json!(key);} (h.post(c.key(K::LIBRE_URL)?).json(&body),"/translatedText")}
        "/google"=>{let v=data(h.get("https://translate.googleapis.com/translate_a/single").query(&[("client","gtx"),("sl","auto"),("tl",lang),("dt","t"),("q",text)])).await?;let parts=v[0].as_array().ok_or(FAIL)?;return Ok(parts.iter().filter_map(|p|p[0].as_str()).collect::<String>().into_response());}
        "/yandex"=>{let mut pairs:Vec<_>=b["chunks"].as_array().ok_or(BAD)?.iter().filter_map(Value::as_str).map(|s|("text",s)).collect();pairs.push(("lang",lang));let url=format!("https://translate.yandex.net/api/v1/tr.json/translate?ucid={}&srv=android&format=text",uuid::Uuid::new_v4().simple());let v=data(h.post(url).form(&pairs)).await?;return Ok(v["text"].as_array().ok_or(FAIL)?.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",").into_response());}
        "/lingva"=>{let base=c.secret(K::LINGVA_URL).unwrap_or_else(||"https://lingva.ml/api/v1".into());(h.get(format!("{}/auto/{}/{}",base.trim_end_matches('/'),encode(lang),encode(text))),"/translation")}
        "/deepl"=>{let url=if b["endpoint"]=="pro"{"https://api.deepl.com/v2/translate"}else{"https://api-free.deepl.com/v2/translate"};let formality=c.s.config.get_string("deepl.formality","default");let mut form=vec![("text",text),("target_lang",lang)];if matches!(lang,"de"|"fr"|"it"|"es"|"nl"|"ja"|"ru"|"pt-BR"|"pt-PT"){form.push(("formality",&formality));}(h.post(url).header("Authorization",format!("DeepL-Auth-Key {}",c.key(K::DEEPL)?)).header("Accept","application/json").form(&form),"/translations/0/text")}
        "/onering"=>{let mut url=Url::parse(&c.secret(K::ONERING_URL).unwrap_or_else(||"http://127.0.0.1:4990/translate".into())).map_err(|_|BAD)?;url.set_query(None);(h.get(url).query(&[("text",text),("from_lang",need(&b,"from_lang")?),("to_lang",need(&b,"to_lang")?)]),"/result")}
        "/deeplx"=>(h.post(c.secret(K::DEEPLX_URL).unwrap_or_else(||"http://127.0.0.1:1188/translate".into())).header("Accept","application/json").json(&json!({"text":text,"source_lang":"auto","target_lang":lang})),"/data"),
        _=>{let token=checked(h.get("https://edge.microsoft.com/translate/auth")).await?.text().await?;(h.post("https://api-edge.cognitive.microsofttranslator.com/translate").query(&[("api-version","3.0"),("to",lang)]).bearer_auth(token.trim()).json(&json!([{"Text":text}])),"/0/translations/0/text")}
    };let v=data(q).await?;Ok(v.pointer(ptr).and_then(Value::as_str).ok_or(FAIL)?.to_owned().into_response())
}

const UA:&str="Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/123.0.0.0 Safari/537.36";
fn browser(q:reqwest::RequestBuilder)->reqwest::RequestBuilder{[("Accept","text/html"),("User-Agent",UA),("Accept-Language","en-US,en;q=0.5"),("Accept-Encoding","gzip, deflate, br"),("Connection","keep-alive"),("Cache-Control","no-cache"),("Pragma","no-cache"),("TE","trailers"),("DNT","1"),("Sec-Fetch-Dest","document"),("Sec-Fetch-Mode","navigate"),("Sec-Fetch-Site","none"),("Sec-Fetch-User","?1")].into_iter().fold(q,|q,(k,v)|q.header(k,v))}
pub fn search_router()->Router<AppState>{routes(&["/serpapi","/transcript","/searxng","/tavily","/koboldcpp","/serper","/zai","/visit"],search)}
async fn visit(c: &Ctx, b: &Value) -> Reply {
    use std::{net::IpAddr, time::Duration};
    let mut target = need(b, "url")?.to_owned();
    for _ in 0..=5 {
        let url = validate_untrusted_url(&target).await.map_err(|_| BAD)?;
        if !url.username().is_empty() || url.password().is_some() { return Err(BAD.into()); }
        let host = url.host_str().ok_or(BAD)?;
        let port = url.port_or_known_default().ok_or(BAD)?;
        let addrs: Vec<_> = tokio::net::lookup_host((host, port)).await.map_err(|_| BAD)?.collect();
        for addr in &addrs {
            let ip = match addr.ip() { IpAddr::V6(v) => v.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v)), ip => ip };
            if ip.is_unspecified() || ip.is_multicast() || st_core::http_client::is_private_ip(ip)
                || matches!(ip, IpAddr::V4(v) if v.octets()[0] == 0 || v.is_broadcast()) { return Err(BAD.into()); }
        }
        let addr = addrs.first().ok_or(BAD)?;
        // Validation alone is insufficient if the HTTP transport resolves the name again.
        let client = &c.s.untrusted_http_client;
        let r = if url.scheme() == "http" {
            let mut pinned = url.clone();
            pinned.set_ip_host(addr.ip()).map_err(|_| BAD)?;
            browser(client.get(pinned)).header("Host",host).send().await?
        } else {
            // TLS needs the original hostname for SNI. reqwest resolver overrides are per-client.
            let request = browser(client.get(url.clone())).build()?;
            reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(15)).timeout(Duration::from_secs(30))
                .resolve_to_addrs(host,&addrs).build()?.execute(request).await?
        };
        if r.status().is_redirection() {
            let location = r.headers().get("Location").and_then(|v|v.to_str().ok()).ok_or(FAIL)?;
            target = url.join(location).map_err(|_| FAIL)?.to_string();
            continue;
        }
        if !r.status().is_success() { return Err(FAIL.into()); }
        let mime = r.headers().get("Content-Type").and_then(|v|v.to_str().ok()).unwrap_or("application/octet-stream").to_owned();
        if b["html"].as_bool().unwrap_or(true) {
            if !mime.to_ascii_lowercase().contains("text/html") { return Err(FAIL.into()); }
            return binary("text/html; charset=utf-8", r.text().await?);
        }
        return binary(&mime, Body::from_stream(r.bytes_stream()));
    }
    Err(FAIL.into())
}

async fn search(c:Ctx,op:&'static str,b:Value)->Reply {
    let h = c.http();
    if op == "/visit" { return visit(&c, &b).await; }
    if op=="/transcript"{let lang=strv(&b,"lang","");let get=|url:&str|{let q=h.get(url).header("User-Agent",UA);if lang.is_empty(){q}else{q.header("Accept-Language",lang)}};
        let html=checked(get("https://www.youtube.com/watch").query(&[("v",need(&b,"id")?)])).await?.text().await?;
        let result:R<String>=async {let raw=html.split_once("\"captions\":").ok_or(FAIL)?.1;let v=serde_json::Deserializer::from_str(raw).into_iter::<Value>().next().ok_or(FAIL)?.map_err(|_|FAIL)?;let tracks=array(&v["playerCaptionsTracklistRenderer"]["captionTracks"]);let track=tracks.iter().find(|t|lang.is_empty() || t["languageCode"]==lang).ok_or(FAIL)?;let xml=checked(get(track["baseUrl"].as_str().ok_or(FAIL)?)).await?.text().await?;
            let re=Regex::new(r#"<text start="[^"]*" dur="[^"]*">([^<]*)</text>"#).unwrap();Ok(re.captures_iter(&xml).map(|m|html_escape::decode_html_entities(&html_escape::decode_html_entities(&m[1])).into_owned()).collect::<Vec<_>>().join(" "))}.await;
        return if b["json"]==true{j(json!({"transcript":result.unwrap_or_default(),"html":html}))}else{Ok(result?.into_response())};}
    let query=need(&b,"query")?;
    let q=match op {
        "/serpapi"=>h.get("https://serpapi.com/search.json").query(&[("q",query),("api_key",&c.key(K::SERPAPI)?)]),
        "/searxng"=>{let base=Url::parse(need(&b,"baseUrl")?).map_err(|_|BAD)?;let page=checked(browser(h.get(base.clone()))).await?.text().await?;
            if let Some(m)=Regex::new(r#"href="(/client[^"\n]+\.css)""#).unwrap().captures(&page){browser(h.get(base.join(&m[1]).map_err(|_|BAD)?)).send().await?;}
            let mut q=browser(h.get(base.join("/search").map_err(|_|BAD)?)).query(&[("q",query)]);for k in ["preferences","categories"]{if let Ok(s)=need(&b,k){q=q.query(&[(k,s)]);}}return binary("text/html; charset=utf-8",checked(q).await?.text().await?);}
        "/tavily"=>h.post("https://api.tavily.com/search").json(&json!({"query":query,"api_key":c.key(K::TAVILY)?,"search_depth":"basic","topic":"general","include_answer":true,"include_raw_content":false,"include_images":b["include_images"]==true,"include_image_descriptions":false,"include_domains":[],"max_results":10})),
        "/koboldcpp"=>{let url=trim_v1(need(&b,"url")?);h.post(format!("{url}/api/extra/websearch")).headers(c.headers(strv(&b,"api_type",""),b["secret_id"].as_str(),&url)).body(json!({"q":query}).to_string())}
        "/serper"=>h.post(if b["images"]==true{"https://google.serper.dev/images"}else{"https://google.serper.dev/search"}).header("X-API-KEY",c.key(K::SERPER)?).json(&json!({"q":query})),
        _=>h.post("https://api.z.ai/api/paas/v4/web_search").bearer_auth(c.key(K::ZAI)?).json(&json!({"search_engine":"search-prime","search_query":query})),
    };j(data(q).await?)
}
