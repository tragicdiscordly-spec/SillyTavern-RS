//! Local inference for self-contained Hugging Face ONNX exports. No input text,
//! images, audio or embeddings are sent to the model host.
use std::{collections::HashMap, path::{Path, PathBuf}, sync::{Arc, LazyLock}};

use ::tokenizers::{Encoding, Tokenizer, TruncationParams};
use anyhow::{Context, Result, anyhow, bail, ensure};
use dashmap::DashMap;
use serde_json::Value;
use st_core::AppState;
use tokio::{fs, io::AsyncWriteExt, sync::OnceCell, task::spawn_blocking};
use tract_onnx::prelude::*;

const CLASSIFY: (&str, &str) = ("extensions.models.classification", "Cohee/distilbert-base-uncased-go-emotions-onnx");
const EMBED: (&str, &str) = ("extensions.models.embedding", "Xenova/all-mpnet-base-v2");
const CAPTION: (&str, &str) = ("extensions.models.captioning", "Xenova/vit-gpt2-image-captioning");
const ASR: (&str, &str) = ("extensions.models.speechToText", "Xenova/whisper-small");
const TTS: (&str, &str) = ("extensions.models.textToSpeech", "Xenova/speecht5_tts");

type Scores = Vec<(String, f32)>;
#[derive(Default)]
struct Assets {
    config: OnceCell<Arc<Value>>,
    tokenizer: OnceCell<Arc<Tokenizer>>,
    graphs: DashMap<&'static str, Arc<OnceCell<Arc<Graph>>>>,
    scores: DashMap<String, Scores>,
}
static MODELS: LazyLock<DashMap<PathBuf, Arc<Assets>>> = LazyLock::new(DashMap::new);

fn sanitize_repo(id: &str) -> Result<String> {
    ensure!(id.len() <= 193 && id.split('/').count() <= 2 && !id.contains("--") && !id.contains("..") && id.split('/').all(|s| {
        !s.is_empty() && s.len() <= 96 && !s.starts_with(['.', '-']) && !s.ends_with(['.', '-']) &&
            s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    }), "Invalid Hugging Face repo ID");
    Ok(format!("models--{}", id.replace('/', "--")))
}

struct Repo<'a> { state: &'a AppState, id: String, dir: PathBuf, assets: Arc<Assets> }
impl<'a> Repo<'a> {
    fn open(state: &'a AppState, task: (&str, &str), model: Option<&str>) -> Result<Self> {
        let id = model.filter(|s| !s.is_empty()).map(str::to_owned)
            .or_else(|| state.config.get_opt_string(task.0).filter(|s| !s.is_empty())).unwrap_or_else(|| task.1.into());
        let dir = state.data_root.join("_cache").join("hf").join(sanitize_repo(&id)?);
        let assets = MODELS.entry(dir.clone()).or_default().clone();
        Ok(Self { state, id, dir, assets })
    }

    async fn asset(&self, name: &str) -> Result<Option<PathBuf>> {
        let path = self.dir.join(name);
        if fs::try_exists(&path).await? { return Ok(Some(path)); }
        if !self.state.config.get_bool("extensions.models.autoDownload", true) { return Ok(None); }
        let url = format!("https://huggingface.co/{}/resolve/main/{name}", self.id);
        let response = self.state.http_client.get(url).send().await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND { return Ok(None); }
        let mut response = response.error_for_status()?;
        fs::create_dir_all(path.parent().context("Missing cache directory")?).await?;
        let temp = path.with_extension(format!("{}.part", uuid::Uuid::new_v4()));
        struct Partial(PathBuf);
        impl Drop for Partial { fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); } }
        let _cleanup = Partial(temp.clone());
        let mut file = fs::File::create_new(&temp).await?;
        while let Some(chunk) = response.chunk().await? { file.write_all(&chunk).await?; }
        file.flush().await?;
        drop(file);
        if let Err(e) = fs::rename(&temp, &path).await {
            if !fs::try_exists(&path).await? { return Err(e.into()); }
        }
        Ok(Some(path))
    }

    async fn require(&self, name: &str) -> Result<PathBuf> {
        self.asset(name).await?.with_context(|| format!("Missing {}/{name} in model cache or repository", self.id))
    }

    async fn config(&self) -> Result<Arc<Value>> {
        self.assets.config.get_or_try_init(|| async {
            let bytes = fs::read(self.require("config.json").await?).await?;
            Ok(Arc::new(serde_json::from_slice(&bytes)?))
        }).await.cloned()
    }

    async fn tokenizer(&self) -> Result<Arc<Tokenizer>> {
        self.assets.tokenizer.get_or_try_init(|| async {
            let path = self.require("tokenizer.json").await?;
            let cfg = self.config().await?;
            spawn_blocking(move || {
                let mut tok = Tokenizer::from_file(path).map_err(|e| anyhow!("tokenizer.json: {e}"))?;
                if let Some(n) = cfg["max_position_embeddings"].as_u64() {
                    let offset = match cfg["model_type"].as_str() {
                        Some("mpnet" | "roberta" | "xlm-roberta") => cfg["pad_token_id"].as_u64().unwrap_or(1).saturating_add(1),
                        _ => 0,
                    };
                    let limit = usize::try_from(n.checked_sub(offset).context("Invalid position embedding limit")?)?;
                    ensure!(limit >= 4, "Position embedding limit too small");
                    tok.with_truncation(Some(TruncationParams { max_length: limit, ..Default::default() })).map_err(|e| anyhow!("Tokenizer truncation: {e}"))?;
                }
                Ok(Arc::new(tok))
            }).await?
        }).await.cloned()
    }

    // Try the float export as well when the quantized graph uses unsupported ops.
    async fn graph(&self, stems: &[&'static str], quantized: bool) -> Result<Arc<Graph>> {
        let cell = self.assets.graphs.entry(stems[0]).or_default().clone();
        cell.get_or_try_init(|| async {
            let mut errors = Vec::new();
            let mut deferred = None;
            for stem in stems {
                for suffix in if quantized { ["_quantized", ""] } else { ["", "_quantized"] } {
                    let name = format!("onnx/{stem}{suffix}.onnx");
                    let Some(path) = self.asset(&name).await? else { continue };
                    match spawn_blocking(move || Graph::load(&path)).await? {
                        Ok(graph) if matches!(graph.engine, Engine::Ready(_)) => return Ok(Arc::new(graph)),
                        Ok(graph) => deferred = Some(graph),
                        Err(e) => errors.push(format!("{name}: {e:#}")),
                    }
                }
            }
            if let Some(graph) = deferred { return Ok(Arc::new(graph)); }
            bail!("No runnable {:?} graph for {} in {}: {}", stems, self.id, self.dir.display(), errors.join("; "))
        }).await.cloned()
    }
}

