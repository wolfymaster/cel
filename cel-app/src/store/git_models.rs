//! The model store both git-backed backends share: one commit per version of a branch's model,
//! on a ref per branch, with `.cel/` at the root of the commit's tree.
//!
//! Because the tree has the same shape as a project commit's, `GitRefSource`, `cel diff` and
//! `GitRepo::cel_tree` read a stored model unchanged, and its `.cel` tree hash is its
//! `ContentId`. Commits carry the lineage, serial and described project commit as trailers
//! (see `trailers`), and never have a project commit as a parent. They are deterministic: a fixed
//! identity and the caller's time.
//!
//! The backends differ only in where the refs live (the project's own repository under
//! `refs/cel/models/`, or a separate repository's branches) and in how that repository is set
//! up.

use std::str::FromStr;
use std::sync::Arc;

use super::git_remote::GitRemote;
use super::layers::{GitLayerStore, LayerStore};
use super::model_store::{ModelStore, check_write, origin_identity};
use super::remote::RemoteState;
use super::trailers;
use super::types::{
    BackendId, BranchName, ContentId, Expected, ModelAt, ProjectIdentity, Revision, StateMeta, StoredModel,
    WriteRequest,
};
use crate::error::Error;
use crate::repo::{GitRepo, RefEdit, RefSwap, TreeHash};

/// Where a store's repository is. A repository that need not exist until the first write (the
/// sidecar's clone) is made on demand, so that reading never creates anything.
pub(super) trait RepoSource: Send + Sync {
    /// The repository, or `None` when it does not exist yet: then no model is stored.
    fn existing(&self) -> Result<Option<GitRepo>, Error>;

    /// The repository, created when it does not exist.
    fn ensure(&self) -> Result<GitRepo, Error>;
}

impl RepoSource for GitRepo {
    fn existing(&self) -> Result<Option<GitRepo>, Error> {
        Ok(Some(self.clone()))
    }

    fn ensure(&self) -> Result<GitRepo, Error> {
        Ok(self.clone())
    }
}

/// The branches of one git-held model store.
///
/// Branch names that git cannot hold at once (`a` and `a/b`: a ref cannot be both a file and a
/// directory) are refused when the second is created, with `BranchNameClash`, and nothing is
/// written.
///
/// Every read of the repository is of untrusted data (anyone who can write the refs wrote it): a
/// commit tree must hold only `.cel/`, and the model read from it is held to `ModelLimits`.
pub struct GitModelStore {
    backend: BackendId,
    location: String,
    pub(super) models: Box<dyn RepoSource>,
    /// Every branch's model is the ref `<prefix><branch>` of the repository.
    pub(super) prefix: &'static str,
    pub(super) remote: Option<GitRemote>,
}

impl GitModelStore {
    pub(super) fn new(
        backend: BackendId,
        location: &str,
        models: impl RepoSource + 'static,
        prefix: &'static str,
        remote: Option<GitRemote>,
    ) -> Self {
        Self { backend, location: location.to_owned(), models: Box::new(models), prefix, remote }
    }

    pub(super) fn ref_name(&self, branch: &BranchName) -> String {
        format!("{}{branch}", self.prefix)
    }

    pub(super) fn tip(&self, models: &GitRepo, branch: &BranchName) -> Result<Option<String>, Error> {
        models.ref_commit(&self.ref_name(branch))
    }

    fn unsupported(&self, what: &'static str) -> Error {
        Error::UnsupportedModelAt { backend: self.backend.to_string(), what }
    }

    /// The commit `at` names, or `None` when there is none.
    fn commit_at(&self, models: &GitRepo, at: &ModelAt<'_>) -> Result<Option<String>, Error> {
        match at {
            ModelAt::Working { branch } | ModelAt::Branch(branch) => self.tip(models, branch),
            ModelAt::Revision { branch, rev } => {
                let Some(tip) = self.tip(models, branch)? else {
                    return Ok(None);
                };
                // Only a full object id names a commit; anything else could be read as a ref name.
                let commit = rev.as_str();
                if commit.parse::<TreeHash>().is_err() {
                    return Ok(None);
                }
                let kept = commit == tip || (models.commit_exists(commit)? && models.is_ancestor(commit, &tip)?);
                Ok(kept.then(|| commit.to_owned()))
            }
            ModelAt::ProjectRev(_) => Err(self.unsupported("a project revision")),
        }
    }

