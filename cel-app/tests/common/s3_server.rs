//! A minimal S3 server for tests: path-style GET, HEAD, PUT (with `If-None-Match: *` and `If-Match`),
//! DELETE and ListObjectsV2, over HTTP on 127.0.0.1 in its own thread and runtime.
//!
//! It implements only what object_store's S3 client sends for those calls. Request signatures are
//! not verified: tests prove how the client reacts to answers, not that AWS accepts its signing.
//! Every read-modify-write runs under one mutex, so the conditional writes are atomic.
//!
//! Fault knobs: force a status for the next N requests or for a key prefix, accept writes whose
//! condition fails, answer late, and cap the page size. Error bodies echo the request's
//! `Authorization` header, as S3 echoes an access key id, so a client that forwards a response body
//! shows up in the tests. Free of test-only macros, so an example binary can drive it too.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::io;
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Query, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use sha2::{Digest as _, Sha256};
use tokio::runtime::Builder;
use tokio::sync::oneshot;

const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const LAST_MODIFIED_HTTP: &str = "Thu, 01 Jan 2026 00:00:00 GMT";
const LAST_MODIFIED_XML: &str = "2026-01-01T00:00:00.000Z";
const DEFAULT_PAGE_SIZE: usize = 1000;
/// The length of an MD5 digest in hex, which is what an S3 ETag of a single-part upload is.
const CONTENT_ETAG_HEX_LEN: usize = 32;

struct Stored {
    bytes: Vec<u8>,
    etag: String,
}

#[derive(Default)]
struct Faults {
    next: Option<(u16, usize)>,
    by_prefix: Vec<(String, u16)>,
    delete_by_prefix: Vec<(String, u16)>,
    ignore_conditions: bool,
    missing_if_match_status: Option<u16>,
    delay: Duration,
    page_size: Option<usize>,
    lost_answers: Vec<String>,
}

#[derive(Default)]
struct ServerState {
    content_etags: bool,
    objects: BTreeMap<String, Stored>,
    writes: u64,
    faults: Faults,
    log: Vec<String>,
    signings: Vec<Signing>,
}

/// The credentials headers one request carried.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signing {
    pub authorization: Option<String>,
    pub security_token: Option<String>,
}

