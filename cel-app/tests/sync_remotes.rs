//! One table of remote semantics, run against the in-memory remote and both git remotes (local
//! bare repositories): pulling, merging, conflicts, stale pushes, locks, status and deletion. What
//! only some remotes can do is switched by `WorldKind`'s capability methods.

mod common;

use std::path::PathBuf;
use std::slice::from_ref;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cel_app::{
    AnnotationStatus, BranchConflicts, BranchName, CelFiles, ConflictChange, ConflictTarget, DivergedReason, Error,
    Expected, Keep, LayerOrigin, LayerRecord, LockId, LockOperation, LockRequest, MergeNote, ModelAt, NarrationLimits,
    PullOutcome, PushOutcome, RecordNote, StateMeta, StoredModel, SyncState, Syncer, Unmergeable, WorkingState,
    WriteRequest,
};
use cel_core::{LifecycleState, deserialize_cel, serialize_cel};
use cel_rules::EngineRegistry;
use common::remote_rig::{BUCKET_PREFIX, Peer, World, WorldKind, annotation, description};
use common::spy_store::SpyStore;
use common::store_support::{branch, git_in, model_files_with_elements};

type Row = (String, ConflictChange, ConflictChange);

fn row(target: &str, ours: ConflictChange, theirs: ConflictChange) -> Row {
    (target.to_owned(), ours, theirs)
}

fn rows(conflicts: &[cel_app::ElementConflict]) -> Vec<Row> {
    conflicts.iter().map(|c| (c.target.to_string(), c.ours, c.theirs)).collect()
}

struct Dev {
    peer: Peer,
    engines: EngineRegistry,
    narration: NarrationLimits,
    name: &'static str,
    main: BranchName,
}

impl Dev {
    fn new(peer: Peer, name: &'static str, on: &str) -> Self {
        Self {
            peer,
            engines: EngineRegistry::with_defaults().expect("engines"),
            narration: NarrationLimits::default(),
            name,
            main: branch(on),
        }
    }

    fn sync(&self) -> Syncer<'_> {
        Syncer::new(
            &*self.peer.store,
            &self.peer.project,
            &self.peer.services,
            &self.peer.config,
            &self.engines,
            &self.narration,
            self.name,
        )
    }

    fn model(&self) -> Option<StoredModel> {
        self.peer.store.read(&ModelAt::Working { branch: &self.main }).expect("read")
    }

    fn write(&self, files: &CelFiles, meta: &StateMeta, expected: &Expected) {
        self.peer
            .store
            .write(&WriteRequest {
                branch: &self.main,
                files,
                meta: Some(meta),
                expected,
                merged_from: None,
                when_ms: self.peer.services.now_millis(),
            })
            .expect("write");
    }

    /// Creates the model with a fresh lineage, like `cel init` does.
    fn init(&self, guide: &str) {
        let meta = StateMeta {
            lineage: self.peer.services.lineage().expect("lineage"),
            serial: cel_app::Serial::FIRST,
            describes: Vec::new(),
        };
        self.write(&model_files_with_elements(guide), &meta, &Expected::Absent);
    }

    /// Edits the cel the way a command does: one more serial, the same lineage.
    fn edit(&self, change: impl FnOnce(&mut cel_core::Cel)) {
        let current = self.model().expect("a model to edit");
        let mut cel = deserialize_cel(&current.files).expect("load").cel;
        change(&mut cel);
        let before = current.meta.expect("meta");
        let meta = StateMeta { serial: before.serial.next().expect("serial"), ..before };
        self.write(&serialize_cel(&cel).expect("serialize"), &meta, &Expected::At(current.revision));
    }

    fn rename(&self, node: &str, name: &str) {
        self.edit(|cel| {
            cel.model.nodes.get_mut(&common::id(node)).expect("node").name = name.to_owned();
        });
    }

    fn has_node(&self, node: &str) -> bool {
        let cel = deserialize_cel(&self.model().expect("model").files).expect("load").cel;
        cel.model.nodes.contains_key(&common::id(node))
    }

    fn node_name(&self, node: &str) -> String {
        let cel = deserialize_cel(&self.model().expect("model").files).expect("load").cel;
        cel.model.nodes[&common::id(node)].name.clone()
    }

    fn guide(&self) -> String {
        deserialize_cel(&self.model().expect("model").files).expect("load").cel.guide.expect("guide")
    }

    fn state(&self, fetch: bool) -> SyncState {
        self.sync().status(&self.main, fetch, None).expect("status").sync
    }
}

/// Two developers who share a model that is pushed and pulled to both.
fn synced(kind: WorldKind) -> (World, Dev, Dev) {
    synced_on(kind, "main")
}

/// Like `synced`, on a branch other than the one a git remote's `HEAD` names: git refuses to
/// delete that one.
fn synced_on(kind: WorldKind, on: &str) -> (World, Dev, Dev) {
    let world = World::new(kind);
    let (a, b) = (Dev::new(world.peer(), "a", on), Dev::new(world.peer(), "b", on));
    a.init("guide");
    assert_eq!(a.sync().push(&a.main).expect("first push").outcome, PushOutcome::Pushed);
    assert_eq!(b.sync().pull(&b.main, false).expect("first pull").outcome, PullOutcome::Adopted);
    (world, a, b)
}

#[test]
fn test_remote_pull_fast_forwards_and_both_sides_are_in_sync() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced(kind);
        let name = kind.name();
        assert_eq!(b.model().expect("model").content, a.model().expect("model").content, "{name}");
        assert_eq!((a.state(false), b.state(false)), (SyncState::InSync, SyncState::InSync), "{name}");

        a.rename("api", "api v2");
        assert_eq!(a.state(false), SyncState::Ahead, "{name}");
        assert_eq!(a.sync().push(&a.main).expect("push").outcome, PushOutcome::Pushed, "{name}");
        assert_eq!(b.state(false), SyncState::InSync, "{name}: offline status does not see the push");
        assert_eq!(b.state(true), SyncState::Behind, "{name}");

        let pull = b.sync().pull(&b.main, false).expect("pull");
        assert_eq!((pull.outcome, pull.conflicts.is_empty()), (PullOutcome::Adopted, true), "{name}");
        assert_eq!(b.node_name("api"), "api v2", "{name}");
        assert_eq!(b.state(false), SyncState::InSync, "{name}");
        assert_eq!(b.sync().pull(&b.main, false).expect("again").outcome, PullOutcome::UpToDate, "{name}");
        assert_eq!(b.sync().push(&b.main).expect("nothing to push").outcome, PushOutcome::UpToDate, "{name}");
    }
}

#[test]
fn test_fast_forward_never_merges_when_a_local_edit_lands_after_its_check() {
    for kind in WorldKind::ALL {
        let name = kind.name();
        let (_world, a, b) = synced(kind);
        let api_before = b.node_name("api");
        a.rename("api", "api by a");
        a.sync().push(&a.main).expect("push");

        let store = Arc::clone(&b.peer.store);
        let main = b.main.clone();
        let clock = b.peer.services.clone();
        let edit = move || {
            let current = store.read(&ModelAt::Working { branch: &main }).expect("read").expect("model");
            let mut cel = deserialize_cel(&current.files).expect("load").cel;
            cel.model.nodes.get_mut(&common::id("db")).expect("node").name = "db by b".to_owned();
            let before = current.meta.expect("meta");
            let meta = StateMeta { serial: before.serial.next().expect("serial"), ..before };
            store
                .write(&WriteRequest {
                    branch: &main,
                    files: &serialize_cel(&cel).expect("serialize"),
                    meta: Some(&meta),
                    expected: &Expected::At(current.revision),
                    merged_from: None,
                    when_ms: clock.now_millis(),
                })
                .expect("local edit");
        };
        let pending: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(Some(Box::new(edit)));
        let racing = SpyStore::new(Arc::clone(&b.peer.store), move |at| {
            if matches!(at, ModelAt::Working { .. })
                && let Some(edit) = pending.lock().expect("lock").take()
            {
                edit();
            }
        });
        let engines = EngineRegistry::with_defaults().expect("engines");
        let limits = NarrationLimits::default();
        let syncer = Syncer::new(&racing, &b.peer.project, &b.peer.services, &b.peer.config, &engines, &limits, "b");

        let done = syncer.fast_forward_all().expect("fast forward");
        assert!(done.adopted.is_empty() && done.failed.is_empty(), "{name}: {done:?}");
        assert_eq!((b.node_name("db"), b.node_name("api")), ("db by b".into(), api_before), "{name}: no merge");
        let state = b.peer.store.remote().expect("remote").working_state(&b.main).expect("state");
        assert!(state.conflicts.is_empty(), "{name}: {state:?}");
        assert_eq!(b.state(false), SyncState::Diverged, "{name}: left for `pull`");
    }
}

#[test]
fn test_remote_disjoint_edits_merge_cleanly() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced(kind);
        let name = kind.name();
        a.rename("api", "api by a");
        b.rename("db", "db by b");
        a.sync().push(&a.main).expect("push");
        assert_eq!(b.state(true), SyncState::Diverged, "{name}");

        let pull = b.sync().pull(&b.main, false).expect("pull");
        assert_eq!((pull.outcome, pull.conflicts.is_empty()), (PullOutcome::Merged, true), "{name}: {pull:?}");
        assert_eq!((b.node_name("api"), b.node_name("db")), ("api by a".into(), "db by b".into()), "{name}");
        assert_eq!(b.sync().push(&b.main).expect("push the merge").outcome, PushOutcome::Pushed, "{name}");
        a.sync().pull(&a.main, false).expect("a pulls the merge");
        assert_eq!(a.model().expect("model").content, b.model().expect("model").content, "{name}");
        let serial = b.model().expect("model").meta.expect("meta").serial.get();
        assert_eq!(serial, 3, "{name}: one edit each from the shared 1, so max(2, 2) + 1");
    }
}

#[test]
fn test_remote_same_element_edited_on_both_sides_is_a_conflict_until_resolved() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced(kind);
        let name = kind.name();
        a.rename("handler", "theirs");
        b.rename("handler", "ours");
        a.sync().push(&a.main).expect("push");

        let pull = b.sync().pull(&b.main, false).expect("pull");
        assert_eq!(pull.outcome, PullOutcome::Merged, "{name}");
        let targets = rows(&pull.conflicts);
        assert_eq!(targets, [row("node:handler", ConflictChange::Modified, ConflictChange::Modified)], "{name}");
        assert_eq!(b.node_name("handler"), "ours", "{name}: the local value is kept");
        assert_eq!(b.sync().status(&b.main, false, None).expect("status").conflicts.len(), 1, "{name}");

        let blocked = b.sync().push(&b.main);
        assert!(matches!(blocked, Err(Error::UnresolvedConflicts { count: 1, .. })), "{name}: {blocked:?}");

        let resolved = b.sync().pull(&b.main, true).expect("pull --theirs");
        assert!(resolved.conflicts.is_empty(), "{name}");
        assert_eq!(b.node_name("handler"), "theirs", "{name}");
        assert!(b.sync().push(&b.main).is_ok(), "{name}: resolved");
    }
}

#[test]
fn test_remote_take_theirs_resolves_in_the_pull_that_finds_the_conflict() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced(kind);
        a.rename("handler", "theirs");
        b.rename("handler", "ours");
        a.sync().push(&a.main).expect("push");
        let pull = b.sync().pull(&b.main, true).expect("pull");
        assert!(pull.conflicts.is_empty(), "{}", kind.name());
        assert_eq!(b.node_name("handler"), "theirs", "{}", kind.name());
    }
}

#[test]
fn test_remote_identical_edits_are_not_a_conflict() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced(kind);
        a.rename("handler", "same");
        b.rename("handler", "same");
        a.sync().push(&a.main).expect("push");
        let pull = b.sync().pull(&b.main, false).expect("pull");
        assert!(pull.conflicts.is_empty(), "{}: {pull:?}", kind.name());
        assert_eq!(b.node_name("handler"), "same", "{}", kind.name());
    }
}