    /// Fails for an address this store never serves, whether or not its repository exists yet.
    fn check_supported(&self, at: &ModelAt<'_>) -> Result<(), Error> {
        match at {
            ModelAt::ProjectRev(_) => Err(self.unsupported("a project revision")),
            _ => Ok(()),
        }
    }

    /// The `.cel` tree of a model commit. A commit that holds anything besides `.cel/` is
    /// not one cel wrote.
    pub(super) fn cel_tree_of(&self, models: &GitRepo, commit: &str) -> Result<TreeHash, Error> {
        let layout =
            |reason: &str| Error::StoreLayout { path: format!("{}{commit}", self.location), reason: reason.to_owned() };
        let root = models.root_entries(commit)?;
        if !root.unreadable.is_empty() || root.entries.iter().any(|entry| entry.path != ".cel") {
            return Err(layout("a model commit holds only a .cel directory"));
        }
        models.cel_tree(commit)?.ok_or_else(|| layout("a model commit without a .cel directory"))
    }

    pub(super) fn meta_of(&self, models: &GitRepo, commit: &str) -> Result<Option<StateMeta>, Error> {
        trailers::parse(commit, &models.commit_message(commit)?)
    }

    /// The model `commit` holds.
    pub(super) fn model_at_commit(&self, models: &GitRepo, commit: &str) -> Result<StoredModel, Error> {
        let tree = self.cel_tree_of(models, commit)?;
        Ok(StoredModel {
            files: models.read_cel(&tree)?,
            content: ContentId::of_tree(&tree),
            revision: Revision::from_str(commit)?,
            meta: self.meta_of(models, commit)?,
        })
    }

