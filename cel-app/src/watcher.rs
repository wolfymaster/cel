use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use cel_core::{Cel, Clock, Entropy, Manifest, Model};
use cel_extract::CancelFlag;
use cel_rules::EngineRegistry;

use crate::app::App;
use crate::codebases::problem;
use crate::config::{NarrationLimits, RepoConfig, StoreConfig};
use crate::error::Error;
use crate::facts::GitFacts;
use crate::promote::StoredBase;
use crate::push_layer::LayerPusher;
use crate::repo::{Branch, GitRepo, LoadedCel, REMOTE_LAYER_NAME_PREFIX, load_cel};
use crate::source::{CelStamp, cel_stamp};
use crate::store::{
    BranchConflicts, BranchName, ConflictTarget, ContentId, Describes, DivergedReason, Freshness, Keep, LayerBranch,
    LayerSeed, LayerVerdict, ModelAt, ModelStore, Services, StoredModel, SyncRound, SyncState, Syncer, WorkingState,
    check_store_place, layer_branches, model_freshness, record_label, strip_userinfo, validate_layer_name,
};

/// Name of the layer holding the uncommitted `.cel/` of the working tree. `HEAD` passes
/// `validate_layer_name` but git refuses it as a branch name, so it cannot collide with a
/// branch layer; it also reads naturally as "what is checked out here".
pub const WORKING_TREE_LAYER: &str = "HEAD";

/// Longest reason a `WorktreeMark` carries for a model that does not load; the full error goes to
/// the refresh report.
const MAX_INVALID_REASON_CHARS: usize = 160;

/// The default branch's name, shared between the watcher that resolves it and the `GitFacts`
/// that need it for ancestry checks. `None` until the first refresh succeeds.
pub(crate) type DefaultBranchCell = Arc<RwLock<Option<String>>>;

/// Why a layer stopped being a layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetireReason {
    /// The branch head is an ancestor of the default branch head.
    Merged,
    /// The branch no longer exists.
    Deleted,
    /// The branch's `.cel/` equals the default branch's (or the branch became the default).
    SameAsBase,
    /// The branch no longer has a `.cel/`.
    NoCel,
    /// The branch is checked out in a linked worktree whose `.cel/` is gone.
    NoWorktreeCel,
    /// A remote-tracking branch whose local branch of the same name holds the same commit: the
    /// local branch is the layer, the remote one adds nothing.
    SameAsLocalBranch,
    /// The configuration no longer offers this kind of layer (the working tree with
    /// `include_working_tree` off, a remote-tracking branch with `include_remote` off), so a
    /// record left by an earlier run is dropped.
    Disabled,
}

/// What one `RepoWatcher::refresh` changed in the app.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefreshReport {
    /// The base model was replaced.
    pub base_changed: bool,
    /// Layers created this refresh.
    pub added: Vec<String>,
    /// Layers whose source or diff was replaced. A layer can be listed although its diff came out
    /// equal (its tree changed without changing the diff); the app's events are the truth for
    /// what actually changed.
    pub updated: Vec<String>,
    /// Layers removed, with why.
    pub retired: Vec<(String, RetireReason)>,
    /// `(name, reason)` for each branch or working tree that could not be used. A layer already
    /// in the app keeps its previous version. A deterministic problem (unreadable or invalid
    /// `.cel/`, a bad name, a draft that already uses the branch's name) is reported once,
    /// until the branch moves; a transient one (the store refused the write) is reported every
    /// refresh until it clears.
    pub skipped: Vec<(String, String)>,
    /// `(name, reason)` for layers still diffed against the previous base because recomputing
    /// them against the new one failed. They are retried on the next refresh.
    pub stale: Vec<(String, String)>,
    /// What the loader noticed, such as legacy v0 directories, each prefixed with its origin, a
    /// failed fetch (once, until its message changes or a fetch succeeds), a stored layer record
    /// that cannot be read, and a layer removed here that is shown again because a teammate
    /// pushed work after it (once per layer, until it is no longer so).
    pub warnings: Vec<String>,
    /// A fetch of `origin` ran and succeeded in this refresh.
    pub fetched: bool,
    /// Branches whose model was fast-forwarded from the store's remote in this refresh.
    pub fast_forwarded: Vec<String>,
    /// Branches whose model both sides had changed, merged in this refresh.
    pub merged: Vec<String>,
    /// What was sent to the store's remote in this refresh: branches by name, layer records, plans
    /// and releases by what they are called.
    pub pushed: Vec<String>,
    /// Layers whose record was brought in from the store's remote in this refresh, fast-forwarded
    /// or merged, so anything about them may have changed.
    pub records_arrived: Vec<String>,
    /// Plans brought in from the store's remote, or removed because it removed them.
    pub plans_arrived: Vec<String>,
    /// Releases brought in from the store's remote, or removed because it removed them.
    pub releases_arrived: Vec<String>,
    /// Branch layer records left behind by deleted branches, removed from the store. Drafts are
    /// never pruned; fetched copies are left to `fetch --prune`.
    pub pruned: Vec<String>,
}

/// A layer the watcher put in the app and the model it was built from, kept so a new base can
/// re-diff it without reading git again.
struct Tracked {
    /// `None` for a layer read from a working tree (`HEAD` or a linked worktree), which has no
    /// stored content id and is compared by content.
    tree: Option<ContentId>,
    model: Model,
    /// The app still holds a diff against an older base, because the last replacement failed.
    stale: bool,
}

/// What a layer read from a linked worktree looks like now, for display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeMark {
    /// The worktree's directory as its last two path components (`wt/feat-x`), never a full path.
    pub place: String,
    /// The worktree's `.cel/` differs from the one committed at the branch tip, file by file:
    /// a stray untracked file there (an editor's swap file) counts too.
    pub uncommitted: bool,
    /// Newest modification time under its `.cel/`, in milliseconds since the Unix epoch.
    pub modified_ms: Option<u64>,
    /// The layer's model changed within `WorktreeWatch::activity_window`.
    pub active: bool,
    /// Why the newest files did not load, at most `MAX_INVALID_REASON_CHARS` long; the layer still
    /// shows the last model that did.
    pub invalid: Option<String>,
}

/// What a worktree layer was last judged from: when all three are unchanged, its files are not
/// read again.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WorktreeInputs {
    stamp: Option<CelStamp>,
    branch_tree: Option<ContentId>,
    base_commit: String,
}

/// The `.cel/` of a worktree: the files as read, for comparing with the branch tip, and the
/// model parsed from them.
struct WorktreeRead {
    files: BTreeMap<String, String>,
    loaded: LoadedCel,
}

/// One linked worktree with a branch checked out, as the watcher follows it.
struct WorktreeState {
    path: PathBuf,
    place: String,
    /// The stamp last taken, by `tick` or `refresh`.
    seen: Option<CelStamp>,
    /// What the layer was last judged from; `None` until a judgement settled, which makes the next
    /// refresh read the files again.
    judged: Option<WorktreeInputs>,
    /// The mark's `uncommitted`, as of `judged`.
    uncommitted: bool,
    /// When the layer's model last changed, on the watcher's clock.
    changed_at_ms: Option<u64>,
    /// The mark's `invalid`: why the files of `judged` did not load.
    invalid: Option<String>,
}

impl WorktreeState {
    fn new(path: PathBuf) -> Self {
        Self {
            place: last_two_components(&path),
            path,
            seen: None,
            judged: None,
            uncommitted: false,
            changed_at_ms: None,
            invalid: None,
        }
    }
}

/// The base as of the last successful refresh.
struct BaseState {
    default_branch: String,
    /// `None` when the default branch has no `.cel/`, which makes the base empty.
    tree: Option<ContentId>,
    manifest: Option<Manifest>,
    describes: Vec<Describes>,
}

/// What a branch is, judged against the base.
enum Verdict {
    Layer(ContentId),
    NotALayer(RetireReason),
}

/// The default branch as read in one refresh: one commit, used for the tree and for every
/// ancestry judgement.
struct BaseRead {
    default_branch: String,
    commit: String,
    tree: Option<ContentId>,
    manifest: Option<Manifest>,
    describes: Vec<Describes>,
    /// `Some` when the base differs from the one last installed.
    new_base: Option<Cel>,
    warnings: Vec<String>,
}

