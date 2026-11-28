mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use canvas_app::{
    App, AppConfig, GitRepo, InMemoryLayerStore, InRepoStore, LayerStore, RefreshReport, RepoConfig, RepoWatcher,
    RetireReason, WorktreeCheckout, WorktreeMark, WorktreeWatch,
};
use canvas_core::Model;
use common::*;

/// Long enough that no test reaches it by accident: refreshes only happen when a test asks.
const NEVER_DUE: Duration = Duration::from_secs(3600);

/// A repository on `main` whose first commit holds `base_model()`, with room beside it for
/// linked worktrees.
struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self { dir: tempfile::tempdir().expect("tempdir") };
        fs::create_dir(fixture.repo()).expect("mkdir");
        git(&fixture.repo(), &["init", "-q", "-b", "main"]);
        write_model(&fixture.repo(), &base_model());
        commit(&fixture.repo(), "base");
        fixture
    }

    fn repo(&self) -> PathBuf {
        self.dir.path().join("repo")
    }

    /// Adds a worktree in `wt/<dir>` on a new `branch` made from `main`, and returns its path.
    fn add_worktree(&self, dir: &str, branch: &str) -> PathBuf {
        let path = self.dir.path().join("wt").join(dir);
        git(&self.repo(), &["worktree", "add", "-q", "-b", branch, path.to_str().expect("utf8"), "main"]);
        path
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).expect("utf8").trim().to_owned()
}

fn commit(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", message]);
}

fn write_model(dir: &Path, model: &Model) {
    let canvas = dir.join(".canvas");
    if canvas.exists() {
        fs::remove_dir_all(&canvas).expect("clear");
    }
    for (path, text) in files_of(model) {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        fs::write(target, text).expect("write");
    }
}

/// `base_model()` plus one service per name in `extra`.
fn model_with(extra: &[&str]) -> Model {
    let mut model = base_model();
    for name in extra {
        model.nodes.insert(id(name), node(name, "service", None, &[]));
    }
    model
}

fn watch_config() -> RepoConfig {
    RepoConfig {
        poll_interval: NEVER_DUE,
        include_worktrees: true,
        worktree_watch: WorktreeWatch { torn_read_retry: Duration::from_millis(20), ..WorktreeWatch::default() },
        ..RepoConfig::default()
    }
}

struct Rig {
    app: TestApp,
    watcher: RepoWatcher<FakeClock>,
    clock: FakeClock,
}

impl Rig {
    fn new(fixture: &Fixture, repo_config: RepoConfig) -> Self {
        let config = AppConfig::default();
        let repo = GitRepo::new(&fixture.repo(), &config, &repo_config).expect("repo");
        let clock = FakeClock::default();
        clock.set(1_000);
        let watcher = RepoWatcher::new(repo.clone(), Arc::new(InRepoStore::new(repo)), repo_config, clock.clone())
            .expect("watcher");
        let store: Arc<dyn LayerStore> = Arc::new(InMemoryLayerStore::new());
        let app = App::new(store, Arc::new(watcher.facts()), clock.clone(), CountingEntropy(0), config).expect("app");
        Self { app, watcher, clock }
    }

    fn refresh(&mut self) -> RefreshReport {
        self.watcher.refresh(&self.app).expect("refresh")
    }

    fn layer_names(&self) -> Vec<String> {
        self.app.layers().expect("layers").into_iter().map(|l| l.name).collect()
    }

    fn mark(&self, name: &str) -> Option<WorktreeMark> {
        self.watcher.worktree_marks().remove(name)
    }

    /// Whether layer `name` adds node `node` over the base.
    fn adds(&self, name: &str, node: &str) -> bool {
        self.app.diff(name).expect("diff").keys().any(|reference| reference.to_string() == format!("node:{node}"))
    }
}

