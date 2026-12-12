use std::{collections::HashMap, convert::Infallible, future::Future, sync::{Arc, LazyLock, Weak}, time::Duration};

use axum::{Extension, Router, body::Body, extract::{Path, Query}, http::{HeaderMap, HeaderValue, StatusCode}, response::{IntoResponse, Response}, routing::{get, post}};
use bytes::Bytes;
use dashmap::{DashMap, mapref::entry::Entry};
use futures_util::{StreamExt, stream};
use parking_lot::Mutex;
use st_core::{AppState, UserContext};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

pub type ResumableStore = DashMap<String, Arc<ResumableJob>>;
static JOBS: LazyLock<ResumableStore> = LazyLock::new(DashMap::new);
const TTL: Duration = Duration::from_secs(30 * 60);
const SKIP: [&str; 8] = ["content-length", "content-encoding", "transfer-encoding", "connection", "keep-alive", "etag", "set-cookie", "date"];

#[derive(Default, PartialEq, Eq, Clone, Copy)]
enum Phase { #[default] Running, Done, Cancelled }

#[derive(Default)]
struct Capture {
    phase: Phase,
    head: Option<(StatusCode, HeaderMap)>,
    // Cumulative byte end makes repeated tail polls logarithmic in the history size.
    chunks: Vec<(usize, Bytes)>,
    size: usize,
}

impl Capture {
    fn suffix(&self, offset: usize) -> Vec<Bytes> {
        let i = self.chunks.partition_point(|(end, _)| *end <= offset);
        self.chunks[i..].iter().map(|(end, b)| b.slice(offset.saturating_sub(end - b.len())..)).collect()
    }
}

pub struct ResumableJob {
    owner: String,
    data: Mutex<Capture>,
    changed: watch::Sender<()>,
    cancel: CancellationToken,
}

impl ResumableJob {
    fn finish(&self, phase: Phase) -> bool {
        let mut d = self.data.lock();
        if d.phase != Phase::Running { return false; }
        d.phase = phase;
        self.changed.send_replace(());
        true
    }
}

fn expire(id: String, weak: Weak<ResumableJob>, detached: bool) {
    tokio::spawn(async move {
        tokio::time::sleep(TTL).await;
        if let Some(job) = weak.upgrade() {
            JOBS.remove_if(&id, |_, current| Arc::ptr_eq(current, &job) && (!detached || job.finish(Phase::Cancelled)));
            if detached && job.data.lock().phase == Phase::Cancelled { job.cancel.cancel(); }
        }
    });
}

// Own this before waiting for the response head, then move it into the live body.
struct Connection(String, Arc<ResumableJob>);
impl Drop for Connection {
    fn drop(&mut self) {
        if self.1.data.lock().phase == Phase::Running {
            expire(std::mem::take(&mut self.0), Arc::downgrade(&self.1), true);
        }
    }
}

fn valid_id(id: &str) -> bool {
    (16..=64).contains(&id.len()) && id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

/// Called only by the POST generate handler, after request-body extraction.
pub async fn handle_generate_with_resumable(headers: &HeaderMap, owner: &str, generate: impl Future<Output = Response> + Send + 'static) -> Response {
    let Some(id) = headers.get("x-resumable-id").and_then(|v| v.to_str().ok()).filter(|s| valid_id(s)) else { return generate.await };
    let job = match JOBS.entry(id.to_owned()) {
        Entry::Occupied(_) => None,
        Entry::Vacant(slot) => Some(slot.insert(Arc::new(ResumableJob {
            owner: owner.to_owned(), data: Mutex::default(), changed: watch::channel(()).0, cancel: CancellationToken::new(),
        })).clone()),
    };
    let Some(job) = job else { return generate.await };
    let guard = Connection(id.to_owned(), job.clone());
    let id = id.to_owned();
    let (tx, rx) = oneshot::channel();
    let mut changes = job.changed.subscribe();
    let producer = job.clone();
    tokio::spawn(async move {
        let job = producer;
        let capture = async {
            let (parts, body) = generate.await.into_parts();
            let mut retained = parts.headers.clone();
            for k in SKIP { retained.remove(k); }
            job.data.lock().head = Some((parts.status, retained));
            job.changed.send_replace(());
            let _ = tx.send(parts);
            let mut stream = body.into_data_stream();
            while let Some(chunk) = stream.next().await {
                let Ok(bytes) = chunk else { return Phase::Cancelled };
                if bytes.is_empty() { continue; }
                let mut d = job.data.lock();
                if d.phase != Phase::Running { return Phase::Cancelled; }
                d.size += bytes.len();
                let end = d.size;
                d.chunks.push((end, bytes));
                job.changed.send_replace(());
            }
            Phase::Done
        };
        tokio::select! {
            biased;
            _ = job.cancel.cancelled() => {},
            phase = capture => if job.finish(phase) { expire(id, Arc::downgrade(&job), false); },
        }
    });
    let Ok(parts) = rx.await else { return StatusCode::SERVICE_UNAVAILABLE.into_response() };
    let body = async_stream::try_stream! {
        let _guard = guard;
        let mut i = 0;
        loop {
            let (chunk, phase) = { let d = job.data.lock(); (d.chunks.get(i).map(|(_, b)| b.clone()), d.phase) };
            if phase == Phase::Cancelled { Err(std::io::Error::other("Generation cancelled"))?; }
            if let Some(chunk) = chunk { i += 1; yield chunk; }
            else if phase != Phase::Running || changes.changed().await.is_err() { break; }
        }
    };
    // Pin the error type of try_stream (Body accepts any boxed error).
    Response::from_parts(parts, Body::from_stream(body.map(|r: Result<Bytes, std::io::Error>| r)))
}

fn offset_number(raw: &str) -> Option<usize> {
    let s = raw.trim();
    let n = if s.is_empty() { 0.0 } else if let Some((digits, radix)) = [("0x",16),("0o",8),("0b",2)].into_iter().find_map(|(p,r)| s.get(..2).filter(|x| x.eq_ignore_ascii_case(p)).map(|_| (&s[2..],r))) {
        u64::from_str_radix(digits, radix).ok()? as f64
    } else { s.parse::<f64>().ok()? };
    (n.fract() == 0.0 && (0.0..=9007199254740991.0).contains(&n)).then_some(n as usize)
}

async fn poll(Path(id): Path<String>, user: Option<Extension<UserContext>>, Query(q): Query<HashMap<String,String>>) -> Response {
    let owner = user.as_ref().map_or("", |u| u.profile.handle.as_str());
    let Some(job) = JOBS.get(&id).filter(|j| j.owner == owner).map(|j| j.clone()) else { return StatusCode::NOT_FOUND.into_response() };
    let Some(offset) = offset_number(q.get("offset").map_or("0", String::as_str)).filter(|n| *n <= job.data.lock().size) else { return StatusCode::RANGE_NOT_SATISFIABLE.into_response() };
    let mut changes = job.changed.subscribe();
    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            { let d = job.data.lock(); if d.phase != Phase::Running || (d.head.is_some() && d.size > offset) { break; } }
            if changes.changed().await.is_err() { break; }
        }
    }).await;
    let d = job.data.lock();
    let (status, mut headers) = d.head.clone().unwrap_or_default();
    let (status, phase) = match d.phase {
        Phase::Running if d.head.is_none() => (StatusCode::ACCEPTED, "pending"),
        Phase::Running => (status, "running"), Phase::Done => (status, "done"), Phase::Cancelled => (status, "cancelled"),
    };
    headers.entry("cache-control").or_insert(HeaderValue::from_static("no-store"));
    headers.insert("x-resumable-state", HeaderValue::from_static(phase));
    (status, headers, Body::from_stream(stream::iter(d.suffix(offset).into_iter().map(Ok::<_, Infallible>)))).into_response()
}

async fn discard(Path(id): Path<String>, user: Option<Extension<UserContext>>) -> StatusCode {
    let owner = user.as_ref().map_or("", |u| u.profile.handle.as_str());
    if let Some((_, job)) = JOBS.remove_if(&id, |_, j| j.owner == owner) {
        if job.finish(Phase::Cancelled) { job.cancel.cancel(); }
    }
    StatusCode::NO_CONTENT
}

pub fn resumable_router() -> Router<AppState> {
    Router::new().route("/{id}", get(poll)).route("/{id}/discard", post(discard))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn byte_offsets_inside_and_between_segments() {
        let mut d = Capture::default();
        d.chunks = vec![(2, Bytes::from_static(b"x\xc3")), (5, Bytes::from_static(b"\xa9\n\n"))];
        for offset in 0..=5 { assert_eq!(d.suffix(offset).concat(), &"xé\n\n".as_bytes()[offset..]); }
        for bad in ["1.5", "NaN", "-1", "inf", "9007199254740992"] { assert!(offset_number(bad).is_none()); }
        assert_eq!(offset_number(" 2e1 "), Some(20));
        assert!(!valid_id("àbcdefghijklmnop"));
    }
}
