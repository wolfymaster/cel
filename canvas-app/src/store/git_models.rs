//! The model store both git-backed backends share: one commit per version of a branch's model,
//! on a ref per branch, with `.canvas/` at the root of the commit's tree.
//!
//! Because the tree has the same shape as a project commit's, `GitRefSource`, `canvas diff` and
//! `GitRepo::canvas_tree` read a stored model unchanged, and its `.canvas` tree hash is its
//! `ContentId`. Commits carry the lineage, serial and described project commit as trailers
//! (see `trailers`), and never have a project commit as a parent. They are deterministic: a fixed
//! identity and the caller's time.
//!
//! The backends differ only in where the refs live (the project's own repository under
//! `refs/canvas/models/`, or a separate repository's branches) and in how that repository is set
//! up.

use std::str::FromStr;

use super::model_store::{ModelStore, check_canvas_files};
use super::trailers;
use super::types::{
    BackendId, BranchName, ContentId, Expected, ModelAt, Revision, StateMeta, StoredModel, WriteRequest,
};
use crate::error::Error;
use crate::repo::{GitRepo, RefEdit, RefSwap, TreeHash};

/// The branches of one git-held model store.
///
/// Branch names that git cannot hold at once (`a` and `a/b`: a ref cannot be both a file and a
/// directory) are refused when the second is created, with `BranchNameClash`, and nothing is
/// written.
pub struct GitModelStore {
    backend: BackendId,
    location: String,
    /// Holds the model refs and objects.
    models: GitRepo,
    /// Every branch's model is the ref `<prefix><branch>` of `models`.
    prefix: &'static str,
}

impl GitModelStore {
    pub(super) fn new(backend: BackendId, location: &str, models: GitRepo, prefix: &'static str) -> Self {
        Self { backend, location: location.to_owned(), models, prefix }
    }

    fn ref_name(&self, branch: &BranchName) -> String {
        format!("{}{branch}", self.prefix)
    }

    fn tip(&self, branch: &BranchName) -> Result<Option<String>, Error> {
        self.models.ref_commit(&self.ref_name(branch))
    }

    fn unsupported(&self, what: &'static str) -> Error {
        Error::UnsupportedModelAt { backend: self.backend.to_string(), what }
    }

    /// The commit `at` names, or `None` when there is none.
    fn commit_at(&self, at: &ModelAt<'_>) -> Result<Option<String>, Error> {
        match at {
            ModelAt::Working { branch } | ModelAt::Branch(branch) => self.tip(branch),
            ModelAt::Revision { branch, rev } => {
                let Some(tip) = self.tip(branch)? else {
                    return Ok(None);
                };
                // Only a full object id names a commit; anything else could be read as a ref name.
                let commit = rev.as_str();
                if commit.parse::<TreeHash>().is_err() {
                    return Ok(None);
                }
                let kept =
                    commit == tip || (self.models.commit_exists(commit)? && self.models.is_ancestor(commit, &tip)?);
                Ok(kept.then(|| commit.to_owned()))
            }
            ModelAt::ProjectRev(_) => Err(self.unsupported("a project revision")),
        }
    }

    fn canvas_tree_of(&self, commit: &str) -> Result<TreeHash, Error> {
        self.models.canvas_tree(commit)?.ok_or_else(|| Error::StoreLayout {
            path: format!("{}{commit}", self.location),
            reason: "a model commit without a .canvas directory".to_owned(),
        })
    }

    fn meta_of(&self, commit: &str) -> Result<Option<StateMeta>, Error> {
        trailers::parse(commit, &self.models.commit_message(commit)?)
    }

    /// Fails with `BranchNameClash` when a stored branch is a path prefix of `branch` or the
    /// reverse.
    fn check_no_clash(&self, branch: &BranchName) -> Result<(), Error> {
        for (reference, _) in self.models.refs_under(&[self.prefix])? {
            let Some(existing) = reference.strip_prefix(self.prefix) else {
                continue;
            };
            let nested = |outer: &str, inner: &str| inner.strip_prefix(outer).is_some_and(|rest| rest.starts_with('/'));
            if nested(existing, branch.as_str()) || nested(branch.as_str(), existing) {
                return Err(Error::BranchNameClash { branch: branch.to_string(), existing: existing.to_owned() });
            }
        }
        Ok(())
    }
}

impl ModelStore for GitModelStore {
    fn backend(&self) -> BackendId {
        self.backend
    }