#[test]
fn test_remote_a_document_both_sides_changed_is_a_conflict_and_one_side_is_not() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced(kind);
        let name = kind.name();
        a.edit(|cel| cel.guide = Some("a's guide".to_owned()));
        b.edit(|cel| cel.guide = Some("b's guide".to_owned()));
        a.sync().push(&a.main).expect("push");
        let pull = b.sync().pull(&b.main, false).expect("pull");
        let targets = rows(&pull.conflicts);
        assert_eq!(targets, [row("file:.cel/guide.md", ConflictChange::Modified, ConflictChange::Modified)], "{name}");
        assert_eq!(b.guide(), "b's guide", "{name}");

        let (_world, a, b) = synced(kind);
        a.edit(|cel| cel.guide = Some("only a".to_owned()));
        b.rename("db", "db by b");
        a.sync().push(&a.main).expect("push");
        let pull = b.sync().pull(&b.main, false).expect("pull");
        assert!(pull.conflicts.is_empty(), "{name}: {pull:?}");
        assert_eq!((b.guide(), b.node_name("db")), ("only a".to_owned(), "db by b".to_owned()), "{name}");
    }
}

#[test]
fn test_remote_stale_push_is_refused_and_says_to_pull() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced(kind);
        let name = kind.name();
        a.rename("api", "api by a");
        a.sync().push(&a.main).expect("push");
        b.rename("db", "db by b");
        let refused = b.sync().push(&b.main).expect_err("b's view of the remote is old");
        assert!(matches!(refused, Error::StalePush { .. }), "{name}: {refused:?}");
        assert!(refused.to_string().contains("run cel pull"), "{name}: {refused}");
        b.sync().pull(&b.main, false).expect("pull");
        assert_eq!(b.sync().push(&b.main).expect("then push").outcome, PushOutcome::Pushed, "{name}");
    }
}

#[test]
fn test_remote_a_push_the_remote_refuses_leaves_it_untouched() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced(kind);
        let name = kind.name();
        b.rename("db", "db by b");
        a.rename("api", "api by a");
        a.sync().push(&a.main).expect("push");
        let remote_before = a.model().expect("model").content;
        let refused = b.sync().push(&b.main);
        assert!(matches!(refused, Err(Error::StalePush { .. })), "{name}: {refused:?}");
        let remote = b.peer.store.remote().expect("remote");
        remote.fetch().expect("fetch");
        let on_remote = remote.read_remote(&b.main).expect("read").expect("model");
        assert_eq!(on_remote.content, remote_before, "{name}: a's push is intact on the remote");
    }
}

#[test]
fn test_remote_lineage_mismatch_is_refused_both_ways() {
    for kind in WorldKind::ALL {
        let world = World::new(kind);
        let (a, b) = (Dev::new(world.peer(), "a", "main"), Dev::new(world.peer(), "b", "main"));
        a.init("one");
        b.init("two");
        a.sync().push(&a.main).expect("push");
        let pull = b.sync().pull(&b.main, false);
        assert!(matches!(pull, Err(Error::LineageMismatch { .. })), "{}: {pull:?}", kind.name());
        b.sync().status(&b.main, true, None).expect("status still works");
        let push = b.sync().push(&b.main);
        assert!(matches!(push, Err(Error::LineageMismatch { .. })), "{}: {push:?}", kind.name());
    }
}

#[test]
fn test_remote_status_covers_every_sync_state() {
    for kind in WorldKind::ALL {
        let world = World::new(kind);
        let (a, b) = (Dev::new(world.peer(), "a", "main"), Dev::new(world.peer(), "b", "main"));
        let name = kind.name();
        a.init("guide");
        assert_eq!(a.state(true), SyncState::LocalOnly, "{name}");
        a.sync().push(&a.main).expect("push");
        assert_eq!(b.state(true), SyncState::RemoteOnly, "{name}");
        b.sync().pull(&b.main, false).expect("pull");
        assert_eq!(b.state(false), SyncState::InSync, "{name}");
        b.rename("db", "b");
        assert_eq!(b.state(false), SyncState::Ahead, "{name}");
        a.rename("api", "a");
        a.sync().push(&a.main).expect("push");
        assert_eq!(b.state(true), SyncState::Diverged, "{name}");
        let missing = a.sync().status(&branch("nothing"), false, None).expect("status of a branch with no model");
        assert_eq!(missing.sync, SyncState::NotStored, "{name}");
    }
}

#[test]
fn test_remote_delete_is_refused_while_conflicts_are_open() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced(kind);
        let name = kind.name();
        a.rename("api", "api by a");
        b.rename("api", "api by b");
        a.sync().push(&a.main).expect("push");
        assert_eq!(b.sync().pull(&b.main, false).expect("pull").conflicts.len(), 1, "{name}");

        let refused = b.sync().delete(&b.main);
        assert!(matches!(refused, Err(Error::UnresolvedConflicts { count: 1, .. })), "{name}: {refused:?}");
        assert!(b.model().is_some(), "{name}: nothing was deleted");
    }
}

#[test]
fn test_remote_deleting_a_model_is_not_undone_by_the_next_fetch() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced_on(kind, "topic");
        let name = kind.name();
        b.sync().delete(&b.main).expect("delete");
        assert!(b.model().is_none(), "{name}");
        assert_eq!(b.state(true), SyncState::Ahead, "{name}: the deletion waits for a push");
        let pull = b.sync().pull(&b.main, false).expect("pull");
        assert_eq!(pull.outcome, PullOutcome::StaysDeleted, "{name}");
        assert!(b.model().is_none(), "{name}: fetching did not bring it back");

        assert_eq!(b.sync().push(&b.main).expect("push the deletion").outcome, PushOutcome::Deleted, "{name}");
        assert_eq!(a.state(true), SyncState::Behind, "{name}: a sees the remote deletion");
        assert_eq!(a.sync().pull(&a.main, false).expect("pull").outcome, PullOutcome::Deleted, "{name}");
        assert!(a.model().is_none(), "{name}: the deletion propagated");
    }
}

#[test]
fn test_remote_a_deletion_never_discards_an_edit_it_did_not_see() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced_on(kind, "topic");
        let name = kind.name();
        b.sync().delete(&b.main).expect("delete");
        a.rename("api", "edited meanwhile");
        a.sync().push(&a.main).expect("push");
        let stale = b.sync().push(&b.main);
        assert!(matches!(stale, Err(Error::StalePush { .. })), "{name}: {stale:?}");
        assert_eq!(b.sync().pull(&b.main, false).expect("pull").outcome, PullOutcome::Restored, "{name}");
        assert_eq!(b.node_name("api"), "edited meanwhile", "{name}");

        let (_world, a, b) = synced_on(kind, "topic");
        a.sync().delete(&a.main).expect("delete");
        a.sync().push(&a.main).expect("push deletion");
        b.rename("api", "mine");
        assert_eq!(b.sync().pull(&b.main, false).expect("pull").outcome, PullOutcome::KeptLocal, "{name}");
        assert_eq!(b.state(false), SyncState::LocalOnly, "{name}");
        assert_eq!(b.sync().push(&b.main).expect("recreate").outcome, PushOutcome::Pushed, "{name}");
    }
}

#[test]
fn test_remote_locks_contend_expire_and_can_be_forced() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced(kind);
        let name = kind.name();
        let id: LockId = a.peer.services.lineage().expect("lineage").to_string().parse().expect("a 32 hex id");
        let ttl = Duration::from_secs(60);
        let take = |dev: &Dev| {
            let request = LockRequest {
                id: &id,
                branch: &dev.main,
                owner: "a",
                operation: LockOperation::Push,
                now_ms: dev.peer.services.now_millis(),
                ttl,
            };
            dev.peer.store.remote().expect("remote").acquire(&request)
        };
        if !kind.explicit_locks() {
            assert!(take(&a).expect("atomic").is_none(), "{name}");
            let cleared = a.sync().force_unlock(&id);
            assert!(matches!(cleared, Err(Error::LocksAtomic { .. })), "{name}: {cleared:?}");
            continue;
        }
        let held = take(&a).expect("acquire").expect("explicit lock");
        let status = b.sync().status(&b.main, false, None).expect("status");
        assert_eq!(status.lock.as_ref().map(|l| l.owner.as_str()), Some("a"), "{name}");
        let blocked = b.sync().pull(&b.main, false);
        assert!(matches!(&blocked, Err(Error::RemoteLocked { owner, .. }) if owner == "a"), "{name}: {blocked:?}");
        assert!(matches!(b.sync().push(&b.main), Err(Error::RemoteLocked { .. })), "{name}");

        b.peer.clock.set(held.expires_ms + 1);
        assert!(b.sync().status(&b.main, false, None).expect("status").lock.is_none(), "{name}: expired");
        b.sync().pull(&b.main, false).expect("an expired lock is taken over");
        assert!(b.peer.store.remote().expect("remote").current_lock(&b.main).expect("lock").is_none(), "{name}");

        a.peer.clock.set(held.expires_ms + 2);
        b.peer.clock.set(held.expires_ms + 2);
        let again = take(&a).expect("acquire").expect("lock");
        assert!(matches!(b.sync().pull(&b.main, false), Err(Error::RemoteLocked { .. })), "{name}");
        let cleared = b.sync().force_unlock(&again.id).expect("force unlock");
        assert_eq!(cleared.owner, "a", "{name}");
        b.sync().pull(&b.main, false).expect("free again");
        let unknown = b.sync().force_unlock(&again.id);
        assert!(matches!(unknown, Err(Error::UnknownLock(_))), "{name}: {unknown:?}");
    }
}

#[test]
fn test_remote_layer_records_arrive_after_a_pull() {
    for kind in record_kinds() {
        let world = World::new(kind);
        let (a, b) = (Dev::new(world.peer(), "a", "main"), Dev::new(world.peer(), "b", "main"));
        a.init("guide");
        if kind.is_git() {
            let repo = &a.peer.models_repo;
            let tree = git_in(repo, &["hash-object", "-t", "tree", "-w", "--stdin", "--literally"]);
            let record = git_in(repo, &["commit-tree", &tree, "-m", "record"]);
            git_in(repo, &["update-ref", "refs/cel/layers/feature", &record]);
            a.sync().push(&a.main).expect("push");
            b.sync().pull(&b.main, false).expect("pull");
            let arrived = git_in(&b.peer.models_repo, &["rev-parse", "refs/cel/remotes/origin/layers/feature"]);
            assert_eq!(arrived, record, "{}", kind.name());
        } else {
            a.put_draft("feature", LifecycleState::Drafting);
            a.sync().push(&a.main).expect("push");
            assert!(bucket_has(&world, &record_key("drafts", "feature", 1)), "{}", kind.name());
            b.sync().pull(&b.main, false).expect("pull");
            assert_eq!(b.draft_state("feature"), Some(LifecycleState::Drafting), "{}", kind.name());
        }
    }
}

#[test]
fn test_remote_a_branch_name_that_clashes_is_refused_clearly_on_pull() {
    for kind in WorldKind::ALL.into_iter().filter(|kind| kind.is_git()) {
        let world = World::new(kind);
        let (a, b) = (Dev::new(world.peer(), "a", "main"), Dev::new(world.peer(), "b", "main"));
        let nested = branch("topic/part");
        a.init("guide");
        let files = model_files_with_elements("nested");
        let meta = StateMeta {
            lineage: a.peer.services.lineage().expect("lineage"),
            serial: cel_app::Serial::FIRST,
            describes: Vec::new(),
        };
        let write = |dev: &Dev, on: &BranchName| {
            dev.peer
                .store
                .write(&WriteRequest {
                    branch: on,
                    files: &files,
                    meta: Some(&meta),
                    expected: &Expected::Absent,
                    merged_from: None,
                    when_ms: 1,
                })
                .expect("write");
        };
        write(&a, &nested);
        a.sync().push(&nested).expect("push nested");
        write(&b, &branch("topic"));
        let clash = b.sync().pull(&nested, false);
        assert!(matches!(clash, Err(Error::BranchNameClash { .. })), "{}: {clash:?}", kind.name());
    }
}

