//! A git-held model store's link to a remote.
//!
//! Fetching brings the remote's models into a namespace of their own (never the local models),
//! with the refspec spelled out on the command line, so the user's git configuration is neither
//! read for refspecs nor changed. A push names the exact commit and guards its ref with a lease
//! on the value the remote was last seen to hold, so a teammate's push in between is refused
//! rather than overwritten. Locks are not needed: the lease is the lock (`LockMode::Atomic`).
//!
//! The per-branch working state lives in the repository that holds the models, as a commit at
//! `refs/cel/state/<branch>` whose tree is one sorted-key JSON file. It is local: no refspec
//! of cel fetches or pushes it.

use std::collections::BTreeMap;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::git_models::GitModelStore;
use super::layer_merge::{RecordMerge, merge_records};
use super::layers::{LayerRecord, record_at, write_record_commit};
use super::model_store::ModelStore;
use super::remote::{
    DivergedReason, Fetched, PushReceipt, RecordNote, RecordStanding, RecordsAdvance, RecordsReceipt, RemoteState,
    layer_of,
};
use super::types::{
    BranchName, ConflictChange, ConflictTarget, ContentId, ElementConflict, LockId, LockInfo, LockMode, LockRequest,
    Pulled, Revision, Serial, StoredModel, WorkingState,
};
use crate::config::NarrationLimits;
use crate::error::Error;
use crate::namespace::{
    CEL_DRAFTS_PREFIX, CEL_LAYERS_PREFIX, CEL_STATE_PREFIX, remote_drafts_prefix, remote_layers_prefix,
    remote_models_prefix,
};
use crate::narration::MergeNote;
use crate::repo::{GitRepo, RefEdit, RefSwap, TreeHash, TreeKind};

const STATE_FILE: &str = "state.json";
const STATE_VERSION: u32 = 1;
/// Working state is a few conflict lines; anything bigger was not written by cel.
const MAX_STATE_BYTES: usize = 1 << 20;
const MAX_CONFLICTS: usize = 10_000;
const MAX_TARGET_LEN: usize = 512;
/// State is local and never shared, so its commits carry no real time: the same state is the same
/// commit.
const STATE_COMMIT_MS: u64 = 0;

/// Where a store's remote is and where its models are fetched to.
#[derive(Clone, Debug)]
pub(super) struct GitRemote {
    /// The remote's name in the repository that holds the models.
    name: String,
    /// Fetched copies of the remote's models are the refs `<tracking><branch>`.
    tracking: String,
}

impl GitRemote {
    /// The remote `name` of the project's repository, models fetched under `refs/cel/remotes`.
    pub(super) fn named(name: &str) -> Self {
        Self { name: name.to_owned(), tracking: remote_models_prefix(name) }
    }

