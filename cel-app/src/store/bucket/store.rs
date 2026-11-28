//! The object-store backend as a model store with a remote.
//!
//! The models a developer works with live in a `LocalDirStore` inside the working copy. The bucket
//! is the remote: `fetch` mirrors it into the local cache, `push` writes to it with conditional
//! puts, and every other operation is answered from the cache or the local store. The layout of
//! the bucket and the order of the writes are in `docs/store-protocol.md`.
//!
//! ```text
//! <working copy>/local/    the local models and layer records (a `LocalDirStore`)
//! <working copy>/fetched/  the cache of the bucket as last seen
//! <working copy>/work/     the working state of each branch
//! ```

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use super::cache::{Cache, CachedPointer};
use super::client::{Bucket, BucketCreate, BucketReplace, ETag};
use super::spec::S3Location;
use super::wire::{
    Deletion, Digest, LockBody, Pointer, StoreState, WireError, lock_version_of, revision_of, serial_of_revision,
};
use crate::config::{NarrationLimits, StoreConfig};
use crate::error::Error;
use crate::repo::GitRepo;
use crate::store::local_dir::{decode_branch, encode_branch};
use crate::store::{
    BackendId, BranchName, CelFiles, ContentId, Expected, Fetched, LayerStore, LocalDirStore, LockId, LockInfo,
    LockMode, LockRequest, ModelAt, ModelStore, PushReceipt, RecordStanding, RecordsAdvance, RecordsReceipt,
    RemoteState, Revision, Services, StateMeta, StoredModel, WorkingState, WriteRequest, check_cel_files,
};

const STATES_DIR: &str = "states/";
const LOCKS_DIR: &str = "locks/";
const OBJECTS_DIR: &str = "objects/";
const JSON_SUFFIX: &str = ".json";
const LOCAL_DIR: &str = "local";

fn pointer_key(branch: &BranchName) -> String {
    format!("{STATES_DIR}{}{JSON_SUFFIX}", encode_branch(branch))
}

fn history_key(branch: &BranchName, state: &StoreState) -> String {
    history_key_of(branch, &state.lineage.to_string(), state.serial.get())
}

fn history_key_of(branch: &BranchName, lineage: &str, serial: u64) -> String {
    format!("{STATES_DIR}{}/{lineage}-{serial}{JSON_SUFFIX}", encode_branch(branch))
}

fn lock_key(branch: &BranchName) -> String {
    format!("{LOCKS_DIR}{}{JSON_SUFFIX}", encode_branch(branch))
}

fn object_key(digest: &Digest) -> String {
    format!("{OBJECTS_DIR}{}", digest.as_str())
}

/// The branch a key like `states/<branch>.json` names; `None` for a key that is not one.
fn branch_of_key(key: &str, dir: &str) -> Option<BranchName> {
    decode_branch(key.strip_prefix(dir)?.strip_suffix(JSON_SUFFIX)?)
}

fn stale_push() -> Error {
    Error::StalePush { pulled_serial: None, remote_serial: None }
}

/// What a pointer write has to be conditioned on.
enum Condition {
    Create,
    Replace(ETag),
}

/// Models in a bucket, shared through conditional writes.
pub struct BucketStore {
    location: String,
    label: String,
    bucket: Bucket,
    local: LocalDirStore,
    cache: Cache,
    config: StoreConfig,
    services: Services,
}

impl BucketStore {
    /// The store for `location` (`s3://bucket/prefix?...`, as the spec wrote it) whose working copy
    /// is `working_copy`. Credentials, endpoint and region the spec leaves out come from the
    /// environment of `services`. Fails with `InvalidStoreSpec` for a location that does not
    /// parse, and with `MissingCredentials` when no credential source is complete; nothing is
    /// requested and nothing is created on disk yet.
    pub fn open(
        project: &GitRepo,
        location: &str,
        working_copy: &Path,
        config: StoreConfig,
        services: Services,
    ) -> Result<Self, Error> {
        config.validate()?;
        let parsed: S3Location = location.parse()?;
        let label = parsed.label();
        let bucket = Bucket::open(&parsed, &config.object_store, services.clone(), services.env(), services.pause())?;
        let local_dir = working_copy.join(LOCAL_DIR);
        let local_dir = local_dir.to_str().ok_or_else(|| Error::InvalidStoreSpec {
            input: format!("{}:{label}", BackendId::OBJECT_STORE),
            reason: "the working copy directory is not valid UTF-8",
        })?;
        let local = LocalDirStore::new(project, local_dir, config.clone(), services.clone())?;
        let cache = Cache::new(working_copy, &label, &config);
        Ok(Self { location: location.to_owned(), label, bucket, local, cache, config, services })
    }