/// Keeps an `App` in step with a git repository: the default branch is the base, every other
/// branch whose `.cel/` differs from it and is not merged into it is a read-only layer named
/// after the branch. A remote-tracking branch is a layer too, unless a local branch of the same
/// name already holds its commit. Polling is the caller's job: call `tick` every `tick_interval`
/// (it blocks on git and the file system) from a blocking thread.
pub struct RepoWatcher<C: Clock> {
    repo: GitRepo,
    store: Arc<dyn ModelStore>,
    sync: Option<Arc<SyncContext>>,
    standing: StoreStanding,
    standing_key: Option<StandingKey>,
    config: RepoConfig,
    clock: C,
    last_refresh_ms: Option<u64>,
    last_report: Option<RefreshReport>,
    default_branch: DefaultBranchCell,
    base: Option<BaseState>,
    layers: BTreeMap<String, Tracked>,
    /// Branches that failed deterministically, with the fingerprint of the failing input, so the
    /// same failure is reported once instead of every poll. Swept against the branches present.
    failed: BTreeMap<String, String>,
    last_fetch_ms: Option<u64>,
    /// Fetch and sync at the next refresh, whatever the intervals say.
    asked: bool,
    /// Why the last fast-forward of the store failed; `None` once one succeeds.
    pull_problem: Option<String>,
    /// The last sync held a branch back over its conflicts.
    held_back: bool,
    /// The problem last put in a report, so a repeating one is reported once.
    pull_warned: Option<String>,
    /// How many syncs of the store in a row failed, wholly or in part.
    sync_failures: u32,
    /// When to sync again after a failure; `None` while the last sync succeeded.
    sync_retry_ms: Option<u64>,
    last_push_check_ms: Option<u64>,
    /// Records left diverged as the last tick reported them, so a reason is warned about once.
    diverged_warned: Vec<(String, DivergedReason)>,
    /// How the last fetch of `origin` went, so a repeating failure is reported once.
    origin: Option<OriginFetch>,
    /// Why the checkout could not follow `origin` last time, so it is warned about once.
    follow_failure: Option<String>,
    /// Names of the persisted branch layer records (the working-tree layer's among them) found at
    /// the start of this refresh, so a layer left over from an earlier run can be dropped when its
    /// branch stops being a layer. Drafts are never in here. Names leave the set as they are
    /// removed.
    persisted: BTreeSet<String>,
    /// Layer records the store could not read, as last warned about, so each is reported once.
    unreadable_seen: BTreeSet<(String, String)>,
    /// Removed layers whose teammate's work is shown, as last warned about.
    resurfaced_seen: BTreeSet<String>,
    /// Linked worktrees by the branch they have checked out, as of the last refresh.
    worktrees: BTreeMap<String, WorktreeState>,
    /// Worktree records git listed that are not UTF-8, as last warned about.
    unreadable_worktrees_seen: BTreeSet<String>,
    /// When `tick` last saw a worktree's `.cel/` change; cleared by `refresh`.
    change_seen_ms: Option<u64>,
    /// How many times a worktree's `.cel/` was read.
    worktree_reads: u64,
}

/// What the watcher needs to keep a store with a remote in step, and to say how it stands.
pub struct SyncSettings {
    pub services: Services,
    pub config: StoreConfig,
    /// The limits a merge of two stores' narration reports against; the app's own.
    pub narration: NarrationLimits,
    /// Who the locks a pull takes are taken as.
    pub owner: String,
    /// The store branch whose standing is reported; the default branch when `None`.
    pub branch: Option<BranchName>,
}

struct SyncContext {
    settings: SyncSettings,
    engines: EngineRegistry,
    /// A conflict was settled since the last sync, so its branch can be sent.
    settled: AtomicBool,
}

/// Lists and settles the conflicts of the watcher's store, from any thread and without the network.
#[derive(Clone)]
pub struct ConflictDesk {
    store: Arc<dyn ModelStore>,
    repo: GitRepo,
    sync: Arc<SyncContext>,
}

impl ConflictDesk {
    /// See `Syncer::open_conflicts`.
    pub fn open(&self) -> Result<Vec<BranchConflicts>, Error> {
        self.syncer().open_conflicts()
    }

    /// See `Syncer::settle`. With `RepoConfig::auto_sync` the next refresh sends the branch once its
    /// last conflict is settled.
    pub fn settle(
        &self,
        branch: &BranchName,
        target: &ConflictTarget,
        keep: Keep,
        seen: Option<&ContentId>,
    ) -> Result<(), Error> {
        self.syncer().settle(branch, target, keep, seen)?;
        self.sync.settled.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn syncer(&self) -> Syncer<'_> {
        syncer(&*self.store, &self.repo, &self.sync)
    }
}

/// How the store's model of one branch stands, as of the last refresh. Texts are redacted: no
/// credential or URL userinfo.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StoreStanding {
    /// Against the remote, as of the last fetch; `None` for a store without a remote, and before
    /// the first refresh.
    pub sync: Option<SyncState>,
    /// Against the code the model describes; `None` when the store records no such link.
    pub freshness: Option<Freshness>,
    /// The last background pull that failed, until one succeeds, or why the standing is unknown.
    pub problem: Option<String>,
    /// The watched branch, or one the last sync held back, has conflicts to settle.
    pub conflicts: bool,
}

/// How the last fetch of a project's `origin` went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OriginFetch {
    /// As git has it, which can include credentials: shorten it with `display_location` to show it.
    pub url: String,
    /// Why it failed, redacted.
    pub problem: Option<String>,
}

fn syncer<'a>(store: &'a dyn ModelStore, project: &'a GitRepo, sync: &'a SyncContext) -> Syncer<'a> {
    let settings = &sync.settings;
    Syncer::new(
        store,
        project,
        &settings.services,
        &settings.config,
        &sync.engines,
        &settings.narration,
        &settings.owner,
    )
}

/// What `stand` last worked a standing out from; the standing holds while this does.
#[derive(PartialEq)]
struct StandingKey {
    local: Option<ContentId>,
    bookkeeping: Option<WorkingState>,
    head: Option<String>,
}

/// The default branch head a branch is judged against.
struct BaseRef<'a> {
    commit: &'a str,
    tree: Option<&'a ContentId>,
}

/// What a branch is called as a layer.
struct LayerName<'a> {
    name: String,
    /// The branch's own name, without `origin/`: what a teammate's record of it is filed under.
    plain: &'a str,
    /// The branch head.
    commit: &'a str,
    /// The commit of the local branch of the same plain name, for a remote-tracking branch.
    local_commit: Option<&'a str>,
}

/// A branch whose model is about to become a layer.
struct Candidate<'a> {
    name: &'a str,
    content: ContentId,
    seed: LayerSeed<'a>,
    /// Reads the model; called only when `content` is new.
    read: Box<dyn Fn() -> Result<Option<StoredModel>, Error> + 'a>,
}

/// What `RepoWatcher::install` puts in the app as one layer.
struct Installable<'a> {
    /// Where the layer's record starts from when it has none; see `App::load_read_only_layer`.
    seed: LayerSeed<'a>,
    /// `None` for the working-tree layer.
    tree: Option<ContentId>,
    model: Model,
}

impl<C: Clock> RepoWatcher<C> {
    /// Fails with `InvalidConfig` when `config` does not validate, or asks for the working-tree
    /// layer of a store that does not hold the checked-out model. Reads nothing; the first
    /// `refresh` does. The models are read through `store`; `project` holds the code, whose
    /// ancestry decides what is merged whatever the store.
    pub fn new(project: GitRepo, store: Arc<dyn ModelStore>, config: RepoConfig, clock: C) -> Result<Self, Error> {
        config.validate()?;
        if config.include_worktrees && !store.tracks_checkout() {
            return Err(Error::InvalidConfig(
                "include_worktrees needs the in-repo store: a worktree holds that model only",
            ));
        }
        if config.include_working_tree && !store.tracks_checkout() {
            return Err(Error::InvalidConfig(
                "include_working_tree needs the in-repo store: the working tree holds that model only",
            ));
        }
        Ok(Self {
            repo: project,
            store,
            sync: None,
            standing: StoreStanding::default(),
            standing_key: None,
            config,
            clock,
            last_refresh_ms: None,
            last_report: None,
            default_branch: Arc::new(RwLock::new(None)),
            base: None,
            layers: BTreeMap::new(),
            failed: BTreeMap::new(),
            last_fetch_ms: None,
            asked: false,
            pull_problem: None,
            held_back: false,
            pull_warned: None,
            sync_failures: 0,
            sync_retry_ms: None,
            last_push_check_ms: None,
            diverged_warned: Vec::new(),
            origin: None,
            follow_failure: None,
            persisted: BTreeSet::new(),
            unreadable_seen: BTreeSet::new(),
            resurfaced_seen: BTreeSet::new(),
            worktrees: BTreeMap::new(),
            unreadable_worktrees_seen: BTreeSet::new(),
            change_seen_ms: None,
            worktree_reads: 0,
        })
    }

    /// Makes a due fetch also fast-forward the store from its remote, and `refresh` report how the
    /// store stands. Fails with `Rules` when the rule engines cannot be built.
    pub fn with_sync(mut self, settings: SyncSettings) -> Result<Self, Error> {
        let engines = EngineRegistry::with_defaults()?;
        self.sync = Some(Arc::new(SyncContext { settings, engines, settled: AtomicBool::new(false) }));
        Ok(self)
    }

    /// The store the models are read through.
    pub fn store(&self) -> &dyn ModelStore {
        &*self.store
    }

    /// Where conflicts with the store's remote are settled; `None` without `with_sync` or a remote.
    pub fn conflicts(&self) -> Option<ConflictDesk> {
        self.store.remote()?;
        let sync = Arc::clone(self.sync.as_ref()?);
        Some(ConflictDesk { store: Arc::clone(&self.store), repo: self.repo.clone(), sync })
    }

    /// The model behind the base, for `App::with_stored_base`; `None` for a store that keeps the
    /// model with the code, where it changes with a commit.
    pub fn stored_base(&self, services: Services) -> Option<StoredBase> {
        (!self.store.tracks_checkout()).then(|| {
            StoredBase::new(Arc::clone(&self.store), self.repo.clone(), services, Arc::clone(&self.default_branch))
        })
    }

    /// What sends layers to the project's repository, for `App::with_pusher`; `None` for a store that
    /// keeps the model elsewhere, and where pushing is not set up.
    pub fn layer_pusher(&self, services: Services) -> Result<Option<LayerPusher>, Error> {
        match &self.config.push {
            Some(push) if self.store.tracks_checkout() => {
                LayerPusher::new(self.repo.clone(), push, services, Arc::clone(&self.default_branch))
            }
            _ => Ok(None),
        }
    }

    /// How the store's model of the watched branch stands, as of the last refresh.
    pub fn sync_status(&self) -> &StoreStanding {
        &self.standing
    }

    /// How the last fetch of `origin` went; `None` before the first and without an `origin`.
    pub fn origin(&self) -> Option<&OriginFetch> {
        self.origin.as_ref()
    }

