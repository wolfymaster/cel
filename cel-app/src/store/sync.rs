//! Keeping a branch's local model and its remote in step: status, pull, push and the locks and
//! bookkeeping around them.
//!
//! Local reads and edits never need the network. A model is "pulled" when it last matched the
//! remote's: `WorkingState::pulled` remembers that version, so what changed on each side since is
//! known without a history. A pull merges the two sides from that common version, a push goes
//! through only when the remote still is at it, and a conflict stops a push until it is resolved.

use std::collections::BTreeSet;

use cel_core::element_path;
use cel_rules::{EngineRegistry, Violation};

use super::describes::merge_describes;
use super::model_merge::{Keep, merge_models, take_theirs};
use super::remote::{Fetched, RecordStanding, RecordsAdvance, RemoteState, layer_of};
use super::staleness::{Freshness, model_freshness};
use super::types::{
    BranchName, CelFiles, ConflictTarget, ContentId, ElementConflict, Expected, LockId, LockInfo, LockMode,
    LockOperation, LockRequest, ModelAt, Pulled, Revision, StateMeta, StoredModel, WorkingState, WriteRequest,
};
use crate::config::{NarrationLimits, StoreConfig};
use crate::error::Error;
use crate::repo::GitRepo;
use crate::store::{ModelStore, Services};

/// How a branch's local model stands against the remote's, as of the last fetch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncState {
    InSync,
    /// Only the local side changed since they last matched.
    Ahead,
    /// Only the remote side changed.
    Behind,
    /// Both changed, or they were never matched and differ.
    Diverged,
    /// The remote has no such model and never did.
    LocalOnly,
    /// Only the remote has the model.
    RemoteOnly,
    /// Neither side has a model of the branch, as far as the last fetch saw: nothing was pulled or
    /// written yet, or the remote was never fetched.
    NotStored,
}

/// A conflict with what each side has now, as the text of its file; `None` where a side has none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenConflict {
    pub conflict: ElementConflict,
    pub ours: Option<String>,
    pub theirs: Option<String>,
}

/// The open conflicts of one branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchConflicts {
    pub branch: BranchName,
    /// The remote's model `OpenConflict::theirs` was read from; `None` when the remote has none.
    pub remote: Option<ContentId>,
    pub conflicts: Vec<OpenConflict>,
}