    /// A sidecar clone's `origin`, whose branches are fetched as remote-tracking branches.
    pub(super) fn origin_branches() -> Self {
        Self { name: "origin".to_owned(), tracking: "refs/remotes/origin/".to_owned() }
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    /// Each kind of layer record, as its local prefix and the prefix its fetched copies from this
    /// remote land under.
    fn record_prefixes(&self) -> [(&'static str, String); 2] {
        [(CEL_LAYERS_PREFIX, remote_layers_prefix(&self.name)), (CEL_DRAFTS_PREFIX, remote_drafts_prefix(&self.name))]
    }

    fn tracking_ref(&self, branch: &BranchName) -> String {
        format!("{}{branch}", self.tracking)
    }
}

/// A layer or draft record as the local repository and the last fetch hold it.
struct Record {
    /// `layers/<name>` or `drafts/<name>`.
    name: String,
    local_ref: String,
    tracking_ref: String,
    local: Option<String>,
    tracking: Option<String>,
}

impl Record {
    /// The layer's name: `plan` for `layers/plan`.
    fn layer(&self) -> &str {
        layer_of(&self.name)
    }
}

/// What became of a record both sides changed.
enum Combined {
    Merged(Vec<RecordNote>),
    /// The local ref moved to the fetched record, which already held the whole result.
    Advanced(Vec<RecordNote>),
    /// A write landed on the local ref meanwhile; the next tick starts again from what is there.
    Skipped,
    Left(DivergedReason),
}

/// A record picked for sending, with the local commit it sends.
type Outgoing = (Record, String);

/// How a record's local commit relates to the commit last fetched for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Standing {
    Same,
    /// Never seen on the remote.
    New,
    /// Descends from what the remote has: it can be sent.
    Ahead,
    /// What the remote has descends from the local one: the local ref can fast-forward.
    Behind,
    /// Each side has commits the other lacks.
    Diverged,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConflictWire {
    ours: String,
    target: String,
    theirs: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PulledWire {
    content: String,
    revision: String,
    serial: u64,
}

/// Fields stay in alphabetical order: that is what makes the file's keys sorted.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StateWire {
    conflicts: Vec<ConflictWire>,
    pulled: Option<PulledWire>,
    tombstone: bool,
    version: u32,
}

fn state_to_wire(state: &WorkingState) -> StateWire {
    StateWire {
        conflicts: state
            .conflicts
            .iter()
            .map(|c| ConflictWire {
                ours: c.ours.to_string(),
                target: c.target.to_string(),
                theirs: c.theirs.to_string(),
            })
            .collect(),
        pulled: state.pulled.as_ref().map(|p| PulledWire {
            content: p.content.to_string(),
            revision: p.revision.to_string(),
            serial: p.serial.get(),
        }),
        tombstone: state.tombstone,
        version: STATE_VERSION,
    }
}

/// Reads untrusted state: whoever can write the repository wrote it.
fn state_from_wire(branch: &BranchName, wire: StateWire) -> Result<WorkingState, Error> {
    let bad = |reason: String| Error::InvalidWorkingState { branch: branch.to_string(), reason };
    if wire.version != STATE_VERSION {
        return Err(bad(format!("version {} is not supported", wire.version)));
    }
    if wire.conflicts.len() > MAX_CONFLICTS {
        return Err(bad(format!("more than {MAX_CONFLICTS} conflicts")));
    }
    let mut conflicts = Vec::with_capacity(wire.conflicts.len());
    for c in wire.conflicts {
        if c.target.is_empty() || c.target.len() > MAX_TARGET_LEN || c.target.chars().any(char::is_control) {
            return Err(bad("a conflict target is empty, too long or has control characters".to_owned()));
        }
        conflicts.push(ElementConflict {
            target: c.target.parse::<ConflictTarget>().map_err(|e| bad(e.to_string()))?,
            ours: ConflictChange::from_str(&c.ours).map_err(|e| bad(e.to_string()))?,
            theirs: ConflictChange::from_str(&c.theirs).map_err(|e| bad(e.to_string()))?,
        });
    }
    let pulled = wire
        .pulled
        .map(|p| -> Result<Pulled, Error> {
            Ok(Pulled {
                revision: Revision::from_str(&p.revision)?,
                content: ContentId::from_str(&p.content)?,
                serial: Serial::new(p.serial)?,
            })
        })
        .transpose()
        .map_err(|e| bad(e.to_string()))?;
    Ok(WorkingState { pulled, conflicts, tombstone: wire.tombstone })
}

/// `state` as the text of a state file: one JSON line.
pub(super) fn working_state_to_text(branch: &BranchName, state: &WorkingState) -> Result<String, Error> {
    let mut text = serde_json::to_string(&state_to_wire(state))
        .map_err(|e| Error::InvalidWorkingState { branch: branch.to_string(), reason: e.to_string() })?;
    text.push('\n');
    Ok(text)
}

/// The state a state file's `text` holds. The text is untrusted.
pub(super) fn working_state_from_text(branch: &BranchName, text: &str) -> Result<WorkingState, Error> {
    let wire: StateWire = serde_json::from_str(text)
        .map_err(|e| Error::InvalidWorkingState { branch: branch.to_string(), reason: e.to_string() })?;
    state_from_wire(branch, wire)
}

impl GitModelStore {
    fn remote_config(&self) -> Result<&GitRemote, Error> {
        self.remote.as_ref().ok_or_else(|| Error::NoRemote { backend: self.backend().to_string() })
    }

    fn state_ref(branch: &BranchName) -> String {
        format!("{CEL_STATE_PREFIX}{branch}")
    }

    /// The commit the state ref of `branch` points at and the state it holds (the default when
    /// there is no ref).
    fn read_state(models: &GitRepo, branch: &BranchName) -> Result<(Option<String>, WorkingState), Error> {
        let Some(commit) = models.ref_commit(&Self::state_ref(branch))? else {
            return Ok((None, WorkingState::default()));
        };
        let bad = |reason: &str| Error::InvalidWorkingState { branch: branch.to_string(), reason: reason.to_owned() };
        let bytes = models
            .read_blobs(&commit, &[STATE_FILE.to_owned()])?
            .remove(STATE_FILE)
            .flatten()
            .ok_or_else(|| bad("the state commit holds no state file"))?;
        if bytes.len() > MAX_STATE_BYTES {
            return Err(bad("the state file is too large"));
        }
        let wire: StateWire = serde_json::from_slice(&bytes).map_err(|e| bad(&e.to_string()))?;
        Ok((Some(commit), state_from_wire(branch, wire)?))
    }

    /// The commit named `revision` when it is a commit object of this repository.
    fn known_commit(models: &GitRepo, revision: &Revision) -> Result<Option<String>, Error> {
        let commit = revision.as_str();
        if commit.parse::<TreeHash>().is_err() || !models.commit_exists(commit)? {
            return Ok(None);
        }
        Ok(Some(commit.to_owned()))
    }

    /// Every layer and draft record, local and fetched, by what each side holds.
    fn records(&self, models: &GitRepo, remote: &GitRemote) -> Result<Vec<Record>, Error> {
        let prefixes = remote.record_prefixes();
        let asked: Vec<&str> = prefixes.iter().flat_map(|(local, tracking)| [*local, tracking.as_str()]).collect();
        let mut found: BTreeMap<(usize, String), Record> = BTreeMap::new();
        for (reference, commit) in models.refs_under(&asked)? {
            for (kind, (local, tracking)) in prefixes.iter().enumerate() {
                let (name, is_local) = match (reference.strip_prefix(local), reference.strip_prefix(tracking.as_str()))
                {
                    (Some(name), _) => (name, true),
                    (_, Some(name)) => (name, false),
                    _ => continue,
                };
                let record = found.entry((kind, name.to_owned())).or_insert_with(|| Record {
                    name: format!("{}{name}", local.strip_prefix("refs/cel/").unwrap_or(local)),
                    local_ref: format!("{local}{name}"),
                    tracking_ref: format!("{tracking}{name}"),
                    local: None,
                    tracking: None,
                });
                if is_local {
                    record.local = Some(commit.clone());
                } else {
                    record.tracking = Some(commit.clone());
                }
            }
        }
        Ok(found.into_values().collect())
    }

    /// Where `record`'s local copy stands against the fetched one; `None` when there is no local
    /// copy to send.
    fn standing(models: &GitRepo, record: &Record) -> Result<Option<Standing>, Error> {
        let Some(local) = record.local.as_deref() else {
            return Ok(None);
        };
        Ok(Some(match record.tracking.as_deref() {
            None => Standing::New,
            Some(seen) if seen == local => Standing::Same,
            Some(seen) if models.is_ancestor(seen, local)? => Standing::Ahead,
            Some(seen) if models.is_ancestor(local, seen)? => Standing::Behind,
            Some(_) => Standing::Diverged,
        }))
    }

    /// The records whose local copy the remote can take: new or ahead of what was fetched.
    fn records_to_send(&self, models: &GitRepo, remote: &GitRemote) -> Result<Vec<Outgoing>, Error> {
        let mut sent = Vec::new();
        for record in self.records(models, remote)? {
            if let Some(Standing::New | Standing::Ahead) = Self::standing(models, &record)? {
                let tip = record.local.clone().ok_or_else(|| Error::InvalidStoreValue {
                    kind: "layer record",
                    value: record.name.clone(),
                    reason: "a record that is sent has a local commit",
                })?;
                sent.push((record, tip));
            }
        }
        Ok(sent)
    }

    /// Combines the diverged `record`. Fails only on errors of the repository, never on a record
    /// that cannot be read.
    fn merge_diverged(
        models: &GitRepo,
        record: &Record,
        local: &str,
        theirs: &str,
        limits: &NarrationLimits,
    ) -> Result<Combined, Error> {
        let layer = record.layer();
        let read =
            |commit: &str| record_at(models, layer, commit).map_err(|e| DivergedReason::Unreadable(e.to_string()));
        let (ours, theirs_record) = match (read(local), read(theirs)) {
            (Ok(Some(ours)), Ok(Some(theirs_record))) => (ours, theirs_record),
            (Err(reason), _) | (_, Err(reason)) => return Ok(Combined::Left(reason)),
            (Ok(None), _) | (_, Ok(None)) => return Ok(Combined::Left(DivergedReason::RemovedOnOneSide)),
        };
        // With no common version every difference counts as a change on both sides, which only
        // makes the merge more cautious. A common version that cannot be read is not the same: it
        // would make an unchanged side look changed, so the record is left as it is.
        let base: Option<LayerRecord> = match models.merge_base(local, theirs)? {
            Some(commit) => match read(&commit) {
                Ok(base) => base,
                Err(reason) => return Ok(Combined::Left(reason)),
            },
            None => None,
        };
        let (merged, notes) = match merge_records(base.as_ref(), &ours, &theirs_record, limits) {
            RecordMerge::TakeTheirs { notes } => {
                let edit = RefEdit::Set { refname: &record.local_ref, new: theirs, expected: Some(local) };
                if models.transact(&[edit])? != RefSwap::Done {
                    return Ok(Combined::Skipped);
                }
                return Ok(Combined::Advanced(Self::record_notes(record, notes)));
            }
            RecordMerge::KeepOurs { notes } => (ours, notes),
            RecordMerge::Merged { record, notes } => (*record, notes),
            RecordMerge::Unmergeable { reason } => return Ok(Combined::Left(DivergedReason::Unmergeable(reason))),
        };
        // Sorted, so two stores merging the same pair write the same commit.
        let mut parents = [local, theirs];
        parents.sort_unstable();
        let commit = write_record_commit(models, &merged, &parents)?;
        let edit = RefEdit::Set { refname: &record.local_ref, new: &commit, expected: Some(local) };
        if models.transact(&[edit])? != RefSwap::Done {
            return Ok(Combined::Skipped);
        }
        Ok(Combined::Merged(Self::record_notes(record, notes)))
    }

    fn record_notes(record: &Record, notes: Vec<MergeNote>) -> Vec<RecordNote> {
        notes.into_iter().map(|note| RecordNote { record: record.name.clone(), note }).collect()
    }

    /// Brings one record level with its fetched copy, noting what happened in `done`.
    fn advance_record(
        models: &GitRepo,
        record: &Record,
        limits: &NarrationLimits,
        done: &mut RecordsAdvance,
    ) -> Result<(), Error> {
        match (Self::standing(models, record)?, record.local.as_deref(), record.tracking.as_deref()) {
            (Some(Standing::Behind), Some(local), Some(seen)) => {
                let edit = RefEdit::Set { refname: &record.local_ref, new: seen, expected: Some(local) };
                // Losing the swap means a local write moved the record meanwhile: it is ahead of
                // what was fetched now, and the next push sends it.
                if models.transact(&[edit])? == RefSwap::Done {
                    done.advanced.push(record.name.clone());
                }
            }
            (Some(Standing::Diverged), Some(local), Some(seen)) => {
                match Self::merge_diverged(models, record, local, seen, limits)? {
                    Combined::Merged(notes) => {
                        done.notes.extend(notes);
                        done.merged.push(record.name.clone());
                    }
                    Combined::Advanced(notes) => {
                        done.notes.extend(notes);
                        done.advanced.push(record.name.clone());
                    }
                    Combined::Skipped => {}
                    Combined::Left(reason) => done.diverged.push((record.name.clone(), reason)),
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Moves the tracking refs of `sent` to what was pushed and returns their names. A failure to
    /// do so is a warning: the push has landed, and the next fetch brings the tracking refs right.
    fn note_sent(models: &GitRepo, sent: &[Outgoing], warnings: &mut Vec<String>) -> Vec<String> {
        for (record, tip) in sent {
            let edit = RefEdit::Set { refname: &record.tracking_ref, new: tip, expected: record.tracking.as_deref() };
            if let Err(failed) = models.transact(&[edit]) {
                warnings
                    .push(format!("the push landed but the tracking ref of {} was not updated: {failed}", record.name));
            }
        }
        sent.iter().map(|(record, _)| record.name.clone()).collect()
    }

    fn set_tracking(&self, models: &GitRepo, branch: &BranchName, commit: Option<&str>) -> Result<(), Error> {
        let refname = self.remote_config()?.tracking_ref(branch);
        let current = models.ref_commit(&refname)?;
        let edit = match (commit, current.as_deref()) {
            (Some(new), expected) => RefEdit::Set { refname: &refname, new, expected },
            (None, Some(expected)) => RefEdit::Delete { refname: &refname, expected },
            (None, None) => return Ok(()),
        };
        match models.transact(&[edit])? {
            RefSwap::Done => Ok(()),
            RefSwap::Conflict => Err(Error::StaleModel { branch: branch.to_string() }),
        }
    }
}

impl RemoteState for GitModelStore {
    fn lock_mode(&self) -> LockMode {
        LockMode::Atomic
    }

    fn fetch(&self) -> Result<Fetched, Error> {
        let remote = self.remote_config()?;
        let models = self.models.ensure()?;
        let seen = self.records(&models, remote)?;
        let mut refspecs = vec![format!("+{}*:{}*", self.prefix, remote.tracking)];
        refspecs.extend(remote.record_prefixes().map(|(local, tracking)| format!("+{local}*:{tracking}*")));
        models.fetch_refspecs(&remote.name, &refspecs)?;
        // A record the remote dropped since the last fetch is not sent again when this side did
        // not touch it since; one this side advanced is news and goes back as a new record.
        let now = self.records(&models, remote)?;
        for gone in seen.iter().filter(|record| record.tracking.is_some() && record.local == record.tracking) {
            let dropped =
                now.iter().any(|record| record.tracking_ref == gone.tracking_ref && record.tracking.is_none());
            if let (true, Some(expected)) = (dropped, gone.local.as_deref()) {
                models.transact(&[RefEdit::Delete { refname: &gone.local_ref, expected }])?;
            }
        }
        let held_before: BTreeMap<&str, &str> = seen
            .iter()
            .filter_map(|record| Some((record.tracking_ref.as_str(), record.tracking.as_deref()?)))
            .collect();
        let records_moved = now
            .iter()
            .filter(|record| record.local.is_none())
            .filter(|record| {
                record
                    .tracking
                    .as_deref()
                    .is_some_and(|commit| held_before.get(record.tracking_ref.as_str()) != Some(&commit))
            })
            .map(|record| record.name.clone())
            .collect();
        Ok(Fetched { records_moved })
    }

    fn read_remote(&self, branch: &BranchName) -> Result<Option<StoredModel>, Error> {
        let remote = self.remote_config()?;
        let Some(models) = self.models.existing()? else {
            return Ok(None);
        };
        match models.ref_commit(&remote.tracking_ref(branch))? {
            Some(commit) => self.model_at_commit(&models, &commit).map(Some),
            None => Ok(None),
        }
    }

    fn read_remote_at(&self, _branch: &BranchName, revision: &Revision) -> Result<Option<StoredModel>, Error> {
        self.remote_config()?;
        let Some(models) = self.models.existing()? else {
            return Ok(None);
        };
        match Self::known_commit(&models, revision)? {
            Some(commit) => self.model_at_commit(&models, &commit).map(Some),
            None => Ok(None),
        }
    }

    fn adopt(&self, branch: &BranchName, expected: Option<&Revision>) -> Result<Revision, Error> {
        let remote = self.remote_config()?;
        let models = self.models.ensure()?;
        let commit = models
            .ref_commit(&remote.tracking_ref(branch))?
            .ok_or_else(|| Error::NoStoredModel { branch: branch.to_string() })?;
        if expected.is_none() {
            self.check_no_clash(&models, branch)?;
        }
        let refname = self.ref_name(branch);
        let edit = RefEdit::Set { refname: &refname, new: &commit, expected: expected.map(Revision::as_str) };
        match models.transact(&[edit])? {
            RefSwap::Done => Revision::from_str(&commit),
            RefSwap::Conflict if expected.is_none() => Err(Error::ModelExists(branch.to_string())),
            RefSwap::Conflict => Err(Error::StaleModel { branch: branch.to_string() }),
        }
    }

    fn remote_branches(&self) -> Result<Vec<BranchName>, Error> {
        let remote = self.remote_config()?;
        let Some(models) = self.models.existing()? else {
            return Ok(Vec::new());
        };
        let mut found: Vec<BranchName> = models
            .refs_under(&[remote.tracking.as_str()])?
            .iter()
            .filter_map(|(reference, _)| BranchName::new(reference.strip_prefix(remote.tracking.as_str())?).ok())
            .collect();
        found.sort();
        Ok(found)
    }

    fn push(
        &self,
        branch: &BranchName,
        local: &StoredModel,
        expected: Option<&Revision>,
    ) -> Result<PushReceipt, Error> {
        let remote = self.remote_config()?;
        let models = self.models.existing()?.ok_or_else(|| Error::NoStoredModel { branch: branch.to_string() })?;
        let commit = Self::known_commit(&models, &local.revision)?
            .ok_or_else(|| Error::NoStoredModel { branch: branch.to_string() })?;
        let remote_ref = self.ref_name(branch);
        let mut refspecs = vec![format!("{commit}:{remote_ref}")];
        let mut leases = vec![(remote_ref.as_str(), expected.map(Revision::as_str))];
        let sent = self.records_to_send(&models, remote)?;
        for (record, tip) in &sent {
            refspecs.push(format!("{tip}:{}", record.local_ref));
            leases.push((record.local_ref.as_str(), record.tracking.as_deref()));
        }
        models.push_refspecs(&remote.name, &leases, &refspecs)?;
        // The push has landed: failing to note it locally must not read as a failed push. The next
        // fetch brings the tracking refs right.
        let mut warnings = Vec::new();
        if let Err(failed) = self.set_tracking(&models, branch, Some(&commit)) {
            warnings.push(format!("the push landed but its tracking ref of {branch} was not updated: {failed}"));
        }
        let records_pushed = Self::note_sent(&models, &sent, &mut warnings);
        Ok(PushReceipt { revision: local.revision.clone(), records_pushed, warnings })
    }

    fn push_records(&self) -> Result<RecordsReceipt, Error> {
        let remote = self.remote_config()?;
        let Some(models) = self.models.existing()? else {
            return Ok(RecordsReceipt::default());
        };
        let sent = self.records_to_send(&models, remote)?;
        if sent.is_empty() {
            return Ok(RecordsReceipt::default());
        }
        let refspecs: Vec<String> = sent.iter().map(|(record, tip)| format!("{tip}:{}", record.local_ref)).collect();
        let leases: Vec<(&str, Option<&str>)> =
            sent.iter().map(|(record, _)| (record.local_ref.as_str(), record.tracking.as_deref())).collect();
        models.push_refspecs(&remote.name, &leases, &refspecs)?;
        let mut warnings = Vec::new();
        let pushed = Self::note_sent(&models, &sent, &mut warnings);
        Ok(RecordsReceipt { pushed, warnings })
    }

    fn advance_records(&self, limits: &NarrationLimits) -> Result<RecordsAdvance, Error> {
        let remote = self.remote_config()?;
        let Some(models) = self.models.existing()? else {
            return Ok(RecordsAdvance::default());
        };
        let mut done = RecordsAdvance::default();
        for record in self.records(&models, remote)? {
            // One record the repository cannot answer for is reported, never the whole advance.
            if let Err(failed) = Self::advance_record(&models, &record, limits, &mut done) {
                done.diverged.push((record.name, DivergedReason::Failed(failed.to_string())));
            }
        }
        Ok(done)
    }

    fn record_standing(&self) -> Result<RecordStanding, Error> {
        let remote = self.remote_config()?;
        let Some(models) = self.models.existing()? else {
            return Ok(RecordStanding::default());
        };
        let mut standing = RecordStanding::default();
        for record in self.records(&models, remote)? {
            match Self::standing(&models, &record)? {
                Some(Standing::New | Standing::Ahead) => standing.ahead.push(record.name),
                Some(Standing::Behind) => standing.behind.push(record.name),
                Some(Standing::Diverged) => standing.diverged.push(record.name),
                Some(Standing::Same) | None => {}
            }
        }
        Ok(standing)
    }

    fn push_delete(&self, branch: &BranchName, expected: &Revision) -> Result<(), Error> {
        let remote = self.remote_config()?;
        let models = self.models.ensure()?;
        let remote_ref = self.ref_name(branch);
        models.push_refspecs(&remote.name, &[(&remote_ref, Some(expected.as_str()))], &[format!(":{remote_ref}")])?;
        self.set_tracking(&models, branch, None)
    }

    fn working_state(&self, branch: &BranchName) -> Result<WorkingState, Error> {
        let Some(models) = self.models.existing()? else {
            return Ok(WorkingState::default());
        };
        Self::read_state(&models, branch).map(|(_, state)| state)
    }

    fn set_working_state(
        &self,
        branch: &BranchName,
        expected: &WorkingState,
        state: &WorkingState,
    ) -> Result<(), Error> {
        let models = self.models.ensure()?;
        let refname = Self::state_ref(branch);
        let (current, held) = Self::read_state(&models, branch)?;
        let changed = || Error::WorkingStateChanged { branch: branch.to_string() };
        if held != *expected {
            return Err(changed());
        }
        if *state == WorkingState::default() {
            let Some(expected) = current.as_deref() else {
                return Ok(());
            };
            return match models.transact(&[RefEdit::Delete { refname: &refname, expected }])? {
                RefSwap::Done => Ok(()),
                RefSwap::Conflict => Err(changed()),
            };
        }
        let text = working_state_to_text(branch, state)?;
        let blob = models.write_blob(text.as_bytes())?;
        let tree = models.write_tree(&[(STATE_FILE, TreeKind::Blob, &blob)])?;
        let commit = models.write_commit(&tree, &[], STATE_COMMIT_MS, &format!("cel state {branch}"))?;
        match models.transact(&[RefEdit::Set { refname: &refname, new: &commit, expected: current.as_deref() }])? {
            RefSwap::Done => Ok(()),
            RefSwap::Conflict => Err(changed()),
        }
    }

    fn acquire(&self, _request: &LockRequest<'_>) -> Result<Option<LockInfo>, Error> {
        self.remote_config()?;
        Ok(None)
    }

    fn release(&self, _held: &LockInfo) -> Result<(), Error> {
        self.remote_config()?;
        Ok(())
    }

    fn current_lock(&self, _branch: &BranchName) -> Result<Option<LockInfo>, Error> {
        self.remote_config()?;
        Ok(None)
    }

    fn force_unlock(&self, _id: &LockId) -> Result<LockInfo, Error> {
        Err(Error::LocksAtomic { backend: self.backend().to_string() })
    }
}

#[cfg(test)]
mod tests {
    use cel_core::{Diff, Id, LifecycleState};

    use super::*;
    use crate::config::{AppConfig, RepoConfig};
    use crate::namespace::CEL_DRAFTS_PREFIX;
    use crate::narration::{Anchor, Annotation, AnnotationKind, AnnotationSeverity, AnnotationStatus, Narration};
    use crate::store::layers::LayerOrigin;

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().expect("git runs");
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).expect("utf8").trim().to_owned()
    }

    fn scratch_repo(dir: &std::path::Path) -> GitRepo {
        git(dir, &["init", "-q", "-b", "main"]);
        GitRepo::new(dir, &AppConfig::default(), &RepoConfig::default()).expect("repo")
    }

    fn narrated(id: &str, created_at: u64) -> LayerRecord {
        let annotation = Annotation {
            id: Id::new(id).expect("id"),
            anchor: Anchor::Layer,
            kind: AnnotationKind::Note,
            severity: AnnotationSeverity::Info,
            status: AnnotationStatus::Open,
            status_by: None,
            text: id.to_owned(),
            author: "dev".to_owned(),
            created_at,
            updated_at: created_at,
        };
        LayerRecord {
            name: "plan".to_owned(),
            origin: LayerOrigin::Draft,
            state: LifecycleState::Drafting,
            changes: Diff::new(),
            spec: None,
            spec_base: None,
            created_at: 1,
            updated_at: created_at,
            narration: Narration { description: None, annotations: vec![annotation] },
            version: 1,
        }
    }

    fn record_of(local: &str, tracking: &str) -> Record {
        Record {
            name: "drafts/plan".to_owned(),
            local_ref: format!("{CEL_DRAFTS_PREFIX}plan"),
            tracking_ref: "refs/cel/remotes/origin/drafts/plan".to_owned(),
            local: Some(local.to_owned()),
            tracking: Some(tracking.to_owned()),
        }
    }

    #[test]
    fn test_merge_diverged_skips_a_record_whose_local_ref_moved_meanwhile() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = scratch_repo(dir.path());
        let read = write_record_commit(&repo, &narrated("a1", 10), &[]).expect("ours");
        let theirs = write_record_commit(&repo, &narrated("b1", 20), &[]).expect("theirs");
        let moved = write_record_commit(&repo, &narrated("a2", 30), &[]).expect("moved");
        let record = record_of(&read, &theirs);
        let set = |new: &str, expected: Option<&str>| {
            let edit = RefEdit::Set { refname: &record.local_ref, new, expected };
            assert_eq!(repo.transact(&[edit]).expect("transact"), RefSwap::Done);
        };
        set(&read, None);
        set(&moved, Some(&read));

        let limits = NarrationLimits::default();
        let combined = GitModelStore::merge_diverged(&repo, &record, &read, &theirs, &limits).expect("merge");
        assert!(matches!(combined, Combined::Skipped));
        assert_eq!(repo.ref_commit(&record.local_ref).expect("ref"), Some(moved), "the local write stands");
    }

    #[test]
    fn test_merge_diverged_writes_a_merge_commit_with_both_parents_in_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = scratch_repo(dir.path());
        let ours = write_record_commit(&repo, &narrated("a1", 10), &[]).expect("ours");
        let theirs = write_record_commit(&repo, &narrated("b1", 20), &[]).expect("theirs");
        let record = record_of(&ours, &theirs);
        let edit = RefEdit::Set { refname: &record.local_ref, new: &ours, expected: None };
        assert_eq!(repo.transact(&[edit]).expect("transact"), RefSwap::Done);

        let limits = NarrationLimits::default();
        let combined = GitModelStore::merge_diverged(&repo, &record, &ours, &theirs, &limits).expect("merge");
        assert!(matches!(combined, Combined::Merged(notes) if notes.is_empty()));
        let tip = repo.ref_commit(&record.local_ref).expect("ref").expect("merged");
        let mut parents = [ours.as_str(), theirs.as_str()];
        parents.sort_unstable();
        let line = git(dir.path(), &["rev-list", "--parents", "-n", "1", &tip]);
        assert_eq!(line, format!("{tip} {} {}", parents[0], parents[1]));
    }

    #[test]
    fn test_merge_diverged_leaves_a_record_whose_common_version_is_unreadable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = scratch_repo(dir.path());
        let empty = repo.write_tree(&[]).expect("tree");
        let base = repo.write_commit(&empty, &[], 1, "not a record").expect("base");
        let ours = write_record_commit(&repo, &narrated("a1", 10), &[&base]).expect("ours");
        let theirs = write_record_commit(&repo, &narrated("b1", 20), &[&base]).expect("theirs");
        let record = record_of(&ours, &theirs);
        let edit = RefEdit::Set { refname: &record.local_ref, new: &ours, expected: None };
        assert_eq!(repo.transact(&[edit]).expect("transact"), RefSwap::Done);

        let limits = NarrationLimits::default();
        let combined = GitModelStore::merge_diverged(&repo, &record, &ours, &theirs, &limits).expect("merge");
        assert!(matches!(combined, Combined::Left(DivergedReason::Unreadable(_))));
        assert_eq!(repo.ref_commit(&record.local_ref).expect("ref"), Some(ours), "nothing was written");
    }
}