    /// The fact source for this repository, for `App::new`. It follows the default branch the
    /// watcher resolves.
    pub fn facts(&self) -> GitFacts {
        GitFacts::new(self.repo.clone(), Arc::clone(&self.default_branch))
    }

    /// Makes the next `tick` fetch `origin` and bring the store level with its remote, even without
    /// `RepoConfig::fetch_interval` and while a retry waits.
    pub fn look_now(&mut self) {
        self.asked = true;
        self.sync_retry_ms = None;
    }

    /// True when `look_now` was called, no refresh has run yet, or `poll_interval` has passed on the
    /// injected clock since the last one started.
    pub fn due(&self) -> bool {
        if self.asked {
            return true;
        }
        let Some(last) = self.last_refresh_ms else {
            return true;
        };
        let interval = u64::try_from(self.config.poll_interval.as_millis()).unwrap_or(u64::MAX);
        self.clock.now_millis().saturating_sub(last) >= interval
    }

    /// How often the caller should call `tick`: `poll_interval`, or with `include_worktrees` the
    /// shorter of it and `WorktreeWatch::check_interval`.
    pub fn tick_interval(&self) -> Duration {
        if self.config.include_worktrees {
            self.config.poll_interval.min(self.config.worktree_watch.check_interval)
        } else {
            self.config.poll_interval
        }
    }

    /// One step of a polling loop that calls it every `tick_interval`. Without `include_worktrees`
    /// it is `refresh`. With it, a `refresh` runs when `due`; otherwise every known worktree's
    /// `.cel/` is stat-ed (nothing is read), and once a change has stayed quiet for
    /// `WorktreeWatch::debounce` a `refresh` runs, so a burst of writes costs one. `None` when no
    /// refresh ran. Fails as `refresh` does.
    pub fn tick<AC: Clock + Clone, E: Entropy>(&mut self, app: &App<AC, E>) -> Result<Option<RefreshReport>, Error> {
        if !self.config.include_worktrees || self.due() {
            return self.refresh_keeping_changes(app).map(Some);
        }
        let now = self.clock.now_millis();
        let default = self.base.as_ref().map(|base| base.default_branch.as_str());
        // A worktree on the default branch is the base, read from git: its writes change nothing.
        for (_, state) in self.worktrees.iter_mut().filter(|(branch, _)| Some(branch.as_str()) != default) {
            let stamp = cel_stamp(&state.path);
            if stamp != state.seen {
                state.seen = stamp;
                self.change_seen_ms = Some(now);
            }
        }
        let debounce = millis(self.config.worktree_watch.debounce);
        match self.change_seen_ms {
            Some(at) if now.saturating_sub(at) >= debounce => self.refresh_keeping_changes(app).map(Some),
            _ => Ok(None),
        }
    }

    /// `refresh`, except that a change `tick` saw is still pending after a failed refresh, so it
    /// is retried on the next tick rather than at the next `poll_interval`.
    fn refresh_keeping_changes<AC: Clock + Clone, E: Entropy>(
        &mut self,
        app: &App<AC, E>,
    ) -> Result<RefreshReport, Error> {
        let pending = self.change_seen_ms;
        let refreshed = self.refresh(app);
        if refreshed.is_err() {
            self.change_seen_ms = pending;
        }
        refreshed
    }

    /// How each layer read from a linked worktree looks now, by layer name; `active` is judged on
    /// the injected clock at the time of the call.
    pub fn worktree_marks(&self) -> BTreeMap<String, WorktreeMark> {
        let now = self.clock.now_millis();
        let window = millis(self.config.worktree_watch.activity_window);
        self.worktrees
            .iter()
            .filter(|(name, state)| {
                self.layers.get(*name).is_some_and(|tracked| tracked.tree.is_none() || state.invalid.is_some())
            })
            .map(|(name, state)| {
                let mark = WorktreeMark {
                    place: state.place.clone(),
                    uncommitted: state.uncommitted,
                    modified_ms: state.judged.as_ref().and_then(|j| j.stamp).and_then(|stamp| stamp.newest_modified_ms),
                    active: state.changed_at_ms.is_some_and(|at| now.saturating_sub(at) < window),
                    invalid: state.invalid.clone(),
                };
                (name.clone(), mark)
            })
            .collect()
    }

    /// How many times a linked worktree's `.cel/` was read, retries included.
    pub fn worktree_reads(&self) -> u64 {
        self.worktree_reads
    }

    /// The switch that stops the git command in progress and every later one, and so the refresh
    /// that runs them; trip it at shutdown so a refresh blocked on a slow remote, or one with many
    /// branches to go, ends at once instead of outliving the process.
    pub fn cancel_handle(&self) -> CancelFlag {
        self.repo.cancel_handle()
    }

    /// The base's manifest as of the last refresh; `None` before the first, for a legacy v0 base
    /// and for a default branch without `.cel/`.
    pub fn manifest(&self) -> Option<&Manifest> {
        self.base.as_ref().and_then(|base| base.manifest.as_ref())
    }

    /// The commits the base describes, as of the last refresh that brought another base; see
    /// `StateMeta::describes`.
    pub fn describes(&self) -> &[Describes] {
        self.base.as_ref().map_or(&[], |base| &base.describes)
    }

    /// The report of the last refresh that succeeded, for logging the startup state.
    pub fn last_report(&self) -> Option<&RefreshReport> {
        self.last_report.as_ref()
    }

    /// Brings `app` in step with the repository and reports what changed.
    ///
    /// The default branch is found from the override, else the repository's own hints (`origin/HEAD`,
    /// `main`, `master`), then followed through each branch's manifest `default_branch` until it
    /// is stable. A default branch without `.cel/` is an empty base, with a warning.
    ///
    /// When `RepoConfig::fetch_interval` has passed, `origin` is fetched first (with `--prune`, so
    /// branches deleted upstream disappear). A failed fetch is a warning, never a failed refresh.
    /// The store is then brought level with its remote, and with `RepoConfig::auto_sync` that also
    /// happens shortly after a change here.
    /// With `RepoConfig::follow_origin` the checkout is then fast-forwarded, so what was merged
    /// upstream becomes the base.
    /// A remote-tracking branch `origin/x` is not a layer when local `x` holds the same commit or
    /// is ahead of it (the remote commit is an ancestor of the local one: it adds no work); when
    /// it holds commits local `x` lacks both are layers, and a local branch literally named
    /// `origin/x` does not hide it: the remote one is then the layer `remotes/origin/x`. A layer
    /// that has no record of its own starts from the one fetched from `origin` for the same
    /// branch. After the branches are handled, a persisted branch layer record whose branch no
    /// longer exists is deleted (`pruned`), and one whose branch exists but is excluded by the
    /// configuration (a remote-tracking branch without `include_remote`) is retired as
    /// `Disabled`. Drafts are never retired or pruned.
    ///
    /// With `include_worktrees`, a local branch checked out in a linked worktree (not this
    /// repository's own checkout, which has the `HEAD` layer) is read from that worktree's
    /// `.cel/` instead of from git: one layer per branch, the working tree winning. Its files are
    /// read again only when their stamp, the branch's committed `.cel/` or the base commit
    /// moved. A worktree whose `.cel/` holds uncommitted edits stays a layer even when its
    /// branch is merged; a clean one is judged as its branch would be. A model that does not load
    /// is read once more after `WorktreeWatch::torn_read_retry`; if it still fails, the layer keeps
    /// its previous model and its `WorktreeMark` says why. When the worktree goes, the branch is
    /// judged from git again.
    ///
    /// Costs one git process to list branches plus, per branch, one to hash its `.cel/` and one
    /// ancestry check for tracked layers; a tree is read only when its hash is new. Worktrees cost
    /// one more process to list them.
    ///
    /// Fails when the default branch cannot be resolved (including `DefaultBranchCycle`), git
    /// cannot list branches, the base `.cel/` cannot be read or is invalid, or the store may not
    /// hold it (`StoreInCodebase`); the app is untouched then. It also fails with `Extract(Cancelled)` as soon as `cancel_handle` is
    /// tripped (checked after the fetch and before each branch), which can leave the layers
    /// handled so far in place; the next refresh completes them. Anything wrong with one other branch goes to `skipped` and never fails the
    /// refresh.
    pub fn refresh<AC: Clock + Clone, E: Entropy>(&mut self, app: &App<AC, E>) -> Result<RefreshReport, Error> {
        let now = self.clock.now_millis();
        let first = self.last_refresh_ms.replace(now).is_none();
        self.change_seen_ms = None;
        let mut report = RefreshReport::default();
        // The first refresh shows what is on disk, so a remote that is down cannot hold up a start.
        if self.config.auto_sync.is_none() || !first {
            let fetch_was_due = self.fetch_if_due(now, &mut report);
            if self.sync_due(now, fetch_was_due) {
                self.sync_store(&mut report);
                // That sent everything there was to send.
                self.last_push_check_ms = Some(now);
            }
        }
        self.repo.check_cancelled()?;
        if self.config.include_worktrees {
            self.sync_worktrees(&mut report)?;
        } else {
            self.worktrees.clear();
        }
        self.persisted = app.branch_layers()?;
        self.warn_unreadable(app, &mut report);

        let base = self.resolve_base()?;
        let default = base.default_branch.clone();
        if let Some(cel) = &base.new_base {
            app.set_base_cel(cel.clone())?;
            report.base_changed = true;
            self.failed.clear();
        }
        report.warnings.extend(base.warnings.iter().map(|w| format!("{default}: {w}")));
        *self.default_branch.write().unwrap_or_else(PoisonError::into_inner) = Some(default.clone());
        self.base = Some(BaseState {
            default_branch: default.clone(),
            tree: base.tree.clone(),
            manifest: base.manifest,
            describes: base.describes,
        });

        let rediff = report.base_changed;
        let base_ref = BaseRef { commit: &base.commit, tree: base.tree.as_ref() };
        let mut present = if self.store.tracks_checkout() {
            self.refresh_project_branches(app, &base_ref, rediff, &default, &mut report)?
        } else {
            self.refresh_stored_branches(app, &base_ref, &default, rediff, &mut report)?
        };
        let vanished: Vec<String> = self
            .layers
            .keys()
            .filter(|name| !present.contains(*name) && name.as_str() != WORKING_TREE_LAYER)
            .cloned()
            .collect();
        for name in vanished {
            self.retire(app, &name, RetireReason::Deleted, &mut report);
        }
        self.retire_excluded(app, &present, &mut report);
        self.failed.retain(|name, _| present.contains(name) || name == WORKING_TREE_LAYER);
        if self.config.include_working_tree {
            self.refresh_working_tree(app, rediff, &mut report);
        } else if self.layers.contains_key(WORKING_TREE_LAYER) || self.persisted.contains(WORKING_TREE_LAYER) {
            self.retire(app, WORKING_TREE_LAYER, RetireReason::Disabled, &mut report);
        }
        if self.config.include_working_tree {
            present.insert(WORKING_TREE_LAYER.to_owned());
        }
        self.prune_orphans(app, &present, &mut report);
        for layer in report.records_arrived.clone() {
            if let Err(e) = app.record_arrived(&layer) {
                report
                    .warnings
                    .push(format!("layer {layer}: its arrived record could not be read: {}", redact(&e.to_string())));
            }
        }
        app.plans_arrived(&report.plans_arrived, &report.releases_arrived);
        self.standing = self.stand(&default, &mut report);
        self.last_report = Some(report.clone());
        Ok(report)
    }