#[derive(Clone, Debug)]
pub struct Status {
    pub sync: SyncState,
    /// How the model relates to the code it describes; `None` when it says nothing about code or
    /// no code head was given.
    pub freshness: Option<Freshness>,
    /// A live lock on the branch; never one that ran out.
    pub lock: Option<LockInfo>,
    pub lock_mode: LockMode,
    /// Conflicts a pull left unresolved.
    pub conflicts: Vec<ElementConflict>,
    /// Where the layer and draft records stand against the last fetch.
    pub records: RecordStanding,
    /// Branches the fetch could not bring in, each with why; what was fetched for them earlier is still served.
    pub branches_unfetched: Vec<(BranchName, String)>,
    /// Records the fetch could not bring in, each with why; the copy fetched earlier is still served.
    pub records_unfetched: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullOutcome {
    /// Nothing to bring in.
    UpToDate,
    /// The remote's model became the local one: the local side had no changes of its own.
    Adopted,
    /// Both sides changed and were merged; unresolved conflicts are in the report.
    Merged,
    /// The remote deleted the model and the local copy had no changes: it was removed too.
    Deleted,
    /// The remote deleted the model but the local copy has changes, so it stays, as a local-only
    /// model.
    KeptLocal,
    /// The model was deleted here and the remote still has the version that was deleted: it stays
    /// deleted, and the next push removes it from the remote.
    StaysDeleted,
    /// The model was deleted here but the remote changed it meanwhile: the remote's version came
    /// back. An edit is never discarded by a deletion it did not see.
    Restored,
}

#[derive(Clone, Debug)]
pub struct PullReport {
    pub outcome: PullOutcome,
    /// Everything left unresolved on the branch after the pull.
    pub conflicts: Vec<ElementConflict>,
    /// Rule violations the merge introduced.
    pub new_violations: Vec<Violation>,
    /// What the pull did to the layer and draft records.
    pub records: RecordsAdvance,
    /// Why the records could not be brought in at all; the model was pulled regardless.
    pub records_failed: Option<String>,
    /// Branches the fetch could not bring in, each with why; what was fetched for them earlier is still served.
    pub branches_unfetched: Vec<(BranchName, String)>,
    /// Records the fetch could not bring in, each with why; the copy fetched earlier is still served.
    pub records_unfetched: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct PushReport {
    pub outcome: PushOutcome,
    /// Layer and draft records that were sent: with the model, or alone when the model was
    /// already in sync.
    pub records_pushed: Vec<String>,
    /// What bringing in the remote's layer and draft records did before the push.
    pub records: RecordsAdvance,
    /// Why the records could not be brought in at all; the push went ahead regardless.
    pub records_failed: Option<String>,
    /// Things that went wrong after the push landed, which the next fetch repairs.
    pub warnings: Vec<String>,
    /// Branches the fetch could not bring in, each with why; what was fetched for them earlier is still served.
    pub branches_unfetched: Vec<(BranchName, String)>,
    /// Records the fetch could not bring in, each with why; the copy fetched earlier is still served.
    pub records_unfetched: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushOutcome {
    Pushed,
    /// The remote already has this model.
    UpToDate,
    /// The model was deleted here, and now on the remote too.
    Deleted,
}

/// What `Syncer::delete` left to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deletion {
    /// The model is gone here and nothing else changes: it was never pulled or pushed, or the store
    /// has no remote.
    LocalOnly,
    /// The model is gone here and the deletion is recorded: the next push deletes the remote's copy.
    PushPending,
}

/// What `Syncer::fast_forward_all` did.
#[derive(Debug, Default)]
pub struct FastForward {
    /// Branches whose model was brought in from the remote.
    pub adopted: Vec<BranchName>,
    /// What bringing in the remote's layer and draft records did.
    pub records: RecordsAdvance,
    /// Why the records could not be brought in at all; the branches were handled regardless.
    pub records_failed: Option<String>,
    /// Records held only as fetched copies, such as a teammate's draft, that moved in this fetch.
    pub records_moved: Vec<String>,
    /// Branches that could not be brought in, each with why. The others were still handled.
    pub failed: Vec<(BranchName, Error)>,
    /// Branches the fetch could not bring in, each with why; what was fetched for them earlier is
    /// still served.
    pub branches_unfetched: Vec<(BranchName, String)>,
    /// Records the fetch could not bring in, each with why; the copy fetched earlier is still served.
    pub records_unfetched: Vec<(String, String)>,
}

impl FastForward {
    /// The layers whose record a reader of the store now sees differently: brought in or merged
    /// locally, or held only as a fetched copy that moved. Sorted, each once.
    pub fn arrived_layers(&self) -> BTreeSet<&str> {
        self.records.arrived_layers().chain(self.records_moved.iter().filter_map(|record| layer_of(record))).collect()
    }
}

/// What `Syncer::sync_all` did, both ways.
#[derive(Debug, Default)]
pub struct SyncRound {
    /// What came in. `failed` also names the branches that could not be merged or sent.
    pub pulled: FastForward,
    /// Branches both sides had changed, merged here.
    pub merged: Vec<BranchName>,
    /// Branches whose model, or deletion, was sent.
    pub pushed: Vec<BranchName>,
    /// Layer records, plans and releases that were sent.
    pub records_pushed: Vec<String>,
    /// Branches that are not sent until their conflicts are settled, with how many are open.
    pub conflicted: Vec<(BranchName, usize)>,
    /// Rule violations a merge introduced, and what went wrong after something was sent.
    pub warnings: Vec<String>,
}

/// How often `Syncer::sync_all` tries a branch that keeps changing under it, here or on the remote,
/// before it leaves the branch for the next round.
const SYNC_ATTEMPTS: usize = 3;

/// Everything a sync command needs, borrowed for the length of one command.
pub struct Syncer<'a> {
    store: &'a dyn ModelStore,
    project: &'a GitRepo,
    services: &'a Services,
    config: &'a StoreConfig,
    engines: &'a EngineRegistry,
    narration: &'a NarrationLimits,
    /// Who takes the locks; shown to anyone who finds one.
    owner: &'a str,
}

fn meta_of(model: &StoredModel, which: &str) -> Result<StateMeta, Error> {
    model.meta.clone().ok_or_else(|| Error::InvalidStoreValue {
        kind: "model metadata",
        value: which.to_owned(),
        reason: "a model that is synced carries its lineage and serial",
    })
}

fn pulled_of(model: &StoredModel, which: &str) -> Result<Pulled, Error> {
    let meta = meta_of(model, which)?;
    Ok(Pulled { revision: model.revision.clone(), content: model.content.clone(), serial: meta.serial })
}

/// `error` as the caller sees it: a push that lost a race says which serial it started from; the
/// remote's own serial moved after the last fetch and is not known.
fn lost_race(error: Error, pulled_serial: Option<u64>) -> Error {
    match error {
        Error::StalePush { .. } => Error::StalePush { pulled_serial, remote_serial: None },
        other => other,
    }
}

/// The model file that holds `target`.
fn file_of(target: &ConflictTarget) -> String {
    match target {
        ConflictTarget::File(path) => path.clone(),
        ConflictTarget::Element(reference) => element_path(reference),
    }
}

/// The state a pair of models is in, given what was pulled last. Pure: no store is asked.
fn classify(local: Option<&StoredModel>, remote: Option<&StoredModel>, state: &WorkingState) -> SyncState {
    let pulled = state.pulled.as_ref();
    match (local, remote) {
        (None, None) => SyncState::NotStored,
        (Some(l), None) => match pulled {
            None => SyncState::LocalOnly,
            Some(p) if l.content == p.content => SyncState::Behind,
            Some(_) => SyncState::Diverged,
        },
        (None, Some(r)) if state.tombstone => match pulled {
            Some(p) if p.revision == r.revision => SyncState::Ahead,
            _ => SyncState::Diverged,
        },
        (None, Some(_)) => SyncState::RemoteOnly,
        (Some(l), Some(r)) if l.content == r.content => SyncState::InSync,
        (Some(l), Some(r)) => match pulled {
            None => SyncState::Diverged,
            Some(p) => match (l.content != p.content, r.content != p.content) {
                (false, false) => SyncState::InSync,
                (true, false) => SyncState::Ahead,
                (false, true) => SyncState::Behind,
                (true, true) => SyncState::Diverged,
            },
        },
    }
}

impl<'a> Syncer<'a> {
    pub fn new(
        store: &'a dyn ModelStore,
        project: &'a GitRepo,
        services: &'a Services,
        config: &'a StoreConfig,
        engines: &'a EngineRegistry,
        narration: &'a NarrationLimits,
        owner: &'a str,
    ) -> Self {
        Self { store, project, services, config, engines, narration, owner }
    }

    fn remote(&self) -> Result<&'a dyn RemoteState, Error> {
        self.store.remote().ok_or_else(|| Error::NoRemote { backend: self.store.backend().to_string() })
    }

    fn local(&self, branch: &BranchName) -> Result<Option<StoredModel>, Error> {
        self.store.read(&ModelAt::Working { branch })
    }

