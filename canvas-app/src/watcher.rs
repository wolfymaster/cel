use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError, RwLock};

use canvas_core::{Canvas, Clock, Entropy, Manifest, Model};
use canvas_extract::CancelFlag;
use canvas_rules::EngineRegistry;

use crate::app::App;
use crate::config::{RepoConfig, StoreConfig};
use crate::error::Error;
use crate::facts::GitFacts;
use crate::repo::{Branch, GitRepo, REMOTE_LAYER_NAME_PREFIX, load_canvas};
use crate::store::{
    BranchName, ContentId, Freshness, LayerBranch, LayerSeed, LayerVerdict, ModelAt, ModelStore, Services, StoredModel,
    SyncState, Syncer, WorkingState, freshness, layer_branches, strip_userinfo, validate_layer_name,
};

/// Name of the layer holding the uncommitted `.canvas/` of the working tree. `HEAD` passes
/// `validate_layer_name` but git refuses it as a branch name, so it cannot collide with a
/// branch layer; it also reads naturally as "what is checked out here".
pub const WORKING_TREE_LAYER: &str = "HEAD";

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
    /// The branch's `.canvas/` equals the default branch's (or the branch became the default).
    SameAsBase,
    /// The branch no longer has a `.canvas/`.
    NoCanvas,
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
    /// `.canvas/`, a bad name, a draft that already uses the branch's name) is reported once,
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
    /// Branch layer records left behind by deleted branches, removed from the store. Drafts are
    /// never pruned; fetched copies are left to `fetch --prune`.
    pub pruned: Vec<String>,
}

/// A layer the watcher put in the app and the model it was built from, kept so a new base can
/// re-diff it without reading git again.
struct Tracked {
    /// `None` for the working-tree layer, which has no stored content id and is compared by content.
    tree: Option<ContentId>,
    model: Model,
    /// The app still holds a diff against an older base, because the last replacement failed.
    stale: bool,
}

/// The base as of the last successful refresh.
struct BaseState {
    default_branch: String,
    /// `None` when the default branch has no `.canvas/`, which makes the base empty.
    tree: Option<ContentId>,
    manifest: Option<Manifest>,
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
    /// `Some` when the base differs from the one last installed.
    new_base: Option<Canvas>,
    warnings: Vec<String>,
}

/// Keeps an `App` in step with a git repository: the default branch is the base, every other
/// branch whose `.canvas/` differs from it and is not merged into it is a read-only layer named
/// after the branch. A remote-tracking branch is a layer too, unless a local branch of the same
/// name already holds its commit. Polling is the caller's job: ask `due`, then call `refresh` (which blocks on
/// git) from a blocking thread.
pub struct RepoWatcher<C: Clock> {
    repo: GitRepo,
    store: Arc<dyn ModelStore>,
    sync: Option<SyncContext>,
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
    /// Why the last fast-forward of the store failed; `None` once one succeeds.
    pull_problem: Option<String>,
    /// The problem last put in a report, so a repeating one is reported once.
    pull_warned: Option<String>,
    /// The message of the last fetch failure, so a repeating failure is reported once.
    fetch_failure: Option<String>,
    /// Names of the persisted branch layer records (the working-tree layer's among them) found at
    /// the start of this refresh, so a layer left over from an earlier run can be dropped when its
    /// branch stops being a layer. Drafts are never in here. Names leave the set as they are
    /// removed.
    persisted: BTreeSet<String>,
    /// Layer records the store could not read, as last warned about, so each is reported once.
    unreadable_seen: BTreeSet<(String, String)>,
    /// Removed layers whose teammate's work is shown, as last warned about.
    resurfaced_seen: BTreeSet<String>,
}

/// What the watcher needs to keep a store with a remote in step, and to say how it stands.
pub struct SyncSettings {
    pub services: Services,
    pub config: StoreConfig,
    /// Who the locks a pull takes are taken as.
    pub owner: String,
    /// The store branch whose standing is reported; the default branch when `None`.
    pub branch: Option<BranchName>,
}

