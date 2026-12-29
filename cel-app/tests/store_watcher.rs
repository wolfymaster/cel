//! The repository watcher over the stores that keep models outside the project's `.cel/`
//! (hidden refs, a sidecar), with local bare repositories as remotes: which branches are layers,
//! when they retire, and what the background fast-forward does and refuses to do.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cel_app::{
    App, AppChange, AppConfig, AutoSync, Describes, Error, Expected, Freshness, InMemoryLayerStore, Keep, LayerRecord,
    LayerStore, LinkedBranch, ModelAt, NarrationLimits, PlanStore, ProjectIdentity, RefreshReport, RepoConfig,
    RepoWatcher, RetireReason, Serial, StateMeta, StoreStanding, StoredModel, SyncSettings, SyncState, Syncer,
    WriteRequest,
};
use cel_core::{
    Codebase, Error as CoreError, LifecycleEvent, LifecycleState, NewRule, Op, Plan, PlanRef, Release, deserialize_cel,
    serialize_cel,
};
use cel_rules::EngineRegistry;
use common::remote_rig::{BUCKET_PREFIX, GitKind, Peer, World, WorldKind, annotation, description, git_peer};
use common::spy_store::SpyStore;
use common::store_support::{branch, commit_file, git_in, model_files_with_elements};
use common::{CountingEntropy, FakeClock, TestApp};

const GIT_KINDS: [GitKind; 2] = [GitKind::HiddenRefs, GitKind::Sidecar];
const FETCH_EVERY: Duration = Duration::from_secs(10);

const RECORD_KINDS: [WorldKind; 3] = [WorldKind::HiddenRefs, WorldKind::Sidecar, WorldKind::ObjectStore];

fn world_of(kind: GitKind) -> WorldKind {
    match kind {
        GitKind::HiddenRefs => WorldKind::HiddenRefs,
        GitKind::Sidecar => WorldKind::Sidecar,
    }
}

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
    let mut cel = deserialize_cel(&model_files_with_elements(guide)).expect("load").cel;
    if let Some(node) = extra_node {
        cel.model.nodes.insert(common::id(node), common::node(node, "service", None, &[]));
    }
    let files = serialize_cel(&cel).expect("serialize");
    let (meta, expected) = match &current {
        Some(model) => {
            let before = model.meta.clone().expect("meta");
            (
                StateMeta { serial: before.serial.next().expect("serial"), ..before },
                Expected::At(model.revision.clone()),
            )
        }
        None => (
            StateMeta {
                lineage: peer.services.lineage().expect("lineage"),
                serial: Serial::FIRST,
                describes: Vec::new(),
            },
            Expected::Absent,
        ),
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
        Self::over(peer, repo_config, sync, Arc::new(InMemoryLayerStore::new()))
    }

    /// A rig whose app reads the layer records from the peer's own store, as a server does.
    fn over_records(peer: Peer, repo_config: RepoConfig) -> Self {
        let layers = peer.store.layer_store().expect("layer store");
        Self::over(peer, repo_config, true, layers)
    }

    fn over(peer: Peer, repo_config: RepoConfig, sync: bool, layers: Arc<dyn LayerStore>) -> Self {
        let clock = FakeClock::default();
        clock.set(1_000);
        let mut watcher = RepoWatcher::new(peer.project.clone(), Arc::clone(&peer.store), repo_config, clock.clone())
            .expect("watcher");
        if sync {
            watcher = watcher
                .with_sync(SyncSettings {
                    services: peer.services.clone(),
                    config: peer.config.clone(),
                    narration: NarrationLimits::default(),
                    owner: "watcher".to_owned(),
                    branch: None,
                })
                .expect("sync");
        }
        let app = App::new(layers, Arc::new(watcher.facts()), clock.clone(), CountingEntropy(0), AppConfig::default())
            .expect("app")
            .with_stored_base(watcher.stored_base(peer.services.clone()));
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
fn shared(kind: WorldKind) -> (World, Peer, Rig) {
    let world = World::new(kind);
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
    SyncerOwner {
        peer,
        engines: EngineRegistry::with_defaults().expect("engines"),
        narration: NarrationLimits::default(),
    }
}

struct SyncerOwner<'a> {
    peer: &'a Peer,
    engines: EngineRegistry,
    narration: NarrationLimits,
}