type Plan = TypedRunnableModel<TypedModel>;
type LastPlan = parking_lot::Mutex<Option<(Vec<Vec<usize>>, Arc<Plan>)>>;
enum Engine {
    Ready(Plan),
    // Some reshape/range/If operators can only be typed for concrete inputs.
    // Bound the cache: variable-length prompts must not retain a plan per length.
    Concrete { template: InferenceModel, last: LastPlan },
}
struct Graph { inputs: Vec<String>, outputs: Vec<String>, engine: Engine }
type Outputs = HashMap<String, TValue>;
impl Graph {
    fn load(path: &Path) -> Result<Self> {
        // Use the reader entry point: only self-contained graphs are accepted.
        let model = tract_onnx::onnx().model_for_read(&mut std::io::BufReader::new(std::fs::File::open(path)?))?;
        let inputs = model.input_outlets()?.iter().map(|o| model.node(o.node).name.clone()).collect();
        let outputs = model.output_outlets()?.iter().map(|&o| model.outlet_label(o).unwrap_or(&model.node(o.node).name).to_owned()).collect();
        let engine = match model.clone().into_optimized().and_then(|m| m.into_runnable()) {
            Ok(plan) => Engine::Ready(plan),
            Err(e) => {
                tracing::debug!(?path, error = %e, "ONNX graph requires input specialization");
                Engine::Concrete { template: model, last: Default::default() }
            }
        };
        Ok(Self { inputs, outputs, engine })
    }

    fn run(&self, mut feed: impl FnMut(&str) -> Result<TValue>) -> Result<Outputs> {
        let inputs = self.inputs.iter().map(|name| feed(name)).collect::<Result<TVec<_>>>()?;
        let outputs = match &self.engine {
            Engine::Ready(plan) => plan.run(inputs)?,
            Engine::Concrete { template, last } => {
                let mut key: Vec<_> = inputs.iter().map(|t| t.shape().to_vec()).collect();
                let branch = self.inputs.iter().position(|s| s == "use_cache_branch");
                if let Some(i) = branch { key.push(vec![inputs[i].as_slice::<bool>()?[0] as usize]); }
                let plan = {
                    let mut cached = last.lock();
                    if let Some((_, plan)) = cached.as_ref().filter(|(shape, _)| shape == &key) { plan.clone() } else {
                        let mut model = template.clone();
                        for (i, tensor) in inputs.iter().enumerate() {
                            let mut fact = InferenceFact::dt_shape(tensor.datum_type(), tensor.shape());
                            if Some(i) == branch { fact.value = Arc::new((**tensor).clone()).into(); }
                            model.set_input_fact(i, fact)?;
                        }
                        let plan = Arc::new(model.into_optimized()?.into_runnable()?);
                        *cached = Some((key, plan.clone()));
                        plan
                    }
                };
                plan.run(inputs)?
            }
        };
        Ok(self.outputs.iter().cloned().zip(outputs).collect())
    }
}

fn output<'a>(outputs: &'a Outputs, names: &[&str]) -> Result<&'a TValue> {
    names.iter().find_map(|&name| outputs.get(name)).or_else(|| {
        if outputs.len() == 1 { outputs.values().next() } else { None }
    }).with_context(|| format!("Expected output {names:?}, got {:?}", outputs.keys()))
}