    /// Fails with `BranchNameClash` when a stored branch is a path prefix of `branch` or the
    /// reverse.
    pub(super) fn check_no_clash(&self, models: &GitRepo, branch: &BranchName) -> Result<(), Error> {
        for (reference, _) in models.refs_under(&[self.prefix])? {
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

    fn refs_in_project(&self) -> bool {
        self.backend == BackendId::HIDDEN_REFS
    }

    fn repository(&self) -> Result<Option<ProjectIdentity>, Error> {
        if self.refs_in_project() {
            return self.models.existing()?.map_or(Ok(None), |project| origin_identity(&project));
        }
        // A sidecar at a path on this machine has no URL.
        Ok(ProjectIdentity::from_remote_url(&self.location).ok())
    }

    fn keeps_meta(&self) -> bool {
        true
    }

    fn tracks_checkout(&self) -> bool {
        false
    }

    fn forks_base_model(&self) -> bool {
        true
    }

    fn layer_store(&self) -> Result<Arc<dyn LayerStore>, Error> {
        let models = self.models.ensure()?;
        Ok(Arc::new(match &self.remote {
            Some(remote) => GitLayerStore::for_remote(models, remote.name()),
            None => GitLayerStore::new(models),
        }))
    }

    /// A ref whose branch part is not a valid `BranchName` cannot be addressed through a store
    /// and is left out.
    fn branches(&self) -> Result<Vec<BranchName>, Error> {
        let Some(models) = self.models.existing()? else {
            return Ok(Vec::new());
        };
        let mut found: Vec<BranchName> = models
            .refs_under(&[self.prefix])?
            .iter()
            .filter_map(|(reference, _)| BranchName::new(reference.strip_prefix(self.prefix)?).ok())
            .collect();
        found.sort();
        Ok(found)
    }

    fn content_at(&self, at: &ModelAt<'_>) -> Result<Option<ContentId>, Error> {
        self.check_supported(at)?;
        let Some(models) = self.models.existing()? else {
            return Ok(None);
        };
        match self.commit_at(&models, at)? {
            Some(commit) => Ok(Some(ContentId::of_tree(&self.cel_tree_of(&models, &commit)?))),
            None => Ok(None),
        }
    }

    fn read(&self, at: &ModelAt<'_>) -> Result<Option<StoredModel>, Error> {
        self.check_supported(at)?;
        let Some(models) = self.models.existing()? else {
            return Ok(None);
        };
        let Some(commit) = self.commit_at(&models, at)? else {
            return Ok(None);
        };
        self.model_at_commit(&models, &commit).map(Some)
    }

    fn remote(&self) -> Option<&dyn RemoteState> {
        self.remote.as_ref().map(|_| self as &dyn RemoteState)
    }

    fn write(&self, req: &WriteRequest<'_>) -> Result<Revision, Error> {
        check_write(self, req.files)?;
        let models = self.models.ensure()?;
        let current = self.tip(&models, req.branch)?;
        let stale = || Error::StaleModel { branch: req.branch.to_string() };
        match (req.expected, &current) {
            (Expected::Absent, Some(_)) => return Err(Error::ModelExists(req.branch.to_string())),
            (Expected::At(_), None) => return Err(stale()),
            (Expected::At(revision), Some(live)) if revision.as_str() != live => return Err(stale()),
            _ => {}
        }
        if current.is_none() {
            self.check_no_clash(&models, req.branch)?;
        }
        let reusable = match &current {
            Some(commit) => models.reusable_blobs(commit)?,
            None => Default::default(),
        };
        let (root, cel) = models.write_cel_tree(req.files, &reusable)?;
        if let Some(commit) = &current
            && req.merged_from.is_none()
            && self.cel_tree_of(&models, commit)?.as_str() == cel
            && self.meta_of(&models, commit)?.as_ref() == req.meta
        {
            return Revision::from_str(commit);
        }
        let message = trailers::render(req.branch.as_str(), req.meta)?;
        let mut parents: Vec<&str> = current.as_deref().into_iter().collect();
        if let Some(merged) = req.merged_from
            && !parents.contains(&merged.as_str())
        {
            if merged.as_str().parse::<TreeHash>().is_err() || !models.commit_exists(merged.as_str())? {
                return Err(Error::InvalidStoreValue {
                    kind: "merged revision",
                    value: merged.to_string(),
                    reason: "is not a commit of this store",
                });
            }
            parents.push(merged.as_str());
        }
        let commit = models.write_commit(&root, &parents, req.when_ms, &message)?;
        let refname = self.ref_name(req.branch);
        let edit = RefEdit::Set { refname: &refname, new: &commit, expected: current.as_deref() };
        match models.transact(&[edit])? {
            RefSwap::Done => Revision::from_str(&commit),
            RefSwap::Conflict if current.is_none() => Err(Error::ModelExists(req.branch.to_string())),
            RefSwap::Conflict => Err(stale()),
        }
    }

    fn delete(&self, branch: &BranchName, expected: &Revision, _when_ms: u64) -> Result<(), Error> {
        let no_model = || Error::NoStoredModel { branch: branch.to_string() };
        let models = self.models.existing()?.ok_or_else(no_model)?;
        let current = self.tip(&models, branch)?.ok_or_else(no_model)?;
        let stale = || Error::StaleModel { branch: branch.to_string() };
        if expected.as_str() != current {
            return Err(stale());
        }
        let refname = self.ref_name(branch);
        match models.transact(&[RefEdit::Delete { refname: &refname, expected: &current }])? {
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
    fn test_write_cel_tree_refuses_a_name_that_is_a_file_and_a_directory() {
        let (_dir, repo) = scratch_repo();
        for paths in [[".cel/a", ".cel/a/b"], [".cel/a/b", ".cel/a"]] {
            let files = paths.iter().map(|path| ((*path).to_owned(), "x".to_owned())).collect();
            let result = repo.write_cel_tree(&files, &ReusableBlobs::default());
            assert!(matches!(result, Err(Error::InvalidPath { .. })), "{paths:?}: {result:?}");
        }
    }
}
