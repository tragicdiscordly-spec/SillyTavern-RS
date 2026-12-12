pub(super) mod wire {
    use axum::{Router, http::StatusCode, response::{IntoResponse, Response}};
    use serde_json::Value;
    use st_core::AppState;
    use std::future::Future;
    use axum::{Extension, extract::State, routing::post};
    use st_core::{StBody, UserContext, http_client::{apply_header_map, build_additional_headers}, secrets::read_secret};

    pub(crate) struct Ctx { pub s: AppState, pub u: UserContext }
    impl Ctx {
        pub fn http(&self) -> &reqwest::Client { &self.s.http_client }
        pub fn secret(&self, name: &str) -> Option<String> { read_secret(&self.u.directories, name) }
        pub fn key(&self, name: &str) -> R<String> { self.secret(name).ok_or_else(|| BAD.into()) }
        pub fn headers(&self, ty: &str, id: Option<&str>, url: &str) -> http::HeaderMap {
            let mut h = http::HeaderMap::new();
            apply_header_map(&mut h, &build_additional_headers(&self.s.config, &self.u.directories, ty, id, Some(url)));
            h
        }
    }
    #[derive(Debug)]
    pub(crate) struct Failure(pub Response);
    impl IntoResponse for Failure { fn into_response(self) -> Response { self.0 } }
    impl From<StatusCode> for Failure { fn from(s: StatusCode) -> Self { Self(s.into_response()) } }
    impl From<reqwest::Error> for Failure { fn from(_: reqwest::Error) -> Self { FAIL.into() } }
    pub(crate) const BAD: StatusCode = StatusCode::BAD_REQUEST;
    pub(crate) const FAIL: StatusCode = StatusCode::INTERNAL_SERVER_ERROR;
    pub(crate) type R<T> = Result<T, Failure>;
    pub(crate) type Reply = R<Response>;
    pub(crate) fn routes<F, Fut>(paths: &'static [&'static str], f: F) -> Router<AppState>
    where F: Fn(Ctx, &'static str, Value) -> Fut + Copy + Send + Sync + 'static,
          Fut: Future<Output = Reply> + Send + 'static {
        paths.iter().copied().fold(Router::new(), |r, path| r.route(path, post(move |State(s), Extension(u), StBody(b)| async move {
            if !b.is_object() { return Err(BAD.into()); }
            f(Ctx { s, u }, path, b).await
        })))
    }
    pub(crate) fn j(v: Value) -> Reply { Ok(axum::Json(v).into_response()) }
    pub(crate) fn fail(status: StatusCode, body: impl IntoResponse) -> Failure { Failure((status, body).into_response()) }
    pub(crate) fn strv<'a>(b: &'a Value, k: &str, default: &'a str) -> &'a str { b[k].as_str().filter(|s| !s.is_empty()).unwrap_or(default) }
    pub(crate) fn need<'a>(b: &'a Value, k: &str) -> R<&'a str> { b[k].as_str().filter(|s| !s.is_empty()).ok_or_else(|| BAD.into()) }
    pub(crate) fn num(v: &Value, d: f64) -> f64 { v.as_f64().or_else(|| v.as_str()?.parse().ok()).filter(|n| n.is_finite()).unwrap_or(d) }
    pub(crate) fn array(v: &Value) -> &[Value] { v.as_array().map(Vec::as_slice).unwrap_or_default() }
    pub(crate) fn pick(v: &Value, keys: &str) -> Value { Value::Object(keys.split_whitespace().filter_map(|k| Some((k.into(), v.get(k)?.clone()))).collect()) }
    pub(crate) async fn checked(q: reqwest::RequestBuilder) -> R<reqwest::Response> {
        let r = q.send().await?;
        if r.status().is_success() { Ok(r) } else { Err(fail(FAIL, r.text().await.unwrap_or_default())) }
    }
    pub(crate) async fn data(q: reqwest::RequestBuilder) -> R<Value> { Ok(checked(q).await?.json().await?) }
    pub(crate) fn binary(mime: &str, body: impl Into<axum::body::Body>) -> Reply {
        Response::builder().header(http::header::CONTENT_TYPE, mime).body(body.into()).map_err(|_| FAIL.into())
    }
    pub(crate) async fn media(q: reqwest::RequestBuilder, mime: &str) -> Reply { binary(mime, axum::body::Body::from_stream(checked(q).await?.bytes_stream())) }
    pub(crate) fn label(s: &str) -> R<&str> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') { Err(BAD.into()) } else { Ok(s) }
    }
    pub(crate) fn data_url(s: &str) -> Option<(&str,&str)> { s.strip_prefix("data:")?.split_once(";base64,") }
    pub(crate) struct Cancel(pub Option<reqwest::RequestBuilder>);
    impl Drop for Cancel { fn drop(&mut self) { if let Some(q) = self.0.take() { tokio::spawn(async move { let _ = q.send().await; }); } } }
}
use axum::{Extension, Router, extract::{Request, State}, http::StatusCode, response::IntoResponse, routing::post};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde_json::{Value, json};
use st_core::{AppState, SecretKeys as K, state::extract_form_or_json};
use urlencoding::encode;
use wire::{Ctx, Reply, R, BAD, FAIL, array, binary, checked, data, data_url, fail, j, label, media, need, num, pick, routes, strv};

const OPENAI: &str = "https://api.openai.com/v1";
const OR: &str = "https://openrouter.ai/api/v1";
const NANO: &str = "https://nano-gpt.com/api";
const EH: &str = "https://api.electronhub.ai/v1";
const GROQ: &str = "https://api.groq.com/openai/v1";
const MISTRAL: &str = "https://api.mistral.ai/v1";
const ZAI: &str = "https://api.z.ai/api/paas/v4";

pub fn openai_router() -> Router<AppState> {
    let mut r = routes(&["/caption-image", "/generate-voice", "/custom/generate-voice", "/electronhub/generate-voice", "/chutes/generate-voice", "/electronhub/models", "/chutes/models/embedding", "/nanogpt/models/embedding", "/siliconflow/models/embedding", "/workers-ai/models/embedding", "/generate-image", "/generate-video"], openai);
    for (path, key, base) in [("/transcribe-audio", K::OPENAI, OPENAI), ("/groq/transcribe-audio", K::GROQ, GROQ), ("/mistral/transcribe-audio", K::MISTRALAI, MISTRAL), ("/zai/transcribe-audio", K::ZAI, ZAI), ("/chutes/transcribe-audio", K::CHUTES, "")] {
        r = r.route(path, post(move |State(s), Extension(u), req: Request| async move {
            let c = Ctx { s, u };
            let key = c.key(key)?;
            let (b, file) = extract_form_or_json(req).await?;
            let bytes = file.ok_or(BAD)?.bytes;
            let model = need(&b, "model")?;
            if base.is_empty() {
                let m = label(model)?;
                let v = data(c.http().post(format!("https://{m}.chutes.ai/transcribe")).bearer_auth(key).json(&json!({"audio_b64":B64.encode(bytes)}))).await?;
                let text: String = v.as_array().ok_or(FAIL)?.iter().map(|v| strv(v,"text","")).collect();
                return j(json!({"text":text.trim()}));
            }
            use reqwest::multipart::{Form, Part};
            let mut form = Form::new().part("file", Part::bytes(bytes).file_name("audio.wav").mime_str("audio/wav")?).text("model",model.to_owned());
            if let Some(lang) = b["language"].as_str().filter(|s| !s.is_empty()) { form = form.text("language",lang.to_owned()); }
            j(data(c.http().post(format!("{base}/audio/transcriptions")).bearer_auth(key).multipart(form)).await?)
        }));
    }
    r
}

