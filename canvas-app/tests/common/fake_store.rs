//! A model store that keeps everything in memory, for tests that need a store without a disk or
//! a repository. It follows the `ModelStore` contract exactly: that is what the conformance
//! suite checks it against.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use canvas_app::{
    BackendId, BranchName, ContentId, Error, Expected, Fetched, InMemoryLayerStore, LayerStore, LockId, LockInfo,
    LockMode, LockRequest, LockVersion, ModelAt, ModelStore, NarrationLimits, PushReceipt, RecordStanding,
    RecordsAdvance, RecordsReceipt, RemoteState, Revision, StateMeta, StoredModel, WorkingState, WriteRequest,
    check_canvas_files,
};

#[derive(Clone)]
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
    remote: Option<Arc<FakeRemote>>,
    /// The remote's latest models as of the last fetch or push.
    fetched: Mutex<BTreeMap<BranchName, Version>>,
    states: Mutex<BTreeMap<BranchName, WorkingState>>,
    layers: Arc<InMemoryLayerStore>,
}

/// A stand-in for a shared object store: every version of every branch's model with a version
/// precondition on writes, and explicit locks with an owner and an expiry. Stores that share one
/// `Arc<FakeRemote>` share it all.
#[derive(Default)]
pub struct FakeRemote {
    inner: Mutex<RemoteInner>,
}

#[derive(Default)]
struct RemoteInner {
    /// Runs once, at the start of the next push: a teammate's push that lands first.
    race: Option<Box<dyn FnOnce() + Send>>,
    versions: BTreeMap<BranchName, Vec<Version>>,
    /// The last version number issued per branch, so a deleted model's numbers are not reused.
    issued: BTreeMap<BranchName, u64>,
    locks: BTreeMap<BranchName, LockInfo>,
    /// Counts lock takings, to give each its own version.
    lock_takings: u64,
    /// Makes every `advance_records` fail, as a repository that cannot list its records would.
    records_fail: bool,
}

impl FakeRemote {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn fail_records(&self, failing: bool) {
        self.lock().records_fail = failing;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RemoteInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `teammate` at the start of the next push, before it checks the remote: a push by
    /// someone else that lands between this push's fetch and its push.
    pub fn race_next_push(&self, teammate: impl FnOnce() + Send + 'static) {
        self.lock().race = Some(Box::new(teammate));
    }

    /// A push by someone else that nothing guards: `model` becomes the latest version of `branch`.
    pub fn teammate_push(&self, branch: &BranchName, model: &StoredModel) {
        let mut remote = self.lock();
        let number = remote.issued.get(branch).copied().unwrap_or(0) + 1;
        remote.issued.insert(branch.clone(), number);
        let version = Version { number, files: Arc::clone(&model.files), meta: model.meta.clone() };
        remote.versions.entry(branch.clone()).or_default().push(version);
    }

    /// Drops every version of `branch` but the latest, as a backend that prunes its history does.
    pub fn prune_history(&self, branch: &BranchName) {
        if let Some(versions) = self.lock().versions.get_mut(branch) {
            let latest = versions.pop();
            versions.clear();
            versions.extend(latest);
        }
    }

    /// The versions of `branch` held now, oldest first.
    pub fn version_count(&self, branch: &BranchName) -> usize {
        self.lock().versions.get(branch).map_or(0, Vec::len)
    }
}

impl FakeStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_remote(remote: Arc<FakeRemote>) -> Self {
        Self { remote: Some(remote), ..Self::default() }
    }