    /// Judges every project branch (and, with `include_remote`, remote-tracking branch) by its own
    /// commit's model. Returns the names present, whether or not they are layers.
    fn refresh_project_branches<AC: Clock + Clone, E: Entropy>(
        &mut self,
        app: &App<AC, E>,
        base_ref: &BaseRef<'_>,
        rediff: bool,
        default: &str,
        report: &mut RefreshReport,
    ) -> Result<BTreeSet<String>, Error> {
        let listing = self.repo.branches(self.config.include_remote)?;
        let mut present = BTreeSet::new();
        for name in &listing.unreadable {
            present.insert(name.clone());
            self.note_failure(name, "not-utf8", "branch name is not valid UTF-8", report);
        }
        let locals: BTreeMap<&str, &str> =
            listing.branches.iter().filter(|b| !b.is_remote).map(|b| (b.name.as_str(), b.commit.as_str())).collect();
        for branch in &listing.branches {
            self.repo.check_cancelled()?;
            let layer = layer_name_of(branch, &locals);
            let (name, local_commit) = (layer.name.clone(), layer.local_commit);
            if !present.insert(name.clone()) {
                self.note_failure(&name, &branch.commit, "another branch already has this layer name", report);
                continue;
            }
            match self.adds_nothing_over(layer.commit, local_commit) {
                Ok(true) => {
                    self.retire(app, &name, RetireReason::SameAsLocalBranch, report);
                    continue;
                }
                Ok(false) => {}
                Err(e) => {
                    self.note_failure(&name, &branch.commit, &e.to_string(), report);
                    continue;
                }
            }
            if name == default {
                self.retire(app, &name, RetireReason::SameAsBase, report);
                continue;
            }
            let worktree = self.worktrees.get(&name).filter(|_| !branch.is_remote).map(|state| state.path.clone());
            if let Some(path) = worktree {
                self.refresh_worktree(app, &layer, &path, base_ref, rediff, report);
            } else {
                self.refresh_branch(app, &layer, base_ref, rediff, report);
            }
        }
        Ok(present)
    }

    /// Judges the store's own branches, by `layer_branches`: a branch is a layer when its model
    /// differs from the base's and its code is not merged into the project's default branch. The
    /// layer is named after the branch, whether its code is local or remote-tracking. Returns the
    /// names present: the layers, and the branches that stopped being layers but still exist.
    fn refresh_stored_branches<AC: Clock + Clone, E: Entropy>(
        &mut self,
        app: &App<AC, E>,
        base_ref: &BaseRef<'_>,
        default: &str,
        rediff: bool,
        report: &mut RefreshReport,
    ) -> Result<BTreeSet<String>, Error> {
        let mut present = BTreeSet::new();
        let base_branch = BranchName::new(default)?;
        let found = match base_ref.tree {
            Some(_) => layer_branches(&*self.store, &self.repo, &base_branch, self.config.include_remote)?,
            None => Vec::new(),
        };
        for LayerBranch { branch, verdict } in found {
            self.repo.check_cancelled()?;
            let name = branch.to_string();
            let content = match verdict {
                LayerVerdict::Layer(content) => content,
                LayerVerdict::SameAsBase => {
                    present.insert(name.clone());
                    self.retire(app, &name, RetireReason::SameAsBase, report);
                    continue;
                }
                LayerVerdict::Merged => {
                    present.insert(name.clone());
                    self.retire(app, &name, RetireReason::Merged, report);
                    continue;
                }
                LayerVerdict::NoCode => continue,
            };
            present.insert(name.clone());
            if let Err(reason) = layer_name_problem(&name) {
                self.note_failure(&name, "name", &reason, report);
                continue;
            }
            let store = Arc::clone(&self.store);
            let read_branch = branch.clone();
            let read = Box::new(move || store.read(&ModelAt::Branch(&read_branch)));
            let seed = LayerSeed { siblings: &[], fetched_branch: Some(&name) };
            self.install_stored(app, Candidate { name: &name, content, seed, read }, rediff, report);
        }
        let known: BTreeSet<String> =
            self.layers.keys().chain(self.persisted.iter()).filter(|name| !present.contains(*name)).cloned().collect();
        for name in known.into_iter().filter(|name| name != WORKING_TREE_LAYER) {
            match self.awaits_its_model(&name) {
                Ok(true) => {
                    present.insert(name);
                }
                Ok(false) => {}
                Err(e) => {
                    present.insert(name.clone());
                    self.note_failure(&name, "judge", &e.to_string(), report);
                }
            }
        }
        Ok(present)
    }

    /// Whether the persisted layer `name` is a branch the project still has code for but the store
    /// holds no model of yet, as after switching stores: its record is kept until the model shows.
    fn awaits_its_model(&self, name: &str) -> Result<bool, Error> {
        let branch = BranchName::new(name)?;
        if self.store.content_at(&ModelAt::Branch(&branch))?.is_some() {
            return Ok(false);
        }
        let mut code = self.repo.local_branch_commit(name)?;
        if code.is_none() && self.config.include_remote {
            code = self.repo.branch_commit(&format!("{REMOTE_LAYER_NAME_PREFIX}origin/{name}"))?;
        }
        Ok(code.is_some())
    }

    /// The content id of the default branch's model: read at the branch's commit when the store
    /// keeps models with the code, otherwise the store's own model of the branch.
    fn content_of(&self, branch: &str, commit: &str) -> Result<Option<ContentId>, Error> {
        if self.store.tracks_checkout() {
            return self.store.content_at(&ModelAt::ProjectRev(commit));
        }
        self.store.content_at(&ModelAt::Branch(&BranchName::new(branch)?))
    }

    /// Like `content_of`, with the files.
    fn read_model(&self, branch: &str, commit: &str) -> Result<Option<StoredModel>, Error> {
        if self.store.tracks_checkout() {
            return self.store.read(&ModelAt::ProjectRev(commit));
        }
        self.store.read(&ModelAt::Branch(&BranchName::new(branch)?))
    }

    /// Finds the default branch and reads it. The start is the override or the repository's own
    /// hints, never what the previous refresh chose, so the answer depends only on the
    /// repository; from there each branch's manifest may name the next, until one names itself
    /// or nothing. An override is final.
    fn resolve_base(&self) -> Result<BaseRead, Error> {
        let override_ = self.config.default_branch.as_deref();
        let mut default = self.repo.default_branch(None, override_)?;
        let mut visited = vec![default.clone()];
        loop {
            let base = self.read_base(&default)?;
            let wanted = match (override_, base.manifest.as_ref().and_then(manifest_default_branch)) {
                (None, Some(wanted)) if wanted != default => wanted.to_owned(),
                _ => return Ok(base),
            };
            if visited.contains(&wanted) {
                visited.push(wanted);
                return Err(Error::DefaultBranchCycle(visited.join(" -> ")));
            }
            default = self.repo.default_branch(Some(&wanted), None)?;
            visited.push(wanted);
        }
    }

    fn read_base(&self, default: &str) -> Result<BaseRead, Error> {
        let commit =
            self.repo.local_branch_commit(default)?.ok_or_else(|| Error::BranchNotFound(default.to_owned()))?;
        let tree = self.content_of(default, &commit)?;
        let known = self.base.as_ref().filter(|known| known.tree == tree && known.default_branch == default);
        let mut base = BaseRead {
            default_branch: default.to_owned(),
            commit,
            tree: tree.clone(),
            manifest: known.and_then(|known| known.manifest.clone()),
            describes: known.map(|known| known.describes.clone()).unwrap_or_default(),
            new_base: None,
            warnings: Vec::new(),
        };
        if known.is_some() {
            return Ok(base);
        }
        let stored = match tree {
            Some(_) => self.read_model(default, &base.commit).map_err(|e| Error::BaseSource(Box::new(e)))?,
            None => None,
        };
        let Some(stored) = stored else {
            base.new_base = Some(Cel { manifest: None, guide: None, model: Model::new(), rules: BTreeMap::new() });
            base.warnings.push("no .cel/ on this branch: the base is empty".to_owned());
            return Ok(base);
        };
        base.tree = Some(stored.content.clone());
        let loaded = load_cel(&stored.files).map_err(|e| Error::BaseSource(Box::new(e)))?;
        if let Some(manifest) = &loaded.manifest {
            check_store_place(&*self.store, manifest)?;
        }
        base.manifest = loaded.manifest.clone();
        base.describes = stored.meta.map(|meta| meta.describes).unwrap_or_default();
        base.new_base = Some(Cel { manifest: loaded.manifest, guide: None, model: loaded.model, rules: loaded.rules });
        base.warnings = loaded.warnings;
        Ok(base)
    }

