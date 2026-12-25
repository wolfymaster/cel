//! What is specific to the object-store backend, against the in-process S3 server: the bucket's
//! layout, how a push survives failures, what a fetch refuses, locks as objects and that no secret
//! reaches an error. What every model store and every remote does is in `store_conformance.rs` and
//! `sync_remotes.rs`.

mod common;

use std::time::Duration;

use cel_app::{
    BranchName, CelFiles, Error, Expected, LockId, LockOperation, LockRequest, ModelAt, Revision, Services, StateMeta,
    StoreConfig, StoreRegistry, StoredModel, WorkingState, WriteRequest,
};
use common::remote_rig::{NoPause, Peer, bucket_peer, bucket_spec, fake_credentials};
use common::s3_server::S3Server;
use common::store_support::{branch, model_files, scratch_git};
use sha2::{Digest as _, Sha256};

const BUCKET: &str = "object-tests";
const LINEAGE: &str = "0123456789abcdef0123456789abcdef";
const OTHER_LINEAGE: &str = "fedcba9876543210fedcba9876543210";
const SECRETS: [&str; 2] = ["AKIATESTKEYID", "test-secret-access-key"];

fn server() -> S3Server {
    S3Server::start(BUCKET).expect("s3 server")
}

/// A server whose ETags are hashes of the bytes, as real S3 and R2 give them.
fn content_etag_server() -> S3Server {
    let server = server();
    server.content_etags();
    server
}

fn meta(lineage: &str, serial: u64) -> StateMeta {
    StateMeta {
        lineage: lineage.parse().expect("lineage"),
        serial: cel_app::Serial::new(serial).expect("serial"),
        describes: Vec::new(),
    }
}

fn main_branch() -> BranchName {
    branch("main")
}

/// Stores a model with the guide `guide` as the local model of `main` and reads it back.
fn save(peer: &Peer, guide: &str, state: &StateMeta) -> StoredModel {
    save_on(peer, &main_branch(), guide, state)
}

fn save_on(peer: &Peer, on: &BranchName, guide: &str, state: &StateMeta) -> StoredModel {
    let current = peer.store.read(&ModelAt::Working { branch: on }).expect("read");
    let expected = current.map_or(Expected::Absent, |model| Expected::At(model.revision));
    let files: CelFiles = model_files(guide);
    peer.store
        .write(&WriteRequest {
            branch: on,
            files: &files,
            meta: Some(state),
            expected: &expected,
            merged_from: None,
            when_ms: 1,
        })
        .expect("write");
    peer.store.read(&ModelAt::Working { branch: on }).expect("read").expect("stored")
}

/// The directory a bucket peer keeps its cache of the bucket in.
fn cache_dir(peer: &Peer) -> std::path::PathBuf {
    peer.keep[1].path().join("copy").join("fetched")
}

fn digest_of(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn remote(peer: &Peer) -> &dyn cel_app::RemoteState {
    peer.store.remote().expect("a remote")
}

fn pointer_key() -> &'static str {
    "models/states/main.json"
}

fn history_key(lineage: &str, serial: u64) -> String {
    format!("models/states/main/{lineage}-{serial}.json")
}

fn puts_to(server: &S3Server, key_prefix: &str) -> usize {
    let needle = format!("PUT /{BUCKET}/{key_prefix}");
    server.requests().iter().filter(|line| line.starts_with(&needle)).count()
}

fn assert_no_secret(what: &str, text: &str) {
    for secret in SECRETS {
        assert!(!text.contains(secret), "{what} leaked a secret: {text}");
    }
    assert!(!text.to_lowercase().contains("authorization"), "{what} carries a header: {text}");
}

