//! What a store with a remote offers beyond its local models: fetching, pushing, the remote's
//! locks, and the local bookkeeping that tells a pull what changed where.

use super::layer_merge::Unmergeable;
use super::types::{
    BranchName, Lineage, LockId, LockInfo, LockMode, LockRequest, Revision, Serial, StoredModel, WorkingState,
};
use crate::config::NarrationLimits;
use crate::error::Error;
use crate::narration::MergeNote;
use std::fmt;
use std::time::Duration;

use serde::Serialize;

/// How long an abandoned layer is kept before garbage collection may delete it, unless the caller
/// says otherwise: long enough for a closed pull request to be reopened and its layer looked at.
pub const DEFAULT_ABANDONED_LAYER_TTL: Duration = Duration::from_secs(14 * 24 * 60 * 60);

/// What `RemoteState::gc_abandoned_layers` deletes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayerGcConfig {
    /// A draft counts only when it was abandoned at least this long ago, by its `updated_at`.
    pub older_than: Duration,
}

impl Default for LayerGcConfig {
    fn default() -> Self {
        Self { older_than: DEFAULT_ABANDONED_LAYER_TTL }
    }
}

/// One layer a garbage collection deleted, or would delete when it was a dry run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GcLayer {
    pub name: String,
    /// Versions of the record removed.
    pub versions: usize,
    /// Spec objects removed; one still named by a record that stays is not counted.
    pub objects: usize,
}

/// What `RemoteState::gc_abandoned_layers` did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LayerGcReport {
    pub dry_run: bool,
    /// Layers deleted (or that would be), sorted by name.
    pub removed: Vec<GcLayer>,
    /// `(name, why)` for each layer whose deletion failed part way; a later run finishes it.
    pub failed: Vec<(String, String)>,
    /// `(name, why)` for each record that could not be read, so was left alone.
    pub unreadable: Vec<(String, String)>,
}

/// What a push left behind besides the model it sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushReceipt {
    /// The revision the remote gave the model.
    pub revision: Revision,
    /// Layer and draft records (`layers/<name>`, `drafts/<name>`) that went along with the model.
    pub records_pushed: Vec<String>,
    /// Things that went wrong after the push had landed and that the next fetch repairs.
    pub warnings: Vec<String>,
}

/// What `RemoteState::push_records` did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecordsReceipt {
    /// Records sent because the remote lacked them or was behind.
    pub pushed: Vec<String>,
    /// Things that went wrong after the push had landed and that the next fetch repairs.
    pub warnings: Vec<String>,
}

/// Why a record both sides advanced was left as each side has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DivergedReason {
    /// The two versions cannot be combined without a person choosing.
    Unmergeable(Unmergeable),
    /// One side removed the record and the other changed it.
    RemovedOnOneSide,
    /// A version of the record could not be read; carries what the read said.
    Unreadable(String),
    /// A branch layer of this store holds the name of a draft that exists only on the remote, so
    /// the draft cannot be brought in.
    NameTaken,
    /// Both sides changed a plan or a release in ways that do not combine; says which.
    PlanClash(String),
    /// The repository could not answer for the record; carries what it said. The record is left as
    /// it is and the next advance tries again.
    Failed(String),
}

impl fmt::Display for DivergedReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unmergeable(reason) => reason.fmt(f),
            Self::RemovedOnOneSide => f.write_str("one side removed it"),
            Self::Unreadable(reason) => write!(f, "a version could not be read: {reason}"),
            Self::NameTaken => f.write_str("a branch layer here has the name of the remote's draft"),
            Self::PlanClash(clash) => f.write_str(clash),
            Self::Failed(reason) => write!(f, "the repository failed on it: {reason}"),
        }
    }
}

/// What a fetch brought that no local ref mirrors.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fetched {
    /// Records (`layers/<name>` or `drafts/<name>`) held only as fetched copies, such as a
    /// teammate's draft, whose fetched version is new or moved in this fetch. A store that reads
    /// fetched copies in place (git) leaves them to `advance_records`; one that keeps its reads
    /// local (the object store) writes a draft it holds only as a fetched copy into its local
    /// records when it advances them, and lists that record in `RecordsAdvance::advanced`.
    pub records_moved: Vec<String>,
    /// Branches whose remote state could not be brought in because the store refused it (a damaged
    /// pointer, a missing or oversize object), each with why. Their previously fetched copy, if
    /// any, is still served; the other branches were fetched.
    pub branches_unfetched: Vec<(BranchName, String)>,
    /// Records (`layers/<name>` or `drafts/<name>`) whose newest version could not be fetched,
    /// each with why. The copy fetched before is still served; the other records were fetched.
    pub records_unfetched: Vec<(String, String)>,
}

