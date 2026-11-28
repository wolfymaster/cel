//! One suite, every model store: each test runs over each row of `backends()`, so a backend
//! passes by satisfying the `ModelStore` contract and not by a test written around it.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;

use cel_app::{
    BackendId, BranchName, CelFiles, ContentId, Describes, Error, Expected, InRepoStore, Lineage, LocalDirStore,
    ModelAt, ModelLimits, ModelStore, ProjectIdentity, Revision, Serial, Services, StateMeta, StoreConfig,
    StoreRegistry, StoreSpec, WriteRequest,
};
use cel_extract::{GitConfig, run_git};
use common::fake_store::FakeStore;
use common::remote_rig::{NoPause, bucket_spec, fake_credentials};
use common::s3_server::S3Server;
use common::store_support::{branch, model_files, model_files_with_elements, scratch_git};

const NOW_MS: u64 = 1_700_000_000_000;

/// What a backend can do, so tests skip what it cannot rather than fail it.
struct Capabilities {
    /// Keeps a model per branch, not only the checked-out one.
    multi_branch: bool,
    /// Stores the `StateMeta` it was given.
    keeps_meta: bool,
    /// Still serves the previous version by `ModelAt::Revision` after a write.
    keeps_history: bool,
    /// Names content by its git tree, so it differs from `ContentId::of_files` for the same files.
    git_content: bool,
}

/// A store under test and what keeps it alive.
struct Rig {
    store: Arc<dyn ModelStore>,
    /// The branch a single-branch backend writes.
    home: BranchName,
    /// The directory a file-backed store keeps its model in, for planting hostile files.
    dir: Option<PathBuf>,
    _keep: Vec<tempfile::TempDir>,
    /// The S3 server of an object-store rig.
    _server: Option<S3Server>,
}

struct Backend {
    name: &'static str,
    caps: Capabilities,
    make: fn() -> Rig,
}

fn make_in_repo() -> Rig {
    let (dir, repo) = scratch_git();
    Rig { store: Arc::new(InRepoStore::new(repo)), home: branch("main"), dir: None, _keep: vec![dir], _server: None }
}

fn make_local_dir() -> Rig {
    let (project_dir, repo) = scratch_git();
    let store_dir = tempfile::tempdir().expect("temp dir");
    let location = store_dir.path().to_str().expect("utf8").to_owned();
    let store = LocalDirStore::new(&repo, &location, StoreConfig::default(), Services::system().expect("services"))
        .expect("store");
    let dir = Some(store_dir.path().to_path_buf());
    Rig { store: Arc::new(store), home: branch("main"), dir, _keep: vec![project_dir, store_dir], _server: None }
}

fn make_hidden_refs() -> Rig {
    let (project_dir, repo) = scratch_git();
    let spec: StoreSpec = "hidden-refs".parse().expect("spec");
    let store = StoreRegistry::builtin()
        .open(&spec, repo, None, StoreConfig::default(), Services::system().expect("services"))
        .expect("store");
    Rig { store, home: branch("main"), dir: None, _keep: vec![project_dir], _server: None }
}

fn make_sidecar() -> Rig {
    let (project_dir, repo) = scratch_git();
    let remote = tempfile::tempdir().expect("temp dir");
    run_git(remote.path(), &["init", "-q", "--bare", "-b", "main"], &GitConfig::default()).expect("bare");
    let clones = tempfile::tempdir().expect("temp dir");
    let spec: StoreSpec = format!("sidecar:{}", remote.path().display()).parse().expect("spec");
    let working_copy = clones.path().join("clone");
    let store = StoreRegistry::builtin()
        .open(&spec, repo, Some(working_copy), StoreConfig::default(), Services::system().expect("services"))
        .expect("store");
    Rig { store, home: branch("main"), dir: None, _keep: vec![project_dir, remote, clones], _server: None }
}

fn make_fake() -> Rig {
    Rig { store: Arc::new(FakeStore::new()), home: branch("main"), dir: None, _keep: Vec::new(), _server: None }
}

fn make_object_store() -> Rig {
    let (project_dir, repo) = scratch_git();
    let server = S3Server::start("conformance").expect("s3 server");
    let working = tempfile::tempdir().expect("temp dir");
    let services = Services::system().expect("services").with_env(fake_credentials).with_pause(Arc::new(NoPause));
    let store = StoreRegistry::builtin()
        .open(
            &bucket_spec(&server, "models"),
            repo,
            Some(working.path().join("copy")),
            StoreConfig::default(),
            services,
        )
        .expect("store");
    Rig { store, home: branch("main"), dir: None, _keep: vec![project_dir, working], _server: Some(server) }
}