#[test]
fn test_remote_stores_without_a_remote_say_so() {
    let (_dir, project) = common::store_support::scratch_git();
    let spec = "hidden-refs".parse().expect("spec");
    let services = cel_app::Services::system().expect("services");
    let config = cel_app::StoreConfig::default();
    let store = cel_app::StoreRegistry::builtin()
        .open(&spec, project.clone(), None, config.clone(), services.clone())
        .expect("store");
    let engines = EngineRegistry::new();
    let limits = NarrationLimits::default();
    let sync = Syncer::new(&*store, &project, &services, &config, &engines, &limits, "me");
    let on = branch("main");
    assert!(matches!(sync.pull(&on, false), Err(Error::NoRemote { .. })));
    assert!(matches!(sync.push(&on), Err(Error::NoRemote { .. })));
    assert!(matches!(sync.status(&on, false, None), Err(Error::NoRemote { .. })));
}

/// Two developers who share a model with a leaf node `cache`.
fn synced_with_cache(kind: WorldKind) -> (World, Dev, Dev) {
    let (world, a, b) = synced(kind);
    a.edit(|cel| {
        let cache = common::node("cache", "component", None, &[]);
        cel.model.nodes.insert(cache.id.clone(), cache);
    });
    a.sync().push(&a.main).expect("push the node");
    b.sync().pull(&b.main, false).expect("pull the node");
    (world, a, b)
}

fn add_edge_to_cache(dev: &Dev) {
    dev.edit(|cel| {
        let edge = common::edge("e9", "handler", "cache");
        cel.model.edges.insert(edge.id.clone(), edge);
    });
}

fn remove_cache(dev: &Dev) {
    dev.edit(|cel| {
        cel.model.nodes.remove(&common::id("cache"));
    });
}

#[test]
fn test_remote_an_edge_into_a_node_the_other_side_removed_keeps_the_node_as_a_conflict() {
    for kind in WorldKind::ALL {
        let name = kind.name();
        // We removed the node, they added an edge into it.
        let (_world, a, b) = synced_with_cache(kind);
        remove_cache(&b);
        add_edge_to_cache(&a);
        a.sync().push(&a.main).expect("push");
        let pull = b.sync().pull(&b.main, false).expect("the merge must not fail");
        assert_eq!(pull.outcome, PullOutcome::Merged, "{name}");
        let found = rows(&pull.conflicts);
        assert_eq!(found, [row("node:cache", ConflictChange::Removed, ConflictChange::Modified)], "{name}");
        assert!(b.has_node("cache"), "{name}: the node the edge needs is back");
        assert!(matches!(b.sync().push(&b.main), Err(Error::UnresolvedConflicts { .. })), "{name}");
        assert!(b.sync().pull(&b.main, true).expect("resolve").conflicts.is_empty(), "{name}");
        assert_eq!(
            b.sync().push(&b.main).expect("nothing left to push: the resolved model is the remote one").outcome,
            PushOutcome::UpToDate,
            "{name}"
        );

        // They removed the node, we added an edge into it.
        let (_world, a, b) = synced_with_cache(kind);
        remove_cache(&a);
        add_edge_to_cache(&b);
        a.sync().push(&a.main).expect("push");
        let pull = b.sync().pull(&b.main, false).expect("the merge must not fail");
        let found = rows(&pull.conflicts);
        assert_eq!(found, [row("node:cache", ConflictChange::Modified, ConflictChange::Removed)], "{name}");
        assert!(b.has_node("cache"), "{name}");

        // Taking their removal cannot work while our edge needs the node: the conflict stays.
        let taken = b.sync().pull(&b.main, true).expect("pull --theirs");
        assert_eq!(taken.conflicts.len(), 1, "{name}: {taken:?}");
        assert!(b.has_node("cache"), "{name}: a model that does not load is never written");
    }
}

#[test]
fn test_remote_a_pruned_base_makes_one_sided_elements_conflicts() {
    for kind in [WorldKind::Fake, WorldKind::ObjectStore] {
        pruned_base_makes_one_sided_elements_conflicts(kind);
    }
}

/// Clears the history of `branch` out of the remote, as an operator who prunes would.
fn prune_history(world: &World, branch: &BranchName) {
    match world.kind {
        WorldKind::Fake => world.fake_remote().prune_history(branch),
        WorldKind::ObjectStore => {
            let cleared = world.s3().remove_prefix(&format!("models/states/{branch}/"));
            assert!(cleared > 0, "the bucket held history to prune");
        }
        other => panic!("{other:?} keeps its history in git"),
    }
}

fn pruned_base_makes_one_sided_elements_conflicts(kind: WorldKind) {
    let world = World::new(kind);
    let (a, b) = (Dev::new(world.peer(), "a", "main"), Dev::new(world.peer(), "b", "main"));
    a.init("guide");
    a.edit(|cel| {
        let cache = common::node("cache", "component", None, &[]);
        cel.model.nodes.insert(cache.id.clone(), cache);
    });
    a.sync().push(&a.main).expect("push");
    b.sync().pull(&b.main, false).expect("pull");
    remove_cache(&b);
    a.rename("api", "api by a");
    a.sync().push(&a.main).expect("push");
    prune_history(&world, &a.main);

    let pull = b.sync().pull(&b.main, false).expect("pull without a base");
    let found = rows(&pull.conflicts);
    let expected = [
        row("node:api", ConflictChange::Added, ConflictChange::Added),
        row("node:cache", ConflictChange::Removed, ConflictChange::Added),
    ];
    assert_eq!(found, expected, "{pull:?}");
    assert!(!b.has_node("cache"), "our removal is not undone by a base nobody can read");
    assert_eq!(b.node_name("api"), "api name", "ours is kept where the sides differ");
}

#[test]
fn test_remote_a_pull_that_changes_nothing_still_lets_the_next_push_through() {
    for kind in WorldKind::ALL {
        let name = kind.name();
        // Their changes are a subset of ours, and our serial is no higher than theirs.
        let (_world, a, b) = synced(kind);
        a.rename("api", "same");
        b.edit(|cel| {
            cel.model.nodes.get_mut(&common::id("api")).expect("api").name = "same".to_owned();
            cel.model.nodes.get_mut(&common::id("db")).expect("db").name = "more".to_owned();
        });
        a.sync().push(&a.main).expect("push");
        let pull = b.sync().pull(&b.main, false).expect("pull");
        assert_eq!(pull.outcome, PullOutcome::Merged, "{name}");
        assert_eq!(b.node_name("db"), "more", "{name}");
        assert_eq!(b.sync().push(&b.main).expect("push after the merge").outcome, PushOutcome::Pushed, "{name}");

        // Identical content, but theirs took more writes to get there.
        let (_world, a, b) = synced(kind);
        a.rename("api", "interim");
        a.rename("api", "same");
        b.rename("api", "same");
        a.sync().push(&a.main).expect("push");
        b.sync().pull(&b.main, false).expect("pull");
        b.rename("db", "next");
        assert_eq!(b.sync().push(&b.main).expect("push after the pull").outcome, PushOutcome::Pushed, "{name}");
        a.sync().pull(&a.main, false).expect("a pulls");
        assert_eq!(a.node_name("db"), "next", "{name}");
    }
}

#[test]
fn test_remote_adopting_the_remote_model_names_the_same_revision() {
    for kind in WorldKind::ALL.into_iter().filter(|kind| kind.is_git()) {
        let (_world, a, b) = synced(kind);
        a.rename("api", "api by a");
        a.sync().push(&a.main).expect("push");
        b.sync().pull(&b.main, false).expect("pull");
        assert_eq!(b.model().expect("model").revision, a.model().expect("model").revision, "{}", kind.name());
    }
}

#[test]
fn test_remote_deleting_a_model_that_was_never_pulled_leaves_the_remote_alone() {
    for kind in WorldKind::ALL {
        let name = kind.name();
        let world = World::new(kind);
        let (a, b) = (Dev::new(world.peer(), "a", "topic"), Dev::new(world.peer(), "b", "topic"));
        a.init("guide");
        a.sync().push(&a.main).expect("push");
        b.init("another guide");
        assert_eq!(b.state(true), SyncState::Diverged, "{name}: b has seen the remote's model by now");
        b.sync().delete(&b.main).expect("delete");
        assert!(b.model().is_none(), "{name}");
        assert_eq!(b.state(true), SyncState::RemoteOnly, "{name}: nothing is waiting to be pushed");
        let push = b.sync().push(&b.main);
        assert!(matches!(push, Err(Error::NoStoredModel { .. })), "{name}: {push:?}");
        assert_eq!(a.state(true), SyncState::InSync, "{name}: the teammate's model is still there");
    }
}

#[test]
fn test_remote_a_teammate_push_between_fetch_and_push_is_a_stale_push() {
    let (world, a, b) = synced(WorldKind::Fake);
    a.rename("api", "api by a");
    let theirs = a.model().expect("model");
    b.rename("db", "db by b");
    let remote = std::sync::Arc::clone(world.fake_remote());
    let on = b.main.clone();
    world.fake_remote().race_next_push(move || remote.teammate_push(&on, &theirs));
    let refused = b.sync().push(&b.main);
    assert!(matches!(refused, Err(Error::StalePush { pulled_serial: Some(1), .. })), "{refused:?}");
    b.sync().pull(&b.main, false).expect("pull");
    assert_eq!(b.sync().push(&b.main).expect("then push").outcome, PushOutcome::Pushed);
}

impl Dev {
    /// Creates the draft record `name`, or moves it to `state`, in this developer's layer store.
    fn put_draft(&self, name: &str, state: LifecycleState) {
        let layers = self.peer.store.layer_store().expect("layer store");
        let current = layers.get(name).expect("get");
        let version = current.as_ref().map_or(0, |record| record.version);
        let record = LayerRecord {
            name: name.to_owned(),
            origin: LayerOrigin::Draft,
            state,
            changes: Default::default(),
            spec: None,
            spec_base: None,
            created_at: 1,
            updated_at: 1,
            narration: Default::default(),
            branches: Vec::new(),
            pushed: None,
            version,
        };
        layers.put(record).expect("put");
    }

    fn draft_state(&self, name: &str) -> Option<LifecycleState> {
        self.peer.store.layer_store().expect("layer store").get(name).expect("get").map(|record| record.state)
    }

    fn draft_tip(&self, name: &str) -> String {
        git_in(&self.peer.models_repo, &["rev-parse", &format!("refs/cel/drafts/{name}")])
    }
}

fn git_kinds() -> impl Iterator<Item = WorldKind> {
    WorldKind::ALL.into_iter().filter(|kind| kind.is_git())
}

fn record_kinds() -> impl Iterator<Item = WorldKind> {
    WorldKind::ALL.into_iter().filter(|kind| kind.shares_records())
}

/// The key of version `version` of a record, as the object store lays it out.
fn record_key(kind: &str, layer: &str, version: u64) -> String {
    format!("records/{kind}/{layer}/v{version:020}/record.json")
}

/// Whether the object-store `world` holds `key` (relative to its prefix).
fn bucket_has(world: &World, key: &str) -> bool {
    world.s3().object(&format!("{BUCKET_PREFIX}/{key}")).is_some()
}

/// The record without its local version counter, which a store numbers for itself.
fn content_of(record: Option<LayerRecord>) -> Option<LayerRecord> {
    record.map(|record| LayerRecord { version: 0, ..record })
}

/// The draft `name` is the very same record on both developers' stores: for git the same commit,
/// for the others the same record whatever each store numbered its version.
fn assert_same_draft(kind: WorldKind, a: &Dev, b: &Dev, name: &str) {
    assert_eq!(content_of(a.peer.draft(name)), content_of(b.peer.draft(name)), "{}: the same record", kind.name());
    if kind.is_git() {
        assert_eq!(a.draft_tip(name), b.draft_tip(name), "{}: the same commit", kind.name());
    }
}

fn state_clash() -> (String, DivergedReason) {
    ("drafts/plan".to_owned(), DivergedReason::Unmergeable(Unmergeable::StateChangedOnBothSides))
}