struct SyncContext {
    settings: SyncSettings,
    engines: EngineRegistry,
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
            pull_problem: None,
            pull_warned: None,
            fetch_failure: None,
            persisted: BTreeSet::new(),
            unreadable_seen: BTreeSet::new(),
            resurfaced_seen: BTreeSet::new(),
        })
    }

    /// Makes a due fetch also fast-forward the store from its remote, and `refresh` report how the
    /// store stands. Fails with `Rules` when the rule engines cannot be built.
    pub fn with_sync(mut self, settings: SyncSettings) -> Result<Self, Error> {
        self.sync = Some(SyncContext { settings, engines: EngineRegistry::with_defaults()? });
        Ok(self)
    }

    /// The store the models are read through.
    pub fn store(&self) -> &dyn ModelStore {
        &*self.store
    }

    /// How the store's model of the watched branch stands, as of the last refresh.
    pub fn sync_status(&self) -> &StoreStanding {
        &self.standing
    }

    /// The fact source for this repository, for `App::new`. It follows the default branch the
    /// watcher resolves.
    pub fn facts(&self) -> GitFacts {
        GitFacts::new(self.repo.clone(), Arc::clone(&self.default_branch))
    }

    /// True when no refresh has run yet, or `poll_interval` has passed on the injected clock since
    /// the last one started.
    pub fn due(&self) -> bool {
        let Some(last) = self.last_refresh_ms else {
            return true;
        };
        let interval = u64::try_from(self.config.poll_interval.as_millis()).unwrap_or(u64::MAX);
        self.clock.now_millis().saturating_sub(last) >= interval
    }

    /// The switch that stops the git command in progress and every later one, and so the refresh
    /// that runs them; trip it at shutdown so a refresh blocked on a slow remote, or one with many
    /// branches to go, ends at once instead of outliving the process.
    pub fn cancel_handle(&self) -> CancelFlag {
        self.repo.cancel_handle()
    }

    /// The base's manifest as of the last refresh; `None` before the first, for a legacy v0 base
    /// and for a default branch without `.canvas/`.
    pub fn manifest(&self) -> Option<&Manifest> {
        self.base.as_ref().and_then(|base| base.manifest.as_ref())
    }

    /// The report of the last refresh that succeeded, for logging the startup state.
    pub fn last_report(&self) -> Option<&RefreshReport> {
        self.last_report.as_ref()
    }

    /// Brings `app` in step with the repository and reports what changed.
    ///
    /// The default branch is found from the override, else the repository's own hints (`origin/HEAD`,
    /// `main`, `master`), then followed through each branch's manifest `default_branch` until it
    /// is stable. A default branch without `.canvas/` is an empty base, with a warning.
    ///
    /// When `RepoConfig::fetch_interval` has passed, `origin` is fetched first (with `--prune`, so
    /// branches deleted upstream disappear). A failed fetch is a warning, never a failed refresh.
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
    /// Costs one git process to list branches plus, per branch, one to hash its `.canvas/` and one
    /// ancestry check for tracked layers; a tree is read only when its hash is new.
    ///
    /// Fails when the default branch cannot be resolved (including `DefaultBranchCycle`), git
    /// cannot list branches, or the base `.canvas/` cannot be read or is invalid; the app is
    /// untouched then. It also fails with `Extract(Cancelled)` as soon as `cancel_handle` is
    /// tripped (checked after the fetch and before each branch), which can leave the layers
    /// handled so far in place; the next refresh completes them. Anything wrong with one other branch goes to `skipped` and never fails the
    /// refresh.
    pub fn refresh<AC: Clock + Clone, E: Entropy>(&mut self, app: &App<AC, E>) -> Result<RefreshReport, Error> {
        let now = self.clock.now_millis();
        self.last_refresh_ms = Some(now);
        let mut report = RefreshReport::default();
        self.fetch_if_due(now, &mut report);
        self.repo.check_cancelled()?;
        self.persisted = app.branch_layers()?;
        self.warn_unreadable(app, &mut report);

        let base = self.resolve_base()?;
        let default = base.default_branch.clone();
        if let Some(canvas) = &base.new_base {
            app.set_base_canvas(canvas.clone())?;
            report.base_changed = true;
            self.failed.clear();
        }
        report.warnings.extend(base.warnings.iter().map(|w| format!("{default}: {w}")));
        *self.default_branch.write().unwrap_or_else(PoisonError::into_inner) = Some(default.clone());
        self.base =
            Some(BaseState { default_branch: default.clone(), tree: base.tree.clone(), manifest: base.manifest });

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
            self.refresh_branch(app, &layer, base_ref, rediff, report);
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
        let (known_manifest, known) = match &self.base {
            Some(known) if known.tree == tree && known.default_branch == default => (known.manifest.clone(), true),
            _ => (None, false),
        };
        let mut base = BaseRead {
            default_branch: default.to_owned(),
            commit,
            tree: tree.clone(),
            manifest: known_manifest,
            new_base: None,
            warnings: Vec::new(),
        };
        if known {
            return Ok(base);
        }
        let stored = match tree {
            Some(_) => self.read_model(default, &base.commit).map_err(|e| Error::BaseSource(Box::new(e)))?,
            None => None,
        };
        let Some(stored) = stored else {
            base.new_base = Some(Canvas { manifest: None, guide: None, model: Model::new(), rules: BTreeMap::new() });
            base.warnings.push("no .canvas/ on this branch: the base is empty".to_owned());
            return Ok(base);
        };
        base.tree = Some(stored.content.clone());
        let loaded = load_canvas(&stored.files).map_err(|e| Error::BaseSource(Box::new(e)))?;
        base.manifest = loaded.manifest.clone();
        base.new_base =
            Some(Canvas { manifest: loaded.manifest, guide: None, model: loaded.model, rules: loaded.rules });
        base.warnings = loaded.warnings;
        Ok(base)
    }

    fn judge(&self, commit: &str, base: &BaseRef<'_>, tracked: bool) -> Result<Verdict, Error> {
        let (base_commit, base_tree) = (base.commit, base.tree);
        if tracked && self.repo.is_ancestor(commit, base_commit)? {
            return Ok(Verdict::NotALayer(RetireReason::Merged));
        }
        let Some(tree) = self.store.content_at(&ModelAt::ProjectRev(commit))? else {
            return Ok(Verdict::NotALayer(RetireReason::NoCanvas));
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
        // A local branch continues the progress made on the remote-tracking layer of its name,
        // which this very refresh retires; a remote layer starts from the teammate's record.
        let siblings = if layer.name == layer.plain {
            vec![format!("origin/{name}"), format!("{REMOTE_LAYER_NAME_PREFIX}origin/{name}")]
        } else {
            Vec::new()
        };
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
                    Ok((stored.content, load_canvas(&stored.files)?))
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

    fn refresh_working_tree<AC: Clock + Clone, E: Entropy>(
        &mut self,
        app: &App<AC, E>,
        rediff: bool,
        report: &mut RefreshReport,
    ) {
        let name = WORKING_TREE_LAYER;
        let loaded = match self.repo.working_tree_canvas() {
            Ok(Some(files)) => load_canvas(&files),
            Ok(None) => {
                self.retire(app, name, RetireReason::NoCanvas, report);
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

    /// Fetches `origin` when the interval has passed, and notes the outcome in `report`; a store
    /// with a remote is then fast-forwarded from it. A failure is a warning, repeated only when its
    /// message changes.
    fn fetch_if_due(&mut self, now: u64, report: &mut RefreshReport) {
        let Some(interval) = self.config.fetch_interval else {
            return;
        };
        let interval = u64::try_from(interval.as_millis()).unwrap_or(u64::MAX);
        if self.last_fetch_ms.is_some_and(|last| now.saturating_sub(last) < interval) {
            return;
        }
        self.last_fetch_ms = Some(now);
        // A project with no `origin` has no code to fetch; the store's own remote is still fetched below.
        let fetched = match self.repo.origin_url() {
            Ok(None) => None,
            Ok(Some(_)) => Some(self.repo.fetch(true)),
            Err(e) => Some(Err(e)),
        };
        match fetched {
            None => {}
            Some(Ok(())) => {
                report.fetched = true;
                self.fetch_failure = None;
            }
            Some(Err(e)) => {
                let reason = redact(&e.to_string());
                if self.fetch_failure.as_ref() != Some(&reason) {
                    report.warnings.push(format!("fetch failed: {reason}"));
                }
                self.fetch_failure = Some(reason);
            }
        }
        self.fast_forward_store(report);
    }

    /// Brings in what the store's remote changed where that needs no merge: never merges, never
    /// writes conflicts, never pushes. Whatever it cannot do (a diverged branch) is left for
    /// `canvas pull`, and shows in `sync_status`.
    fn fast_forward_store(&mut self, report: &mut RefreshReport) {
        let Some(sync) = &self.sync else {
            return;
        };
        if self.store.remote().is_none() {
            return;
        }
        self.standing_key = None;
        let syncer = Self::syncer(&*self.store, &self.repo, sync);
        self.pull_problem = match syncer.fast_forward_all() {
            Ok(done) => {
                report.fast_forwarded.extend(done.adopted.iter().map(ToString::to_string));
                let failures: Vec<String> =
                    done.failed.iter().map(|(branch, e)| format!("{branch}: {}", redact(&e.to_string()))).collect();
                (!failures.is_empty()).then(|| format!("pull failed: {}", failures.join("; ")))
            }
            Err(e) => Some(format!("pull failed: {}", redact(&e.to_string()))),
        };
        if let Some(problem) = &self.pull_problem
            && self.pull_warned.as_ref() != Some(problem)
        {
            report.warnings.push(problem.clone());
        }
        self.pull_warned.clone_from(&self.pull_problem);
    }

    fn syncer<'a>(store: &'a dyn ModelStore, project: &'a GitRepo, sync: &'a SyncContext) -> Syncer<'a> {
        let settings = &sync.settings;
        Syncer::new(store, project, &settings.services, &settings.config, &sync.engines, &settings.owner)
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
                    let status =
                        Self::syncer(&*self.store, &self.repo, sync).status(&branch, false, head.as_deref())?;
                    (Some(status.sync), status.freshness)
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
        let describes = model.as_ref().and_then(|m| m.meta.as_ref()).and_then(|m| m.describes.as_ref());
        match (describes, head) {
            (Some(describes), Some(head)) => Ok(Some(freshness(&self.repo, describes, head, &sync.settings.config)?)),
            _ => Ok(None),
        }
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
            Err(e) => report.skipped.push(("refs/canvas".to_owned(), format!("could not prune: {e}"))),
        }
    }

    /// Warns once about each stored layer record that cannot be read (until its problem changes),
    /// so the operator learns of a layer the app refuses to touch, and about each removed layer
    /// that a teammate's newer work brought back.
    fn warn_unreadable<AC: Clock + Clone, E: Entropy>(&mut self, app: &App<AC, E>, report: &mut RefreshReport) {
        let found = match app.unreadable_layers() {
            Ok(found) => found,
            Err(e) => {
                report.skipped.push(("refs/canvas".to_owned(), format!("could not list layer records: {e}")));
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
                report.skipped.push(("refs/canvas".to_owned(), format!("could not list layer records: {e}")));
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
fn redact(text: &str) -> String {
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
    use super::redact;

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
}