/// Something a merge of record `record` decided that a person may want to know.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordNote {
    /// `layers/<name>` or `drafts/<name>`.
    pub record: String,
    pub note: MergeNote,
}

impl fmt::Display for RecordNote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", record_label(&self.record), self.note)
    }
}

/// What `RemoteState::advance_records` did. Record names are `layers/<name>` or `drafts/<name>`, and
/// `plans/<name>` or `releases/<name>` for a store that shares those.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecordsAdvance {
    /// Records fast-forwarded to the fetched version.
    pub advanced: Vec<String>,
    /// Records both sides changed that were combined; the result is ahead of the remote and the
    /// next push sends it.
    pub merged: Vec<String>,
    /// Records both sides changed that were left as each side has them, each with why.
    pub diverged: Vec<(String, DivergedReason)>,
    /// What the merges decided.
    pub notes: Vec<RecordNote>,
}

impl RecordsAdvance {
    /// The layers whose local record changed: fast-forwarded or merged.
    pub fn arrived_layers(&self) -> impl Iterator<Item = &str> {
        self.advanced.iter().chain(&self.merged).filter_map(|record| layer_of(record))
    }

    /// The plans that changed here.
    pub fn arrived_plans(&self) -> impl Iterator<Item = &str> {
        self.advanced.iter().chain(&self.merged).filter_map(|record| record.strip_prefix(PLAN_RECORDS))
    }

    /// The releases that changed here.
    pub fn arrived_releases(&self) -> impl Iterator<Item = &str> {
        self.advanced.iter().chain(&self.merged).filter_map(|record| record.strip_prefix(RELEASE_RECORDS))
    }
}

/// What the name of a plan starts with where records are named.
pub(super) const PLAN_RECORDS: &str = "plans/";
/// What the name of a release starts with where records are named.
pub(super) const RELEASE_RECORDS: &str = "releases/";

/// The layer a record name belongs to: `idea` for `layers/idea` and `drafts/idea`, `None` for a
/// plan or a release.
pub fn layer_of(record: &str) -> Option<&str> {
    record.strip_prefix("layers/").or_else(|| record.strip_prefix("drafts/"))
}

/// The record `record` as a sentence names it: `plan work`, `release v2`, or `layer record
/// drafts/idea`.
pub fn record_label(record: &str) -> String {
    if let Some(plan) = record.strip_prefix(PLAN_RECORDS) {
        return format!("plan {plan}");
    }
    if let Some(release) = record.strip_prefix(RELEASE_RECORDS) {
        return format!("release {release}");
    }
    format!("layer record {record}")
}

/// Where the local records stand against the last fetch, named as in `RecordsAdvance`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecordStanding {
    /// Never sent, or changed since: a push sends them.
    pub ahead: Vec<String>,
    /// The remote has newer versions: a pull brings them in.
    pub behind: Vec<String>,
    /// Both sides changed them: a pull merges them where it can.
    pub diverged: Vec<String>,
}

/// A store's link to the place its models are shared.
///
/// `read_remote` never touches the network: `fetch` brings the remote's models local, and it
/// serves what the last fetch (or push) saw. `read_remote_at` may ask the remote, so only a pull
/// calls it. Everything that does touch the network says so. Revisions in this interface are the remote's own: what `read_remote` reports,
/// what `push` returns and what `WorkingState` remembers.
pub trait RemoteState: Send + Sync {
    fn lock_mode(&self) -> LockMode;

    /// Brings the remote's models, and whatever travels with them, up to date locally.
    fn fetch(&self) -> Result<Fetched, Error>;

    /// The model the last fetch (or push) saw on the remote for `branch`; `None` when the remote
    /// has none.
    fn read_remote(&self, branch: &BranchName) -> Result<Option<StoredModel>, Error>;

    /// An older version of the remote's model, which a pull needs as the common ancestor of a
    /// merge. An online call: a backend that keeps its history remotely fetches it here, which is
    /// why only a pull calls it. `None` when it is gone (a backend that prunes history); the merge
    /// then has no base and treats every element only one side has as a conflict.
    fn read_remote_at(&self, branch: &BranchName, revision: &Revision) -> Result<Option<StoredModel>, Error>;

    /// Makes the local model of `branch` the very version `read_remote` sees, so local and remote
    /// name the same revision, if the local model still is at `expected` (`None`: there is none).
    /// Fails with `NoStoredModel` when the remote has none, `StaleModel` when the local model
    /// moved and `ModelExists` when `expected` is `None` and one appeared.
    fn adopt(&self, branch: &BranchName, expected: Option<&Revision>) -> Result<Revision, Error>;