#[test]
fn test_remote_layer_records_both_sides_advanced_do_not_block_model_pushes() {
    for kind in record_kinds() {
        let name = kind.name();
        let (_world, a, b) = synced(kind);
        a.put_draft("plan", LifecycleState::Drafting);
        a.rename("api", "api by a");
        a.sync().push(&a.main).expect("push with the record");
        b.sync().pull(&b.main, false).expect("pull");
        assert_eq!(b.draft_state("plan"), Some(LifecycleState::Drafting), "{name}: the record arrived");

        // Both advance the same record; b's model push goes first.
        b.put_draft("plan", LifecycleState::Proposed);
        b.rename("db", "db by b");
        let first = b.sync().push(&b.main).expect("b pushes its advanced record");
        assert!(first.records.diverged.is_empty(), "{name}: {first:?}");
        a.put_draft("plan", LifecycleState::Approved);
        a.rename("handler", "handler by a");
        assert!(matches!(a.sync().push(&a.main), Err(Error::StalePush { .. })), "{name}");
        let pull = a.sync().pull(&a.main, false).expect("pull");
        assert_eq!(pull.records.diverged, [state_clash()], "{name}: reported, not overwritten");

        let pushed = a.sync().push(&a.main).expect("the model push goes through");
        assert_eq!(pushed.outcome, PushOutcome::Pushed, "{name}");
        assert_eq!(pushed.records.diverged, [state_clash()], "{name}");
        assert_eq!(a.draft_state("plan"), Some(LifecycleState::Approved), "{name}: a keeps its own");
        let on_remote = b.sync().pull(&b.main, false).expect("b pulls");
        assert!(on_remote.records.diverged.is_empty(), "{name}");
        assert_eq!(b.draft_state("plan"), Some(LifecycleState::Proposed), "{name}: b's record was never overwritten");
    }
}

#[test]
fn test_remote_a_push_sends_records_even_when_the_model_is_in_sync() {
    for kind in record_kinds() {
        let name = kind.name();
        let (world, a, b) = synced(kind);
        a.put_draft("plan", LifecycleState::Drafting);

        let pushed = a.sync().push(&a.main).expect("push");
        assert_eq!(pushed.outcome, PushOutcome::UpToDate, "{name}");
        assert_eq!(pushed.records_pushed, ["drafts/plan"], "{name}");
        if kind.is_git() {
            assert!(git_in(world.bare_path(), &["for-each-ref", "refs/cel/drafts/plan"]).contains("plan"), "{name}");
        } else {
            assert!(bucket_has(&world, &record_key("drafts", "plan", 1)), "{name}");
        }

        let again = a.sync().push(&a.main).expect("push again");
        assert!(again.records_pushed.is_empty(), "{name}: nothing left to send");
        b.sync().pull(&b.main, false).expect("pull");
        assert_eq!(b.draft_state("plan"), Some(LifecycleState::Drafting), "{name}: the record arrived");
    }
}

#[test]
fn test_remote_a_pull_fast_forwards_records_a_teammate_advanced() {
    for kind in record_kinds() {
        let name = kind.name();
        let (_world, a, b) = synced(kind);
        a.put_draft("plan", LifecycleState::Drafting);
        a.rename("api", "api by a");
        a.sync().push(&a.main).expect("push");
        b.sync().pull(&b.main, false).expect("pull");
        b.put_draft("plan", LifecycleState::Proposed);
        b.rename("db", "db by b");
        b.sync().push(&b.main).expect("push");

        let pull = a.sync().pull(&a.main, false).expect("pull");
        assert!(pull.records.diverged.is_empty(), "{name}");
        assert_same_draft(kind, &a, &b, "plan");
        a.rename("handler", "handler by a");
        assert_eq!(a.sync().push(&a.main).expect("push").outcome, PushOutcome::Pushed, "{name}");
    }
}

#[test]
fn test_remote_a_record_the_git_remote_dropped_is_not_sent_again() {
    for kind in git_kinds() {
        let name = kind.name();
        let (world, a, _b) = synced(kind);
        let on_remote = |record: &str| {
            git_in(world.bare_path(), &["for-each-ref", &format!("refs/cel/drafts/{record}")]).contains(record)
        };
        a.put_draft("plan", LifecycleState::Drafting);
        a.put_draft("kept", LifecycleState::Drafting);
        a.rename("api", "api by a");
        a.sync().push(&a.main).expect("push");
        assert!(on_remote("plan"), "{name}");
        git_in(world.bare_path(), &["update-ref", "-d", "refs/cel/drafts/plan"]);

        a.rename("db", "db by a");
        a.sync().push(&a.main).expect("push");
        assert!(!on_remote("plan"), "{name}: not recreated");
        assert!(on_remote("kept"), "{name}");
        assert_eq!(a.draft_state("plan"), None, "{name}: the dropped record is gone here too");
        assert_eq!(a.draft_state("kept"), Some(LifecycleState::Drafting), "{name}");
    }
}

#[test]
fn test_remote_a_record_that_vanished_from_the_bucket_is_kept_and_sent_again_above_its_old_version() {
    let (world, a, b) = synced(WorldKind::ObjectStore);
    a.put_draft("plan", LifecycleState::Drafting);
    a.rename("api", "api by a");
    a.sync().push(&a.main).expect("push");
    assert!(bucket_has(&world, &record_key("drafts", "plan", 1)));
    let prefix = format!("{BUCKET_PREFIX}/records/drafts/plan/");
    assert_eq!(world.s3().remove_prefix(&prefix), 1);

    a.rename("db", "db by a");
    a.sync().push(&a.main).expect("push");
    assert_eq!(a.draft_state("plan"), Some(LifecycleState::Drafting), "absence is not a removal");
    assert!(bucket_has(&world, &record_key("drafts", "plan", 2)), "sent again above the version it had");
    assert!(!bucket_has(&world, &record_key("drafts", "plan", 1)));

    b.sync().pull(&b.main, false).expect("pull");
    assert_eq!(b.draft_state("plan"), Some(LifecycleState::Drafting), "a teammate gets it back");
}

#[test]
fn test_remote_a_record_a_teammate_removed_is_removed_here_and_not_sent_again() {
    for kind in record_kinds() {
        let name = kind.name();
        let (_world, a, b) = synced(kind);
        a.put_draft("plan", LifecycleState::Drafting);
        a.put_draft("kept", LifecycleState::Drafting);
        a.sync().push(&a.main).expect("push");
        b.sync().pull(&b.main, false).expect("pull");
        b.peer.store.layer_store().expect("layers").remove("plan").expect("b removes the draft");
        let removal = b.sync().push(&b.main).expect("push the removal");
        assert_eq!(removal.records_pushed, ["drafts/plan"], "{name}");

        let pull = a.sync().pull(&a.main, false).expect("pull");
        assert!(pull.records.diverged.is_empty(), "{name}: {pull:?}");
        assert_eq!(a.draft_state("plan"), None, "{name}: the removal arrived");
        assert_eq!(a.draft_state("kept"), Some(LifecycleState::Drafting), "{name}");
        let again = a.sync().push(&a.main).expect("push");
        assert!(again.records_pushed.is_empty(), "{name}: the removed record is not sent back");
        let status = a.sync().status(&a.main, false, None).expect("status").records;
        assert_eq!((status.ahead, status.behind, status.diverged), (vec![], vec![], vec![]), "{name}");
    }
}

#[test]
fn test_remote_working_state_is_saved_only_over_what_was_read() {
    for kind in WorldKind::ALL {
        let name = kind.name();
        let (_world, a, _b) = synced(kind);
        let remote = a.peer.store.remote().expect("remote");
        let read = remote.working_state(&a.main).expect("state");
        assert!(read.pulled.is_some(), "{name}");
        let settled = WorkingState { tombstone: true, ..read.clone() };
        remote.set_working_state(&a.main, &read, &settled).expect("first writer");

        // A second process still holds what it read before the first one wrote.
        let lost = remote.set_working_state(&a.main, &read, &WorkingState::default());
        assert!(matches!(lost, Err(Error::WorkingStateChanged { .. })), "{name}: {lost:?}");
        assert_eq!(remote.working_state(&a.main).expect("state"), settled, "{name}: nothing was lost");
    }
}

#[test]
fn test_remote_a_lock_is_released_and_taken_over_only_at_the_version_seen() {
    for kind in [WorldKind::Fake, WorldKind::ObjectStore] {
        lock_is_released_and_taken_over_only_at_the_version_seen(kind);
    }
}

fn lock_is_released_and_taken_over_only_at_the_version_seen(kind: WorldKind) {
    let (_world, a, b) = synced(kind);
    let remote = a.peer.store.remote().expect("remote");
    let ttl = Duration::from_secs(60);
    let id_a: LockId = a.peer.services.lineage().expect("lineage").to_string().parse().expect("id");
    let id_b: LockId = b.peer.services.lineage().expect("lineage").to_string().parse().expect("id");
    let request =
        |id, owner, now_ms| LockRequest { id, branch: &a.main, owner, operation: LockOperation::Push, now_ms, ttl };
    let first = remote.acquire(&request(&id_a, "a", 1_000)).expect("acquire").expect("explicit lock");
    // The first lock expires and b takes it over; a's late release must not clear b's lock.
    let second = remote.acquire(&request(&id_b, "b", 1_000 + 61_000)).expect("takeover").expect("lock");
    assert_ne!(first.version, second.version);
    remote.release(&first).expect("a releases what is no longer its own");
    assert_eq!(remote.current_lock(&a.main).expect("lock"), Some(second.clone()));
    remote.release(&second).expect("b releases");
    assert_eq!(remote.current_lock(&a.main).expect("lock"), None);
}

#[test]
fn test_remote_a_teammate_push_after_the_fetch_is_a_stale_push_on_a_bucket() {
    let (_world, a, b) = synced(WorldKind::ObjectStore);
    let remote = b.peer.store.remote().expect("remote");
    b.rename("db", "db by b");
    remote.fetch().expect("fetch");
    let seen = remote.read_remote(&b.main).expect("read").expect("remote model");

    // The teammate's push lands after b's push has fetched and looked at the remote, before it writes.
    a.rename("api", "api by a");
    let teammate_store = Arc::clone(&a.peer.store);
    let teammate_model = a.model().expect("model");
    let teammate_main = a.main.clone();
    let teammate_expected = seen.revision.clone();
    let teammate: Mutex<Option<()>> = Mutex::new(Some(()));
    let racing = SpyStore::new(Arc::clone(&b.peer.store), move |at| {
        if matches!(at, ModelAt::Working { .. }) && teammate.lock().expect("lock").take().is_some() {
            teammate_store
                .remote()
                .expect("remote")
                .push(&teammate_main, &teammate_model, Some(&teammate_expected))
                .expect("the teammate's push lands");
        }
    });
    let syncer = Syncer::new(&racing, &b.peer.project, &b.peer.services, &b.peer.config, &b.engines, &b.narration, "b");

    let refused = syncer.push(&b.main);
    assert!(
        matches!(&refused, Err(Error::StalePush { pulled_serial: Some(_), remote_serial: None })),
        "the lost race carries the serial b pulled: {refused:?}"
    );
    let still = remote.read_remote(&b.main).expect("read").expect("remote model");
    assert_eq!(still.revision, seen.revision, "a refused push leaves the cache as it was");
    b.sync().pull(&b.main, false).expect("pull");
    assert_eq!(b.sync().push(&b.main).expect("then push").outcome, PushOutcome::Pushed);
}

#[test]
fn test_remote_a_pull_and_a_status_report_a_branch_the_bucket_refused() {
    let (world, _a, b) = synced(WorldKind::ObjectStore);
    world.s3().put_object("models/states/main.json", b"not a state");
    let before = b.model().expect("model").content;

    let pull = b.sync().pull(&b.main, false).expect("a refused branch does not fail the pull");
    assert!(matches!(pull.branches_unfetched.as_slice(), [(failed, _)] if *failed == b.main), "{pull:?}");
    assert_eq!(pull.outcome, PullOutcome::UpToDate, "the last fetched copy is what the pull compares with");
    let status = b.sync().status(&b.main, true, None).expect("status");
    assert!(matches!(status.branches_unfetched.as_slice(), [(failed, _)] if *failed == b.main), "{status:?}");
    assert_eq!(b.model().expect("model").content, before);
}

