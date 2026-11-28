//! The repository watcher over the stores that keep models outside the project's `.canvas/`
//! (hidden refs, a sidecar), with local bare repositories as remotes: which branches are layers,
//! when they retire, and what the background fast-forward does and refuses to do.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use canvas_app::{
    App, AppConfig, Describes, Error, Expected, Freshness, InMemoryLayerStore, ModelAt, ProjectIdentity, RefreshReport,
    RepoConfig, RepoWatcher, RetireReason, Serial, StateMeta, StoreStanding, SyncSettings, SyncState, Syncer,
    WriteRequest,
};
use canvas_core::{deserialize_canvas, serialize_canvas};
use canvas_rules::EngineRegistry;
use common::remote_rig::{GitKind, Peer, World, WorldKind, git_peer};
use common::spy_store::SpyStore;
use common::store_support::{branch, commit_file, git_in, model_files_with_elements};
use common::{CountingEntropy, FakeClock, TestApp};

const GIT_KINDS: [GitKind; 2] = [GitKind::HiddenRefs, GitKind::Sidecar];
const FETCH_EVERY: Duration = Duration::from_secs(10);

fn kind_name(kind: GitKind) -> &'static str {
    match kind {
        GitKind::HiddenRefs => "hidden-refs",
        GitKind::Sidecar => "sidecar",
    }
}

/// Writes `guide` (plus `extra_node`, when given) as the model of `on`, one serial after what is
/// stored there.
fn put_model(peer: &Peer, on: &str, guide: &str, extra_node: Option<&str>) {
    let on = branch(on);
    let current = peer.store.read(&ModelAt::Branch(&on)).expect("read");
    let mut canvas = deserialize_canvas(&model_files_with_elements(guide)).expect("load").canvas;
    if let Some(node) = extra_node {
        canvas.model.nodes.insert(common::id(node), common::node(node, "service", None, &[]));
    }
    let files = serialize_canvas(&canvas).expect("serialize");
    let (meta, expected) = match &current {
        Some(model) => {
            let before = model.meta.clone().expect("meta");
            (
                StateMeta { serial: before.serial.next().expect("serial"), ..before },
                Expected::At(model.revision.clone()),
            )
        }
        None => {
            (StateMeta { lineage: peer.services.lineage(), serial: Serial::FIRST, describes: None }, Expected::Absent)
        }
    };
    peer.store
        .write(&WriteRequest {
            branch: &on,
            files: &files,
            meta: Some(&meta),
            expected: &expected,
            merged_from: None,
            when_ms: peer.services.now_millis(),
        })
        .expect("write");
}

struct Rig {
    peer: Peer,
    clock: FakeClock,
    app: TestApp,
    watcher: RepoWatcher<FakeClock>,
}

impl Rig {
    fn new(peer: Peer, repo_config: RepoConfig, sync: bool) -> Self {
        let clock = FakeClock::default();
        clock.set(1_000);
        let mut watcher = RepoWatcher::new(peer.project.clone(), Arc::clone(&peer.store), repo_config, clock.clone())
            .expect("watcher");
        if sync {
            watcher = watcher
                .with_sync(SyncSettings {
                    services: peer.services.clone(),
                    config: peer.config.clone(),
                    owner: "watcher".to_owned(),
                    branch: None,
                })
                .expect("sync");
        }
        let app = App::new(
            Arc::new(InMemoryLayerStore::new()),
            Arc::new(watcher.facts()),
            clock.clone(),
            CountingEntropy(0),
            AppConfig::default(),
        )
        .expect("app");
        Self { peer, clock, app, watcher }
    }

    fn refresh(&mut self) -> RefreshReport {
        self.watcher.refresh(&self.app).expect("refresh")
    }

    fn layer_names(&self) -> Vec<String> {
        self.app.layers().expect("layers").into_iter().map(|layer| layer.name).collect()
    }
}

fn project_with_main(peer: &Peer) {
    commit_file(&peer.project_dir, "code");
}