    fn corrupt(&self, key: &str, reason: &'static str) -> Error {
        Error::CorruptStore { store: self.label.clone(), key: key.to_owned(), reason }
    }

    fn wire_corrupt(&self, key: &str, error: WireError) -> Error {
        self.corrupt(key, error.reason())
    }

    fn encoded<T>(&self, key: &str, encoded: Result<T, WireError>) -> Result<T, Error> {
        encoded.map_err(|e| self.wire_corrupt(key, e))
    }

    /// Whether the object at `key` holds exactly `bytes`: what tells a write of ours that landed
    /// before its answer was lost from one somebody else made.
    fn landed(&self, key: &str, bytes: &[u8]) -> Result<Option<ETag>, Error> {
        Ok(self.bucket.get(key)?.filter(|got| got.bytes == bytes).map(|got| got.etag))
    }

    /// Makes sure the cache has the object `digest`, fetching it from the bucket if it lacks it or
    /// holds a damaged copy. A state naming an object the bucket lacks is a damaged store.
    fn ensure_object(&self, digest: &Digest) -> Result<(), Error> {
        if matches!(self.cache.object(digest), Ok(Some(_))) {
            return Ok(());
        }
        let key = object_key(digest);
        let got = self.bucket.get(&key)?.ok_or_else(|| self.corrupt(&key, "is named by a state but is missing"))?;
        self.cache.put_object(digest, &got.bytes)
    }

    fn fetch_branch(&self, branch: &BranchName) -> Result<(), Error> {
        let key = pointer_key(branch);
        let Some(got) = self.bucket.get(&key)? else {
            // Deleted between the listing and the read.
            return self.cache.drop_pointer(branch);
        };
        let pointer = Pointer::parse(&got.bytes, self.cache.limits()).map_err(|e| self.wire_corrupt(&key, e))?;
        if let Pointer::Model(state) = &pointer {
            for digest in state.files.values() {
                self.ensure_object(digest)?;
            }
        }
        let text = String::from_utf8(got.bytes).map_err(|_| self.wire_corrupt(&key, WireError::Malformed))?;
        self.cache.put_pointer(branch, &got.etag, &text)
    }

    /// The cached pointer of `branch`; a pointer file that does not read counts as none, so the
    /// next fetch replaces it.
    fn cached_pointer(&self, branch: &BranchName) -> Result<Option<CachedPointer>, Error> {
        match self.cache.pointer(branch) {
            Err(Error::CorruptStore { .. }) => Ok(None),
            other => other,
        }
    }

    /// The model a pointer names, from the cache. Fails like a read of any model: past the limits,
    /// or not loading.
    fn cached_model(&self, branch: &BranchName, cached: &CachedPointer) -> Result<Option<StoredModel>, Error> {
        let Some(files) = self.cache.model_files(branch, cached)? else {
            return Ok(None);
        };
        let Some(revision) = cached.revision()? else {
            return Ok(None);
        };
        self.model_of(files, revision, cached.meta())
    }

    fn model_of(
        &self,
        files: CelFiles,
        revision: Revision,
        meta: Option<StateMeta>,
    ) -> Result<Option<StoredModel>, Error> {
        self.config.model_limits.check(&files)?;
        check_cel_files(&files)?;
        Ok(Some(StoredModel { content: ContentId::of_files(&files), files: Arc::new(files), revision, meta }))
    }

    fn lock_info(&self, branch: &BranchName, body: &LockBody, etag: &ETag) -> Result<LockInfo, Error> {
        Ok(LockInfo {
            id: body.id.clone(),
            branch: branch.clone(),
            owner: body.owner.clone(),
            operation: body.operation,
            created_ms: body.created_ms,
            expires_ms: body.expires_ms,
            version: lock_version_of(etag)?,
        })
    }