    fn judge(&self, commit: &str, base: &BaseRef<'_>, tracked: bool) -> Result<Verdict, Error> {
        let (base_commit, base_tree) = (base.commit, base.tree);
        if tracked && self.repo.is_ancestor(commit, base_commit)? {
            return Ok(Verdict::NotALayer(RetireReason::Merged));
        }
        let Some(tree) = self.store.content_at(&ModelAt::ProjectRev(commit))? else {
            return Ok(Verdict::NotALayer(RetireReason::NoCel));
        };
        if Some(&tree) == base_tree {
            return Ok(Verdict::NotALayer(RetireReason::SameAsBase));
        }
        if !tracked && self.repo.is_ancestor(commit, base_commit)? {
            return Ok(Verdict::NotALayer(RetireReason::Merged));
        }
        Ok(Verdict::Layer(tree))
    }

    fn refresh_branch<AC: Clock + Clone, E: Entropy>(
        &mut self,
        app: &App<AC, E>,
        layer: &LayerName<'_>,
        base: &BaseRef<'_>,
        rediff: bool,
        report: &mut RefreshReport,
    ) {
        let (name, commit) = (layer.name.as_str(), layer.commit);
        if let Err(reason) = layer_name_problem(name) {
            self.note_failure(name, "name", &reason, report);
            return;
        }
        let tracked = self.layers.contains_key(name);
        let tree = match self.judge(commit, base, tracked) {
            Ok(Verdict::Layer(tree)) => tree,
            Ok(Verdict::NotALayer(reason)) => {
                self.retire(app, name, reason, report);
                return;
            }
            Err(e) => {
                self.note_failure(name, commit, &e.to_string(), report);
                return;
            }
        };
        let siblings = seed_siblings(layer);
        let seed = LayerSeed { siblings: &siblings, fetched_branch: Some(layer.plain) };
        let store = Arc::clone(&self.store);
        let read = Box::new(move || store.read(&ModelAt::ProjectRev(commit)));
        self.install_stored(app, Candidate { name, content: tree, seed, read }, rediff, report);
    }

    /// Puts the candidate layer in the app when it is new, changed or stale (or `rediff`: the base
    /// moved), reading its model only when its content is new. A model that cannot be read or
    /// loaded is a deterministic failure, reported once until the branch moves.
    fn install_stored<AC: Clock + Clone, E: Entropy>(
        &mut self,
        app: &App<AC, E>,
        candidate: Candidate<'_>,
        rediff: bool,
        report: &mut RefreshReport,
    ) {
        let Candidate { name, mut content, seed, read } = candidate;
        let current = self.layers.get(name).filter(|t| t.tree.as_ref() == Some(&content));
        let needs_install = current.is_none() || rediff || current.is_some_and(|t| t.stale);
        if !needs_install || self.failed.get(name).is_some_and(|fingerprint| fingerprint == content.as_str()) {
            return;
        }
        let reused = current.map(|t| t.model.clone());
        let changed = reused.is_none();
        let model = match reused {
            Some(model) => model,
            None => {
                let loaded = read().and_then(|stored| {
                    let stored = stored.ok_or_else(|| Error::NoStoredModel { branch: name.to_owned() })?;
                    Ok((stored.content, load_cel(&stored.files)?))
                });
                match loaded {
                    Ok((read_content, loaded)) => {
                        report.warnings.extend(loaded.warnings.iter().map(|w| format!("{name}: {w}")));
                        content = read_content;
                        loaded.model
                    }
                    Err(e) => {
                        self.note_failure(name, content.as_str(), &e.to_string(), report);
                        return;
                    }
                }
            }
        };
        self.install(app, name, Installable { seed, tree: Some(content), model }, changed, report);
    }

    /// Lists the worktrees and brings `self.worktrees` in step: one entry per linked worktree with
    /// a branch checked out, keyed by the branch. A worktree that went (or moved) loses its state,
    /// so one recreated later starts afresh. Fails when git cannot list them.
    fn sync_worktrees(&mut self, report: &mut RefreshReport) -> Result<(), Error> {
        let listing = self.repo.worktrees()?;
        let own = canonical(self.repo.toplevel());
        let mut found: BTreeMap<String, PathBuf> = BTreeMap::new();
        for worktree in &listing.worktrees {
            let Some(branch) = worktree.branch() else {
                continue;
            };
            if canonical(&worktree.path) == own {
                continue;
            }
            // git refuses a branch in two worktrees unless forced; the first one listed wins.
            found.entry(branch.to_owned()).or_insert_with(|| worktree.path.clone());
        }
        self.worktrees.retain(|branch, state| found.get(branch) == Some(&state.path));
        for (branch, path) in found {
            self.worktrees.entry(branch).or_insert_with(|| WorktreeState::new(path));
        }
        let unreadable: BTreeSet<String> = listing.unreadable.into_iter().collect();
        for record in unreadable.difference(&self.unreadable_worktrees_seen) {
            report.warnings.push(format!("worktree {record:?} is not valid UTF-8 and is left out"));
        }
        self.unreadable_worktrees_seen = unreadable;
        Ok(())
    }

    /// Like `refresh_branch`, for a local branch checked out in a linked worktree: the layer is
    /// the worktree's `.cel/`, read only when `WorktreeInputs` moved (or the base changed, or
    /// the last install failed).
    fn refresh_worktree<AC: Clock + Clone, E: Entropy>(
        &mut self,
        app: &App<AC, E>,
        layer: &LayerName<'_>,
        path: &Path,
        base: &BaseRef<'_>,
        rediff: bool,
        report: &mut RefreshReport,
    ) {
        let (name, commit) = (layer.name.as_str(), layer.commit);
        if let Err(reason) = layer_name_problem(name) {
            self.note_failure(name, "name", &reason, report);
            return;
        }
        let stamp = cel_stamp(path);
        let branch_tree = match self.store.content_at(&ModelAt::ProjectRev(commit)) {
            Ok(tree) => tree,
            Err(e) => {
                self.note_failure(name, commit, &e.to_string(), report);
                return;
            }
        };
        let inputs = WorktreeInputs { stamp, branch_tree, base_commit: base.commit.to_owned() };
        let stale = self.layers.get(name).is_some_and(|tracked| tracked.stale);
        if let Some(state) = self.worktrees.get_mut(name) {
            state.seen = stamp;
            if !rediff && !stale && state.judged.as_ref() == Some(&inputs) {
                return;
            }
        }
        let fingerprint = format!("{inputs:?}");
        let read = self.read_worktree(path);
        let (files, loaded) = match read {
            Ok(Some(WorktreeRead { files, loaded })) => (files, loaded),
            Ok(None) => {
                self.retire(app, name, RetireReason::NoWorktreeCel, report);
                self.judged_if_retired(name, inputs, false);
                return;
            }
            Err(e) => {
                let reason = invalid_reason(&e, path, name);
                self.note_failure(name, &fingerprint, &format!("model invalid: {reason}"), report);
                self.keep_after_invalid(app, layer, base, rediff || stale, report);
                if let Some(state) = self.worktrees.get_mut(name) {
                    state.invalid = Some(reason);
                    state.judged = Some(inputs);
                }
                return;
            }
        };
        // The committed side only decides the `uncommitted` mark, never what the layer shows, so a
        // tree that cannot be read is reported and counts as different.
        let uncommitted = match &inputs.branch_tree {
            Some(_) => match self.store.read(&ModelAt::ProjectRev(commit)) {
                Ok(Some(committed)) => *committed.files != files,
                Ok(None) => true,
                Err(e) => {
                    report.warnings.push(format!("{name}: cannot compare with the branch tip: {e}"));
                    true
                }
            },
            None => true,
        };
        if loaded.model == app.base() {
            self.retire(app, name, RetireReason::SameAsBase, report);
            self.judged_if_retired(name, inputs, uncommitted);
            return;
        }
        if !uncommitted {
            match self.repo.is_ancestor(commit, base.commit) {
                Ok(true) => {
                    self.retire(app, name, RetireReason::Merged, report);
                    self.judged_if_retired(name, inputs, uncommitted);
                    return;
                }
                Ok(false) => {}
                Err(e) => {
                    self.note_failure(name, &fingerprint, &e.to_string(), report);
                    return;
                }
            }
        }
        let changed = self.layers.get(name).is_none_or(|tracked| tracked.model != loaded.model);
        if changed {
            report.warnings.extend(loaded.warnings.iter().map(|w| format!("{name}: {w}")));
        }
        let siblings = seed_siblings(layer);
        let seed = LayerSeed { siblings: &siblings, fetched_branch: Some(layer.plain) };
        let model = loaded.model;
        self.install(app, name, Installable { seed, tree: None, model: model.clone() }, changed, report);
        let installed = self.layers.get(name).is_some_and(|tracked| tracked.tree.is_none() && tracked.model == model);
        if installed {
            // Layers found by the first refresh are where things stand, not activity.
            let pulse = changed && self.last_report.is_some();
            let now = self.clock.now_millis();
            if let Some(state) = self.worktrees.get_mut(name).filter(|_| pulse) {
                state.changed_at_ms = Some(now);
            }
        }
        // A draft holding the name is deterministic (`failed`), a store hiccup is not and is
        // retried by leaving the inputs unjudged.
        if installed || self.failed.contains_key(name) {
            self.judged(name, inputs, uncommitted);
        }
    }

