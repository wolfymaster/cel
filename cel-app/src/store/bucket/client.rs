//! A synchronous client for one prefix of an S3-compatible bucket.
//!
//! `Bucket` owns a small tokio runtime and hands each request to it over a channel, so it works
//! from plain threads and from inside another runtime (`block_on` would panic there). The writes
//! are conditional puts; `probe` checks once that the server honours the conditions.
//!
//! object_store's own retry is switched off. This client retries a failed request itself, and only
//! when the failure says nothing about the stored data: a 5xx answer, a timeout or a connection
//! failure. Every other answer is final. object_store's error text can carry URLs and response
//! bodies, so it is read for a status and dropped, never forwarded.

use std::error::Error as StdError;
use std::fmt;
use std::future::Future;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::TryStreamExt;
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::client::{ClientOptions, HttpError};
use object_store::path::Path;
use object_store::{
    ObjectMeta, ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload, RetryConfig, UpdateVersion,
};
use tokio::runtime::{Builder, Runtime};

use super::credentials::{Credentials, EnvLookup};
use super::spec::{Endpoint, S3Location, validate_region};
use crate::config::ObjectStoreConfig;
use crate::error::Error;
use crate::store::{BackendId, Services};

const DEFAULT_REGION: &str = "us-east-1";
const ENV_ENDPOINT: &str = "AWS_ENDPOINT_URL";
const ENV_REGION: &str = "AWS_REGION";
const ENV_DEFAULT_REGION: &str = "AWS_DEFAULT_REGION";
/// Where `probe` writes; under the prefix like every other key.
const PROBE_DIR: &str = "probe";
/// An ETag no object has, so a conditional write against it must be refused.
const PROBE_MISMATCH_ETAG: &str = "\"cel-probe-mismatch\"";
/// object_store's `Display` of a failed request carries this before the status.
const STATUS_MARKER: &str = "non-2xx status code: ";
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
    /// Builds the client for `location`. The environment arrives through `env`: the credentials,
    /// and the endpoint and region the spec leaves out. Nothing is requested yet; a missing
    /// credential, an invalid endpoint or region fails here.
    pub fn open(
        location: &S3Location,
        config: &ObjectStoreConfig,
        services: Services,
        env: EnvLookup<'_>,
        pause: Arc<dyn Pause>,
    ) -> Result<Self, Error> {
        config.validate()?;
        let label = location.label();
        let invalid = |reason: &'static str| Error::InvalidStoreSpec {
            input: format!("{}:{label}", BackendId::OBJECT_STORE),
            reason,
        };
        let var = |name: &str| env(name).and_then(|value| value.into_string().ok()).filter(|value| !value.is_empty());
        let endpoint = match (location.endpoint(), var(ENV_ENDPOINT)) {
            (Some(endpoint), _) => Some(endpoint.clone()),
            (None, Some(text)) => Some(Endpoint::parse(&text, location.allow_http()).map_err(invalid)?),
            (None, None) => None,
        };
        let region = match location
            .region()
            .map(str::to_owned)
            .or_else(|| var(ENV_REGION))
            .or_else(|| var(ENV_DEFAULT_REGION))
        {
            Some(region) => validate_region(&region).map_err(invalid)?,
            None => DEFAULT_REGION.to_owned(),
        };
        let credentials = Credentials::resolve(location.credentials(), &label, env)?;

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
            .map_err(|_| Error::StoreUnavailable { store: label.clone(), operation: "start the client runtime" })?;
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
    /// refused with `ModelTooLarge` before its body is read.
    pub fn get(&self, key: &str) -> Result<Option<BucketObject>, Error> {
        let path = self.path(key)?;
        let max = self.config.max_object_bytes;
        let fetched = self.call("get", |store| {
            let path = path.clone();
            async move {
                let result = store.get(&path).await?;
                if result.meta.size > max {
                    return Ok(GetOutcome::TooLarge);
                }
                let etag = result.meta.e_tag.clone();
                let bytes = result.bytes().await?;
                if bytes.len() as u64 > max {
                    return Ok(GetOutcome::TooLarge);
                }
                Ok(GetOutcome::Body(bytes.to_vec(), etag))
            }
        })?;
        match fetched {
            Ok(GetOutcome::TooLarge) => Err(Error::ModelTooLarge { what: "bytes in one object", limit: max }),
            Ok(GetOutcome::Body(bytes, etag)) => Ok(Some(BucketObject { bytes, etag: self.etag(key, etag)? })),
            Err(Answer::NotFound) => Ok(None),
            Err(_) => Err(self.unexpected(key)),
        }
    }

    /// Writes `bytes` at `key` unless an object is there. The server's conditions are verified
    /// first (see `probe`). After a retried failure `AlreadyExists` may be this very write having
    /// landed before its answer was lost, so a caller that must know reads the object back.
    pub fn create(&self, key: &str, bytes: &[u8]) -> Result<BucketCreate, Error> {
        self.probe()?;
        self.create_unchecked(key, bytes)
    }

    /// Writes `bytes` at `key` if the object still has `etag`; `Stale` when it changed or is gone.
    pub fn replace(&self, key: &str, bytes: &[u8], etag: &ETag) -> Result<BucketReplace, Error> {
        self.probe()?;
        self.replace_unchecked(key, bytes, etag)
    }

    /// Every object whose key starts with the directory `prefix` (empty for all), at any depth.
    pub fn list(&self, prefix: &str) -> Result<Vec<BucketEntry>, Error> {
        let path = self.list_path(prefix)?;
        let metas = self.call("list", |store| {
            let path = path.clone();
            async move { store.list(Some(&path)).try_collect::<Vec<ObjectMeta>>().await }
        })?;
        let metas = metas.map_err(|_| self.unexpected(prefix))?;
        metas.into_iter().map(|meta| self.entry(meta)).collect()
    }

    /// The objects and sub-directories directly inside the directory `prefix` (empty for the root).
    pub fn list_dir(&self, prefix: &str) -> Result<BucketListing, Error> {
        let path = self.list_path(prefix)?;
        let result = self.call("list", |store| {
            let path = path.clone();
            async move { store.list_with_delimiter(Some(&path)).await }
        })?;
        let result = result.map_err(|_| self.unexpected(prefix))?;
        let objects = result.objects.into_iter().map(|meta| self.entry(meta)).collect::<Result<Vec<_>, _>>()?;
        let directories =
            result.common_prefixes.iter().map(|path| self.relative(path, prefix)).collect::<Result<Vec<_>, _>>()?;
        Ok(BucketListing { objects, directories })
    }

    /// Deletes the object at `key`; an object that is already gone is success. Only the probe
    /// cleans up with this, since the stores' own updates are never deletes.
    pub fn remove(&self, key: &str) -> Result<(), Error> {
        let path = self.path(key)?;
        let removed = self.call("remove", |store| {
            let path = path.clone();
            async move { store.delete(&path).await }
        })?;
        match removed {
            Ok(()) | Err(Answer::NotFound) => Ok(()),
            Err(_) => Err(self.unexpected(key)),
        }
    }

    /// Checks that the server honours `If-None-Match: *` and `If-Match`, once per client: it
    /// creates `probe/<token>`, creates it again (must be refused), replaces it against an ETag
    /// it does not have (must be refused) and removes it: five requests, the first time only. A
    /// server that accepts a write it should refuse would let two writers both win, so
    /// `ConditionsIgnored` is returned and nothing may be written.
    pub fn probe(&self) -> Result<(), Error> {
        let mut honoured = self.conditions_honoured.lock().unwrap_or_else(PoisonError::into_inner);
        if *honoured {
            return Ok(());
        }
        let key = format!("{PROBE_DIR}/{}", self.services.token());
        let outcome = self.run_probe(&key);
        // The probe's verdict matters more than whether its leftover object could be removed.
        let cleanup = self.remove(&key);
        outcome?;
        cleanup?;
        *honoured = true;
        Ok(())
    }

    fn run_probe(&self, key: &str) -> Result<(), Error> {
        let ignored = || Error::ConditionsIgnored { store: self.label.clone() };
        let BucketCreate::Created(etag) = self.create_unchecked(key, b"probe")? else {
            return Err(ignored());
        };
        if self.create_unchecked(key, b"probe")? != BucketCreate::AlreadyExists {
            return Err(ignored());
        }
        let mismatch = ETag(PROBE_MISMATCH_ETAG.to_owned());
        if self.replace_unchecked(key, b"probe", &mismatch)? != BucketReplace::Stale {
            return Err(ignored());
        }
        // The object still has the ETag it was created with: nothing replaced it.
        match self.get(key)? {
            Some(got) if got.etag == etag => Ok(()),
            _ => Err(ignored()),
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
        let put = self.call("put", |store| {
            let path = path.clone();
            let payload = PutPayload::from(bytes.to_vec());
            let options = PutOptions { mode: mode.clone(), ..PutOptions::default() };
            async move { store.put_opts(&path, payload, options).await }
        })?;
        match put {
            Ok(result) => Ok(Ok(self.etag(key, result.e_tag)?)),
            Err(answer) => Ok(Err(answer)),
        }
    }

    /// Sends the request `make` builds until it gets an answer, retrying what `classify` calls
    /// transient: `Ok(Ok(value))` is a success, `Ok(Err(answer))` a status the caller interprets
    /// (404, 412, 409), and `Err` a failure.
    fn call<T, F, Fut>(&self, operation: &'static str, make: F) -> Result<Result<T, Answer>, Error>
    where
        T: Send + 'static,
        F: Fn(Arc<AmazonS3>) -> Fut,
        Fut: Future<Output = object_store::Result<T>> + Send + 'static,
    {
        for attempt in 0..self.config.retry_attempts {
            match self.send(make(Arc::clone(&self.store)), operation)? {
                Ok(value) => return Ok(Ok(value)),
                Err(error) => match self.classify(&error) {
                    Verdict::Answer(answer) => return Ok(Err(answer)),
                    Verdict::Fail(error) => return Err(error),
                    Verdict::Transient => {
                        if attempt + 1 < self.config.retry_attempts {
                            self.pause.pause(self.pause_before_retry(attempt));
                        }
                    }
                },
            }
        }
        Err(Error::StoreUnavailable { store: self.label.clone(), operation })
    }

    /// Runs `future` on the client runtime and waits for it on this thread.
    fn send<T: Send + 'static>(
        &self,
        future: impl Future<Output = object_store::Result<T>> + Send + 'static,
        operation: &'static str,
    ) -> Result<object_store::Result<T>, Error> {
        let runtime =
            self.runtime.as_ref().ok_or_else(|| Error::StoreUnavailable { store: self.label.clone(), operation })?;
        let (sender, receiver) = mpsc::channel();
        runtime.spawn(async move {
            // The receiver is gone only when its thread stopped waiting, so nobody wants the result.
            let _ = sender.send(future.await);
        });
        Ok(receiver.recv().unwrap_or_else(|_| {
            Err(object_store::Error::Generic { store: "cel", source: "the request task was lost".into() })
        }))
    }

    /// The pause after failed try `attempt` (from 0): `retry_base * 2^attempt` capped at
    /// `retry_cap`, then drawn uniformly from half of it to all of it.
    fn pause_before_retry(&self, attempt: u32) -> Duration {
        let factor = 2u32.checked_pow(attempt).unwrap_or(u32::MAX);
        let ceiling = self.config.retry_base.saturating_mul(factor).min(self.config.retry_cap);
        let nanos = u64::try_from(ceiling.as_nanos()).unwrap_or(u64::MAX);
        let floor = nanos / 2;
        let spread = nanos - floor;
        Duration::from_nanos(floor + self.services.random_u64() % (spread + 1))
    }

    fn classify(&self, error: &object_store::Error) -> Verdict {
        use object_store::Error as E;
        let auth = |status| Verdict::Fail(Error::StoreAuth { store: self.label.clone(), status });
        match error {
            E::NotFound { .. } => Verdict::Answer(Answer::NotFound),
            E::Precondition { .. } => Verdict::Answer(Answer::Precondition),
            E::AlreadyExists { .. } => Verdict::Answer(Answer::Exists),
            E::PermissionDenied { .. } => auth(403),
            E::Unauthenticated { .. } => auth(401),
            E::NotModified { .. } => Verdict::Fail(Error::StoreRefused { store: self.label.clone(), status: 304 }),
            E::NotSupported { .. } | E::NotImplemented { .. } => {
                Verdict::Fail(Error::ConditionsIgnored { store: self.label.clone() })
            }
            E::InvalidPath { .. } => Verdict::Fail(Error::CorruptStore {
                store: self.label.clone(),
                key: String::new(),
                reason: "the server listed a key this client cannot read",
            }),
            E::Generic { source, .. } => match status_of(source.as_ref()) {
                Some(401) => auth(401),
                Some(403) => auth(403),
                Some(status) if status < 500 => {
                    Verdict::Fail(Error::StoreRefused { store: self.label.clone(), status })
                }
                _ => Verdict::Transient,
            },
            _ => Verdict::Transient,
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

/// The HTTP status behind an object_store failure, or `None` when there was no answer (a
/// timeout, a refused connection) or object_store's text does not say. A transport failure
/// carries no status on purpose: it is retried like a 5xx.
fn status_of(source: &(dyn StdError + 'static)) -> Option<u16> {
    let mut link: Option<&(dyn StdError + 'static)> = Some(source);
    while let Some(error) = link {
        if error.downcast_ref::<HttpError>().is_some() {
            return None;
        }
        link = error.source();
    }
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