fn encode(tok: &Tokenizer, text: &str) -> Result<Encoding> {
    tok.encode(text, true).map_err(|e| anyhow!("Tokenization: {e}"))
}
fn ids_tensor(ids: &[u32]) -> Result<TValue> {
    Ok(Tensor::from_shape(&[1, ids.len()], &ids.iter().copied().map(i64::from).collect::<Vec<_>>())?.into_tvalue())
}
fn text_graph(graph: &Graph, input: &Encoding) -> Result<Outputs> {
    graph.run(|name| ids_tensor(match name {
        "input_ids" => input.get_ids(), "attention_mask" => input.get_attention_mask(), "token_type_ids" => input.get_type_ids(),
        _ => bail!("Unexpected text model input: {name}"),
    }))
}

fn probabilities(logits: &[f32], independent: bool) -> Result<Vec<f32>> {
    ensure!(!logits.is_empty() && logits.iter().all(|x| x.is_finite()), "Invalid classification logits");
    if independent { return Ok(logits.iter().map(|x| 1. / (1. + (-x).exp())).collect()); }
    let max = logits.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let mut scores: Vec<_> = logits.iter().map(|x| (x - max).exp()).collect();
    let sum: f32 = scores.iter().sum();
    scores.iter_mut().for_each(|x| *x /= sum);
    Ok(scores)
}

pub async fn classify_labels(state: &AppState) -> Result<Vec<String>> {
    let cfg = Repo::open(state, CLASSIFY, None)?.config().await?;
    Ok(cfg["label2id"].as_object().context("Missing label2id")?.keys().cloned().collect())
}

pub async fn classify_text(state: &AppState, text: &str) -> Result<Vec<(String, f32)>> {
    let repo = Repo::open(state, CLASSIFY, None)?;
    if let Some(hit) = repo.assets.scores.get(text) { return Ok(hit.value().clone()); }
    let (cfg, tok, graph) = tokio::try_join!(repo.config(), repo.tokenizer(), repo.graph(&["model"], true))?;
    let text = text.to_owned();
    let assets = repo.assets;
    spawn_blocking(move || {
        let result = text_graph(&graph, &encode(&tok, &text)?)?;
        let logits = output(&result, &["logits"])?.as_slice::<f32>()?;
        let scores = probabilities(logits, cfg["problem_type"] == "multi_label_classification" || logits.len() == 1)?;
        let mut scores: Scores = scores.into_iter().enumerate().map(|(i, score)| {
            Ok((cfg["id2label"][i.to_string()].as_str().context("Missing id2label entry")?.to_owned(), score))
        }).collect::<Result<_>>()?;
        scores.sort_by(|a, b| b.1.total_cmp(&a.1));
        scores.truncate(5);
        assets.scores.insert(text, scores.clone());
        Ok(scores)
    }).await?
}

fn pooled(values: &[f32], mask: &[u32], width: usize) -> Result<Vec<f32>> {
    ensure!(width > 0 && mask.len().checked_mul(width) == Some(values.len()), "Invalid token embedding shape");
    let mut out = vec![0.; width];
    let mut count = 0;
    for (row, &keep) in values.chunks_exact(width).zip(mask) {
        if keep != 0 { count += 1; for (x, y) in out.iter_mut().zip(row) { *x += y; } }
    }
    ensure!(count > 0, "Empty attention mask");
    out.iter_mut().for_each(|x| *x /= count as f32);
    let norm = out.iter().map(|x| x*x).sum::<f32>().sqrt();
    ensure!(norm.is_finite() && norm > 0., "Cannot normalize embedding");
    out.iter_mut().for_each(|x| *x /= norm);
    Ok(out)
}

pub async fn embed_texts(state: &AppState, texts: &[String]) -> Result<Vec<Vec<f32>>> {
    if texts.is_empty() { return Ok(Vec::new()); }
    let repo = Repo::open(state, EMBED, None)?;
    let (tok, graph) = tokio::try_join!(repo.tokenizer(), repo.graph(&["model"], true))?;
    let texts = texts.to_vec();
    spawn_blocking(move || texts.iter().map(|text| {
        let input = encode(&tok, text)?;
        let outputs = text_graph(&graph, &input)?;
        let hidden = output(&outputs, &["last_hidden_state", "token_embeddings"])?;
        let &[1, seq, width] = hidden.shape() else { bail!("Expected [1, sequence, hidden] token embeddings"); };
        ensure!(seq == input.len(), "Token embedding length mismatch");
        pooled(hidden.as_slice::<f32>()?, input.get_attention_mask(), width)
    }).collect()).await?
}

fn integer(cfg: &Value, keys: &[&str]) -> Result<usize> {
    keys.iter().find_map(|k| cfg[*k].as_u64()).and_then(|n| n.try_into().ok())
        .with_context(|| format!("Expected model config field {keys:?}"))
}

fn token_id(cfg: &Value, key: &str) -> Result<u32> {
    cfg[key].as_u64().or_else(|| cfg["decoder"][key].as_u64()).and_then(|v| v.try_into().ok())
        .with_context(|| format!("Invalid or missing {key}"))
}

