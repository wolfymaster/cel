mod common;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cel_app::{
    App, AppChange, AppConfig, Branch, CelRefKind, Error, FactSource, GitRepo, InMemoryLayerStore, InRepoStore,
    LayerListing, LayerRecord, LayerStore, Pruned, RefreshReport, RepoConfig, RepoWatcher, RetireReason,
    WORKING_TREE_LAYER,
};
use cel_core::{LifecycleEvent, LifecycleState, Model, Op};
use common::*;

const TRUNK_MANIFEST: &str = r#"{"format_version": 1, "project": {"name": "demo", "default_branch": "trunk"}}"#;
const PLAIN_MANIFEST: &str = r#"{"format_version": 1, "project": {"name": "demo"}}"#;

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    /// A repository on `branch` whose first commit holds `.cel/` for `base_model()`.
    fn new(branch: &str, manifest: Option<&str>) -> Self {
        let fixture = Self { dir: tempfile::tempdir().expect("tempdir") };
        fixture.git(&["init", "-q", "-b", branch]);
        fixture.write_cel(&base_model(), manifest);
        fixture.commit("cel");
        fixture
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    /// A clone of the repository at `origin`, which already holds a model.
    fn cloned_from(origin: &Path) -> Self {
        let fixture = Self { dir: tempfile::tempdir().expect("tempdir") };
        let status =
            Command::new("git").args(["clone", "-q"]).arg(origin).arg(fixture.path()).status().expect("git runs");
        assert!(status.success(), "clone");
        fixture
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(self.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).expect("utf8").trim().to_owned()
    }

    fn write_cel(&self, model: &Model, manifest: Option<&str>) {
        let cel = self.path().join(".cel");
        if cel.exists() {
            fs::remove_dir_all(&cel).expect("clear");
        }
        let mut files = files_of(model);
        if let Some(manifest) = manifest {
            files.insert(".cel/cel.json".to_owned(), manifest.to_owned());
        }
        for (path, text) in files {
            let target = self.path().join(path);
            fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
            fs::write(target, text).expect("write");
        }
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", message]);
    }

    /// Creates `branch` from the current commit, adds `extra` to the model and commits there,
    /// then returns to `back_to`.
    fn branch_with_node(&self, branch: &str, extra: &str, back_to: &str) {
        self.git(&["checkout", "-q", "-b", branch]);
        self.commit_node(extra);
        self.git(&["checkout", "-q", back_to]);
    }

    fn commit_node(&self, extra: &str) {
        let mut model = base_model();
        model.nodes.insert(id(extra), node(extra, "service", None, &[]));
        self.write_cel(&model, None);
        self.commit(extra);
    }
}

/// A store whose writes fail on demand, standing for a transient store error.
struct FlakyStore {
    inner: InMemoryLayerStore,
    failing: AtomicBool,
}

impl LayerStore for FlakyStore {
    fn get(&self, name: &str) -> Result<Option<LayerRecord>, Error> {
        self.inner.get(name)
    }

    fn list(&self) -> Result<LayerListing, Error> {
        self.inner.list()
    }

    fn put(&self, record: LayerRecord) -> Result<LayerRecord, Error> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(Error::Store("disk on fire".into()));
        }
        self.inner.put(record)
    }

    fn remove(&self, name: &str) -> Result<LayerRecord, Error> {
        self.inner.remove(name)
    }

    fn remove_seen(&self, seen: &LayerRecord) -> Result<LayerRecord, Error> {
        self.inner.remove_seen(seen)
    }

    fn remove_branch(&self, name: &str) -> Result<LayerRecord, Error> {
        self.inner.remove_branch(name)
    }

    fn branch_layers(&self) -> Result<std::collections::BTreeSet<String>, Error> {
        self.inner.branch_layers()
    }

    fn prune_orphans(&self, keep: &std::collections::BTreeSet<String>) -> Result<Pruned, Error> {
        self.inner.prune_orphans(keep)
    }

    fn seed_from_remote(&self, source: &str) -> Result<Option<LayerRecord>, Error> {
        self.inner.seed_from_remote(source)
    }
}

struct Rig {
    fixture: Fixture,
    store: Arc<FlakyStore>,
    app: TestApp,
    repo: GitRepo,
    watcher: RepoWatcher<FakeClock>,
    clock: FakeClock,
}

impl Rig {
    fn new(fixture: Fixture, repo_config: RepoConfig) -> Self {
        let config = AppConfig::default();
        let repo = GitRepo::new(fixture.path(), &config, &repo_config).expect("repo");
        let clock = FakeClock::default();
        clock.set(1_000);
        let watcher =
            RepoWatcher::new(repo.clone(), Arc::new(InRepoStore::new(repo.clone())), repo_config, clock.clone())
                .expect("watcher");
        let store = Arc::new(FlakyStore { inner: InMemoryLayerStore::new(), failing: AtomicBool::new(false) });
        let shared: Arc<dyn LayerStore> = store.clone();
        let app = App::new(shared, Arc::new(watcher.facts()), clock.clone(), CountingEntropy(0), config).expect("app");
        Self { fixture, store, app, repo, watcher, clock }
    }

    fn set_store_failing(&self, failing: bool) {
        self.store.failing.store(failing, Ordering::SeqCst);
    }

    fn refresh(&mut self) -> RefreshReport {
        self.watcher.refresh(&self.app).expect("refresh")
    }

    /// How many times a `.cel/` tree was read from git rather than the cache.
    fn tree_reads(&self) -> u64 {
        self.repo.uncached_reads()
    }

    fn layer_names(&self) -> Vec<String> {
        self.app.layers().expect("layers").into_iter().map(|l| l.name).collect()
    }
}

fn open(fixture: &Fixture, repo_config: &RepoConfig) -> GitRepo {
    GitRepo::new(fixture.path(), &AppConfig::default(), repo_config).expect("repo")
}

#[test]
fn test_default_branch_resolves_each_fallback_in_order() {
    let fixture = Fixture::new("main", None);
    fixture.git(&["branch", "trunk"]);
    fixture.git(&["branch", "master"]);
    let repo = open(&fixture, &RepoConfig::default());

    assert_eq!(repo.default_branch(None, None).expect("main"), "main");
    assert_eq!(repo.default_branch(Some("trunk"), None).expect("manifest"), "trunk");
    assert_eq!(repo.default_branch(Some("trunk"), Some("master")).expect("override beats manifest"), "master");

    fixture.git(&["update-ref", "refs/remotes/origin/trunk", "HEAD"]);
    fixture.git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/trunk"]);
    assert_eq!(repo.default_branch(None, None).expect("origin/HEAD beats main"), "trunk");
    assert_eq!(repo.default_branch(Some("master"), None).expect("manifest beats origin/HEAD"), "master");
}

#[test]
fn test_default_branch_falls_back_to_master_and_then_fails() {
    let master = Fixture::new("master", None);
    assert_eq!(open(&master, &RepoConfig::default()).default_branch(None, None).expect("master"), "master");

    let other = Fixture::new("dev", None);
    let repo = open(&other, &RepoConfig::default());
    assert!(matches!(repo.default_branch(None, None), Err(Error::NoDefaultBranch)));
    assert!(matches!(repo.default_branch(None, Some("nope")), Err(Error::BranchNotFound(name)) if name == "nope"));
    assert!(matches!(repo.default_branch(Some("nope"), None), Err(Error::BranchNotFound(_))));
    assert!(matches!(repo.default_branch(None, Some("--all")), Err(Error::InvalidRev { .. })));
}