const DB_ONLY_RULE: &str = r#"{
  "engine": "predicate", "format": 1, "name": "db-only", "severity": "must",
  "message": "edge into a database store starts outside svc-db",
  "spec": {"kind": "edge-filter", "unless": [{"src_owner": "svc-db"}], "when": [{"dst_area": "storage", "dst_kind": "store"}]}
}"#;

#[test]
fn test_remote_a_merge_reports_the_rule_violations_it_introduced() {
    let (_world, a, b) = synced(WorldKind::Fake);
    // Both sides gain the rule and a database service; the rule file is the merged model's own.
    for dev in [&a, &b] {
        dev.edit(|cel| {
            let rule = cel_core::RuleDef::from_json("db-only", DB_ONLY_RULE).expect("rule");
            cel.rules.insert(rule.name().clone(), rule);
            for node in [
                common::node("svc-db", "service", None, &["area:storage"]),
                common::node("db-repo", "module", Some("svc-db"), &["area:storage"]),
                common::node("db-store", "store", Some("svc-db"), &["area:storage"]),
                common::node("svc-api", "service", None, &["area:ui"]),
            ] {
                cel.model.nodes.insert(node.id.clone(), node);
            }
        });
    }
    a.sync().push(&a.main).expect("push");
    b.sync().pull(&b.main, false).expect("pull");

    // Each change is clean alone: an edge from inside svc-db, and db-repo moving under svc-api.
    a.edit(|cel| {
        let edge = common::edge("e-new", "db-repo", "db-store");
        cel.model.edges.insert(edge.id.clone(), edge);
    });
    b.edit(|cel| {
        cel.model.nodes.get_mut(&common::id("db-repo")).expect("db-repo").parent_id = Some(common::id("svc-api"));
    });
    a.sync().push(&a.main).expect("push");
    let pull = b.sync().pull(&b.main, false).expect("pull");
    let found: Vec<_> = pull.new_violations.iter().map(|v| v.rule.to_string()).collect();
    assert_eq!(found, ["db-only"], "{pull:?}");
}

fn ids_of(record: &LayerRecord) -> Vec<&str> {
    record.narration.annotations.iter().map(|a| a.id.as_str()).collect()
}

#[test]
fn test_remote_two_developers_narrating_one_layer_end_with_the_same_merged_record() {
    for kind in record_kinds() {
        let name = kind.name();
        let (_world, a, b) = synced(kind);
        a.peer.edit_draft("plan", |record| {
            record.narration.annotations.push(annotation("a1", "a", 10));
        });
        a.rename("api", "api by a");
        a.sync().push(&a.main).expect("push with the record");
        let first = b.sync().pull(&b.main, false).expect("pull");
        assert!(first.records.merged.is_empty() && first.records.diverged.is_empty(), "{name}: {first:?}");
        assert_eq!(ids_of(&b.peer.draft("plan").expect("arrived")), ["a1"], "{name}: b sees a's annotation");

        // Both narrate on: the same annotation gets different statuses, both set the description.
        a.peer.edit_draft("plan", |record| {
            record.narration.annotations[0].status = AnnotationStatus::Resolved;
            record.narration.annotations[0].status_by = Some("a".to_owned());
            record.narration.annotations[0].updated_at = 50;
            record.narration.annotations.push(annotation("a2", "a", 20));
            record.narration.description = Some(description("a", 60));
        });
        b.peer.edit_draft("plan", |record| {
            record.narration.annotations[0].status = AnnotationStatus::Dismissed;
            record.narration.annotations[0].status_by = Some("b".to_owned());
            record.narration.annotations[0].updated_at = 70;
            record.narration.annotations.push(annotation("b2", "b", 30));
            record.narration.description = Some(description("b", 80));
        });
        a.rename("handler", "handler by a");
        b.rename("db", "db by b");
        a.sync().push(&a.main).expect("a pushes first");
        assert!(matches!(b.sync().push(&b.main), Err(Error::StalePush { .. })), "{name}: b is refused as stale");

        let pull = b.sync().pull(&b.main, false).expect("b pulls and merges");
        assert_eq!(pull.records.merged, ["drafts/plan"], "{name}: {pull:?}");
        assert!(pull.records.diverged.is_empty(), "{name}: {pull:?}");
        let superseded = RecordNote {
            record: "drafts/plan".to_owned(),
            note: MergeNote::DescriptionSuperseded {
                kept_author: "b".to_owned(),
                superseded_author: "a".to_owned(),
                superseded_updated_at: 60,
            },
        };
        assert_eq!(pull.records.notes, [superseded], "{name}");
        if kind.is_git() {
            let tip = b.peer.draft_tip("plan");
            let parents = git_in(&b.peer.models_repo, &["rev-list", "--parents", "-n", "1", &tip]);
            assert_eq!(parents.split(' ').count(), 3, "{name}: the merge has both sides as parents");
        } else {
            let status = b.sync().status(&b.main, false, None).expect("status").records;
            assert_eq!(status.ahead, ["drafts/plan"], "{name}: the merged record waits to be sent");
        }
        let pushed = b.sync().push(&b.main).expect("b pushes the merged record");
        assert_eq!(pushed.records_pushed, ["drafts/plan"], "{name}");
        let pulled = a.sync().pull(&a.main, false).expect("a pulls the merge");
        assert_eq!(pulled.records.advanced, ["drafts/plan"], "{name}: a fast-forwards to the merge");

        let ours = a.peer.draft("plan").expect("a");
        assert_same_draft(kind, &a, &b, "plan");
        assert_eq!(ids_of(&ours), ["a1", "a2", "b2"], "{name}: both new annotations survive");
        assert_eq!(ours.narration.annotations[0].status, AnnotationStatus::Dismissed, "{name}: the newer status wins");
        assert_eq!(ours.narration.description, Some(description("b", 80)), "{name}: the newer description wins");
    }
}

#[test]
fn test_remote_status_counts_records_ahead_behind_and_diverged() {
    for kind in record_kinds() {
        let name = kind.name();
        let (_world, a, b) = synced(kind);
        a.peer.edit_draft("plan", |record| record.narration.annotations.push(annotation("a1", "a", 10)));
        let ahead = a.sync().status(&a.main, false, None).expect("status").records;
        assert_eq!(
            (ahead.ahead, ahead.behind, ahead.diverged),
            (vec!["drafts/plan".to_owned()], vec![], vec![]),
            "{name}"
        );

        a.rename("api", "api by a");
        a.sync().push(&a.main).expect("push");
        b.sync().pull(&b.main, false).expect("pull");
        b.peer.edit_draft("plan", |record| record.narration.annotations.push(annotation("b1", "b", 11)));
        b.rename("db", "db by b");
        b.sync().push(&b.main).expect("push");
        let behind = a.sync().status(&a.main, true, None).expect("status").records;
        assert_eq!(
            (behind.ahead, behind.behind, behind.diverged),
            (vec![], vec!["drafts/plan".to_owned()], vec![]),
            "{name}"
        );

        a.peer.edit_draft("plan", |record| record.narration.annotations.push(annotation("a2", "a", 12)));
        let diverged = a.sync().status(&a.main, false, None).expect("status").records;
        assert_eq!(
            (diverged.ahead, diverged.behind, diverged.diverged),
            (vec![], vec![], vec!["drafts/plan".to_owned()]),
            "{name}"
        );
    }
}

#[test]
fn test_remote_an_unreadable_fetched_record_stays_diverged_and_the_others_still_merge() {
    for kind in record_kinds() {
        let name = kind.name();
        let (world, a, b) = synced(kind);
        a.peer.edit_draft("good", |record| record.narration.annotations.push(annotation("a1", "a", 10)));
        a.rename("api", "api by a");
        a.sync().push(&a.main).expect("push");
        b.sync().pull(&b.main, false).expect("pull");
        a.peer.edit_draft("good", |record| record.narration.annotations.push(annotation("a2", "a", 20)));
        b.peer.edit_draft("good", |record| record.narration.annotations.push(annotation("b2", "b", 30)));
        b.peer.edit_draft("bad", |_| {});
        a.sync().push(&a.main).expect("a sends the good record");

        // The remote's `bad` holds no record.
        if kind.is_git() {
            let bare = world.bare_path();
            let empty = git_in(bare, &["hash-object", "-t", "tree", "-w", "/dev/null"]);
            let planted = git_in(bare, &["commit-tree", &empty, "-m", "broken"]);
            git_in(bare, &["update-ref", "refs/cel/drafts/bad", &planted]);
        } else {
            let key = format!("{BUCKET_PREFIX}/{}", record_key("drafts", "bad", 1));
            world.s3().put_object(&key, b"{\"not\": \"a record\"}");
        }

        let pull = b.sync().pull(&b.main, false).expect("a bad record does not fail the pull");
        assert_eq!(pull.records.merged, ["drafts/good"], "{name}: {pull:?}");
        assert!(
            matches!(pull.records.diverged.as_slice(), [(record, DivergedReason::Unreadable(_))] if record == "drafts/bad"),
            "{name}: {pull:?}"
        );
    }
}

#[test]
fn test_remote_a_layer_removed_on_one_side_stays_diverged() {
    for kind in record_kinds() {
        let name = kind.name();
        let (_world, a, b) = synced(kind);
        a.peer.edit_draft("plan", |record| record.narration.annotations.push(annotation("a1", "a", 10)));
        a.rename("api", "api by a");
        a.sync().push(&a.main).expect("push");
        b.sync().pull(&b.main, false).expect("pull");
        b.peer.edit_draft("plan", |record| record.narration.annotations.push(annotation("b1", "b", 11)));
        b.rename("db", "db by b");
        b.sync().push(&b.main).expect("push");
        a.peer.store.layer_store().expect("layers").remove("plan").expect("remove");

        let pull = a.sync().pull(&a.main, false).expect("pull");
        assert_eq!(pull.records.diverged, [("drafts/plan".to_owned(), DivergedReason::RemovedOnOneSide)], "{name}");
    }
}

#[test]
fn test_remote_two_writers_racing_on_one_record_version_leave_one_winner_and_a_retry_after_the_fetch() {
    let name = WorldKind::ObjectStore.name();
    let (world, a, b) = synced(WorldKind::ObjectStore);
    a.peer.edit_draft("plan", |record| record.narration.annotations.push(annotation("a1", "a", 10)));
    a.sync().push(&a.main).expect("push");
    b.sync().pull(&b.main, false).expect("pull");

    // Both advance the record from version 1 and send without looking at the bucket first.
    a.peer.edit_draft("plan", |record| record.narration.annotations.push(annotation("a2", "a", 20)));
    b.peer.edit_draft("plan", |record| record.narration.annotations.push(annotation("b2", "b", 30)));
    let a_remote = a.peer.store.remote().expect("remote");
    let b_remote = b.peer.store.remote().expect("remote");
    assert_eq!(a_remote.push_records().expect("a sends").pushed, ["drafts/plan"], "{name}");
    let lost = b_remote.push_records().expect("a lost race is not a failure");
    assert!(lost.pushed.is_empty(), "{name}: {lost:?}");
    assert_eq!(lost.warnings.len(), 1, "{name}: {lost:?}");
    assert!(bucket_has(&world, &record_key("drafts", "plan", 2)), "{name}");
    assert!(!bucket_has(&world, &record_key("drafts", "plan", 3)), "{name}: the loser wrote nothing");
    assert_eq!(b_remote.record_standing().expect("standing").ahead, ["drafts/plan"], "{name}: still waiting");

    // After the next fetch the loser merges with the winner and sends the result above both.
    let pull = b.sync().pull(&b.main, false).expect("pull");
    assert_eq!(pull.records.merged, ["drafts/plan"], "{name}: {pull:?}");
    assert_eq!(b.sync().push(&b.main).expect("push").records_pushed, ["drafts/plan"], "{name}");
    assert!(bucket_has(&world, &record_key("drafts", "plan", 3)), "{name}");
    a.sync().pull(&a.main, false).expect("pull");
    assert_same_draft(WorldKind::ObjectStore, &a, &b, "plan");
    assert_eq!(ids_of(&a.peer.draft("plan").expect("plan")), ["a1", "a2", "b2"], "{name}");
}