// Merged Optimum exports still require correctly ranked empty past inputs on
// the uncached branch. The head count and width belong to the decoder.
fn empty_past(cfg: &Value) -> Result<TValue> {
    let cfg = cfg.get("decoder").unwrap_or(cfg);
    let heads = integer(cfg, &["decoder_attention_heads", "num_attention_heads", "n_head"])?;
    let width = integer(cfg, &["d_model", "hidden_size", "n_embd"])?;
    ensure!(heads > 0 && width > 0 && width % heads == 0, "Invalid attention dimensions");
    Ok(Tensor::from_shape(&[1, heads, 0, width / heads], &[] as &[f32])?.into_tvalue())
}

struct Decoder<'a> { graph: &'a Graph, cfg: &'a Value, hidden: &'a TValue }
impl Decoder<'_> {
    fn step(&self, tokens: &[u32]) -> Result<Outputs> {
        let shape = self.hidden.shape();
        ensure!(shape.len() == 3 && shape[0] == 1, "Expected [1, sequence, hidden] encoder output");
        self.graph.run(|name| Ok(match name {
            "input_ids" | "decoder_input_ids" => ids_tensor(tokens)?,
            "encoder_hidden_states" => self.hidden.clone(),
            "encoder_attention_mask" => ids_tensor(&vec![1; shape[1]])?,
            "attention_mask" | "decoder_attention_mask" => ids_tensor(&vec![1; tokens.len()])?,
            "use_cache_branch" => Tensor::from_shape(&[1], &[false])?.into_tvalue(),
            s if s.starts_with("past_key_values.") => empty_past(self.cfg)?,
            _ => bail!("Unexpected token decoder input: {name}"),
        }))
    }

    fn next(&self, tokens: &[u32], allowed: impl Fn(u32) -> bool) -> Result<u32> {
        let outputs = self.step(tokens)?;
        let logits = output(&outputs, &["logits"])?;
        let &[1, seq, vocab] = logits.shape() else { bail!("Expected [1, sequence, vocabulary] logits"); };
        ensure!(seq > 0 && vocab > 0, "Empty decoder logits");
        let last = &logits.as_slice::<f32>()?[(seq - 1) * vocab..];
        last.iter().enumerate().filter(|(i, v)| allowed(*i as u32) && v.is_finite())
            .max_by(|a, b| a.1.total_cmp(b.1).then_with(|| b.0.cmp(&a.0))).map(|(i, _)| i as u32).context("No valid next token")
    }

    fn generate(&self, tok: &Tokenizer, mut prefix: Vec<u32>, limit: usize, allowed: impl Fn(u32, bool) -> bool) -> Result<String> {
        let eos = token_id(self.cfg, "eos_token_id")?;
        let start = prefix.len();
        for step in 0..limit {
            let id = self.next(&prefix, |i| allowed(i, step == 0))?;
            if id == eos { break; }
            prefix.push(id);
        }
        tok.decode(&prefix[start..], true).map_err(|e| anyhow!("Token decoding: {e}"))
    }
}

pub async fn caption_image(state: &AppState, img_bytes: &[u8]) -> Result<String> {
    let bytes = img_bytes.to_owned();
    let pixels = spawn_blocking(move || -> Result<Tensor> {
        let rgb = image::load_from_memory(&bytes)?.resize_exact(224, 224, image::imageops::FilterType::Triangle).into_rgb8();
        let chw: Vec<_> = (0..3).flat_map(|c| rgb.pixels().map(move |px| f32::from(px[c]) / 127.5 - 1.)).collect();
        Ok(Tensor::from_shape(&[1, 3, 224, 224], &chw)?)
    }).await??;
    let repo = Repo::open(state, CAPTION, None)?;
    let (cfg, tok, enc, dec) = tokio::try_join!(repo.config(), repo.tokenizer(), repo.graph(&["encoder_model"], true), repo.graph(&["decoder_model", "decoder_model_merged"], true))?;
    spawn_blocking(move || {
        let features = enc.run(|name| { ensure!(name == "pixel_values", "Unexpected ViT input: {name}"); Ok(pixels.clone().into_tvalue()) })?;
        let decoder = Decoder { graph: &dec, cfg: &cfg, hidden: output(&features, &["last_hidden_state"])? };
        decoder.generate(&tok, vec![token_id(&cfg, "decoder_start_token_id")?], 32, |_, _| true)
    }).await?
}

const RATE: u32 = 16_000;
const WINDOW: usize = 400;
const HOP: usize = 160;
const MELS: usize = 80;
const FRAMES: usize = 3000;

