//! The object-store client against a real HTTP server on a local port: what it sends, how it maps
//! each answer, and that no secret reaches an error.

mod common;

use std::ffi::OsString;
use std::net::TcpListener;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cel_app::{Bucket, BucketCreate, BucketReplace, Error, ObjectStoreConfig, Pause, S3Location, Services};
use common::s3_server::S3Server;

const BUCKET: &str = "wire-bucket";
const KEY_ID: &str = "AKIDDISTINCTIVEKEYID";
const SECRET: &str = "distinctive/secret+access.key.value";
const TOKEN: &str = "distinctive-session-token-value";

/// Records every pause instead of sleeping.
#[derive(Debug, Default)]
struct Pauses(Mutex<Vec<Duration>>);

impl Pauses {
    fn taken(&self) -> Vec<Duration> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

impl Pause for Pauses {
    fn pause(&self, duration: Duration) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).push(duration);
    }
}

fn secret_env(name: &str) -> Option<OsString> {
    match name {
        "AWS_ACCESS_KEY_ID" => Some(KEY_ID.into()),
        "AWS_SECRET_ACCESS_KEY" => Some(SECRET.into()),
        "AWS_SESSION_TOKEN" => Some(TOKEN.into()),
        _ => None,
    }
}

fn quick_config() -> ObjectStoreConfig {
    ObjectStoreConfig {
        request_timeout: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(2),
        retry_attempts: 3,
        retry_base: Duration::from_millis(100),
        retry_cap: Duration::from_millis(400),
        ..ObjectStoreConfig::default()
    }
}

fn location_for(endpoint: &str) -> S3Location {
    format!("s3://{BUCKET}/models?endpoint={endpoint}&allow_http=true&path_style=true&region=us-east-1")
        .parse()
        .expect("test location parses")
}