struct Shared {
    bucket: String,
    state: Mutex<ServerState>,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, ServerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct S3Server {
    address: SocketAddr,
    shared: Arc<Shared>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl S3Server {
    /// Serves `bucket` on a free loopback port until dropped.
    pub fn start(bucket: &str) -> io::Result<Self> {
        Self::start_on(bucket, 0)
    }

    /// Serves `bucket` on loopback `port` (0 for a free one) until dropped.
    pub fn start_on(bucket: &str, port: u16) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let shared = Arc::new(Shared { bucket: bucket.to_owned(), state: Mutex::new(ServerState::default()) });
        let (stop, stopped) = oneshot::channel::<()>();
        let served = Arc::clone(&shared);
        let (ready, started) = std::sync::mpsc::channel::<io::Result<()>>();
        let thread = std::thread::spawn(move || {
            // The receiver outlives this thread's startup, so a failed send cannot happen before `start` returns.
            let runtime = match Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            runtime.block_on(async move {
                let listener = match tokio::net::TcpListener::from_std(listener) {
                    Ok(listener) => listener,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                let app = Router::new().fallback(handle).with_state(served);
                tokio::spawn(async move {
                    let _ = axum::serve(listener, app).await;
                });
                let _ = ready.send(Ok(()));
                let _ = stopped.await;
            });
        });
        let outcome = started.recv().unwrap_or_else(|_| Err(io::Error::other("the server thread died while starting")));
        if let Err(error) = outcome {
            let _ = thread.join();
            return Err(error);
        }
        Ok(Self { address, shared, stop: Some(stop), thread: Some(thread) })
    }

    /// `http://127.0.0.1:<port>`, for the spec's `endpoint` key.
    pub fn endpoint(&self) -> String {
        format!("http://{}", self.address)
    }

    pub fn bucket(&self) -> &str {
        &self.shared.bucket
    }

    /// Stores `bytes` at `key` as a server-side write; returns the ETag.
    pub fn put_object(&self, key: &str, bytes: &[u8]) -> String {
        let mut state = self.shared.lock();
        store(&mut state, key, bytes)
    }

    pub fn object(&self, key: &str) -> Option<Vec<u8>> {
        self.shared.lock().objects.get(key).map(|stored| stored.bytes.clone())
    }

    pub fn etag(&self, key: &str) -> Option<String> {
        self.shared.lock().objects.get(key).map(|stored| stored.etag.clone())
    }

    /// Removes every object whose key starts with `key_prefix` and returns how many there were: an
    /// operator clearing old objects out of the bucket.
    pub fn remove_prefix(&self, key_prefix: &str) -> usize {
        let mut state = self.shared.lock();
        let before = state.objects.len();
        state.objects.retain(|key, _| !key.starts_with(key_prefix));
        before - state.objects.len()
    }

    pub fn keys(&self) -> Vec<String> {
        self.shared.lock().objects.keys().cloned().collect()
    }

    /// Answers the next `times` requests with `status` and does not look at them.
    pub fn fail_next(&self, status: u16, times: usize) {
        self.shared.lock().faults.next = Some((status, times));
    }

    /// Answers every request on a key (or listing prefix) starting with `key_prefix` with `status`.
    pub fn fail_prefix(&self, key_prefix: &str, status: u16) {
        self.shared.lock().faults.by_prefix.push((key_prefix.to_owned(), status));
    }

    /// Answers every `DELETE` on a key starting with `key_prefix` with `status`; other methods pass.
    pub fn fail_deletes(&self, key_prefix: &str, status: u16) {
        self.shared.lock().faults.delete_by_prefix.push((key_prefix.to_owned(), status));
    }

    /// Applies the next successful write to a key starting with `key_prefix`, then answers 500: the
    /// write landed and the client never learns it.
    pub fn lose_next_answer(&self, key_prefix: &str) {
        self.shared.lock().faults.lost_answers.push(key_prefix.to_owned());
    }

    /// Gives every object the ETag real S3 and R2 give a single-part upload, a hash of its bytes
    /// (SHA-256 cut to the 32 hex digits of an MD5), instead of one that also counts the writes. Two
    /// writes of the same bytes then share an ETag, as they do there. Applies to writes from now on.
    pub fn content_etags(&self) {
        self.shared.lock().content_etags = true;
    }

    /// Accepts writes whose `If-None-Match` or `If-Match` condition fails, like a server that does
    /// not implement the headers.
    pub fn ignore_conditions(&self, on: bool) {
        self.shared.lock().faults.ignore_conditions = on;
    }

    /// The status for an `If-Match` write to a key that does not exist: 412 (R2, MinIO) by default,
    /// 404 on real S3.
    pub fn missing_if_match_status(&self, status: u16) {
        self.shared.lock().faults.missing_if_match_status = Some(status);
    }

    /// Waits this long before answering each request.
    pub fn delay_responses(&self, delay: Duration) {
        self.shared.lock().faults.delay = delay;
    }

    /// Never returns more than `size` entries in one listing page.
    pub fn page_size(&self, size: usize) {
        self.shared.lock().faults.page_size = Some(size);
    }

    pub fn clear_faults(&self) {
        self.shared.lock().faults = Faults::default();
    }

    /// One `METHOD /path` line per request received, in order, faulted ones included.
    pub fn requests(&self) -> Vec<String> {
        self.shared.lock().log.clone()
    }

    /// The `Authorization` and `x-amz-security-token` headers of every request, in order.
    pub fn signings(&self) -> Vec<Signing> {
        self.shared.lock().signings.clone()
    }

    pub fn request_count(&self) -> usize {
        self.shared.lock().log.len()
    }
}

impl Drop for S3Server {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn store(state: &mut ServerState, key: &str, bytes: &[u8]) -> String {
    state.writes += 1;
    let etag = if state.content_etags {
        let hex: String = Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect();
        format!("\"{}\"", &hex[..CONTENT_ETAG_HEX_LEN])
    } else {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        format!("\"{:016x}{:08x}\"", hasher.finish(), state.writes)
    };
    state.objects.insert(key.to_owned(), Stored { bytes: bytes.to_vec(), etag: etag.clone() });
    etag
}

fn reply(status: u16, headers: &[(&str, &str)], body: Vec<u8>) -> Response {
    let mut builder =
        Response::builder().status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR));
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::from(body)).unwrap_or_default()
}