fn backends() -> Vec<Backend> {
    vec![
        Backend {
            name: "in-repo",
            caps: Capabilities { multi_branch: false, keeps_meta: false, keeps_history: false, git_content: false },
            make: make_in_repo,
        },
        Backend {
            name: "local-dir",
            caps: Capabilities { multi_branch: true, keeps_meta: true, keeps_history: true, git_content: false },
            make: make_local_dir,
        },
        Backend {
            name: "hidden-refs",
            caps: Capabilities { multi_branch: true, keeps_meta: true, keeps_history: true, git_content: true },
            make: make_hidden_refs,
        },
        Backend {
            name: "sidecar",
            caps: Capabilities { multi_branch: true, keeps_meta: true, keeps_history: true, git_content: true },
            make: make_sidecar,
        },
        Backend {
            name: "object-store",
            caps: Capabilities { multi_branch: true, keeps_meta: true, keeps_history: true, git_content: false },
            make: make_object_store,
        },
        Backend {
            name: "fake",
            caps: Capabilities { multi_branch: true, keeps_meta: true, keeps_history: false, git_content: false },
            make: make_fake,
        },
    ]
}

fn meta(serial: u64) -> StateMeta {
    let identity: ProjectIdentity = "example.com/o/r".parse().expect("identity");
    StateMeta {
        lineage: "0123456789abcdef0123456789abcdef".parse::<Lineage>().expect("lineage"),
        serial: Serial::new(serial).expect("serial"),
        describes: Some(Describes::new(identity, &"a".repeat(40)).expect("describes")),
    }
}

fn put(
    store: &dyn ModelStore,
    on: &BranchName,
    files: &CelFiles,
    meta: Option<&StateMeta>,
    expected: &Expected,
) -> Result<Revision, Error> {
    store.write(&WriteRequest { branch: on, files, meta, expected, merged_from: None, when_ms: NOW_MS })
}

fn get(store: &dyn ModelStore, on: &BranchName) -> Option<cel_app::StoredModel> {
    store.read(&ModelAt::Working { branch: on }).expect("read")
}

#[test]
fn test_model_store_round_trip_returns_files_and_meta() {
    for backend in backends() {
        let rig = (backend.make)();
        let (files, state) = (model_files("one"), meta(1));
        let revision = put(&*rig.store, &rig.home, &files, Some(&state), &Expected::Absent).expect(backend.name);
        let stored = get(&*rig.store, &rig.home).unwrap_or_else(|| panic!("{}: nothing stored", backend.name));
        assert_eq!(*stored.files, files, "{}", backend.name);
        if !backend.caps.git_content {
            assert_eq!(stored.content, ContentId::of_files(&files), "{}", backend.name);
        }
        assert_eq!(stored.revision, revision, "{}", backend.name);
        assert_eq!(stored.meta, backend.caps.keeps_meta.then_some(state), "{}", backend.name);
        let probed = rig.store.content_at(&ModelAt::Working { branch: &rig.home }).expect("content");
        assert_eq!(probed, Some(stored.content), "{}", backend.name);
    }
}

#[test]
fn test_model_store_read_of_a_missing_model_is_none() {
    for backend in backends() {
        let rig = (backend.make)();
        assert!(get(&*rig.store, &rig.home).is_none(), "{}", backend.name);
        assert!(rig.store.content_at(&ModelAt::Working { branch: &rig.home }).expect("content").is_none());
    }
}

#[test]
fn test_model_store_unchanged_write_is_a_no_op() {
    for backend in backends() {
        let rig = (backend.make)();
        let (files, state) = (model_files("one"), meta(1));
        let first = put(&*rig.store, &rig.home, &files, Some(&state), &Expected::Absent).expect(backend.name);
        let again =
            put(&*rig.store, &rig.home, &files, Some(&state), &Expected::At(first.clone())).expect(backend.name);
        assert_eq!(again, first, "{}: same content, same revision", backend.name);
        let changed = put(&*rig.store, &rig.home, &model_files("two"), Some(&state), &Expected::At(first.clone()));
        assert_ne!(changed.expect(backend.name), first, "{}: new content, new revision", backend.name);
    }
}

