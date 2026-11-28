use std::sync::PoisonError;

use crate::error::Error;
use crate::repo::GitRepo;
use crate::watcher::{DefaultBranchCell, WORKING_TREE_LAYER};

/// Facts about the world outside the app that lifecycle guards depend on. `has_spec` is not here
/// because the app knows it from the stored layer.
pub trait FactSource: Send + Sync {
    /// True when the head of the layer's branch is an ancestor of main, so a merge may proceed.
    fn head_is_ancestor_of_main(&self, layer: &str) -> Result<bool, Error>;
}

/// A `FactSource` for runs without a git checkout: no layer is ever merged into main, so a
/// layer never leaves review through `Merge`.
#[derive(Clone, Copy, Debug, Default)]
pub struct NeverMerged;

impl FactSource for NeverMerged {
    fn head_is_ancestor_of_main(&self, _layer: &str) -> Result<bool, Error> {
        Ok(false)
    }
}

/// A `FactSource` over a git repository: a layer is mergeable when its branch head is an ancestor
/// of the default branch head. Obtained from `RepoWatcher::facts`.
pub struct GitFacts {
    repo: GitRepo,
    default_branch: DefaultBranchCell,
}

impl GitFacts {
    pub(crate) fn new(repo: GitRepo, default_branch: DefaultBranchCell) -> Self {
        Self { repo, default_branch }
    }
}

impl FactSource for GitFacts {
    /// Fails with `NoDefaultBranch` before the watcher's first successful refresh, and with
    /// `BranchNotFound` when the layer's branch (or the default branch) no longer exists. The
    /// working-tree layer stands for `HEAD`.
    fn head_is_ancestor_of_main(&self, layer: &str) -> Result<bool, Error> {
        let default = self.default_branch.read().unwrap_or_else(PoisonError::into_inner).clone();
        let default = default.ok_or(Error::NoDefaultBranch)?;
        let main = self.repo.local_branch_commit(&default)?.ok_or(Error::BranchNotFound(default))?;
        let head = if layer == WORKING_TREE_LAYER {
            self.repo.head_commit()?
        } else {
            self.repo.branch_commit(layer)?.ok_or_else(|| Error::BranchNotFound(layer.to_owned()))?
        };
        self.repo.is_ancestor(&head, &main)
    }
}
