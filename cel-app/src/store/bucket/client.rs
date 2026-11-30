//! A synchronous client for one prefix of an S3-compatible bucket.
//!
//! `Bucket` owns a small tokio runtime and hands each request to it over a channel, so it works
//! from plain threads and from inside another runtime (`block_on` would panic there). The writes
//! are conditional puts; `probe` checks once that the server honours the conditions.
//!
//! object_store's own retry is switched off. This client retries a failed request itself, and only
//! when the failure says nothing about the stored data: a 5xx answer, a timeout or a connection
//! failure. Every other answer is final, and a failure that is neither an answer nor a transport
//! failure is a damaged server (`CorruptStore`), never retried. object_store's error text can carry
//! URLs and response bodies, so it is read for a status and dropped, never forwarded.
//!
//! A write whose answer was lost (the request landed, the reply timed out) comes back from its
//! retry as "exists" or "precondition failed". After any retried try the client reads the key and
//! treats an object holding exactly the bytes it wrote as its own write. That is safe because every
//! key it writes holds content that names its writer: objects are content-addressed, and states and
//! locks carry a lineage and serial or a lock id.
//!
//! The underlying HTTP client reads `HTTP_PROXY`, `HTTPS_PROXY` and `NO_PROXY` from the process
//! environment. A local endpoint behind such a variable needs its host in `NO_PROXY`.

use std::error::Error as StdError;
use std::fmt;
use std::future::Future;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::TryStreamExt;
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::client::{ClientOptions, HttpError, HttpErrorKind};
use object_store::path::Path;
use object_store::{
    ObjectMeta, ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload, RetryConfig, UpdateVersion,
};
use tokio::runtime::{Builder, Runtime};

use super::credentials::{Credentials, env_text};
use super::spec::{Endpoint, S3Location, validate_region};
use crate::config::ObjectStoreConfig;
use crate::error::{Error, StoreOperation};
use crate::store::{BackendId, Services};

const DEFAULT_REGION: &str = "us-east-1";
const ENV_ENDPOINT: &str = "AWS_ENDPOINT_URL";
const ENV_REGION: &str = "AWS_REGION";
const ENV_DEFAULT_REGION: &str = "AWS_DEFAULT_REGION";
/// Where `probe` writes; under the prefix like every other key.
const PROBE_DIR: &str = "probe";
/// An ETag no object has, so a conditional write against it must be refused.
const PROBE_MISMATCH_ETAG: &str = "\"cel-probe-mismatch\"";
/// Each probe write has its own bytes, so reading the key back after a retried try can tell
/// which of them landed.
const PROBE_CREATE_BODY: &[u8] = b"probe-create";
const PROBE_CREATE_AGAIN_BODY: &[u8] = b"probe-create-again";
const PROBE_MISMATCH_BODY: &[u8] = b"probe-mismatch";
const PROBE_MATCH_BODY: &[u8] = b"probe-match";
/// object_store's `Display` of a failed request carries this before the status; it must match the
/// `RequestError::Status` message in object_store's client/retry.rs, which `object_store = "=0.14.2"`
/// pins.
const STATUS_MARKER: &str = "non-2xx status code: ";
const UNREADABLE_ANSWER: &str = "the server's answer could not be read";
const CLIENT_WORKERS: usize = 1;

/// How the bucket waits between two tries; tests record the durations instead of sleeping.
pub trait Pause: Send + Sync {
    fn pause(&self, duration: Duration);
}

/// Sleeps the calling thread.
#[derive(Clone, Copy, Debug, Default)]
pub struct ThreadPause;