    /// Records that the worktree of `name` was judged from `inputs` and the mark that came out, so
    /// the same inputs are not read again.
    fn judged(&mut self, name: &str, inputs: WorktreeInputs, uncommitted: bool) {
        if let Some(state) = self.worktrees.get_mut(name) {
            state.judged = Some(inputs);
            state.uncommitted = uncommitted;
            state.invalid = None;
        }
    }

    /// `judged`, once the retirement just asked for happened; when the store refused it the
    /// inputs stay unjudged, so the next refresh tries again.
    fn judged_if_retired(&mut self, name: &str, inputs: WorktreeInputs, uncommitted: bool) {
        if !self.layers.contains_key(name) {
            self.judged(name, inputs, uncommitted);
        }
    }

    /// The worktree of `layer` holds a model that does not load. A layer read from the worktree
    /// keeps its model, re-diffed when the base changed (`rediff`); otherwise the branch is judged
    /// from git, as it would be without the worktree, until the worktree loads.
    fn keep_after_invalid<AC: Clock + Clone, E: Entropy>(
        &mut self,
        app: &App<AC, E>,
        layer: &LayerName<'_>,
        base: &BaseRef<'_>,
        rediff: bool,
        report: &mut RefreshReport,
    ) {
        let name = layer.name.as_str();
        let from_worktree = self.layers.get(name).filter(|tracked| tracked.tree.is_none());
        let Some(tracked) = from_worktree else {
            self.refresh_branch(app, layer, base, rediff, report);
            return;
        };
        if !rediff {
            return;
        }
        let model = tracked.model.clone();
        let siblings = seed_siblings(layer);
        let seed = LayerSeed { siblings: &siblings, fetched_branch: Some(layer.plain) };
        self.install(app, name, Installable { seed, tree: None, model }, false, report);
    }

    /// Reads and parses the `.cel/` of the worktree at `path`; `None` when there is none. A
    /// failure or a missing directory is tried once more after `WorktreeWatch::torn_read_retry`,
    /// since a reader that races a writer can see some files new and some old, one cut short, or
    /// the directory between its removal and its rewrite. The wait is a real sleep on the
    /// refreshing thread: it only delays, it decides nothing, so it does not go through the clock.
    fn read_worktree(&mut self, path: &Path) -> Result<Option<WorktreeRead>, Error> {
        let attempt = || match self.repo.cel_dir_of(path) {
            Ok(Some(files)) => load_cel(&files).map(|loaded| Some(WorktreeRead { files, loaded })),
            Ok(None) => Ok(None),
            Err(e) => Err(e),
        };
        self.worktree_reads += 1;
        if let Ok(Some(found)) = attempt() {
            return Ok(Some(found));
        }
        std::thread::sleep(self.config.worktree_watch.torn_read_retry);
        self.worktree_reads += 1;
        attempt()
    }

    fn refresh_working_tree<AC: Clock + Clone, E: Entropy>(
        &mut self,
        app: &App<AC, E>,
        rediff: bool,
        report: &mut RefreshReport,
    ) {
        let name = WORKING_TREE_LAYER;
        let loaded = match self.repo.working_tree_cel() {
            Ok(Some(files)) => load_cel(&files),
            Ok(None) => {
                self.retire(app, name, RetireReason::NoCel, report);
                return;
            }
            Err(e) => Err(e),
        };
        let loaded = match loaded {
            Ok(loaded) => loaded,
            Err(e) => {
                let reason = e.to_string();
                self.note_failure(name, &reason, &reason, report);
                return;
            }
        };
        if loaded.model == app.base() {
            self.retire(app, name, RetireReason::SameAsBase, report);
            return;
        }
        let current = self.layers.get(name).filter(|t| t.model == loaded.model);
        let unchanged = current.is_some();
        if unchanged && !rediff && !current.is_some_and(|t| t.stale) {
            return;
        }
        if !unchanged {
            report.warnings.extend(loaded.warnings.iter().map(|w| format!("{name}: {w}")));
        }
        self.install(
            app,
            name,
            Installable { seed: LayerSeed::default(), tree: None, model: loaded.model },
            !unchanged,
            report,
        );
    }

    /// Creates or replaces the app layer `name` with `model` and records it as tracked. `changed`
    /// says the source (not just the base) moved, which is what makes a replacement an `updated`.
    ///
    /// A failure here is not fingerprinted: the input was fine, so a store hiccup must not hide
    /// the layer until the branch moves. A new layer is simply tried again; an existing one is
    /// marked stale and, when the failure came from a base change, reported as such.
    fn install<AC: Clock + Clone, E: Entropy>(
        &mut self,
        app: &App<AC, E>,
        name: &str,
        installable: Installable<'_>,
        changed: bool,
        report: &mut RefreshReport,
    ) {
        let Installable { seed, tree, model } = installable;
        let replacing = self.layers.contains_key(name);
        let outcome = if replacing {
            let before = app.layer(name).map(|l| l.version).ok();
            app.replace_layer_model(name, &model).map(|info| (false, before != Some(info.version)))
        } else {
            app.load_read_only_layer(name, &model, &seed).map(|_| (true, true))
        };
        match outcome {
            Ok((added, diff_changed)) => {
                if added {
                    report.added.push(name.to_owned());
                } else if changed || diff_changed {
                    report.updated.push(name.to_owned());
                }
                self.failed.remove(name);
                self.layers.insert(name.to_owned(), Tracked { tree, model, stale: false });
            }
            Err(e) if replacing => {
                if let Some(tracked) = self.layers.get_mut(name) {
                    tracked.stale = true;
                }
                report.stale.push((name.to_owned(), e.to_string()));
            }
            // A draft keeps its name; the branch is not a layer until one of them is renamed.
            Err(Error::LayerExists(_)) => {
                let fingerprint = tree.as_ref().map_or(name, ContentId::as_str);
                self.note_failure(name, fingerprint, "a draft already uses this branch's name", report);
            }
            Err(e) => report.skipped.push((name.to_owned(), e.to_string())),
        }
    }

    /// Removes the layer if the watcher put it there, or if the store still holds a branch record
    /// of it from an earlier run; a branch that never was a layer is not news, and a draft that
    /// happens to share the name is not the watcher's to remove.
    fn retire<AC: Clock + Clone, E: Entropy>(
        &mut self,
        app: &App<AC, E>,
        name: &str,
        reason: RetireReason,
        report: &mut RefreshReport,
    ) {
        self.failed.remove(name);
        let tracked = self.layers.contains_key(name);
        if !tracked && !self.persisted.contains(name) {
            return;
        }
        match app.remove_branch_layer(name) {
            Ok(()) => {}
            Err(Error::UnknownLayer(_)) if tracked => {}
            Err(Error::UnknownLayer(_)) => return,
            // A draft took the name after the branch layer went; it is not the watcher's to remove.
            Err(Error::LayerExists(_)) => {
                self.layers.remove(name);
                self.persisted.remove(name);
                return;
            }
            Err(e) => {
                report.skipped.push((name.to_owned(), format!("could not retire: {e}")));
                return;
            }
        }
        self.layers.remove(name);
        self.persisted.remove(name);
        report.retired.push((name.to_owned(), reason));
    }

    /// Records a deterministic failure and reports it unless the same `fingerprint` already
    /// failed.
    fn note_failure(&mut self, name: &str, fingerprint: &str, reason: &str, report: &mut RefreshReport) {
        if self.failed.get(name).is_some_and(|known| known == fingerprint) {
            return;
        }
        self.failed.insert(name.to_owned(), fingerprint.to_owned());
        report.skipped.push((name.to_owned(), reason.to_owned()));
    }

    /// Fetches `origin` when the interval has passed or `look_now` asked, and notes the outcome in
    /// `report`. A failure is a warning, repeated only when its message changes. Returns whether a
    /// fetch was due.
    fn fetch_if_due(&mut self, now: u64, report: &mut RefreshReport) -> bool {
        let passed = self
            .config
            .fetch_interval
            .is_some_and(|interval| self.last_fetch_ms.is_none_or(|last| now.saturating_sub(last) >= millis(interval)));
        if !std::mem::take(&mut self.asked) && !passed {
            return false;
        }
        self.last_fetch_ms = Some(now);
        // A project with no `origin` has no code to fetch, but its store's own remote is still due.
        let (url, fetched) = match self.repo.origin_url() {
            Ok(None) => {
                self.origin = None;
                return true;
            }
            Ok(Some(url)) => (url, self.repo.fetch(true)),
            Err(e) => (String::new(), Err(e)),
        };
        let problem = fetched.err().map(|e| problem(&e));
        match &problem {
            None => {
                report.fetched = true;
                self.follow_origin(report);
            }
            Some(reason) => {
                if self.origin.as_ref().and_then(|origin| origin.problem.as_ref()) != Some(reason) {
                    report.warnings.push(format!("fetch failed: {reason}"));
                }
            }
        }
        self.origin = Some(OriginFetch { url, problem });
        true
    }

    /// Fast-forwards the checkout to what was just fetched, when `RepoConfig::follow_origin` says so.
    /// A checkout that cannot follow keeps its place and is a warning, repeated only when its
    /// message changes.
    fn follow_origin(&mut self, report: &mut RefreshReport) {
        if !self.config.follow_origin {
            return;
        }
        let problem = self.repo.fast_forward_to_origin().err().map(|e| redact(&e.to_string()));
        if let Some(reason) = &problem
            && self.follow_failure.as_ref() != Some(reason)
        {
            report.warnings.push(format!("cannot follow origin: {reason}"));
        }
        self.follow_failure = problem;
    }