#[test]
fn test_model_store_stale_write_is_refused_and_changes_nothing() {
    for backend in backends() {
        let rig = (backend.make)();
        let first = put(&*rig.store, &rig.home, &model_files("one"), None, &Expected::Absent).expect(backend.name);
        let second =
            put(&*rig.store, &rig.home, &model_files("two"), None, &Expected::At(first.clone())).expect(backend.name);
        let stale = put(&*rig.store, &rig.home, &model_files("three"), None, &Expected::At(first));
        assert!(matches!(stale, Err(Error::StaleModel { .. })), "{}: {stale:?}", backend.name);
        let stored = get(&*rig.store, &rig.home).expect("stored");
        assert_eq!(*stored.files, model_files("two"), "{}", backend.name);
        assert_eq!(stored.revision, second, "{}", backend.name);
    }
}

#[test]
fn test_model_store_write_expecting_a_revision_of_nothing_is_stale() {
    for backend in backends() {
        let rig = (backend.make)();
        let result = put(&*rig.store, &rig.home, &model_files("one"), None, &Expected::At(Revision::of_version(1)));
        assert!(matches!(result, Err(Error::StaleModel { .. })), "{}: {result:?}", backend.name);
        assert!(get(&*rig.store, &rig.home).is_none(), "{}", backend.name);
    }
}

#[test]
fn test_model_store_absent_over_an_existing_model_is_model_exists() {
    for backend in backends() {
        let rig = (backend.make)();
        put(&*rig.store, &rig.home, &model_files("one"), None, &Expected::Absent).expect(backend.name);
        let again = put(&*rig.store, &rig.home, &model_files("two"), None, &Expected::Absent);
        assert!(matches!(again, Err(Error::ModelExists(_))), "{}: {again:?}", backend.name);
        assert_eq!(*get(&*rig.store, &rig.home).expect("stored").files, model_files("one"), "{}", backend.name);
    }
}

#[test]
fn test_model_store_revision_reads_the_version_it_names() {
    for backend in backends().into_iter().filter(|b| b.caps.multi_branch) {
        let rig = (backend.make)();
        let first = put(&*rig.store, &rig.home, &model_files("one"), None, &Expected::Absent).expect(backend.name);
        let second =
            put(&*rig.store, &rig.home, &model_files("two"), None, &Expected::At(first.clone())).expect(backend.name);
        let at = |rev: &Revision| rig.store.read(&ModelAt::Revision { branch: &rig.home, rev }).expect("read");
        assert_eq!(*at(&second).expect("current").files, model_files("two"), "{}", backend.name);
        assert_eq!(at(&first).map(|m| (*m.files).clone()), backend.caps.keeps_history.then(|| model_files("one")));
        assert!(at(&Revision::of_version(99)).is_none(), "{}", backend.name);
    }
}

#[test]
fn test_model_store_project_revisions_belong_to_the_in_repo_store() {
    for backend in backends().into_iter().filter(|b| b.caps.multi_branch) {
        let rig = (backend.make)();
        let result = rig.store.read(&ModelAt::ProjectRev("main"));
        assert!(matches!(result, Err(Error::UnsupportedModelAt { .. })), "{}: {result:?}", backend.name);
    }
}

#[test]
fn test_model_store_branches_are_listed_sorted() {
    for backend in backends().into_iter().filter(|b| b.caps.multi_branch) {
        let rig = (backend.make)();
        assert!(rig.store.branches().expect("branches").is_empty(), "{}", backend.name);
        for name in ["main", "feature/b", "feature/a", "zed"] {
            put(&*rig.store, &branch(name), &model_files(name), None, &Expected::Absent).expect(backend.name);
        }
        let listed: Vec<String> = rig.store.branches().expect("branches").iter().map(ToString::to_string).collect();
        assert_eq!(listed, ["feature/a", "feature/b", "main", "zed"], "{}", backend.name);
    }
}