    fn parse_lock(&self, key: &str, bytes: &[u8]) -> Result<LockBody, Error> {
        LockBody::parse(bytes).map_err(|e| self.wire_corrupt(key, e))
    }

    fn locked_by(request: &LockRequest<'_>, held: &LockBody) -> Error {
        Error::RemoteLocked {
            branch: request.branch.to_string(),
            owner: held.owner.clone(),
            operation: held.operation.to_string(),
            expires_ms: held.expires_ms,
        }
    }

    /// Writes the objects a push names that the remote may lack: those the pointer last seen does
    /// not already name.
    fn upload_objects(&self, local: &StoredModel, state: &StoreState, seen: Option<&StoreState>) -> Result<(), Error> {
        let known: BTreeSet<&Digest> = seen.map(|s| s.files.values().collect()).unwrap_or_default();
        for (path, digest) in &state.files {
            if known.contains(digest) {
                continue;
            }
            let text = local
                .files
                .get(path)
                .ok_or_else(|| self.corrupt(&object_key(digest), "is not in the model being pushed"))?;
            // An object that exists already is the same bytes: its name is their hash.
            self.bucket.create(&object_key(digest), text.as_bytes())?;
        }
        Ok(())
    }

    /// Makes the cache match what a push or delete just wrote.
    fn remember(&self, branch: &BranchName, local: Option<&StoredModel>, etag: &ETag, text: &str) -> Result<(), Error> {
        if let Some(local) = local {
            for text in local.files.values() {
                self.cache.put_object(&Digest::of(text.as_bytes()), text.as_bytes())?;
            }
        }
        self.cache.put_pointer(branch, etag, text)
    }
}

impl ModelStore for BucketStore {
    fn backend(&self) -> BackendId {
        BackendId::OBJECT_STORE
    }

    fn location(&self) -> &str {
        &self.location
    }

    fn keeps_meta(&self) -> bool {
        true
    }

    fn refs_in_project(&self) -> bool {
        false
    }

    fn tracks_checkout(&self) -> bool {
        false
    }

    fn forks_base_model(&self) -> bool {
        false
    }

    fn branches(&self) -> Result<Vec<BranchName>, Error> {
        self.local.branches()
    }

    fn content_at(&self, at: &ModelAt<'_>) -> Result<Option<ContentId>, Error> {
        self.local.content_at(at)
    }

    fn read(&self, at: &ModelAt<'_>) -> Result<Option<StoredModel>, Error> {
        self.local.read(at)
    }

    fn write(&self, req: &WriteRequest<'_>) -> Result<Revision, Error> {
        self.local.write(req)
    }

    fn delete(&self, branch: &BranchName, expected: &Revision, when_ms: u64) -> Result<(), Error> {
        self.local.delete(branch, expected, when_ms)
    }

    fn layer_store(&self) -> Result<Arc<dyn LayerStore>, Error> {
        self.local.layer_store()
    }

    fn remote(&self) -> Option<&dyn RemoteState> {
        Some(self)
    }
}

impl RemoteState for BucketStore {
    fn lock_mode(&self) -> LockMode {
        LockMode::Explicit
    }

    /// Lists `states/`, reads the pointer of every branch whose ETag differs from the cached one,
    /// and fetches the objects of each changed model the cache lacks. A pointer that is gone from
    /// the bucket leaves the cache. A branch whose state or objects are refused stops the fetch,
    /// naming the key; branches fetched before it stay cached. Nothing local changes when the
    /// listing itself fails.
    fn fetch(&self) -> Result<Fetched, Error> {
        let listing = self.bucket.list_dir(STATES_DIR)?;
        let mut listed = BTreeSet::new();
        for entry in &listing.objects {
            let Some(branch) = branch_of_key(&entry.key, STATES_DIR) else {
                continue;
            };
            let unchanged = self.cached_pointer(&branch)?.is_some_and(|cached| cached.etag == entry.etag);
            if !unchanged {
                self.fetch_branch(&branch)?;
            }
            listed.insert(branch);
        }
        for branch in self.cache.pointer_branches()? {
            if !listed.contains(&branch) {
                self.cache.drop_pointer(&branch)?;
            }
        }
        Ok(Fetched::default())
    }