    /// Brings the store level with its remote. Without `RepoConfig::auto_sync` that is only what
    /// needs no model merge: it never merges a model, never writes conflicts, never pushes, and
    /// whatever it cannot do (a diverged branch) is left for `cel pull` and shows in `sync_status`.
    fn sync_store(&mut self, report: &mut RefreshReport) {
        let Some(sync) = &self.sync else {
            return;
        };
        if self.store.remote().is_none() {
            return;
        }
        self.standing_key = None;
        let syncer = syncer(&*self.store, &self.repo, sync);
        let (what, round) = if self.config.auto_sync.is_some() {
            ("sync", syncer.sync_all())
        } else {
            ("pull", syncer.fast_forward_all().map(|pulled| SyncRound { pulled, ..SyncRound::default() }))
        };
        let (failures, held) = match round {
            Ok(round) => self.note_round(round, report),
            Err(e) => (vec![redact(&e.to_string())], Vec::new()),
        };
        self.schedule_retry(!failures.is_empty());
        self.held_back = !held.is_empty();
        let failed = (!failures.is_empty()).then(|| format!("{what} failed: {}", failures.join("; ")));
        let problems: Vec<String> = failed.into_iter().chain(held).collect();
        self.pull_problem = (!problems.is_empty()).then(|| problems.join("; "));
        if let Some(problem) = &self.pull_problem
            && self.pull_warned.as_ref() != Some(problem)
        {
            report.warnings.push(problem.clone());
        }
        self.pull_warned.clone_from(&self.pull_problem);
    }

    /// Puts what `round` did in `report`. Returns what failed, and what waits for a person.
    fn note_round(&mut self, round: SyncRound, report: &mut RefreshReport) -> (Vec<String>, Vec<String>) {
        let done = round.pulled;
        report.fast_forwarded.extend(done.adopted.iter().map(ToString::to_string));
        report.merged.extend(round.merged.iter().map(ToString::to_string));
        report.pushed.extend(round.pushed.iter().map(ToString::to_string));
        report.pushed.extend(round.records_pushed.iter().map(|record| record_label(record)));
        report.records_arrived.extend(done.arrived_layers().into_iter().map(str::to_owned));
        report.plans_arrived.extend(done.records.arrived_plans().map(str::to_owned));
        report.releases_arrived.extend(done.records.arrived_releases().map(str::to_owned));
        report.warnings.extend(done.records.notes.iter().map(ToString::to_string));
        report.warnings.extend(round.warnings.iter().map(|warning| redact(warning)));
        for (record, reason) in &done.records.diverged {
            if !self.diverged_warned.contains(&(record.clone(), reason.clone())) {
                report.warnings.push(format!("{} is left as each side has it: {reason}", record_label(record)));
            }
        }
        self.diverged_warned = done.records.diverged;
        let mut failures: Vec<String> =
            done.failed.iter().map(|(branch, e)| format!("{branch}: {}", redact(&e.to_string()))).collect();
        failures.extend(done.branches_unfetched.iter().map(|(branch, why)| format!("fetch {branch}: {}", redact(why))));
        failures.extend(done.records_unfetched.iter().map(|(record, why)| format!("fetch {record}: {}", redact(why))));
        failures.extend(done.records_failed.iter().map(|e| format!("layer records: {}", redact(e))));
        let held = round
            .conflicted
            .iter()
            .map(|(branch, count)| format!("{branch} is not sent until its {count} conflict(s) are resolved"));
        (failures, held.collect())
    }

    /// Notes when to sync again after one that `failed`; a success goes back to the usual intervals.
    fn schedule_retry(&mut self, failed: bool) {
        let (Some(auto), Some(cap), Some(sync)) = (&self.config.auto_sync, self.config.fetch_interval, &self.sync)
        else {
            return;
        };
        if !failed {
            self.sync_failures = 0;
            self.sync_retry_ms = None;
            return;
        }
        let backoff = sync.settings.services.backoff(auto.push_check_interval, cap, self.sync_failures);
        // Only the jitter can fail, and then the longest wait is as good.
        let wait = backoff.unwrap_or(cap);
        self.sync_failures = self.sync_failures.saturating_add(1);
        // A try can outlast the wait, which therefore counts from its end.
        self.sync_retry_ms = Some(self.clock.now_millis().saturating_add(millis(wait)));
    }

    /// Whether to sync now: with every due fetch, and with `RepoConfig::auto_sync` also when changes
    /// wait to be sent. After a failure only the scheduled retry counts.
    fn sync_due(&mut self, now: u64, fetch_was_due: bool) -> bool {
        match self.sync_retry_ms {
            Some(at) => now >= at,
            None => fetch_was_due || self.settled() || self.push_due(now),
        }
    }

    /// Whether a conflict was settled since this was last asked, with `RepoConfig::auto_sync` on.
    fn settled(&self) -> bool {
        let settled = |sync: &Arc<SyncContext>| sync.settled.swap(false, Ordering::SeqCst);
        self.config.auto_sync.is_some() && self.sync.as_ref().is_some_and(settled)
    }

    /// Whether `AutoSync::push_check_interval` has passed and changes made here wait to be sent.
    fn push_due(&mut self, now: u64) -> bool {
        let Some(auto) = &self.config.auto_sync else {
            return false;
        };
        let interval = millis(auto.push_check_interval);
        if self.last_push_check_ms.is_some_and(|last| now.saturating_sub(last) < interval) {
            return false;
        }
        self.last_push_check_ms = Some(now);
        self.has_unsent()
    }

    fn has_unsent(&self) -> bool {
        let Some(sync) = &self.sync else {
            return false;
        };
        // A store that cannot be read is synced, which reports why.
        self.store.remote().is_some() && syncer(&*self.store, &self.repo, sync).has_unsent().unwrap_or(true)
    }

    /// How long a caller that is about to stop should give `push_unsent`; `None` when
    /// `RepoConfig::auto_sync` is off.
    pub fn final_push_timeout(&self) -> Option<Duration> {
        self.config.auto_sync.as_ref().map(|auto| auto.final_push_timeout)
    }

    /// Sends what waits to be sent, for a caller that is about to stop. `None` when there is nothing
    /// to send or `RepoConfig::auto_sync` is off. A failure is a warning in the report.
    pub fn push_unsent(&mut self) -> Option<RefreshReport> {
        if self.config.auto_sync.is_none() || !self.has_unsent() {
            return None;
        }
        let mut report = RefreshReport::default();
        // A problem already reported is said again: it is why these changes stay behind.
        self.pull_warned = None;
        self.sync_store(&mut report);
        Some(report)
    }

    /// How the store's model of the watched branch (the default branch unless the settings name
    /// another) stands. Never fails: a standing that cannot be worked out says so in `problem`.
    /// A store with no remote that records no metadata has no standing to work out. For the others
    /// the standing is recomputed only when the branch's local model, its sync bookkeeping or the
    /// code head moved, or a fetch tick ran (which can move the remote): reading models on every
    /// poll would cost a full read each time.
    fn stand(&mut self, default: &str, report: &mut RefreshReport) -> StoreStanding {
        let Some(sync) = &self.sync else {
            return StoreStanding::default();
        };
        if self.store.remote().is_none() && !self.store.keeps_meta() {
            return StoreStanding::default();
        }
        let named = sync.settings.branch.as_ref().map_or_else(|| BranchName::new(default), |b| Ok(b.clone()));
        let found = named.and_then(|branch| {
            let head = self.repo.local_branch_commit(branch.as_str())?;
            let key = StandingKey {
                local: self.store.content_at(&ModelAt::Working { branch: &branch })?,
                bookkeeping: match self.store.remote() {
                    Some(remote) => Some(remote.working_state(&branch)?),
                    None => None,
                },
                head: head.clone(),
            };
            if self.standing_key.as_ref() == Some(&key) {
                return Ok(None);
            }
            let found = match self.store.remote() {
                Some(_) => {
                    let syncer = syncer(&*self.store, &self.repo, sync);
                    let (state, fresh) = syncer.standing(&branch, head.as_deref())?;
                    (Some(state), fresh)
                }
                None => (None, self.local_freshness(sync, &branch, head.as_deref())?),
            };
            Ok(Some((key, found)))
        });
        let mut standing = StoreStanding { problem: self.pull_problem.clone(), ..self.standing.clone() };
        match found {
            Ok(None) => {}
            Ok(Some((key, (state, fresh)))) => {
                self.standing_key = Some(key);
                standing.sync = state;
                standing.freshness = fresh;
                standing.problem = self.pull_problem.clone();
            }
            Err(e) => {
                self.standing_key = None;
                let problem = format!("standing unknown: {}", redact(&e.to_string()));
                if self.standing.problem.as_ref() != Some(&problem) {
                    report.warnings.push(problem.clone());
                }
                standing =
                    StoreStanding { problem: self.pull_problem.clone().or(Some(problem)), ..StoreStanding::default() };
            }
        }
        let open = |key: &StandingKey| key.bookkeeping.as_ref().is_some_and(|state| !state.conflicts.is_empty());
        standing.conflicts = self.held_back || self.standing_key.as_ref().is_some_and(open);
        standing
    }

    /// How a store without a remote relates its model to the code it describes.
    fn local_freshness(
        &self,
        sync: &SyncContext,
        branch: &BranchName,
        head: Option<&str>,
    ) -> Result<Option<Freshness>, Error> {
        let model = self.store.read(&ModelAt::Working { branch })?;
        model_freshness(&self.repo, model.as_ref(), head, &sync.settings.config)
    }