#[test]
fn test_worktrees_discovery_table() {
    struct Case {
        name: &'static str,
        setup: fn(&Fixture),
        layers: &'static [&'static str],
        uncommitted: &'static [&'static str],
    }
    let cases = [
        Case { name: "main only", setup: |_| {}, layers: &[], uncommitted: &[] },
        Case {
            name: "linked clean",
            setup: |f| {
                let wt = f.add_worktree("clean", "clean");
                write_model(&wt, &model_with(&["committed"]));
                commit(&wt, "committed");
            },
            layers: &["clean"],
            uncommitted: &[],
        },
        Case {
            name: "linked dirty",
            setup: |f| {
                let wt = f.add_worktree("dirty", "dirty");
                write_model(&wt, &model_with(&["wip"]));
            },
            layers: &["dirty"],
            uncommitted: &["dirty"],
        },
        Case {
            name: "detached",
            setup: |f| {
                let path = f.dir.path().join("wt/detached");
                git(&f.repo(), &["worktree", "add", "-q", "--detach", path.to_str().expect("utf8"), "main"]);
                write_model(&path, &model_with(&["loose"]));
            },
            layers: &[],
            uncommitted: &[],
        },
        Case {
            name: "prunable",
            setup: |f| {
                let wt = f.add_worktree("gone", "gone");
                fs::remove_dir_all(&wt).expect("remove");
            },
            layers: &[],
            uncommitted: &[],
        },
        Case {
            name: "branch with a slash",
            setup: |f| {
                let wt = f.add_worktree("feat-x", "feat/x");
                write_model(&wt, &model_with(&["wip"]));
            },
            layers: &["feat/x"],
            uncommitted: &["feat/x"],
        },
    ];
    for case in cases {
        let fixture = Fixture::new();
        (case.setup)(&fixture);
        let mut rig = Rig::new(&fixture, watch_config());
        let report = rig.refresh();
        assert!(report.skipped.is_empty(), "{}: {:?}", case.name, report.skipped);
        assert_eq!(rig.layer_names(), case.layers, "{}", case.name);
        let uncommitted: Vec<String> =
            rig.watcher.worktree_marks().into_iter().filter(|(_, m)| m.uncommitted).map(|(n, _)| n).collect();
        assert_eq!(uncommitted, case.uncommitted, "{}", case.name);
    }
}

#[test]
fn test_git_repo_worktrees_lists_checkouts_in_git_order() {
    let fixture = Fixture::new();
    fixture.add_worktree("a", "feat/a");
    let repo = GitRepo::new(&fixture.repo(), &AppConfig::default(), &RepoConfig::default()).expect("repo");
    let listing = repo.worktrees().expect("worktrees");
    let checkouts: Vec<_> = listing.worktrees.iter().map(|w| w.checkout.clone()).collect();
    assert_eq!(checkouts, [WorktreeCheckout::Branch("main".to_owned()), WorktreeCheckout::Branch("feat/a".to_owned())]);
    assert!(listing.worktrees[1].path.ends_with("wt/a"), "{:?}", listing.worktrees[1].path);
}

#[test]
fn test_refresh_one_layer_per_branch_and_the_working_tree_wins() {
    let fixture = Fixture::new();
    let wt = fixture.add_worktree("feat", "feat");
    write_model(&wt, &model_with(&["committed"]));
    commit(&wt, "committed");
    write_model(&wt, &model_with(&["committed", "wip"]));

    let mut rig = Rig::new(&fixture, watch_config());
    rig.refresh();
    assert_eq!(rig.layer_names(), ["feat"]);
    assert!(rig.adds("feat", "wip"), "the uncommitted edit is shown");
    let mark = rig.mark("feat").expect("worktree mark");
    assert!(mark.uncommitted);
    assert_eq!(mark.place, "wt/feat");
    assert!(mark.modified_ms.is_some());

    let without = RepoConfig { include_worktrees: false, ..watch_config() };
    let mut plain = Rig::new(&fixture, without);
    plain.refresh();
    assert_eq!(plain.layer_names(), ["feat"]);
    assert!(plain.adds("feat", "committed") && !plain.adds("feat", "wip"), "off: the committed branch");
    assert!(plain.watcher.worktree_marks().is_empty());
}

#[test]
fn test_refresh_worktree_marks_clean_once_the_edit_is_committed() {
    let fixture = Fixture::new();
    let wt = fixture.add_worktree("feat", "feat");
    write_model(&wt, &model_with(&["wip"]));
    let mut rig = Rig::new(&fixture, watch_config());
    rig.refresh();
    assert!(rig.mark("feat").expect("mark").uncommitted);

    commit(&wt, "wip");
    rig.refresh();
    assert!(!rig.mark("feat").expect("mark").uncommitted, "committing changes no file, only the branch tip");
}