fn account(b: &Value) -> R<String> {
    let id = need(b,"workers_ai_account_id")?.trim();
    if id.is_empty() { return Err(BAD.into()); }
    Ok(format!("https://api.cloudflare.com/client/v4/accounts/{}/ai", encode(id)))
}
async fn openai(c: Ctx, op: &'static str, b: Value) -> Reply {
    let h = c.http();
    match op {
        "/caption-image" => caption_openai(&c,&b).await,
        "/generate-image" => j(data(h.post(format!("{OPENAI}/images/generations")).bearer_auth(c.key(K::OPENAI)?).json(&b)).await?),
        "/generate-video" => {
            let key = c.key(K::OPENAI)?;
            let job = data(h.post(format!("{OPENAI}/videos")).bearer_auth(&key).json(&json!({"prompt":b["prompt"],"model":strv(&b,"model","sora-2"),"size":strv(&b,"size","720x1280"),"seconds":b.get("seconds").cloned().unwrap_or(json!("8"))}))).await?;
            let url = format!("{OPENAI}/videos/{}", encode(job["id"].as_str().ok_or(FAIL)?));
            for i in 0..30 { wait_video(i).await;
                match data(h.get(&url).bearer_auth(&key)).await?["status"].as_str() {
                    Some("failed") => return Err(FAIL.into()),
                    Some("completed") => return j(json!({"format":"mp4","data":B64.encode(checked(h.get(format!("{url}/content")).bearer_auth(&key)).await?.bytes().await?)})),
                    _ => (),
                }
            }
            Err(StatusCode::GATEWAY_TIMEOUT.into())
        }
        p if p.ends_with("generate-voice") => {
            let mut body = json!({"model":strv(&b,"model","tts-1"),"voice":strv(&b,"voice","alloy"),"speed":num(&b["speed"],1.),"response_format":"mp3"});
            let (url,key) = match p {
                "/custom/generate-voice" => { body["input"]=json!(strv(&b,"input","")); body["response_format"]=json!(strv(&b,"response_format","mp3")); (need(&b,"provider_endpoint")?.to_owned(),c.secret(K::CUSTOM_OPENAI_TTS).unwrap_or_default()) }
                "/chutes/generate-voice" => { body=json!({"text":b["input"],"voice":strv(&b,"voice","af_heart"),"speed":num(&b["speed"],1.)}); ("https://chutes-kokoro.chutes.ai/speak".into(),c.key(K::CHUTES)?) }
                "/electronhub/generate-voice" => { body=b.clone(); body["speed"]=json!(num(&b["speed"],1.)); body["model"]=json!(strv(&b,"model","tts-1")); body["response_format"]=json!("mp3"); (format!("{EH}/audio/speech"),c.key(K::ELECTRONHUB)?) }
                _ => {body["input"]=b["text"].clone(); if b["instructions"].is_string() {body["instructions"]=b["instructions"].clone();} (format!("{OPENAI}/audio/speech"),c.key(K::OPENAI)?)}
            };
            let r = checked(h.post(url).bearer_auth(key).json(&body)).await?;
            let mime = if p.starts_with("/electronhub") || p.starts_with("/chutes") {r.headers().get("content-type").and_then(|v|v.to_str().ok()).unwrap_or("audio/mpeg")} else {"audio/mpeg"}.to_owned();
            binary(&mime,axum::body::Body::from_stream(r.bytes_stream()))
        }
        _ => {
            let (url,key,field) = match op {
                "/electronhub/models" => (format!("{EH}/models"),K::ELECTRONHUB,"data"),
                "/chutes/models/embedding" => ("https://api.chutes.ai/chutes/?template=embedding&include_public=true&limit=999".into(),K::CHUTES,"items"),
                "/nanogpt/models/embedding" => (format!("{NANO}/v1/embedding-models"),K::NANOGPT,"data"),
                "/siliconflow/models/embedding" => (format!("https://api.siliconflow.{}/v1/models?type=text&sub_type=embedding",if b["siliconflow_endpoint"]=="cn" {"cn"}else{"com"}),K::SILICONFLOW,"data"),
                _ => (format!("{}/models/search?task=Text+Embeddings&per_page=100",account(&b)?),K::WORKERS_AI,"result"),
            };
            let mut q=h.get(url).bearer_auth(c.key(key)?);
            if key==K::NANOGPT {q=q.header("Accept-Encoding","identity");}
            let mut v=data(q).await?;
            if key==K::ELECTRONHUB && !v[field].is_array() {return j(json!([]));}
            let models = v.get_mut(field).and_then(Value::as_array_mut).ok_or(FAIL)?;
            if key == K::WORKERS_AI {
                for model in models.iter_mut() {
                    let name = model["name"].clone();
                    model.as_object_mut().ok_or(FAIL)?.insert("id".into(), name);
                }
            }
            j(Value::Array(std::mem::take(models)))
        }
    }
}
pub fn google_router() -> Router<AppState> {
    routes(&["/caption-image", "/list-voices", "/generate-voice", "/list-native-voices", "/generate-native-tts", "/generate-image", "/generate-video"], google)
}
struct GoogleApi { base: String, model_url: String, headers: http::HeaderMap, vertex: bool }
async fn google_api(c: &Ctx, b: &Value, model: &str) -> R<GoogleApi> {
    let vertex = b["api"] == "vertexai";
    let proxy = strv(b,"reverse_proxy","").trim_end_matches('/');
    let mut headers = http::HeaderMap::new();
    let (base, prefix, header, token) = if !vertex {
        let host = if proxy.is_empty() {"https://generativelanguage.googleapis.com"} else {proxy};
        let key = if proxy.is_empty() {c.key(K::MAKERSUITE)?} else {strv(b,"proxy_password","").to_owned()};
        (format!("{host}/{}",c.s.config.get_string("gemini.apiVersion","v1beta")),String::new(),"x-goog-api-key",key)
    } else if !proxy.is_empty() {
        (format!("{proxy}/v1"),"/publishers/google".into(),"authorization",format!("Bearer {}",strv(b,"proxy_password","")))
    } else {
        let region = label(strv(b,"vertexai_region","us-central1"))?;
        let region = if region=="all" {"global"} else {region};
        let host = match region {"global"=>"aiplatform.googleapis.com".into(),"eu"|"us"=>format!("aiplatform.{region}.rep.googleapis.com"),_=>format!("{region}-aiplatform.googleapis.com")};
        let (project, header, token) = match strv(b,"vertexai_auth_mode","express") {
            "express" => (strv(b,"vertexai_express_project_id","").to_owned(),"x-goog-api-key",c.key(K::VERTEXAI)?),
            "full" => {
                use jsonwebtoken::{Algorithm,EncodingKey,Header};
                let sa:Value=serde_json::from_str(&c.key(K::VERTEXAI_SERVICE_ACCOUNT)?).map_err(|_|BAD)?;
                let project=need(&sa,"project_id")?.to_owned();
                const TOKEN:&str="https://oauth2.googleapis.com/token";
                let now=chrono::Utc::now().timestamp();
                let claims=json!({"iss":need(&sa,"client_email")?,"scope":"https://www.googleapis.com/auth/cloud-platform","aud":TOKEN,"iat":now,"exp":now+3600});
                let key=EncodingKey::from_rsa_pem(need(&sa,"private_key")?.as_bytes()).map_err(|_|BAD)?;
                let jwt=jsonwebtoken::encode(&Header::new(Algorithm::RS256),&claims,&key).map_err(|_|FAIL)?;
                let token=data(c.http().post(TOKEN).form(&[("grant_type","urn:ietf:params:oauth:grant-type:jwt-bearer"),("assertion",jwt.as_str())])).await?;
                (project,"authorization",format!("Bearer {}",token["access_token"].as_str().ok_or(FAIL)?))
            }
            _=>return Err(BAD.into()),
        };
        let prefix=if project.is_empty(){"/publishers/google".into()}else{format!("/projects/{}/locations/{region}/publishers/google",encode(&project))};
        (format!("https://{host}/v1"),prefix,header,token)
    };
    headers.insert(header,http::HeaderValue::from_str(&token).map_err(|_|BAD)?);
    Ok(GoogleApi{model_url:format!("{base}{prefix}/models/{}",encode(model)),base,headers,vertex})
}
fn wav(pcm: &[u8], rate: u32) -> R<Vec<u8>> {
    let n=u32::try_from(pcm.len()).ok().filter(|n|*n<=u32::MAX-36).ok_or(FAIL)?;
    let mut v=Vec::with_capacity(pcm.len()+44);
    v.extend(b"RIFF"); v.extend((n+36).to_le_bytes()); v.extend(b"WAVEfmt "); v.extend(16u32.to_le_bytes());
    v.extend(1u16.to_le_bytes()); v.extend(1u16.to_le_bytes()); v.extend(rate.to_le_bytes()); v.extend(rate.checked_mul(2).ok_or(FAIL)?.to_le_bytes());
    v.extend(2u16.to_le_bytes()); v.extend(16u16.to_le_bytes()); v.extend(b"data"); v.extend(n.to_le_bytes()); v.extend(pcm); Ok(v)
}
const VOICES:&str="Zephyr:Bright Puck:Upbeat Charon:Informative Kore:Firm Fenrir:Excitable Leda:Youthful Orus:Firm Aoede:Breezy Callirhoe:Easy-going Autonoe:Bright Enceladus:Breathy Iapetus:Clear Umbriel:Easy-going Algieba:Smooth Despina:Smooth Erinome:Clear Algenib:Gravelly Rasalgethi:Informative Laomedeia:Upbeat Achernar:Soft Alnilam:Firm Schedar:Even Gacrux:Mature Pulcherrima:Forward Achird:Friendly Zubenelgenubi:Casual Vindemiatrix:Gentle Sadachbia:Lively Sadaltager:Knowledgeable Sulafat:Warm";
const LANGUAGES:&str="auto:Automatic|af:Afrikaans|sq:Albanian|am:Amharic|ar:Arabic|hy:Armenian|az:Azerbaijani|eu:Basque|be:Belarusian|bn:Bengali|bs:Bosnian|bg:Bulgarian|ca:Catalan|ceb:Cebuano|ny:Chichewa|zh-CN:Chinese (Simplified)|zh-TW:Chinese (Traditional)|co:Corsican|hr:Croatian|cs:Czech|da:Danish|nl:Dutch|en:English|eo:Esperanto|et:Estonian|tl:Filipino|fi:Finnish|fr:French|fy:Frisian|gl:Galician|ka:Georgian|de:German|el:Greek|gu:Gujarati|ht:Haitian Creole|ha:Hausa|haw:Hawaiian|iw:Hebrew|hi:Hindi|hmn:Hmong|hu:Hungarian|is:Icelandic|ig:Igbo|id:Indonesian|ga:Irish|it:Italian|ja:Japanese|jw:Javanese|kn:Kannada|kk:Kazakh|km:Khmer|rw:Kinyarwanda|ko:Korean|ku:Kurdish (Kurmanji)|ky:Kyrgyz|lo:Lao|la:Latin|lv:Latvian|lt:Lithuanian|lb:Luxembourgish|mk:Macedonian|mg:Malagasy|ms:Malay|ml:Malayalam|mt:Maltese|mi:Maori|mr:Marathi|mn:Mongolian|my:Myanmar (Burmese)|ne:Nepali|no:Norwegian|or:Odia|ps:Pashto|fa:Persian|pl:Polish|pt:Portuguese|pa:Punjabi|ro:Romanian|ru:Russian|sm:Samoan|gd:Scots Gaelic|sr:Serbian|st:Sesotho|sn:Shona|sd:Sindhi|si:Sinhala|sk:Slovak|sl:Slovenian|so:Somali|es:Spanish|su:Sundanese|sw:Swahili|sv:Swedish|tg:Tajik|ta:Tamil|tt:Tatar|te:Telugu|th:Thai|tr:Turkish|tk:Turkmen|uk:Ukrainian|ur:Urdu|ug:Uyghur|uz:Uzbek|vi:Vietnamese|cy:Welsh|xh:Xhosa|yi:Yiddish|yo:Yoruba|zu:Zulu";
async fn google(c:Ctx,op:&'static str,b:Value)->Reply {
    let h=c.http();
    match op {
        "/list-native-voices"=>return j(json!({"voices":VOICES.split_whitespace().filter_map(|s|s.split_once(':')).map(|(name,desc)|json!({"name":name,"voice_id":name,"lang":"en-US","description":desc})).collect::<Vec<_>>()})),
        "/list-voices"=>return j(Value::Object(LANGUAGES.split('|').filter_map(|s|s.split_once(':')).map(|(k,v)|(k.into(),json!(v))).collect())),
        "/generate-voice"=>{
            let lang=strv(&b,"voice","en");let mut text=need(&b,"text")?;let mut audio=Vec::new();
            while !text.is_empty(){let end=text.char_indices().nth(180).map(|(i,_)|i).unwrap_or(text.len());let end=if end<text.len(){text[..end].rfind(char::is_whitespace).filter(|i|*i>0).unwrap_or(end)}else{end};
                audio.extend(checked(h.get("https://translate.google.com/translate_tts").query(&[("ie","UTF-8"),("client","tw-ob"),("tl",lang),("q",&text[..end])])).await?.bytes().await?);text=text[end..].trim_start();}
            return binary("audio/mpeg",audio);
        }
        _=>(),
    }
    let (model,method)=match op {"/generate-image"=>(strv(&b,"model","imagen-3.0-generate-002"),"predict"),"/generate-video"=>(strv(&b,"model","veo-3.1-generate-preview"),"predictLongRunning"),"/generate-native-tts"=>(need(&b,"model")?,"generateContent"),_=>(strv(&b,"model","gemini-2.0-flash"),"generateContent")};
    let api=google_api(&c,&b,model).await?;let seed=num(&b["seed"],(rand::random::<u32>()%1_000_000) as f64);
    let payload=match op {
        "/generate-image"|"/generate-video"=>{
            let mut p=if op=="/generate-image" {
                let mut p=json!({"sampleCount":1,"aspectRatio":strv(&b,"aspect_ratio","1:1"),"outputOptions":{"mimeType":"image/jpeg","compressionQuality":100}});
                if api.vertex{p["seed"]=json!(seed as i64);p["enhancePrompt"]=json!(b["enhance"]==true);p["language"]=json!("auto");p["addWatermark"]=json!(false);if let Ok(n)=need(&b,"negative_prompt"){p["negativePrompt"]=json!(n);}}
                if !model.starts_with("imagegeneration"){let person=c.s.config.get_string("gemini.image.personGeneration","allow_adult");if !person.is_empty(){p["personGeneration"]=json!(person);}p["safetySetting"]=json!(if api.vertex{"block_only_high"}else{"block_low_and_above"});}p
            }else{json!({"aspectRatio":strv(&b,"aspect_ratio","16:9"),"personGeneration":"allow_all","negativePrompt":strv(&b,"negative_prompt",""),"durationSeconds":num(&b["seconds"],6.).clamp(if model.contains("veo-3"){4.}else{5.},8.) as i64})};
            if op=="/generate-video" && model.contains("veo-3"){p["seed"]=json!(seed as i64);}
            json!({"instances":[{"prompt":strv(&b,"prompt","")}],"parameters":p})
        }
        _=>{
            let mut safety=vec!["HARASSMENT","HATE_SPEECH","SEXUALLY_EXPLICIT","DANGEROUS_CONTENT","CIVIC_INTEGRITY"];
            if api.vertex{safety.extend(["IMAGE_HATE","IMAGE_DANGEROUS_CONTENT","IMAGE_HARASSMENT","IMAGE_SEXUALLY_EXPLICIT","JAILBREAK"]);}
            let mut parts=vec![json!({"text":if op=="/caption-image"{&b["prompt"]}else{&b["text"]}})];
            if op=="/caption-image"{let(mime,img)=data_url(need(&b,"image")?).ok_or(BAD)?;parts.push(json!({"inlineData":{"mimeType":mime,"data":img}}));}
            let mut p=json!({"contents":[{"role":"user","parts":parts}],"safetySettings":safety.into_iter().map(|cat|json!({"category":format!("HARM_CATEGORY_{cat}"),"threshold":"OFF"})).collect::<Vec<_>>()});
            if op=="/generate-native-tts"{p["generationConfig"]=json!({"responseModalities":["AUDIO"],"speechConfig":{"voiceConfig":{"prebuiltVoiceConfig":{"voiceName":b["voice"]}}}});}p
        }
    };
    let r=h.post(format!("{}:{method}",api.model_url)).headers(api.headers.clone()).json(&payload).send().await?;
    if !r.status().is_success(){let status=r.status();return if op=="/generate-native-tts"{let err=r.json::<Value>().await?;Err(fail(status,axum::Json(json!({"error":strv(&err["error"],"message","TTS request failed")}))))}else{Err(FAIL.into())};}
    let v=r.json::<Value>().await?;
    match op {
        "/caption-image"=>caption(v.pointer("/candidates/0/content/parts/0/text")),
        "/generate-native-tts"=>{
            let inline=v.pointer("/candidates/0/content/parts/0/inlineData").ok_or(FAIL)?;
            let raw=B64.decode(inline["data"].as_str().ok_or(FAIL)?).map_err(|_|FAIL)?;let mime=strv(inline,"mimeType","application/octet-stream");
            if mime.to_ascii_lowercase().contains("audio/l16"){let rate=mime.split("rate=").nth(1).and_then(|s|s.split(|c:char|!c.is_ascii_digit()).next()?.parse().ok()).unwrap_or(24000);binary("audio/wav",wav(&raw,rate)?)}else{binary(mime,raw)}
        }
        "/generate-image"=>j(json!({"image":v.pointer("/predictions/0/bytesBase64Encoded").and_then(Value::as_str).ok_or(FAIL)?})),
        _=>{
            let name=v["name"].as_str().ok_or(FAIL)?;
            for i in 0..30 {wait_video(i).await;
                let q=if api.vertex{h.post(format!("{}:fetchPredictOperation",api.model_url)).json(&json!({"operationName":name}))}else{h.get(format!("{}/{}",api.base,name.trim_start_matches('/')))};
                let job=data(q.headers(api.headers.clone())).await?;
                if job["done"]!=true{continue;}
                if api.vertex{return j(json!({"video":job.pointer("/response/videos/0/bytesBase64Encoded").and_then(Value::as_str).ok_or(FAIL)?}));}
                let uri=job.pointer("/response/generateVideoResponse/generatedSamples/0/video/uri").and_then(Value::as_str).ok_or(FAIL)?;
                let url=url::Url::parse(uri).map_err(|_|FAIL)?;let base=url::Url::parse(&api.base).map_err(|_|FAIL)?;
                let mut q=h.get(url.clone());if url.origin()==base.origin(){q=q.headers(api.headers.clone());}
                return j(json!({"video":B64.encode(checked(q).await?.bytes().await?)}));
            } Err(StatusCode::GATEWAY_TIMEOUT.into())
        }
    }
}