#[test]
fn test_object_store_first_publish_writes_objects_history_and_pointer() {
    let server = server();
    let a = bucket_peer(&server, 1);
    let local = save(&a, "one", &meta(LINEAGE, 1));
    let receipt = remote(&a).push(&main_branch(), &local, None).expect("push");

    let pointer = server.object(pointer_key()).expect("the pointer");
    assert_eq!(server.object(&history_key(LINEAGE, 1)).as_deref(), Some(pointer.as_slice()), "same bytes");
    let text = String::from_utf8(pointer).expect("utf8");
    assert!(text.ends_with("}\n") && text.contains("\"schema\": \"cel.store-state\""), "{text}");
    for (path, file) in local.files.iter() {
        let digest: String = Sha256::digest(file.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(server.object(&format!("models/objects/{digest}")).as_deref(), Some(file.as_bytes()), "{path}");
    }
    assert!(receipt.revision.as_str().starts_with("1-"), "{}", receipt.revision);

    let b = bucket_peer(&server, 11);
    remote(&b).fetch().expect("fetch");
    let theirs = remote(&b).read_remote(&main_branch()).expect("read").expect("model");
    assert_eq!((theirs.files, theirs.revision), (local.files, receipt.revision));
    assert_eq!(remote(&b).remote_branches().expect("branches"), [main_branch()]);
}

#[test]
fn test_object_store_an_interrupted_push_leaves_the_old_version_usable() {
    let server = server();
    let a = bucket_peer(&server, 1);
    let first = save(&a, "one", &meta(LINEAGE, 1));
    let pushed = remote(&a).push(&main_branch(), &first, None).expect("push");
    let before = server.object(pointer_key()).expect("pointer");

    let second = save(&a, "two", &meta(LINEAGE, 2));
    server.fail_prefix(pointer_key(), 500);
    let failed = remote(&a).push(&main_branch(), &second, Some(&pushed.revision));
    assert!(matches!(failed, Err(Error::StoreUnavailable { .. })), "{failed:?}");

    assert!(server.object(&history_key(LINEAGE, 2)).is_none(), "the history object follows the pointer");
    server.clear_faults();
    assert_eq!(server.object(pointer_key()).as_deref(), Some(before.as_slice()), "the pointer never moved");
    let seen = remote(&a).read_remote(&main_branch()).expect("read").expect("old remote model");
    assert_eq!((seen.files, seen.revision.clone()), (first.files.clone(), pushed.revision.clone()));
    let local = a.store.read(&ModelAt::Working { branch: &main_branch() }).expect("read").expect("local");
    assert_eq!(local.files, second.files, "the local model is untouched");

    let retried = remote(&a).push(&main_branch(), &second, Some(&pushed.revision)).expect("a retry succeeds");
    assert_ne!(retried.revision, pushed.revision);
    assert_ne!(server.object(pointer_key()).as_deref(), Some(before.as_slice()));
}

#[test]
fn test_object_store_a_push_that_died_after_its_objects_does_not_wedge_the_branch() {
    let server = server();
    let (a, b) = (bucket_peer(&server, 1), bucket_peer(&server, 11));
    let first = save(&a, "one", &meta(LINEAGE, 1));
    let pushed = remote(&a).push(&main_branch(), &first, None).expect("push");
    remote(&b).fetch().expect("fetch");
    remote(&b).adopt(&main_branch(), None).expect("adopt");

    let second = save(&a, "two", &meta(LINEAGE, 2));
    server.fail_prefix(pointer_key(), 500);
    let died = remote(&a).push(&main_branch(), &second, Some(&pushed.revision));
    assert!(matches!(died, Err(Error::StoreUnavailable { .. })), "{died:?}");
    server.clear_faults();

    let theirs = save(&b, "theirs", &meta(LINEAGE, 2));
    let receipt = remote(&b).push(&main_branch(), &theirs, Some(&pushed.revision)).expect("not wedged");
    assert!(receipt.warnings.is_empty(), "{:?}", receipt.warnings);
    assert_eq!(
        server.object(&history_key(LINEAGE, 2)),
        server.object(pointer_key()),
        "the history object is the winner's pointer"
    );
}

#[test]
fn test_object_store_a_history_key_holding_other_bytes_is_a_warning_not_a_failure() {
    let server = server();
    let a = bucket_peer(&server, 1);
    server.put_object(&history_key(LINEAGE, 1), b"left by an operator");
    let local = save(&a, "one", &meta(LINEAGE, 1));
    let receipt = remote(&a).push(&main_branch(), &local, None).expect("the pointer is what counts");
    assert!(matches!(receipt.warnings.as_slice(), [warning] if warning.contains("other bytes")), "{receipt:?}");
    let b = bucket_peer(&server, 11);
    remote(&b).fetch().expect("fetch");
    assert_eq!(remote(&b).read_remote(&main_branch()).expect("read").expect("model").revision, receipt.revision);
}

#[test]
fn test_object_store_a_push_that_does_not_move_the_branch_forward_is_stale() {
    let server = server();
    let a = bucket_peer(&server, 1);
    let first = save(&a, "one", &meta(LINEAGE, 1));
    let pushed = remote(&a).push(&main_branch(), &first, None).expect("push");

    let same_serial = save(&a, "same serial", &meta(LINEAGE, 1));
    let refused = remote(&a).push(&main_branch(), &same_serial, Some(&pushed.revision));
    assert!(matches!(refused, Err(Error::StalePush { .. })), "serial not above the one seen: {refused:?}");
    let other_lineage = save(&a, "another history", &meta(OTHER_LINEAGE, 2));
    let refused = remote(&a).push(&main_branch(), &other_lineage, Some(&pushed.revision));
    assert!(matches!(refused, Err(Error::StalePush { .. })), "another lineage over a model: {refused:?}");

    let before = server.object(pointer_key());
    remote(&a).push_delete(&main_branch(), &pushed.revision).expect("delete");
    let marker = server.object(pointer_key());
    assert_ne!(before, marker);
    let low = save(&a, "low", &meta(LINEAGE, 1));
    let refused = remote(&a).push(&main_branch(), &low, None);
    assert!(matches!(refused, Err(Error::StalePush { .. })), "serial below the marker's: {refused:?}");
    assert_eq!(server.object(pointer_key()), marker, "the marker stays");
    let level = save(&a, "level", &meta(LINEAGE, 2));
    remote(&a).push(&main_branch(), &level, None).expect("an edit concurrent with the deletion recreates it");
}

#[test]
fn test_object_store_fetch_repairs_a_damaged_cache_whose_etag_still_matches() {
    let server = server();
    let a = bucket_peer(&server, 1);
    let local = save(&a, "one", &meta(LINEAGE, 1));
    remote(&a).push(&main_branch(), &local, None).expect("push");
    let b = bucket_peer(&server, 11);
    remote(&b).fetch().expect("fetch");

    let objects = cache_dir(&b).join("objects");
    let damaged = std::fs::read_dir(&objects).expect("objects").next().expect("an object").expect("entry").path();
    std::fs::write(&damaged, "tampered").expect("tamper");
    assert!(remote(&b).read_remote(&main_branch()).is_err(), "the damage is seen");
    remote(&b).fetch().expect("fetch repairs it");
    assert_eq!(remote(&b).read_remote(&main_branch()).expect("read").expect("model").files, local.files);

    std::fs::remove_file(&damaged).expect("remove");
    remote(&b).fetch().expect("fetch brings back a missing object");
    assert_eq!(remote(&b).read_remote(&main_branch()).expect("read").expect("model").files, local.files);
}

#[test]
fn test_object_store_fetch_replaces_a_cached_pointer_that_does_not_read() {
    let server = server();
    let a = bucket_peer(&server, 1);
    let local = save(&a, "one", &meta(LINEAGE, 1));
    let pushed = remote(&a).push(&main_branch(), &local, None).expect("push");
    let b = bucket_peer(&server, 11);
    remote(&b).fetch().expect("fetch");

    let pointer = cache_dir(&b).join("pointers").join("main.json");
    for damage in ["not json", "{\"etag\":\"x\",\"state\":\"{}\",\"version\":7}"] {
        std::fs::write(&pointer, damage).expect("damage");
        assert!(remote(&b).read_remote(&main_branch()).expect("read").is_none(), "{damage}: counts as none");
        remote(&b).fetch().expect("fetch is not blocked by it");
        let seen = remote(&b).read_remote(&main_branch()).expect("read").expect("model");
        assert_eq!(seen.revision, pushed.revision, "{damage}");
    }
}

#[test]
fn test_object_store_a_write_that_landed_before_its_answer_was_lost_is_success() {
    check_a_write_that_landed_before_its_answer_was_lost_is_success(&server);
    check_a_write_that_landed_before_its_answer_was_lost_is_success(&content_etag_server);
}

fn check_a_write_that_landed_before_its_answer_was_lost_is_success(make: &dyn Fn() -> S3Server) {
    for lost in [pointer_key().to_owned(), history_key(LINEAGE, 1)] {
        let server = make();
        let a = bucket_peer(&server, 1);
        let local = save(&a, "one", &meta(LINEAGE, 1));
        server.lose_next_answer(&lost);
        let receipt = remote(&a).push(&main_branch(), &local, None).unwrap_or_else(|e| panic!("{lost}: {e}"));
        let b = bucket_peer(&server, 11);
        remote(&b).fetch().expect("fetch");
        let theirs = remote(&b).read_remote(&main_branch()).expect("read").expect("model");
        assert_eq!(theirs.revision, receipt.revision, "{lost}: the revision is the one the server holds");
    }
    let server = make();
    let a = bucket_peer(&server, 1);
    let first = save(&a, "one", &meta(LINEAGE, 1));
    let pushed = remote(&a).push(&main_branch(), &first, None).expect("push");
    let second = save(&a, "two", &meta(LINEAGE, 2));
    server.lose_next_answer(pointer_key());
    let receipt = remote(&a).push(&main_branch(), &second, Some(&pushed.revision)).expect("a replace that landed");
    let b = bucket_peer(&server, 11);
    remote(&b).fetch().expect("fetch");
    assert_eq!(remote(&b).read_remote(&main_branch()).expect("read").expect("model").revision, receipt.revision);
}

#[test]
fn test_object_store_a_key_someone_else_took_is_a_stale_push() {
    let server = server();
    let (a, b) = (bucket_peer(&server, 1), bucket_peer(&server, 11));
    let theirs = save(&a, "theirs", &meta(LINEAGE, 1));
    let mine = save(&b, "mine", &meta(LINEAGE, 1));
    remote(&a).push(&main_branch(), &theirs, None).expect("push");
    let refused = remote(&b).push(&main_branch(), &mine, None);
    assert!(matches!(refused, Err(Error::StalePush { .. })), "{refused:?}");
}

/// Damages the objects of the new `main` after a peer fetched its old version, then fetches again.
/// `damage` gets the bucket key of an object only the new `main` names. A second branch, changed
/// the same way, stays healthy. Returns the branches the fetch reported failed.
fn tamper_and_fetch(damage: impl FnOnce(&S3Server, &str)) -> Vec<(BranchName, String)> {
    let server = server();
    let a = bucket_peer(&server, 1);
    let other = branch("other");
    let main_one = save(&a, "one", &meta(LINEAGE, 1));
    let main_pushed = remote(&a).push(&main_branch(), &main_one, None).expect("push");
    let other_one = save_on(&a, &other, "healthy one", &meta(OTHER_LINEAGE, 1));
    let other_pushed = remote(&a).push(&other, &other_one, None).expect("push");
    let b = bucket_peer(&server, 11);
    assert!(remote(&b).fetch().expect("fetch").branches_unfetched.is_empty());

    let main_two = save(&a, "two", &meta(LINEAGE, 2));
    remote(&a).push(&main_branch(), &main_two, Some(&main_pushed.revision)).expect("push");
    let other_two = save_on(&a, &other, "healthy two", &meta(OTHER_LINEAGE, 2));
    remote(&a).push(&other, &other_two, Some(&other_pushed.revision)).expect("push");
    let known: Vec<String> = [&main_one, &other_one, &other_two]
        .iter()
        .flat_map(|model| model.files.values().map(|t| digest_of(t)))
        .collect();
    let unique = main_two.files.values().map(|text| digest_of(text)).find(|digest| !known.contains(digest));
    damage(&server, &format!("models/objects/{}", unique.expect("an object only the new main names")));

    let fetched = remote(&b).fetch().expect("a damaged branch does not fail the fetch");
    let kept = remote(&b).read_remote(&main_branch()).expect("read").expect("the old model");
    assert_eq!((kept.files, kept.revision), (main_one.files, main_pushed.revision), "the old copy is still served");
    let healthy = remote(&b).read_remote(&other).expect("read").expect("model");
    assert_eq!(healthy.files, other_two.files, "the healthy branch was fetched");
    fetched.branches_unfetched
}

fn assert_main_failed_with(failed: &[(BranchName, String)], key_start: &str, reason: &str) {
    assert!(
        matches!(failed, [(branch, why)] if *branch == main_branch() && why.contains(key_start) && why.contains(reason)),
        "{failed:?}"
    );
}

#[test]
fn test_object_store_an_object_that_does_not_hash_to_its_key_is_corrupt() {
    let failed = tamper_and_fetch(|server, key| {
        server.put_object(key, b"not what its name says");
    });
    assert_main_failed_with(&failed, "objects/", "hash");
}

#[test]
fn test_object_store_an_object_a_state_names_but_the_bucket_lacks_is_corrupt() {
    let failed = tamper_and_fetch(|server, key| {
        assert_eq!(server.remove_prefix(key), 1);
    });
    assert_main_failed_with(&failed, "objects/", "missing");
}

#[test]
fn test_object_store_a_state_that_is_not_a_state_is_refused() {
    let good_digest = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
    let state = |files: &str, extra: &str| {
        format!(
            "{{\"describes\":null,\"files\":{{{files}}},\"lineage\":\"{LINEAGE}\",\"schema\":\"cel.store-state\",\
             \"serial\":1,\"version\":1{extra}}}"
        )
    };
    let table = [
        ("unknown key", state("", ",\"extra\":true")),
        ("path outside .cel", state(&format!("\"src/main.rs\":\"{good_digest}\""), "")),
        ("path with ..", state(&format!("\".cel/../x\":\"{good_digest}\""), "")),
        ("digest that is not one", state("\".cel/guide.md\":\"nope\"", "")),
        ("other version", state("", "").replace("\"version\":1", "\"version\":9")),
        ("not json", "<html>".to_owned()),
    ];
    for (what, text) in table {
        let server = server();
        server.put_object(pointer_key(), text.as_bytes());
        let b = bucket_peer(&server, 11);
        let fetched = remote(&b).fetch().expect("a refused state does not fail the fetch");
        assert_main_failed_with(&fetched.branches_unfetched, "states/main.json", "");
        assert!(remote(&b).read_remote(&main_branch()).expect("read").is_none(), "{what}");
    }
}

#[test]
fn test_object_store_fetch_forgets_a_pointer_the_operator_removed() {
    let server = server();
    let a = bucket_peer(&server, 1);
    remote(&a).push(&main_branch(), &save(&a, "one", &meta(LINEAGE, 1)), None).expect("push");
    let b = bucket_peer(&server, 11);
    remote(&b).fetch().expect("fetch");
    assert_eq!(remote(&b).remote_branches().expect("branches").len(), 1);
    server.remove_prefix(pointer_key());
    remote(&b).fetch().expect("fetch again");
    assert!(remote(&b).read_remote(&main_branch()).expect("read").is_none());
    assert!(remote(&b).remote_branches().expect("branches").is_empty());
}

#[test]
fn test_object_store_a_push_uploads_only_the_objects_the_remote_lacks() {
    let server = server();
    let a = bucket_peer(&server, 1);
    let first = save(&a, "one", &meta(LINEAGE, 1));
    let pushed = remote(&a).push(&main_branch(), &first, None).expect("push");
    let uploaded = puts_to(&server, "models/objects/");
    assert_eq!(uploaded, first.files.len(), "the first push sends every file");

    let second = save(&a, "two", &meta(LINEAGE, 2));
    remote(&a).push(&main_branch(), &second, Some(&pushed.revision)).expect("push");
    assert_eq!(puts_to(&server, "models/objects/") - uploaded, 1, "only the changed file is sent again");
}

#[test]
fn test_object_store_read_remote_at_serves_history_until_it_is_cleared() {
    let server = server();
    let a = bucket_peer(&server, 1);
    let first = save(&a, "one", &meta(LINEAGE, 1));
    let pushed = remote(&a).push(&main_branch(), &first, None).expect("push");
    let second = save(&a, "two", &meta(LINEAGE, 2));
    remote(&a).push(&main_branch(), &second, Some(&pushed.revision)).expect("push");

    let b = bucket_peer(&server, 11);
    remote(&b).fetch().expect("fetch");
    let old = remote(&b).read_remote_at(&main_branch(), &pushed.revision).expect("read").expect("the old version");
    assert_eq!(old.files, first.files);
    assert_eq!(old.revision, pushed.revision);
    let unknown: Revision = "7-0123456789abcdef".parse().expect("revision");
    assert!(remote(&b).read_remote_at(&main_branch(), &unknown).expect("read").is_none());

    server.remove_prefix("models/states/main/");
    assert!(remote(&b).read_remote_at(&main_branch(), &pushed.revision).expect("read").is_none(), "cleared");
}

#[test]
fn test_object_store_read_remote_at_refuses_the_pointers_serial_under_another_etag() {
    let server = server();
    let a = bucket_peer(&server, 1);
    let first = save(&a, "one", &meta(LINEAGE, 1));
    let pushed = remote(&a).push(&main_branch(), &first, None).expect("push");
    let at_current = remote(&a).read_remote_at(&main_branch(), &pushed.revision).expect("read");
    assert_eq!(at_current.expect("the current version").files, first.files);

    let (serial, _) = pushed.revision.as_str().split_once('-').expect("serial and hash");
    let other_etag: Revision = format!("{serial}-0123456789abcdef").parse().expect("revision");
    assert!(remote(&a).read_remote_at(&main_branch(), &other_etag).expect("read").is_none());
}

#[test]
fn test_object_store_deleting_a_model_and_creating_it_again_starts_a_new_lineage() {
    check_deleting_a_model_and_creating_it_again_starts_a_new_lineage(&server);
    check_deleting_a_model_and_creating_it_again_starts_a_new_lineage(&content_etag_server);
}

fn check_deleting_a_model_and_creating_it_again_starts_a_new_lineage(make: &dyn Fn() -> S3Server) {
    let server = make();
    let a = bucket_peer(&server, 1);
    let first = save(&a, "one", &meta(LINEAGE, 1));
    let pushed = remote(&a).push(&main_branch(), &first, None).expect("push");
    remote(&a).push_delete(&main_branch(), &pushed.revision).expect("delete");

    let marker = String::from_utf8(server.object(pointer_key()).expect("the marker")).expect("utf8");
    assert!(marker.contains("\"deleted\": true") && marker.contains("\"serial\": 2"), "{marker}");
    assert!(server.object(&history_key(LINEAGE, 1)).is_some(), "the history stays");
    assert!(remote(&a).read_remote(&main_branch()).expect("read").is_none());
    assert!(
        server.requests().iter().all(|line| !line.starts_with("DELETE") || line.contains("/probe/")),
        "only the probe deletes"
    );
    let b = bucket_peer(&server, 11);
    remote(&b).fetch().expect("fetch");
    assert!(remote(&b).read_remote(&main_branch()).expect("read").is_none(), "a marker is no model");
    assert!(remote(&b).remote_branches().expect("branches").is_empty());

    let again = {
        let on = main_branch();
        let current = a.store.read(&ModelAt::Working { branch: &on }).expect("read").expect("local");
        let files = model_files("again");
        a.store
            .write(&WriteRequest {
                branch: &on,
                files: &files,
                meta: Some(&meta(OTHER_LINEAGE, 1)),
                expected: &Expected::At(current.revision),
                merged_from: None,
                when_ms: 2,
            })
            .expect("write");
        a.store.read(&ModelAt::Working { branch: &on }).expect("read").expect("local")
    };
    let recreated = remote(&a).push(&main_branch(), &again, None).expect("create over the marker");
    assert_ne!(recreated.revision, pushed.revision, "a revision of the old model never names the new one");
    assert!(server.object(&history_key(OTHER_LINEAGE, 1)).is_some());
    assert!(server.object(&history_key(LINEAGE, 1)).is_some());
    remote(&b).fetch().expect("fetch");
    let theirs = remote(&b).read_remote(&main_branch()).expect("read").expect("the new model");
    assert_eq!((theirs.files, theirs.revision), (again.files, recreated.revision));
}

fn lock_request<'a>(id: &'a LockId, on: &'a BranchName, owner: &'a str, now_ms: u64) -> LockRequest<'a> {
    LockRequest { id, branch: on, owner, operation: LockOperation::Push, now_ms, ttl: Duration::from_secs(60) }
}