#[test]
fn test_remote_a_fetched_branch_record_seeds_a_layer_and_is_never_pruned_into_a_removal() {
    let (world, a, b) = synced(WorldKind::ObjectStore);
    let layers = a.peer.store.layer_store().expect("layers");
    let branch_record = LayerRecord { origin: LayerOrigin::Branch, ..fresh_record("feat") };
    layers.put(branch_record).expect("a's branch layer");
    a.sync().push(&a.main).expect("push");
    assert!(bucket_has(&world, &record_key("layers", "feat", 1)));

    b.sync().pull(&b.main, false).expect("pull");
    let theirs = b.peer.store.layer_store().expect("layers");
    assert!(theirs.get("feat").expect("get").is_none(), "a fetched branch record is not a layer here");
    assert!(theirs.list().expect("list").records.is_empty());
    let seed = theirs.seed_from_remote("feat").expect("seed").expect("the fetched record seeds the layer");
    assert_eq!((seed.name.as_str(), seed.origin), ("feat", LayerOrigin::Branch));
    assert!(theirs.seed_from_remote("other").expect("seed").is_none());

    let pruned = theirs.prune_orphans(&Default::default()).expect("prune");
    assert!(pruned.removed.is_empty() && pruned.failed.is_empty(), "{pruned:?}");
    b.rename("db", "db by b");
    let pushed = b.sync().push(&b.main).expect("push");
    assert!(pushed.records_pushed.is_empty(), "{pushed:?}");
    assert!(!bucket_has(&world, &record_key("layers", "feat", 2)), "nothing was removed in the bucket");

    // The watcher on a retires its layer: that is not a removal the bucket is told about.
    layers.remove_branch("feat").expect("retire");
    let again = a.sync().pull(&a.main, false).expect("pull");
    assert!(again.records.diverged.is_empty(), "{again:?}");
    let sent = a.peer.store.remote().expect("remote").push_records().expect("send");
    assert!(sent.pushed.is_empty() && sent.warnings.is_empty(), "{sent:?}");
    assert!(!bucket_has(&world, &record_key("layers", "feat", 2)));
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn fresh_record(name: &str) -> LayerRecord {
    LayerRecord {
        name: name.to_owned(),
        origin: LayerOrigin::Draft,
        state: LifecycleState::Drafting,
        changes: Default::default(),
        spec: Some("# Spec\n".to_owned()),
        spec_base: Some("xxh3:0000000000000001".to_owned()),
        created_at: 1,
        updated_at: 1,
        narration: Default::default(),
        branches: Vec::new(),
        pushed: None,
        version: 0,
    }
}

#[test]
fn test_remote_a_spec_travels_as_an_object_and_a_bucket_without_it_holds_the_record_back_until_it_is_restored() {
    let (world, a, b) = synced(WorldKind::ObjectStore);
    a.peer.store.layer_store().expect("layers").put(fresh_record("plan")).expect("put");
    a.sync().push(&a.main).expect("push");
    let spec_key = format!("objects/{}", sha256_hex(b"# Spec\n"));
    assert!(bucket_has(&world, &spec_key), "the spec is its own object");

    b.sync().pull(&b.main, false).expect("pull");
    assert_eq!(b.peer.draft("plan").expect("arrived").spec.as_deref(), Some("# Spec\n"));

    let (world, a, b) = synced(WorldKind::ObjectStore);
    a.peer.store.layer_store().expect("layers").put(fresh_record("plan")).expect("put");
    a.sync().push(&a.main).expect("push");
    let spec_key = format!("{BUCKET_PREFIX}/objects/{}", sha256_hex(b"# Spec\n"));
    world.s3().remove_prefix(&spec_key);
    let pull = b.sync().pull(&b.main, false).expect("pull");
    assert!(b.peer.draft("plan").is_none(), "{pull:?}");
    assert!(matches!(pull.records_unfetched.as_slice(), [(record, _)] if record == "drafts/plan"), "{pull:?}");

    world.s3().put_object(&spec_key, b"# Spec\n");
    let pull = b.sync().pull(&b.main, false).expect("pull");
    assert!(pull.records_unfetched.is_empty(), "the next fetch tries the version again: {pull:?}");
    assert_eq!(b.peer.draft("plan").expect("arrived").spec.as_deref(), Some("# Spec\n"));
}

/// Two synced peers where `a` has a model change to send and `b` holds a draft `bad` whose fetched
/// copy is a blob, which git cannot take part in a history question about.
fn with_a_record_git_chokes_on(kind: WorldKind) -> (World, Dev, Dev) {
    let (world, a, b) = synced(kind);
    b.peer.edit_draft("bad", |_| {});
    let bare = world.bare_path();
    let blob = git_in(bare, &["hash-object", "-w", "-t", "blob", "/dev/null"]);
    git_in(bare, &["update-ref", "refs/cel/drafts/bad", &blob]);
    a.rename("api", "api by a");
    a.sync().push(&a.main).expect("push");
    (world, a, b)
}

#[test]
fn test_fast_forward_all_a_record_that_fails_is_reported_and_the_model_still_adopts() {
    for kind in git_kinds() {
        let name = kind.name();
        let (_world, _a, b) = with_a_record_git_chokes_on(kind);

        let done = b.sync().fast_forward_all().expect("a bad record does not fail the fast-forward");
        assert_eq!(done.adopted, std::slice::from_ref(&b.main), "{name}: {done:?}");
        assert!(done.records_failed.is_none(), "{name}");
        assert!(
            matches!(done.records.diverged.as_slice(), [(record, DivergedReason::Failed(_))] if record == "drafts/bad"),
            "{name}: {done:?}"
        );
        assert_eq!(b.node_name("api"), "api by a", "{name}");
    }
}

#[test]
fn test_pull_a_record_that_fails_is_reported_and_the_model_still_adopts() {
    for kind in git_kinds() {
        let name = kind.name();
        let (_world, _a, b) = with_a_record_git_chokes_on(kind);

        let pull = b.sync().pull(&b.main, false).expect("a bad record does not fail the pull");
        assert_eq!(pull.outcome, PullOutcome::Adopted, "{name}: {pull:?}");
        assert!(
            matches!(pull.records.diverged.as_slice(), [(record, DivergedReason::Failed(_))] if record == "drafts/bad"),
            "{name}: {pull:?}"
        );
    }
}

#[test]
fn test_pull_a_failed_model_step_merges_no_records_and_the_next_pull_reports_them() {
    for kind in record_kinds() {
        let name = kind.name();
        let (_world, a, b) = synced(kind);
        a.peer.edit_draft("plan", |record| record.narration.annotations.push(annotation("a1", "a", 10)));
        a.rename("api", "api by a");
        a.sync().push(&a.main).expect("push");
        b.sync().pull(&b.main, false).expect("pull");
        b.peer.edit_draft("plan", |record| record.narration.annotations.push(annotation("b1", "b", 11)));
        b.rename("db", "db by b");
        b.sync().push(&b.main).expect("push");
        a.peer.edit_draft("plan", |record| record.narration.annotations.push(annotation("a2", "a", 12)));

        let ghost = branch("ghost");
        let failed = a.sync().pull(&ghost, false);
        assert!(matches!(failed, Err(Error::NoStoredModel { .. })), "{name}: {failed:?}");
        let held = a.peer.draft("plan").expect("plan").narration.annotations;
        assert!(held.iter().all(|note| note.id.as_str() != "b1"), "{name}: a failed pull merges nothing");

        let pull = a.sync().pull(&a.main, false).expect("pull");
        assert_eq!(pull.records.merged, ["drafts/plan"], "{name}: {pull:?}");
        let merged = a.peer.draft("plan").expect("plan").narration.annotations;
        assert!(merged.iter().any(|note| note.id.as_str() == "b1"), "{name}: b's annotation arrived");
    }
}

#[test]
fn test_remote_a_records_failure_never_fails_pull_push_or_fast_forward() {
    let (world, a, b) = synced(WorldKind::Fake);
    let remote = world.fake_remote();
    a.rename("api", "api by a");
    remote.fail_records(true);

    let pushed = a.sync().push(&a.main).expect("a records failure does not fail the push");
    assert_eq!(pushed.outcome, PushOutcome::Pushed);
    assert!(pushed.records_failed.is_some(), "{pushed:?}");

    let again = a.sync().push(&a.main).expect("an up-to-date push reports it too");
    assert_eq!(again.outcome, PushOutcome::UpToDate);
    assert!(again.records_failed.is_some(), "{again:?}");

    let done = b.sync().fast_forward_all().expect("fast-forward");
    assert_eq!(done.adopted, std::slice::from_ref(&b.main));
    assert!(done.records_failed.is_some(), "{done:?}");

    b.rename("db", "db by b");
    let pull = b.sync().pull(&b.main, false).expect("pull");
    assert!(pull.records_failed.is_some(), "{pull:?}");

    remote.fail_records(false);
    assert!(a.sync().push(&a.main).expect("push").records_failed.is_none());
}

#[test]
fn test_remote_a_deletion_push_reports_the_deletion_and_a_records_failure() {
    let (world, _a, b) = synced_on(WorldKind::Fake, "topic");
    b.sync().delete(&b.main).expect("delete");
    world.fake_remote().fail_records(true);

    let pushed = b.sync().push(&b.main).expect("the deletion goes through");
    assert_eq!(pushed.outcome, PushOutcome::Deleted);
    assert!(pushed.records_failed.is_some(), "{pushed:?}");
}

/// The directory of a bucket peer's own copy: its local records, marks and fetched cache.
fn working_copy(peer: &Peer) -> PathBuf {
    peer.keep[1].path().join("copy")
}

/// The files `record.json` the local store of `peer` holds for the layer `name`.
fn local_record_files(peer: &Peer, name: &str) -> Vec<PathBuf> {
    let layer_dir = working_copy(peer).join("local/layers").join(name);
    std::fs::read_dir(&layer_dir)
        .expect("layer dir")
        .map(|version| version.expect("entry").path().join("record.json"))
        .filter(|path| path.exists())
        .collect()
}

fn bucket_keys_under(world: &World, prefix: &str) -> Vec<String> {
    let whole = format!("{BUCKET_PREFIX}/{prefix}");
    world.s3().keys().into_iter().filter(|key| key.starts_with(&whole)).collect()
}

fn annotated(id: &str, author: &str, created_at: u64) -> impl FnOnce(&mut LayerRecord) {
    let note = annotation(id, author, created_at);
    move |record| record.narration.annotations.push(note)
}

#[test]
fn test_remote_a_damaged_local_draft_is_never_sent_as_a_removal() {
    let (world, a, b) = synced(WorldKind::ObjectStore);
    a.peer.edit_draft("plan", annotated("a1", "a", 10));
    a.sync().push(&a.main).expect("push");
    b.sync().pull(&b.main, false).expect("pull");
    assert!(b.peer.draft("plan").is_some());
    let before = bucket_keys_under(&world, "records/drafts/plan/");

    for file in local_record_files(&b.peer, "plan") {
        std::fs::write(file, "not a record").expect("damage");
    }
    b.rename("db", "db by b");
    let pushed = b.sync().push(&b.main).expect("push");

    assert!(pushed.records_pushed.is_empty(), "{pushed:?}");
    assert_eq!(bucket_keys_under(&world, "records/drafts/plan/"), before, "nothing was sent for the draft");
    let status = b.sync().status(&b.main, false, None).expect("status");
    assert_eq!(status.records.diverged, ["drafts/plan"], "{status:?}");
    let pull = b.sync().pull(&b.main, false).expect("pull");
    assert!(
        matches!(pull.records.diverged.as_slice(), [(record, DivergedReason::Unreadable(_))] if record == "drafts/plan"),
        "{pull:?}"
    );
    a.sync().pull(&a.main, false).expect("pull");
    assert!(a.peer.draft("plan").is_some(), "a teammate keeps the draft");
}

#[test]
fn test_remote_a_spec_that_cannot_be_fetched_keeps_the_record_out_and_a_later_fetch_brings_it() {
    let (world, a, b) = synced(WorldKind::ObjectStore);
    a.peer.store.layer_store().expect("layers").put(fresh_record("plan")).expect("put");
    a.sync().push(&a.main).expect("push");
    let spec_key = format!("{BUCKET_PREFIX}/objects/{}", sha256_hex(b"# Spec\n"));
    world.s3().fail_prefix(&spec_key, 403);

    let pull = b.sync().pull(&b.main, false).expect("a record that cannot be fetched does not fail the pull");
    assert!(matches!(pull.records_unfetched.as_slice(), [(record, _)] if record == "drafts/plan"), "{pull:?}");
    assert!(b.peer.draft("plan").is_none());
    let status = b.sync().status(&b.main, true, None).expect("status");
    assert_eq!(status.records_unfetched.len(), 1, "{status:?}");

    world.s3().clear_faults();
    let pull = b.sync().pull(&b.main, false).expect("pull");
    assert!(pull.records_unfetched.is_empty(), "{pull:?}");
    assert_eq!(b.peer.draft("plan").expect("arrived").spec.as_deref(), Some("# Spec\n"));
}

#[test]
fn test_remote_a_damaged_mark_stops_only_its_own_record() {
    let (_world, a, b) = synced(WorldKind::ObjectStore);
    a.peer.edit_draft("plan", annotated("a1", "a", 10));
    a.peer.edit_draft("other", annotated("a1", "a", 10));
    a.sync().push(&a.main).expect("push");
    b.sync().pull(&b.main, false).expect("pull");
    std::fs::write(working_copy(&b.peer).join("records/drafts/plan.json"), "garbage").expect("damage the mark");

    a.peer.edit_draft("other", annotated("a2", "a", 20));
    a.sync().push(&a.main).expect("push");
    b.peer.edit_draft("plan", annotated("b1", "b", 30));
    let pull = b.sync().pull(&b.main, false).expect("a damaged mark does not fail the pull");

    assert!(
        matches!(pull.records.diverged.as_slice(), [(record, DivergedReason::Unreadable(_))] if record == "drafts/plan"),
        "{pull:?}"
    );
    assert_eq!(pull.records.advanced, ["drafts/other"], "{pull:?}");
    assert_eq!(b.peer.draft("other").expect("other").narration.annotations.len(), 2);
    let sent = b.sync().push(&b.main).expect("push");
    assert!(sent.records_pushed.is_empty(), "{sent:?}");
}

#[test]
fn test_remote_a_record_the_bucket_lost_and_got_again_is_taken_by_a_teammate_holding_a_higher_version() {
    let (world, a, b) = synced(WorldKind::ObjectStore);
    for (id, at) in [("a1", 10), ("a2", 20)] {
        a.peer.edit_draft("plan", annotated(id, "a", at));
        a.sync().push(&a.main).expect("push");
    }
    b.sync().pull(&b.main, false).expect("pull");
    assert!(bucket_has(&world, &record_key("drafts", "plan", 2)));

    world.s3().remove_prefix(&format!("{BUCKET_PREFIX}/records/drafts/plan/"));
    a.peer.edit_draft("plan", annotated("a3", "a", 30));
    a.sync().push(&a.main).expect("push");
    assert_eq!(
        bucket_keys_under(&world, "records/drafts/plan/"),
        [format!("{BUCKET_PREFIX}/{}", record_key("drafts", "plan", 3))],
        "versions never go backwards"
    );

    b.sync().pull(&b.main, false).expect("pull");
    assert_eq!(b.peer.draft("plan").expect("plan").narration.annotations.len(), 3, "b took the resent record");
}

#[test]
fn test_remote_a_wiped_fetch_cache_never_deletes_a_local_draft() {
    let (_world, a, b) = synced(WorldKind::ObjectStore);
    a.peer.edit_draft("plan", annotated("a1", "a", 10));
    a.sync().push(&a.main).expect("push");
    b.sync().pull(&b.main, false).expect("pull");

    std::fs::remove_dir_all(working_copy(&b.peer).join("fetched/records")).expect("wipe the cache");
    let remote = b.peer.store.remote().expect("remote");
    let advanced = remote.advance_records(&NarrationLimits::default()).expect("advance");

    assert!(advanced.advanced.is_empty() && advanced.diverged.is_empty(), "{advanced:?}");
    assert!(b.peer.draft("plan").is_some(), "a cache that lost a record is not a record the bucket dropped");
    assert!(remote.record_standing().expect("standing").behind.is_empty());
}

#[test]
fn test_remote_drafts_the_bucket_dropped_are_kept_and_stand_ahead_to_be_sent_again() {
    let (world, a, b) = synced(WorldKind::ObjectStore);
    for name in ["gone", "kept"] {
        a.peer.edit_draft(name, annotated("a1", "a", 10));
    }
    a.sync().push(&a.main).expect("push");
    b.sync().pull(&b.main, false).expect("pull");
    b.peer.edit_draft("kept", annotated("b1", "b", 20));

    world.s3().remove_prefix(&format!("{BUCKET_PREFIX}/records/drafts/"));
    b.sync().pull(&b.main, false).expect("pull");

    assert!(b.peer.draft("gone").is_some(), "unchanged here, dropped there, still not a removal");
    assert!(b.peer.draft("kept").is_some(), "changed here, so news");
    let status = b.sync().status(&b.main, false, None).expect("status");
    assert_eq!(status.records.ahead, ["drafts/gone", "drafts/kept"], "{status:?}");
    let pushed = b.sync().push(&b.main).expect("push");
    assert_eq!(pushed.records_pushed, ["drafts/gone", "drafts/kept"], "{pushed:?}");
}

#[test]
fn test_remote_a_send_that_landed_before_the_mark_was_written_is_not_a_lost_race() {
    let (world, a, _b) = synced(WorldKind::ObjectStore);
    a.peer.edit_draft("plan", annotated("a1", "a", 10));
    a.sync().push(&a.main).expect("push");
    std::fs::remove_file(working_copy(&a.peer).join("records/drafts/plan.json")).expect("lose the mark");
    std::fs::remove_dir_all(working_copy(&a.peer).join("fetched/records")).expect("lose the fetched copy");

    let sent = a.peer.store.remote().expect("remote").push_records().expect("send");
    assert_eq!(sent.pushed, ["drafts/plan"], "{sent:?}");
    assert!(sent.warnings.is_empty(), "{sent:?}");
    assert_eq!(bucket_keys_under(&world, "records/drafts/plan/").len(), 1);

    std::fs::remove_file(working_copy(&a.peer).join("records/drafts/plan.json")).expect("lose the mark again");
    let pull = a.sync().pull(&a.main, false).expect("pull");
    assert!(pull.records.diverged.is_empty() && pull.records.merged.is_empty(), "{pull:?}");
    let status = a.sync().status(&a.main, false, None).expect("status");
    assert!(status.records.ahead.is_empty() && status.records.diverged.is_empty(), "{status:?}");
}

#[test]
fn test_remote_a_record_is_judged_by_content_not_by_the_two_local_counters() {
    let (world, a, b) = synced(WorldKind::ObjectStore);
    b.peer.edit_draft("plan", annotated("n1", "x", 10));
    b.peer.edit_draft("plan", |_| {});
    a.peer.edit_draft("plan", annotated("n1", "x", 10));
    a.peer.edit_draft("plan", annotated("n2", "x", 11));
    a.sync().push(&a.main).expect("push");
    let body = world.s3().object(&format!("{BUCKET_PREFIX}/{}", record_key("drafts", "plan", 1))).expect("body");
    assert!(String::from_utf8(body).expect("utf8").contains("\"record_version\": 0"), "no local counter is sent");

    let pull = b.sync().pull(&b.main, false).expect("pull");
    assert!(pull.records.merged.is_empty(), "{pull:?}");
    assert_eq!(pull.records.advanced, ["drafts/plan"], "{pull:?}");
    let status = b.sync().status(&b.main, false, None).expect("status");
    assert!(status.records.ahead.is_empty(), "b holds what the bucket holds: {status:?}");
}

#[test]
fn test_remote_a_draft_whose_name_a_branch_layer_holds_is_reported_not_skipped() {
    let (_world, a, b) = synced(WorldKind::ObjectStore);
    a.peer.edit_draft("feat", annotated("a1", "a", 10));
    a.sync().push(&a.main).expect("push");
    let layers = b.peer.store.layer_store().expect("layers");
    layers.put(LayerRecord { origin: LayerOrigin::Branch, ..fresh_record("feat") }).expect("branch layer");

    let pull = b.sync().pull(&b.main, false).expect("pull");
    assert_eq!(pull.records.diverged, [("drafts/feat".to_owned(), DivergedReason::NameTaken)], "{pull:?}");
    assert_eq!(layers.get("feat").expect("get").expect("kept").origin, LayerOrigin::Branch);
}

#[test]
fn test_remote_a_version_that_is_not_utf8_is_reported_with_that_reason() {
    let (world, _a, b) = synced(WorldKind::ObjectStore);
    let key = format!("{BUCKET_PREFIX}/{}", record_key("drafts", "odd", 1));
    world.s3().put_object(&key, &[0xff, 0xfe]);

    let pull = b.sync().pull(&b.main, false).expect("pull");
    assert!(
        matches!(pull.records.diverged.as_slice(), [(record, DivergedReason::Unreadable(why))]
            if record == "drafts/odd" && why.contains("UTF-8")),
        "{pull:?}"
    );
}

#[test]
fn test_sync_all_merges_and_sends_until_both_sides_match() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced(kind);
        let name = kind.name();
        assert!(!a.sync().has_unsent().expect("look"), "{name}: nothing changed yet");
        a.rename("api", "api by a");
        b.rename("db", "db by b");
        assert!(a.sync().has_unsent().expect("look"), "{name}");

        assert_eq!(a.sync().sync_all().expect("a syncs").pushed, from_ref(&a.main), "{name}");
        let round = b.sync().sync_all().expect("b syncs");
        assert_eq!((&round.merged, &round.pushed), (&vec![b.main.clone()], &vec![b.main.clone()]), "{name}: {round:?}");
        assert_eq!(a.sync().sync_all().expect("a again").pulled.adopted, from_ref(&a.main), "{name}");

        assert_eq!((a.node_name("api"), a.node_name("db")), ("api by a".into(), "db by b".into()), "{name}");
        assert_eq!(a.model().expect("model").content, b.model().expect("model").content, "{name}");
        for dev in [&a, &b] {
            assert!(!dev.sync().has_unsent().expect("look"), "{name}");
            let quiet = dev.sync().sync_all().expect("nothing to do");
            assert!(quiet.pushed.is_empty() && quiet.pulled.adopted.is_empty(), "{name}: {quiet:?}");
        }
    }
}