fn error_reply(status: u16, code: &str, request: &HeaderMap) -> Response {
    let echoed = request.get(header::AUTHORIZATION).and_then(|value| value.to_str().ok()).unwrap_or("");
    let body = format!("<Error><Code>{code}</Code><Message>{}</Message></Error>", escape(echoed));
    reply(status, &[("content-type", "application/xml")], body.into_bytes())
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn code_of(status: u16) -> &'static str {
    match status {
        401 | 403 => "AccessDenied",
        404 => "NoSuchKey",
        409 => "OperationAborted",
        412 => "PreconditionFailed",
        _ => "InternalError",
    }
}

async fn handle(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let path = parts.uri.path().trim_start_matches('/').to_owned();
    let query: HashMap<String, String> = Query::try_from_uri(&parts.uri).map(|Query(query)| query).unwrap_or_default();
    let (bucket, key) = path.split_once('/').map_or((path.as_str(), ""), |(bucket, key)| (bucket, key));
    let subject = if key.is_empty() { query.get("prefix").cloned().unwrap_or_default() } else { key.to_owned() };

    let (delay, forced) = {
        let mut state = shared.lock();
        state.log.push(format!("{} /{path}", parts.method));
        let text_of = |name: &str| parts.headers.get(name).and_then(|value| value.to_str().ok()).map(str::to_owned);
        state
            .signings
            .push(Signing { authorization: text_of("authorization"), security_token: text_of("x-amz-security-token") });
        let delay = state.faults.delay;
        let by_prefix =
            state.faults.by_prefix.iter().find(|(prefix, _)| subject.starts_with(prefix)).map(|(_, status)| *status);
        let by_prefix = by_prefix.or_else(|| {
            (parts.method == Method::DELETE)
                .then(|| state.faults.delete_by_prefix.iter().find(|(prefix, _)| subject.starts_with(prefix)))
                .flatten()
                .map(|(_, status)| *status)
        });
        let next = match state.faults.next {
            Some((status, times)) if times > 0 => {
                state.faults.next = Some((status, times - 1));
                Some(status)
            }
            _ => None,
        };
        (delay, next.or(by_prefix))
    };
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    if let Some(status) = forced {
        return error_reply(status, code_of(status), &parts.headers);
    }
    if bucket != shared.bucket {
        return error_reply(404, "NoSuchBucket", &parts.headers);
    }
    let Ok(bytes) = to_bytes(body, MAX_BODY_BYTES).await else {
        return error_reply(400, "IncompleteBody", &parts.headers);
    };
    let mut state = shared.lock();
    match (&parts.method, key.is_empty()) {
        (&Method::GET, true) => list(&state, &query),
        (&Method::GET | &Method::HEAD, false) => match state.objects.get(key) {
            Some(stored) => reply(
                200,
                &[
                    ("etag", &stored.etag),
                    ("last-modified", LAST_MODIFIED_HTTP),
                    ("content-type", "application/octet-stream"),
                ],
                stored.bytes.clone(),
            ),
            None => error_reply(404, "NoSuchKey", &parts.headers),
        },
        (&Method::PUT, false) => {
            let answer = put(&mut state, key, &bytes, &parts.headers);
            match state.faults.lost_answers.iter().position(|prefix| key.starts_with(prefix)) {
                Some(at) if answer.status().is_success() => {
                    state.faults.lost_answers.remove(at);
                    error_reply(500, "InternalError", &parts.headers)
                }
                _ => answer,
            }
        }
        (&Method::DELETE, false) => {
            state.objects.remove(key);
            reply(204, &[], Vec::new())
        }
        _ => error_reply(405, "MethodNotAllowed", &parts.headers),
    }
}