fn lock_id(peer: &Peer) -> LockId {
    peer.services.lineage().expect("lineage").to_string().parse().expect("a 32 hex id")
}

#[test]
fn test_object_store_locks_are_objects_that_contend_expire_and_are_cleared_by_id() {
    check_locks_are_objects_that_contend_expire_and_are_cleared_by_id(&server);
    check_locks_are_objects_that_contend_expire_and_are_cleared_by_id(&content_etag_server);
}

fn check_locks_are_objects_that_contend_expire_and_are_cleared_by_id(make: &dyn Fn() -> S3Server) {
    let server = make();
    let (a, b) = (bucket_peer(&server, 1), bucket_peer(&server, 11));
    let (id_a, id_b) = (lock_id(&a), lock_id(&b));
    let on = main_branch();

    let held = remote(&a).acquire(&lock_request(&id_a, &on, "ada", 1_000)).expect("acquire").expect("a lock");
    let body = String::from_utf8(server.object("models/locks/main.json").expect("lock object")).expect("utf8");
    assert!(body.contains("\"owner\": \"ada\"") && body.contains("\"released\": false"), "{body}");
    assert_eq!(remote(&b).current_lock(&on).expect("lock"), Some(held.clone()));
    let blocked = remote(&b).acquire(&lock_request(&id_b, &on, "bob", 2_000));
    assert!(
        matches!(&blocked, Err(Error::RemoteLocked { owner, expires_ms, .. }) if owner == "ada" && *expires_ms == 61_000),
        "{blocked:?}"
    );

    remote(&a).release(&held).expect("release");
    assert_eq!(remote(&b).current_lock(&on).expect("lock"), None, "a released lock counts as none");
    assert!(server.object("models/locks/main.json").expect("still there").windows(4).any(|w| w == b"true"));
    let second = remote(&b).acquire(&lock_request(&id_b, &on, "bob", 3_000)).expect("after release").expect("lock");

    // Expired: a takes it over; b's late release must not clear a's lock.
    let third = remote(&a).acquire(&lock_request(&id_a, &on, "ada", 3_000 + 61_000)).expect("takeover").expect("lock");
    assert_ne!(second.version, third.version);
    remote(&b).release(&second).expect("late release of a lock that was taken over");
    assert_eq!(remote(&a).current_lock(&on).expect("lock"), Some(third.clone()));

    let unknown = remote(&b).force_unlock(&id_b);
    assert!(matches!(unknown, Err(Error::UnknownLock(_))), "{unknown:?}");
    let cleared = remote(&b).force_unlock(&id_a).expect("force unlock");
    assert_eq!((cleared.owner.as_str(), cleared.id.clone()), ("ada", id_a.clone()));
    assert_eq!(remote(&a).current_lock(&on).expect("lock"), None);
    assert!(
        server.requests().iter().all(|line| !line.starts_with("DELETE") || line.contains("/probe/")),
        "locks are never deleted"
    );
}