#[test]
fn test_repo_new_rejects_non_repositories_and_bad_config() {
    let plain = tempfile::tempdir().expect("tempdir");
    let config = AppConfig::default();
    let repo_config = RepoConfig::default();
    assert!(matches!(GitRepo::new(plain.path(), &config, &repo_config), Err(Error::InvalidRepo { .. })));
    assert!(matches!(
        GitRepo::new(&plain.path().join("missing"), &config, &repo_config),
        Err(Error::InvalidRepo { .. })
    ));
    let zero_cache = RepoConfig { read_cache_entries: 0, ..RepoConfig::default() };
    assert!(matches!(GitRepo::new(plain.path(), &config, &zero_cache), Err(Error::InvalidConfig(_))));
}

#[test]
fn test_repo_config_validate_rejects_unusable_values() {
    assert!(RepoConfig::default().validate().is_ok());
    let bad = [
        RepoConfig { poll_interval: Duration::ZERO, ..RepoConfig::default() },
        RepoConfig { read_cache_entries: 0, ..RepoConfig::default() },
        RepoConfig { default_branch: Some(" ".to_owned()), ..RepoConfig::default() },
        RepoConfig { default_branch: Some("-x".to_owned()), ..RepoConfig::default() },
        RepoConfig { fetch_interval: Some(Duration::ZERO), ..RepoConfig::default() },
        RepoConfig { fetch_timeout: Duration::ZERO, ..RepoConfig::default() },
    ];
    for config in bad {
        assert!(matches!(config.validate(), Err(Error::InvalidConfig(_))), "{config:?}");
    }
}

#[test]
fn test_branches_lists_local_and_optionally_remote_without_head() {
    let fixture = Fixture::new("main", None);
    fixture.git(&["branch", "feat/x"]);
    fixture.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    fixture.git(&["update-ref", "refs/remotes/origin/other", "HEAD"]);
    fixture.git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
    let repo = open(&fixture, &RepoConfig::default());
    let names = |branches: Vec<Branch>| branches.into_iter().map(|b| b.name).collect::<Vec<_>>();

    assert_eq!(names(repo.branches(false).expect("local").branches), ["feat/x", "main"]);
    let all = repo.branches(true).expect("all");
    assert_eq!(names(all.branches.clone()), ["feat/x", "main", "origin/main", "origin/other"]);
    assert_eq!(all.branches.iter().filter(|b| b.is_remote).count(), 2);
    assert!(all.unreadable.is_empty());
}

#[test]
fn test_cel_tree_is_none_without_cel_and_equal_for_equal_content() {
    let fixture = Fixture::new("main", None);
    fixture.git(&["checkout", "-q", "-b", "bare"]);
    fixture.git(&["rm", "-rq", ".cel"]);
    fixture.commit("remove");
    fixture.git(&["checkout", "-q", "-b", "same", "main"]);
    fixture.commit("empty commit");
    let repo = open(&fixture, &RepoConfig::default());

    assert_eq!(repo.cel_tree("bare").expect("bare"), None);
    let main = repo.cel_tree("main").expect("main").expect("tree");
    assert_eq!(repo.cel_tree("same").expect("same"), Some(main));
    assert!(matches!(repo.cel_tree("--all"), Err(Error::InvalidRev { .. })));
}

#[test]
fn test_read_cel_batches_files_with_newlines_and_non_ascii_text() {
    let fixture = Fixture::new("main", Some(PLAIN_MANIFEST));
    let guide = "# Guide \u{e9}\u{1f980}\n\n\nsecond paragraph\n";
    fs::write(fixture.path().join(".cel/guide.md"), guide).expect("write");
    fs::write(fixture.path().join(".cel/empty.txt"), "").expect("write");
    fixture.commit("guide");
    let repo = open(&fixture, &RepoConfig::default());
    let tree = repo.cel_tree("main").expect("tree").expect("some");

    let files = repo.read_cel(&tree).expect("read");
    assert_eq!(files[".cel/guide.md"], guide);
    assert_eq!(files[".cel/empty.txt"], "");
    assert_eq!(files[".cel/cel.json"], PLAIN_MANIFEST);
    for (path, text) in files_of(&base_model()) {
        assert_eq!(files[&path], text, "{path}");
    }
}

#[test]
fn test_read_cel_caches_by_tree_hash_and_evicts_the_oldest() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("one", "n1", "main");
    fixture.branch_with_node("two", "n2", "main");
    let repo = open(&fixture, &RepoConfig { read_cache_entries: 1, ..RepoConfig::default() });
    let tree = |rev: &str| repo.cel_tree(rev).expect("tree").expect("some");
    let (main, one) = (tree("main"), tree("one"));

    repo.read_cel(&main).expect("read");
    repo.read_cel(&main).expect("cached");
    assert_eq!(repo.uncached_reads(), 1);
    repo.read_cel(&one).expect("evicts main");
    repo.read_cel(&main).expect("re-read");
    assert_eq!(repo.uncached_reads(), 3);
}

#[test]
fn test_read_cel_refuses_symlinks() {
    let fixture = Fixture::new("main", None);
    std::os::unix::fs::symlink("/etc/passwd", fixture.path().join(".cel/nodes/evil.json")).expect("symlink");
    fixture.commit("symlink");
    let repo = open(&fixture, &RepoConfig::default());
    let tree = repo.cel_tree("main").expect("tree").expect("some");

    let err = repo.read_cel(&tree).expect_err("refused");
    assert!(matches!(&err, Error::UnsupportedEntry(path) if path == ".cel/nodes/evil.json"), "{err:?}");
}

#[test]
fn test_is_ancestor_answers_true_false_and_errors_on_unknown_revs() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("feat", "n1", "main");
    let repo = open(&fixture, &RepoConfig::default());

    assert!(repo.is_ancestor("main", "feat").expect("main is behind feat"));
    assert!(!repo.is_ancestor("feat", "main").expect("feat is ahead"));
    assert!(matches!(repo.is_ancestor("nope", "main"), Err(Error::GitFailed { code: Some(128), .. })));
    assert!(matches!(repo.is_ancestor("--all", "main"), Err(Error::InvalidRev { .. })));
}

#[test]
fn test_refresh_makes_only_branches_with_a_different_cel_layers() {
    let fixture = Fixture::new("main", None);
    fixture.git(&["branch", "same"]);
    fixture.branch_with_node("feat", "cache", "main");
    let mut rig = Rig::new(fixture, RepoConfig::default());

    let report = rig.refresh();
    assert!(report.base_changed);
    assert_eq!(report.added, ["feat"]);
    assert!(report.retired.is_empty() && report.skipped.is_empty());
    assert_eq!(rig.layer_names(), ["feat"]);
    assert_eq!(rig.app.base(), base_model());
    assert_eq!(rig.app.layer("feat").expect("layer").change_count, 1);
}