async fn wait_video(i:u64) {tokio::time::sleep(std::time::Duration::from_secs(5+i)).await;}

async fn caption_openai(c:&Ctx,b:&Value) -> Reply {
    let api=need(b,"api")?;
    let proxy=strv(b,"reverse_proxy","");
    let local=matches!(api,"vllm"|"ooba"|"koboldcpp"|"llamacpp");
    let (base,key) = match api {
        "openai"=>(OPENAI,K::OPENAI), "mistral"=>(MISTRAL,K::MISTRALAI), "groq"=>(GROQ,K::GROQ), "xai"=>("https://api.x.ai/v1",K::XAI), "moonshot"=>("https://api.moonshot.ai/v1",K::MOONSHOT),
        "openrouter"=>(OR,K::OPENROUTER), "aimlapi"=>("https://api.aimlapi.com/v1",K::AIMLAPI), "electronhub"=>(EH,K::ELECTRONHUB), "chutes"=>("https://llm.chutes.ai/v1",K::CHUTES), "nanogpt"=>("https://nano-gpt.com/api/v1",K::NANOGPT),
        "cohere"=>("https://api.cohere.ai/v2",K::COHERE), "pollinations"=>(if b["pollinations_endpoint"]=="anonymous" {"https://text.pollinations.ai/v1"}else{"https://gen.pollinations.ai/v1"},K::POLLINATIONS),
        "zai"=>(if b["zai_endpoint"]=="coding" {"https://api.z.ai/api/coding/paas/v4"}else{ZAI},K::ZAI), "workers_ai"=>("",K::WORKERS_AI), "custom"=>(need(b,"server_url")?,K::CUSTOM),
        "ooba"=>("",K::OOBA),"vllm"=>("",K::VLLM),"llamacpp"=>("",K::LLAMACPP),"koboldcpp"=>("",K::KOBOLDCPP), _=>return Err(BAD.into())
    };
    let use_proxy=!proxy.is_empty() && matches!(api,"openrouter"|"openai"|"moonshot"|"zai");
    let url=if local {format!("{}/v1/chat/completions",st_core::util::trim_v1(need(b,"server_url")?))} else if api=="workers_ai" {format!("{}/v1/chat/completions",account(b)?)} else if api=="cohere" {format!("{base}/chat")} else {format!("{}/chat/completions",if use_proxy {proxy}else{base}.trim_end_matches('/'))};
    let secret=if use_proxy || (!proxy.is_empty() && matches!(api,"xai"|"mistral")) {strv(b,"proxy_password","").into()} else if local || api=="custom" {c.secret(key).unwrap_or_default()} else if api=="pollinations" && b["pollinations_endpoint"]=="anonymous" {"anonymous".into()} else {c.key(key)?};
    let image=need(b,"image")?;
    let part=if api=="zai" && image.starts_with("data:video/") {json!({"type":"video_url","video_url":{"url":image}})}else{json!({"type":"image_url","image_url":{"url":image}})};
    let mut msgs=Vec::new();
    let system=c.s.config.get_string("openai.captionSystemPrompt","");
    if !system.is_empty() {msgs.push(json!({"role":if api=="groq" {"user"}else{"system"},"content":system}));}
    msgs.push(json!({"role":"user","content":[{"type":"text","text":b["prompt"]},part]}));
    let mut body=json!({"model":b["model"],"messages":msgs});
    match api {"ooba"=>body["temperature"]=json!(0.1),"zai"=>body["max_tokens"]=json!(4096),"pollinations"=>body["seed"]=json!(rand::random::<u32>()),_=>()}
    let mut q=c.http().post(&url).bearer_auth(secret);
    if matches!(api,"aimlapi"|"openrouter") {q=q.header("HTTP-Referer","https://sillytavern.app").header("X-Title","SillyTavern");}
    if api=="custom" {
        let yaml=|k| serde_yaml::from_str::<Value>(strv(b,k,"")).unwrap_or_default();
        for field in ["custom_include_body", "custom_include_headers"] {
            let patch = yaml(field);
            let objects = patch.as_object().into_iter().chain(array(&patch).iter().filter_map(Value::as_object));
            for obj in objects {
                if field == "custom_include_body" { body.as_object_mut().unwrap().extend(obj.clone()); }
                else { for (k,v) in obj { q = q.header(k.as_str(), v.as_str().map(str::to_owned).unwrap_or_else(||v.to_string())); } }
            }
        }
        let ex = yaml("custom_exclude_body");
        let keys = array(&ex).iter().filter_map(Value::as_str).chain(ex.as_str())
            .chain(ex.as_object().into_iter().flat_map(|o|o.keys().map(String::as_str)));
        for k in keys { body.as_object_mut().unwrap().remove(k); }
    }
    let v=data(q.headers(c.headers(strv(b,"api_type",""),b["secret_id"].as_str(),&url)).json(&body)).await?;
    caption(v.pointer("/choices/0/message/content").or_else(||v.pointer("/message/content/0/text")))
}
pub fn openrouter_router() -> Router<AppState> {
    routes(&["/models/providers", "/models/multimodal", "/models/embedding", "/models/image", "/credits", "/image/generate"], openrouter)
}
async fn openrouter(c: Ctx, op: &'static str, b: Value) -> Reply {
    let h = c.http();
    let get = |path: &str| h.get(format!("{OR}{path}")).header("Accept", "application/json");
    match op {
        "/credits" => {
            let v = data(get("/credits").bearer_auth(c.key(K::OPENROUTER)?)).await?;
            let total = num(&v["data"]["total_credits"],0.); let usage = num(&v["data"]["total_usage"],0.);
            j(json!({"remaining":total-usage,"total_credits":total,"total_usage":usage}))
        }
        "/image/generate" => {
            let payload = json!({"model":need(&b,"model")?,"messages":[{"role":"user","content":need(&b,"prompt")?}],"modalities":["image"],"image_config":{"aspect_ratio":strv(&b,"aspect_ratio","1:1")}});
            let v = data(h.post(format!("{OR}/chat/completions")).bearer_auth(c.key(K::OPENROUTER)?).header("HTTP-Referer","https://sillytavern.app").header("X-Title","SillyTavern").json(&payload)).await?;
            let (mime,img) = v.pointer("/choices/0/message/images/0/image_url/url").and_then(Value::as_str).and_then(data_url).filter(|(_,s)|!s.is_empty()).ok_or(FAIL)?;
            j(json!({"format":match mime {"image/jpeg"=>"jpg",s=>mime_guess::get_mime_extensions_str(s).and_then(|e|e.first().copied()).unwrap_or("png")},"image":img}))
        }
        "/models/providers" => {
            let r = get(&format!("/models/{}/endpoints",need(&b,"model")?)).send().await?;
            if !r.status().is_success() {return j(json!([]));}
            let v = r.json::<Value>().await?;
            j(array(&v["data"]["endpoints"]).iter().map(|e|e["provider_name"].clone()).collect())
        }
        _ => {
            let (input,output) = match op {"/models/image"=>("text","image"),"/models/embedding"=>("text","embeddings"),_=>("image","text")};
            let r = get("/models").query(&[("output_modalities",output)]).send().await?;
            if !r.status().is_success() {return j(json!([]));}
            let v = r.json::<Value>().await?;
            let mut rows:Vec<_> = array(&v["data"]).iter().filter(|m| {
                let a = &m["architecture"];
                array(&a["input_modalities"]).iter().any(|s|s==input) && array(&a["output_modalities"]).iter().any(|s|s==output)
            }).collect();
            rows.sort_by(|a,b|strv(a,"id","").cmp(strv(b,"id","")));
            j(rows.into_iter().map(|m|match output {"image"=>json!({"value":m["id"],"text":strv(m,"name",strv(m,"id",""))}),"embeddings"=>pick(m,"id name"),_=>m["id"].clone()}).collect())
        }
    }
}