#[test]
fn test_object_store_a_lock_that_landed_before_its_answer_was_lost_is_taken() {
    check_a_lock_that_landed_before_its_answer_was_lost_is_taken(&server);
    check_a_lock_that_landed_before_its_answer_was_lost_is_taken(&content_etag_server);
}

fn check_a_lock_that_landed_before_its_answer_was_lost_is_taken(make: &dyn Fn() -> S3Server) {
    let server = make();
    let a = bucket_peer(&server, 1);
    let id = lock_id(&a);
    server.lose_next_answer("models/locks/");
    let held = remote(&a).acquire(&lock_request(&id, &main_branch(), "ada", 1_000)).expect("acquire").expect("lock");
    assert_eq!(held.id, id);
    assert_eq!(remote(&a).current_lock(&main_branch()).expect("lock"), Some(held));
}

#[test]
fn test_object_store_a_lock_object_that_is_not_a_lock_is_refused() {
    let server = server();
    server.put_object("models/locks/main.json", b"{\"owner\":\"x\"}");
    let a = bucket_peer(&server, 1);
    let id = lock_id(&a);
    let refused = remote(&a).acquire(&lock_request(&id, &main_branch(), "ada", 1_000));
    assert!(matches!(&refused, Err(Error::CorruptStore { key, .. }) if key == "locks/main.json"), "{refused:?}");
}