#[test]
fn test_refresh_updates_changed_layers_and_rereads_only_changed_trees() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("a", "n-a", "main");
    fixture.branch_with_node("b", "n-b", "main");
    let mut rig = Rig::new(fixture, RepoConfig::default());
    rig.refresh();
    let reads = rig.tree_reads();
    assert_eq!(reads, 3, "base and two layers");

    let quiet = rig.refresh();
    assert_eq!(quiet, RefreshReport::default());
    assert_eq!(rig.tree_reads(), reads, "nothing moved, nothing re-read");

    let mut events = rig.app.subscribe();
    let before = rig.app.layer("a").expect("a").version;
    rig.fixture.git(&["checkout", "-q", "a"]);
    rig.fixture.commit_node("n-a2");
    rig.fixture.git(&["checkout", "-q", "main"]);
    let report = rig.refresh();
    assert_eq!(report.updated, ["a"]);
    assert!(report.added.is_empty() && report.retired.is_empty());
    assert_eq!(rig.tree_reads(), reads + 1, "only the moved branch was read");
    assert!(rig.app.layer("a").expect("a").version > before);
    let event = events.try_recv().expect("event");
    assert_eq!((event.layer.as_deref(), event.change), (Some("a"), AppChange::LayerReplaced));
}

#[test]
fn test_refresh_retires_merged_deleted_and_converged_layers() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("merged", "n1", "main");
    fixture.branch_with_node("gone", "n2", "main");
    fixture.branch_with_node("converges", "n3", "main");
    let mut rig = Rig::new(fixture, RepoConfig::default());
    rig.refresh();
    assert_eq!(rig.layer_names(), ["converges", "gone", "merged"]);
    let mut events = rig.app.subscribe();

    rig.fixture.git(&["merge", "-q", "--no-ff", "-m", "merge", "merged"]);
    rig.fixture.git(&["branch", "-q", "-D", "gone"]);
    rig.fixture.git(&["checkout", "-q", "converges"]);
    let mut main_now = base_model();
    main_now.nodes.insert(id("n1"), node("n1", "service", None, &[]));
    rig.fixture.write_cel(&main_now, None);
    rig.fixture.commit("converge on main");
    rig.fixture.git(&["checkout", "-q", "main"]);

    let report = rig.refresh();
    assert!(report.base_changed, "the merge brought n1 into main");
    let mut retired = report.retired.clone();
    retired.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        retired,
        [
            ("converges".to_owned(), RetireReason::SameAsBase),
            ("gone".to_owned(), RetireReason::Deleted),
            ("merged".to_owned(), RetireReason::Merged),
        ]
    );
    assert!(rig.layer_names().is_empty());
    let removed = std::iter::from_fn(|| events.try_recv().ok()).filter(|e| e.change == AppChange::LayerRemoved).count();
    assert_eq!(removed, 3);
}

#[test]
fn test_refresh_retires_a_layer_whose_branch_lost_its_cel() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("feat", "n1", "main");
    let mut rig = Rig::new(fixture, RepoConfig::default());
    rig.refresh();

    rig.fixture.git(&["checkout", "-q", "feat"]);
    rig.fixture.git(&["rm", "-rq", ".cel"]);
    rig.fixture.commit("drop cel");
    rig.fixture.git(&["checkout", "-q", "main"]);

    let report = rig.refresh();
    assert_eq!(report.retired, [("feat".to_owned(), RetireReason::NoCel)]);
}

#[test]
fn test_refresh_rediffs_layers_when_the_base_moves() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("feat", "cache", "main");
    let mut rig = Rig::new(fixture, RepoConfig::default());
    rig.refresh();
    let reads = rig.tree_reads();
    assert_eq!(rig.app.layer("feat").expect("layer").change_count, 1);

    rig.fixture.commit_node("extra");
    let report = rig.refresh();
    assert!(report.base_changed);
    assert_eq!(report.updated, ["feat"], "against the new base the layer also removes `extra`");
    assert_eq!(rig.app.layer("feat").expect("layer").change_count, 2);
    assert_eq!(rig.tree_reads(), reads + 1, "only the new base was read");
}

#[test]
fn test_refresh_skips_a_broken_branch_and_keeps_its_previous_layer() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("feat", "n1", "main");
    let mut rig = Rig::new(fixture, RepoConfig::default());
    rig.refresh();
    let kept = rig.app.diff("feat").expect("diff");
    rig.fixture.branch_with_node("fresh", "n2", "main");

    for branch in ["feat", "fresh"] {
        rig.fixture.git(&["checkout", "-q", branch]);
        fs::write(rig.fixture.path().join(".cel/nodes/broken.json"), "{ nope").expect("write");
        rig.fixture.commit("break");
    }
    rig.fixture.git(&["checkout", "-q", "main"]);
    rig.fixture.branch_with_node("ok", "n3", "main");

    let report = rig.refresh();
    let skipped: Vec<_> = report.skipped.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(skipped, ["feat", "fresh"]);
    assert_eq!(report.added, ["ok"]);
    assert_eq!(rig.app.diff("feat").expect("kept"), kept);

    let again = rig.refresh();
    assert!(again.skipped.is_empty(), "a known failure is reported once: {again:?}");
}

#[test]
fn test_refresh_skips_branches_that_cannot_be_layer_names() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("feat@x", "n1", "main");
    fixture.git(&["update-ref", "refs/heads/HEAD", "main"]);
    let mut rig = Rig::new(fixture, RepoConfig::default());

    let report = rig.refresh();
    assert!(report.added.is_empty());
    let skipped: Vec<_> = report.skipped.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(skipped, ["HEAD", "feat@x"]);
    assert!(rig.refresh().skipped.is_empty());
}

#[test]
fn test_refresh_fails_and_leaves_the_app_untouched_when_the_base_is_unreadable() {
    let fixture = Fixture::new("main", None);
    fs::write(fixture.path().join(".cel/nodes/broken.json"), "{ nope").expect("write");
    fixture.commit("break");
    let mut rig = Rig::new(fixture, RepoConfig::default());
    let mut events = rig.app.subscribe();

    let err = rig.watcher.refresh(&rig.app).expect_err("broken base");
    assert!(matches!(err, Error::BaseSource(_)), "{err:?}");
    assert!(rig.app.base().nodes.is_empty());
    assert!(events.try_recv().is_err());
    assert!(rig.watcher.manifest().is_none());
}

#[test]
fn test_refresh_fails_when_the_base_cel_contains_a_symlink() {
    let fixture = Fixture::new("main", None);
    std::os::unix::fs::symlink("/etc/passwd", fixture.path().join(".cel/nodes/evil.json")).expect("symlink");
    fixture.commit("symlink");
    let mut rig = Rig::new(fixture, RepoConfig::default());

    let err = rig.watcher.refresh(&rig.app).expect_err("refused");
    let Error::BaseSource(inner) = err else { panic!("{err:?}") };
    assert!(matches!(*inner, Error::UnsupportedEntry(_)));
}

#[test]
fn test_refresh_warns_about_legacy_bases_and_exposes_the_manifest() {
    let legacy = Fixture::new("main", None);
    let mut rig = Rig::new(legacy, RepoConfig::default());
    let report = rig.refresh();
    assert!(report.warnings.iter().any(|w| w.starts_with("main: ") && w.contains("legacy")), "{report:?}");
    assert!(rig.watcher.manifest().is_none());

    let modern = Fixture::new("main", Some(PLAIN_MANIFEST));
    let mut rig = Rig::new(modern, RepoConfig::default());
    let report = rig.refresh();
    assert!(report.warnings.is_empty());
    assert_eq!(rig.watcher.manifest().expect("manifest").project().name, "demo");
}