#[test]
fn test_store_watcher_shows_branch_layers_and_retires_merged_ones() {
    for kind in GIT_KINDS {
        let name = kind_name(kind);
        let world = World::new(WorldKind::HiddenRefs);
        let peer = git_peer(kind, world.bare_path(), 1);
        project_with_main(&peer);
        put_model(&peer, "main", "guide", None);
        git_in(&peer.project_dir, &["checkout", "-q", "-b", "feat"]);
        commit_file(&peer.project_dir, "feature");
        put_model(&peer, "feat", "guide", Some("extra"));
        git_in(&peer.project_dir, &["checkout", "-q", "main"]);
        let mut rig = Rig::new(peer, RepoConfig::default(), false);

        let first = rig.refresh();
        assert_eq!(first.added, ["feat"], "{name}: {first:?}");
        assert_eq!(rig.layer_names(), ["feat"], "{name}");
        assert_eq!(rig.app.diff("feat").expect("diff").len(), 1, "{name}: the layer's change is the extra node");
        assert!(first.skipped.is_empty(), "{name}: {first:?}");

        // A model branch whose code does not exist is no layer.
        put_model(&rig.peer, "orphan", "guide", Some("lost"));
        rig.clock.set(10_000);
        assert!(rig.refresh().added.is_empty(), "{name}: no code branch, no layer");

        git_in(&rig.peer.project_dir, &["merge", "-q", "--no-ff", "-m", "merge", "feat"]);
        let merged = rig.refresh();
        assert_eq!(merged.retired, [("feat".to_owned(), RetireReason::Merged)], "{name}: {merged:?}");
        assert!(rig.layer_names().is_empty(), "{name}");
    }
}

#[test]
fn test_store_watcher_keeps_the_record_of_a_branch_the_store_has_no_model_of_yet() {
    for kind in GIT_KINDS {
        let name = kind_name(kind);
        let world = World::new(WorldKind::HiddenRefs);
        let peer = git_peer(kind, world.bare_path(), 1);
        project_with_main(&peer);
        put_model(&peer, "main", "guide", None);
        git_in(&peer.project_dir, &["checkout", "-q", "-b", "feat"]);
        commit_file(&peer.project_dir, "feature");
        put_model(&peer, "feat", "guide", Some("extra"));
        git_in(&peer.project_dir, &["checkout", "-q", "main"]);
        let mut rig = Rig::new(peer, RepoConfig::default(), false);
        assert_eq!(rig.refresh().added, ["feat"], "{name}");

        // As after switching to a store that has not been given the branch's model yet.
        let feat = rig.peer.store.read(&ModelAt::Branch(&branch("feat"))).expect("read").expect("model");
        rig.peer.store.delete(&branch("feat"), &feat.revision, 1).expect("delete");
        rig.clock.set(10_000);
        let after = rig.refresh();
        assert!(after.retired.is_empty() && after.pruned.is_empty(), "{name}: {after:?}");
        assert_eq!(rig.layer_names(), ["feat"], "{name}: the record stays");
    }
}

#[test]
fn test_store_watcher_refuses_checkout_layers_for_a_store_that_does_not_hold_them() {
    for kind in GIT_KINDS {
        let configs = [
            RepoConfig { include_working_tree: true, ..RepoConfig::default() },
            RepoConfig { include_worktrees: true, ..RepoConfig::default() },
        ];
        for config in configs {
            let world = World::new(WorldKind::HiddenRefs);
            let peer = git_peer(kind, world.bare_path(), 1);
            let refused = RepoWatcher::new(peer.project.clone(), peer.store, config, FakeClock::default());
            assert!(matches!(refused, Err(Error::InvalidConfig(_))), "{}", kind_name(kind));
        }
    }
}

/// Two developers on one remote, the first having pushed `main`'s model and the second pulled it.
fn shared(kind: GitKind) -> (World, Peer, Rig) {
    let world = World::new(match kind {
        GitKind::HiddenRefs => WorldKind::HiddenRefs,
        GitKind::Sidecar => WorldKind::Sidecar,
    });
    let (a, b) = (world.peer(), world.peer());
    project_with_main(&a);
    project_with_main(&b);
    put_model(&a, "main", "guide", None);
    sync(&a).push(&branch("main")).expect("push");
    sync(&b).pull(&branch("main"), false).expect("pull");
    let config = RepoConfig { fetch_interval: Some(FETCH_EVERY), ..RepoConfig::default() };
    (world, a, Rig::new(b, config, true))
}

fn sync(peer: &Peer) -> SyncerOwner<'_> {
    SyncerOwner { peer, engines: EngineRegistry::with_defaults().expect("engines") }
}

struct SyncerOwner<'a> {
    peer: &'a Peer,
    engines: EngineRegistry,
}