    /// Whether the remote lost the version of `branch` that `state` says was last pulled.
    fn lost(
        remote: &dyn RemoteState,
        branch: &BranchName,
        state: &WorkingState,
        local: Option<&StoredModel>,
    ) -> Result<bool, Error> {
        match (&state.pulled, local.and_then(|model| model.meta.as_ref())) {
            (Some(pulled), Some(meta)) => remote.lost(branch, &meta.lineage, pulled.serial),
            _ => Ok(false),
        }
    }

    /// The working state of `branch` as of the last fetch. A pulled version the remote lost is
    /// forgotten: it would make the loss look like a teammate's change, to be brought in over the
    /// `local` model.
    fn current_state(
        &self,
        remote: &dyn RemoteState,
        branch: &BranchName,
        local: Option<&StoredModel>,
    ) -> Result<WorkingState, Error> {
        let state = remote.working_state(branch)?;
        if !Self::lost(remote, branch, &state, local)? {
            return Ok(state);
        }
        let forgotten = WorkingState { pulled: None, ..state.clone() };
        remote.set_working_state(branch, &state, &forgotten)?;
        Ok(forgotten)
    }

    /// Runs `work` holding the lock on `branch` when the remote has explicit locks, and releases it
    /// afterwards, whatever `work` did. When `work` failed, a failure to release is not reported
    /// over it: the lock runs out by itself.
    fn locked<T>(
        &self,
        remote: &dyn RemoteState,
        branch: &BranchName,
        operation: LockOperation,
        work: impl FnOnce() -> Result<T, Error>,
    ) -> Result<T, Error> {
        let id: LockId = self.services.token()?.parse()?;
        let request = LockRequest {
            id: &id,
            branch,
            owner: self.owner,
            operation,
            now_ms: self.services.now_millis(),
            ttl: self.config.lock_ttl,
        };
        let held = remote.acquire(&request)?;
        let result = work();
        let Some(held) = held else {
            return result;
        };
        match (result, remote.release(&held)) {
            (Ok(value), Ok(())) => Ok(value),
            (Ok(_), Err(released)) => Err(released),
            (Err(failed), _) => Err(failed),
        }
    }

    fn write_local(
        &self,
        branch: &BranchName,
        model: &StoredModel,
        files: &CelFiles,
        meta: &StateMeta,
        merged_from: Option<&Revision>,
    ) -> Result<Revision, Error> {
        let expected = Expected::At(model.revision.clone());
        self.write_expecting(branch, files, meta, &expected, merged_from)
    }

    fn write_expecting(
        &self,
        branch: &BranchName,
        files: &CelFiles,
        meta: &StateMeta,
        expected: &Expected,
        merged_from: Option<&Revision>,
    ) -> Result<Revision, Error> {
        self.store.write(&WriteRequest {
            branch,
            files,
            meta: Some(meta),
            expected,
            merged_from,
            when_ms: self.services.now_millis(),
        })
    }

    /// How `branch` stands against the last fetch, and against the code at `code_head` as
    /// `Status::freshness` says it. Offline.
    pub fn standing(
        &self,
        branch: &BranchName,
        code_head: Option<&str>,
    ) -> Result<(SyncState, Option<Freshness>), Error> {
        let remote = self.remote()?;
        let mut state = remote.working_state(branch)?;
        let local = self.local(branch)?;
        if Self::lost(remote, branch, &state, local.as_ref())? {
            state.pulled = None;
        }
        let theirs = remote.read_remote(branch)?;
        let freshness = model_freshness(self.project, local.as_ref(), code_head, self.config)?;
        Ok((classify(local.as_ref(), theirs.as_ref(), &state), freshness))
    }

    /// How `branch` stands against the remote. Offline unless `fetch`: then the remote is
    /// fetched first. `code_head` (a full commit id) is the head of the code the model describes,
    /// for `Status::freshness`.
    pub fn status(&self, branch: &BranchName, fetch: bool, code_head: Option<&str>) -> Result<Status, Error> {
        let remote = self.remote()?;
        let fetched = if fetch { remote.fetch()? } else { Fetched::default() };
        let (sync, freshness) = self.standing(branch, code_head)?;
        let state = remote.working_state(branch)?;
        let now = self.services.now_millis();
        let lock = remote.current_lock(branch)?.filter(|lock| lock.expires_ms > now);
        Ok(Status {
            sync,
            freshness,
            lock,
            lock_mode: remote.lock_mode(),
            conflicts: state.conflicts,
            records: remote.record_standing()?,
            branches_unfetched: fetched.branches_unfetched,
            records_unfetched: fetched.records_unfetched,
        })
    }

    /// Brings the remote's changes into the local model of `branch`: adopts them when the local
    /// side has none of its own, merges when both changed. A conflict keeps the local value and is
    /// recorded; with `take_theirs` the remote's value wins instead, for the conflicts of this
    /// pull and for any an earlier pull left. Nothing is overwritten silently: a conflicted
    /// value survives in the version it came from.
    pub fn pull(&self, branch: &BranchName, take_theirs: bool) -> Result<PullReport, Error> {
        let remote = self.remote()?;
        let keep = if take_theirs { Keep::Theirs } else { Keep::Ours };
        self.locked(remote, branch, LockOperation::Pull, || self.pull_locked(remote, branch, keep))
    }