#[test]
fn test_refresh_follows_the_manifest_default_branch() {
    let fixture = Fixture::new("main", Some(TRUNK_MANIFEST));
    fixture.git(&["checkout", "-q", "-b", "trunk"]);
    let mut model = base_model();
    model.nodes.insert(id("only-on-trunk"), node("only-on-trunk", "service", None, &[]));
    fixture.write_cel(&model, Some(TRUNK_MANIFEST));
    fixture.commit("trunk");
    fixture.git(&["checkout", "-q", "main"]);
    let mut rig = Rig::new(fixture, RepoConfig::default());

    rig.refresh();
    assert_eq!(rig.app.base(), model, "main's manifest sent the base to trunk");
    assert!(rig.layer_names().is_empty(), "main is behind trunk, so it is no layer");
    let quiet = rig.refresh();
    assert_eq!(quiet, RefreshReport::default(), "the choice is stable");
}

#[test]
fn test_refresh_honours_the_default_branch_override() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("trunk", "t1", "main");
    let config = RepoConfig { default_branch: Some("trunk".to_owned()), ..RepoConfig::default() };
    let mut rig = Rig::new(fixture, config);

    rig.refresh();
    assert!(rig.app.base().nodes.contains_key(&id("t1")));
}

fn remote_fixture() -> Fixture {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("local", "n1", "main");
    fixture.git(&["update-ref", "refs/remotes/origin/feat", "local"]);
    fixture
}

#[test]
fn test_refresh_includes_remote_branches_only_when_asked() {
    let config = RepoConfig { include_remote: true, ..RepoConfig::default() };
    let mut without = Rig::new(remote_fixture(), RepoConfig::default());
    without.refresh();
    assert_eq!(without.layer_names(), ["local"]);

    let mut with = Rig::new(remote_fixture(), config);
    with.refresh();
    assert_eq!(with.layer_names(), ["local", "origin/feat"]);
}

#[test]
fn test_refresh_exposes_the_working_tree_as_a_layer_when_enabled() {
    let fixture = Fixture::new("main", None);
    let mut rig = Rig::new(fixture, RepoConfig { include_working_tree: true, ..RepoConfig::default() });
    assert!(rig.refresh().added.is_empty(), "a clean tree equals the base");

    let mut edited = base_model();
    edited.nodes.insert(id("wip"), node("wip", "service", None, &[]));
    rig.fixture.write_cel(&edited, None);
    let report = rig.refresh();
    assert_eq!(report.added, [WORKING_TREE_LAYER]);
    assert!(!rig.app.is_editable(WORKING_TREE_LAYER).expect("known"));

    rig.fixture.write_cel(&base_model(), None);
    let report = rig.refresh();
    assert_eq!(report.retired, [(WORKING_TREE_LAYER.to_owned(), RetireReason::SameAsBase)]);
}

#[test]
fn test_refresh_ignores_the_working_tree_when_disabled() {
    let fixture = Fixture::new("main", None);
    let mut rig = Rig::new(fixture, RepoConfig::default());
    let mut edited = base_model();
    edited.nodes.insert(id("wip"), node("wip", "service", None, &[]));
    rig.fixture.write_cel(&edited, None);
    rig.refresh();
    assert!(rig.layer_names().is_empty());
}

#[test]
fn test_due_follows_the_injected_clock() {
    let fixture = Fixture::new("main", None);
    let mut rig = Rig::new(fixture, RepoConfig { poll_interval: Duration::from_secs(2), ..RepoConfig::default() });
    assert!(rig.watcher.due(), "never refreshed");
    rig.refresh();
    assert!(!rig.watcher.due());
    rig.clock.set(2_999);
    assert!(!rig.watcher.due());
    rig.clock.set(3_000);
    assert!(rig.watcher.due());
    rig.refresh();
    assert!(!rig.watcher.due(), "the interval counts from the last refresh");
}

#[test]
fn test_git_facts_reports_ancestry_of_the_default_branch() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("feat", "n1", "main");
    let mut rig = Rig::new(fixture, RepoConfig::default());
    let facts = rig.watcher.facts();
    assert!(matches!(facts.head_is_ancestor_of_main("feat"), Err(Error::NoDefaultBranch)));

    rig.refresh();
    assert!(!facts.head_is_ancestor_of_main("feat").expect("ahead"));
    assert!(matches!(facts.head_is_ancestor_of_main("nope"), Err(Error::BranchNotFound(_))));

    rig.fixture.git(&["merge", "-q", "--no-ff", "-m", "merge", "feat"]);
    assert!(facts.head_is_ancestor_of_main("feat").expect("merged"));
}

#[test]
fn test_drafted_layer_in_repo_mode_takes_steps_without_a_branch() {
    let fixture = Fixture::new("main", None);
    let mut rig = Rig::new(fixture, RepoConfig::default());
    rig.refresh();

    rig.app.create_layer("mine").expect("create");
    assert_eq!(rig.app.valid_events("mine").expect("events"), [LifecycleEvent::Propose, LifecycleEvent::Abandon]);
    assert_eq!(rig.app.transition("mine", LifecycleEvent::Propose).expect("propose"), LifecycleState::Proposed);
}

#[test]
fn test_repo_layers_refuse_edits_in_every_editable_state() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("feat", "n1", "main");
    let mut rig = Rig::new(fixture, RepoConfig::default());
    rig.refresh();

    assert!(!rig.app.is_editable("feat").expect("known"));
    assert!(!rig.app.layer("feat").expect("layer").editable);
    let op = Op::AddNode { node: node("extra", "service", None, &[]) };
    let err = rig.app.apply_ops("feat", &[op]).expect_err("read-only");
    assert!(matches!(err, Error::BranchLayerNotEditable { .. }), "{err:?}");
    assert_eq!(err.to_string(), "layer feat is read from a branch: edits arrive by committing to the branch");

    rig.app.create_layer("mine").expect("create");
    assert!(rig.app.is_editable("mine").expect("known"), "app-made layers stay editable");
}

#[test]
fn test_live_repo_app_loads_base_and_layers_on_startup() {
    let fixture = Fixture::new("main", Some(PLAIN_MANIFEST));
    fixture.branch_with_node("feat", "n1", "main");
    let (app, watcher) =
        live_in_repo(fixture.path(), RepoConfig::default(), AppConfig::default()).expect("live repo app");

    assert_eq!(app.base().nodes.len(), base_model().nodes.len());
    assert_eq!(app.layers().expect("layers").len(), 1);
    assert!(watcher.manifest().is_some());
    assert!(!watcher.due());
}

#[test]
fn test_live_repo_app_rejects_a_directory_that_is_not_a_repository() {
    let plain = tempfile::tempdir().expect("tempdir");
    let err = live_in_repo(plain.path(), RepoConfig::default(), AppConfig::default()).map(drop).expect_err("not git");
    assert!(matches!(err, Error::InvalidRepo { .. }));
}