#[test]
fn test_object_store_a_403_during_fetch_is_an_auth_error_and_leaves_local_state_alone() {
    let server = server();
    let a = bucket_peer(&server, 1);
    let first = save(&a, "one", &meta(LINEAGE, 1));
    let pushed = remote(&a).push(&main_branch(), &first, None).expect("push");
    let b = bucket_peer(&server, 11);
    remote(&b).fetch().expect("fetch");
    let second = save(&a, "two", &meta(LINEAGE, 2));
    remote(&a).push(&main_branch(), &second, Some(&pushed.revision)).expect("push");

    let state = WorkingState { tombstone: true, ..WorkingState::default() };
    remote(&b).set_working_state(&main_branch(), &WorkingState::default(), &state).expect("state");
    server.fail_prefix("models/", 403);
    let refused = remote(&b).fetch();
    assert!(matches!(refused, Err(Error::StoreAuth { status: 403, .. })), "{refused:?}");
    server.clear_faults();

    let seen = remote(&b).read_remote(&main_branch()).expect("read").expect("model");
    assert_eq!(seen.revision, pushed.revision, "the cache still holds what the last fetch saw");
    assert_eq!(remote(&b).working_state(&main_branch()).expect("state"), state);
    remote(&b).fetch().expect("fetch after the credentials work again");
    assert_ne!(remote(&b).read_remote(&main_branch()).expect("read").expect("model").revision, pushed.revision);
}