struct Wave<'a> { data: &'a [u8], rate: u32, channels: usize, bytes: usize }
impl<'a> Wave<'a> {
    fn parse(wav: &'a [u8]) -> Result<Self> {
        ensure!(wav.starts_with(b"RIFF") && wav.get(8..12) == Some(b"WAVE"), "Expected RIFF/WAVE");
        let u32le = |b: &[u8]| u32::from_le_bytes(b[..4].try_into().unwrap());
        let u16le = |b: &[u8]| u16::from_le_bytes(b[..2].try_into().unwrap());
        let mut chunks = wav.get(8..).and_then(|b| b.get(..u32le(&wav[4..]) as usize)).and_then(|b| b.get(4..)).context("Invalid RIFF length")?;
        let (mut fmt, mut data) = (None, None);
        while !chunks.is_empty() {
            let head = chunks.get(..8).context("Truncated WAV chunk header")?;
            let size = u32le(&head[4..]) as usize;
            let payload = chunks[8..].get(..size).context("Truncated WAV chunk")?;
            match &head[..4] { b"fmt " => fmt = Some(payload), b"data" => data = Some(payload), _ => {} }
            chunks = chunks[8..][size..].get(size % 2..).context("Missing WAV chunk padding")?;
        }
        let fmt = fmt.filter(|b| b.len() >= 16).context("Missing WAV format")?;
        let data = data.context("Missing WAV samples")?;
        let bytes = match (u16le(fmt), u16le(&fmt[14..])) { (1, 16) => 2, (3, 32) => 4, _ => bail!("Expected PCM16 or IEEE-float32 WAV") };
        let channels = usize::from(u16le(&fmt[2..]));
        let rate = u32le(&fmt[4..]);
        ensure!(matches!(channels, 1 | 2) && rate > 0 && usize::from(u16le(&fmt[12..])) == channels * bytes, "Invalid WAV format");
        ensure!(!data.is_empty() && data.len() % (channels * bytes) == 0, "Invalid WAV sample data");
        Ok(Self { data, rate, channels, bytes })
    }

    fn samples(&self) -> usize { self.data.len() / (self.channels * self.bytes) }
    fn resampled_len(&self) -> Result<usize> {
        Ok(usize::try_from((self.samples() as u64 * u64::from(RATE)).div_ceil(u64::from(self.rate)))?)
    }
    fn mono(&self, frame: usize) -> f32 {
        let sample = |c: usize| {
            let off = (frame * self.channels + c) * self.bytes;
            let b = &self.data[off..off + self.bytes];
            if self.bytes == 2 { f32::from(i16::from_le_bytes(b.try_into().unwrap())) / 32768. }
            else { f32::from_le_bytes(b.try_into().unwrap()) }
        };
        if self.channels == 1 { sample(0) } else { (sample(0) + sample(1)) * std::f32::consts::FRAC_1_SQRT_2 }
    }
    fn resample(&self, range: std::ops::Range<usize>) -> Result<Vec<f32>> {
        range.map(|i| {
            let pos = i as u64 * u64::from(self.rate);
            let left = (pos / u64::from(RATE)) as usize;
            let frac = (pos % u64::from(RATE)) as f32 / RATE as f32;
            let a = self.mono(left);
            let b = self.mono((left + 1).min(self.samples() - 1));
            let y = a + frac * (b - a);
            ensure!(y.is_finite(), "Non-finite WAV sample");
            Ok(y)
        }).collect()
    }
}

fn float_wav(samples: &[f32]) -> Result<Vec<u8>> {
    let len = u32::try_from(samples.len())?;
    let bytes = len.checked_mul(4).context("WAV too large")?;
    let size = bytes.checked_add(50).context("WAV too large")?;
    let mut wav = Vec::with_capacity(size as usize + 8);
    wav.extend(b"RIFF"); wav.extend(size.to_le_bytes()); wav.extend(b"WAVEfmt "); wav.extend(18u32.to_le_bytes());
    wav.extend(3u16.to_le_bytes()); wav.extend(1u16.to_le_bytes()); wav.extend(RATE.to_le_bytes());
    wav.extend((RATE * 4).to_le_bytes()); wav.extend(4u16.to_le_bytes()); wav.extend(32u16.to_le_bytes()); wav.extend(0u16.to_le_bytes());
    wav.extend(b"fact"); wav.extend(4u32.to_le_bytes()); wav.extend(len.to_le_bytes());
    wav.extend(b"data"); wav.extend(bytes.to_le_bytes());
    for &s in samples { ensure!(s.is_finite(), "Non-finite vocoder output"); wav.extend(s.to_le_bytes()); }
    Ok(wav)
}

// Mixed-radix FFT: Whisper's periodic Hann window is 400, not a power of two.
// Both scratch buffers and all twiddles are reused for every STFT frame.
type Complex = (f32, f32);
fn fft(buf: &mut [Complex], scratch: &mut [Complex], roots: &[Complex]) {
    let n = buf.len();
    if n == 1 { return; }
    let radix = if n % 2 == 0 { 2 } else { 5 };
    let m = n / radix;
    for i in 0..n { scratch[(i % radix) * m + i / radix] = buf[i]; }
    for (sub, tmp) in scratch.chunks_exact_mut(m).zip(buf.chunks_exact_mut(m)) { fft(sub, tmp, roots); }
    for (k, out) in buf.iter_mut().enumerate() {
        *out = scratch[k % m];
        for r in 1..radix {
            let (a, b) = scratch[r * m + k % m];
            let (c, d) = roots[r * k * (WINDOW / n) % WINDOW];
            out.0 += a * c - b * d; out.1 += a * d + b * c;
        }
    }
}