#[test]
fn test_refresh_fails_loudly_when_manifests_name_each_other() {
    let fixture = Fixture::new("main", Some(TRUNK_MANIFEST));
    fixture.git(&["checkout", "-q", "-b", "trunk"]);
    fixture.write_cel(
        &base_model(),
        Some(r#"{"format_version": 1, "project": {"name": "demo", "default_branch": "main"}}"#),
    );
    fixture.commit("trunk points back");
    fixture.git(&["checkout", "-q", "main"]);
    let mut rig = Rig::new(fixture, RepoConfig::default());
    let mut events = rig.app.subscribe();

    for _ in 0..2 {
        let err = rig.watcher.refresh(&rig.app).expect_err("cycle");
        assert!(matches!(&err, Error::DefaultBranchCycle(chain) if chain == "main -> trunk -> main"), "{err:?}");
    }
    assert!(events.try_recv().is_err(), "the app is untouched");
    assert!(rig.watcher.last_report().is_none());
}

#[test]
fn test_refresh_retries_a_layer_the_store_refused_without_the_branch_moving() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("feat", "n1", "main");
    let mut rig = Rig::new(fixture, RepoConfig::default());

    rig.set_store_failing(true);
    let report = rig.refresh();
    assert_eq!(report.skipped.len(), 1);
    assert!(rig.layer_names().is_empty());

    rig.set_store_failing(false);
    let report = rig.refresh();
    assert_eq!(report.added, ["feat"]);
    assert_eq!(rig.watcher.last_report(), Some(&report));
}

#[test]
fn test_refresh_retries_a_layer_left_stale_by_a_failed_rediff() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("feat", "cache", "main");
    let mut rig = Rig::new(fixture, RepoConfig::default());
    rig.refresh();

    rig.fixture.commit_node("extra");
    rig.set_store_failing(true);
    let report = rig.refresh();
    assert!(report.base_changed);
    assert_eq!(report.stale.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["feat"]);
    assert_eq!(rig.app.layer("feat").expect("layer").change_count, 1, "still diffed against the old base");

    rig.set_store_failing(false);
    let report = rig.refresh();
    assert!(!report.base_changed && report.stale.is_empty());
    assert_eq!(report.updated, ["feat"]);
    assert_eq!(rig.app.layer("feat").expect("layer").change_count, 2);
    assert_eq!(rig.refresh(), RefreshReport::default());
}

#[test]
fn test_refresh_a_remote_branch_at_its_local_branchs_commit_is_not_a_layer() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("feat", "n1", "main");
    fixture.git(&["update-ref", "refs/remotes/origin/feat", "feat"]);
    let mut rig = Rig::new(fixture, RepoConfig { include_remote: true, ..RepoConfig::default() });

    let report = rig.refresh();
    assert_eq!(rig.layer_names(), ["feat"]);
    assert_eq!(report.added, ["feat"]);
    assert!(report.skipped.is_empty() && report.retired.is_empty(), "{report:?}");
    assert_eq!(rig.refresh(), RefreshReport::default());
}

#[test]
fn test_refresh_a_remote_branch_that_differs_from_its_local_branch_is_a_layer_too() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("feat", "n1", "main");
    fixture.branch_with_node("theirs", "n2", "main");
    fixture.git(&["update-ref", "refs/remotes/origin/feat", "theirs"]);
    let mut rig = Rig::new(fixture, RepoConfig { include_remote: true, ..RepoConfig::default() });

    // Neither commit contains the other: both are layers, the remote one shows what origin has.
    let report = rig.refresh();
    assert_eq!(rig.layer_names(), ["feat", "origin/feat", "theirs"]);
    assert_eq!(report.added, ["feat", "theirs", "origin/feat"]);

    // Pushing the local commits makes them equal again, and the remote layer retires.
    rig.fixture.git(&["update-ref", "refs/remotes/origin/feat", "feat"]);
    let report = rig.refresh();
    assert_eq!(report.retired, [("origin/feat".to_owned(), RetireReason::SameAsLocalBranch)]);
    assert_eq!(rig.layer_names(), ["feat", "theirs"]);
}

#[test]
fn test_refresh_a_remote_branch_behind_its_local_branch_is_not_a_layer() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("feat", "n1", "main");
    fixture.git(&["update-ref", "refs/remotes/origin/feat", "feat"]);
    let mut rig = Rig::new(fixture, RepoConfig { include_remote: true, ..RepoConfig::default() });
    rig.refresh();

    // The local branch moves ahead of origin: origin's commit is an ancestor, so it adds nothing.
    rig.fixture.git(&["checkout", "-q", "feat"]);
    rig.fixture.commit_node("n2");
    rig.fixture.git(&["checkout", "-q", "main"]);
    let report = rig.refresh();
    assert_eq!(rig.layer_names(), ["feat"]);
    assert_eq!(report.updated, ["feat"]);
    assert!(report.added.is_empty() && report.skipped.is_empty() && report.retired.is_empty(), "{report:?}");
}

#[test]
fn test_refresh_a_local_branch_named_like_a_remote_one_does_not_hide_it() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("origin/feat", "n1", "main");
    fixture.branch_with_node("other", "n2", "main");
    fixture.git(&["update-ref", "refs/remotes/origin/feat", "other"]);
    let mut rig = Rig::new(fixture, RepoConfig { include_remote: true, ..RepoConfig::default() });

    let report = rig.refresh();
    assert_eq!(rig.layer_names(), ["origin/feat", "other", "remotes/origin/feat"]);
    assert!(report.skipped.is_empty(), "{report:?}");
    assert!(rig.refresh().skipped.is_empty());
    let remote = rig.repo.branch_commit("remotes/origin/feat").expect("lookup");
    assert_eq!(remote, Some(rig.fixture.git(&["rev-parse", "other"])), "the facts follow the remote branch");
}

#[test]
fn test_refresh_skips_a_branch_whose_name_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt;

    let fixture = Fixture::new("main", None);
    let name = std::ffi::OsStr::from_bytes(b"refs/heads/bad\xff");
    let status = Command::new("git")
        .arg("-C")
        .arg(fixture.path())
        .arg("update-ref")
        .arg(name)
        .arg("HEAD")
        .status()
        .expect("git runs");
    if !status.success() {
        return;
    }
    fixture.branch_with_node("feat", "n1", "main");
    let mut rig = Rig::new(fixture, RepoConfig::default());

    let report = rig.refresh();
    assert_eq!(report.added, ["feat"]);
    assert_eq!(report.skipped.len(), 1);
    assert!(report.skipped[0].1.contains("UTF-8"));
    assert!(rig.refresh().skipped.is_empty());
}

#[test]
fn test_refresh_sweeps_failures_of_branches_that_disappeared() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("feat", "n1", "main");
    fixture.git(&["checkout", "-q", "feat"]);
    fs::write(fixture.path().join(".cel/nodes/broken.json"), "{ nope").expect("write");
    fixture.commit("break");
    fixture.git(&["checkout", "-q", "main"]);
    let mut rig = Rig::new(fixture, RepoConfig::default());
    assert_eq!(rig.refresh().skipped.len(), 1);

    rig.fixture.git(&["branch", "-q", "-D", "feat"]);
    rig.refresh();
    rig.fixture.git(&["checkout", "-q", "-b", "feat", "main"]);
    rig.fixture.git(&["checkout", "-q", "feat"]);
    fs::write(rig.fixture.path().join(".cel/nodes/broken.json"), "{ nope").expect("write");
    rig.fixture.commit("break again");
    rig.fixture.git(&["checkout", "-q", "main"]);
    assert_eq!(rig.refresh().skipped.len(), 1, "a recreated branch is judged afresh");
}

