//! What a store with a remote offers beyond its local models: fetching, pushing, the remote's
//! locks, and the local bookkeeping that tells a pull what changed where.

use super::types::{BranchName, LockId, LockInfo, LockMode, LockRequest, Revision, StoredModel, WorkingState};
use crate::error::Error;

/// What a push left behind besides the model it sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushReceipt {
    /// The revision the remote gave the model.
    pub revision: Revision,
    /// Layer and draft records (`layers/<name>`, `drafts/<name>`) that went along with the model.
    pub records_pushed: Vec<String>,
    /// Layer and draft records (`layers/<name>`, `drafts/<name>`) both sides advanced since they
    /// last matched. They did not travel and are not overwritten; the local copy is kept.
    pub diverged_records: Vec<String>,
    /// Things that went wrong after the push had landed and that the next fetch repairs.
    pub warnings: Vec<String>,
}

/// What `RemoteState::push_records` did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecordsReceipt {
    /// Records sent because the remote lacked them or was behind.
    pub pushed: Vec<String>,
    /// Records both sides advanced since they last matched; not sent, not overwritten.
    pub diverged_records: Vec<String>,
    /// Things that went wrong after the push had landed and that the next fetch repairs.
    pub warnings: Vec<String>,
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
    fn fetch(&self) -> Result<(), Error>;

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

    /// Brings the local layer and draft records level with the fetched ones that are ahead of
    /// them, and returns the names of those both sides advanced (see `PushReceipt`). For stores
    /// whose records do not travel with the model, there is nothing to do.
    fn advance_records(&self) -> Result<Vec<String>, Error>;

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
}