    fn read_remote(&self, branch: &BranchName) -> Result<Option<StoredModel>, Error> {
        match self.cached_pointer(branch)? {
            Some(cached) => self.cached_model(branch, &cached),
            None => Ok(None),
        }
    }

    /// Reads `states/<branch>/<lineage>-<serial>.json` for the serial `revision` starts with, in
    /// the lineage of the pointer last fetched. `None` when that history object, or an object it
    /// names, has been cleared from the bucket: a merge without a base is the safe answer there.
    fn read_remote_at(&self, branch: &BranchName, revision: &Revision) -> Result<Option<StoredModel>, Error> {
        let (Some(serial), Some(cached)) = (serial_of_revision(revision), self.cached_pointer(branch)?) else {
            return Ok(None);
        };
        let lineage = match &cached.pointer {
            Pointer::Model(state) => state.lineage.clone(),
            Pointer::Deleted(marker) => marker.lineage.clone(),
        };
        let key = history_key_of(branch, lineage.as_str(), serial.get());
        let Some(got) = self.bucket.get(&key)? else {
            return Ok(None);
        };
        let state = self.encoded(&key, StoreState::parse(&got.bytes, self.cache.limits()))?;
        if state.serial != serial || state.lineage != lineage {
            return Err(self.corrupt(&key, "is not the version its name says"));
        }
        let mut files = CelFiles::new();
        for (path, digest) in &state.files {
            let text = match self.cache.object(digest) {
                Ok(Some(text)) => text,
                _ => {
                    let Some(object) = self.bucket.get(&object_key(digest))? else {
                        return Ok(None);
                    };
                    self.cache.put_object(digest, &object.bytes)?;
                    String::from_utf8(object.bytes)
                        .map_err(|_| self.corrupt(&object_key(digest), "is not UTF-8 text"))?
                }
            };
            files.insert(path.clone(), text);
        }
        self.model_of(files, revision.clone(), Some(state.meta()))
    }

    fn adopt(&self, branch: &BranchName, expected: Option<&Revision>) -> Result<Revision, Error> {
        let theirs = self.read_remote(branch)?.ok_or_else(|| Error::NoStoredModel { branch: branch.to_string() })?;
        let expected = match expected {
            Some(revision) => Expected::At(revision.clone()),
            None => Expected::Absent,
        };
        self.local.write(&WriteRequest {
            branch,
            files: &theirs.files,
            meta: theirs.meta.as_ref(),
            expected: &expected,
            merged_from: None,
            when_ms: self.services.now_millis(),
        })
    }

    fn remote_branches(&self) -> Result<Vec<BranchName>, Error> {
        let mut branches = Vec::new();
        for branch in self.cache.pointer_branches()? {
            if matches!(self.cached_pointer(&branch)?, Some(CachedPointer { pointer: Pointer::Model(_), .. })) {
                branches.push(branch);
            }
        }
        Ok(branches)
    }