#[test]
fn test_object_store_no_error_carries_a_secret_or_a_header() {
    for status in [401u16, 403, 404, 409, 418, 500, 503] {
        let server = server();
        let a = bucket_peer(&server, 1);
        let local = save(&a, "one", &meta(LINEAGE, 1));
        let id = lock_id(&a);
        server.fail_prefix("models/", status);
        let on = main_branch();
        let results: Vec<(&str, Result<(), Error>)> = vec![
            ("fetch", remote(&a).fetch().map(|_| ())),
            ("push", remote(&a).push(&on, &local, None).map(|_| ())),
            ("acquire", remote(&a).acquire(&lock_request(&id, &on, "ada", 1)).map(|_| ())),
            ("current_lock", remote(&a).current_lock(&on).map(|_| ())),
            ("force_unlock", remote(&a).force_unlock(&id).map(|_| ())),
        ];
        for (what, result) in results {
            match result {
                Err(error) => {
                    assert_no_secret(&format!("{what} at {status} (display)"), &error.to_string());
                    assert_no_secret(&format!("{what} at {status} (debug)"), &format!("{error:?}"));
                }
                // A missing key is an answer, not a failure, for the reads and the lock listing.
                Ok(()) => assert_eq!(status, 404, "{what} must fail at {status}"),
            }
        }
    }
}