#[test]
fn test_sync_all_keeps_a_conflict_here_and_sends_the_other_branches() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced(kind);
        let name = kind.name();
        a.rename("api", "api by a");
        a.sync().sync_all().expect("a syncs");
        b.rename("api", "api by b");
        let topic = Dev::new(b.peer, "b", "topic");
        topic.init("topic guide");
        let b = Dev { main: branch("main"), ..topic };

        let round = b.sync().sync_all().expect("b syncs");
        assert_eq!(round.conflicted, [(branch("main"), 1)], "{name}: {round:?}");
        assert_eq!(round.pushed, [branch("topic")], "{name}: a branch that was never shared is sent");
        assert_eq!(b.node_name("api"), "api by b", "{name}");
        assert!(!b.sync().has_unsent().expect("look"), "{name}: what cannot be sent is not waited for");
        let again = b.sync().sync_all().expect("again");
        assert_eq!((again.conflicted.len(), again.pushed.len()), (1, 0), "{name}: {again:?}");
        a.sync().sync_all().expect("a syncs");
        assert_eq!(a.node_name("api"), "api by a", "{name}: the conflict reached nobody");

        b.sync().resolve(&b.main).expect("resolve");
        assert_eq!(b.sync().sync_all().expect("resolved").pushed, [branch("main")], "{name}");
    }
}

/// The conflicts of the one branch that has some.
fn open_conflicts(dev: &Dev) -> BranchConflicts {
    let mut open = dev.sync().open_conflicts().expect("list");
    assert_eq!(open.len(), 1, "{open:?}");
    open.remove(0)
}