impl SyncerOwner<'_> {
    fn syncer(&self) -> Syncer<'_> {
        let peer = self.peer;
        Syncer::new(&*peer.store, &peer.project, &peer.services, &peer.config, &self.engines, "dev")
    }

    fn push(&self, on: &canvas_app::BranchName) -> Result<canvas_app::PushReport, Error> {
        self.syncer().push(on)
    }

    fn pull(&self, on: &canvas_app::BranchName, theirs: bool) -> Result<canvas_app::PullReport, Error> {
        self.syncer().pull(on, theirs)
    }
}

fn remote_guide_of(peer: &Peer, on: &str) -> String {
    let model = peer.store.read(&ModelAt::Working { branch: &branch(on) }).expect("read").expect("model");
    deserialize_canvas(&model.files).expect("load").canvas.guide.expect("guide")
}

#[test]
fn test_store_watcher_fast_forwards_a_remote_change_and_reports_in_sync() {
    for kind in GIT_KINDS {
        let name = kind_name(kind);
        let (_world, a, mut b) = shared(kind);
        put_model(&a, "main", "guide by a", None);
        sync(&a).push(&branch("main")).expect("push");

        let report = b.refresh();
        assert_eq!(report.fast_forwarded, ["main"], "{name}: {report:?}");
        assert_eq!(remote_guide_of(&b.peer, "main"), "guide by a", "{name}");
        assert_eq!(b.watcher.sync_status().sync, Some(SyncState::InSync), "{name}");
        assert_eq!(b.watcher.sync_status().problem, None, "{name}");
    }
}

#[test]
fn test_store_watcher_never_merges_a_diverged_branch_and_says_so() {
    for kind in GIT_KINDS {
        let name = kind_name(kind);
        let (world, a, mut b) = shared(kind);
        put_model(&a, "main", "guide by a", None);
        sync(&a).push(&branch("main")).expect("push");
        put_model(&b.peer, "main", "guide by b", None);
        let remote_refs_before = git_in(world.bare_path(), &["for-each-ref"]);

        let report = b.refresh();
        assert!(report.fast_forwarded.is_empty(), "{name}: {report:?}");
        assert_eq!(remote_guide_of(&b.peer, "main"), "guide by b", "{name}: the local edit is untouched");
        assert_eq!(b.watcher.sync_status().sync, Some(SyncState::Diverged), "{name}");
        let state = b.peer.store.remote().expect("remote").working_state(&branch("main")).expect("state");
        assert!(state.conflicts.is_empty(), "{name}: no conflicts are written");
        assert_eq!(git_in(world.bare_path(), &["for-each-ref"]), remote_refs_before, "{name}: nothing pushed");
    }
}

#[test]
fn test_store_watcher_reports_a_local_edit_as_ahead_and_leaves_the_remote_alone() {
    for kind in GIT_KINDS {
        let name = kind_name(kind);
        let (world, _a, mut b) = shared(kind);
        put_model(&b.peer, "main", "guide by b", None);
        let remote_refs_before = git_in(world.bare_path(), &["for-each-ref"]);

        let report = b.refresh();
        assert!(report.fast_forwarded.is_empty(), "{name}");
        assert_eq!(b.watcher.sync_status().sync, Some(SyncState::Ahead), "{name}");
        assert_eq!(git_in(world.bare_path(), &["for-each-ref"]), remote_refs_before, "{name}");
    }
}

#[test]
fn test_store_watcher_without_a_fetch_interval_never_pulls() {
    for kind in GIT_KINDS {
        let name = kind_name(kind);
        let (_world, a, b) = shared(kind);
        let mut off = Rig::new(b.peer, RepoConfig::default(), true);
        put_model(&a, "main", "guide by a", None);
        sync(&a).push(&branch("main")).expect("push");

        let report = off.refresh();
        assert!(report.fast_forwarded.is_empty() && !report.fetched, "{name}: {report:?}");
        assert_eq!(remote_guide_of(&off.peer, "main"), "guide", "{name}");
    }
}

#[test]
fn test_store_watcher_a_failed_pull_is_a_problem_in_the_standing_not_a_failed_refresh() {
    let (world, a, mut b) = shared(GitKind::Sidecar);
    put_model(&a, "main", "guide by a", None);
    sync(&a).push(&branch("main")).expect("push");
    let moved = world.bare_path().with_extension("moved");
    std::fs::rename(world.bare_path(), &moved).expect("move the remote away");

    let report = b.refresh();
    let problem = b.watcher.sync_status().problem.clone().expect("a problem");
    assert!(problem.starts_with("pull failed"), "{problem}");
    assert!(report.warnings.iter().any(|w| w.starts_with("pull failed")), "{report:?}");

    std::fs::rename(&moved, world.bare_path()).expect("bring the remote back");
    b.clock.set(100_000);
    let healed = b.refresh();
    assert_eq!(healed.fast_forwarded, ["main"], "{healed:?}");
    assert_eq!(b.watcher.sync_status().problem, None);
}