#[test]
fn test_refresh_treats_a_default_branch_without_cel_as_an_empty_base() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fixture = Fixture { dir };
    fixture.git(&["init", "-q", "-b", "main"]);
    fs::write(fixture.path().join("README"), "hi").expect("write");
    fixture.commit("init");
    fixture.branch_with_node("adopt", "n1", "main");
    let mut rig = Rig::new(fixture, RepoConfig::default());

    let report = rig.refresh();
    assert!(report.base_changed);
    assert!(report.warnings.iter().any(|w| w.starts_with("main: ") && w.contains("empty")), "{report:?}");
    assert!(rig.app.base().nodes.is_empty());
    assert_eq!(report.added, ["adopt"]);
    assert_eq!(rig.refresh(), RefreshReport::default());

    rig.fixture.write_cel(&base_model(), None);
    rig.fixture.commit("adopt cel");
    let report = rig.refresh();
    assert!(report.base_changed);
    assert_eq!(rig.app.base(), base_model());
}

#[test]
fn test_live_repo_app_starts_on_a_default_branch_without_cel() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fixture = Fixture { dir };
    fixture.git(&["init", "-q", "-b", "main"]);
    fs::write(fixture.path().join("README"), "hi").expect("write");
    fixture.commit("init");
    let (app, watcher) =
        live_in_repo(fixture.path(), RepoConfig::default(), AppConfig::default()).expect("live repo app");

    assert!(app.base().nodes.is_empty());
    let report = watcher.last_report().expect("startup report");
    assert!(!report.warnings.is_empty());
}

fn source_fixture() -> Fixture {
    let fixture = Fixture::new("main", None);
    fs::create_dir_all(fixture.path().join("src/deep")).expect("mkdir");
    fs::write(fixture.path().join("src/a.ts"), "export const a = 1;\n\nline\n").expect("write");
    fs::write(fixture.path().join("src/deep/b.ts"), "\u{e9}\u{1f980}").expect("write");
    fs::write(fixture.path().join("src/raw.bin"), [0xff, 0xfe, 0x00, b'\n', 0x80]).expect("write");
    fs::write(fixture.path().join("-rf.ts"), "dash").expect("write");
    fs::write(fixture.path().join("with\nnewline.ts"), "nl").expect("write");
    std::os::unix::fs::symlink("a.ts", fixture.path().join("src/link.ts")).expect("symlink");
    fixture.commit("sources");
    fixture
}

#[test]
fn test_list_tree_lists_recursively_with_modes_and_honours_pathspecs() {
    let fixture = source_fixture();
    let repo = open(&fixture, &RepoConfig::default());

    let all = repo.list_tree("main", &[]).expect("all").entries;
    let paths: Vec<_> = all.iter().map(|e| e.path.as_str()).collect();
    assert!(paths.contains(&"src/deep/b.ts") && paths.contains(&".cel/nodes/api.json"), "{paths:?}");
    let link = all.iter().find(|e| e.path == "src/link.ts").expect("link listed, not refused");
    assert_eq!((link.mode.as_str(), link.is_regular_file()), ("120000", false));

    let src = repo.list_tree("main", &["src"]).expect("src").entries;
    let paths: Vec<_> = src.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths, ["src/a.ts", "src/deep/b.ts", "src/link.ts", "src/raw.bin"]);
    let dashed = repo.list_tree("main", &["-rf.ts"]).expect("dashed").entries;
    assert_eq!(dashed.len(), 1, "a path that looks like an option is still a path");
    assert!(repo.list_tree("main", &["nope"]).expect("none").entries.is_empty());
}

#[test]
fn test_list_tree_rejects_bad_revs_and_paths() {
    let repo = open(&source_fixture(), &RepoConfig::default());
    assert!(matches!(repo.list_tree("--all", &[]), Err(Error::InvalidRev { .. })));
    assert!(matches!(repo.list_tree("main", &["../x"]), Err(Error::InvalidPath { .. })));
    assert!(matches!(repo.list_tree("main", &["/etc"]), Err(Error::InvalidPath { .. })));
    assert!(matches!(repo.list_tree("nope", &[]), Err(Error::GitFailed { .. })));
}

#[test]
fn test_read_blobs_returns_bytes_and_none_for_everything_that_is_not_a_blob() {
    let fixture = source_fixture();
    let repo = open(&fixture, &RepoConfig::default());
    let ask = |paths: &[&str]| paths.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();

    let blobs = repo
        .read_blobs(
            "main",
            &ask(&["src/a.ts", "src/deep/b.ts", "src/raw.bin", "-rf.ts", "src/deep", "missing.ts", "src/a.ts"]),
        )
        .expect("read");
    assert_eq!(blobs.len(), 6, "duplicates collapse");
    assert_eq!(blobs["src/a.ts"].as_deref(), Some(&b"export const a = 1;\n\nline\n"[..]));
    assert_eq!(blobs["src/deep/b.ts"].as_deref(), Some("\u{e9}\u{1f980}".as_bytes()));
    assert_eq!(blobs["src/raw.bin"].as_deref(), Some(&[0xff, 0xfe, 0x00, b'\n', 0x80][..]));
    assert_eq!(blobs["-rf.ts"].as_deref(), Some(&b"dash"[..]));
    assert_eq!(blobs["src/deep"], None, "a directory is not a blob");
    assert_eq!(blobs["missing.ts"], None);
}

#[test]
fn test_read_blobs_reads_the_commit_asked_for_and_fails_on_bad_input() {
    let fixture = source_fixture();
    let first = fixture.git(&["rev-parse", "HEAD"]);
    fs::write(fixture.path().join("src/a.ts"), "changed").expect("write");
    fixture.commit("change");
    let repo = open(&fixture, &RepoConfig::default());
    let path = vec!["src/a.ts".to_owned()];

    assert_eq!(repo.read_blobs(&first, &path).expect("old")["src/a.ts"].as_deref().map(<[u8]>::len), Some(26));
    assert_eq!(repo.read_blobs("HEAD", &path).expect("new")["src/a.ts"].as_deref(), Some(&b"changed"[..]));
    assert!(matches!(repo.read_blobs("nope", &path), Err(Error::GitFailed { .. })), "no silent all-None");
    assert!(matches!(repo.read_blobs("--all", &path), Err(Error::InvalidRev { .. })));
    assert!(matches!(repo.read_blobs("HEAD", &["a/../b".to_owned()]), Err(Error::InvalidPath { .. })));
    assert!(repo.read_blobs("HEAD", &[]).expect("empty").is_empty());
}

#[test]
fn test_list_tree_isolates_a_path_that_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt;

    let fixture = source_fixture();
    let bad = fixture.path().join(std::ffi::OsStr::from_bytes(b"src/bad\xff.ts"));
    if fs::write(&bad, "x").is_err() {
        return;
    }
    fixture.commit("bad name");
    let repo = open(&fixture, &RepoConfig::default());

    let listing = repo.list_tree("main", &["src"]).expect("one bad path does not fail the listing");
    assert_eq!(listing.unreadable, [b"src/bad\xff.ts".to_vec()]);
    assert!(listing.entries.iter().any(|e| e.path == "src/a.ts"));
    let tree = repo.cel_tree("main").expect("tree").expect("some");
    assert!(repo.read_cel(&tree).is_ok(), "paths outside .cel do not matter to it");
}