    fn location(&self) -> &str {
        &self.location
    }

    fn keeps_meta(&self) -> bool {
        true
    }

    /// A ref whose branch part is not a valid `BranchName` cannot be addressed through a store
    /// and is left out.
    fn branches(&self) -> Result<Vec<BranchName>, Error> {
        let mut found: Vec<BranchName> = self
            .models
            .refs_under(&[self.prefix])?
            .iter()
            .filter_map(|(reference, _)| BranchName::new(reference.strip_prefix(self.prefix)?).ok())
            .collect();
        found.sort();
        Ok(found)
    }

    fn content_at(&self, at: &ModelAt<'_>) -> Result<Option<ContentId>, Error> {
        match self.commit_at(at)? {
            Some(commit) => Ok(Some(ContentId::of_tree(&self.canvas_tree_of(&commit)?))),
            None => Ok(None),
        }
    }

    fn read(&self, at: &ModelAt<'_>) -> Result<Option<StoredModel>, Error> {
        let Some(commit) = self.commit_at(at)? else {
            return Ok(None);
        };
        let tree = self.canvas_tree_of(&commit)?;
        Ok(Some(StoredModel {
            files: self.models.read_canvas(&tree)?,
            content: ContentId::of_tree(&tree),
            revision: Revision::from_str(&commit)?,
            meta: self.meta_of(&commit)?,
        }))
    }

    fn write(&self, req: &WriteRequest<'_>) -> Result<Revision, Error> {
        check_canvas_files(req.files)?;
        let current = self.tip(req.branch)?;
        let stale = || Error::StaleModel { branch: req.branch.to_string() };
        match (req.expected, &current) {
            (Expected::Absent, Some(_)) => return Err(Error::ModelExists(req.branch.to_string())),
            (Expected::At(_), None) => return Err(stale()),
            (Expected::At(revision), Some(live)) if revision.as_str() != live => return Err(stale()),
            _ => {}
        }
        if current.is_none() {
            self.check_no_clash(req.branch)?;
        }
        let reusable = match &current {
            Some(commit) => self.models.reusable_blobs(commit)?,
            None => Default::default(),
        };
        let (root, canvas) = self.models.write_canvas_tree(req.files, &reusable)?;
        if let Some(commit) = &current
            && self.canvas_tree_of(commit)?.as_str() == canvas
            && self.meta_of(commit)?.as_ref() == req.meta
        {
            return Revision::from_str(commit);
        }
        let message = trailers::render(req.branch.as_str(), req.meta)?;
        let parents: Vec<&str> = current.as_deref().into_iter().collect();
        let commit = self.models.write_commit(&root, &parents, req.when_ms, &message)?;
        let refname = self.ref_name(req.branch);
        let edit = RefEdit::Set { refname: &refname, new: &commit, expected: current.as_deref() };
        match self.models.transact(&[edit])? {
            RefSwap::Done => Revision::from_str(&commit),
            RefSwap::Conflict if current.is_none() => Err(Error::ModelExists(req.branch.to_string())),
            RefSwap::Conflict => Err(stale()),
        }
    }

    fn delete(&self, branch: &BranchName, expected: &Revision, _when_ms: u64) -> Result<(), Error> {
        let current = self.tip(branch)?.ok_or_else(|| Error::NoStoredModel { branch: branch.to_string() })?;
        let stale = || Error::StaleModel { branch: branch.to_string() };
        if expected.as_str() != current {
            return Err(stale());
        }
        let refname = self.ref_name(branch);
        match self.models.transact(&[RefEdit::Delete { refname: &refname, expected: &current }])? {
            RefSwap::Done => Ok(()),
            RefSwap::Conflict => Err(stale()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::ReusableBlobs;
    use crate::store::testutil::scratch_repo;

    #[test]
    fn test_write_canvas_tree_refuses_a_name_that_is_a_file_and_a_directory() {
        let (_dir, repo) = scratch_repo();
        for paths in [[".canvas/a", ".canvas/a/b"], [".canvas/a/b", ".canvas/a"]] {
            let files = paths.iter().map(|path| ((*path).to_owned(), "x".to_owned())).collect();
            let result = repo.write_canvas_tree(&files, &ReusableBlobs::default());
            assert!(matches!(result, Err(Error::InvalidPath { .. })), "{paths:?}: {result:?}");
        }
    }
}