#[test]
fn test_model_store_deleting_a_branch_leaves_the_others() {
    for backend in backends().into_iter().filter(|b| b.caps.multi_branch) {
        let rig = (backend.make)();
        let (keep, drop) = (branch("keep/me"), branch("drop"));
        put(&*rig.store, &keep, &model_files("keep"), None, &Expected::Absent).expect(backend.name);
        let revision = put(&*rig.store, &drop, &model_files("drop"), None, &Expected::Absent).expect(backend.name);

        let stale = rig.store.delete(&drop, &Revision::of_version(99), NOW_MS);
        assert!(matches!(stale, Err(Error::StaleModel { .. })), "{}: {stale:?}", backend.name);
        rig.store.delete(&drop, &revision, NOW_MS).expect(backend.name);

        assert!(get(&*rig.store, &drop).is_none(), "{}", backend.name);
        assert_eq!(*get(&*rig.store, &keep).expect("kept").files, model_files("keep"), "{}", backend.name);
        assert_eq!(rig.store.branches().expect("branches"), [keep], "{}", backend.name);
        let gone = rig.store.delete(&drop, &revision, NOW_MS);
        assert!(matches!(gone, Err(Error::NoStoredModel { .. })), "{}: {gone:?}", backend.name);
    }
}

#[test]
fn test_model_store_revisions_are_not_reused_after_a_delete() {
    for backend in backends().into_iter().filter(|backend| backend.caps.multi_branch) {
        let rig = (backend.make)();
        let mut revision =
            put(&*rig.store, &rig.home, &model_files("a1"), None, &Expected::Absent).expect(backend.name);
        for guide in ["a2", "a3"] {
            revision =
                put(&*rig.store, &rig.home, &model_files(guide), None, &Expected::At(revision)).expect(backend.name);
        }
        let old = revision.clone();
        rig.store.delete(&rig.home, &revision, NOW_MS).expect(backend.name);

        let mut revision =
            put(&*rig.store, &rig.home, &model_files("b1"), None, &Expected::Absent).expect(backend.name);
        for guide in ["b2", "b3"] {
            revision =
                put(&*rig.store, &rig.home, &model_files(guide), None, &Expected::At(revision)).expect(backend.name);
        }
        assert_ne!(revision, old, "{}: a revision of the deleted model names the new one", backend.name);
        let stale = put(&*rig.store, &rig.home, &model_files("c"), None, &Expected::At(old));
        assert!(matches!(stale, Err(Error::StaleModel { .. })), "{}: {stale:?}", backend.name);
    }
}