    /// Fetches, then brings in the remote's model of every branch where nothing local needs
    /// merging: the local model is exactly what was last pulled (or absent), and the remote's moved
    /// on. Never merges models, never records conflicts, never pushes; a branch both sides changed
    /// is left as it is for `pull`, and so is one the remote no longer has. Layer records are brought in too, merged where they can be.
    /// One branch failing does not stop the others (`FastForward::failed`), nor does the records
    /// failing as a whole (`FastForward::records_failed`); `pull` and `push` treat records the same way. Fails when the remote cannot be fetched.
    pub fn fast_forward_all(&self) -> Result<FastForward, Error> {
        let remote = self.remote()?;
        let fetched = remote.fetch()?;
        let mut done = FastForward {
            records_moved: fetched.records_moved,
            branches_unfetched: fetched.branches_unfetched,
            records_unfetched: fetched.records_unfetched,
            ..FastForward::default()
        };
        (done.records, done.records_failed) = self.bring_in_records(remote);
        for branch in remote.remote_branches()? {
            match self.locked(remote, &branch, LockOperation::Pull, || self.fast_forward(remote, &branch)) {
                Ok(true) => done.adopted.push(branch),
                Ok(false) => {}
                Err(failed) => done.failed.push((branch, failed)),
            }
        }
        Ok(done)
    }

    /// Every branch with a model here or, as of the last fetch, on the remote.
    fn all_branches(&self, remote: &dyn RemoteState) -> Result<BTreeSet<BranchName>, Error> {
        let mut branches: BTreeSet<BranchName> = self.store.branches()?.into_iter().collect();
        branches.extend(remote.remote_branches()?);
        Ok(branches)
    }

    /// Whether the model of `branch` was changed or deleted here since it last matched the remote's.
    fn changed_here(&self, branch: &BranchName, state: &WorkingState) -> Result<bool, Error> {
        Ok(match self.store.content_at(&ModelAt::Working { branch })? {
            Some(content) => state.pulled.as_ref().is_none_or(|pulled| pulled.content != content),
            None => state.tombstone,
        })
    }