pub fn nanogpt_router() -> Router<AppState> { routes(&["/models/providers", "/credits"], nanogpt) }
async fn nanogpt(c: Ctx, op: &'static str, b: Value) -> Reply {
    if op=="/models/providers" {
        let empty=json!({"supportsProviderSelection":false,"providers":[]});
        let model=need(&b,"model").map_err(|_|fail(BAD,axum::Json(empty.clone())))?;
        let r=c.http().get(format!("{NANO}/models/{}/providers",encode(model))).header("Accept","application/json").send().await?;
        if !r.status().is_success(){return j(empty);}
        let v=r.json::<Value>().await?;
        let providers:Vec<_>=array(&v["providers"]).iter().filter(|p|p["available"]!=false).filter_map(|p|p["provider"].as_str().filter(|s|!s.is_empty())).collect();
        return j(json!({"supportsProviderSelection":v["supportsProviderSelection"]==true,"providers":providers}));
    }
    let key=c.key(K::NANOGPT)?;
    let auth=|q:reqwest::RequestBuilder|q.header("Accept","application/json").header("x-api-key",&key);
    let (bal,sub)=tokio::join!(data(auth(c.http().post(format!("{NANO}/check-balance")))),data(auth(c.http().get(format!("{NANO}/subscription/v1/usage")))));
    let bal=bal?;let mut result=json!({"usd_balance":num(&bal["usd_balance"],0.),"nano_balance":num(&bal["nano_balance"],0.),"subscription":null});
    if let Ok(v)=sub && v["active"]==true {
        let mut sub=json!({"active":true,"state":strv(&v,"state",""),"allowOverage":v["allowOverage"]==true,"period":{"currentPeriodEnd":strv(&v["period"],"currentPeriodEnd","")}});
        for (src,dst) in [("weeklyInputTokens","weekly_tokens"),("dailyInputTokens","daily_tokens"),("dailyImages","daily_images")] {
            sub["limits"][src]=json!(num(&v["limits"][src],0.));
            sub[dst]=if v[src].is_object(){["used","remaining","percentUsed","resetAt"].into_iter().map(|k|(k.into(),json!(num(&v[src][k],0.)))).collect::<serde_json::Map<String,Value>>().into()}else{Value::Null};
        } result["subscription"]=sub;
    } j(result)
}