    /// Whether a remote-tracking branch at `commit` adds nothing over the local branch of the same
    /// name at `local_commit`: it is the same commit, or an ancestor of it (the local branch has
    /// everything the remote one has).
    fn adds_nothing_over(&self, commit: &str, local_commit: Option<&str>) -> Result<bool, Error> {
        match local_commit {
            None => Ok(false),
            Some(local) if local == commit => Ok(true),
            Some(local) => self.repo.is_ancestor(commit, local),
        }
    }

    /// Retires persisted branch layers whose branch exists but is left out by the configuration:
    /// the remote-tracking branches, when `include_remote` is off. Whatever else is persisted and
    /// not present has no branch at all and is pruned afterwards.
    fn retire_excluded<AC: Clock + Clone, E: Entropy>(
        &mut self,
        app: &App<AC, E>,
        present: &BTreeSet<String>,
        report: &mut RefreshReport,
    ) {
        let unaccounted = |name: &&String| !present.contains(*name) && name.as_str() != WORKING_TREE_LAYER;
        if self.config.include_remote || !self.persisted.iter().any(|name| unaccounted(&name)) {
            return;
        }
        let listing = match self.repo.branches(true) {
            Ok(listing) => listing,
            Err(e) => {
                report.skipped.push(("refs/remotes".to_owned(), format!("could not list remote branches: {e}")));
                return;
            }
        };
        let remote_layers: BTreeSet<String> = listing
            .branches
            .iter()
            .filter(|branch| branch.is_remote)
            .flat_map(|branch| [branch.name.clone(), format!("{REMOTE_LAYER_NAME_PREFIX}{}", branch.name)])
            .collect();
        let excluded: Vec<String> =
            self.persisted.iter().filter(|name| unaccounted(name) && remote_layers.contains(*name)).cloned().collect();
        for name in excluded {
            self.retire(app, &name, RetireReason::Disabled, report);
        }
    }

    /// Asks the store to delete the persisted branch records outside `keep`: their branch no
    /// longer exists, so nothing can bring them back. Drafts and records that changed since they
    /// were listed are left alone.
    fn prune_orphans<AC: Clock + Clone, E: Entropy>(
        &mut self,
        app: &App<AC, E>,
        keep: &BTreeSet<String>,
        report: &mut RefreshReport,
    ) {
        match app.prune_orphans(keep) {
            Ok(pruned) => {
                for name in &pruned.removed {
                    self.persisted.remove(name);
                }
                report.pruned.extend(pruned.removed);
                report
                    .skipped
                    .extend(pruned.failed.into_iter().map(|(name, e)| (name, format!("could not prune: {e}"))));
            }
            Err(e) => report.skipped.push(("refs/cel".to_owned(), format!("could not prune: {e}"))),
        }
    }

    /// Warns once about each stored layer record that cannot be read (until its problem changes),
    /// so the operator learns of a layer the app refuses to touch, and about each removed layer
    /// that a teammate's newer work brought back.
    fn warn_unreadable<AC: Clock + Clone, E: Entropy>(&mut self, app: &App<AC, E>, report: &mut RefreshReport) {
        let found = match app.unreadable_layers() {
            Ok(found) => found,
            Err(e) => {
                report.skipped.push(("refs/cel".to_owned(), format!("could not list layer records: {e}")));
                return;
            }
        };
        let now: BTreeSet<(String, String)> = found.into_iter().collect();
        for (name, reason) in now.difference(&self.unreadable_seen) {
            report.warnings.push(format!("layer record {name} is unreadable and left alone: {reason}"));
        }
        self.unreadable_seen = now;

        let resurfaced: BTreeSet<String> = match app.resurfaced_layers() {
            Ok(names) => names.into_iter().collect(),
            Err(e) => {
                report.skipped.push(("refs/cel".to_owned(), format!("could not list layer records: {e}")));
                return;
            }
        };
        for name in resurfaced.difference(&self.resurfaced_seen) {
            report.warnings.push(format!(
                "layer {name} was removed here, but a teammate pushed newer work on it: showing their version"
            ));
        }
        self.resurfaced_seen = resurfaced;
    }
}

/// The layer name of `branch` among the local branches `locals` (name to commit): its own name,
/// except that a remote-tracking branch whose name a local branch already holds becomes
/// `remotes/<name>`. A remote-tracking branch `origin/x` carries the commit of local `x`, so the
/// caller can tell whether it adds anything.
fn layer_name_of<'a>(branch: &'a Branch, locals: &BTreeMap<&str, &'a str>) -> LayerName<'a> {
    if !branch.is_remote {
        return LayerName {
            name: branch.name.clone(),
            plain: &branch.name,
            commit: &branch.commit,
            local_commit: None,
        };
    }
    let name = if locals.contains_key(branch.name.as_str()) {
        format!("{REMOTE_LAYER_NAME_PREFIX}{}", branch.name)
    } else {
        branch.name.clone()
    };
    let plain = branch.name.split_once('/').map_or(branch.name.as_str(), |(_, plain)| plain);
    LayerName { name, plain, commit: &branch.commit, local_commit: locals.get(plain).copied() }
}

/// Layer records a local branch's layer may continue from: the remote-tracking layer of its
/// name, which the same refresh retires. A remote layer starts from the teammate's record instead.
fn seed_siblings(layer: &LayerName<'_>) -> Vec<String> {
    if layer.name == layer.plain {
        let name = &layer.name;
        vec![format!("origin/{name}"), format!("{REMOTE_LAYER_NAME_PREFIX}origin/{name}")]
    } else {
        Vec::new()
    }
}

/// `path` with symlinks resolved, so two spellings of one directory compare equal; as given when
/// it cannot be resolved (a directory that is gone matches nothing anyway).
fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// The last two components of `path` (`wt/feat-x`), enough to tell worktrees apart without
/// showing where the user's home is.
fn last_two_components(path: &Path) -> String {
    let normal = path.components().filter(|c| matches!(c, Component::Normal(_)));
    let mut tail: Vec<String> = normal.rev().take(2).map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    tail.reverse();
    tail.join("/")
}

/// Why the worktree at `path` did not load, for its mark: `short_reason` of the error, with the
/// worktree's own path (which names the user's home) replaced by the layer name.
fn invalid_reason(error: &Error, path: &Path, name: &str) -> String {
    let text = error.to_string().replace(&path.display().to_string(), name);
    short_reason(&text)
}

/// The first line of `reason`, cut to `MAX_INVALID_REASON_CHARS` characters.
fn short_reason(reason: &str) -> String {
    let line = reason.lines().next().unwrap_or_default();
    match line.char_indices().nth(MAX_INVALID_REASON_CHARS) {
        Some((cut, _)) => format!("{}...", &line[..cut]),
        None => line.to_owned(),
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn manifest_default_branch(manifest: &Manifest) -> Option<&str> {
    manifest.project().default_branch.as_deref()
}

/// Why a branch name cannot be a layer name, if it cannot.
fn layer_name_problem(name: &str) -> Result<(), String> {
    if name == WORKING_TREE_LAYER {
        return Err(format!("{name:?} is reserved for the working-tree layer"));
    }
    validate_layer_name(name).map_err(|e| e.to_string())
}

/// `text` with the userinfo and the query string of every URL in it removed: a failure message
/// must not carry the credentials of the remote it is about, nor a token passed in its query.
pub(crate) fn redact(text: &str) -> String {
    text.split(' ').map(redact_word).collect::<Vec<_>>().join(" ")
}

fn redact_word(word: &str) -> String {
    let stripped = strip_userinfo(word);
    if !stripped.contains("://") {
        return stripped;
    }
    let Some(query) = stripped.find(['?', '#']) else {
        return stripped;
    };
    // Whatever closes the quoting of the URL in the message (`'...':`) stays.
    let closing = stripped.len() - stripped.trim_end_matches(['\'', '"', ':', ',', '.', ')']).len();
    format!("{}{}", &stripped[..query], &stripped[stripped.len() - closing..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_redact_removes_userinfo_and_queries_from_urls_in_messages() {
        let table = [
            (
                "userinfo",
                "unable to access 'https://user:tok@host/x.git': refused",
                "unable to access 'https://host/x.git': refused",
            ),
            ("query", "fatal: 'https://host/x.git?token=abc' failed", "fatal: 'https://host/x.git' failed"),
            ("both", "https://u:p@host/x?k=v#f", "https://host/x"),
            ("not a url", "what? no#thing", "what? no#thing"),
            ("scp form", "git@host:o/r.git", "git@host:o/r.git"),
        ];
        for (name, input, expected) in table {
            assert_eq!(redact(input), expected, "{name}");
        }
    }

    #[test]
    fn test_last_two_components_table() {
        for (path, place) in [("/home/u/wt/feat-x", "wt/feat-x"), ("/x", "x"), ("/", ""), ("rel/a/b", "a/b")] {
            assert_eq!(last_two_components(Path::new(path)), place, "{path}");
        }
    }

    #[test]
    fn test_invalid_reason_hides_the_worktree_path_and_keeps_one_short_line() {
        let error = Error::NotUtf8("/home/u/wt/x/.cel/nodes/a.json".to_owned());
        assert_eq!(
            invalid_reason(&error, Path::new("/home/u/wt/x"), "feat/x"),
            "feat/x/.cel/nodes/a.json: not valid UTF-8"
        );
        let long = format!("{}\nsecond line", "é".repeat(MAX_INVALID_REASON_CHARS + 5));
        let short = short_reason(&long);
        assert_eq!(short.chars().count(), MAX_INVALID_REASON_CHARS + 3);
        assert!(short.ends_with("...") && !short.contains('\n'));
    }
}