    /// Whether the last fetch shows that the remote lost the model of `branch` it held at `serial`
    /// of `lineage`: it is missing without having been deleted by a client, or is back at an older
    /// serial. Always `false` for a remote that cannot tell a loss from a deletion.
    fn lost(&self, _branch: &BranchName, _lineage: &Lineage, _serial: Serial) -> Result<bool, Error> {
        Ok(false)
    }

    /// Branches the last fetch saw a model for, sorted.
    fn remote_branches(&self) -> Result<Vec<BranchName>, Error>;

    /// Makes the remote's model of `branch` a copy of `local`, if it still is at `expected`
    /// (`None`: it has none). Fails with
    /// `StalePush` when the remote moved, and with `PushRejected` when it refused for another
    /// reason. Whatever else travels with the model goes along.
    fn push(&self, branch: &BranchName, local: &StoredModel, expected: Option<&Revision>)
    -> Result<PushReceipt, Error>;

    /// Sends the layer and draft records that are ahead of what the last fetch saw, without a
    /// model: a model that is in sync can still have records the remote lacks. Nothing is sent
    /// (and the network not touched) when there are none; stores whose records do not travel with
    /// the model have nothing to send.
    fn push_records(&self) -> Result<RecordsReceipt, Error>;

    /// Brings the local layer and draft records level with the fetched ones: those behind are
    /// fast-forwarded, those both sides changed are merged where `limits` and the records allow,
    /// and the rest are left as they are, each with why. One record that cannot be brought in
    /// never stops the others. For stores whose records do not travel with the model, there is
    /// nothing to do.
    fn advance_records(&self, limits: &NarrationLimits) -> Result<RecordsAdvance, Error>;

    /// Where the local records stand against the last fetch. Offline.
    fn record_standing(&self) -> Result<RecordStanding, Error>;

    /// Deletes the remote's model of `branch` if it still is at `expected`. Fails with
    /// `StalePush` when the remote moved.
    fn push_delete(&self, branch: &BranchName, expected: &Revision) -> Result<(), Error>;

    /// The local bookkeeping of `branch`; the default (nothing pulled, no conflicts) when there is
    /// none. Whatever is stored is untrusted and checked on the way in.
    fn working_state(&self, branch: &BranchName) -> Result<WorkingState, Error>;

    /// Replaces the bookkeeping of `branch` with `state`, if it still is `expected` (what the
    /// caller read): two local processes cannot lose each other's updates. Fails with
    /// `WorkingStateChanged` when it moved, and with `InvalidWorkingState` for a `state` that
    /// cannot be kept.
    fn set_working_state(
        &self,
        branch: &BranchName,
        expected: &WorkingState,
        state: &WorkingState,
    ) -> Result<(), Error>;

    /// Takes the lock on `branch`. Fails with `RemoteLocked` while another holder's lock has not
    /// expired. An expired lock is taken over only if it still carries the version that was seen
    /// expired, so two takeovers cannot both win. `Ok(None)` for an atomic store, which has no lock to take.
    fn acquire(&self, request: &LockRequest<'_>) -> Result<Option<LockInfo>, Error>;

    /// Releases the lock `held`, if the lock is still at the version `held` carries; releasing
    /// one that is gone, or expired and taken over by someone else, succeeds and touches nothing.
    fn release(&self, held: &LockInfo) -> Result<(), Error>;

    /// The lock on `branch`, expired or not; `None` when there is none or the store is atomic.
    fn current_lock(&self, branch: &BranchName) -> Result<Option<LockInfo>, Error>;

    /// Removes the lock `id` whoever holds it and returns what it was. Fails with `UnknownLock`,
    /// and with `LocksAtomic` for a store that has no locks.
    fn force_unlock(&self, id: &LockId) -> Result<LockInfo, Error>;

    /// Deletes the drafts that were abandoned longer ago than `config` allows, with their record
    /// versions and spec objects, from the remote itself. Idempotent: whatever is already gone
    /// counts as deleted, and a layer that failed part way is finished by the next run. A dry run
    /// deletes nothing and reports what it would. Fails with `LayerGcUnsupported` for a remote
    /// that keeps layer records in a way that cannot expire them.
    fn gc_abandoned_layers(&self, _config: &LayerGcConfig, _dry_run: bool) -> Result<LayerGcReport, Error> {
        Err(Error::LayerGcUnsupported)
    }
}
