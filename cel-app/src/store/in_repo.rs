//! The model in the project's own `.cel/`: the working tree for edits, git for history.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use super::layers::{GitLayerStore, LayerStore};
use super::model_store::{ModelStore, check_write, origin_identity};
use super::types::{
    BackendId, BranchName, CelFiles, ContentId, Expected, ModelAt, ProjectIdentity, Revision, StoredModel, WriteRequest,
};
use crate::error::Error;
use crate::fsutil::{CreateOutcome, commit_files, create_new};
use crate::repo::GitRepo;

/// The directory and the element directories inside it that a write must never reach through a
/// symlink.
const GUARDED_DIRS: [&str; 4] = [".cel", ".cel/nodes", ".cel/edges", ".cel/machines"];

/// The one writable model is whatever the working tree holds, whichever branch name a request
/// carries: git allows branch names that `BranchName` refuses, so the name cannot be the address.
/// The revision of a working model is its content id, so the compare-and-swap is a re-read
/// and compare: atomic among this process's threads (one lock), best effort against other
/// processes editing the same files.
pub struct InRepoStore {
    project: GitRepo,
    write_lock: Mutex<()>,
}

impl InRepoStore {
    pub fn new(project: GitRepo) -> Self {
        Self { project, write_lock: Mutex::new(()) }
    }

    fn stored(files: Arc<CelFiles>, content: ContentId) -> StoredModel {
        StoredModel { files, revision: Revision::of_content(&content), content, meta: None }
    }

    /// Fails with `UnsafeCelDir` unless `.cel` and its element directories are each absent
    /// or a real directory, so a write can never be redirected through a symlink.
    fn require_plain_cel_dir(&self) -> Result<(), Error> {
        for relative in GUARDED_DIRS {
            let path = self.project.toplevel().join(relative);
            match fs::symlink_metadata(&path) {
                Ok(meta) if !meta.is_dir() => return Err(Error::UnsafeCelDir(relative.to_owned())),
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(source) => return Err(Error::Io { path: path.display().to_string(), source }),
            }
        }
        Ok(())
    }

    fn unsupported(&self, what: &'static str) -> Error {
        Error::UnsupportedModelAt { backend: BackendId::IN_REPO.to_string(), what }
    }

    fn committed_content(&self, rev: &str) -> Result<Option<ContentId>, Error> {
        Ok(self.project.cel_tree(rev)?.map(|tree| ContentId::of_tree(&tree)))
    }

    fn committed(&self, rev: &str) -> Result<Option<StoredModel>, Error> {
        match self.project.cel_tree(rev)? {
            Some(tree) => Ok(Some(Self::stored(self.project.read_cel(&tree)?, ContentId::of_tree(&tree)))),
            None => Ok(None),
        }
    }

    fn create_all(&self, files: &CelFiles) -> Result<(), Error> {
        let top = self.project.toplevel();
        for path in files.keys() {
            if fs::symlink_metadata(top.join(path)).is_ok() {
                return Err(Error::ModelExists(path.clone()));
            }
        }
        for (path, text) in files {
            if create_new(&top.join(path), text.as_bytes())? == CreateOutcome::AlreadyExists {
                return Err(Error::ModelExists(path.clone()));
            }
        }
        Ok(())
    }

    fn replace_all(&self, files: &CelFiles, current: &CelFiles) -> Result<(), Error> {
        let top: &Path = self.project.toplevel();
        let writes: Vec<_> = files
            .iter()
            .filter(|(path, text)| current.get(*path) != Some(*text))
            .map(|(path, text)| (top.join(path), text.clone().into_bytes()))
            .collect();
        let removals: Vec<_> = current.keys().filter(|path| !files.contains_key(*path)).map(|p| top.join(p)).collect();
        commit_files(&writes, &removals)
    }
}

impl ModelStore for InRepoStore {
    fn backend(&self) -> BackendId {
        BackendId::IN_REPO
    }

    fn location(&self) -> &str {
        ".cel"
    }

    fn tracks_checkout(&self) -> bool {
        true
    }

    fn forks_base_model(&self) -> bool {
        false
    }

    fn refs_in_project(&self) -> bool {
        true
    }

    fn repository(&self) -> Result<Option<ProjectIdentity>, Error> {
        origin_identity(&self.project)
    }

    fn keeps_meta(&self) -> bool {
        false
    }

    fn layer_store(&self) -> Result<Arc<dyn LayerStore>, Error> {
        Ok(Arc::new(GitLayerStore::new(self.project.clone())))
    }

    /// Local branches whose last commit holds a `.cel`; a branch whose name is not a valid
    /// `BranchName` cannot be addressed through a store and is left out.
    fn branches(&self) -> Result<Vec<BranchName>, Error> {
        let mut found = Vec::new();
        for branch in self.project.branches(false)?.branches {
            if self.project.cel_tree(&branch.commit)?.is_some()
                && let Ok(name) = BranchName::new(&branch.name)
            {
                found.push(name);
            }
        }
        found.sort();
        Ok(found)
    }

    fn content_at(&self, at: &ModelAt<'_>) -> Result<Option<ContentId>, Error> {
        match at {
            ModelAt::Working { .. } => Ok(self.project.working_tree_cel()?.map(|files| ContentId::of_files(&files))),
            ModelAt::Branch(branch) => self.committed_content(branch.as_str()),
            ModelAt::ProjectRev(rev) => self.committed_content(rev),
            ModelAt::Revision { .. } => Err(self.unsupported("a stored revision")),
        }
    }

    fn read(&self, at: &ModelAt<'_>) -> Result<Option<StoredModel>, Error> {
        match at {
            ModelAt::Working { .. } => Ok(self.project.working_tree_cel()?.map(|files| {
                let content = ContentId::of_files(&files);
                Self::stored(Arc::new(files), content)
            })),
            ModelAt::Branch(branch) => self.committed(branch.as_str()),
            ModelAt::ProjectRev(rev) => self.committed(rev),
            ModelAt::Revision { .. } => Err(self.unsupported("a stored revision")),
        }
    }

    /// Only the checked-out branch's model is writable: the working tree holds exactly that one.
    /// A detached `HEAD` or a branch name `BranchName` refuses has no name to compare, so any
    /// request is taken as the working tree's.
    fn write(&self, req: &WriteRequest<'_>) -> Result<Revision, Error> {
        check_write(self, req.files)?;
        if let Ok(current) = self.project.current_branch()
            && BranchName::new(&current).is_ok_and(|current| current != *req.branch)
        {
            return Err(Error::ReadOnlyBranch { branch: req.branch.to_string() });
        }
        let _held = self.write_lock.lock().unwrap_or_else(PoisonError::into_inner);
        self.require_plain_cel_dir()?;
        match req.expected {
            Expected::Absent => self.create_all(req.files)?,
            Expected::At(revision) => {
                let stale = || Error::StaleModel { branch: req.branch.to_string() };
                let current = self.project.working_tree_cel()?.ok_or_else(stale)?;
                if Revision::of_content(&ContentId::of_files(&current)) != *revision {
                    return Err(stale());
                }
                self.replace_all(req.files, &current)?;
            }
        }
        Ok(Revision::of_content(&ContentId::of_files(req.files)))
    }

    /// A project's model is history in git and files in its working tree: removing it is a git
    /// operation, so this always refuses.
    fn delete(&self, branch: &BranchName, _expected: &Revision, _when_ms: u64) -> Result<(), Error> {
        Err(Error::ReadOnlyBranch { branch: branch.to_string() })
    }
}