fn element(target: &str) -> ConflictTarget {
    target.parse().expect("target")
}

#[test]
fn test_settle_takes_each_conflict_by_itself() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced(kind);
        let name = kind.name();
        for (dev, by) in [(&a, "by a"), (&b, "by b")] {
            dev.rename("api", by);
            dev.rename("db", by);
        }
        a.sync().sync_all().expect("a syncs");
        assert!(a.sync().open_conflicts().expect("list").is_empty(), "{name}");
        b.sync().sync_all().expect("b syncs");

        let open = open_conflicts(&b);
        assert_eq!((open.branch.clone(), open.conflicts.len()), (b.main.clone(), 2), "{name}");
        for conflict in &open.conflicts {
            let texts = (conflict.ours.as_deref().expect("ours"), conflict.theirs.as_deref().expect("theirs"));
            assert!(texts.0.contains("by b") && texts.1.contains("by a"), "{name}: {conflict:?}");
        }
        let seen = open.remote.as_ref();
        let (api, db) = (element("node:api"), element("node:db"));
        let moved = b.sync().settle(&b.main, &api, Keep::Theirs, None);
        assert!(matches!(moved, Err(Error::ConflictMoved { .. })), "{name}: {moved:?}");
        b.sync().settle(&b.main, &api, Keep::Theirs, seen).expect("take theirs");
        assert_eq!((b.node_name("api"), b.node_name("db")), ("by a".into(), "by b".into()), "{name}");
        assert_eq!(open_conflicts(&b).conflicts.len(), 1, "{name}: the other stays open");
        assert!(matches!(b.sync().push(&b.main), Err(Error::UnresolvedConflicts { .. })), "{name}");
        let again = b.sync().settle(&b.main, &api, Keep::Ours, seen);
        assert!(matches!(again, Err(Error::ConflictNotOpen { .. })), "{name}: {again:?}");

        b.sync().settle(&b.main, &db, Keep::Ours, seen).expect("keep ours");
        assert_eq!(b.sync().sync_all().expect("b sends").pushed, from_ref(&b.main), "{name}");
        a.sync().sync_all().expect("a receives");
        assert_eq!((a.node_name("api"), a.node_name("db")), ("by a".into(), "by b".into()), "{name}");
    }
}

#[test]
fn test_settle_with_every_remote_version_leaves_nothing_to_send() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced(kind);
        let name = kind.name();
        a.rename("api", "by a");
        a.sync().sync_all().expect("a syncs");
        b.rename("api", "by b");
        b.sync().sync_all().expect("b syncs");
        let open = open_conflicts(&b);
        b.sync().settle(&b.main, &element("node:api"), Keep::Theirs, open.remote.as_ref()).expect("take theirs");
        assert_eq!(b.state(false), SyncState::InSync, "{name}");
        assert!(!b.sync().has_unsent().expect("look"), "{name}");
    }
}

#[test]
fn test_settle_refuses_a_removal_something_kept_still_needs() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced_with_cache(kind);
        let name = kind.name();
        remove_cache(&a);
        a.sync().push(&a.main).expect("push");
        add_edge_to_cache(&b);
        b.sync().sync_all().expect("b syncs");
        let open = open_conflicts(&b);
        assert_eq!(open.conflicts[0].theirs, None, "{name}");
        let (cache, seen) = (element("node:cache"), open.remote.as_ref());
        let refused = b.sync().settle(&b.main, &cache, Keep::Theirs, seen);
        assert!(matches!(refused, Err(Error::ConflictStillNeeded { .. })), "{name}: {refused:?}");
        assert!(b.has_node("cache") && open_conflicts(&b).conflicts.len() == 1, "{name}: nothing changed");
        b.sync().settle(&b.main, &cache, Keep::Ours, seen).expect("keep ours");
        assert_eq!(b.sync().sync_all().expect("b sends").pushed, from_ref(&b.main), "{name}");
        a.sync().sync_all().expect("a receives");
        assert!(a.has_node("cache"), "{name}");
    }
}

#[test]
fn test_sync_all_sends_a_deletion_and_leaves_a_teammates_deletion_to_a_pull() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced_on(kind, "topic");
        let name = kind.name();
        b.sync().delete(&b.main).expect("delete");
        assert!(b.sync().has_unsent().expect("look"), "{name}");
        assert_eq!(b.sync().sync_all().expect("b syncs").pushed, from_ref(&b.main), "{name}");
        assert!(!b.sync().has_unsent().expect("look"), "{name}");
        let round = a.sync().sync_all().expect("a syncs");
        assert!(round.pushed.is_empty(), "{name}: the deletion is not undone: {round:?}");
        assert!(a.model().is_some() && !a.sync().has_unsent().expect("look"), "{name}");
        assert_eq!(a.sync().pull(&a.main, false).expect("pull").outcome, PullOutcome::Deleted, "{name}");
    }
}

#[test]
fn test_sync_all_refills_an_emptied_bucket() {
    let (world, a, b) = synced(WorldKind::ObjectStore);
    let before = a.model().expect("model").content;
    assert!(world.s3().remove_prefix(BUCKET_PREFIX) > 0);

    assert_eq!(a.sync().sync_all().expect("a syncs").pushed, from_ref(&a.main));
    let quiet = a.sync().sync_all().expect("a again");
    assert!(quiet.pushed.is_empty(), "{quiet:?}");
    let level = b.sync().sync_all().expect("b syncs");
    assert!(level.pushed.is_empty() && level.conflicted.is_empty(), "{level:?}");

    let new = Dev::new(world.peer(), "c", "main");
    assert_eq!(new.sync().sync_all().expect("c syncs").pulled.adopted, from_ref(&new.main));
    for dev in [&a, &b, &new] {
        assert_eq!(dev.model().expect("model").content, before);
    }
}

#[test]
fn test_remote_a_pull_from_an_emptied_bucket_keeps_the_model_and_a_push_sends_it() {
    let (world, a, _b) = synced(WorldKind::ObjectStore);
    world.s3().remove_prefix(BUCKET_PREFIX);
    assert_eq!(a.state(true), SyncState::LocalOnly);
    assert_eq!(a.sync().pull(&a.main, false).expect("pull").outcome, PullOutcome::UpToDate);
    assert!(a.model().is_some());
    assert_eq!(a.sync().push(&a.main).expect("push").outcome, PushOutcome::Pushed);
    assert_eq!(a.state(true), SyncState::InSync);
}

#[test]
fn test_sync_all_an_older_model_that_refilled_the_bucket_does_not_replace_a_newer_one() {
    let (world, a, b) = synced(WorldKind::ObjectStore);
    a.rename("api", "api by a");
    a.sync().sync_all().expect("a syncs");
    world.s3().remove_prefix(BUCKET_PREFIX);
    assert_eq!(b.sync().sync_all().expect("b syncs").pushed, from_ref(&b.main));

    let forwarded = a.sync().fast_forward_all().expect("a fetches");
    assert!(forwarded.adopted.is_empty() && forwarded.failed.is_empty(), "{forwarded:?}");
    let round = a.sync().sync_all().expect("a syncs");
    assert_eq!(round.conflicted, [(a.main.clone(), 1)], "{round:?}");
    assert_eq!(a.node_name("api"), "api by a");
}

#[test]
fn test_sync_all_a_model_deleted_and_created_again_is_still_brought_in() {
    let (_world, a, b) = synced_on(WorldKind::ObjectStore, "topic");
    a.rename("api", "api by a");
    a.sync().sync_all().expect("a syncs");
    b.sync().sync_all().expect("b syncs");
    b.sync().delete(&b.main).expect("delete");
    b.sync().sync_all().expect("b sends the deletion");
    b.init("another guide");
    b.sync().sync_all().expect("b sends the new model");

    assert_eq!(a.sync().sync_all().expect("a syncs").pulled.adopted, from_ref(&a.main));
    assert_eq!(a.model().expect("a").content, b.model().expect("b").content);
}

#[test]
fn test_sync_all_a_branch_that_cannot_sync_does_not_stop_the_others() {
    for kind in WorldKind::ALL {
        let name = kind.name();
        let world = World::new(kind);
        let (a, b) = (Dev::new(world.peer(), "a", "main"), Dev::new(world.peer(), "b", "main"));
        a.init("one");
        a.sync().sync_all().expect("a syncs");
        b.init("two");
        let b = Dev::new(b.peer, "b", "topic");
        b.init("topic guide");

        let round = b.sync().sync_all().expect("b syncs");
        assert!(
            matches!(&round.pulled.failed[..], [(on, Error::LineageMismatch { .. })] if on.as_str() == "main"),
            "{name}: {round:?}"
        );
        assert_eq!(round.pushed, [branch("topic")], "{name}");
    }
}

#[test]
fn test_sync_all_merges_again_when_a_teammate_sends_first() {
    let (_world, a, b) = synced(WorldKind::ObjectStore);
    b.rename("db", "db by b");
    let b_remote = b.peer.store.remote().expect("remote");
    let seen = b_remote.read_remote(&b.main).expect("read").expect("remote model");
    a.rename("api", "api by a");
    let (teammate_store, teammate_model) = (Arc::clone(&a.peer.store), a.model().expect("model"));
    let teammate_main = a.main.clone();
    let teammate: Mutex<Option<()>> = Mutex::new(Some(()));
    let racing = SpyStore::new(Arc::clone(&b.peer.store), move |at| {
        if matches!(at, ModelAt::Working { .. }) && teammate.lock().expect("lock").take().is_some() {
            teammate_store
                .remote()
                .expect("remote")
                .push(&teammate_main, &teammate_model, Some(&seen.revision))
                .expect("the teammate's push lands");
        }
    });
    let syncer = Syncer::new(&racing, &b.peer.project, &b.peer.services, &b.peer.config, &b.engines, &b.narration, "b");

    let round = syncer.sync_all().expect("sync");
    assert_eq!((&round.merged, &round.pushed), (&vec![b.main.clone()], &vec![b.main.clone()]), "{round:?}");
    assert!(round.pulled.failed.is_empty(), "{round:?}");
    assert_eq!((b.node_name("api"), b.node_name("db")), ("api by a".into(), "db by b".into()));
}

#[test]
fn test_sync_all_starts_over_when_an_edit_lands_during_the_merge() {
    for kind in WorldKind::ALL {
        let (_world, a, b) = synced(kind);
        let name = kind.name();
        a.rename("api", "api by a");
        a.sync().sync_all().expect("a syncs");
        b.rename("db", "db by b");

        // Lands when the merge has read the local model and is about to replace it.
        let (store, services, main) = (Arc::clone(&b.peer.store), b.peer.services.clone(), b.main.clone());
        let reads = Mutex::new(0);
        let racing = SpyStore::new(Arc::clone(&b.peer.store), move |at| {
            let mut reads = reads.lock().expect("lock");
            *reads += usize::from(matches!(at, ModelAt::Working { .. }));
            if *reads != 3 {
                return;
            }
            *reads += 1;
            let current = store.read(&ModelAt::Working { branch: &main }).expect("read").expect("model");
            let mut cel = deserialize_cel(&current.files).expect("load").cel;
            cel.guide = Some("guide by b".to_owned());
            let before = current.meta.expect("meta");
            let meta = StateMeta { serial: before.serial.next().expect("serial"), ..before };
            store
                .write(&WriteRequest {
                    branch: &main,
                    files: &serialize_cel(&cel).expect("serialize"),
                    meta: Some(&meta),
                    expected: &Expected::At(current.revision),
                    merged_from: None,
                    when_ms: services.now_millis(),
                })
                .expect("local edit");
        });
        let (peer, limits) = (&b.peer, &b.narration);
        let syncer = Syncer::new(&racing, &peer.project, &peer.services, &peer.config, &b.engines, limits, "b");
        let round = syncer.sync_all().expect("sync");
        assert!(round.pulled.failed.is_empty(), "{name}: {round:?}");
        assert_eq!(round.pushed, from_ref(&b.main), "{name}: {round:?}");
        assert_eq!((b.node_name("api"), b.guide()), ("api by a".into(), "guide by b".into()), "{name}");
        assert_eq!(b.state(true), SyncState::InSync, "{name}");
    }
}