const KAYRA_ALLOW: &[u32] = &[
    49256,49264,49231,49230,49287,85,49255,49399,49262,336,333,432,363,468,492,745,401,426,623,794,
    1096,2919,2072,7379,1259,2110,620,526,487,16562,603,805,761,2681,942,8917,653,3513,506,5301,
    562,5010,614,10942,539,2976,462,5189,567,2032,123,124,125,126,127,128,129,130,131,132,588,
    803,1040,49209,4,5,6,7,8,9,10,11,12,
];
const ERATO_ALLOW: &[u32] = &[
    6,1,11,13,25,198,12,9,8,279,264,459,323,477,539,912,374,574,1051,1550,1587,4536,5828,15058,
    3287,3250,1461,1077,813,11074,872,1202,1436,7846,1288,13434,1053,8434,617,9167,1047,19117,706,
    12775,649,4250,527,7784,690,2834,15,16,17,18,19,20,21,22,23,24,1210,1359,608,220,596,956,
    3077,44886,4265,3358,2351,2846,311,389,315,304,520,505,430,
];
const HYPE_PREFIX:&[u32]=&[
    58,60,90,92,685,1391,1782,2361,3693,4083,4357,4895,5512,5974,7131,8183,8351,8762,8964,8973,9063,11208,
    11709,11907,11919,12878,12962,13018,13412,14631,14692,14980,15090,15437,16151,16410,16589,17241,17414,17635,
    17816,17912,18083,18161,18477,19629,19779,19953,20520,20598,20662,20740,21476,21737,22133,22241,22345,22935,
    23330,23785,23834,23884,25295,25597,25719,25787,25915,26076,26358,26398,26894,26933,27007,27422,28013,29164,
    29225,29342,29565,29795,30072,30109,30138,30866,31161,31478,32092,32239,32509,33116,33250,33761,34171,34758,
    34949,35944,36338,36463,36563,36786,36796,36937,37250,37913,37981,38165,38362,38381,38430,38892,39850,39893,
    41832,41888,42535,42669,42785,42924,43839,44438,44587,44926,45144,45297,46110,46570,46581,46956,47175,47182,
    47527,47715,48600,48683,48688,48874,48999,49074,49082,49146,49946,10221,4841,1427,
];
fn novel_text(b:&Value,model:&str)->Value {
    let kayra=model.contains("clio") || model.contains("kayra");let erato=model.contains("erato");
    let mut bad=if erato {json!([[16067],[933,11144],[25106,11144],[58,106901,16073,33710,25,109933],[933,58,11144],[128030],[58,30591,33503,17663,100204,25,11144]])}
        else if kayra{json!([[3],[49356],[1431],[31715],[34387],[20765],[30702],[10691],[49333],[1266],[19438],[43145],[26523],[41471],[2936],[85,85],[49332],[7286],[1115],[24]])}
        else if model.contains("hypebot"){let mut a:Vec<_>=HYPE_PREFIX.iter().map(|n|json!([n])).collect();a.extend([json!([2602,834]),json!([29343]),json!([37405]),json!([35780]),json!([2602]),json!([50256])]);Value::Array(a)}else{json!([])};
    let list=bad.as_array_mut().unwrap();list.extend(array(&b["bad_words_ids"]).iter().filter(|v|v.as_array().is_some_and(|a|a.iter().all(|n|n.is_i64() || n.is_u64()))).cloned());
    let mut i=0;while i<list.len(){if array(&list[i]).is_empty(){list.remove(i);}i+=1;}if list.is_empty(){bad=Value::Null;}
    let ids:&[u32]=if kayra{&[23,21]}else if erato{&[12488,128041]}else{&[]};
    let mut bias:Vec<_>=ids.iter().map(|n|json!({"sequence":[n],"bias":-0.08,"ensure_sequence_finish":false,"generate_once":false})).collect();bias.extend_from_slice(array(&b["logit_bias_exp"]));
    let mut p=pick(b,"temperature max_length min_length tail_free_sampling repetition_penalty repetition_penalty_range repetition_penalty_slope repetition_penalty_frequency repetition_penalty_presence top_a top_p top_k typical_p mirostat_lr mirostat_tau phrase_rep_pen stop_sequences generate_until_sentence use_cache return_full_text prefix order num_logprobs min_p math1_temp math1_quad math1_quad_entropy_scale");
    p["use_string"]=json!(b["use_string"].as_bool().unwrap_or(true));p["bad_words_ids"]=bad;p["logit_bias_exp"]=Value::Array(bias);
    p["repetition_penalty_whitelist"]=if kayra{json!(KAYRA_ALLOW)}else if erato{json!(ERATO_ALLOW)}else{Value::Null};
    if b["prefix"]=="theme_textadventure" && (kayra||erato){p["eos_token_id"]=json!(if erato{29}else{49405});}
    let mut body=pick(b,"input model");body["parameters"]=p;body
}
fn novel_image(b:&Value)->Value{
    let model=strv(b,"model","nai-diffusion");let pos=strv(b,"prompt","");let neg=strv(b,"negative_prompt","");
    let w=num(&b["width"],512.) as u64;let h=num(&b["height"],512.) as u64;
    let sigma=if b["variety_boost"]==true{Some((w as f64*h as f64/1011712.).sqrt()*if model.contains("nai-diffusion-4-5"){58.}else{19.})}else{None};
    let mut p=json!({
        "params_version":3, "prefer_brownian":true, "negative_prompt":neg, "height":h, "width":w,
        "scale":9, "seed":b["seed"].as_u64().unwrap_or_else(||rand::random::<u64>()%9999999999),
        "sampler":"k_dpmpp_2m", "noise_schedule":strv(b,"scheduler","karras"), "steps":28,
        "n_samples":1, "ucPreset":0, "qualityToggle":false, "add_original_image":false,
        "controlnet_strength":1, "deliberate_euler_ancestral_bug":false, "dynamic_thresholding":b["decrisper"]==true,
        "legacy":false, "legacy_v3_extend":false, "sm":false, "sm_dyn":false, "uncond_scale":1,
        "skip_cfg_above_sigma":sigma, "use_coords":false, "characterPrompts":[], "reference_image_multiple":[],
        "reference_information_extracted_multiple":[], "reference_strength_multiple":[]
    });
    for k in ["scale","steps","sampler","sm","sm_dyn"]{if !b[k].is_null(){p[k]=b[k].clone();}}
    p["v4_prompt"]=json!({"caption":{"base_caption":pos,"char_captions":[]},"use_coords":false,"use_order":true});
    p["v4_negative_prompt"]=json!({"caption":{"base_caption":neg,"char_captions":[]}});
    json!({"action":"generate","input":pos,"model":model,"parameters":p})
}
async fn png(q:reqwest::RequestBuilder)->R<String>{
    use std::io::{Cursor,Read};
    let bytes=checked(q).await?.bytes().await?;
    tokio::task::spawn_blocking(move ||{
        let mut zip=zip::ZipArchive::new(Cursor::new(bytes)).ok()?;
        let name=zip.file_names().find(|name|name.to_ascii_lowercase().ends_with(".png"))?.to_owned();
        let mut out=Vec::new();let limit=128*1024*1024;
        zip.by_name(&name).ok()?.take(limit+1).read_to_end(&mut out).ok()?;
        (out.len() as u64<=limit && out.starts_with(b"\x89PNG\r\n\x1a\n")).then(||B64.encode(out))
    }).await.map_err(|_|FAIL)?.ok_or_else(||FAIL.into())
}
pub fn novelai_router()->Router<AppState>{routes(&["/status","/generate","/generate-image","/generate-voice"],novelai)}
async fn novelai(c:Ctx,op:&'static str,b:Value)->Reply {
    const API:&str="https://api.novelai.net";const IMAGE:&str="https://image.novelai.net";
    let key=c.key(K::NOVEL)?;let h=c.http();
    match op {
        "/status"=>j(data(h.get(format!("{IMAGE}/user/subscription")).header("Content-Type","application/json").bearer_auth(key)).await.unwrap_or(json!({"error":true}))),
        "/generate-voice"=>media(h.get(format!("{API}/ai/generate-voice")).query(&[("text",need(&b,"text")?),("voice","-1"),("seed",need(&b,"voice")?),("opus","false"),("version","v2")]).header("Accept","audio/mpeg").bearer_auth(key),"audio/mpeg").await,
        "/generate-image"=>{
            let payload=novel_image(&b);let mut img=png(h.post(format!("{IMAGE}/ai/generate-image")).bearer_auth(&key).json(&payload)).await?;
            if num(&b["upscale_ratio"],1.)>1.{let p=&payload["parameters"];if let Ok(big)=png(h.post(format!("{API}/ai/upscale")).bearer_auth(key).json(&json!({"image":img,"width":p["width"],"height":p["height"],"scale":b["upscale_ratio"]}))).await{img=big;}}
            Ok(img.into_response())
        }
        _=>{
            let model=need(&b,"model")?;let stream=b["streaming"]==true;let host=if model.contains("kayra")||model.contains("erato"){"https://text.novelai.net"}else{API};
            let url=format!("{host}/ai/generate{}",if stream{"-stream"}else{""});let r=h.post(url).bearer_auth(key).json(&novel_text(&b,model)).send().await;
            let Ok(r)=r else{return j(json!({"error":true}));};if stream{return Ok(st_core::http_client::forward_fetch_response(r).await);}
            if !r.status().is_success(){let raw=r.text().await.unwrap_or_default();let v:Value=serde_json::from_str(&raw).unwrap_or_default();return Err(fail(FAIL,axum::Json(json!({"error":{"message":strv(&v,"message",&raw)}}))));}
            j(r.json().await.unwrap_or(json!({"error":true})))
        }
    }
}

