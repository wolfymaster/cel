//! The interface every model store implements.

use std::sync::Arc;

use super::layers::LayerStore;
use super::remote::RemoteState;
use super::types::{BackendId, BranchName, CanvasFiles, ContentId, ModelAt, Revision, StoredModel, WriteRequest};
use crate::error::Error;
use crate::repo::{check_repo_path, load_canvas};

/// Directory every model file lives under, in every store.
pub(crate) const CANVAS_PREFIX: &str = ".canvas/";

/// Where a project's architecture model is kept, one model per branch.
///
/// Contract: files that come back have passed the same checks as `read_canvas_dir` (regular
/// UTF-8 files only) but callers still parse them. `write` checks every key and that the whole
/// set loads as a model, before touching storage; it is atomic with its `Expected` check, so a
/// failed check (`StaleModel`, `ModelExists`) changes nothing; and writing what is already
/// stored changes nothing and returns the current revision.
pub trait ModelStore: Send + Sync {
    fn backend(&self) -> BackendId;

    /// Where the model is kept. Untrusted text: callers escape and shorten it.
    fn location(&self) -> &str;

    /// Whether the store records a `StateMeta` with each model. When it does not, callers skip
    /// building one.
    fn keeps_meta(&self) -> bool;

    /// Whether the store's refs (models and layer records) live in the project's own repository,
    /// so that fetching the project's remote has to carry them. Stores in a place of their own (a
    /// sidecar, a directory) fetch from there.
    fn refs_in_project(&self) -> bool;

    /// Whether the model is the project's own checked-out `.canvas/`, versioned with the code: it
    /// then needs no branch name to be addressed (a detached `HEAD` works), and any project
    /// revision names a model (`ModelAt::ProjectRev`).
    fn tracks_checkout(&self) -> bool;

    /// Whether a branch that has no model yet starts from the base branch's model, which the first
    /// write then copies under the new branch.
    fn forks_base_model(&self) -> bool;

    /// Branches that hold a model, sorted.
    fn branches(&self) -> Result<Vec<BranchName>, Error>;

    /// The content id of the model at `at`, without reading its files when the store can tell
    /// cheaply; `None` when there is no model there.
    fn content_at(&self, at: &ModelAt<'_>) -> Result<Option<ContentId>, Error>;

    /// The model at `at`, or `None` when there is none.
    fn read(&self, at: &ModelAt<'_>) -> Result<Option<StoredModel>, Error>;

    /// Stores `req.files` as the model of `req.branch` and returns its revision.
    fn write(&self, req: &WriteRequest<'_>) -> Result<Revision, Error>;

    /// Removes the model of `branch` if it is still at `expected`. Fails with `NoStoredModel`
    /// when there is none and `StaleModel` when it moved on. `when_ms` is the caller's clock, as in
    /// `WriteRequest`.
    fn delete(&self, branch: &BranchName, expected: &Revision, when_ms: u64) -> Result<(), Error>;

    /// Where the records of this store's layers are kept, so that they travel with its models: the
    /// store's own repository for the git-held backends, a directory next to the models for
    /// local-dir. May create what holds them (a sidecar's working copy, a local-dir's marker),
    /// because a record is about to be written.
    fn layer_store(&self) -> Result<Arc<dyn LayerStore>, Error>;

    /// The store's link to a remote; `None` for a store that keeps its models in one place only
    /// (pull and push then fail with `NoRemote`).
    fn remote(&self) -> Option<&dyn RemoteState> {
        None
    }
}

/// Checks a file set before it is stored: every key is a safe `.canvas/` path and the set loads
/// as a model. For implementers of `ModelStore::write`.
pub fn check_canvas_files(files: &CanvasFiles) -> Result<(), Error> {
    for path in files.keys() {
        check_repo_path(path)?;
        if !path.starts_with(CANVAS_PREFIX) {
            return Err(Error::InvalidPath { path: path.clone(), reason: "must be under .canvas/" });
        }
    }
    load_canvas(files)?;
    Ok(())
}