struct MelBank { window: Vec<f32>, roots: Vec<Complex>, filters: Vec<Vec<(usize, f32)>> }
static BANK: LazyLock<MelBank> = LazyLock::new(|| {
    let roots: Vec<_> = (0..WINDOW).map(|i| {
        let (s, c) = (-std::f32::consts::TAU * i as f32 / WINDOW as f32).sin_cos(); (c, s)
    }).collect();
    let window = roots.iter().map(|(c, _)| 0.5 - 0.5 * c).collect();
    // Slaney's linear scale below 1 kHz, logarithmic above; unit-area triangles.
    let log_step = 6.4_f64.ln() / 27.;
    let max_mel = 15. + 8_f64.ln() / log_step;
    let edges: Vec<_> = (0..MELS + 2).map(|i| {
        let mel = i as f64 * max_mel / (MELS + 1) as f64;
        if mel < 15. { mel * (1000. / 15.) } else { 1000. * ((mel - 15.) * log_step).exp() }
    }).collect();
    let filters = edges.windows(3).map(|e| (0..=WINDOW / 2).filter_map(|k| {
        let hz = k as f64 * f64::from(RATE) / WINDOW as f64;
        let w = ((hz - e[0]) / (e[1] - e[0])).min((e[2] - hz) / (e[2] - e[1]));
        (w > 0.).then_some((k, (w * 2. / (e[2] - e[0])) as f32))
    }).collect()).collect();
    MelBank { window, roots, filters }
});

fn log_mel(samples: &[f32]) -> Result<Tensor> {
    ensure!(samples.len() <= HOP * FRAMES, "Whisper window exceeds 30 seconds");
    let mut mel = vec![-10.; FRAMES * MELS];
    let (mut buf, mut tmp) = ([(0., 0.); WINDOW], [(0., 0.); WINDOW]);
    let mut power = [0.; WINDOW / 2 + 1];
    let mut peak = -10_f32;
    for t in 0..FRAMES.min((samples.len() + WINDOW / 2).div_ceil(HOP)) {
        for (i, dst) in buf.iter_mut().enumerate() {
            let src = (t * HOP + i).abs_diff(WINDOW / 2);
            let src = if src >= HOP * FRAMES { 2 * (HOP * FRAMES - 1) - src } else { src };
            *dst = (samples.get(src).copied().unwrap_or(0.) * BANK.window[i], 0.);
        }
        fft(&mut buf, &mut tmp, &BANK.roots);
        for (p, &(a, b)) in power.iter_mut().zip(&buf) { *p = a*a + b*b; }
        for (bin, filter) in BANK.filters.iter().enumerate() {
            let val = filter.iter().map(|&(i, w)| w * power[i]).sum::<f32>().max(1e-10).log10();
            mel[bin * FRAMES + t] = val;
            peak = peak.max(val);
        }
    }
    ensure!(peak.is_finite(), "Whisper feature overflow");
    mel.iter_mut().for_each(|v| *v = (v.max(peak - 8.) + 4.) / 4.);
    Ok(Tensor::from_shape(&[1, MELS, FRAMES], &mel)?)
}

fn whisper_prefix(dec: &Decoder<'_>, tok: &Tokenizer, lang: Option<&str>) -> Result<Vec<u32>> {
    let mut ids = vec![token_id(dec.cfg, "decoder_start_token_id")?];
    if let Some(task) = tok.token_to_id("<|transcribe|>").filter(|_| tok.token_to_id("<|en|>").is_some()) {
        let language = if let Some(lang) = lang.filter(|s| !s.is_empty()) {
            let code = lang.trim().to_ascii_lowercase();
            tok.token_to_id(&format!("<|{code}|>")).filter(|_| (2..=3).contains(&code.len()) && code.bytes().all(|c| c.is_ascii_lowercase()))
                .with_context(|| format!("Expected a supported Whisper language code, got {lang}"))?
        } else {
            let languages: std::collections::HashSet<_> = tok.get_vocab(true).into_iter().filter_map(|(name, id)| {
                let code = name.strip_prefix("<|")?.strip_suffix("|>")?;
                ((2..=3).contains(&code.len()) && code.bytes().all(|c| c.is_ascii_lowercase())).then_some(id)
            }).collect();
            dec.next(&ids, |i| languages.contains(&i))?
        };
        ids.extend([language, task]);
    }
    if let Some(no_time) = tok.token_to_id("<|notimestamps|>") { ids.push(no_time); }
    Ok(ids)
}