#[test]
fn test_model_store_two_writers_with_the_same_expectation_have_one_winner() {
    for backend in backends() {
        for rounds in 0..8 {
            let rig = (backend.make)();
            let base = put(&*rig.store, &rig.home, &model_files("base"), None, &Expected::Absent).expect(backend.name);
            let expectation = Expected::At(base);
            let start = Barrier::new(2);
            let results: Vec<Result<Revision, Error>> = thread::scope(|scope| {
                let handles: Vec<_> = ["left", "right"]
                    .into_iter()
                    .map(|guide| {
                        let (store, home, expected, start) = (&rig.store, &rig.home, &expectation, &start);
                        scope.spawn(move || {
                            let files = model_files(guide);
                            start.wait();
                            put(&**store, home, &files, None, expected)
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().expect("writer thread")).collect()
            });
            let winners = results.iter().filter(|r| r.is_ok()).count();
            assert_eq!(winners, 1, "{} round {rounds}: {results:?}", backend.name);
            for loser in results.iter().filter_map(|r| r.as_ref().err()) {
                assert!(matches!(loser, Error::StaleModel { .. } | Error::Locked { .. }), "{}: {loser}", backend.name);
            }
            let stored = get(&*rig.store, &rig.home).expect("stored");
            let winner = results.iter().find_map(|r| r.as_ref().ok()).expect("a winner");
            assert_eq!(&stored.revision, winner, "{}", backend.name);
        }
    }
}

#[test]
fn test_model_store_two_creators_have_one_winner() {
    for backend in backends() {
        for rounds in 0..8 {
            let rig = (backend.make)();
            let start = Barrier::new(2);
            let results: Vec<Result<Revision, Error>> = thread::scope(|scope| {
                let handles: Vec<_> = ["left", "right"]
                    .into_iter()
                    .map(|guide| {
                        let (store, home, start) = (&rig.store, &rig.home, &start);
                        scope.spawn(move || {
                            let files = model_files(guide);
                            start.wait();
                            put(&**store, home, &files, None, &Expected::Absent)
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().expect("creator thread")).collect()
            });
            assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "{} round {rounds}: {results:?}", backend.name);
            for loser in results.iter().filter_map(|r| r.as_ref().err()) {
                assert!(matches!(loser, Error::ModelExists(_) | Error::Locked { .. }), "{}: {loser}", backend.name);
            }
        }
    }
}

#[test]
fn test_model_store_invalid_models_are_refused_before_storing() {
    let bad_json = {
        let mut files = model_files("one");
        files.insert(".cel/cel.json".to_owned(), "{ not json".to_owned());
        files
    };
    let outside = {
        let mut files = model_files("one");
        files.insert("src/main.rs".to_owned(), "fn main() {}".to_owned());
        files
    };
    let traversal = {
        let mut files = model_files("one");
        files.insert(".cel/../escape".to_owned(), "x".to_owned());
        files
    };
    for backend in backends() {
        for (why, files) in [("bad json", &bad_json), ("outside .cel", &outside), ("traversal", &traversal)] {
            let rig = (backend.make)();
            let result = put(&*rig.store, &rig.home, files, None, &Expected::Absent);
            assert!(result.is_err(), "{}: {why} was accepted", backend.name);
            assert!(get(&*rig.store, &rig.home).is_none(), "{}: {why} left something behind", backend.name);
        }
    }
}

#[test]
fn test_model_store_branch_reads_the_current_model_of_any_branch() {
    for backend in backends().into_iter().filter(|b| b.caps.multi_branch) {
        let rig = (backend.make)();
        put(&*rig.store, &branch("main"), &model_files("main"), None, &Expected::Absent).expect(backend.name);
        let main = branch("main");
        let by_name = rig.store.read(&ModelAt::Branch(&main)).expect("read").expect("stored");
        assert_eq!(*by_name.files, model_files("main"), "{}", backend.name);
        assert!(rig.store.read(&ModelAt::Branch(&branch("other"))).expect("read").is_none(), "{}", backend.name);
    }
}

fn local_dir_rig() -> (Rig, PathBuf) {
    let rig = make_local_dir();
    let dir = rig.dir.clone().expect("local-dir has a directory");
    (rig, dir)
}

fn stored_version_dirs(branch_dir: &Path) -> Vec<String> {
    let mut found: Vec<String> = fs::read_dir(branch_dir)
        .expect("read dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with('v'))
        .collect();
    found.sort();
    found
}

#[test]
fn test_local_dir_refuses_a_symlink_planted_in_a_stored_model() {
    let (rig, dir) = local_dir_rig();
    put(&*rig.store, &rig.home, &model_files("one"), None, &Expected::Absent).expect("write");
    std::os::unix::fs::symlink("/etc/hostname", dir.join("branches/main/v1/.cel/planted")).expect("symlink");
    let result = rig.store.read(&ModelAt::Working { branch: &rig.home });
    assert!(matches!(result, Err(Error::UnsupportedEntry(_))), "{result:?}");
}

#[test]
fn test_local_dir_refuses_hostile_state_files() {
    let (rig, dir) = local_dir_rig();
    put(&*rig.store, &rig.home, &model_files("one"), None, &Expected::Absent).expect("write");
    let current = dir.join("branches/main/current.json");
    let good = fs::read_to_string(&current).expect("current");

    let hostile = [
        ("unknown field", good.replace("\"version\"", "\"extra\": 1, \"version\"")),
        ("not json", "nope".to_owned()),
        ("version zero", good.replace("\"version\": 1", "\"version\": 0")),
        ("huge", " ".repeat(200_000)),
    ];
    for (why, text) in hostile {
        fs::write(&current, text).expect("plant");
        let result = rig.store.read(&ModelAt::Working { branch: &rig.home });
        assert!(matches!(result, Err(Error::StoreLayout { .. })), "{why}: {result:?}");
    }

    fs::remove_file(&current).expect("remove");
    std::os::unix::fs::symlink("/etc/hostname", &current).expect("symlink");
    let result = rig.store.read(&ModelAt::Working { branch: &rig.home });
    assert!(matches!(result, Err(Error::StoreLayout { .. })), "symlinked current.json: {result:?}");
}

#[test]
fn test_local_dir_refuses_stray_entries_among_branches() {
    let (rig, dir) = local_dir_rig();
    put(&*rig.store, &rig.home, &model_files("one"), None, &Expected::Absent).expect("write");
    fs::write(dir.join("branches/stray.txt"), "x").expect("stray file");
    assert!(matches!(rig.store.branches(), Err(Error::StoreLayout { .. })));
    fs::remove_file(dir.join("branches/stray.txt")).expect("remove");
    std::os::unix::fs::symlink("/tmp", dir.join("branches/linked")).expect("symlink");
    assert!(matches!(rig.store.branches(), Err(Error::StoreLayout { .. })));
}

#[test]
fn test_local_dir_keeps_one_previous_version() {
    let (rig, dir) = local_dir_rig();
    let mut revision = put(&*rig.store, &rig.home, &model_files("v1"), None, &Expected::Absent).expect("write");
    for guide in ["v2", "v3", "v4"] {
        revision = put(&*rig.store, &rig.home, &model_files(guide), None, &Expected::At(revision)).expect("write");
    }
    assert_eq!(stored_version_dirs(&dir.join("branches/main")), ["v3", "v4"]);
}

#[test]
fn test_local_dir_lock_blocks_until_it_expires() {
    let (rig, dir) = local_dir_rig();
    let base = put(&*rig.store, &rig.home, &model_files("one"), None, &Expected::Absent).expect("write");
    let lock = dir.join("locks/main.lock");
    fs::create_dir_all(lock.parent().expect("parent")).expect("locks dir");
    fs::write(&lock, format!("{{\"expires_ms\": {}, \"token\": \"planted\"}}", NOW_MS + 1_000)).expect("plant lock");

    let held = put(&*rig.store, &rig.home, &model_files("two"), None, &Expected::At(base.clone()));
    assert!(matches!(held, Err(Error::Locked { expires_ms, .. }) if expires_ms == NOW_MS + 1_000), "{held:?}");
    assert_eq!(*get(&*rig.store, &rig.home).expect("stored").files, model_files("one"));

    let later = WriteRequest {
        branch: &rig.home,
        files: &model_files("two"),
        meta: None,
        expected: &Expected::At(base),
        merged_from: None,
        when_ms: NOW_MS + 1_000,
    };
    rig.store.write(&later).expect("an expired lock is taken over");
    assert!(!lock.exists(), "the lock is released after the write");
}

#[test]
fn test_local_dir_refuses_a_directory_that_is_not_a_store() {
    let (_project, repo) = scratch_git();
    let foreign = tempfile::tempdir().expect("temp dir");
    fs::write(foreign.path().join("notes.txt"), "mine").expect("file");
    let location = foreign.path().to_str().expect("utf8");
    let result = LocalDirStore::new(&repo, location, StoreConfig::default(), Services::system().expect("services"));
    assert!(matches!(result, Err(Error::StoreLayout { .. })), "{:?}", result.err());

    let wrong = tempfile::tempdir().expect("temp dir");
    fs::write(wrong.path().join("cel-store.json"), "{\"schema\": \"other\", \"version\": 1}").expect("marker");
    let result = LocalDirStore::new(
        &repo,
        wrong.path().to_str().expect("utf8"),
        StoreConfig::default(),
        Services::system().expect("services"),
    );
    assert!(matches!(result, Err(Error::StoreLayout { .. })), "{:?}", result.err());

    let empty = tempfile::tempdir().expect("temp dir");
    assert!(
        LocalDirStore::new(
            &repo,
            empty.path().to_str().expect("utf8"),
            StoreConfig::default(),
            Services::system().expect("services")
        )
        .is_ok()
    );
}

#[test]
fn test_local_dir_survives_reopening() {
    let (_project, repo) = scratch_git();
    let store_dir = tempfile::tempdir().expect("temp dir");
    let location = store_dir.path().to_str().expect("utf8");
    let first = LocalDirStore::new(&repo, location, StoreConfig::default(), Services::system().expect("services"))
        .expect("store");
    let revision = put(&first, &branch("main"), &model_files("one"), Some(&meta(3)), &Expected::Absent).expect("write");
    let reopened = LocalDirStore::new(&repo, location, StoreConfig::default(), Services::system().expect("services"))
        .expect("reopen");
    let stored = get(&reopened, &branch("main")).expect("stored");
    assert_eq!((stored.revision, stored.meta), (revision, Some(meta(3))));
}

#[test]
fn test_in_repo_lists_committed_branches_and_reads_any_revision() {
    let (dir, repo) = scratch_git();
    let git = |args: &[&str]| {
        let mut full = vec!["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"];
        full.extend_from_slice(args);
        run_git(dir.path(), &full, &GitConfig::default()).expect("git")
    };
    let store = InRepoStore::new(repo);
    let on = branch("main");
    put(&store, &on, &model_files("one"), None, &Expected::Absent).expect("write");
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "model"]);
    git(&["branch", "feature/x"]);
    git(&["branch", "Odd+Name"]);
    git(&["switch", "-q", "-c", "bare"]);
    git(&["rm", "-q", "-r", ".cel"]);
    git(&["commit", "-q", "-m", "no model"]);

    let listed: Vec<String> = store.branches().expect("branches").iter().map(ToString::to_string).collect();
    assert_eq!(listed, ["feature/x", "main"], "branches without a model or a valid name are left out");
    let old = store.read(&ModelAt::ProjectRev("main")).expect("read").expect("model at main");
    assert_eq!(*old.files, model_files("one"));
    assert!(store.read(&ModelAt::ProjectRev("bare")).expect("read").is_none());
    assert!(store.read(&ModelAt::ProjectRev("nonexistent-rev")).expect("read").is_none());
    let by_branch = store.read(&ModelAt::Branch(&branch("feature/x"))).expect("read").expect("model of feature/x");
    assert_eq!(by_branch.content, old.content);
    let asked = ModelAt::Revision { branch: &on, rev: &old.revision };
    assert!(matches!(store.read(&asked), Err(Error::UnsupportedModelAt { .. })));
    assert!(matches!(store.delete(&on, &old.revision, NOW_MS), Err(Error::ReadOnlyBranch { .. })));
}

#[test]
fn test_in_repo_refuses_to_write_through_a_symlinked_cel_dir() {
    let (dir, repo) = scratch_git();
    let outside = tempfile::tempdir().expect("temp dir");
    std::os::unix::fs::symlink(outside.path(), dir.path().join(".cel")).expect("symlink");
    let store = InRepoStore::new(repo);
    let result = put(&store, &branch("main"), &model_files("one"), None, &Expected::Absent);
    assert!(matches!(result, Err(Error::UnsafeCelDir(_))), "{result:?}");
    assert_eq!(fs::read_dir(outside.path()).expect("read").count(), 0, "nothing escaped");
}

#[test]
fn test_registry_builds_every_builtin_backend_from_a_spec() {
    let (_project, repo) = scratch_git();
    let store_dir = tempfile::tempdir().expect("temp dir");
    let remote = tempfile::tempdir().expect("temp dir");
    run_git(remote.path(), &["init", "-q", "--bare"], &GitConfig::default()).expect("bare");
    let clone = store_dir.path().join("clone");
    let registry = StoreRegistry::builtin();
    let spec = |text: String| text.parse::<StoreSpec>().expect("spec");
    let table = [
        (spec("in-repo".to_owned()), BackendId::IN_REPO),
        (spec(format!("local-dir:{}", store_dir.path().display())), BackendId::LOCAL_DIR),
        (spec("hidden-refs".to_owned()), BackendId::HIDDEN_REFS),
        (spec("hidden-refs:origin".to_owned()), BackendId::HIDDEN_REFS),
        (spec(format!("sidecar:{}", remote.path().display())), BackendId::SIDECAR),
    ];
    for (spec, backend) in table {
        let store = registry
            .open(
                &spec,
                repo.clone(),
                Some(clone.clone()),
                StoreConfig::default(),
                Services::system().expect("services"),
            )
            .expect("open");
        assert_eq!(store.backend(), backend);
    }
    let refused = ["local-dir", "hidden-refs:not a remote", "sidecar", "sidecar:relative/path"];
    for text in refused {
        let result = registry.open(
            &spec(text.to_owned()),
            repo.clone(),
            Some(clone.clone()),
            StoreConfig::default(),
            Services::system().expect("services"),
        );
        assert!(result.is_err(), "{text} was accepted");
    }
    let no_clone = registry.open(
        &spec(format!("sidecar:{}", remote.path().display())),
        repo,
        None,
        StoreConfig::default(),
        Services::system().expect("services"),
    );
    assert!(matches!(no_clone, Err(Error::InvalidStoreSpec { .. })), "a sidecar needs a working copy directory");
}

fn tight_rigs(limits: ModelLimits) -> Vec<(&'static str, Arc<dyn ModelStore>, Vec<tempfile::TempDir>)> {
    let config = StoreConfig { model_limits: limits, ..StoreConfig::default() };
    let mut rigs = Vec::new();
    for name in ["in-repo", "local-dir", "hidden-refs", "sidecar"] {
        let (project_dir, repo) = scratch_git();
        let extra = tempfile::tempdir().expect("temp dir");
        let spec = match name {
            "local-dir" => format!("local-dir:{}", extra.path().display()),
            "sidecar" => {
                run_git(extra.path(), &["init", "-q", "--bare", "-b", "main"], &GitConfig::default()).expect("bare");
                format!("sidecar:{}", extra.path().display())
            }
            other => other.to_owned(),
        };
        let clone = project_dir.path().join("sidecar-clone-elsewhere");
        let working_copy = (name == "sidecar")
            .then(|| tempfile::tempdir().expect("temp dir").keep().join(clone.file_name().expect("name")));
        let store = StoreRegistry::builtin()
            .open(
                &spec.parse::<StoreSpec>().expect("spec"),
                repo,
                working_copy,
                config.clone(),
                Services::system().expect("services"),
            )
            .expect("open");
        rigs.push((name, store, vec![project_dir, extra]));
    }
    rigs
}

#[test]
fn test_model_store_refuses_to_read_a_model_past_the_limits() {
    let model = model_files_with_elements("one");
    let deepest = model.keys().map(|path| path.matches('/').count()).max().expect("files");
    let total: u64 = model.values().map(|text| text.len() as u64).sum();
    let tight = [
        ("files", ModelLimits { max_files: model.len() - 1, ..ModelLimits::default() }),
        ("bytes", ModelLimits { max_bytes: total - 1, ..ModelLimits::default() }),
        ("directory levels", ModelLimits { max_depth: deepest - 1, ..ModelLimits::default() }),
    ];
    for (what, limits) in tight {
        for (name, store, _keep) in tight_rigs(limits) {
            let home = branch("main");
            // The write checks nothing of the sort: a model is refused when it is read back.
            put(&*store, &home, &model, None, &Expected::Absent).unwrap_or_else(|e| panic!("{name} {what}: {e}"));
            let result = store.read(&ModelAt::Working { branch: &home });
            assert!(
                matches!(&result, Err(Error::ModelTooLarge { what: got, .. }) if *got == what),
                "{name} {what}: {result:?}"
            );
        }
    }
    for (name, store, _keep) in tight_rigs(ModelLimits::default()) {
        let home = branch("main");
        put(&*store, &home, &model, None, &Expected::Absent).expect(name);
        assert!(store.read(&ModelAt::Working { branch: &home }).expect(name).is_some(), "{name}");
    }
}

#[test]
fn test_model_store_local_dir_stops_reading_a_hostile_tree() {
    let (rig, dir) = local_dir_rig();
    put(&*rig.store, &rig.home, &model_files("one"), None, &Expected::Absent).expect("write");
    let cel = dir.join("branches/main/v1/.cel");
    let big = cel.join("big.bin");
    let file = fs::File::create(&big).expect("create");
    file.set_len(100 * 1024 * 1024).expect("sparse file");
    let result = rig.store.read(&ModelAt::Working { branch: &rig.home });
    assert!(matches!(result, Err(Error::ModelTooLarge { what: "bytes", .. }) | Err(Error::NotUtf8(_))), "{result:?}");
    fs::remove_file(&big).expect("remove");

    let mut deep = cel.clone();
    for level in 0..64 {
        deep.push(format!("d{level}"));
    }
    fs::create_dir_all(&deep).expect("deep dirs");
    let result = rig.store.read(&ModelAt::Working { branch: &rig.home });
    assert!(matches!(result, Err(Error::ModelTooLarge { what: "directory levels", .. })), "{result:?}");
}

#[test]
fn test_in_repo_writes_only_the_checked_out_branch() {
    let rig = make_in_repo();
    let other = branch("other");
    let refused = put(&*rig.store, &other, &model_files("one"), None, &Expected::Absent);
    assert!(matches!(refused, Err(Error::ReadOnlyBranch { .. })), "{refused:?}");
    assert!(get(&*rig.store, &rig.home).is_none(), "nothing was written");
    put(&*rig.store, &rig.home, &model_files("one"), None, &Expected::Absent).expect("the checked-out branch");
}