#[test]
fn test_object_store_registry_needs_a_working_copy_and_credentials_only_for_the_bucket() {
    let server = server();
    let (_project, repo) = scratch_git();
    let spec = bucket_spec(&server, "models");
    let working = tempfile::tempdir().expect("temp dir");
    let services = Services::system().expect("services").with_pause(std::sync::Arc::new(NoPause));
    let registry = StoreRegistry::builtin();

    let no_credentials = registry
        .open(
            &spec,
            repo.clone(),
            Some(working.path().join("copy")),
            StoreConfig::default(),
            services.clone().with_env(|_| None),
        )
        .expect("opening needs no credentials");
    assert_eq!(no_credentials.branches().expect("local reads work"), Vec::<BranchName>::new());
    let remote_without_credentials = no_credentials.remote().expect("a remote");
    assert_eq!(remote_without_credentials.remote_branches().expect("the cache"), Vec::<BranchName>::new());
    let fetched = remote_without_credentials.fetch();
    assert!(matches!(fetched, Err(Error::MissingCredentials { .. })), "{fetched:?}");
    let fetched_again = remote_without_credentials.fetch();
    assert!(matches!(fetched_again, Err(Error::MissingCredentials { .. })), "each call reports it again");

    let no_copy =
        registry.open(&spec, repo.clone(), None, StoreConfig::default(), services.clone().with_env(fake_credentials));
    assert!(matches!(no_copy, Err(Error::InvalidStoreSpec { .. })), "{:?}", no_copy.err());

    let store = registry
        .open(
            &spec,
            repo,
            Some(working.path().join("copy")),
            StoreConfig::default(),
            services.with_env(fake_credentials),
        )
        .expect("open");
    assert_eq!(store.backend().as_str(), "object-store");
    assert_eq!(store.location(), spec.location(), "the location as written");
    assert!(store.keeps_meta() && store.remote().is_some());
    assert_eq!(server.request_count(), 0, "opening requests nothing");
}