    /// Writes the objects, then the history object of the new version with `If-None-Match`, then
    /// the pointer with `If-Match` on the ETag last seen (or `If-None-Match` when the branch has no
    /// model, or `If-Match` on the deletion marker of a deleted one). A write that finds its key
    /// taken is a stale push, unless the key holds exactly the bytes being written: that is this
    /// push having landed before an answer was lost. The cache changes only after the pointer
    /// landed, so a push that fails earlier leaves the old model usable.
    fn push(
        &self,
        branch: &BranchName,
        local: &StoredModel,
        expected: Option<&Revision>,
    ) -> Result<PushReceipt, Error> {
        let key = pointer_key(branch);
        let meta = local.meta.as_ref().ok_or_else(|| Error::PushRejected {
            reference: branch.to_string(),
            reason: "the model carries no state metadata".to_owned(),
        })?;
        let cached = self.cached_pointer(branch)?;
        let seen_revision = match &cached {
            Some(cached) => cached.revision()?,
            None => None,
        };
        let (condition, seen) = match (&cached, expected) {
            (None, None) => (Condition::Create, None),
            (Some(CachedPointer { etag, pointer: Pointer::Deleted(_) }), None) => {
                (Condition::Replace(etag.clone()), None)
            }
            (Some(CachedPointer { etag, pointer: Pointer::Model(seen) }), Some(expected))
                if seen_revision.as_ref() == Some(expected) =>
            {
                (Condition::Replace(etag.clone()), Some(seen))
            }
            _ => return Err(stale_push()),
        };
        let state = StoreState::of_model(&local.files, meta);
        let text = self.encoded(&key, state.encode())?;
        self.upload_objects(local, &state, seen)?;

        let history = history_key(branch, &state);
        let taken = match self.bucket.create(&history, text.as_bytes())? {
            BucketCreate::Created(_) => false,
            BucketCreate::AlreadyExists => self.landed(&history, text.as_bytes())?.is_none(),
        };
        if taken {
            return Err(stale_push());
        }

        let written = match condition {
            Condition::Create => match self.bucket.create(&key, text.as_bytes())? {
                BucketCreate::Created(etag) => Some(etag),
                BucketCreate::AlreadyExists => self.landed(&key, text.as_bytes())?,
            },
            Condition::Replace(etag) => match self.bucket.replace(&key, text.as_bytes(), &etag)? {
                BucketReplace::Replaced(etag) => Some(etag),
                BucketReplace::Stale => self.landed(&key, text.as_bytes())?,
            },
        };
        let etag = written.ok_or_else(stale_push)?;
        let revision = revision_of(state.serial, &etag)?;
        let warnings = match self.remember(branch, Some(local), &etag, &text) {
            Ok(()) => Vec::new(),
            Err(e) => vec![format!("the push landed but the local copy of the remote could not be updated: {e}")],
        };
        Ok(PushReceipt { revision, records_pushed: Vec::new(), warnings })
    }

    /// Records are not part of the object-store backend yet, so there is none to send.
    fn push_records(&self) -> Result<RecordsReceipt, Error> {
        Ok(RecordsReceipt::default())
    }

    /// Records are not part of the object-store backend yet, so none arrives and none is merged.
    fn advance_records(&self, _limits: &NarrationLimits) -> Result<RecordsAdvance, Error> {
        Ok(RecordsAdvance::default())
    }

    /// Records are not part of the object-store backend yet, so none is ahead, behind or diverged.
    fn record_standing(&self) -> Result<RecordStanding, Error> {
        Ok(RecordStanding::default())
    }

    /// Replaces the pointer with a deletion marker (the lineage, one serial up) under `If-Match`:
    /// the bucket is never written with a DELETE. The history stays.
    fn push_delete(&self, branch: &BranchName, expected: &Revision) -> Result<(), Error> {
        let key = pointer_key(branch);
        let cached = self.cached_pointer(branch)?;
        let seen_revision = match &cached {
            Some(cached) => cached.revision()?,
            None => None,
        };
        let (etag, state) = match &cached {
            Some(CachedPointer { etag, pointer: Pointer::Model(state) })
                if seen_revision.as_ref() == Some(expected) =>
            {
                (etag, state)
            }
            _ => return Err(stale_push()),
        };
        let marker = Deletion { lineage: state.lineage.clone(), serial: state.serial.next()? };
        let text = self.encoded(&key, marker.encode())?;
        let written = match self.bucket.replace(&key, text.as_bytes(), etag)? {
            BucketReplace::Replaced(etag) => Some(etag),
            BucketReplace::Stale => self.landed(&key, text.as_bytes())?,
        };
        let etag = written.ok_or_else(stale_push)?;
        self.remember(branch, None, &etag, &text)
    }

    fn working_state(&self, branch: &BranchName) -> Result<WorkingState, Error> {
        self.cache.working_state(branch)
    }

    fn set_working_state(
        &self,
        branch: &BranchName,
        expected: &WorkingState,
        state: &WorkingState,
    ) -> Result<(), Error> {
        self.cache.swap_working_state(branch, expected, state)
    }