impl Pause for ThreadPause {
    fn pause(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// An entity tag exactly as the server sent it, quotes included; the value a conditional write sends back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ETag(String);

impl ETag {
    /// An ETag read back from the local cache, where it was stored as the server sent it.
    pub(super) fn from_cached(text: &str) -> Self {
        Self(text.to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BucketObject {
    pub bytes: Vec<u8>,
    pub etag: ETag,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BucketCreate {
    Created(ETag),
    AlreadyExists,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BucketReplace {
    Replaced(ETag),
    /// The object changed, or is gone, since the ETag was read.
    Stale,
}

/// An object found by a listing; `key` is relative to the bucket's prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BucketEntry {
    pub key: String,
    pub etag: ETag,
    pub size: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BucketListing {
    pub objects: Vec<BucketEntry>,
    /// Sub-directories, relative to the prefix, without a trailing `/`.
    pub directories: Vec<String>,
}

/// What the server answered that is not a failure.
enum Answer {
    NotFound,
    Precondition,
    Exists,
}

/// What `call` returns: the outcome, and whether an earlier try failed transiently, so the request
/// may have landed unseen.
struct Called<T> {
    outcome: Result<T, Answer>,
    retried: bool,
}

enum Verdict {
    Answer(Answer),
    Transient,
    Fail(Error),
}

/// The result of one `get` request before its body is trusted.
enum GetOutcome {
    TooLarge,
    Body(Vec<u8>, Option<String>),
}

pub struct Bucket {
    label: String,
    prefix: String,
    store: Arc<AmazonS3>,
    /// `None` only while `drop` hands the runtime over to be shut down.
    runtime: Option<Runtime>,
    config: ObjectStoreConfig,
    services: Services,
    pause: Arc<dyn Pause>,
    /// Whether `probe` has passed; the lock also keeps two first writers from probing at once.
    conditions_honoured: Mutex<bool>,
}

impl fmt::Debug for Bucket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bucket").field("store", &self.label).finish_non_exhaustive()
    }
}

impl Bucket {
    /// Builds the client for `location`. The environment of `services` supplies the credentials,
    /// and the endpoint and region the spec leaves out; its pause is what the client waits with
    /// between retries. Nothing is requested yet; a missing credential, an invalid endpoint or
    /// region fails here.
    pub fn open(location: &S3Location, config: &ObjectStoreConfig, services: Services) -> Result<Self, Error> {
        let env = services.env();
        let pause = services.pause();
        config.validate()?;
        let label = location.label();
        let invalid = |reason: &'static str| Error::InvalidStoreSpec {
            input: format!("{}:{label}", BackendId::OBJECT_STORE),
            reason,
        };
        let var = |name: &'static str| env_text(env, name);
        let resolved = Credentials::resolve(location.credentials(), &label, env)?;
        let endpoint = match location.endpoint() {
            Some(endpoint) => Some(endpoint.clone()),
            None => match var(ENV_ENDPOINT)?.or(resolved.endpoint) {
                Some(text) => Some(Endpoint::parse(&text, location.allow_http()).map_err(invalid)?),
                None => None,
            },
        };
        let region = match location.region() {
            Some(region) => Some(region.to_owned()),
            None => match var(ENV_REGION)?.or(resolved.region) {
                Some(region) => Some(region),
                None => var(ENV_DEFAULT_REGION)?,
            },
        };
        let region = match region {
            Some(region) => validate_region(&region).map_err(invalid)?,
            None => DEFAULT_REGION.to_owned(),
        };
        let credentials = resolved.credentials;

        let options = ClientOptions::new()
            .with_timeout(config.request_timeout)
            .with_connect_timeout(config.connect_timeout)
            .with_allow_http(endpoint.as_ref().is_some_and(|endpoint| !endpoint.is_https()));
        let no_retry = RetryConfig { max_retries: 0, ..RetryConfig::default() };
        let mut builder = AmazonS3Builder::new()
            .with_bucket_name(location.bucket())
            .with_region(region)
            .with_client_options(options)
            .with_retry(no_retry)
            // The bulk delete is a POST that several S3-compatible servers lack; a plain DELETE works on all.
            .with_disable_bulk_delete(true)
            .with_virtual_hosted_style_request(!location.path_style());
        if let Some(endpoint) = &endpoint {
            builder = if location.path_style() {
                builder.with_endpoint(endpoint.url(None))
            } else if endpoint.is_ip() {
                return Err(invalid("an endpoint that is an IP address needs path_style=true"));
            } else {
                builder.with_endpoint(endpoint.url(Some(location.bucket())))
            };
        }
        let store = credentials
            .apply(builder)
            .build()
            .map_err(|_| invalid("the object-store client cannot be built from this location"))?;
        let runtime = Builder::new_multi_thread()
            .worker_threads(CLIENT_WORKERS)
            .enable_all()
            .build()
            .map_err(|source| Error::ClientRuntime { store: label.clone(), source })?;
        Ok(Self {
            label,
            prefix: location.prefix().to_owned(),
            store: Arc::new(store),
            runtime: Some(runtime),
            config: *config,
            services,
            pause,
            conditions_honoured: Mutex::new(false),
        })
    }

    /// `s3://bucket/prefix`, the name errors give this store.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The object at `key`, or `None` when there is none. An object over `max_object_bytes` is
    /// refused with `ObjectTooLarge`: before its body is read when its Content-Length says so, and
    /// otherwise as soon as the bytes received pass the limit.
    pub fn get(&self, key: &str) -> Result<Option<BucketObject>, Error> {
        let path = self.path(key)?;
        let max = self.config.max_object_bytes;
        let fetched = self.call(StoreOperation::Get, key, |store| {
            let path = path.clone();
            async move {
                let result = store.get(&path).await?;
                if result.meta.size > max {
                    return Ok(GetOutcome::TooLarge);
                }
                let etag = result.meta.e_tag.clone();
                let mut chunks = result.into_stream();
                let mut bytes = Vec::new();
                while let Some(chunk) = chunks.try_next().await? {
                    if (bytes.len() + chunk.len()) as u64 > max {
                        return Ok(GetOutcome::TooLarge);
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Ok(GetOutcome::Body(bytes, etag))
            }
        })?;
        match fetched.outcome {
            Ok(GetOutcome::TooLarge) => {
                Err(Error::ObjectTooLarge { store: self.label.clone(), key: key.to_owned(), limit: max })
            }
            Ok(GetOutcome::Body(bytes, etag)) => Ok(Some(BucketObject { bytes, etag: self.etag(key, etag)? })),
            Err(Answer::NotFound) => Ok(None),
            Err(_) => Err(self.unexpected(key)),
        }
    }

    /// Writes `bytes` at `key` unless an object is there. The server's conditions are verified
    /// first (see `probe`). A write that landed before its answer was lost is `Created`: after a
    /// retried try, an object holding exactly `bytes` is this write. `AlreadyExists` therefore
    /// means an object with other bytes is there.
    pub fn create(&self, key: &str, bytes: &[u8]) -> Result<BucketCreate, Error> {
        self.probe()?;
        self.create_unchecked(key, bytes)
    }

    /// Writes `bytes` at `key` if the object still has `etag`; `Stale` when it changed or is gone.
    /// A write that landed before its answer was lost is `Replaced`, as for `create`.
    pub fn replace(&self, key: &str, bytes: &[u8], etag: &ETag) -> Result<BucketReplace, Error> {
        self.probe()?;
        self.replace_unchecked(key, bytes, etag)
    }

    /// Every object whose key starts with the directory `prefix` (empty for all), at any depth.
    pub fn list(&self, prefix: &str) -> Result<Vec<BucketEntry>, Error> {
        let path = self.list_path(prefix)?;
        let metas = self.call(StoreOperation::List, prefix, |store| {
            let path = path.clone();
            async move { store.list(Some(&path)).try_collect::<Vec<ObjectMeta>>().await }
        })?;
        let metas = metas.outcome.map_err(|_| self.unexpected(prefix))?;
        metas.into_iter().map(|meta| self.entry(meta)).collect()
    }

    /// The objects and sub-directories directly inside the directory `prefix` (empty for the root).
    pub fn list_dir(&self, prefix: &str) -> Result<BucketListing, Error> {
        let path = self.list_path(prefix)?;
        let result = self.call(StoreOperation::List, prefix, |store| {
            let path = path.clone();
            async move { store.list_with_delimiter(Some(&path)).await }
        })?;
        let result = result.outcome.map_err(|_| self.unexpected(prefix))?;
        let objects = result.objects.into_iter().map(|meta| self.entry(meta)).collect::<Result<Vec<_>, _>>()?;
        let directories =
            result.common_prefixes.iter().map(|path| self.relative(path, prefix)).collect::<Result<Vec<_>, _>>()?;
        Ok(BucketListing { objects, directories })
    }

    /// Deletes the object at `key`; an object that is already gone is success. Only the probe
    /// cleans up with this, since the stores' own updates are never deletes.
    pub fn remove(&self, key: &str) -> Result<(), Error> {
        let path = self.path(key)?;
        let removed = self.call(StoreOperation::Remove, key, |store| {
            let path = path.clone();
            async move { store.delete(&path).await }
        })?;
        match removed.outcome {
            Ok(()) | Err(Answer::NotFound) => Ok(()),
            Err(_) => Err(self.unexpected(key)),
        }
    }

    /// Checks that the server honours `If-None-Match: *` and `If-Match`, once per client: it
    /// creates `probe/<token>`, creates it again (must be refused), replaces it against an ETag
    /// it does not have (must be refused), reads it (must be untouched), replaces it against its
    /// real ETag (must succeed) and removes it: six requests, the first time only. A refused removal
    /// (`StoreAuth`, `StoreRefused`) leaves the scratch object behind and does not fail the probe.
    /// A server that accepts a write it should refuse would let two writers both win, and one that refuses a
    /// matching `If-Match` could never update anything, so `ConditionsIgnored` is returned and
    /// nothing may be written.
    pub fn probe(&self) -> Result<(), Error> {
        let mut honoured = self.conditions_honoured.lock().unwrap_or_else(PoisonError::into_inner);
        if *honoured {
            return Ok(());
        }
        let key = format!("{PROBE_DIR}/{}", self.services.token()?);
        let outcome = self.run_probe(&key);
        // The probe's verdict matters more than whether its leftover object could be removed.
        let cleanup = self.remove(&key);
        outcome?;
        // A policy that withholds `DELETE` leaves one scratch object behind; the conditions were
        // honoured all the same, and stores never delete otherwise.
        match cleanup {
            Ok(()) | Err(Error::StoreAuth { .. } | Error::StoreRefused { .. }) => {}
            Err(e) => return Err(e),
        }
        *honoured = true;
        Ok(())
    }

    fn run_probe(&self, key: &str) -> Result<(), Error> {
        let ignored = || Error::ConditionsIgnored { store: self.label.clone() };
        let BucketCreate::Created(etag) = self.create_unchecked(key, PROBE_CREATE_BODY)? else {
            return Err(ignored());
        };
        if self.create_unchecked(key, PROBE_CREATE_AGAIN_BODY)? != BucketCreate::AlreadyExists {
            return Err(ignored());
        }
        let mismatch = ETag(PROBE_MISMATCH_ETAG.to_owned());
        if self.replace_unchecked(key, PROBE_MISMATCH_BODY, &mismatch)? != BucketReplace::Stale {
            return Err(ignored());
        }
        // The object still has the ETag it was created with: nothing replaced it.
        match self.get(key)? {
            Some(got) if got.etag == etag => {}
            _ => return Err(ignored()),
        }
        match self.replace_unchecked(key, PROBE_MATCH_BODY, &etag)? {
            BucketReplace::Replaced(_) => Ok(()),
            BucketReplace::Stale => Err(ignored()),
        }
    }

    fn create_unchecked(&self, key: &str, bytes: &[u8]) -> Result<BucketCreate, Error> {
        let path = self.path(key)?;
        let put = self.put(key, &path, bytes, PutMode::Create)?;
        match put {
            Ok(etag) => Ok(BucketCreate::Created(etag)),
            Err(Answer::Exists | Answer::Precondition) => Ok(BucketCreate::AlreadyExists),
            Err(Answer::NotFound) => Err(self.unexpected(key)),
        }
    }

    fn replace_unchecked(&self, key: &str, bytes: &[u8], etag: &ETag) -> Result<BucketReplace, Error> {
        let path = self.path(key)?;
        let mode = PutMode::Update(UpdateVersion { e_tag: Some(etag.0.clone()), version: None });
        match self.put(key, &path, bytes, mode)? {
            Ok(etag) => Ok(BucketReplace::Replaced(etag)),
            // A concurrent conditional write can be answered 409, which object_store reports as "exists".
            Err(Answer::Precondition | Answer::NotFound | Answer::Exists) => Ok(BucketReplace::Stale),
        }
    }

    fn put(&self, key: &str, path: &Path, bytes: &[u8], mode: PutMode) -> Result<Result<ETag, Answer>, Error> {
        let put = self.call(StoreOperation::Put, key, |store| {
            let path = path.clone();
            let payload = PutPayload::from(bytes.to_vec());
            let options = PutOptions { mode: mode.clone(), ..PutOptions::default() };
            async move { store.put_opts(&path, payload, options).await }
        })?;
        match put.outcome {
            Ok(result) => Ok(Ok(self.etag(key, result.e_tag)?)),
            Err(answer) if put.retried => match self.landed(key, bytes)? {
                Some(etag) => Ok(Ok(etag)),
                None => Ok(Err(answer)),
            },
            Err(answer) => Ok(Err(answer)),
        }
    }

    /// The ETag of the object at `key` when it holds exactly `bytes`: what tells a write of ours
    /// that landed (before its answer was lost, or in an earlier attempt of the same operation)
    /// from one somebody else made. Callers whose keys hold content that names its writer use it
    /// after `AlreadyExists` or `Stale`; `create` and `replace` do so themselves after a retry.
    pub fn landed(&self, key: &str, bytes: &[u8]) -> Result<Option<ETag>, Error> {
        Ok(self.get(key)?.filter(|got| got.bytes == bytes).map(|got| got.etag))
    }

    /// Sends the request `make` builds until it gets an answer, retrying what `classify` calls
    /// transient: `outcome` is `Ok(value)` for a success or `Err(answer)` for a status the caller
    /// interprets (404, 412, 409); a failure is `Err`. `key` names the object or listing prefix
    /// for errors.
    fn call<T, F, Fut>(&self, operation: StoreOperation, key: &str, make: F) -> Result<Called<T>, Error>
    where
        T: Send + 'static,
        F: Fn(Arc<AmazonS3>) -> Fut,
        Fut: Future<Output = object_store::Result<T>> + Send + 'static,
    {
        let attempts = self.config.retry_attempts;
        for attempt in 0..attempts {
            match self.send(make(Arc::clone(&self.store)))? {
                Ok(value) => return Ok(Called { outcome: Ok(value), retried: attempt > 0 }),
                Err(error) => match self.classify(&error, key) {
                    Verdict::Answer(answer) => return Ok(Called { outcome: Err(answer), retried: attempt > 0 }),
                    Verdict::Fail(error) => return Err(error),
                    Verdict::Transient => {
                        if attempt + 1 < attempts {
                            self.pause.pause(self.pause_before_retry(attempt)?);
                        }
                    }
                },
            }
        }
        Err(Error::StoreUnavailable { store: self.label.clone(), operation, attempts })
    }

    /// Runs `future` on the client runtime and waits for it on this thread. A task that is lost
    /// (the runtime shut down under it) fails the request without a retry.
    fn send<T: Send + 'static>(
        &self,
        future: impl Future<Output = object_store::Result<T>> + Send + 'static,
    ) -> Result<object_store::Result<T>, Error> {
        let lost = |reason: &str| Error::ClientRuntime {
            store: self.label.clone(),
            source: std::io::Error::other(reason.to_owned()),
        };
        let runtime = self.runtime.as_ref().ok_or_else(|| lost("the client runtime is shut down"))?;
        let (sender, receiver) = mpsc::channel();
        runtime.spawn(async move {
            // The receiver is gone only when its thread stopped waiting, so nobody wants the result.
            let _ = sender.send(future.await);
        });
        receiver.recv().map_err(|_| lost("the request task was lost"))
    }

    /// The pause after failed try `attempt` (from 0): `retry_base * 2^attempt` capped at
    /// `retry_cap`, then drawn uniformly from half of it to all of it.
    fn pause_before_retry(&self, attempt: u32) -> Result<Duration, Error> {
        let factor = 2u32.checked_pow(attempt).unwrap_or(u32::MAX);
        let ceiling = self.config.retry_base.saturating_mul(factor).min(self.config.retry_cap);
        let nanos = u64::try_from(ceiling.as_nanos()).unwrap_or(u64::MAX);
        let floor = nanos / 2;
        let spread = nanos - floor;
        Ok(Duration::from_nanos(floor + self.services.random_u64()? % (spread + 1)))
    }

    fn classify(&self, error: &object_store::Error, key: &str) -> Verdict {
        use object_store::Error as E;
        let auth = |status| Verdict::Fail(Error::StoreAuth { store: self.label.clone(), status });
        let unreadable =
            |reason| Verdict::Fail(Error::CorruptStore { store: self.label.clone(), key: key.to_owned(), reason });
        match error {
            E::NotFound { .. } => Verdict::Answer(Answer::NotFound),
            E::Precondition { .. } => Verdict::Answer(Answer::Precondition),
            E::AlreadyExists { .. } => Verdict::Answer(Answer::Exists),
            E::PermissionDenied { .. } => auth(403),
            E::Unauthenticated { .. } => auth(401),
            E::NotModified { .. } => Verdict::Fail(Error::StoreRefused { store: self.label.clone(), status: 304 }),
            // Only a write the server cannot honour gets here: the client's conditional puts are
            // ETag-match puts, so this means the server lacks the conditions.
            E::NotSupported { .. } | E::NotImplemented { .. } => {
                Verdict::Fail(Error::ConditionsIgnored { store: self.label.clone() })
            }
            E::InvalidPath { .. } => unreadable("the server listed a key this client cannot read"),
            E::Generic { source, .. } => match transport_kind(source.as_ref()) {
                Some(
                    HttpErrorKind::Connect
                    | HttpErrorKind::Request
                    | HttpErrorKind::Timeout
                    | HttpErrorKind::Interrupted,
                ) => Verdict::Transient,
                Some(_) => unreadable(UNREADABLE_ANSWER),
                None => match status_of(source.as_ref()) {
                    Some(401) => auth(401),
                    Some(403) => auth(403),
                    Some(status) if status < 500 => {
                        Verdict::Fail(Error::StoreRefused { store: self.label.clone(), status })
                    }
                    Some(_) => Verdict::Transient,
                    None => unreadable(UNREADABLE_ANSWER),
                },
            },
            _ => unreadable(UNREADABLE_ANSWER),
        }
    }

    fn path(&self, key: &str) -> Result<Path, Error> {
        let full = if self.prefix.is_empty() { key.to_owned() } else { format!("{}/{key}", self.prefix) };
        let invalid = || Error::InvalidPath { path: key.to_owned(), reason: "is not a valid object key" };
        if key.is_empty() {
            return Err(invalid());
        }
        Path::parse(full).map_err(|_| invalid())
    }

    fn list_path(&self, prefix: &str) -> Result<Path, Error> {
        if prefix.is_empty() {
            return Path::parse(&self.prefix)
                .map_err(|_| Error::InvalidPath { path: self.prefix.clone(), reason: "is not a valid prefix" });
        }
        self.path(prefix.trim_end_matches('/'))
    }

    /// `path` relative to this client's prefix, without the trailing `/` a directory has.
    fn relative(&self, path: &Path, listed: &str) -> Result<String, Error> {
        let full = path.as_ref();
        let relative = if self.prefix.is_empty() {
            Some(full)
        } else {
            full.strip_prefix(&self.prefix).and_then(|rest| rest.strip_prefix('/'))
        };
        relative.map(str::to_owned).ok_or_else(|| Error::CorruptStore {
            store: self.label.clone(),
            key: listed.to_owned(),
            reason: "the server listed a key outside the prefix",
        })
    }

    fn entry(&self, meta: ObjectMeta) -> Result<BucketEntry, Error> {
        let key = self.relative(&meta.location, "")?;
        let etag = self.etag(&key, meta.e_tag)?;
        Ok(BucketEntry { key, etag, size: meta.size })
    }

    fn etag(&self, key: &str, etag: Option<String>) -> Result<ETag, Error> {
        etag.filter(|etag| !etag.is_empty()).map(ETag).ok_or_else(|| Error::CorruptStore {
            store: self.label.clone(),
            key: key.to_owned(),
            reason: "the server returned no ETag",
        })
    }

    /// An answer that cannot happen for this request: the server is not speaking S3.
    fn unexpected(&self, key: &str) -> Error {
        Error::CorruptStore {
            store: self.label.clone(),
            key: key.to_owned(),
            reason: "the server answered with a status this request cannot get",
        }
    }
}

impl Drop for Bucket {
    /// Dropping a runtime from inside an async context panics, so it is shut down in the background.
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// The kind of transport failure in the chain behind an object_store failure, or `None` when the
/// chain holds no `HttpError`, which is the case for an answer with a status.
fn transport_kind(source: &(dyn StdError + 'static)) -> Option<HttpErrorKind> {
    let mut link: Option<&(dyn StdError + 'static)> = Some(source);
    while let Some(error) = link {
        if let Some(http) = error.downcast_ref::<HttpError>() {
            return Some(http.kind());
        }
        link = error.source();
    }
    None
}

/// The HTTP status object_store prints for a failed request, or `None` when its text does not say.
fn status_of(source: &(dyn StdError + 'static)) -> Option<u16> {
    let text = source.to_string();
    let rest = &text[text.find(STATUS_MARKER)? + STATUS_MARKER.len()..];
    rest.get(..3)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_status_of_reads_the_status_object_store_prints() {
        #[derive(Debug)]
        struct Text(&'static str);
        impl fmt::Display for Text {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.0)
            }
        }
        impl StdError for Text {}
        let table = [
            (
                "Error performing GET REDACTED in 1ms - Server returned non-2xx status code: 503 Service Unavailable: ",
                Some(503),
            ),
            ("Server returned non-2xx status code: 403 Forbidden: <Error/>", Some(403)),
            ("Server returned error response: <Error/>", None),
            ("something else", None),
            ("Server returned non-2xx status code: ", None),
        ];
        for (text, want) in table {
            assert_eq!(status_of(&Text(text)), want, "{text}");
        }
    }
}