fn put(state: &mut ServerState, key: &str, bytes: &[u8], headers: &HeaderMap) -> Response {
    if !state.faults.ignore_conditions {
        let current = state.objects.get(key).map(|stored| stored.etag.as_str());
        let header_of = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
        if header_of("if-none-match") == Some("*") && current.is_some() {
            return error_reply(412, "PreconditionFailed", headers);
        }
        if let Some(expected) = header_of("if-match") {
            match current {
                None => {
                    let status = state.faults.missing_if_match_status.unwrap_or(412);
                    return error_reply(status, code_of(status), headers);
                }
                Some(etag) if etag != expected => return error_reply(412, "PreconditionFailed", headers),
                Some(_) => {}
            }
        }
    }
    let etag = store(state, key, bytes);
    reply(200, &[("etag", &etag)], Vec::new())
}

enum Entry<'a> {
    Object(&'a str, &'a Stored),
    Directory(String),
}

impl Entry<'_> {
    fn sort_key(&self) -> &str {
        match self {
            Entry::Object(key, _) => key,
            Entry::Directory(prefix) => prefix,
        }
    }
}

fn list(state: &ServerState, query: &HashMap<String, String>) -> Response {
    let prefix = query.get("prefix").map_or("", String::as_str);
    let delimiter = query.get("delimiter").map(String::as_str).filter(|d| !d.is_empty());
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    for (key, stored) in state.objects.range(prefix.to_owned()..).take_while(|(key, _)| key.starts_with(prefix)) {
        let directory = delimiter.and_then(|d| {
            key[prefix.len()..].find(d).map(|at| format!("{prefix}{}", &key[prefix.len()..prefix.len() + at + d.len()]))
        });
        match directory {
            Some(directory) if seen.insert(directory.clone()) => entries.push(Entry::Directory(directory)),
            Some(_) => {}
            None => entries.push(Entry::Object(key, stored)),
        }
    }
    let after = query.get("continuation-token").map(String::as_str);
    let start =
        after.map_or(0, |token| entries.iter().position(|entry| entry.sort_key() > token).unwrap_or(entries.len()));
    let asked = query.get("max-keys").and_then(|value| value.parse::<usize>().ok()).unwrap_or(DEFAULT_PAGE_SIZE);
    let limit = asked.min(state.faults.page_size.unwrap_or(DEFAULT_PAGE_SIZE)).max(1);
    let page = &entries[start..entries.len().min(start + limit)];
    let truncated = start + page.len() < entries.len();

    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult><Name>{}</Name><KeyCount>{}</KeyCount>",
        escape(""),
        page.len()
    );
    xml.push_str(&format!("<IsTruncated>{truncated}</IsTruncated>"));
    if let (true, Some(last)) = (truncated, page.last()) {
        xml.push_str(&format!("<NextContinuationToken>{}</NextContinuationToken>", escape(last.sort_key())));
    }
    for entry in page {
        match entry {
            Entry::Object(key, stored) => xml.push_str(&format!(
                "<Contents><Key>{}</Key><LastModified>{LAST_MODIFIED_XML}</LastModified><ETag>{}</ETag><Size>{}</Size></Contents>",
                escape(key),
                escape(&stored.etag),
                stored.bytes.len()
            )),
            Entry::Directory(directory) => {
                xml.push_str(&format!("<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>", escape(directory)));
            }
        }
    }
    xml.push_str("</ListBucketResult>");
    reply(200, &[("content-type", "application/xml")], xml.into_bytes())
}