    /// Takes the lock with `If-None-Match`. A lock that exists is taken over with `If-Match` on the
    /// ETag read when it has been released or has expired, so two takeovers cannot both win;
    /// one still held fails with `RemoteLocked`.
    fn acquire(&self, request: &LockRequest<'_>) -> Result<Option<LockInfo>, Error> {
        let key = lock_key(request.branch);
        let ttl_ms = u64::try_from(request.ttl.as_millis()).unwrap_or(u64::MAX);
        let body = LockBody {
            created_ms: request.now_ms,
            expires_ms: request.now_ms.saturating_add(ttl_ms),
            id: request.id.clone(),
            operation: request.operation,
            owner: request.owner.to_owned(),
            released: false,
        };
        let text = self.encoded(&key, body.encode())?;
        let mut last_seen = None;
        for _ in 0..self.config.lock_attempts {
            let etag = match self.bucket.create(&key, text.as_bytes())? {
                BucketCreate::Created(etag) => etag,
                BucketCreate::AlreadyExists => {
                    let Some(got) = self.bucket.get(&key)? else {
                        continue;
                    };
                    if got.bytes == text.as_bytes() {
                        // This very request landed before its answer was lost.
                        got.etag
                    } else {
                        let held = self.parse_lock(&key, &got.bytes)?;
                        if !held.released && held.expires_ms > request.now_ms {
                            return Err(Self::locked_by(request, &held));
                        }
                        match self.bucket.replace(&key, text.as_bytes(), &got.etag)? {
                            BucketReplace::Replaced(etag) => etag,
                            BucketReplace::Stale => {
                                last_seen = Some(held);
                                continue;
                            }
                        }
                    }
                }
            };
            return Ok(Some(self.lock_info(request.branch, &body, &etag)?));
        }
        match last_seen {
            Some(held) => Err(Self::locked_by(request, &held)),
            None => Err(Error::StoreUnavailable { store: self.label.clone(), operation: "take the lock" }),
        }
    }

    /// Writes the lock back as released, under `If-Match`, if it still has the version `held`
    /// carries. A lock that is gone, was taken over or changed under the write is not touched.
    fn release(&self, held: &LockInfo) -> Result<(), Error> {
        let key = lock_key(&held.branch);
        let Some(got) = self.bucket.get(&key)? else {
            return Ok(());
        };
        if lock_version_of(&got.etag)? != held.version {
            return Ok(());
        }
        let body = self.parse_lock(&key, &got.bytes)?;
        if body.released {
            return Ok(());
        }
        let text = self.encoded(&key, LockBody { released: true, ..body }.encode())?;
        // A stale answer means someone else changed the lock since it was read: nothing of ours is left to release.
        self.bucket.replace(&key, text.as_bytes(), &got.etag).map(|_| ())
    }

    fn current_lock(&self, branch: &BranchName) -> Result<Option<LockInfo>, Error> {
        let key = lock_key(branch);
        let Some(got) = self.bucket.get(&key)? else {
            return Ok(None);
        };
        let body = self.parse_lock(&key, &got.bytes)?;
        if body.released {
            return Ok(None);
        }
        self.lock_info(branch, &body, &got.etag).map(Some)
    }

    /// Finds the held lock with `id` among `locks/` and writes it back as released under `If-Match`.
    /// A lock file that cannot be read is skipped: it cannot be the one asked for.
    fn force_unlock(&self, id: &LockId) -> Result<LockInfo, Error> {
        for _ in 0..self.config.lock_attempts {
            let mut found = None;
            for entry in self.bucket.list_dir(LOCKS_DIR)?.objects {
                let Some(branch) = branch_of_key(&entry.key, LOCKS_DIR) else {
                    continue;
                };
                let Some(got) = self.bucket.get(&entry.key)? else {
                    continue;
                };
                if let Ok(body) = LockBody::parse(&got.bytes)
                    && !body.released
                    && body.id == *id
                {
                    found = Some((branch, body, got.etag));
                    break;
                }
            }
            let Some((branch, body, etag)) = found else {
                return Err(Error::UnknownLock(id.to_string()));
            };
            let key = lock_key(&branch);
            let text = self.encoded(&key, LockBody { released: true, ..body.clone() }.encode())?;
            if let BucketReplace::Replaced(_) = self.bucket.replace(&key, text.as_bytes(), &etag)? {
                return self.lock_info(&branch, &body, &etag);
            }
        }
        Err(Error::StoreUnavailable { store: self.label.clone(), operation: "clear the lock" })
    }
}