#[test]
fn test_list_tree_and_read_blobs_refuse_the_same_paths() {
    let repo = open(&source_fixture(), &RepoConfig::default());
    let refused = ["", "/abs", "../x", "a/../b", ":(top)src/a.ts", ":!src/a.ts", "src/", "src//a.ts", "./src", "a\nb"];
    for path in refused {
        assert!(matches!(repo.list_tree("main", &[path]), Err(Error::InvalidPath { .. })), "list_tree {path:?}");
        assert!(
            matches!(repo.read_blobs("main", &[path.to_owned()]), Err(Error::InvalidPath { .. })),
            "read_blobs {path:?}"
        );
    }
}

#[test]
fn test_read_blobs_and_list_tree_agree_on_symlinks_and_submodules() {
    let fixture = source_fixture();
    let head = fixture.git(&["rev-parse", "HEAD"]);
    fixture.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{head},vendor/sub")]);
    fixture.git(&["commit", "-q", "-m", "submodule entry"]);
    let repo = open(&fixture, &RepoConfig::default());

    let listing = repo.list_tree("main", &["src/link.ts", "vendor"]).expect("list");
    let modes: Vec<_> = listing.entries.iter().map(|e| (e.path.as_str(), e.mode.as_str())).collect();
    assert_eq!(modes, [("src/link.ts", "120000"), ("vendor/sub", "160000")]);

    let paths = ["src/link.ts", "vendor/sub", "nope"].map(String::from);
    let blobs = repo.read_blobs("main", &paths).expect("read");
    assert_eq!(blobs["src/link.ts"].as_deref(), Some(&b"a.ts"[..]), "a symlink reads as its target text");
    assert_eq!(blobs["vendor/sub"], None, "a submodule is not a blob");
    assert_eq!(blobs["nope"], None);
}

fn write_rule(fixture: &Fixture, name: &str, when: serde_json::Value) {
    let text = serde_json::json!({"format": 1, "name": name, "engine": "predicate", "severity": "must",
        "message": format!("{name} broken"), "spec": {"kind": "edge-filter", "when": when}});
    let rules = fixture.path().join(".cel/rules");
    fs::create_dir_all(&rules).expect("mkdir");
    let canonical = cel_core::canonical(&text).expect("canonical");
    fs::write(rules.join(format!("{name}.json")), canonical).expect("write");
}

fn flagged_edges(rig: &Rig) -> Vec<String> {
    let report = rig.app.check_rules(&[], &[]).expect("check");
    report.violations.iter().flat_map(|v| v.element_refs.iter().map(ToString::to_string)).collect()
}

#[test]
fn test_refresh_installs_the_rules_committed_on_the_default_branch() {
    let fixture = Fixture::new("main", None);
    write_rule(&fixture, "no-calls", serde_json::json!([{"edge_kind": "calls"}]));
    fixture.commit("rule");
    let mut rig = Rig::new(fixture, RepoConfig::default());
    assert!(rig.refresh().base_changed);
    assert_eq!(flagged_edges(&rig), ["edge:e1", "edge:e2"]);
    let diagram = rig.app.diagram(None, &[]).expect("diagram");
    assert!(diagram.edges.iter().all(|e| e.violations.len() == 1));
}

#[test]
fn test_refresh_picks_up_a_rules_only_commit() {
    let fixture = Fixture::new("main", None);
    write_rule(&fixture, "no-calls", serde_json::json!([{"edge_kind": "calls"}]));
    fixture.commit("rule");
    let mut rig = Rig::new(fixture, RepoConfig::default());
    rig.refresh();
    assert_eq!(flagged_edges(&rig).len(), 2);

    write_rule(&rig.fixture, "no-calls", serde_json::json!([{"edge_kind": "calls", "src_under": "handler"}]));
    rig.fixture.commit("narrow the rule");
    let report = rig.refresh();
    assert!(report.base_changed, "a commit that touches only rules is a new base");
    assert_eq!(flagged_edges(&rig), ["edge:e2"]);
}

const FETCH_EVERY: Duration = Duration::from_secs(60);

fn fetching(include_remote: bool) -> RepoConfig {
    RepoConfig { include_remote, fetch_interval: Some(FETCH_EVERY), ..RepoConfig::default() }
}

/// A bare repository standing in for the remote, holding `main` of `fixture`; `fixture` gets it as
/// `origin`.
fn add_origin(fixture: &Fixture) -> tempfile::TempDir {
    let bare = tempfile::tempdir().expect("tempdir");
    let status =
        Command::new("git").args(["init", "-q", "--bare", "-b", "main"]).arg(bare.path()).status().expect("git");
    assert!(status.success());
    let url = bare.path().to_str().expect("utf8");
    fixture.git(&["remote", "add", "origin", url]);
    fixture.git(&["push", "-q", "origin", "main"]);
    bare
}

fn origin_refs(bare: &Path) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(bare)
        .args(["for-each-ref", "--format=%(refname) %(objectname)"])
        .output()
        .expect("git runs");
    String::from_utf8(output.stdout).expect("utf8")
}

#[test]
fn test_refresh_fetches_on_its_own_interval_and_never_pushes() {
    let fixture = Fixture::new("main", None);
    let bare = add_origin(&fixture);
    let teammate = Fixture::cloned_from(bare.path());
    teammate.branch_with_node("feat", "n1", "main");
    teammate.git(&["push", "-q", "origin", "feat"]);
    fixture.branch_with_node("mine", "n2", "main");
    let before = origin_refs(bare.path());
    let mut rig = Rig::new(fixture, fetching(true));

    let report = rig.refresh();
    assert!(report.fetched, "{report:?}");
    assert_eq!(rig.layer_names(), ["mine", "origin/feat"]);
    assert!(!rig.refresh().fetched, "not due again yet");

    teammate.branch_with_node("late", "n3", "main");
    teammate.git(&["push", "-q", "origin", "late"]);
    rig.clock.set(1_000 + 30_000);
    assert!(!rig.refresh().fetched);
    assert_eq!(rig.layer_names(), ["mine", "origin/feat"]);
    rig.clock.set(1_000 + 60_000);
    let report = rig.refresh();
    assert!(report.fetched);
    assert_eq!(report.added, ["origin/late"]);

    let after = origin_refs(bare.path());
    assert!(after.contains("refs/heads/late") && before.lines().all(|line| after.contains(line)));
    assert_eq!(after.lines().count(), before.lines().count() + 1, "only the teammate's push changed origin");
}

/// A clone of a repository whose `main` then gains the node `n1` upstream.
fn behind_origin(follow_origin: bool) -> (Rig, tempfile::TempDir) {
    let upstream = Fixture::new("main", None);
    let bare = add_origin(&upstream);
    let rig = Rig::new(Fixture::cloned_from(bare.path()), RepoConfig { follow_origin, ..fetching(false) });
    upstream.branch_with_node("feat", "n1", "main");
    upstream.git(&["push", "-q", "origin", "feat:main"]);
    (rig, bare)
}

fn follow_warnings(report: &RefreshReport) -> usize {
    report.warnings.iter().filter(|warning| warning.starts_with("cannot follow origin: ")).count()
}

#[test]
fn test_refresh_follows_origin_only_when_told_to() {
    for follow in [true, false] {
        let (mut rig, _bare) = behind_origin(follow);
        let before = rig.fixture.git(&["rev-parse", "main"]);
        let report = rig.refresh();
        assert!(report.fetched && follow_warnings(&report) == 0, "{report:?}");
        assert_eq!(rig.fixture.git(&["rev-parse", "main"]) != before, follow);
        assert_eq!(rig.fixture.path().join(".cel/nodes/n1.json").exists(), follow, "the files move with the branch");
        assert_eq!(rig.app.search("n1", &[]).expect("search").is_empty(), !follow, "the base is what was merged");
    }
}