pub async fn recognize_speech(state: &AppState, wav_bytes: &[u8], model: Option<&str>, lang: Option<&str>) -> Result<String> {
    Wave::parse(wav_bytes)?;
    let repo = Repo::open(state, ASR, model)?;
    let (cfg, tok, enc, dec) = tokio::try_join!(repo.config(), repo.tokenizer(), repo.graph(&["encoder_model"], true), repo.graph(&["decoder_model", "decoder_model_merged"], true))?;
    let (bytes, lang) = (wav_bytes.to_vec(), lang.map(str::to_owned));
    spawn_blocking(move || {
        let wav = Wave::parse(&bytes)?;
        let end = wav.resampled_len()?;
        let mut segments = Vec::new();
        let suppress = |key: &str| cfg[key].as_array().into_iter().flatten().filter_map(Value::as_u64).collect::<std::collections::HashSet<_>>();
        let (always, first) = (suppress("suppress_tokens"), suppress("begin_suppress_tokens"));
        let timestamps = tok.token_to_id("<|0.00|>").unwrap_or(u32::MAX);
        for start in (0..end).step_by(HOP * FRAMES) {
            let samples = wav.resample(start..end.min(start.saturating_add(HOP * FRAMES)))?;
            let features = log_mel(&samples)?.into_tvalue();
            let hidden = enc.run(|name| { ensure!(name == "input_features", "Unexpected Whisper input: {name}"); Ok(features.clone()) })?;
            let decoder = Decoder { graph: &dec, cfg: &cfg, hidden: output(&hidden, &["last_hidden_state"])? };
            let prefix = whisper_prefix(&decoder, &tok, lang.as_deref())?;
            let limit = integer(&cfg, &["max_target_positions", "max_length"])?.saturating_sub(prefix.len());
            let text = decoder.generate(&tok, prefix, limit, |id, initial| id < timestamps && !always.contains(&u64::from(id)) && !(initial && first.contains(&u64::from(id))))?;
            if !text.trim().is_empty() { segments.push(text.trim().to_owned()); }
        }
        Ok(segments.join(" "))
    }).await?
}

struct SpeechDecoder<'a> {
    graph: &'a Graph, cfg: &'a Value, hidden: &'a TValue, mask: TValue, speaker: TValue,
}
impl SpeechDecoder<'_> {
    fn mel(&self, bins: usize, reduction: usize) -> Result<TValue> {
        let seq = self.hidden.shape().get(1).copied().context("Invalid SpeechT5 encoder output")?;
        let max_steps = (seq * 20 / reduction).max(1);
        let mut history = vec![0f32; bins];
        let mut mel = Vec::new();
        let mut past = Outputs::new();
        for step in 0..max_steps {
            let mut out = self.graph.run(|name| Ok(match name {
                "output_sequence" => Tensor::from_shape(&[1, step + 1, bins], &history)?.into_tvalue(),
                "encoder_hidden_states" => self.hidden.clone(),
                "encoder_attention_mask" => self.mask.clone(),
                "speaker_embeddings" => self.speaker.clone(),
                "use_cache_branch" => Tensor::from_shape(&[1], &[!past.is_empty()])?.into_tvalue(),
                s if s.starts_with("past_key_values.") => match past.get(s) {
                    Some(v) => v.clone(), None if past.is_empty() => empty_past(self.cfg)?,
                    None => bail!("Missing SpeechT5 decoder state {s}"),
                },
                _ => bail!("Unexpected SpeechT5 decoder input: {name}"),
            }))?;
            let spectrum = out.get("spectrum").context("Missing SpeechT5 spectrum")?.as_slice::<f32>()?;
            ensure!(spectrum.len() == reduction * bins, "Unexpected SpeechT5 mel frame size");
            mel.extend_from_slice(spectrum);
            let prob = out.get("prob").context("Missing SpeechT5 stop probabilities")?.as_slice::<f32>()?;
            if prob.iter().any(|&p| p >= 0.5) { break; }
            if let Some(sequence) = out.get("output_sequence_out") {
                let sequence = sequence.as_slice::<f32>()?;
                ensure!(sequence.len() == history.len() + bins, "Unexpected decoder history length");
                history.extend_from_slice(&sequence[sequence.len() - bins..]);
            } else {
                history.extend_from_slice(&spectrum[spectrum.len() - bins..]);
            }
            for name in &self.graph.inputs {
                if let Some(key) = name.strip_prefix("past_key_values.") {
                    if let Some(value) = out.remove(&format!("present.{key}")) {
                        // The merged decoder returns empty cross-attention caches
                        // on subsequent steps; retain the encoder keys and values.
                        if !value.shape().contains(&0) { past.insert(name.clone(), value); }
                    }
                }
            }
        }
        Ok(Tensor::from_shape(&[1, mel.len() / bins, bins], &mel)?.into_tvalue())
    }
}