#[test]
fn test_refresh_worktree_torn_read_keeps_the_previous_model_and_says_why() {
    let fixture = Fixture::new();
    let wt = fixture.add_worktree("feat", "feat");
    write_model(&wt, &model_with(&["wip"]));
    let mut rig = Rig::new(&fixture, watch_config());
    rig.refresh();
    let reads = rig.watcher.worktree_reads();

    fs::write(wt.join(".canvas/nodes/half.json"), "{\"id\": \"half\"").expect("write");
    let report = rig.refresh();
    assert_eq!(rig.watcher.worktree_reads(), reads + 2, "one read and one retry");
    assert!(rig.adds("feat", "wip"), "the last good model stays");
    let invalid = rig.mark("feat").expect("mark").invalid.expect("invalid reason");
    assert!(!invalid.is_empty() && !invalid.contains('\n'), "{invalid}");
    assert!(report.skipped.iter().any(|(name, reason)| name == "feat" && reason.starts_with("model invalid: ")));
    rig.refresh();
    assert_eq!(rig.watcher.worktree_reads(), reads + 2, "the same broken files are not read again");

    fs::remove_file(wt.join(".canvas/nodes/half.json")).expect("remove");
    write_model(&wt, &model_with(&["wip", "fixed"]));
    rig.refresh();
    assert!(rig.adds("feat", "fixed"));
    assert_eq!(rig.mark("feat").expect("mark").invalid, None);
}

#[test]
fn test_refresh_worktree_torn_read_recovers_on_the_retry() {
    let fixture = Fixture::new();
    let wt = fixture.add_worktree("feat", "feat");
    write_model(&wt, &model_with(&["wip"]));
    let config = RepoConfig {
        worktree_watch: WorktreeWatch { torn_read_retry: Duration::from_millis(400), ..WorktreeWatch::default() },
        ..watch_config()
    };
    let mut rig = Rig::new(&fixture, config);
    rig.refresh();

    let half = wt.join(".canvas/nodes/half.json");
    fs::write(&half, "{").expect("write");
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        fs::remove_file(&half).expect("remove");
        write_model(&wt, &model_with(&["wip", "done"]));
    });
    let report = rig.refresh();
    writer.join().expect("writer");
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    assert!(rig.adds("feat", "done"), "the retry saw the finished write");
    assert_eq!(rig.mark("feat").expect("mark").invalid, None);
}

#[test]
fn test_tick_coalesces_a_burst_of_writes_into_one_refresh() {
    let fixture = Fixture::new();
    let wt = fixture.add_worktree("feat", "feat");
    write_model(&wt, &model_with(&["one"]));
    let mut rig = Rig::new(&fixture, watch_config());
    rig.refresh();
    let debounce = WorktreeWatch::default().debounce.as_millis() as u64;
    assert!(rig.watcher.tick(&rig.app).expect("tick").is_none(), "idle");

    let mut now = 2_000;
    for (step, extra) in [["one", "two"], ["one", "three"], ["one", "four"]].iter().enumerate() {
        write_model(&wt, &model_with(extra));
        now += debounce / 2;
        rig.clock.set(now);
        assert!(rig.watcher.tick(&rig.app).expect("tick").is_none(), "write {step} is still in the burst");
    }
    let reads = rig.watcher.worktree_reads();
    now += debounce;
    rig.clock.set(now);
    let report = rig.watcher.tick(&rig.app).expect("tick").expect("refreshed once quiet");
    assert_eq!(report.updated, ["feat"]);
    assert_eq!(rig.watcher.worktree_reads(), reads + 1, "one read for the whole burst");
    assert!(rig.adds("feat", "four") && !rig.adds("feat", "two"));
    assert!(rig.mark("feat").expect("mark").active, "just changed");

    now += 1;
    rig.clock.set(now);
    assert!(rig.watcher.tick(&rig.app).expect("tick").is_none(), "nothing new");
    rig.clock.set(now + WorktreeWatch::default().activity_window.as_millis() as u64);
    assert!(!rig.mark("feat").expect("mark").active, "the pulse ends with the window");
}

#[test]
fn test_tick_idle_worktrees_are_never_read_again() {
    let fixture = Fixture::new();
    for n in 0..20 {
        let wt = fixture.add_worktree(&format!("t{n}"), &format!("task/{n}"));
        write_model(&wt, &model_with(&[&format!("wip{n}")]));
    }
    let mut rig = Rig::new(&fixture, RepoConfig { poll_interval: Duration::from_secs(2), ..watch_config() });
    rig.refresh();
    assert_eq!(rig.layer_names().len(), 20);
    let reads = rig.watcher.worktree_reads();
    for second in 1..=10 {
        rig.clock.set(1_000 + second * 1_000);
        rig.watcher.tick(&rig.app).expect("tick");
    }
    assert_eq!(rig.watcher.worktree_reads(), reads, "full refreshes ran, but no stamp moved");
}

