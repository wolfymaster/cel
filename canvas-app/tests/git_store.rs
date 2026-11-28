mod common;

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier};

use canvas_app::{
    AppConfig, CANVAS_FETCH_REFSPECS, Error, GitLayerStore, GitRepo, LayerOrigin, LayerRecord, LayerStore,
    LayerStoreKind, RepoConfig, RetireReason, validate_layer_name,
};
use canvas_core::{LifecycleEvent, LifecycleState, Model, Op, diff};
use common::*;

struct Repo {
    dir: tempfile::TempDir,
}

impl Repo {
    /// A repository on `main` with one commit holding `.canvas/` of `base_model()`.
    fn new() -> Self {
        let repo = Self { dir: tempfile::tempdir().expect("tempdir") };
        repo.git(&["init", "-q", "-b", "main"]);
        repo.write_canvas(&base_model());
        repo.commit("canvas");
        repo
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn run(&self, args: &[&str], input: Option<&[u8]>) -> String {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(self.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("git runs");
        if let Some(input) = input {
            child.stdin.take().expect("stdin").write_all(input).expect("write");
        }
        let output = child.wait_with_output().expect("wait");
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).expect("utf8").trim().to_owned()
    }

    fn git(&self, args: &[&str]) -> String {
        self.run(args, None)
    }

    fn write_canvas(&self, model: &Model) {
        let canvas = self.path().join(".canvas");
        if canvas.exists() {
            fs::remove_dir_all(&canvas).expect("clear");
        }
        for (path, text) in files_of(model) {
            let target = self.path().join(path);
            fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
            fs::write(target, text).expect("write");
        }
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", message]);
    }

    fn branch_with_node(&self, branch: &str, extra: &str) {
        self.git(&["checkout", "-q", "-b", branch]);
        let mut model = base_model();
        model.nodes.insert(id(extra), node(extra, "service", None, &[]));
        self.write_canvas(&model);
        self.commit(extra);
        self.git(&["checkout", "-q", "main"]);
    }

    fn repo(&self) -> GitRepo {
        GitRepo::new(self.path(), &AppConfig::default(), &RepoConfig::default()).expect("repo")
    }

    fn store(&self) -> GitLayerStore {
        GitLayerStore::new(self.repo())
    }

    fn rev(&self, rev: &str) -> String {
        self.git(&["rev-parse", "--verify", rev])
    }

    fn has_ref(&self, name: &str) -> bool {
        !self.git(&["for-each-ref", name]).is_empty()
    }

    /// Writes a commit whose tree holds `record_json` as `record.json` and points `refname` at it.
    fn plant(&self, refname: &str, record_json: &str) {
        let blob = self.run(&["hash-object", "-w", "--stdin"], Some(record_json.as_bytes()));
        let tree = self.run(&["mktree"], Some(format!("100644 blob {blob}\trecord.json\n").as_bytes()));
        let commit = self.git(&["commit-tree", &tree, "-m", "planted"]);
        self.git(&["update-ref", refname, &commit]);
    }
}

fn git_config() -> RepoConfig {
    RepoConfig { layer_store: LayerStoreKind::Store, ..RepoConfig::default() }
}

fn branch_record(name: &str) -> LayerRecord {
    LayerRecord { origin: LayerOrigin::Branch, ..fresh(name) }
}

fn fresh(name: &str) -> LayerRecord {
    LayerRecord {
        name: name.to_owned(),
        origin: LayerOrigin::Draft,
        state: LifecycleState::Drafting,
        changes: Default::default(),
        spec: None,
        spec_base: None,
        created_at: 1_700_000_000_000,
        updated_at: 1_700_000_000_000,
        narration: Default::default(),
        version: 0,
    }
}

/// A record with a change of every kind: a node added, one modified, an edge removed, a machine
/// modified.
fn busy(name: &str) -> LayerRecord {
    let base = base_model();
    let mut branch = base.clone();
    branch.nodes.insert(id("cache"), node("cache", "store", Some("api"), &["area:core"]));
    branch.nodes.get_mut(&id("db")).expect("db").notes = "now with notes".to_owned();
    branch.edges.remove(&id("e2"));
    branch.machines.insert(id("flow"), flow_chart(&["idle", "busy", "done"]));
    LayerRecord {
        state: LifecycleState::Proposed,
        changes: diff(&base, &branch),
        spec: Some("# Spec\n\nDo the thing.\n\nUnicode: caf\u{e9}\n".to_owned()),
        spec_base: Some("xxh3:000000000000002a".to_owned()),
        updated_at: 1_700_000_005_000,
        ..fresh(name)
    }
}

#[test]
fn test_put_round_trips_every_field() {
    let repo = Repo::new();
    let store = repo.store();
    let stored = store.put(busy("feat")).expect("put");
    assert_eq!(stored.version, 1);
    assert_eq!(stored.changes.len(), 4, "the fixture covers added, modified and removed elements");

    for reader in [&store, &repo.store()] {
        assert_eq!(reader.get("feat").expect("get"), Some(stored.clone()));
        assert_eq!(reader.list().expect("list").records, std::slice::from_ref(&stored));
    }
    let tree = repo.git(&["ls-tree", "--name-only", "refs/canvas/drafts/feat"]);
    assert_eq!(tree, "record.json\nspec.md");
    let record = repo.git(&["show", "refs/canvas/drafts/feat:record.json"]);
    assert!(record.contains("\"schema\": \"canvas.layer-record\"") && record.contains("\"version\": 1"), "{record}");
    assert_eq!(repo.git(&["show", "refs/canvas/drafts/feat:spec.md"]), stored.spec.expect("spec").trim_end());
}

#[test]
fn test_put_without_a_spec_stores_no_spec_file_and_dropping_it_removes_the_file() {
    let repo = Repo::new();
    let store = repo.store();
    let with = store.put(busy("feat")).expect("put");
    let without = store.put(LayerRecord { spec: None, ..with }).expect("put");
    assert_eq!(repo.git(&["ls-tree", "--name-only", "refs/canvas/drafts/feat"]), "record.json");
    assert_eq!(repo.store().get("feat").expect("get").expect("some").spec, None);
    assert_eq!(without.version, 2);
}

#[test]
fn test_put_follows_the_version_contract_and_a_rejected_write_changes_nothing() {
    let repo = Repo::new();
    let store = repo.store();
    assert!(matches!(store.put(LayerRecord { version: 3, ..fresh("a") }), Err(Error::UnknownLayer(n)) if n == "a"));
    assert!(!repo.has_ref("refs/canvas"), "an unknown-layer write creates nothing");

    let one = store.put(fresh("a")).expect("create");
    let tip = repo.rev("refs/canvas/drafts/a");
    assert!(matches!(store.put(fresh("a")), Err(Error::LayerExists(n)) if n == "a"));
    let two = store.put(LayerRecord { state: LifecycleState::Approved, ..one.clone() }).expect("update");
    assert_eq!(two.version, 2);
    let stale = store.put(LayerRecord { state: LifecycleState::Abandoned, ..one });
    assert!(matches!(stale, Err(Error::StaleVersion { expected: 1, actual: 2, .. })), "{stale:?}");
    assert_eq!(store.get("a").expect("get"), Some(two));
    assert_ne!(repo.rev("refs/canvas/drafts/a"), tip);
    assert!(matches!(store.put(fresh("bad name")), Err(Error::InvalidLayerName { .. })));
}

#[test]
fn test_put_adds_a_commit_on_top_of_the_old_one_instead_of_replacing_it() {
    let repo = Repo::new();
    let store = repo.store();
    let one = store.put(fresh("a")).expect("create");
    let first = repo.rev("refs/canvas/drafts/a");
    store.put(one).expect("update");
    assert_eq!(repo.rev("refs/canvas/drafts/a^"), first);
    assert_eq!(repo.git(&["rev-list", "--count", "refs/canvas/drafts/a"]), "2");
    let author = repo.git(&["log", "-1", "--format=%an <%ae> %at %cn %ct", "refs/canvas/drafts/a"]);
    assert_eq!(author, "canvas <canvas@localhost> 1700000000 canvas 1700000000", "fixed identity, injected date");
}

#[test]
fn test_put_two_stores_on_one_repository_cannot_overwrite_each_other() {
    let repo = Repo::new();
    let (first, second) = (repo.store(), repo.store());
    let created = first.put(fresh("a")).expect("create");
    assert!(matches!(second.put(fresh("a")), Err(Error::LayerExists(_))), "the other store sees the layer");

    let bumped = first.put(created.clone()).expect("first update");
    let tip = repo.rev("refs/canvas/drafts/a");
    let loser = second.put(LayerRecord { state: LifecycleState::Abandoned, ..created });
    assert!(matches!(loser, Err(Error::StaleVersion { expected: 1, actual: 2, .. })), "{loser:?}");
    assert_eq!(repo.rev("refs/canvas/drafts/a"), tip);
    assert_eq!(second.get("a").expect("get"), Some(bumped));
}

#[test]
fn test_put_concurrent_creates_have_exactly_one_winner() {
    let repo = Repo::new();
    let threads = 8;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|n| {
            let store = repo.store();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                store.put(LayerRecord { created_at: n as u64, ..fresh("race") })
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().expect("thread")).collect();
    let winners = results.iter().filter(|r| r.is_ok()).count();
    let exists = results.iter().filter(|r| matches!(r, Err(Error::LayerExists(_)))).count();
    assert_eq!((winners, exists), (1, threads - 1), "{results:?}");
    assert_eq!(repo.git(&["rev-list", "--count", "refs/canvas/drafts/race"]), "1");
}

#[test]
fn test_put_concurrent_updates_have_exactly_one_winner() {
    let repo = Repo::new();
    let created = repo.store().put(fresh("race")).expect("create");
    let threads = 8;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|n| {
            let store = repo.store();
            let barrier = barrier.clone();
            let based_on = created.clone();
            std::thread::spawn(move || {
                barrier.wait();
                store.put(LayerRecord { spec_base: Some(n.to_string()), ..based_on })
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().expect("thread")).collect();
    let winners = results.iter().filter(|r| r.is_ok()).count();
    let stale = results.iter().filter(|r| matches!(r, Err(Error::StaleVersion { .. }))).count();
    assert_eq!((winners, stale), (1, threads - 1), "{results:?}");
    assert_eq!(repo.git(&["rev-list", "--count", "refs/canvas/drafts/race"]), "2");
}

#[test]
fn test_remove_hides_the_layer_with_a_tombstone_and_a_later_create_continues_its_history() {
    let repo = Repo::new();
    let store = repo.store();
    let stored = store.put(busy("a")).expect("put");
    let live_tip = repo.rev("refs/canvas/drafts/a");
    assert_eq!(store.remove("a").expect("remove"), stored);
    assert!(store.get("a").expect("get").is_none());
    assert!(store.list().expect("list").records.is_empty());
    assert_eq!(repo.rev("refs/canvas/drafts/a^"), live_tip, "the tombstone sits on top of the history");
    assert!(matches!(store.remove("a"), Err(Error::UnknownLayer(n)) if n == "a"));
    assert!(matches!(store.remove("never"), Err(Error::UnknownLayer(_))));
    assert!(matches!(store.put(LayerRecord { version: 1, ..fresh("a") }), Err(Error::UnknownLayer(_))));

    let again = store.put(fresh("a")).expect("the name is free again");
    assert_eq!(again.version, stored.version + 1, "versions never restart after a removal");
    assert_eq!(repo.git(&["rev-list", "--count", "refs/canvas/drafts/a"]), "3", "history is continued, not restarted");
}

#[test]
fn test_put_origin_decides_the_namespace_whatever_branches_exist() {
    let repo = Repo::new();
    repo.branch_with_node("feat/x", "n1");
    let store = repo.store();
    store.put(branch_record("feat/x")).expect("branch layer");
    store.put(branch_record("nobranch")).expect("branch layer without a branch");
    store.put(fresh("main")).expect("draft named like a branch");
    store.put(fresh("idea")).expect("draft");
    assert_eq!(
        repo.git(&["for-each-ref", "--format=%(refname)", "refs/canvas/layers"]),
        "refs/canvas/layers/feat/x\nrefs/canvas/layers/nobranch"
    );
    assert_eq!(
        repo.git(&["for-each-ref", "--format=%(refname)", "refs/canvas/drafts"]),
        "refs/canvas/drafts/idea\nrefs/canvas/drafts/main"
    );

    repo.git(&["branch", "idea"]);
    let idea = store.get("idea").expect("get").expect("some");
    store.put(idea).expect("update");
    assert!(
        repo.has_ref("refs/canvas/drafts/idea") && !repo.has_ref("refs/canvas/layers/idea"),
        "a draft stays a draft"
    );
    assert_eq!(store.list().expect("list").records.len(), 4);
    assert_eq!(
        store.branch_layers().expect("branch layers").into_iter().collect::<Vec<_>>(),
        ["feat/x", "nobranch"],
        "only branch records are the watcher's"
    );
}

#[test]
fn test_put_a_name_never_has_records_in_both_namespaces() {
    let repo = Repo::new();
    let store = repo.store();
    store.put(fresh("x")).expect("draft");
    assert!(matches!(store.put(branch_record("x")), Err(Error::LayerExists(_))), "a live draft blocks it");

    store.remove("x").expect("remove the draft");
    store.put(branch_record("x")).expect("a branch layer may take a removed draft's name");
    assert!(repo.has_ref("refs/canvas/layers/x") && !repo.has_ref("refs/canvas/drafts/x"), "the tombstone moved over");
    assert_eq!(repo.git(&["rev-list", "--count", "refs/canvas/layers/x"]), "3");
    assert_eq!(store.get("x").expect("get").expect("some").origin, LayerOrigin::Branch);
}

#[test]
fn test_put_name_that_cannot_share_a_directory_is_refused_by_git_and_changes_nothing() {
    let repo = Repo::new();
    let store = repo.store();
    store.put(fresh("a")).expect("put");
    let refused = store.put(fresh("a/b"));
    assert!(matches!(refused, Err(Error::GitFailed { .. })), "{refused:?}");
    assert_eq!(store.get("a/b").expect("get"), None);
    assert_eq!(store.list().expect("list").records.len(), 1);
}

#[test]
fn test_get_records_of_an_unknown_schema_or_version_are_refused_and_not_guessed() {
    let repo = Repo::new();
    let store = repo.store();
    let cases = [
        ("other-schema", r#"{"schema": "something.else", "version": 1}"#),
        ("future", r#"{"schema": "canvas.layer-record", "version": 3, "anything": true}"#),
    ];
    for (name, json) in cases {
        repo.plant(&format!("refs/canvas/drafts/{name}"), json);
        let err = store.get(name).expect_err(name);
        assert!(matches!(err, Error::UnsupportedRecord { .. }), "{name}: {err:?}");
    }
    repo.plant("refs/canvas/drafts/garbage", "not json");
    assert!(matches!(store.get("garbage"), Err(Error::CorruptRecord { .. })));
    repo.plant(
        "refs/canvas/drafts/misnamed",
        r#"{"schema": "canvas.layer-record", "version": 1, "name": "other", "origin": "draft", "state": "drafting",
            "spec_base": null, "created_at": 0, "updated_at": 0, "record_version": 1, "changes": []}"#,
    );
    assert!(matches!(store.get("misnamed"), Err(Error::CorruptRecord { .. })));
    assert!(matches!(store.put(fresh("future")), Err(Error::UnsupportedRecord { .. })), "and is never overwritten");
    assert!(matches!(store.remove("future"), Err(Error::UnsupportedRecord { .. })), "nor removed");
}

#[test]
fn test_list_reports_unreadable_records_next_to_the_good_ones() {
    let repo = Repo::new();
    let store = repo.store();
    store.put(fresh("good")).expect("put");
    repo.plant("refs/canvas/drafts/future", r#"{"schema": "canvas.layer-record", "version": 3}"#);
    repo.plant("refs/canvas/drafts/garbage", "not json");
    repo.git(&["update-ref", "refs/canvas/remotes/origin/drafts/caf\u{e9}", "main"]);

    let listing = store.list().expect("one bad record does not fail the listing");
    assert_eq!(listing.records.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["good"]);
    let bad: Vec<_> = listing.unreadable.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(bad, ["caf\u{e9}", "future", "garbage"]);
    assert!(matches!(&listing.unreadable[0].1, Error::InvalidLayerName { .. }), "{:?}", listing.unreadable[0]);
    assert!(matches!(&listing.unreadable[1].1, Error::UnsupportedRecord { .. }));
    assert!(matches!(&listing.unreadable[2].1, Error::CorruptRecord { .. }));
}

/// A bare origin and two clones of it, the second one set up to fetch canvas refs.
fn origin_and_two_clones() -> (tempfile::TempDir, Repo, Repo) {
    let bare = tempfile::tempdir().expect("tempdir");
    let status =
        Command::new("git").args(["init", "-q", "--bare", "-b", "main"]).arg(bare.path()).status().expect("git");
    assert!(status.success());
    let (first, second) = (Repo::new(), Repo { dir: tempfile::tempdir().expect("tempdir") });
    first.git(&["remote", "add", "origin", bare.path().to_str().expect("utf8")]);
    first.git(&["push", "-q", "origin", "main"]);
    let status = Command::new("git").args(["clone", "-q"]).arg(bare.path()).arg(second.path()).status().expect("git");
    assert!(status.success());
    for refspec in CANVAS_FETCH_REFSPECS {
        second.git(&["config", "--add", "remote.origin.fetch", refspec]);
    }
    (bare, first, second)
}

#[test]
fn test_get_a_fresh_clone_reads_a_fetched_draft_and_writes_on_top_of_it() {
    let (_bare, first, second) = origin_and_two_clones();
    let written = first.store().put(busy("idea")).expect("put draft");
    first.git(&["push", "-q", "origin", "refs/canvas/drafts/idea"]);

    let store = second.store();
    assert_eq!(store.get("idea").expect("get"), None, "nothing before the fetch");
    second.repo().fetch(true).expect("fetch");
    assert_eq!(store.get("idea").expect("get"), Some(written.clone()));
    assert_eq!(store.list().expect("list").records, std::slice::from_ref(&written));
    assert!(!second.has_ref("refs/canvas/drafts"), "reading creates no local ref");

    let fetched = second.rev("refs/canvas/remotes/origin/drafts/idea");
    let updated = store.put(LayerRecord { state: LifecycleState::Approved, ..written }).expect("write");
    assert_eq!(second.rev("refs/canvas/drafts/idea^"), fetched, "the local ref continues the fetched history");
    assert_eq!(second.rev("refs/canvas/remotes/origin/drafts/idea"), fetched, "the fetched copy is untouched");
    assert_eq!(store.get("idea").expect("get"), Some(updated), "local wins over the fetched copy");

    second.repo().fetch(true).expect("fetch again");
    assert_eq!(second.rev("refs/canvas/drafts/idea^"), fetched, "a forced fetch never clobbers local state");
}

#[test]
fn test_remove_then_fetch_leaves_the_layer_gone() {
    let (_bare, first, second) = origin_and_two_clones();
    first.store().put(busy("idea")).expect("put draft");
    first.git(&["push", "-q", "origin", "refs/canvas/drafts/idea"]);
    let store = second.store();
    second.repo().fetch(true).expect("fetch");
    assert!(store.get("idea").expect("get").is_some());

    store.remove("idea").expect("remove a layer that only exists as a fetched copy");
    assert_eq!(store.get("idea").expect("get"), None);
    second.repo().fetch(true).expect("fetch again");
    assert_eq!(store.get("idea").expect("get"), None, "the fetch did not bring it back");
    assert!(store.list().expect("list").records.is_empty());
    assert!(second.has_ref("refs/canvas/remotes/origin/drafts/idea"), "fetched copies are never deleted");
}

#[test]
fn test_get_a_teammates_newer_work_shows_through_a_local_tombstone() {
    let (_bare, first, second) = origin_and_two_clones();
    let written = first.store().put(busy("idea")).expect("put draft");
    first.git(&["push", "-q", "origin", "refs/canvas/drafts/idea"]);
    let store = second.store();
    second.repo().fetch(true).expect("fetch");
    store.remove("idea").expect("remove");

    let newer = first.store().put(LayerRecord { state: LifecycleState::Approved, ..written }).expect("teammate writes");
    first.git(&["push", "-q", "origin", "refs/canvas/drafts/idea"]);
    second.repo().fetch(true).expect("fetch again");
    assert_eq!(store.get("idea").expect("get"), Some(newer.clone()), "newer work is not hidden by the tombstone");
    let listing = store.list().expect("list");
    assert_eq!(listing.records, std::slice::from_ref(&newer));
    assert_eq!(listing.resurfaced, ["idea"]);

    let mine = store.put(LayerRecord { state: LifecycleState::Implementing, ..newer }).expect("write on top of it");
    assert_eq!(store.get("idea").expect("get"), Some(mine));
    assert!(store.list().expect("list").resurfaced.is_empty(), "once taken over it is an ordinary layer");
}

#[test]
fn test_remove_a_fetched_draft_stays_removed_when_a_branch_of_the_name_comes_and_goes() {
    let (_bare, first, second) = origin_and_two_clones();
    first.store().put(busy("x")).expect("put draft");
    first.git(&["push", "-q", "origin", "refs/canvas/drafts/x"]);
    let store = second.store();
    second.repo().fetch(true).expect("fetch");
    store.remove("x").expect("remove the fetched draft");

    store.put(branch_record("x")).expect("a branch layer of the same name");
    assert_eq!(store.get("x").expect("get").expect("some").origin, LayerOrigin::Branch);
    store.prune_orphans(&Default::default()).expect("prune");
    assert_eq!(store.get("x").expect("get"), None, "the removed teammate draft does not come back");
    assert!(store.list().expect("list").records.is_empty());
}

#[test]
fn test_seed_from_remote_reads_a_fetched_branch_record_that_is_not_a_layer_of_its_own() {
    let (_bare, first, second) = origin_and_two_clones();
    first.branch_with_node("feat", "n1");
    let written = first.store().put(LayerRecord { state: LifecycleState::Proposed, ..branch_record("feat") });
    let written = written.expect("put");
    first.git(&["push", "-q", "origin", "feat", "refs/canvas/layers/feat"]);
    first.store().put(fresh("idea")).expect("put draft");

    let store = second.store();
    second.repo().fetch(true).expect("fetch");
    assert_eq!(store.get("feat").expect("get"), None, "a fetched branch record is not a layer");
    assert!(store.list().expect("list").records.is_empty());
    assert_eq!(store.seed_from_remote("feat").expect("seed"), Some(written));
    assert_eq!(store.seed_from_remote("nothing").expect("seed"), None);
    assert_eq!(store.seed_from_remote("bad name").expect("seed"), None);
}

#[test]
fn test_validate_layer_name_accepts_only_valid_ref_names_under_every_namespace() {
    let candidates = [
        "a",
        "feat/x",
        "a.b",
        "a_b-c",
        "1.2/3",
        "x.locked",
        "a.lock",
        "a..b",
        "a/.b",
        ".a",
        "a/",
        "a//b",
        "a.",
        "-a",
        "a b",
        "a~1",
        "a^",
        "a:b",
        "a?b",
        "a*b",
        "a[b",
        "a\\b",
        "a@{b}",
        "a@",
        "@",
        "HEAD",
        "refs/x",
        "UPPER/Case",
        "a/b/c/d",
        "caf\u{e9}",
        "a\tb",
    ];
    let mut accepted = 0;
    for name in candidates {
        if validate_layer_name(name).is_err() {
            continue;
        }
        accepted += 1;
        for prefix in ["layers", "drafts", "remotes/origin/layers", "remotes/origin/drafts"] {
            let refname = format!("refs/canvas/{prefix}/{name}");
            let status = Command::new("git").args(["check-ref-format", &refname]).status().expect("git");
            assert!(status.success(), "{refname}");
        }
    }
    assert!(accepted >= 10, "the table must keep exercising accepted names: {accepted}");
}

#[test]
fn test_live_repo_app_layer_state_survives_a_restart() {
    let repo = Repo::new();
    repo.branch_with_node("feature", "cache");
    let config = git_config;

    let (app, _watcher) = live_in_repo(repo.path(), config(), AppConfig::default()).expect("start");
    assert_eq!(app.layer("feature").expect("layer").state, LifecycleState::Drafting);
    app.create_layer("my-idea").expect("draft");
    app.apply_ops("my-idea", &[Op::AddNode { node: node("drafted", "service", None, &[]) }]).expect("edit");
    app.transition("feature", LifecycleEvent::Propose).expect("propose");
    let before = app.layers().expect("layers");
    assert_eq!(before.iter().find(|l| l.name == "feature").expect("feature").state, LifecycleState::Proposed);
    drop(app);

    let (app, _watcher) = live_in_repo(repo.path(), config(), AppConfig::default()).expect("restart");
    let after = app.layers().expect("layers");
    let state_of = |name: &str| after.iter().find(|l| l.name == name).map(|l| l.state);
    assert_eq!(state_of("feature"), Some(LifecycleState::Proposed), "the branch layer kept its state");
    assert_eq!(state_of("my-idea"), Some(LifecycleState::Drafting), "so did the draft");
    assert_eq!(app.diff("my-idea").expect("diff").len(), 1, "with the changes drafted in the app");
    assert!(app.is_editable("my-idea").expect("editable"));
    assert!(!app.is_editable("feature").expect("editable"), "a branch layer is read-only again");
    assert_eq!(after.len(), 2);
}

#[test]
fn test_live_repo_app_memory_store_forgets_layer_state_on_restart() {
    let repo = Repo::new();
    repo.branch_with_node("feature", "cache");
    let (app, _watcher) = live_in_repo(repo.path(), RepoConfig::default(), AppConfig::default()).expect("start");
    app.transition("feature", LifecycleEvent::Propose).expect("propose");
    drop(app);
    let (app, _watcher) = live_in_repo(repo.path(), RepoConfig::default(), AppConfig::default()).expect("restart");
    assert_eq!(app.layer("feature").expect("layer").state, LifecycleState::Drafting);
    assert!(!repo.has_ref("refs/canvas"));
}

#[test]
fn test_live_repo_app_drops_records_of_branches_gone_or_merged_while_stopped() {
    let repo = Repo::new();
    repo.branch_with_node("gone", "g1");
    repo.branch_with_node("merged", "m1");
    repo.branch_with_node("kept", "k1");
    let (app, _watcher) = live_in_repo(repo.path(), git_config(), AppConfig::default()).expect("start");
    app.create_layer("idea").expect("draft");
    assert_eq!(app.layers().expect("layers").len(), 4);
    drop(app);

    repo.git(&["branch", "-q", "-D", "gone"]);
    repo.git(&["merge", "-q", "--ff-only", "merged"]);
    let (app, watcher) = live_in_repo(repo.path(), git_config(), AppConfig::default()).expect("restart");
    let names: Vec<_> = app.layers().expect("layers").into_iter().map(|l| l.name).collect();
    assert_eq!(names, ["idea", "kept"]);
    let report = watcher.last_report().expect("report");
    assert_eq!(report.pruned, ["gone"]);
    assert_eq!(report.retired.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["merged"]);
    assert!(!repo.has_ref("refs/canvas/layers/gone"), "an orphaned record is deleted outright");
    assert!(repo.has_ref("refs/canvas/drafts/idea"), "a draft is never pruned");
}

/// Starts repo mode over `repo` on the git store and returns the app with its watcher.
fn start(repo: &Repo, config: RepoConfig) -> (canvas_app::LiveApp, canvas_app::RepoWatcher<canvas_app::SystemClock>) {
    live_in_repo(repo.path(), config, AppConfig::default()).expect("start")
}

fn drafted_layer_survives(repo: &Repo, name: &str) {
    let (app, mut watcher) = start(repo, git_config());
    app.create_layer(name).expect("draft");
    for round in 0..2 {
        let report = watcher.refresh(&app).expect("refresh");
        assert!(report.retired.is_empty() && report.pruned.is_empty(), "round {round}: {report:?}");
        assert!(app.is_editable(name).expect("the draft is still there and editable"));
    }
    drop((app, watcher));
    let (app, watcher) = start(repo, git_config());
    let report = watcher.last_report().expect("report");
    assert!(report.retired.is_empty() && report.pruned.is_empty(), "restart: {report:?}");
    assert!(app.is_editable(name).expect("still a draft after a restart"));
    assert!(repo.has_ref(&format!("refs/canvas/drafts/{name}")) && !repo.has_ref("refs/canvas/layers"));
}

#[test]
fn test_live_repo_app_a_draft_named_like_the_default_branch_survives_refresh() {
    drafted_layer_survives(&Repo::new(), "main");
}

#[test]
fn test_live_repo_app_a_draft_named_like_a_merged_branch_survives_refresh() {
    let repo = Repo::new();
    repo.branch_with_node("merged", "m1");
    repo.git(&["merge", "-q", "--ff-only", "merged"]);
    drafted_layer_survives(&repo, "merged");
}

#[test]
fn test_live_repo_app_a_draft_named_like_a_deleted_branch_survives_prune() {
    let repo = Repo::new();
    repo.branch_with_node("gone", "g1");
    let (app, _watcher) = start(&repo, git_config());
    assert_eq!(app.layers().expect("layers").len(), 1);
    drop(app);
    repo.git(&["branch", "-q", "-D", "gone"]);
    let (_app, watcher) = start(&repo, git_config());
    assert_eq!(watcher.last_report().expect("report").pruned, ["gone"]);
    drop(watcher);
    drafted_layer_survives(&repo, "gone");
}

#[test]
fn test_live_repo_app_a_draft_blocks_a_branch_of_its_name_and_survives_the_branch_going_away() {
    let repo = Repo::new();
    let (app, mut watcher) = start(&repo, git_config());
    app.create_layer("x").expect("draft");
    let before = app.layer("x").expect("layer");

    repo.branch_with_node("x", "n1");
    let report = watcher.refresh(&app).expect("refresh");
    assert_eq!(report.skipped, [("x".to_owned(), "a draft already uses this branch's name".to_owned())]);
    assert!(report.added.is_empty());
    assert_eq!(app.layer("x").expect("layer"), before, "the draft was not adopted");
    assert!(app.is_editable("x").expect("editable"));
    assert!(watcher.refresh(&app).expect("refresh").skipped.is_empty(), "reported once");

    repo.git(&["branch", "-q", "-D", "x"]);
    let report = watcher.refresh(&app).expect("refresh");
    assert!(report.retired.is_empty() && report.pruned.is_empty(), "{report:?}");
    assert_eq!(app.layer("x").expect("layer"), before);
    assert!(repo.has_ref("refs/canvas/drafts/x") && !repo.has_ref("refs/canvas/layers"));
}

#[test]
fn test_live_repo_app_a_remote_branch_layer_retires_when_include_remote_is_turned_off() {
    let repo = Repo::new();
    repo.branch_with_node("feat", "n1");
    repo.git(&["update-ref", "refs/remotes/origin/feat", "feat"]);
    repo.git(&["branch", "-q", "-D", "feat"]);
    let with_remote = || RepoConfig { include_remote: true, ..git_config() };

    let (app, _watcher) = start(&repo, with_remote());
    assert!(!app.is_editable("origin/feat").expect("layer"), "a branch layer refuses edits");
    drop(app);
    let (app, _watcher) = start(&repo, with_remote());
    assert!(!app.is_editable("origin/feat").expect("layer"), "and still does after a restart");
    drop(app);

    let (app, watcher) = start(&repo, git_config());
    let report = watcher.last_report().expect("report");
    assert_eq!(report.retired, [("origin/feat".to_owned(), RetireReason::Disabled)]);
    assert!(app.layers().expect("layers").is_empty());
    assert!(!repo.has_ref("refs/canvas/layers"), "nothing is left behind");
}

#[test]
fn test_live_repo_app_a_fresh_clone_starts_a_remote_layer_from_the_teammates_record() {
    let (_bare, first, second) = origin_and_two_clones();
    first.branch_with_node("feat", "n1");
    first.git(&["push", "-q", "origin", "feat"]);
    let (app, _watcher) = start(&first, git_config());
    app.transition("feat", LifecycleEvent::Propose).expect("propose");
    drop(app);
    first.git(&["push", "-q", "origin", "refs/canvas/layers/feat"]);

    second.repo().fetch(true).expect("fetch");
    let remote = || RepoConfig { include_remote: true, ..git_config() };
    let (app, _watcher) = start(&second, remote());
    let layers = app.layers().expect("layers");
    assert_eq!(layers.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), ["origin/feat"], "no stray `feat`");
    assert_eq!(layers[0].state, LifecycleState::Proposed, "the teammate's lifecycle state");
    assert!(!layers[0].editable);
    drop(app);

    // Checking the branch out makes the local one the layer and the remote one redundant.
    second.git(&["checkout", "-q", "feat"]);
    let (app, watcher) = start(&second, remote());
    let report = watcher.last_report().expect("report");
    assert_eq!(report.retired, [("origin/feat".to_owned(), RetireReason::SameAsLocalBranch)]);
    assert_eq!(app.layer("feat").expect("layer").state, LifecycleState::Proposed);
    assert_eq!(app.layers().expect("layers").len(), 1);
}

#[test]
fn test_live_repo_app_progress_on_a_remote_layer_follows_the_branch_when_it_is_checked_out() {
    let (_bare, first, second) = origin_and_two_clones();
    first.branch_with_node("feat", "n1");
    first.git(&["push", "-q", "origin", "feat"]);
    let (app, _watcher) = start(&first, git_config());
    app.transition("feat", LifecycleEvent::Propose).expect("propose");
    drop(app);
    first.git(&["push", "-q", "origin", "refs/canvas/layers/feat"]);

    second.repo().fetch(true).expect("fetch");
    let remote = || RepoConfig { include_remote: true, ..git_config() };
    let (app, _watcher) = start(&second, remote());
    assert_eq!(app.transition("origin/feat", LifecycleEvent::Reject).expect("local step"), LifecycleState::Drafting);
    drop(app);

    second.git(&["checkout", "-q", "feat"]);
    let (app, _watcher) = start(&second, remote());
    assert_eq!(app.layer("feat").expect("layer").state, LifecycleState::Drafting, "the local step is not lost");
}

#[test]
fn test_live_repo_app_warns_once_about_an_unreadable_layer_record() {
    let repo = Repo::new();
    let (app, mut watcher) = start(&repo, git_config());
    app.create_layer("good").expect("draft");
    repo.plant("refs/canvas/drafts/future", r#"{"schema": "canvas.layer-record", "version": 3}"#);

    let report = watcher.refresh(&app).expect("refresh");
    assert_eq!(report.warnings.len(), 1, "{report:?}");
    assert!(report.warnings[0].contains("future") && report.warnings[0].contains("version 3"), "{report:?}");
    assert!(watcher.refresh(&app).expect("refresh").warnings.is_empty());
    assert_eq!(app.layers().expect("layers").len(), 1, "the good layer is still served");
    assert_eq!(app.unreadable_layers().expect("unreadable")[0].0, "future");
}

#[test]
fn test_live_repo_app_a_spec_stays_fresh_across_a_restart_until_the_base_changes() {
    let repo = Repo::new();
    let (app, _watcher) = start(&repo, git_config());
    app.create_layer("idea").expect("draft");
    app.apply_ops("idea", &[Op::AddNode { node: node("drafted", "service", None, &[]) }]).expect("edit");
    app.generate_spec("idea").expect("spec");
    assert!(app.layer("idea").expect("layer").has_spec);
    drop(app);

    let (app, _watcher) = start(&repo, git_config());
    assert!(app.layer("idea").expect("layer").has_spec, "an identical base keeps the spec fresh");
    assert!(app.spec("idea").expect("spec").is_some());
    drop(app);

    let mut model = base_model();
    model.nodes.insert(id("extra"), node("extra", "service", None, &[]));
    repo.write_canvas(&model);
    repo.commit("base moved");
    let (app, _watcher) = start(&repo, git_config());
    assert!(!app.layer("idea").expect("layer").has_spec, "a different base makes it stale");
}

#[test]
fn test_fetch_cancelled_returns_promptly_and_leaves_no_child() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let repo = Repo::new();
    let pid_file = repo.path().join(".git/hang.pid");
    let script = repo.path().join(".git/hang.sh");
    fs::write(&script, format!("#!/bin/sh\necho $$ > {}\nexec sleep 30\n", pid_file.display())).expect("script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
    repo.git(&["remote", "add", "origin", repo.path().to_str().expect("utf8")]);
    repo.git(&["config", "remote.origin.uploadpack", script.to_str().expect("utf8")]);
    let git = repo.repo();

    let cancel = git.cancel_handle();
    let tripper = {
        let pid_file = pid_file.clone();
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !pid_file.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            cancel.cancel();
        })
    };
    let started = Instant::now();
    let err = git.fetch(true).expect_err("cancelled");
    tripper.join().expect("tripper");
    assert!(matches!(err, Error::Extract(canvas_extract::Error::Cancelled { .. })), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(8), "took {:?}", started.elapsed());

    let pid = fs::read_to_string(&pid_file).expect("pid").trim().to_owned();
    let gone = |pid: &str| match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat.rsplit(')').next().is_some_and(|rest| rest.trim_start().starts_with('Z')),
        Err(_) => true,
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while !gone(&pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(gone(&pid), "the fetch child {pid} survived");
    assert!(matches!(git.fetch(true), Err(Error::Extract(canvas_extract::Error::Cancelled { .. }))), "stays cancelled");
}

#[test]
fn test_live_repo_app_a_cancelled_refresh_stops_before_touching_the_app() {
    let repo = Repo::new();
    repo.branch_with_node("feat", "n1");
    let (app, mut watcher) = live_in_repo(repo.path(), RepoConfig::default(), AppConfig::default()).expect("start");
    repo.branch_with_node("late", "n2");
    watcher.cancel_handle().cancel();
    let err = watcher.refresh(&app).expect_err("cancelled");
    assert!(matches!(err, Error::Extract(canvas_extract::Error::Cancelled { .. })), "{err:?}");
    let names: Vec<String> = app.layers().expect("layers").into_iter().map(|l| l.name).collect();
    assert_eq!(names, ["feat"], "nothing was installed after the cancel");
}

#[test]
fn test_live_repo_app_reports_once_a_removed_layer_that_a_teammates_newer_work_brought_back() {
    let (_bare, first, second) = origin_and_two_clones();
    let written = first.store().put(busy("idea")).expect("put draft");
    first.git(&["push", "-q", "origin", "refs/canvas/drafts/idea"]);
    second.repo().fetch(true).expect("fetch");
    let (app, mut watcher) = start(&second, git_config());
    app.remove_layer("idea").expect("remove");
    assert!(app.layers().expect("layers").is_empty());

    first.store().put(LayerRecord { state: LifecycleState::Approved, ..written }).expect("teammate writes");
    first.git(&["push", "-q", "origin", "refs/canvas/drafts/idea"]);
    second.repo().fetch(true).expect("fetch again");
    let report = watcher.refresh(&app).expect("refresh");
    let warned: Vec<_> = report.warnings.iter().filter(|w| w.contains("idea")).collect();
    assert_eq!(warned.len(), 1, "{report:?}");
    assert!(warned[0].contains("removed here") && warned[0].contains("newer work"), "{warned:?}");
    assert_eq!(app.layer("idea").expect("layer").state, LifecycleState::Approved);
    assert!(watcher.refresh(&app).expect("refresh").warnings.is_empty(), "reported once");
}

#[test]
fn test_remove_branch_refuses_a_draft_and_removes_nothing() {
    let repo = Repo::new();
    let store = repo.store();
    store.put(fresh("idea")).expect("draft");
    store.put(branch_record("feat")).expect("branch layer");

    assert!(matches!(store.remove_branch("idea"), Err(Error::LayerExists(n)) if n == "idea"));
    assert!(store.get("idea").expect("get").is_some(), "the draft is untouched");
    assert!(matches!(store.remove_branch("nothing"), Err(Error::UnknownLayer(_))));
    assert_eq!(store.remove_branch("feat").expect("branch").name, "feat");
    assert_eq!(store.get("feat").expect("get"), None);
}

#[test]
fn test_remove_branch_does_not_tombstone_a_draft_created_after_the_branch_layer_went() {
    let repo = Repo::new();
    let store = repo.store();
    store.put(branch_record("x")).expect("branch layer");
    store.remove("x").expect("the branch layer goes");
    let draft = store.put(fresh("x")).expect("a draft takes the name");

    assert!(matches!(store.remove_branch("x"), Err(Error::LayerExists(_))));
    assert_eq!(store.get("x").expect("get"), Some(draft));
}

#[test]
fn test_two_apps_over_one_git_store_both_land_their_annotations() {
    use canvas_app::{Anchor, AnnotationKind, AnnotationSeverity, App, NeverMerged, NewAnnotation};

    let repo = Repo::new();
    // Entropy is random in production; counting generators need distinct seeds to not collide.
    let open = |seed: u8| {
        let app = App::new(
            Arc::new(repo.store()),
            Arc::new(NeverMerged),
            FakeClock::default(),
            CountingEntropy(seed),
            AppConfig::default(),
        )
        .expect("app");
        app.set_base(base_model()).expect("base");
        app
    };
    let (first, second) = (open(0), open(100));
    first.create_layer("l").expect("create");
    let barrier = Barrier::new(2);
    std::thread::scope(|scope| {
        for (app, text) in [(&first, "from first"), (&second, "from second")] {
            let barrier = &barrier;
            scope.spawn(move || {
                let note = NewAnnotation {
                    anchor: Anchor::Layer,
                    kind: AnnotationKind::Note,
                    severity: AnnotationSeverity::Info,
                    text: text.to_owned(),
                    author: "agent".to_owned(),
                };
                barrier.wait();
                app.annotate("l", note).expect("lands, retrying a lost race");
            });
        }
    });
    let mut texts: Vec<String> =
        open(200).narration("l").expect("read").annotations.into_iter().map(|a| a.annotation.text).collect();
    texts.sort();
    assert_eq!(texts, ["from first", "from second"]);
}