pub fn horde_router() -> Router<AppState> {
    routes(&["/text-workers", "/text-models", "/status", "/cancel-task", "/task-status", "/generate-text", "/sd-samplers", "/sd-models", "/user-info", "/caption-image", "/generate-image"], horde)
}
const HORDE: &str = "https://aihorde.net/api/v2";
const ANON: &str = "0000000000";
type HordeCache = dashmap::DashMap<&'static str,(std::time::Instant,Value)>;
static HORDE_CACHE: std::sync::LazyLock<HordeCache> = std::sync::LazyLock::new(HordeCache::new);
fn horde_image(b:&Value)->R<Value> {
    let negative=strv(b,"negative_prompt","undefined");
    let limit=4995usize.saturating_sub(negative.encode_utf16().count());
    let mut pos=String::from_utf16_lossy(&need(b,"prompt")?.encode_utf16().take(limit).collect::<Vec<_>>());
    if b["sanitize"]==true {
        for (pattern, replacement) in [("girl","woman"),("boy","man"),("girls","women"),("boys","men"),
            (r"under.age|under.aged|underage|underaged|loli|pedo|pedophile|(\w+).year.old|(\w+).years.old|minor|prepubescent|minors|shota",""),
            ("youngster|infant|baby|toddler|child|teen|kid|kiddie|kiddo|teenager|student|preteen|pre.teen","person"),
            ("young|younger|youthful|youth|small|smaller|smallest|girly|boyish|lil|tiny|teenaged|lit[tl]le|school.aged|school|highschool|kindergarten|teens|children|kids","")] {
            let re=regex::Regex::new(&format!(r"(?i)\b(?:{pattern})\b")).unwrap();
            pos=re.replace_all(&pos,replacement).into_owned();
        }
    }
    let mut params=pick(b,"steps width height clip_skip");
    for (field,key) in [("sampler_name","sampler"),("hires_fix","enable_hr"),("use_gfpgan","restore_faces"),("cfg_scale","scale")] {
        if let Some(v)=b.get(key){params[field]=v.clone();}
    }
    params["karras"]=json!(b["karras"]==true);params["n"]=json!(1);
    if num(&b["seed"],-1.)>=0.{params["seed"]=json!(b["seed"].as_str().map(str::to_owned).unwrap_or_else(||b["seed"].to_string()));}
    let mut payload=json!({"prompt":format!("{pos} ### {negative}"),"r2":false,"models":[b["model"]],"params":params});
    if let Some(v)=b.get("nfsw"){payload["nsfw"]=v.clone();}
    Ok(payload)
}
async fn horde(c:Ctx,op:&'static str,b:Value)->Reply {
    use reqwest::Method;
    use std::time::{Duration,Instant};
    let agent=if c.s.version.agent.is_empty(){"SillyTavern:UNKNOWN:Cohee#1207"}else{&c.s.version.agent};
    let req=|method:Method,path:&str|c.http().request(method,format!("{HORDE}/{path}")).header("Client-Agent",agent);
    let get=|path:&str|req(Method::GET,path);
    match op {
        "/status"=>j(json!({"ok":get("status/heartbeat").send().await?.status().is_success()})),
        "/text-workers"|"/text-models"=>{
            if b["force"]!=true && let Some(entry)=HORDE_CACHE.get(op) && entry.0.elapsed()<Duration::from_secs(60){return j(entry.1.clone());}
            let models=op=="/text-models";
            let mut rows=data(get(if models{"status/models?type=text"}else{"workers?type=text"})).await?;
            if models && let Ok(meta)=data(c.http().get("https://raw.githubusercontent.com/db0/AI-Horde-text-model-reference/main/db.json")).await && let Some(a)=rows.as_array_mut(){
                for row in a {
                    let extra=meta.get(strv(row,"name","")).and_then(Value::as_object);
                    if let Some(obj)=row.as_object_mut(){if let Some(extra)=extra{obj.extend(extra.clone());}obj.insert("is_whitelisted".into(),json!(extra.is_some()));}
                }
            }
            HORDE_CACHE.insert(op,(Instant::now(),rows.clone()));j(rows)
        }
        "/cancel-task"|"/task-status"=>{
            let path=format!("generate/text/status/{}",encode(need(&b,"taskId")?));
            let method=if op=="/cancel-task"{Method::DELETE}else{Method::GET};j(req(method,&path).send().await?.json().await?)
        }
        "/generate-text"=>{
            let key=c.secret(K::HORDE).unwrap_or_else(||ANON.into());
            match req(Method::POST,"generate/text/async").header("apikey",key).json(&b).send().await {
                Ok(r) if r.status().is_success()=>j(r.json().await.unwrap_or(json!({"error":true}))),
                Ok(r)=>j(json!({"error":{"message":r.text().await.unwrap_or_default()}})),Err(_)=>j(json!({"error":true})),
            }
        }
        "/sd-samplers"=>j(json!(["k_lms","k_heun","k_euler","k_euler_a","k_dpm_2","k_dpm_2_a","k_dpm_fast","k_dpm_adaptive","k_dpmpp_2s_a","k_dpmpp_2m","dpmsolver","k_dpmpp_sde","lcm","DDIM"])) ,
        "/sd-models"=>j(data(get("status/models")).await?),
        "/user-info"=>{
            let Some(key)=c.secret(K::HORDE)else{return j(json!({"anonymous":true}));};
            let (user,shared)=tokio::join!(data(get("find_user").header("apikey",&key)),data(get(&format!("sharedkeys/{}",encode(&key)))));
            j(json!({"user":user?,"sharedKey":shared.unwrap_or_default(),"anonymous":false}))
        }
        _=>{
            let image=op=="/generate-image";let key=c.secret(K::HORDE).unwrap_or_else(||ANON.into());
            let (path,payload)=if image{("generate/async",horde_image(&b)?)}else{("interrogate/async",json!({"source_image":need(&b,"image")?,"forms":[{"name":"caption"}]}))};
            let job=req(Method::POST,path).header("apikey",&key).json(&payload).send().await?.json::<Value>().await?;
            let id=encode(job["id"].as_str().filter(|s|!s.is_empty()).ok_or(BAD)?);
            let result_path=format!("generate/status/{id}");
            let mut cancel=wire::Cancel(image.then(||req(Method::DELETE,&result_path).header("apikey",&key)));
            let poll=if image{format!("generate/check/{id}")}else{format!("interrogate/status/{id}")};
            for _ in 0..200 {
                tokio::time::sleep(Duration::from_secs(3)).await;
                let v=data(get(&poll)).await?;
                if image {
                    if v["done"]==true{cancel.0=None;let result=data(get(&result_path)).await?;return Ok(result.pointer("/generations/0/img").and_then(Value::as_str).ok_or(FAIL)?.to_owned().into_response());}
                    if v["faulted"]==true{return Err(FAIL.into());}
                }else{match v["state"].as_str(){Some("done")=>return caption(v.pointer("/forms/0/result/caption")),Some("cancelled"|"faulted")=>return Err(StatusCode::SERVICE_UNAVAILABLE.into()),_=>()}}
            } Err(StatusCode::GATEWAY_TIMEOUT.into())
        }
    }
}