#[test]
fn test_refresh_retires_the_layer_when_its_worktree_goes_and_starts_afresh_when_recreated() {
    let fixture = Fixture::new();
    let wt = fixture.add_worktree("feat", "feat");
    write_model(&wt, &model_with(&["wip"]));
    let mut rig = Rig::new(&fixture, watch_config());
    rig.refresh();
    fs::write(wt.join(".canvas/nodes/half.json"), "{").expect("write");
    rig.refresh();
    assert!(rig.mark("feat").expect("mark").invalid.is_some());

    git(&fixture.repo(), &["worktree", "remove", "--force", wt.to_str().expect("utf8")]);
    let report = rig.refresh();
    assert_eq!(report.retired, [("feat".to_owned(), RetireReason::Merged)], "the branch tip is main itself");
    assert!(rig.layer_names().is_empty());

    let path = wt.to_str().expect("utf8");
    git(&fixture.repo(), &["worktree", "add", "-q", path, "feat"]);
    write_model(&wt, &model_with(&["again"]));
    rig.clock.set(50_000);
    let report = rig.refresh();
    assert_eq!(report.added, ["feat"]);
    let mark = rig.mark("feat").expect("mark");
    assert_eq!(mark.invalid, None, "no state from the first worktree");
    assert!(mark.active && rig.adds("feat", "again") && !rig.adds("feat", "wip"));
}

#[test]
fn test_refresh_removed_worktree_falls_back_to_the_committed_branch() {
    let fixture = Fixture::new();
    let wt = fixture.add_worktree("feat", "feat");
    write_model(&wt, &model_with(&["committed"]));
    commit(&wt, "committed");
    write_model(&wt, &model_with(&["committed", "wip"]));
    let mut rig = Rig::new(&fixture, watch_config());
    rig.refresh();
    git(&fixture.repo(), &["worktree", "remove", "--force", wt.to_str().expect("utf8")]);
    let report = rig.refresh();
    assert_eq!(report.updated, ["feat"]);
    assert!(rig.adds("feat", "committed") && !rig.adds("feat", "wip"));
    assert!(rig.mark("feat").is_none());
}

#[test]
fn test_refresh_new_worktree_appears_and_merged_dirty_work_stays() {
    let fixture = Fixture::new();
    let mut rig = Rig::new(&fixture, watch_config());
    rig.refresh();
    let wt = fixture.add_worktree("new", "new");
    assert!(rig.refresh().added.is_empty(), "a fresh worktree equals the base");
    write_model(&wt, &model_with(&["first-edit"]));
    let report = rig.refresh();
    assert_eq!(report.added, ["new"], "its branch tip is main itself, but the edit is uncommitted work");
    assert!(rig.adds("new", "first-edit"));
}

#[test]
fn test_refresh_layer_order_is_kept_when_a_worktree_layer_changes() {
    let fixture = Fixture::new();
    for name in ["b", "a"] {
        let wt = fixture.add_worktree(name, name);
        write_model(&wt, &model_with(&[name]));
    }
    let mut rig = Rig::new(&fixture, watch_config());
    rig.refresh();
    let before: Vec<_> = rig.app.layers().expect("layers").into_iter().map(|l| (l.name, l.created_at)).collect();
    write_model(&fixture.dir.path().join("wt/a"), &model_with(&["a", "more"]));
    rig.clock.set(9_000);
    assert_eq!(rig.refresh().updated, ["a"]);
    let after: Vec<_> = rig.app.layers().expect("layers").into_iter().map(|l| (l.name, l.created_at)).collect();
    assert_eq!(before, after, "same layers, same records: a change is an update, not a new layer");
    assert!(rig.adds("a", "more"));
}

#[test]
fn test_refresh_worktree_invalid_on_first_read_keeps_the_branch_layer_and_says_why() {
    let fixture = Fixture::new();
    let wt = fixture.add_worktree("feat", "feat");
    write_model(&wt, &model_with(&["committed"]));
    commit(&wt, "committed");
    let mut rig = Rig::new(&fixture, watch_config());
    fs::write(wt.join(".canvas/nodes/half.json"), "{").expect("write");
    rig.refresh();
    assert!(rig.adds("feat", "committed"), "the committed branch is still shown");
    let mark = rig.mark("feat").expect("a mark although the layer came from git");
    assert!(mark.invalid.is_some_and(|reason| !reason.contains(wt.to_str().expect("utf8"))));
}