    fn remote_handle(&self) -> Result<&Arc<FakeRemote>, Error> {
        self.remote.as_ref().ok_or_else(|| Error::NoRemote { backend: self.backend().to_string() })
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

    fn refs_in_project(&self) -> bool {
        false
    }

    fn keeps_meta(&self) -> bool {
        true
    }

    fn layer_store(&self) -> Result<Arc<dyn LayerStore>, Error> {
        Ok(Arc::clone(&self.layers) as Arc<dyn LayerStore>)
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

    fn remote(&self) -> Option<&dyn RemoteState> {
        self.remote.as_ref().map(|_| self as &dyn RemoteState)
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

impl RemoteState for FakeStore {
    fn lock_mode(&self) -> LockMode {
        LockMode::Explicit
    }

    fn fetch(&self) -> Result<Fetched, Error> {
        let remote = self.remote_handle()?.lock();
        let latest = remote.versions.iter().filter_map(|(b, v)| Some((b.clone(), v.last()?.clone()))).collect();
        *self.fetched.lock().unwrap_or_else(PoisonError::into_inner) = latest;
        Ok(Fetched::default())
    }

    fn read_remote(&self, branch: &BranchName) -> Result<Option<StoredModel>, Error> {
        self.remote_handle()?;
        Ok(self.fetched.lock().unwrap_or_else(PoisonError::into_inner).get(branch).map(Self::model))
    }

    fn read_remote_at(&self, branch: &BranchName, revision: &Revision) -> Result<Option<StoredModel>, Error> {
        let remote = self.remote_handle()?.lock();
        let found = remote.versions.get(branch).into_iter().flatten();
        Ok(found.map(Self::model).find(|model| model.revision == *revision))
    }

    fn adopt(&self, branch: &BranchName, expected: Option<&Revision>) -> Result<Revision, Error> {
        self.remote_handle()?;
        let theirs = self
            .fetched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(branch)
            .cloned()
            .ok_or_else(|| Error::NoStoredModel { branch: branch.to_string() })?;
        let mut branches = self.lock();
        match (expected, branches.get(branch)) {
            (None, Some(_)) => return Err(Error::ModelExists(branch.to_string())),
            (Some(_), None) => return Err(Error::StaleModel { branch: branch.to_string() }),
            (Some(revision), Some(live)) if Revision::of_version(live.number) != *revision => {
                return Err(Error::StaleModel { branch: branch.to_string() });
            }
            _ => {}
        }
        let floor = self.floors.lock().unwrap_or_else(PoisonError::into_inner).get(branch).copied().unwrap_or(0);
        let number = branches.get(branch).map_or(0, |live| live.number).max(floor) + 1;
        branches.insert(branch.clone(), Version { number, ..theirs });
        Ok(Revision::of_version(number))
    }

    fn remote_branches(&self) -> Result<Vec<BranchName>, Error> {
        self.remote_handle()?;
        Ok(self.fetched.lock().unwrap_or_else(PoisonError::into_inner).keys().cloned().collect())
    }

    fn push(
        &self,
        branch: &BranchName,
        local: &StoredModel,
        expected: Option<&Revision>,
    ) -> Result<PushReceipt, Error> {
        let handle = self.remote_handle()?;
        let race = handle.lock().race.take();
        if let Some(teammate) = race {
            teammate();
        }
        let mut remote = handle.lock();
        let live = remote.versions.get(branch).and_then(|v| v.last()).map(Self::model).map(|m| m.revision);
        if live.as_ref() != expected {
            return Err(Error::StalePush { pulled_serial: None, remote_serial: None });
        }
        let number = remote.issued.get(branch).copied().unwrap_or(0) + 1;
        remote.issued.insert(branch.clone(), number);
        let version = Version { number, files: Arc::clone(&local.files), meta: local.meta.clone() };
        remote.versions.entry(branch.clone()).or_default().push(version.clone());
        self.fetched.lock().unwrap_or_else(PoisonError::into_inner).insert(branch.clone(), version);
        Ok(PushReceipt { revision: Revision::of_version(number), records_pushed: Vec::new(), warnings: Vec::new() })
    }

    fn push_records(&self) -> Result<RecordsReceipt, Error> {
        self.remote_handle()?;
        Ok(RecordsReceipt::default())
    }

    fn advance_records(&self, _limits: &NarrationLimits) -> Result<RecordsAdvance, Error> {
        if self.remote_handle()?.lock().records_fail {
            return Err(Error::InvalidStoreValue {
                kind: "layer record",
                value: "drafts/plan".to_owned(),
                reason: "the fake remote was told to fail",
            });
        }
        Ok(RecordsAdvance::default())
    }

    fn record_standing(&self) -> Result<RecordStanding, Error> {
        self.remote_handle()?;
        Ok(RecordStanding::default())
    }

    fn push_delete(&self, branch: &BranchName, expected: &Revision) -> Result<(), Error> {
        let mut remote = self.remote_handle()?.lock();
        let live = remote.versions.get(branch).and_then(|v| v.last()).map(Self::model).map(|m| m.revision);
        if live.as_ref() != Some(expected) {
            return Err(Error::StalePush { pulled_serial: None, remote_serial: None });
        }
        remote.versions.remove(branch);
        self.fetched.lock().unwrap_or_else(PoisonError::into_inner).remove(branch);
        Ok(())
    }

    fn working_state(&self, branch: &BranchName) -> Result<WorkingState, Error> {
        self.remote_handle()?;
        Ok(self.states.lock().unwrap_or_else(PoisonError::into_inner).get(branch).cloned().unwrap_or_default())
    }

    fn set_working_state(
        &self,
        branch: &BranchName,
        expected: &WorkingState,
        state: &WorkingState,
    ) -> Result<(), Error> {
        self.remote_handle()?;
        let mut states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        if states.get(branch).cloned().unwrap_or_default() != *expected {
            return Err(Error::WorkingStateChanged { branch: branch.to_string() });
        }
        states.insert(branch.clone(), state.clone());
        Ok(())
    }

    fn acquire(&self, request: &LockRequest<'_>) -> Result<Option<LockInfo>, Error> {
        let mut remote = self.remote_handle()?.lock();
        if let Some(held) = remote.locks.get(request.branch)
            && held.expires_ms > request.now_ms
        {
            return Err(Error::RemoteLocked {
                branch: request.branch.to_string(),
                owner: held.owner.clone(),
                operation: held.operation.to_string(),
                expires_ms: held.expires_ms,
            });
        }
        let ttl_ms = u64::try_from(request.ttl.as_millis()).expect("test ttls fit");
        remote.lock_takings += 1;
        let version: LockVersion = format!("v{}", remote.lock_takings).parse().expect("a valid token");
        let info = LockInfo {
            id: request.id.clone(),
            branch: request.branch.clone(),
            owner: request.owner.to_owned(),
            operation: request.operation,
            created_ms: request.now_ms,
            expires_ms: request.now_ms + ttl_ms,
            version,
        };
        remote.locks.insert(request.branch.clone(), info.clone());
        Ok(Some(info))
    }

    fn release(&self, held: &LockInfo) -> Result<(), Error> {
        let mut remote = self.remote_handle()?.lock();
        if remote.locks.get(&held.branch).is_some_and(|current| current.version == held.version) {
            remote.locks.remove(&held.branch);
        }
        Ok(())
    }

    fn current_lock(&self, branch: &BranchName) -> Result<Option<LockInfo>, Error> {
        Ok(self.remote_handle()?.lock().locks.get(branch).cloned())
    }

    fn force_unlock(&self, id: &LockId) -> Result<LockInfo, Error> {
        let mut remote = self.remote_handle()?.lock();
        let branch = remote.locks.iter().find(|(_, held)| held.id == *id).map(|(branch, _)| branch.clone());
        branch.and_then(|branch| remote.locks.remove(&branch)).ok_or_else(|| Error::UnknownLock(id.to_string()))
    }
}