impl SyncerOwner<'_> {
    fn syncer(&self) -> Syncer<'_> {
        let peer = self.peer;
        Syncer::new(&*peer.store, &peer.project, &peer.services, &peer.config, &self.engines, &self.narration, "dev")
    }

    fn push(&self, on: &cel_app::BranchName) -> Result<cel_app::PushReport, Error> {
        self.syncer().push(on)
    }

    fn pull(&self, on: &cel_app::BranchName, theirs: bool) -> Result<cel_app::PullReport, Error> {
        self.syncer().pull(on, theirs)
    }
}

fn remote_guide_of(peer: &Peer, on: &str) -> String {
    let model = peer.store.read(&ModelAt::Working { branch: &branch(on) }).expect("read").expect("model");
    deserialize_cel(&model.files).expect("load").cel.guide.expect("guide")
}

#[test]
fn test_store_watcher_fast_forwards_a_remote_change_and_reports_in_sync() {
    for kind in GIT_KINDS {
        let name = kind_name(kind);
        let (_world, a, mut b) = shared(world_of(kind));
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
        let (world, a, mut b) = shared(world_of(kind));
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
        let (world, _a, mut b) = shared(world_of(kind));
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
        let (_world, a, b) = shared(world_of(kind));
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
    let (world, a, mut b) = shared(WorldKind::Sidecar);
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
fn test_store_watcher_a_record_the_bucket_will_not_serve_is_a_problem_naming_it() {
    let (world, a, mut b) = shared(WorldKind::ObjectStore);
    a.edit_draft("plan", |record| record.spec = Some("# Spec\n".to_owned()));
    sync(&a).push(&branch("main")).expect("a sends the record");
    world.s3().fail_prefix(&format!("{BUCKET_PREFIX}/objects/"), 403);

    b.clock.set(100_000);
    let report = b.refresh();
    let problem = b.watcher.sync_status().problem.clone().expect("a problem");
    assert!(problem.starts_with("pull failed") && problem.contains("drafts/plan"), "{problem}");
    assert!(report.warnings.iter().any(|w| w.contains("drafts/plan")), "{report:?}");
    assert!(b.peer.draft("plan").is_none());

    world.s3().clear_faults();
    b.clock.set(200_000);
    b.refresh();
    assert_eq!(b.watcher.sync_status().problem, None);
    assert!(b.peer.draft("plan").is_some());
}

#[test]
fn test_store_watcher_standing_says_when_the_model_is_stale_against_the_code() {
    let (_world, _a, mut b) = shared(WorldKind::HiddenRefs);
    let old_head = git_in(&b.peer.project_dir, &["rev-parse", "HEAD"]);
    let identity = ProjectIdentity::of_project(None, &b.peer.project_dir).expect("identity");
    let current = b.peer.store.read(&ModelAt::Working { branch: &branch("main") }).expect("read").expect("model");
    let meta = StateMeta {
        describes: vec![Describes::new(identity, &old_head).expect("describes")],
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
    let (_world, a, mut b) = shared(WorldKind::Sidecar);
    assert!(git_in(&b.peer.project_dir, &["remote"]).is_empty(), "the project has no remote");
    put_model(&a, "main", "from a", None);
    sync(&a).push(&branch("main")).expect("push");

    b.clock.set(100_000);
    let report = b.refresh();
    assert!(report.warnings.is_empty(), "{report:?}");
    assert_eq!(report.fast_forwarded, ["main"], "the store was still fetched: {report:?}");
}

/// A record of the layer `plan` that both a teammate and the watcher's developer hold, level with
/// the remote.
fn shared_plan(kind: WorldKind) -> (World, Peer, Rig) {
    let (world, a, b) = shared(kind);
    a.edit_draft("plan", |record| record.narration.annotations.push(annotation("a1", "a", 10)));
    sync(&a).push(&branch("main")).expect("a sends the record");
    let config = RepoConfig { fetch_interval: Some(FETCH_EVERY), ..RepoConfig::default() };
    let b = Rig::over_records(b.peer, config);
    sync(&b.peer).pull(&branch("main"), false).expect("b brings it in");
    b.peer.edit_draft("plan", |_| {});
    sync(&b.peer).push(&branch("main")).expect("b shares its copy");
    (world, a, b)
}

fn arrived_layers(events: &mut tokio::sync::broadcast::Receiver<cel_app::AppEvent>) -> Vec<String> {
    let mut layers = Vec::new();
    while let Ok(event) = events.try_recv() {
        if event.change == cel_app::AppChange::RecordArrived {
            layers.extend(event.layer);
        }
    }
    layers
}

#[test]
fn test_store_watcher_announces_a_teammates_narration_that_fast_forwards_the_record() {
    for kind in RECORD_KINDS {
        let name = kind.name();
        let (_world, a, mut b) = shared_plan(kind);
        a.edit_draft("plan", |record| record.narration.annotations.push(annotation("a2", "a", 20)));
        sync(&a).push(&branch("main")).expect("a sends the news");
        let mut events = b.app.subscribe();

        b.clock.set(100_000);
        let report = b.refresh();
        assert_eq!(report.records_arrived, ["plan"], "{name}: {report:?}");
        assert_eq!(arrived_layers(&mut events), ["plan"], "{name}: the stream is woken for the layer");
        assert_eq!(b.peer.draft("plan").expect("record").narration.annotations.len(), 2, "{name}");
        assert_eq!(
            b.peer.draft("plan").map(|record| record.narration),
            a.draft("plan").map(|record| record.narration),
            "{name}"
        );

        b.clock.set(200_000);
        assert!(b.refresh().records_arrived.is_empty(), "{name}: nothing new, nothing announced");
        assert!(arrived_layers(&mut events).is_empty(), "{name}");
    }
}

#[test]
fn test_store_watcher_merges_a_record_both_sides_narrated_and_warns_about_what_it_decided() {
    for kind in RECORD_KINDS {
        let name = kind.name();
        let (_world, a, mut b) = shared_plan(kind);
        a.edit_draft("plan", |record| {
            record.narration.annotations.push(annotation("a2", "a", 20));
            record.narration.description = Some(description("a", 60));
        });
        sync(&a).push(&branch("main")).expect("a sends its side");
        b.peer.edit_draft("plan", |record| {
            record.narration.annotations.push(annotation("b2", "b", 30));
            record.narration.description = Some(description("b", 80));
        });
        let mut events = b.app.subscribe();

        b.clock.set(100_000);
        let report = b.refresh();
        assert_eq!(report.records_arrived, ["plan"], "{name}: {report:?}");
        assert!(report.warnings.iter().any(|w| w.contains("superseded")), "{name}: {report:?}");
        assert_eq!(arrived_layers(&mut events), ["plan"], "{name}");
        let record = b.peer.draft("plan").expect("record");
        let ids: Vec<&str> = record.narration.annotations.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["a1", "a2", "b2"], "{name}: both sides' annotations");
        assert_eq!(record.narration.description, Some(description("b", 80)), "{name}");

        b.clock.set(200_000);
        let again = b.refresh();
        assert!(again.warnings.is_empty() && again.records_arrived.is_empty(), "{name}: said once: {again:?}");
    }
}

#[test]
fn test_store_watcher_warns_once_about_a_record_it_cannot_merge() {
    for kind in RECORD_KINDS {
        let name = kind.name();
        let (_world, a, mut b) = shared_plan(kind);
        a.edit_draft("plan", |record| record.state = LifecycleState::Proposed);
        sync(&a).push(&branch("main")).expect("a sends its side");
        b.peer.edit_draft("plan", |record| record.state = LifecycleState::Approved);

        b.clock.set(100_000);
        let first = b.refresh();
        assert!(first.warnings.iter().any(|w| w.contains("drafts/plan")), "{name}: {first:?}");
        assert!(first.records_arrived.is_empty(), "{name}");
        b.clock.set(200_000);
        assert!(b.refresh().warnings.is_empty(), "{name}: not repeated while it stays so");
    }
}

#[test]
fn test_store_watcher_announces_the_plans_a_teammate_changed() {
    let (_world, a, b) = shared(WorldKind::ObjectStore);
    let plans = |peer: &Peer| PlanStore::in_dir(peer.store.plans_dir().expect("plans dir").expect("a place for plans"));
    plans(&a).create(&Plan::new("work", "w").expect("plan")).expect("create");
    plans(&a).create_release(&Release::new("v2", "Two").expect("release")).expect("create");
    sync(&a).push(&branch("main")).expect("a sends the plan");

    let config = RepoConfig { fetch_interval: Some(FETCH_EVERY), ..RepoConfig::default() };
    let mut b = Rig::over_records(b.peer, config);
    b.app = b.app.with_plans(plans(&b.peer));
    let mut events = b.app.subscribe();
    b.clock.set(100_000);
    let report = b.refresh();
    assert_eq!((report.plans_arrived, report.releases_arrived), (vec!["work".to_owned()], vec!["v2".to_owned()]));
    assert_eq!(b.app.get_plan("work").expect("plan").title, "w");
    let mut changes = Vec::new();
    while let Ok(event) = events.try_recv() {
        changes.push(event.change);
    }
    assert!(changes.contains(&AppChange::PlanChanged { name: "work".to_owned() }), "{changes:?}");
    assert!(changes.contains(&AppChange::ReleaseChanged { name: "v2".to_owned() }), "{changes:?}");
}

/// `shared`, with the second developer's watcher keeping both sides level by itself. It syncs from
/// its second refresh on.
fn auto_synced(kind: WorldKind) -> (World, Peer, Rig) {
    let (world, a, b) = shared(kind);
    let config =
        RepoConfig { fetch_interval: Some(FETCH_EVERY), auto_sync: Some(AutoSync::default()), ..RepoConfig::default() };
    let mut b = Rig::over_records(b.peer, config);
    b.refresh();
    b.refresh();
    (world, a, b)
}

/// The guide of `main` as the remote has it.
fn shared_guide(peer: &Peer) -> String {
    let remote = peer.store.remote().expect("remote");
    remote.fetch().expect("fetch");
    let model = remote.read_remote(&branch("main")).expect("read").expect("model");
    deserialize_cel(&model.files).expect("load").cel.guide.expect("guide")
}

#[test]
fn test_store_watcher_auto_sync_sends_a_change_before_the_next_fetch() {
    for kind in RECORD_KINDS {
        let name = kind.name();
        let (_world, a, mut b) = auto_synced(kind);
        put_model(&b.peer, "main", "guide by b", None);
        b.peer.edit_draft("idea", |_| {});
        b.clock.set(2_000);
        assert!(b.refresh().pushed.is_empty(), "{name}: a change waits, so a burst is sent once");

        b.clock.set(6_000);
        let report = b.refresh();
        assert!(report.pushed.contains(&"main".to_owned()), "{name}: {report:?}");
        assert!(report.pushed.iter().any(|sent| sent.contains("idea")), "{name}: {report:?}");
        assert_eq!(shared_guide(&a), "guide by b", "{name}");
        assert_eq!(b.watcher.sync_status().sync, Some(SyncState::InSync), "{name}");
        b.clock.set(100_000);
        assert!(b.refresh().pushed.is_empty(), "{name}: sent once");
    }
}

#[test]
fn test_store_watcher_auto_sync_merges_and_shows_a_conflict_until_it_is_resolved() {
    let (_world, a, mut b) = auto_synced(WorldKind::ObjectStore);
    put_model(&a, "main", "guide", Some("extra"));
    sync(&a).push(&branch("main")).expect("push");
    put_model(&b.peer, "main", "guide by b", None);
    b.clock.set(100_000);
    let report = b.refresh();
    assert_eq!((report.merged, report.pushed), (vec!["main".to_owned()], vec!["main".to_owned()]));

    sync(&a).pull(&branch("main"), false).expect("pull");
    put_model(&a, "main", "guide by a", Some("extra"));
    sync(&a).push(&branch("main")).expect("push");
    put_model(&b.peer, "main", "another by b", Some("extra"));
    b.clock.set(200_000);
    let report = b.refresh();
    assert!(report.pushed.is_empty(), "{report:?}");
    let problem = b.watcher.sync_status().problem.clone().expect("a problem");
    assert!(problem.contains("main is not sent until its 1 conflict(s) are resolved"), "{problem}");
    assert_eq!(remote_guide_of(&b.peer, "main"), "another by b");
    assert_eq!(shared_guide(&a), "guide by a");

    b.clock.set(300_000);
    let quiet = b.refresh();
    assert!(quiet.warnings.is_empty(), "said once: {quiet:?}");
    b.peer.edit_draft("idea", |_| {});
    b.clock.set(306_000);
    assert_eq!(b.refresh().pushed.len(), 1, "a conflict does not slow down the rest");

    assert!(b.watcher.sync_status().conflicts);
    let desk = b.watcher.conflicts().expect("a store with a remote");
    let open = desk.open().expect("list").remove(0);
    let target = &open.conflicts[0].conflict.target;
    desk.settle(&open.branch, target, Keep::Theirs, open.remote.as_ref()).expect("settle");
    b.clock.set(306_500);
    b.refresh();
    let standing = b.watcher.sync_status();
    assert_eq!((standing.conflicts, &standing.problem), (false, &None), "the header follows at once");
    assert_eq!(remote_guide_of(&b.peer, "main"), "guide by a");
}

#[test]
fn test_store_watcher_auto_sync_waits_longer_after_each_failure_and_then_sends() {
    let (world, a, b) = shared(WorldKind::ObjectStore);
    let fetch_interval = Some(Duration::from_secs(40));
    let config = RepoConfig { fetch_interval, auto_sync: Some(AutoSync::default()), ..RepoConfig::default() };
    let mut b = Rig::over_records(b.peer, config);
    b.refresh();
    b.refresh();
    put_model(&b.peer, "main", "guide by b", None);
    world.s3().fail_prefix("", 403);

    let (mut tried_at, mut warnings) = (Vec::new(), 0);
    for second in 2..=200 {
        let asked = world.s3().request_count();
        b.clock.set(second * 1_000);
        warnings += b.refresh().warnings.len();
        if world.s3().request_count() > asked {
            tried_at.push(second);
        }
    }
    assert_eq!(warnings, 1, "the same problem is said once");
    assert_eq!(b.watcher.sync_status().sync, Some(SyncState::Ahead), "how it stands needs no bucket");
    assert!(b.watcher.sync_status().problem.as_ref().is_some_and(|p| p.starts_with("sync failed")));
    let waits: Vec<u64> = tried_at.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert!(waits.len() >= 5, "{waits:?}");
    // Each wait is drawn from half of its longest to all of it, seen in steps of a second.
    for (wait, longest) in waits.iter().zip([5, 10, 20, 40].into_iter().chain(std::iter::repeat(40))) {
        assert!((longest / 2..=longest + 1).contains(wait), "{wait} s where at most {longest} was due: {waits:?}");
    }

    world.s3().clear_faults();
    b.clock.set(300_000);
    assert_eq!(b.refresh().pushed, ["main"]);
    assert_eq!(shared_guide(&a), "guide by b");
    assert_eq!(b.watcher.sync_status().problem, None);
    put_model(&b.peer, "main", "another by b", None);
    b.clock.set(305_000);
    assert_eq!(b.refresh().pushed, ["main"], "back to the usual pace");
}

#[test]
fn test_store_watcher_auto_sync_starts_while_the_bucket_is_down_and_sends_what_an_earlier_run_could_not() {
    let (world, a, mut b) = auto_synced(WorldKind::ObjectStore);
    world.s3().fail_prefix("", 403);
    put_model(&b.peer, "main", "guide by b", None);
    let unsent = b.watcher.push_unsent().expect("something waited");
    assert!(unsent.pushed.is_empty() && unsent.warnings.len() == 1, "{unsent:?}");

    let config =
        RepoConfig { fetch_interval: Some(FETCH_EVERY), auto_sync: Some(AutoSync::default()), ..RepoConfig::default() };
    let asked = world.s3().request_count();
    let mut restarted = Rig::over_records(b.peer, config);
    assert!(restarted.refresh().base_changed, "shows the model on disk");
    assert_eq!(world.s3().request_count(), asked, "a start waits for no bucket");
    restarted.refresh();
    assert!(restarted.watcher.sync_status().problem.is_some());

    world.s3().clear_faults();
    restarted.clock.set(12_000);
    assert_eq!(restarted.refresh().pushed, ["main"]);
    assert_eq!(shared_guide(&a), "guide by b");
}

#[test]
fn test_store_watcher_push_unsent_sends_the_last_changes_only_with_auto_sync() {
    let (_world, a, mut b) = auto_synced(WorldKind::ObjectStore);
    assert!(b.watcher.push_unsent().is_none(), "nothing waits");
    put_model(&b.peer, "main", "guide by b", None);
    assert_eq!(b.watcher.push_unsent().expect("something waited").pushed, ["main"]);
    assert_eq!(shared_guide(&a), "guide by b");

    let (_world, a, mut b) = shared(WorldKind::ObjectStore);
    b.refresh();
    put_model(&b.peer, "main", "guide by b", None);
    assert!(b.watcher.push_unsent().is_none());
    assert_eq!(shared_guide(&a), "guide");
}

/// A server's app over a `main` model of each kind of store, with a draft that adds the node `extra`.
fn drafted(kind: WorldKind) -> (World, Rig) {
    let world = World::new(kind);
    let peer = world.peer();
    project_with_main(&peer);
    put_model(&peer, "main", "guide", None);
    let mut rig = Rig::over_records(peer, RepoConfig::default());
    rig.refresh();
    draft(&rig, "plan", "extra", None);
    (world, rig)
}

fn draft(rig: &Rig, layer: &str, id: &str, parent: Option<&str>) {
    rig.app.create_layer(layer).expect("layer");
    let node = common::node(id, "service", parent, &[]);
    rig.app.apply_ops(layer, &[Op::AddNode { node }]).expect("ops");
}

fn stored_main(rig: &Rig) -> StoredModel {
    rig.peer.store.read(&ModelAt::Branch(&branch("main"))).expect("read").expect("a model")
}

#[test]
fn test_promote_folds_a_draft_into_the_stored_model_and_marks_it_merged() {
    for kind in RECORD_KINDS {
        let (_world, mut rig) = drafted(kind);
        let name = kind.name();
        let before = stored_main(&rig);
        assert!(rig.app.layer("plan").expect("layer").promotable, "{name}");

        assert!(rig.app.promote("plan").expect("promote"), "{name}");

        let after = stored_main(&rig);
        let cel = deserialize_cel(&after.files).expect("load").cel;
        assert!(cel.model.nodes.contains_key(&common::id("extra")), "{name}");
        assert_eq!(cel.guide.as_deref(), Some("guide"), "{name}: the rest of the files is kept");
        let (before, after) = (before.meta.expect("meta"), after.meta.expect("meta"));
        assert_eq!((&after.lineage, after.serial), (&before.lineage, before.serial.next().expect("next")), "{name}");
        assert_eq!(after.describes.len(), 1, "{name}: it describes the code it was merged over");
        let layer = rig.app.layer("plan").expect("layer");
        assert_eq!((layer.state, layer.promotable), (LifecycleState::Merged, false), "{name}");
        assert_eq!(rig.app.base(), cel.model, "{name}: shown before the next refresh");

        rig.clock.set(10_000);
        rig.refresh();
        assert_eq!(rig.app.base(), cel.model, "{name}");
        assert!(!rig.app.promote("plan").expect("again"), "{name}: promoting twice changes nothing");
        assert_eq!(stored_main(&rig).meta.expect("meta").serial, after.serial, "{name}");

        // As after a run that stopped between writing the model and marking the layer.
        let half_done = LayerRecord {
            state: LifecycleState::Drafting,
            ..rig.peer.store.layer_store().expect("layers").get("plan").expect("get").expect("record")
        };
        rig.peer.store.layer_store().expect("layers").put(half_done).expect("put");
        assert!(rig.app.promote("plan").expect("finish"), "{name}");
        assert_eq!(rig.app.layer("plan").expect("layer").state, LifecycleState::Merged, "{name}");
        assert_eq!(stored_main(&rig).meta.expect("meta").serial, after.serial, "{name}: nothing is written twice");
    }
}

#[test]
fn test_promote_refuses_and_changes_nothing_while_something_is_in_the_way() {
    let (_world, rig) = drafted(WorldKind::Sidecar);
    let before = stored_main(&rig).content;
    let linked =
        |merged| LinkedBranch { codebase: "api".into(), branch: "feat".into(), commit: "c".repeat(40), merged };
    rig.app.link_branch("plan", linked(false)).expect("link");
    assert!(!rig.app.layer("plan").expect("layer").promotable);
    let waiting = rig.app.promote("plan");
    assert!(matches!(&waiting, Err(Error::CodeNotMerged { branches, .. }) if branches == "api feat"), "{waiting:?}");

    draft(&rig, "child", "leaf", Some("db"));
    let mut without_parent = deserialize_cel(&stored_main(&rig).files).expect("load").cel;
    without_parent.model.nodes.remove(&common::id("db"));
    without_parent.model.edges.clear();
    let stored = stored_main(&rig);
    let meta = stored.meta.expect("meta");
    rig.peer
        .store
        .write(&WriteRequest {
            branch: &branch("main"),
            files: &serialize_cel(&without_parent).expect("serialize"),
            meta: Some(&StateMeta { serial: meta.serial.next().expect("next"), ..meta }),
            expected: &Expected::At(stored.revision),
            merged_from: None,
            when_ms: 5_000,
        })
        .expect("write");
    let changed = stored_main(&rig).content;
    assert_ne!(changed, before);
    assert!(matches!(rig.app.promote("child"), Err(Error::LayerDoesNotFit { .. })));

    draft(&rig, "gone", "lost", None);
    rig.app.transition("gone", LifecycleEvent::Abandon).expect("abandon");
    assert!(matches!(rig.app.promote("gone"), Err(Error::LayerTerminal { .. })));
    assert!(matches!(rig.app.promote("nope"), Err(Error::UnknownLayer(_))));

    assert_eq!(stored_main(&rig).content, changed);
    assert_eq!(rig.app.layer("child").expect("layer").state, LifecycleState::Drafting);
    rig.app.link_branch("plan", linked(true)).expect("merged now");
    assert!(rig.app.promote("plan").expect("promote"));
}

fn reads_rule(message: &str) -> NewRule {
    serde_json::from_value(serde_json::json!({
        "name": "no-calls", "severity": "must", "message": message,
        "spec": {"kind": "edge-filter", "when": [{"src_under": "api"}]},
    }))
    .expect("rule")
}

#[test]
fn test_save_rule_changes_only_the_rule_file_and_is_checked_at_once() {
    for kind in RECORD_KINDS {
        let (_world, mut rig) = drafted(kind);
        let name = kind.name();
        let before = stored_main(&rig);
        let preview = rig.app.preview_rule(reads_rule("first")).expect("preview");
        assert!(!preview.violations.is_empty(), "{name}: {preview:?}");
        assert_eq!(stored_main(&rig).content, before.content, "{name}: a preview writes nothing");
        assert!(rig.app.rules().expect("rules").is_empty(), "{name}");

        for message in ["first", "second"] {
            let saved = rig.app.save_rule(reads_rule(message)).expect("save");
            assert_eq!(rig.app.rules().expect("rules"), [saved], "{name}: replaced, not added");
        }
        let after = stored_main(&rig);
        let path = ".cel/rules/no-calls.json";
        assert!(after.files[path].contains("second"), "{name}");
        let mut rest = (*after.files).clone();
        rest.remove(path);
        assert_eq!(rest, *before.files, "{name}: every other file is kept");
        let (before, after) = (before.meta.expect("meta"), after.meta.expect("meta"));
        let next = before.serial.next().expect("next").next().expect("next");
        assert_eq!((after.lineage, after.serial), (before.lineage, next), "{name}");

        rig.clock.set(10_000);
        rig.refresh();
        assert_eq!(rig.app.rules().expect("rules").len(), 1, "{name}: the watcher finds the same base");
    }
}

fn codebase(name: &str, repo: &str) -> Codebase {
    Codebase {
        name: name.to_owned(),
        repo: repo.to_owned(),
        default_branch: None,
        folder: None,
        description: String::new(),
    }
}

/// `node` with a reference to code that names no codebase.
fn node_with_code(id: &str) -> cel_core::Node {
    let mut node = common::node(id, "service", None, &[]);
    node.code_refs = vec![serde_json::from_value(serde_json::json!({"path": "src/a.rs", "symbol": "a"})).expect("ref")];
    node
}

#[test]
fn test_add_codebase_names_the_first_one_in_every_model_layer_and_plan() {
    for kind in [WorldKind::Sidecar, WorldKind::ObjectStore] {
        let (_world, mut rig) = drafted(kind);
        let name = kind.name();
        git_in(&rig.peer.project_dir, &["config", "remote.origin.url", "https://h/api"]);
        put_model(&rig.peer, "feat", "guide", Some("on-feat"));
        rig.app.apply_ops("plan", &[Op::AddNode { node: node_with_code("coded") }]).expect("ops");
        let mut plan = Plan::new("work", "Work").expect("plan");
        plan.nodes[0].refs = vec![PlanRef { codebase: None, path: "src/a.rs".to_owned(), symbol: None, note: None }];
        let plans = PlanStore::in_memory();
        plans.create(&plan).expect("create");
        rig.app = rig.app.with_plans(plans);

        let web = codebase("web", "https://h/web");
        assert!(rig.app.add_codebase(&web, Some("api")).expect("add"), "{name}");
        assert!(!rig.app.add_codebase(&web, Some("api")).expect("again"), "{name}: adding twice changes nothing");

        for on in ["main", "feat"] {
            let stored = rig.peer.store.read(&ModelAt::Branch(&branch(on))).expect("read").expect("a model");
            let manifest = deserialize_cel(&stored.files).expect("load").cel.manifest.expect("manifest");
            assert_eq!(manifest.codebases(), [codebase("api", "https://h/api"), web.clone()], "{name} {on}");
        }
        let layer = rig.peer.store.layer_store().expect("layers").get("plan").expect("get").expect("plan");
        let named = |id: &str| {
            let model = rig.app.composed_model(std::slice::from_ref(&layer.name)).expect("composed");
            model.nodes[&common::id(id)].code_refs[0].codebase.clone()
        };
        assert_eq!(named("coded").as_deref(), Some("api"), "{name}");
        let refs = &rig.app.get_plan("work").expect("plan").nodes[0].refs;
        assert_eq!(refs[0].codebase.as_deref(), Some("api"), "{name}");

        assert_eq!(rig.app.codebases().len(), 2, "{name}: shown before the next refresh");
        rig.clock.set(10_000);
        rig.refresh();
        assert_eq!(rig.app.codebases().len(), 2, "{name}: the watcher finds the same base");
    }
}

#[test]
fn test_add_codebase_that_is_refused_writes_nothing() {
    for (kind, name, repo) in [
        (WorldKind::ObjectStore, "Web", "https://h/web"),
        (WorldKind::ObjectStore, "web", "/etc"),
        (WorldKind::ObjectStore, "api", "https://h/web"),
        (WorldKind::HiddenRefs, "web", "https://h/web"),
    ] {
        let (_world, rig) = drafted(kind);
        git_in(&rig.peer.project_dir, &["config", "remote.origin.url", "https://h/api"]);
        rig.app.apply_ops("plan", &[Op::AddNode { node: node_with_code("coded") }]).expect("ops");
        let layer = || rig.peer.store.layer_store().expect("layers").get("plan").expect("get");
        let before = (stored_main(&rig).content, layer());

        let refused = rig.app.add_codebase(&codebase(name, repo), Some("api"));
        let expected = match kind {
            WorldKind::HiddenRefs => matches!(refused, Err(Error::StoreInCodebase { .. })),
            _ => matches!(refused, Err(Error::Core(CoreError::InvalidCodebase { .. }))),
        };
        assert!(expected, "{} {name} {repo}: {refused:?}", kind.name());
        assert_eq!((stored_main(&rig).content, layer()), before, "{name} {repo}");
    }
}

#[test]
fn test_look_now_syncs_once_even_when_nothing_is_ever_fetched() {
    let world = World::new(WorldKind::ObjectStore);
    let (a, b) = (world.peer(), world.peer());
    for peer in [&a, &b] {
        project_with_main(peer);
    }
    put_model(&a, "main", "one", None);
    sync(&a).push(&branch("main")).expect("push");
    sync(&b).pull(&branch("main"), false).expect("pull");
    let mut rig = Rig::new(b, RepoConfig::default(), true);
    rig.refresh();
    put_model(&a, "main", "two", Some("later"));
    sync(&a).push(&branch("main")).expect("push");

    let has_it = |rig: &Rig| rig.app.base().nodes.contains_key(&common::id("later"));
    rig.clock.set(1_000_000);
    rig.refresh();
    assert!(!has_it(&rig), "without a fetch interval nothing arrives");
    rig.watcher.look_now();
    assert!(rig.watcher.due());
    rig.refresh();
    assert!(has_it(&rig));
}