#[test]
fn test_refresh_that_cannot_follow_origin_keeps_its_place_and_warns_once() {
    let (mut rig, _bare) = behind_origin(true);
    rig.fixture.commit("work origin does not have");
    let head = rig.fixture.git(&["rev-parse", "HEAD"]);
    let report = rig.refresh();
    assert!(report.fetched && follow_warnings(&report) == 1, "{report:?}");
    assert_eq!(rig.fixture.git(&["rev-parse", "HEAD"]), head, "nothing was moved or merged");

    rig.clock.set(1_000 + 60_000);
    assert_eq!(follow_warnings(&rig.refresh()), 0, "said once");

    rig.fixture.git(&["reset", "-q", "--hard", "HEAD~1"]);
    rig.clock.set(1_000 + 120_000);
    assert_eq!(follow_warnings(&rig.refresh()), 0);
    assert!(rig.fixture.path().join(".cel/nodes/n1.json").exists(), "it follows again once it can");
}

#[test]
fn test_refresh_retires_the_layer_of_a_branch_deleted_upstream_after_a_pruning_fetch() {
    let fixture = Fixture::new("main", None);
    let bare = add_origin(&fixture);
    let teammate = Fixture::cloned_from(bare.path());
    teammate.branch_with_node("feat", "n1", "main");
    teammate.git(&["push", "-q", "origin", "feat"]);
    let mut rig = Rig::new(fixture, fetching(true));
    rig.refresh();
    assert_eq!(rig.layer_names(), ["origin/feat"]);

    teammate.git(&["push", "-q", "origin", "--delete", "feat"]);
    rig.clock.set(1_000 + 60_000);
    let report = rig.refresh();
    assert_eq!(report.retired, [("origin/feat".to_owned(), RetireReason::Deleted)]);
    assert!(rig.layer_names().is_empty());
}

#[test]
fn test_refresh_fetch_failure_is_a_warning_reported_once_and_does_not_fail_the_refresh() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("feat", "n1", "main");
    fixture.git(&["remote", "add", "origin", "/definitely/not/there"]);
    let mut rig = Rig::new(fixture, fetching(false));

    let report = rig.refresh();
    assert!(!report.fetched);
    assert_eq!(rig.layer_names(), ["feat"], "the refresh still did its work");
    assert!(report.warnings.iter().any(|w| w.starts_with("fetch failed")), "{report:?}");
    let origin = rig.watcher.origin().expect("fetched once");
    assert!(origin.url == "/definitely/not/there" && origin.problem.is_some(), "{origin:?}");

    rig.clock.set(1_000 + 60_000);
    let report = rig.refresh();
    assert!(report.warnings.iter().all(|w| !w.contains("fetch")), "the same failure is not repeated: {report:?}");

    rig.fixture.git(&["remote", "remove", "origin"]);
    let bare = add_origin(&rig.fixture);
    rig.clock.set(1_000 + 120_000);
    assert!(rig.refresh().fetched, "recovers once origin works");
    assert_eq!(rig.watcher.origin().and_then(|origin| origin.problem.as_ref()), None);
    drop(bare);
    rig.clock.set(1_000 + 180_000);
    assert!(rig.refresh().warnings.iter().any(|w| w.starts_with("fetch failed")), "a new failure is reported again");
}

#[test]
fn test_refresh_without_an_origin_has_nothing_to_fetch_and_says_nothing() {
    let fixture = Fixture::new("main", None);
    let mut rig = Rig::new(fixture, fetching(false));
    let report = rig.refresh();
    assert!(!report.fetched && report.warnings.iter().all(|w| !w.contains("fetch")), "{report:?}");
}

#[test]
fn test_refresh_without_a_fetch_interval_never_contacts_origin() {
    let fixture = Fixture::new("main", None);
    fixture.git(&["remote", "add", "origin", "/definitely/not/there"]);
    let mut rig = Rig::new(fixture, RepoConfig::default());
    let report = rig.refresh();
    assert!(!report.fetched && report.warnings.iter().all(|w| !w.contains("fetch")), "{report:?}");
}

#[test]
fn test_cel_refs_are_listed_and_never_show_up_as_branches() {
    let fixture = Fixture::new("main", None);
    let refs = [
        "refs/cel/layers/feat/x",
        "refs/cel/drafts/idea",
        "refs/cel/remotes/origin/layers/feat/x",
        "refs/cel/remotes/origin/drafts/theirs",
    ];
    for name in refs {
        fixture.git(&["update-ref", name, "HEAD"]);
    }
    let repo = open(&fixture, &RepoConfig::default());

    let found: Vec<_> = repo.cel_refs().expect("list").into_iter().map(|r| (r.name, r.kind, r.fetched)).collect();
    assert_eq!(
        found,
        [
            ("idea".to_owned(), CelRefKind::Draft, false),
            ("feat/x".to_owned(), CelRefKind::Layer, false),
            ("theirs".to_owned(), CelRefKind::Draft, true),
            ("feat/x".to_owned(), CelRefKind::Layer, true),
        ]
    );
    let branches = repo.branches(true).expect("branches");
    assert_eq!(branches.branches.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(), ["main"]);
}

#[test]
fn test_refresh_with_the_memory_store_never_touches_the_cel_refs() {
    let fixture = Fixture::new("main", None);
    fixture.branch_with_node("feat", "n1", "main");
    let planted =
        ["refs/cel/layers/gone", "refs/cel/layers/feat", "refs/cel/drafts/gone", "refs/cel/remotes/origin/layers/gone"];
    for name in planted {
        fixture.git(&["update-ref", name, "main"]);
    }
    let mut rig = Rig::new(fixture, RepoConfig::default());

    let report = rig.refresh();
    assert!(report.pruned.is_empty() && report.skipped.is_empty(), "{report:?}");
    let left: Vec<_> = rig.repo.cel_refs().expect("refs").into_iter().map(|r| (r.name, r.kind, r.fetched)).collect();
    assert_eq!(left.len(), planted.len(), "{left:?}");
    assert!(rig.refresh().pruned.is_empty());
}

#[test]
fn test_origin_url_and_current_branch_follow_the_repository() {
    let fixture = Fixture::new("trunk", None);
    let repo = GitRepo::new(fixture.path(), &AppConfig::default(), &RepoConfig::default()).expect("repo");
    assert_eq!(repo.origin_url().expect("no origin"), None);
    assert_eq!(repo.current_branch().expect("branch"), "trunk");

    fixture.git(&["remote", "add", "origin", "https://example.com/o/r.git"]);
    assert_eq!(repo.origin_url().expect("origin").as_deref(), Some("https://example.com/o/r.git"));

    fixture.git(&["checkout", "-q", "--detach"]);
    assert!(matches!(repo.current_branch(), Err(Error::DetachedHead)));
}

#[test]
fn test_current_branch_names_the_branch_of_a_repository_without_commits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let status = Command::new("git").args(["init", "-q", "-b", "fresh"]).arg(dir.path()).status().expect("git");
    assert!(status.success());
    let repo = GitRepo::new(dir.path(), &AppConfig::default(), &RepoConfig::default()).expect("repo");
    assert_eq!(repo.current_branch().expect("branch"), "fresh");
}
