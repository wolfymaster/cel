//! A model store that keeps everything in memory, for tests that need a store without a disk or
//! a repository. It follows the `ModelStore` contract exactly: that is what the conformance
//! suite checks it against.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use canvas_app::{
    BackendId, BranchName, ContentId, Error, Expected, ModelAt, ModelStore, Revision, StateMeta, StoredModel,
    WriteRequest, check_canvas_files,
};

struct Version {
    number: u64,
    files: Arc<canvas_app::CanvasFiles>,
    meta: Option<StateMeta>,
}

#[derive(Default)]
pub struct FakeStore {
    branches: Mutex<BTreeMap<BranchName, Version>>,
    /// The last version of every deleted model, so numbers are never issued twice.
    floors: Mutex<BTreeMap<BranchName, u64>>,
}

impl FakeStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn model(version: &Version) -> StoredModel {
        StoredModel {
            files: Arc::clone(&version.files),
            content: ContentId::of_files(&version.files),
            revision: Revision::of_version(version.number),
            meta: version.meta.clone(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<BranchName, Version>> {
        self.branches.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl ModelStore for FakeStore {
    fn backend(&self) -> BackendId {
        BackendId::new("fake")
    }

    fn location(&self) -> &str {
        "memory"
    }

    fn tracks_checkout(&self) -> bool {
        false
    }

    fn forks_base_model(&self) -> bool {
        false
    }

    fn keeps_meta(&self) -> bool {
        true
    }

    fn branches(&self) -> Result<Vec<BranchName>, Error> {
        Ok(self.lock().keys().cloned().collect())
    }

    fn content_at(&self, at: &ModelAt<'_>) -> Result<Option<ContentId>, Error> {
        Ok(self.read(at)?.map(|model| model.content))
    }

    fn read(&self, at: &ModelAt<'_>) -> Result<Option<StoredModel>, Error> {
        let branches = self.lock();
        match at {
            ModelAt::Working { branch } | ModelAt::Branch(branch) => Ok(branches.get(*branch).map(Self::model)),
            // Only the latest version is kept.
            ModelAt::Revision { branch, rev } => {
                Ok(branches.get(*branch).map(Self::model).filter(|model| model.revision == **rev))
            }
            ModelAt::ProjectRev(_) => {
                Err(Error::UnsupportedModelAt { backend: self.backend().to_string(), what: "a project revision" })
            }
        }
    }

    fn write(&self, req: &WriteRequest<'_>) -> Result<Revision, Error> {
        check_canvas_files(req.files)?;
        let mut branches = self.lock();
        let stale = || Error::StaleModel { branch: req.branch.to_string() };
        match (req.expected, branches.get(req.branch)) {
            (Expected::Absent, Some(_)) => return Err(Error::ModelExists(req.branch.to_string())),
            (Expected::At(_), None) => return Err(stale()),
            (Expected::At(revision), Some(live)) if Revision::of_version(live.number) != *revision => {
                return Err(stale());
            }
            _ => {}
        }
        if let Some(live) = branches.get(req.branch)
            && *live.files == *req.files
            && live.meta.as_ref() == req.meta
        {
            return Ok(Revision::of_version(live.number));
        }
        let floor = self.floors.lock().unwrap_or_else(PoisonError::into_inner).get(req.branch).copied().unwrap_or(0);
        let number = branches.get(req.branch).map_or(0, |live| live.number).max(floor) + 1;
        branches.insert(
            req.branch.clone(),
            Version { number, files: Arc::new(req.files.clone()), meta: req.meta.cloned() },
        );
        Ok(Revision::of_version(number))
    }

    fn delete(&self, branch: &BranchName, expected: &Revision, _when_ms: u64) -> Result<(), Error> {
        let mut branches = self.lock();
        let live = branches.get(branch).ok_or_else(|| Error::NoStoredModel { branch: branch.to_string() })?;
        if Revision::of_version(live.number) != *expected {
            return Err(Error::StaleModel { branch: branch.to_string() });
        }
        self.floors.lock().unwrap_or_else(PoisonError::into_inner).insert(branch.clone(), live.number);
        branches.remove(branch);
        Ok(())
    }
}