pub async fn synthesize_speech(state: &AppState, text: &str, model: Option<&str>, speaker_f32: Option<&[f32]>) -> Result<Vec<u8>> {
    let repo = Repo::open(state, TTS, model)?;
    let cfg = repo.config().await?;
    let dim = integer(&cfg, &["speaker_embedding_dim"])?;
    let bins = integer(&cfg, &["num_mel_bins"])?;
    let reduction = integer(&cfg, &["reduction_factor"])?;
    ensure!((1..=4096).contains(&dim) && (1..=1024).contains(&bins) && (1..=16).contains(&reduction), "Invalid SpeechT5 config");
    let speaker = match speaker_f32 {
        Some(v) => {
            ensure!(v.len() == dim && v.iter().all(|x| x.is_finite()), "Expected {dim} float32 speaker coordinates");
            v.to_vec()
        }
        None => vec![1. / (dim as f32).sqrt(); dim],
    };
    let (tok, enc, dec, post) = tokio::try_join!(repo.tokenizer(), repo.graph(&["encoder_model"], false),
        repo.graph(&["decoder_model_merged", "decoder_model"], false), repo.graph(&["decoder_postnet_and_vocoder", "decoder_postnet"], false))?;
    let vocoder = if post.outputs.iter().any(|s| s == "waveform") { None } else {
        Some(Repo::open(state, TTS, Some("Xenova/speecht5_hifigan"))?.graph(&["model"], false).await?)
    };
    let text = text.to_owned();
    spawn_blocking(move || {
        let input = encode(&tok, &text)?;
        ensure!(input.len() <= integer(&cfg, &["max_text_positions"])? && !input.get_ids().is_empty(), "Text outside SpeechT5 position limits");
        let encoded = text_graph(&enc, &input)?;
        let hidden = output(&encoded, &["last_hidden_state", "encoder_hidden_states", "encoder_outputs"])?;
        let mask = match encoded.get("encoder_attention_mask").or_else(|| encoded.get("attention_mask")) {
            Some(mask) => mask.clone(), None => ids_tensor(input.get_attention_mask())?,
        };
        let decoder = SpeechDecoder { graph: &dec, cfg: &cfg, hidden, mask, speaker: Tensor::from_shape(&[1, dim], &speaker)?.into_tvalue() };
        let mel = decoder.mel(bins, reduction)?;
        ensure!(post.inputs.len() == 1, "Expected a single postnet spectrogram input");
        let features = post.run(|_| Ok(mel.clone()))?;
        let wave = if let Some(vocoder) = vocoder {
            let refined = output(&features, &["postnet_spectrogram", "spectrogram"])?;
            vocoder.run(|name| { ensure!(name == "spectrogram", "Unexpected vocoder input: {name}"); Ok(refined.clone()) })?
        } else { features };
        let samples = output(&wave, &["waveform"])?.as_slice::<f32>()?;
        ensure!(!samples.is_empty(), "Empty vocoder output");
        float_wav(samples)
    }).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_probabilities() -> Result<()> {
        let scores = probabilities(&[1000., 1002., 1001.], false)?;
        assert!((scores.iter().sum::<f32>() - 1.).abs() < 1e-6);
        assert!((scores[1] - 0.665241).abs() < 1e-6);
        assert_eq!(probabilities(&[0., 0.], true)?, [0.5, 0.5]);
        Ok(())
    }

    #[test]
    fn masked_mean_is_unit_length() -> Result<()> {
        let row = pooled(&[2., 4., 4., 4., 100., 0.], &[1, 1, 0], 2)?;
        assert!((row[0] - 0.6).abs() < 1e-6 && (row[1] - 0.8).abs() < 1e-6);
        assert!(pooled(&[2.], &[0], 1).is_err());
        Ok(())
    }

    #[test]
    fn stereo_pcm16_resampling() -> Result<()> {
        let mut wav = b"RIFF\x2c\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x40\x1f\0\0\0\x7d\0\0\x04\0\x10\0data\x08\0\0\0".to_vec();
        for s in [0_i16, 0, 16384, 8192] { wav.extend(s.to_le_bytes()); }
        let parsed = Wave::parse(&wav)?;
        let samples = parsed.resample(0..parsed.resampled_len()?)?;
        let last = 0.75 * std::f32::consts::FRAC_1_SQRT_2;
        assert_eq!(samples, [0., last / 2., last, last]);
        assert!(Wave::parse(&wav[..wav.len() - 1]).is_err());
        Ok(())
    }

    #[test]
    fn ieee_float_wave_round_trip() -> Result<()> {
        let samples = [-0.5, 0., 0.25, 1.];
        let bytes = float_wav(&samples)?;
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into()?) as usize, bytes.len() - 8);
        assert_eq!(&bytes[20..22], &3u16.to_le_bytes());
        let wav = Wave::parse(&bytes)?;
        assert_eq!((wav.rate, wav.channels), (RATE, 1));
        assert_eq!(wav.resample(0..wav.resampled_len()?)?, samples);
        Ok(())
    }

    #[test]
    fn whisper_silence_and_tone() -> Result<()> {
        let features = log_mel(&[0.; WINDOW])?;
        assert_eq!(features.shape(), &[1, 80, 3000]);
        assert!(features.as_slice::<f32>()?.iter().all(|x| *x == -1.5));
        let tone: Vec<_> = (0..1600).map(|i| (std::f32::consts::TAU * i as f32 / 16.).sin()).collect();
        let features = log_mel(&tone)?;
        let mel = features.as_slice::<f32>()?;
        // A 1 kHz sinusoid peaks at Slaney mel 15 (filter near index 26).
        let bin = (0..MELS).max_by(|a, b| mel[a * FRAMES + 4].total_cmp(&mel[b * FRAMES + 4])).unwrap();
        assert!((25..=27).contains(&bin));
        assert!(mel[bin * FRAMES + 4] > mel[bin * FRAMES + 100]);
        Ok(())
    }

    #[test]
    fn repo_names_are_single_components() -> Result<()> {
        assert_eq!(sanitize_repo("Xenova/whisper-small")?, "models--Xenova--whisper-small");
        for bad in ["../escape", "a/b/c", "C:/a", "x\\y", "%2e%2e", "a--b"] { assert!(sanitize_repo(bad).is_err()); }
        Ok(())
    }
}