fn open_with(
    endpoint: &str,
    config: ObjectStoreConfig,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<(Bucket, Arc<Pauses>), Error> {
    let pauses = Arc::new(Pauses::default());
    let bucket = Bucket::open(&location_for(endpoint), &config, Services::system()?, env, pauses.clone())?;
    Ok((bucket, pauses))
}

struct Rig {
    server: S3Server,
    bucket: Bucket,
    pauses: Arc<Pauses>,
}

fn rig_with(config: ObjectStoreConfig) -> Rig {
    let server = S3Server::start(BUCKET).expect("server starts");
    let (bucket, pauses) = open_with(&server.endpoint(), config, &secret_env).expect("bucket opens");
    Rig { server, bucket, pauses }
}

fn rig() -> Rig {
    rig_with(quick_config())
}

fn created(outcome: BucketCreate) -> cel_app::ETag {
    match outcome {
        BucketCreate::Created(etag) => etag,
        BucketCreate::AlreadyExists => panic!("the object already existed"),
    }
}

#[test]
fn test_wire_create_writes_once_and_get_reads_it_back() {
    let rig = rig();
    let etag = created(rig.bucket.create("state/main.json", b"one").unwrap());
    assert_eq!(rig.bucket.create("state/main.json", b"two").unwrap(), BucketCreate::AlreadyExists);
    let got = rig.bucket.get("state/main.json").unwrap().expect("the object exists");
    assert_eq!((got.bytes.as_slice(), &got.etag), (b"one".as_slice(), &etag));
    assert_eq!(rig.server.object("models/state/main.json").as_deref(), Some(b"one".as_slice()));
    assert_eq!(rig.server.etag("models/state/main.json").as_deref(), Some(etag.as_str()));
}

#[test]
fn test_wire_get_of_a_missing_key_is_none() {
    let rig = rig();
    assert_eq!(rig.bucket.get("state/none.json").unwrap(), None);
}

#[test]
fn test_wire_replace_with_the_current_etag_wins_and_a_stale_one_loses() {
    let rig = rig();
    let first = created(rig.bucket.create("k", b"one").unwrap());
    let BucketReplace::Replaced(second) = rig.bucket.replace("k", b"two", &first).unwrap() else {
        panic!("a replace against the current ETag must win");
    };
    assert_ne!(first, second);
    assert_eq!(rig.bucket.replace("k", b"three", &first).unwrap(), BucketReplace::Stale);
    assert_eq!(rig.server.object("models/k").as_deref(), Some(b"two".as_slice()));
}

#[test]
fn test_wire_replace_of_a_missing_key_is_stale_whatever_status_the_server_uses() {
    for status in [412, 404] {
        let rig = rig();
        rig.server.missing_if_match_status(status);
        let etag = created(rig.bucket.create("seed", b"x").unwrap());
        let outcome = rig.bucket.replace("absent", b"y", &etag).unwrap();
        assert_eq!(outcome, BucketReplace::Stale, "status {status}");
        assert_eq!(rig.server.object("models/absent"), None);
    }
}

#[test]
fn test_wire_list_pages_through_every_object_under_the_prefix() {
    let rig = rig();
    rig.server.page_size(2);
    for key in ["models/a/1", "models/a/2", "models/b/3", "models/c", "models/d/4/5"] {
        rig.server.put_object(key, b"x");
    }
    rig.server.put_object("other/outside", b"x");
    let keys =
        |prefix: &str| -> Vec<String> { rig.bucket.list(prefix).unwrap().into_iter().map(|entry| entry.key).collect() };
    assert_eq!(keys(""), ["a/1", "a/2", "b/3", "c", "d/4/5"]);
    assert_eq!(keys("a"), ["a/1", "a/2"]);
    assert!(rig.server.requests().iter().filter(|line| line.starts_with("GET /wire-bucket")).count() >= 4);
}

#[test]
fn test_wire_list_dir_returns_objects_and_directories_across_pages() {
    let rig = rig();
    rig.server.page_size(2);
    for key in ["models/a/1", "models/a/2", "models/b/3", "models/c", "models/e"] {
        rig.server.put_object(key, b"xyz");
    }
    let root = rig.bucket.list_dir("").unwrap();
    let object_keys: Vec<_> = root.objects.iter().map(|entry| entry.key.as_str()).collect();
    assert_eq!((object_keys, root.directories), (vec!["c", "e"], vec!["a".to_owned(), "b".to_owned()]));
    assert!(root.objects.iter().all(|entry| entry.size == 3));
    let inner = rig.bucket.list_dir("a").unwrap();
    assert_eq!(inner.objects.iter().map(|entry| entry.key.as_str()).collect::<Vec<_>>(), ["a/1", "a/2"]);
    assert!(inner.directories.is_empty());
}

#[test]
fn test_wire_refused_credentials_are_an_auth_error_and_not_retried() {
    for status in [403, 401] {
        let rig = rig();
        rig.server.fail_prefix("models/", status);
        let error = rig.bucket.get("k").unwrap_err();
        assert!(matches!(error, Error::StoreAuth { status: got, .. } if got == status), "{error}");
        assert_eq!(rig.server.request_count(), 1, "{status} must not be retried");
        assert!(rig.pauses.taken().is_empty());
    }
}

#[test]
fn test_wire_other_client_errors_are_refused_and_not_retried() {
    let rig = rig();
    rig.server.fail_prefix("models/", 400);
    let error = rig.bucket.get("k").unwrap_err();
    assert!(matches!(error, Error::StoreRefused { status: 400, .. }), "{error}");
    assert_eq!(rig.server.request_count(), 1);
}

#[test]
fn test_wire_a_server_error_is_retried_until_it_succeeds() {
    let rig = rig();
    rig.server.put_object("models/k", b"v");
    rig.server.fail_next(500, 2);
    let got = rig.bucket.get("k").unwrap().expect("the third try succeeds");
    assert_eq!(got.bytes, b"v");
    assert_eq!(rig.server.request_count(), 3);
    assert_eq!(rig.pauses.taken().len(), 2);
}

#[test]
fn test_wire_a_persistent_server_error_gives_up_after_the_configured_attempts() {
    let config = ObjectStoreConfig { retry_attempts: 8, ..quick_config() };
    let rig = rig_with(config);
    rig.server.fail_prefix("models/", 503);
    let error = rig.bucket.get("k").unwrap_err();
    assert!(matches!(error, Error::StoreUnavailable { operation: "get", .. }), "{error}");
    assert_eq!(rig.server.request_count(), 8);
    let pauses = rig.pauses.taken();
    let ceilings = [100u64, 200, 400, 400, 400, 400, 400];
    assert_eq!(pauses.len(), ceilings.len());
    for (pause, ceiling) in pauses.iter().zip(ceilings) {
        let ceiling = Duration::from_millis(ceiling);
        assert!(*pause >= ceiling / 2 && *pause <= ceiling, "{pause:?} outside [{:?}, {ceiling:?}]", ceiling / 2);
    }
    assert!(pauses.windows(2).any(|pair| pair[0] != pair[1]), "pauses must be jittered: {pauses:?}");
}

#[test]
fn test_wire_a_slow_server_times_out_as_unavailable() {
    let config = ObjectStoreConfig { request_timeout: Duration::from_millis(150), retry_attempts: 2, ..quick_config() };
    let rig = rig_with(config);
    rig.server.delay_responses(Duration::from_secs(3));
    let error = rig.bucket.get("k").unwrap_err();
    assert!(matches!(error, Error::StoreUnavailable { operation: "get", .. }), "{error}");
    assert_eq!(rig.server.request_count(), 2);
    assert_eq!(rig.pauses.taken().len(), 1);
}

#[test]
fn test_wire_an_unreachable_endpoint_is_unavailable() {
    let closed = TcpListener::bind("127.0.0.1:0").expect("port").local_addr().expect("address");
    let (bucket, pauses) = open_with(&format!("http://{closed}"), quick_config(), &secret_env).unwrap();
    let error = bucket.get("k").unwrap_err();
    assert!(matches!(error, Error::StoreUnavailable { operation: "get", .. }), "{error}");
    assert_eq!(pauses.taken().len(), 2);
}

#[test]
fn test_wire_a_server_that_ignores_conditions_is_detected_before_any_write() {
    let rig = rig();
    rig.server.ignore_conditions(true);
    let error = rig.bucket.create("state/main.json", b"x").unwrap_err();
    assert!(matches!(error, Error::ConditionsIgnored { .. }), "{error}");
    assert!(matches!(rig.bucket.probe(), Err(Error::ConditionsIgnored { .. })));
    assert!(rig.server.keys().is_empty(), "the probe removes what it wrote: {:?}", rig.server.keys());
}

#[test]
fn test_wire_the_probe_runs_once_and_leaves_nothing_behind() {
    let rig = rig();
    created(rig.bucket.create("a", b"1").unwrap());
    assert_eq!(rig.server.request_count(), 6, "five probe requests and the write: {:?}", rig.server.requests());
    created(rig.bucket.create("b", b"2").unwrap());
    assert_eq!(rig.server.request_count(), 7);
    assert_eq!(rig.server.keys(), ["models/a", "models/b"]);
}

#[test]
fn test_wire_a_missing_credential_is_a_startup_error_naming_the_variables() {
    let server = S3Server::start(BUCKET).unwrap();
    let nothing = |_: &str| None;
    let only_key_id = |name: &str| (name == "AWS_ACCESS_KEY_ID").then(|| OsString::from(KEY_ID));
    for env in [&nothing as &dyn Fn(&str) -> Option<OsString>, &only_key_id] {
        let error = open_with(&server.endpoint(), quick_config(), env).expect_err("must not open");
        assert!(matches!(error, Error::MissingCredentials { .. }), "{error}");
        let text = error.to_string();
        assert!(text.contains("AWS_ACCESS_KEY_ID") && text.contains("AWS_SECRET_ACCESS_KEY"), "{text}");
        assert!(!text.contains(KEY_ID), "{text}");
    }
    assert_eq!(server.request_count(), 0);
}

#[test]
fn test_wire_an_object_over_the_limit_is_refused_before_it_is_read() {
    let rig = rig_with(ObjectStoreConfig { max_object_bytes: 4, ..quick_config() });
    rig.server.put_object("models/big", b"0123456789");
    let error = rig.bucket.get("big").unwrap_err();
    assert!(matches!(error, Error::ModelTooLarge { limit: 4, .. }), "{error}");
}

#[test]
fn test_wire_the_environment_supplies_the_endpoint_the_spec_leaves_out() {
    let server = S3Server::start(BUCKET).unwrap();
    server.put_object("models/k", b"v");
    let endpoint = server.endpoint();
    let env =
        move |name: &str| (name == "AWS_ENDPOINT_URL").then(|| OsString::from(&endpoint)).or_else(|| secret_env(name));
    let location: S3Location = format!("s3://{BUCKET}/models?allow_http=true&path_style=true").parse().unwrap();
    let bucket =
        Bucket::open(&location, &quick_config(), Services::system().unwrap(), &env, Arc::new(Pauses::default()))
            .unwrap();
    assert!(bucket.get("k").unwrap().is_some());

    let strict: S3Location = format!("s3://{BUCKET}/models?path_style=true").parse().unwrap();
    let error = Bucket::open(&strict, &quick_config(), Services::system().unwrap(), &env, Arc::new(Pauses::default()))
        .expect_err("an http endpoint needs allow_http");
    assert!(matches!(error, Error::InvalidStoreSpec { .. }), "{error}");
}

#[test]
fn test_wire_the_client_works_and_drops_inside_another_runtime() {
    let rig = rig();
    rig.server.put_object("models/k", b"v");
    let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
    runtime.block_on(async move {
        assert!(rig.bucket.get("k").unwrap().is_some());
        drop(rig.bucket);
    });
}

#[test]
fn test_wire_no_failure_shows_a_secret_a_header_or_the_url() {
    let mut failures: Vec<Error> = Vec::new();
    let mut run = |setup: &dyn Fn(&S3Server), config: ObjectStoreConfig, act: &dyn Fn(&Bucket) -> Option<Error>| {
        let rig = rig_with(config);
        setup(&rig.server);
        failures.extend(act(&rig.bucket));
    };
    let get = |bucket: &Bucket| bucket.get("k").err();
    run(&|s| s.fail_prefix("models/", 403), quick_config(), &get);
    run(&|s| s.fail_prefix("models/", 401), quick_config(), &get);
    run(&|s| s.fail_prefix("models/", 400), quick_config(), &get);
    run(&|s| s.fail_prefix("models/", 500), quick_config(), &get);
    run(&|s| s.fail_prefix("models/", 500), quick_config(), &|b| b.create("k", b"x").err());
    run(&|s| s.fail_prefix("models/", 403), quick_config(), &|b| b.list("").err());
    run(&|s| s.fail_prefix("models/", 500), quick_config(), &|b| b.list_dir("").err());
    run(&|s| s.ignore_conditions(true), quick_config(), &|b| b.create("k", b"x").err());
    run(
        &|s| {
            s.put_object("models/k", b"0123456789");
        },
        ObjectStoreConfig { max_object_bytes: 2, ..quick_config() },
        &get,
    );
    run(
        &|s| s.delay_responses(Duration::from_secs(2)),
        ObjectStoreConfig { request_timeout: Duration::from_millis(100), retry_attempts: 1, ..quick_config() },
        &get,
    );
    let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let (bucket, _) = open_with(&format!("http://{closed}"), quick_config(), &secret_env).unwrap();
    failures.extend(bucket.get("k").err());
    failures.extend(
        open_with("http://127.0.0.1:1", quick_config(), &|name| {
            (name == "AWS_SECRET_ACCESS_KEY").then(|| SECRET.into())
        })
        .err(),
    );
    failures.extend(bucket.get("../escape").err());

    assert!(failures.len() >= 12, "every path must fail: {failures:?}");
    for error in &failures {
        for text in [error.to_string(), format!("{error:?}")] {
            for forbidden in [KEY_ID, SECRET, TOKEN, "Authorization", "AWS4-HMAC", "127.0.0.1", "Signature", "<Error>"]
            {
                assert!(!text.contains(forbidden), "{forbidden:?} leaked into {text}");
            }
        }
    }
    assert!(!format!("{bucket:?}").contains(KEY_ID));
}