fn caption(v:Option<&Value>)->Reply {j(json!({"caption":v.and_then(Value::as_str).filter(|s|!s.is_empty()).ok_or_else(||fail(FAIL,"No caption found"))?}))}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_header_preserves_sample_order() {
        let out = wav(&[0x01, 0x80], 24000).unwrap();
        assert_eq!(&out[..4], b"RIFF");
        assert_eq!(&out[4..8], &38u32.to_le_bytes());
        assert_eq!(&out[24..28], &24000u32.to_le_bytes());
        assert_eq!(&out[36..40], b"data");
        assert_eq!(&out[40..44], &2u32.to_le_bytes());
        assert_eq!(&out[44..], &[0x01, 0x80]);
    }

    #[test]
    fn erato_extends_token_sequences_without_retokenizing() {
        let body = novel_text(&json!({"prefix":"theme_textadventure", "bad_words_ids":[[0,42],[],["x"]]}), "erato");
        let p = &body["parameters"];
        assert_eq!(p["eos_token_id"], 29);
        assert_eq!(p["bad_words_ids"][1], json!([933,11144]));
        assert_eq!(array(&p["bad_words_ids"]).last(), Some(&json!([0,42])));
        assert_eq!(p["logit_bias_exp"][1]["sequence"], json!([128041]));
        assert_eq!(p["repetition_penalty_whitelist"], json!(ERATO_ALLOW));
    }
}

pub fn anthropic_router()->Router<AppState> {routes(&["/caption-image"],|c,_,b|async move{
    let (mime,img)=data_url(need(&b,"image")?).ok_or(BAD)?;
    let base=strv(&b,"reverse_proxy","https://api.anthropic.com/v1");
    let key=if strv(&b,"reverse_proxy","").is_empty(){c.key(K::CLAUDE)?}else{strv(&b,"proxy_password","").into()};
    let r=c.http().post(format!("{}/messages",base.trim_end_matches('/'))).header("anthropic-version","2023-06-01").header("x-api-key",key).json(&json!({"model":b["model"],"max_tokens":4096,"messages":[{"role":"user","content":[{"type":"image","source":{"type":"base64","media_type":mime,"data":img}},{"type":"text","text":b["prompt"]}]}]})).send().await?;
    if !r.status().is_success(){return Err(fail(r.status(),axum::Json(json!({"error":true}))));}
    caption(r.json::<Value>().await?.pointer("/content/0/text"))
})}