    /// Whether anything here waits to be sent: a model, a deletion, a layer record, a plan or a
    /// release. A branch with open conflicts does not count, because it cannot be sent. Offline.
    pub fn has_unsent(&self) -> Result<bool, Error> {
        let remote = self.remote()?;
        if !remote.record_standing()?.ahead.is_empty() {
            return Ok(true);
        }
        for branch in self.all_branches(remote)? {
            let state = remote.working_state(&branch)?;
            if state.conflicts.is_empty() && self.changed_here(&branch, &state)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Fetches, brings in what the remote changed, merges what both sides changed and sends what
    /// changed here, for every branch and every record. A conflict keeps the local value, is
    /// recorded, and holds back its own branch only. A model deleted on the remote stays here, as
    /// for `fast_forward_all`, and is sent again only once it changes here; one the remote lost
    /// (`RemoteState::lost`) is sent again at once. One branch or record failing does not stop the
    /// others. Fails when the remote cannot be fetched.
    pub fn sync_all(&self) -> Result<SyncRound, Error> {
        let remote = self.remote()?;
        let mut round = SyncRound { pulled: self.fast_forward_all()?, ..SyncRound::default() };
        for branch in self.all_branches(remote)? {
            if let Err(failed) = self.sync_branch(remote, &branch, &mut round) {
                round.pulled.failed.push((branch, failed));
            }
        }
        let sent = remote
            .record_standing()
            .and_then(|standing| if standing.ahead.is_empty() { Ok(None) } else { remote.push_records().map(Some) });
        match sent {
            Ok(None) => {}
            Ok(Some(sent)) => {
                round.records_pushed.extend(sent.pushed);
                round.warnings.extend(sent.warnings);
            }
            Err(failed) => round.pulled.records_failed = Some(failed.to_string()),
        }
        Ok(round)
    }

    /// Merges and sends `branch` if it changed here. A teammate who sends first, or an edit made here
    /// meanwhile, makes it fetch and start over.
    fn sync_branch(&self, remote: &dyn RemoteState, branch: &BranchName, round: &mut SyncRound) -> Result<(), Error> {
        for _ in 1..SYNC_ATTEMPTS {
            match self.merge_and_send(remote, branch, round) {
                Err(Error::StalePush { .. } | Error::StaleModel { .. } | Error::WorkingStateChanged { .. }) => {
                    round.pulled.records_moved.extend(remote.fetch()?.records_moved);
                }
                done => return done,
            }
        }
        self.merge_and_send(remote, branch, round)
    }

    /// One attempt of `sync_branch`, going by the last fetch.
    fn merge_and_send(
        &self,
        remote: &dyn RemoteState,
        branch: &BranchName,
        round: &mut SyncRound,
    ) -> Result<(), Error> {
        let local = self.local(branch)?;
        let mut state = self.current_state(remote, branch, local.as_ref())?;
        if !self.changed_here(branch, &state)? {
            return Ok(());
        }
        let theirs = remote.read_remote(branch)?;
        if classify(local.as_ref(), theirs.as_ref(), &state) == SyncState::Diverged {
            let pull = || self.pull_model(remote, branch, Keep::Ours);
            let pulled = self.locked(remote, branch, LockOperation::Pull, pull)?;
            if pulled.outcome == PullOutcome::Merged && !round.merged.contains(branch) {
                round.merged.push(branch.clone());
            }
            round.warnings.extend(pulled.new_violations.iter().map(|violation| {
                format!("{branch}: the merge broke a rule: {} {}", violation.rule, violation.message)
            }));
            state = remote.working_state(branch)?;
        }
        if !state.conflicts.is_empty() {
            round.conflicted.push((branch.clone(), state.conflicts.len()));
            return Ok(());
        }
        if !self.changed_here(branch, &state)? {
            return Ok(());
        }
        let push = || self.push_fetched(remote, branch, Fetched::default());
        let sent = self.locked(remote, branch, LockOperation::Push, push)?;
        if sent.outcome != PushOutcome::UpToDate {
            round.pushed.push(branch.clone());
        }
        round.records_pushed.extend(sent.records_pushed);
        round.warnings.extend(sent.warnings);
        round.pulled.records.advanced.extend(sent.records.advanced);
        round.pulled.records.merged.extend(sent.records.merged);
        round.pulled.records.notes.extend(sent.records.notes);
        Ok(())
    }

    /// Acts only on what it saw: the local model it read, the remote's it read. If a local edit lands
    /// in between, the adopt finds the local revision moved and the branch is skipped
    /// until the next tick; nothing is merged here, whatever happens.
    fn fast_forward(&self, remote: &dyn RemoteState, branch: &BranchName) -> Result<bool, Error> {
        let local = self.local(branch)?;
        let state = self.current_state(remote, branch, local.as_ref())?;
        let theirs = remote.read_remote(branch)?;
        let sync = classify(local.as_ref(), theirs.as_ref(), &state);
        let adopted = match (sync, local.as_ref(), theirs.as_ref()) {
            (SyncState::RemoteOnly, None, Some(theirs)) => remote.adopt(branch, None).map(|_| theirs),
            (SyncState::Behind, Some(local), Some(theirs)) => {
                remote.adopt(branch, Some(&local.revision)).map(|_| theirs)
            }
            _ => return Ok(false),
        };
        let settled = adopted.and_then(|theirs| {
            let pulled = pulled_of(theirs, "the remote model")?;
            remote.set_working_state(branch, &state, &WorkingState { pulled: Some(pulled), ..state.clone() })
        });
        match settled {
            Ok(()) => Ok(true),
            Err(
                Error::StaleModel { .. }
                | Error::ModelExists(_)
                | Error::NoStoredModel { .. }
                | Error::WorkingStateChanged { .. },
            ) => Ok(false),
            Err(failed) => Err(failed),
        }
    }

    fn pull_locked(&self, remote: &dyn RemoteState, branch: &BranchName, keep: Keep) -> Result<PullReport, Error> {
        let fetched = remote.fetch()?;
        // After the model step, so a pull that fails merges nothing and the next one reports the merges.
        let report = self.pull_model(remote, branch, keep)?;
        let (records, records_failed) = self.bring_in_records(remote);
        Ok(PullReport {
            records,
            records_failed,
            branches_unfetched: fetched.branches_unfetched,
            records_unfetched: fetched.records_unfetched,
            ..report
        })
    }

    /// Never fails: records are independent of the model, so a record failure is reported beside
    /// whatever else the operation did rather than undoing it.
    fn bring_in_records(&self, remote: &dyn RemoteState) -> (RecordsAdvance, Option<String>) {
        match remote.advance_records(self.narration) {
            Ok(records) => (records, None),
            Err(failed) => (RecordsAdvance::default(), Some(failed.to_string())),
        }
    }

    fn pull_model(&self, remote: &dyn RemoteState, branch: &BranchName, keep: Keep) -> Result<PullReport, Error> {
        let local = self.local(branch)?;
        let state = self.current_state(remote, branch, local.as_ref())?;
        let report = |outcome| PullReport {
            outcome,
            conflicts: state.conflicts.clone(),
            new_violations: Vec::new(),
            records: RecordsAdvance::default(),
            records_failed: None,
            branches_unfetched: Vec::new(),
            records_unfetched: Vec::new(),
        };
        match (local, remote.read_remote(branch)?) {
            (None, None) if state.tombstone => {
                remote.set_working_state(branch, &state, &WorkingState::default())?;
                Ok(report(PullOutcome::StaysDeleted))
            }
            (None, None) => Err(Error::NoStoredModel { branch: branch.to_string() }),
            (None, Some(theirs)) => self.pull_absent(remote, branch, &state, &theirs),
            (Some(local), None) => self.pull_deleted_remote(remote, branch, &state, &local),
            (Some(local), Some(theirs)) => self.pull_both(remote, branch, &state, &local, &theirs, keep),
        }
    }

    fn pull_absent(
        &self,
        remote: &dyn RemoteState,
        branch: &BranchName,
        state: &WorkingState,
        theirs: &StoredModel,
    ) -> Result<PullReport, Error> {
        if state.tombstone && state.pulled.as_ref().is_some_and(|p| p.revision == theirs.revision) {
            return Ok(PullReport {
                outcome: PullOutcome::StaysDeleted,
                conflicts: Vec::new(),
                new_violations: Vec::new(),
                records: RecordsAdvance::default(),
                records_failed: None,
                branches_unfetched: Vec::new(),
                records_unfetched: Vec::new(),
            });
        }
        meta_of(theirs, "the remote model")?;
        remote.adopt(branch, None)?;
        remote.set_working_state(
            branch,
            state,
            &WorkingState { pulled: Some(pulled_of(theirs, "the remote model")?), ..WorkingState::default() },
        )?;
        let outcome = if state.tombstone { PullOutcome::Restored } else { PullOutcome::Adopted };
        Ok(PullReport {
            outcome,
            conflicts: Vec::new(),
            new_violations: Vec::new(),
            records: RecordsAdvance::default(),
            records_failed: None,
            branches_unfetched: Vec::new(),
            records_unfetched: Vec::new(),
        })
    }

    fn pull_deleted_remote(
        &self,
        remote: &dyn RemoteState,
        branch: &BranchName,
        state: &WorkingState,
        local: &StoredModel,
    ) -> Result<PullReport, Error> {
        let report = |outcome, conflicts| PullReport {
            outcome,
            conflicts,
            new_violations: Vec::new(),
            records: RecordsAdvance::default(),
            records_failed: None,
            branches_unfetched: Vec::new(),
            records_unfetched: Vec::new(),
        };
        let Some(pulled) = &state.pulled else {
            return Ok(report(PullOutcome::UpToDate, state.conflicts.clone()));
        };
        if local.content == pulled.content {
            self.store.delete(branch, &local.revision, self.services.now_millis())?;
            remote.set_working_state(branch, state, &WorkingState::default())?;
            return Ok(report(PullOutcome::Deleted, Vec::new()));
        }
        let kept = WorkingState { pulled: None, ..state.clone() };
        remote.set_working_state(branch, state, &kept)?;
        Ok(report(PullOutcome::KeptLocal, kept.conflicts))
    }

    fn pull_both(
        &self,
        remote: &dyn RemoteState,
        branch: &BranchName,
        state: &WorkingState,
        local: &StoredModel,
        theirs: &StoredModel,
        keep: Keep,
    ) -> Result<PullReport, Error> {
        let (ours_meta, theirs_meta) = (meta_of(local, "the local model")?, meta_of(theirs, "the remote model")?);
        if ours_meta.lineage != theirs_meta.lineage {
            return Err(Error::LineageMismatch { branch: branch.to_string() });
        }
        let pulled = state.pulled.as_ref();
        let local_changed = pulled.is_none_or(|p| p.content != local.content);
        let remote_changed = pulled.is_none_or(|p| p.content != theirs.content);
        let wants_theirs = keep == Keep::Theirs;
        let mut outcome = PullOutcome::UpToDate;
        let mut new_violations = Vec::new();
        // What the model is after this pull, and what is still unresolved.
        let mut files: CelFiles = (*local.files).clone();
        let mut conflicts = state.conflicts.clone();
        // A merge ran: its result has to outrank both sides' serials, even when it changed nothing
        // here, or the next push would be refused as stale forever.
        let mut merged = false;
        let mut describes = ours_meta.describes.clone();

        if remote_changed && local.content != theirs.content {
            if local_changed {
                let base = match pulled {
                    Some(p) => remote.read_remote_at(branch, &p.revision)?,
                    None => None,
                };
                let merge =
                    merge_models(base.as_ref().map(|b| &*b.files), &local.files, &theirs.files, keep, self.engines)?;
                files = merge.files;
                let base = base.as_ref().and_then(|b| b.meta.as_ref()).map_or(&[][..], |meta| &meta.describes);
                describes = merge_describes(base, &describes, &theirs_meta.describes);
                conflicts.retain(|old| merge.conflicts.iter().all(|new| new.target != old.target));
                conflicts.extend(merge.conflicts);
                new_violations = merge.new_violations;
                outcome = PullOutcome::Merged;
                merged = true;
            } else {
                files = (*theirs.files).clone();
                outcome = PullOutcome::Adopted;
            }
        }
        if wants_theirs && !conflicts.is_empty() {
            let taken = take_theirs(&files, &theirs.files, &conflicts)?;
            files = taken.files;
            conflicts = taken.unresolved;
            merged = true;
            if outcome == PullOutcome::UpToDate {
                outcome = PullOutcome::Merged;
            }
        }

        if files == *theirs.files {
            // The local model is the remote's, however it got there: take that very version, serial
            // included, so both sides name the same revision and neither outranks the other.
            if local.content != theirs.content || local.meta != theirs.meta {
                remote.adopt(branch, Some(&local.revision))?;
            }
        } else if merged && (files != *local.files || remote_changed) {
            let serial = ours_meta.serial.max(theirs_meta.serial).next()?;
            let meta = StateMeta { serial, describes, ..ours_meta.clone() };
            let merged_from = remote_changed.then_some(&theirs.revision);
            self.write_local(branch, local, &files, &meta, merged_from)?;
        }
        let pulled_now = if remote_changed || local.content == theirs.content {
            Some(pulled_of(theirs, "the remote model")?)
        } else {
            state.pulled.clone()
        };
        remote.set_working_state(
            branch,
            state,
            &WorkingState { pulled: pulled_now, conflicts: conflicts.clone(), tombstone: false },
        )?;
        Ok(PullReport {
            outcome,
            conflicts,
            new_violations,
            records: RecordsAdvance::default(),
            records_failed: None,
            branches_unfetched: Vec::new(),
            records_unfetched: Vec::new(),
        })
    }

    /// Makes the remote's model of `branch` the local one, if the remote still is at the version
    /// that was last pulled. Fails with `UnresolvedConflicts` while a pull's conflicts are open,
    /// `StalePush` when the remote moved on or the model was never pulled, and `LineageMismatch`
    /// for a remote model of another history. A model deleted here is deleted on the remote.
    pub fn push(&self, branch: &BranchName) -> Result<PushReport, Error> {
        let remote = self.remote()?;
        self.locked(remote, branch, LockOperation::Push, || self.push_locked(remote, branch))
    }

    fn push_locked(&self, remote: &dyn RemoteState, branch: &BranchName) -> Result<PushReport, Error> {
        let fetched = remote.fetch()?;
        self.push_fetched(remote, branch, fetched)
    }

    /// `push` going by the last fetch, whose problems `fetched` holds. The remote refuses the push
    /// if it moved since.
    fn push_fetched(
        &self,
        remote: &dyn RemoteState,
        branch: &BranchName,
        fetched: Fetched,
    ) -> Result<PushReport, Error> {
        // Records are brought in only once the push is known not to be refused as stale, so a
        // refused push merges nothing and the pull that follows reports the merges. A push that
        // passes this check but loses the lease to a teammate after the merge leaves the merged
        // records local (the next push sends them), and its notes go unreported: the error it
        // returns has nowhere to carry them, and a later pull reports only what it merges itself.
        let outcome = |outcome, (records, records_failed)| PushReport {
            outcome,
            records_pushed: Vec::new(),
            records,
            records_failed,
            warnings: Vec::new(),
            branches_unfetched: fetched.branches_unfetched.clone(),
            records_unfetched: fetched.records_unfetched.clone(),
        };
        let local = self.local(branch)?;
        let state = self.current_state(remote, branch, local.as_ref())?;
        if !state.conflicts.is_empty() {
            return Err(Error::UnresolvedConflicts { branch: branch.to_string(), count: state.conflicts.len() });
        }
        let theirs = remote.read_remote(branch)?;
        let Some(local) = local else {
            let done = self.push_deletion(remote, branch, &state, theirs.as_ref())?;
            return Ok(outcome(done, self.bring_in_records(remote)));
        };
        let ours_meta = meta_of(&local, "the local model")?;
        let pulled_serial = state.pulled.as_ref().map(|p| p.serial.get());
        let expected = match &theirs {
            None if state.pulled.is_some() => {
                return Err(Error::StalePush { pulled_serial, remote_serial: None });
            }
            None => None,
            Some(theirs) => {
                let theirs_meta = meta_of(theirs, "the remote model")?;
                if ours_meta.lineage != theirs_meta.lineage {
                    return Err(Error::LineageMismatch { branch: branch.to_string() });
                }
                if theirs.content == local.content {
                    let settled =
                        WorkingState { pulled: Some(pulled_of(theirs, "the remote model")?), ..state.clone() };
                    remote.set_working_state(branch, &state, &settled)?;
                    // The model is in sync, but records written since may not be.
                    let advanced = self.bring_in_records(remote);
                    let sent = remote.push_records()?;
                    return Ok(PushReport {
                        records_pushed: sent.pushed,
                        warnings: sent.warnings,
                        ..outcome(PushOutcome::UpToDate, advanced)
                    });
                }
                let at_pulled = state.pulled.as_ref().is_some_and(|p| p.revision == theirs.revision);
                if !at_pulled || ours_meta.serial <= theirs_meta.serial {
                    return Err(Error::StalePush { pulled_serial, remote_serial: Some(theirs_meta.serial.get()) });
                }
                Some(theirs.revision.clone())
            }
        };
        let records = self.bring_in_records(remote);
        let pushed = remote.push(branch, &local, expected.as_ref()).map_err(|e| lost_race(e, pulled_serial))?;
        let pulled = Pulled { revision: pushed.revision, content: local.content.clone(), serial: ours_meta.serial };
        remote.set_working_state(branch, &state, &WorkingState { pulled: Some(pulled), ..WorkingState::default() })?;
        Ok(PushReport {
            warnings: pushed.warnings,
            records_pushed: pushed.records_pushed,
            ..outcome(PushOutcome::Pushed, records)
        })
    }

    fn push_deletion(
        &self,
        remote: &dyn RemoteState,
        branch: &BranchName,
        state: &WorkingState,
        theirs: Option<&StoredModel>,
    ) -> Result<PushOutcome, Error> {
        match (theirs, &state.pulled) {
            (None, _) if state.tombstone => {}
            (Some(theirs), Some(pulled)) if state.tombstone && theirs.revision == pulled.revision => {
                let pulled_serial = Some(pulled.serial.get());
                remote.push_delete(branch, &theirs.revision).map_err(|e| lost_race(e, pulled_serial))?;
            }
            (Some(theirs), _) if state.tombstone => {
                let serial = theirs.meta.as_ref().map(|m| m.serial.get());
                return Err(Error::StalePush {
                    pulled_serial: state.pulled.as_ref().map(|p| p.serial.get()),
                    remote_serial: serial,
                });
            }
            _ => return Err(Error::NoStoredModel { branch: branch.to_string() }),
        }
        remote.set_working_state(branch, state, &WorkingState::default())?;
        Ok(PushOutcome::Deleted)
    }

    /// Deletes the local model of `branch`. When it was pulled from or pushed to the remote, the
    /// deletion is recorded, so the next fetch does not bring the model back and the next push
    /// deletes the remote's copy; a model that never was is deleted locally and nothing else.
    /// Fails with `UnresolvedConflicts` while a pull's conflicts are open: deleting would drop what
    /// is still to be decided.
    pub fn delete(&self, branch: &BranchName) -> Result<Deletion, Error> {
        let local = self.local(branch)?.ok_or_else(|| Error::NoStoredModel { branch: branch.to_string() })?;
        let now = self.services.now_millis();
        let Some(remote) = self.store.remote() else {
            self.store.delete(branch, &local.revision, now)?;
            return Ok(Deletion::LocalOnly);
        };
        let before = remote.working_state(branch)?;
        if !before.conflicts.is_empty() {
            return Err(Error::UnresolvedConflicts { branch: branch.to_string(), count: before.conflicts.len() });
        }
        // A model that was never pulled or pushed says nothing about what is on the remote: a
        // tombstone against the remote's current model would delete a teammate's work.
        let Some(pulled) = before.pulled.clone() else {
            self.store.delete(branch, &local.revision, now)?;
            return Ok(Deletion::LocalOnly);
        };
        let tombstoned = WorkingState { pulled: Some(pulled), conflicts: Vec::new(), tombstone: true };
        remote.set_working_state(branch, &before, &tombstoned)?;
        if let Err(failed) = self.store.delete(branch, &local.revision, now) {
            remote.set_working_state(branch, &tombstoned, &before)?;
            return Err(failed);
        }
        Ok(Deletion::PushPending)
    }

    /// Marks every open conflict of `branch` resolved, for when the model was edited or imported
    /// to settle them, and returns how many there were.
    pub fn resolve(&self, branch: &BranchName) -> Result<usize, Error> {
        let remote = self.remote()?;
        let before = remote.working_state(branch)?;
        let count = before.conflicts.len();
        remote.set_working_state(branch, &before, &WorkingState { conflicts: Vec::new(), ..before.clone() })?;
        Ok(count)
    }

    /// Every open conflict, by branch. Offline: the remote's side is as of the last fetch.
    pub fn open_conflicts(&self) -> Result<Vec<BranchConflicts>, Error> {
        let remote = self.remote()?;
        let mut open = Vec::new();
        for branch in self.all_branches(remote)? {
            let state = remote.working_state(&branch)?;
            if state.conflicts.is_empty() {
                continue;
            }
            let (ours, theirs) = (self.local(&branch)?, remote.read_remote(&branch)?);
            let text = |model: &Option<StoredModel>, target: &ConflictTarget| {
                model.as_ref().and_then(|model| model.files.get(&file_of(target)).cloned())
            };
            let conflicts = state.conflicts.into_iter().map(|conflict| OpenConflict {
                ours: text(&ours, &conflict.target),
                theirs: text(&theirs, &conflict.target),
                conflict,
            });
            let conflicts = conflicts.collect();
            open.push(BranchConflicts { branch, remote: theirs.map(|model| model.content), conflicts });
        }
        Ok(open)
    }

    /// Settles one open conflict of `branch` with the value of the side `keep` names; the others stay
    /// open. Offline. `seen` is the remote's model the choice was made from
    /// (`BranchConflicts::remote`): fails with `ConflictMoved` when a fetch brought another since.
    /// Also fails with `ConflictNotOpen`, with `ConflictStillNeeded` when the remote's side cannot be
    /// taken by itself, and like any write when the model or the bookkeeping changed meanwhile;
    /// settling again is safe then.
    pub fn settle(
        &self,
        branch: &BranchName,
        target: &ConflictTarget,
        keep: Keep,
        seen: Option<&ContentId>,
    ) -> Result<(), Error> {
        let remote = self.remote()?;
        let state = remote.working_state(branch)?;
        let mut settled = state.clone();
        settled.conflicts.retain(|open| open.target != *target);
        let Some(conflict) = state.conflicts.iter().find(|open| open.target == *target) else {
            return Err(Error::ConflictNotOpen { branch: branch.to_string(), target: target.to_string() });
        };
        let theirs = remote.read_remote(branch)?;
        if theirs.as_ref().map(|model| &model.content) != seen {
            return Err(Error::ConflictMoved { branch: branch.to_string() });
        }
        if keep == Keep::Theirs {
            let (Some(local), Some(theirs)) = (self.local(branch)?, theirs) else {
                return Err(Error::NoStoredModel { branch: branch.to_string() });
            };
            let taken = take_theirs(&local.files, &theirs.files, std::slice::from_ref(conflict))?;
            if !taken.unresolved.is_empty() {
                return Err(Error::ConflictStillNeeded { target: target.to_string() });
            }
            if taken.files == *theirs.files {
                // Both sides now name the same version, as after a pull that ends up there.
                remote.adopt(branch, Some(&local.revision))?;
                settled =
                    WorkingState { pulled: Some(pulled_of(&theirs, "the remote model")?), ..WorkingState::default() };
            } else if taken.files != *local.files {
                let ours = meta_of(&local, "the local model")?;
                let serial = ours.serial.max(meta_of(&theirs, "the remote model")?.serial).next()?;
                self.write_local(branch, &local, &taken.files, &StateMeta { serial, ..ours }, None)?;
            }
        }
        // Last, so that a model that could not be written leaves its conflict open.
        remote.set_working_state(branch, &state, &settled)
    }

    /// Clears the lock `id` whoever holds it. Fails with `LocksAtomic` for a store whose updates
    /// are atomic, so there is nothing to clear.
    pub fn force_unlock(&self, id: &LockId) -> Result<LockInfo, Error> {
        self.remote()?.force_unlock(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{ContentId, Lineage, Serial};

    fn model(content: &str, revision: u64) -> StoredModel {
        StoredModel {
            files: Default::default(),
            content: content.parse::<ContentId>().expect("content id"),
            revision: Revision::of_version(revision),
            meta: Some(StateMeta {
                lineage: "0123456789abcdef0123456789abcdef".parse::<Lineage>().expect("lineage"),
                serial: Serial::FIRST,
                describes: Vec::new(),
            }),
        }
    }

    fn state(content: &str, revision: u64, tombstone: bool) -> WorkingState {
        let pulled = Pulled {
            revision: Revision::of_version(revision),
            content: content.parse().expect("content id"),
            serial: Serial::FIRST,
        };
        WorkingState { pulled: Some(pulled), conflicts: Vec::new(), tombstone }
    }

    #[test]
    fn test_classify_sync_states() {
        let none = WorkingState::default();
        let table = [
            ("nothing anywhere", None, None, none.clone(), SyncState::NotStored),
            ("local only", Some(model("a", 1)), None, none.clone(), SyncState::LocalOnly),
            ("remote only", None, Some(model("a", 1)), none.clone(), SyncState::RemoteOnly),
            ("same content", Some(model("a", 1)), Some(model("a", 2)), none.clone(), SyncState::InSync),
            ("never matched, differ", Some(model("a", 1)), Some(model("b", 2)), none, SyncState::Diverged),
            ("local edited", Some(model("b", 2)), Some(model("a", 1)), state("a", 1, false), SyncState::Ahead),
            ("remote edited", Some(model("a", 1)), Some(model("b", 2)), state("a", 1, false), SyncState::Behind),
            ("both edited", Some(model("c", 3)), Some(model("b", 2)), state("a", 1, false), SyncState::Diverged),
            ("remote deleted, local clean", Some(model("a", 1)), None, state("a", 1, false), SyncState::Behind),
            ("remote deleted, local edited", Some(model("b", 2)), None, state("a", 1, false), SyncState::Diverged),
            ("deleted here, remote same", None, Some(model("a", 1)), state("a", 1, true), SyncState::Ahead),
            ("deleted here, remote moved", None, Some(model("b", 2)), state("a", 1, true), SyncState::Diverged),
        ];
        for (name, local, remote, state, expected) in table {
            assert_eq!(classify(local.as_ref(), remote.as_ref(), &state), expected, "{name}");
        }
    }
}