#[test]
fn test_store_watcher_standing_says_when_the_model_is_stale_against_the_code() {
    let (_world, _a, mut b) = shared(GitKind::HiddenRefs);
    let old_head = git_in(&b.peer.project_dir, &["rev-parse", "HEAD"]);
    let identity = ProjectIdentity::of_project(None, &b.peer.project_dir).expect("identity");
    let current = b.peer.store.read(&ModelAt::Working { branch: &branch("main") }).expect("read").expect("model");
    let meta = StateMeta {
        describes: Some(Describes::new(identity, &old_head).expect("describes")),
        serial: current.meta.as_ref().expect("meta").serial.next().expect("serial"),
        ..current.meta.clone().expect("meta")
    };
    b.peer
        .store
        .write(&WriteRequest {
            branch: &branch("main"),
            files: &current.files,
            meta: Some(&meta),
            expected: &Expected::At(current.revision),
            merged_from: None,
            when_ms: 1,
        })
        .expect("write");
    commit_file(&b.peer.project_dir, "more code");

    b.refresh();
    let StoreStanding { freshness, .. } = b.watcher.sync_status().clone();
    assert_eq!(freshness, Some(Freshness::Behind { commits: 1 }));
}

#[test]
fn test_store_watcher_standing_is_not_recomputed_while_nothing_moved() {
    let world = World::new(WorldKind::HiddenRefs);
    let mut peer = git_peer(GitKind::HiddenRefs, world.bare_path(), 1);
    project_with_main(&peer);
    put_model(&peer, "main", "guide", None);
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&reads);
    peer.store = Arc::new(SpyStore::new(Arc::clone(&peer.store), move |at| {
        if matches!(at, ModelAt::Working { .. }) {
            counted.fetch_add(1, Ordering::SeqCst);
        }
    }));
    let mut rig = Rig::new(peer, RepoConfig::default(), true);

    rig.refresh();
    let after_first = reads.load(Ordering::SeqCst);
    assert!(after_first > 0, "the first refresh works the standing out");
    rig.clock.set(10_000);
    rig.refresh();
    assert_eq!(reads.load(Ordering::SeqCst), after_first, "nothing moved: no model was read again");

    put_model(&rig.peer, "main", "edited", None);
    rig.clock.set(20_000);
    rig.refresh();
    assert!(reads.load(Ordering::SeqCst) > after_first, "a local edit recomputes it");
}

#[test]
fn test_store_watcher_failed_fetch_shows_no_credentials_in_warnings_or_standing() {
    let world = World::new(WorldKind::HiddenRefs);
    let peer = git_peer(GitKind::HiddenRefs, world.bare_path(), 1);
    project_with_main(&peer);
    put_model(&peer, "main", "guide", None);
    // Nothing listens on port 1 of the loopback: the fetch fails at once, without a network.
    let url = "https://user:sekrit@127.0.0.1:1/models.git?token=hunter2";
    git_in(&peer.project_dir, &["remote", "set-url", "origin", url]);
    let config = RepoConfig { fetch_interval: Some(FETCH_EVERY), ..RepoConfig::default() };
    let mut rig = Rig::new(peer, config, true);

    let report = rig.refresh();
    let standing = rig.watcher.sync_status().clone();
    let said = format!("{:?} {:?}", report.warnings, standing.problem);
    assert!(said.contains("failed"), "the fetch failure is reported: {said}");
    for secret in ["sekrit", "hunter2", "user:"] {
        assert!(!said.contains(secret), "{secret} leaked: {said}");
    }
}

#[test]
fn test_store_watcher_without_a_project_origin_fetches_the_store_and_does_not_warn() {
    let (_world, a, mut b) = shared(GitKind::Sidecar);
    assert!(git_in(&b.peer.project_dir, &["remote"]).is_empty(), "the project has no remote");
    put_model(&a, "main", "from a", None);
    sync(&a).push(&branch("main")).expect("push");

    b.clock.set(100_000);
    let report = b.refresh();
    assert!(report.warnings.is_empty(), "{report:?}");
    assert_eq!(report.fast_forwarded, ["main"], "the store was still fetched: {report:?}");
}
