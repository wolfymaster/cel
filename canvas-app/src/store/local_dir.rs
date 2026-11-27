//! The model in a directory of its own, outside the project.
//!
//! ```text
//! <dir>/canvas-store.json                       marker: schema and layout version
//! <dir>/branches/<branch>/current.json          the live version and its metadata, written last
//! <dir>/branches/<branch>/v<n>/.canvas/...      one immutable version per write
//! <dir>/branches/<branch>/floor.json            the last version of a deleted model
//! <dir>/locks/<branch>.lock                     held by a writer, with an expiry and its token
//! <dir>/layers/<layer>/v<n>/                    layer records (see `FileLayerStore`)
//! ```
//!
//! `<branch>` is the branch name with `%` as `%25` and `/` as `%2F`. A write stages a whole new
//! version directory and only then points `current.json` at it, so a reader sees the old model or
//! the new one. The previous version is kept; older ones are removed. Deleting a branch keeps
//! `floor.json`, so a model created again continues the numbering and a revision is never issued
//! twice. Everything read back is
//! untrusted: sizes are capped, entries must be plain files and directories, and the model files
//! go through the same loader as a working tree.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::file_layers::FileLayerStore;
use super::layers::LayerStore;
use super::model_store::{ModelStore, check_canvas_files};
use super::services::Services;
use super::types::{
    BackendId, BranchName, ContentId, Describes, Expected, Lineage, ModelAt, ProjectIdentity, Revision, Serial,
    StateMeta, StoredModel, WriteRequest,
};
use crate::config::StoreConfig;
use crate::error::Error;
use crate::fsutil::{CreateOutcome, commit_files, link_new, read_capped, write_atomic};
use crate::repo::GitRepo;
use crate::source::read_canvas_dir;

const MARKER_FILE: &str = "canvas-store.json";
const MARKER_SCHEMA: &str = "canvas.local-store";
const LAYOUT_VERSION: u32 = 1;
const BRANCHES_DIR: &str = "branches";
const LOCKS_DIR: &str = "locks";
const LAYERS_DIR: &str = "layers";
const CURRENT_FILE: &str = "current.json";
const FLOOR_FILE: &str = "floor.json";
const LOCK_SUFFIX: &str = ".lock";
const VERSION_PREFIX: &str = "v";
/// The marker, `current.json` and lock files are a few hundred bytes; anything bigger is not ours.
const MAX_STATE_FILE_BYTES: u64 = 64 * 1024;
/// Versions kept per branch: the live one and its predecessor.
const KEPT_VERSIONS: u64 = 2;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MarkerWire {
    schema: String,
    version: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CurrentWire {
    version: u64,
    meta: Option<MetaWire>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MetaWire {
    lineage: String,
    serial: u64,
    describes: Option<DescribesWire>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DescribesWire {
    project: String,
    commit: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LockWire {
    expires_ms: u64,
    /// Drawn by the holder; only the holder that drew it releases the lock.
    token: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FloorWire {
    version: u64,
}

struct Current {
    version: u64,
    meta: Option<StateMeta>,
}

fn meta_to_wire(meta: &StateMeta) -> MetaWire {
    MetaWire {
        lineage: meta.lineage.to_string(),
        serial: meta.serial.get(),
        describes: meta
            .describes
            .as_ref()
            .map(|d| DescribesWire { project: d.project.to_string(), commit: d.commit().to_owned() }),
    }
}

fn meta_from_wire(wire: MetaWire) -> Result<StateMeta, Error> {
    let describes = match wire.describes {
        Some(d) => Some(Describes::new(d.project.parse::<ProjectIdentity>()?, &d.commit)?),
        None => None,
    };
    Ok(StateMeta { lineage: wire.lineage.parse::<Lineage>()?, serial: Serial::new(wire.serial)?, describes })
}

fn encode_branch(branch: &BranchName) -> String {
    branch.as_str().replace('%', "%25").replace('/', "%2F")
}

/// The inverse of `encode_branch`; anything it would not have produced is refused.
fn decode_branch(encoded: &str) -> Option<BranchName> {
    let decoded = encoded.replace("%2F", "/").replace("%25", "%");
    let branch = BranchName::new(&decoded).ok()?;
    (encode_branch(&branch) == encoded).then_some(branch)
}

pub(super) fn layout_error(path: &Path, reason: impl Into<String>) -> Error {
    Error::StoreLayout { path: path.display().to_string(), reason: reason.into() }
}

pub(super) fn io_error(path: &Path) -> impl FnOnce(std::io::Error) -> Error {
    let path = path.display().to_string();
    move |source| Error::Io { path, source }
}

fn read_state_file(path: &Path) -> Result<Option<String>, Error> {
    read_capped(path, MAX_STATE_FILE_BYTES)
}

fn encode_state<T: Serialize>(path: &Path, value: &T) -> Result<String, Error> {
    serde_json::to_string_pretty(value).map(|text| text + "\n").map_err(|e| layout_error(path, e.to_string()))
}

fn parse_state<T: for<'de> Deserialize<'de>>(path: &Path, text: &str) -> Result<T, Error> {
    serde_json::from_str(text).map_err(|e| layout_error(path, e.to_string()))
}

/// `Ok(None)` when `path` does not exist, an error when it is not a real directory.
pub(super) fn plain_dir(path: &Path) -> Result<Option<()>, Error> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(Some(())),
        Ok(_) => Err(layout_error(path, "not a plain directory")),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error(path)(e)),
    }
}

/// A writer's claim on one branch, released when dropped.
struct BranchLock {
    path: PathBuf,
    token: String,
}

impl Drop for BranchLock {
    fn drop(&mut self) {
        // Only the file we wrote is ours to remove: after the lock expired another writer may
        // have taken it over. A lock left behind by a failure here expires on its own after
        // `StoreConfig::lock_ttl`, and nothing can report a failure from a destructor.
        let ours = read_state_file(&self.path)
            .ok()
            .flatten()
            .and_then(|text| serde_json::from_str::<LockWire>(&text).ok())
            .is_some_and(|held| held.token == self.token);
        if ours {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub struct LocalDirStore {
    root: PathBuf,
    location: String,
    config: StoreConfig,
    services: Services,
}

impl LocalDirStore {
    /// `location` is a directory, absolute or relative to the project's top level. Fails with
    /// `StoreLayout` when it exists, is not empty and is not a canvas store.
    pub fn new(project: &GitRepo, location: &str, config: StoreConfig, services: Services) -> Result<Self, Error> {
        config.validate()?;
        if location.is_empty() {
            return Err(Error::InvalidStoreSpec {
                input: BackendId::LOCAL_DIR.to_string(),
                reason: "the local-dir store needs a directory after ':'",
            });
        }
        let root = project.toplevel().join(location);
        let store = Self { root, location: location.to_owned(), config, services };
        store.check_marker()?;
        Ok(store)
    }

    /// Like `new`, for a directory that must already be a canvas store: fails with `StoreLayout`
    /// when it has no marker, whether it is missing, empty or something else.
    pub fn open_existing(
        project: &GitRepo,
        location: &str,
        config: StoreConfig,
        services: Services,
    ) -> Result<Self, Error> {
        let store = Self::new(project, location, config, services)?;
        if read_state_file(&store.marker_path())?.is_none() {
            return Err(layout_error(&store.root, format!("not a canvas store: it has no {MARKER_FILE}")));
        }
        Ok(store)
    }

    fn marker_path(&self) -> PathBuf {
        self.root.join(MARKER_FILE)
    }

    fn check_marker(&self) -> Result<(), Error> {
        match fs::metadata(&self.root) {
            Ok(meta) if !meta.is_dir() => return Err(layout_error(&self.root, "not a directory")),
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io_error(&self.root)(e)),
        }
        let path = self.marker_path();
        match read_state_file(&path)? {
            Some(text) => {
                let marker: MarkerWire = parse_state(&path, &text)?;
                if marker.schema != MARKER_SCHEMA || marker.version != LAYOUT_VERSION {
                    return Err(layout_error(&path, "not a version 1 canvas store"));
                }
            }
            None => {
                if fs::read_dir(&self.root).map_err(io_error(&self.root))?.next().is_some() {
                    return Err(layout_error(&self.root, "not empty and not a canvas store"));
                }
            }
        }
        Ok(())
    }

    fn ensure_marker(&self) -> Result<(), Error> {
        let marker = MarkerWire { schema: MARKER_SCHEMA.to_owned(), version: LAYOUT_VERSION };
        let path = self.marker_path();
        // An existing marker is the common case and was validated when the store was opened.
        link_new(&path, encode_state(&path, &marker)?.as_bytes()).map(|_: CreateOutcome| ())
    }

    fn branch_dir(&self, branch: &BranchName) -> PathBuf {
        self.root.join(BRANCHES_DIR).join(encode_branch(branch))
    }

    fn read_current(&self, branch: &BranchName) -> Result<Option<Current>, Error> {
        let dir = self.branch_dir(branch);
        if plain_dir(&dir)?.is_none() {
            return Ok(None);
        }
        let path = dir.join(CURRENT_FILE);
        let Some(text) = read_state_file(&path)? else {
            return Ok(None);
        };
        let wire: CurrentWire = parse_state(&path, &text)?;
        if wire.version == 0 {
            return Err(layout_error(&path, "version 0"));
        }
        let meta = wire.meta.map(meta_from_wire).transpose()?;
        Ok(Some(Current { version: wire.version, meta }))
    }

    fn load(&self, branch: &BranchName, current: &Current) -> Result<Option<StoredModel>, Error> {
        let version_dir = self.branch_dir(branch).join(format!("{VERSION_PREFIX}{}", current.version));
        if plain_dir(&version_dir)?.is_none() {
            return Ok(None);
        }
        let files = match read_canvas_dir(&version_dir, &self.config.model_limits) {
            Ok(files) => files,
            Err(Error::MissingCanvas(_)) => return Err(layout_error(&version_dir, "has no .canvas directory")),
            Err(other) => return Err(other),
        };
        let content = ContentId::of_files(&files);
        Ok(Some(StoredModel {
            files: Arc::new(files),
            content,
            revision: Revision::of_version(current.version),
            meta: current.meta.clone(),
        }))
    }

    fn read_branch(&self, branch: &BranchName) -> Result<Option<StoredModel>, Error> {
        for _ in 0..self.config.read_attempts {
            let Some(current) = self.read_current(branch)? else {
                return Ok(None);
            };
            if let Some(model) = self.load(branch, &current)? {
                return Ok(Some(model));
            }
        }
        Err(layout_error(&self.branch_dir(branch), "the live version keeps disappearing"))
    }

    fn lock(&self, branch: &BranchName, now_ms: u64) -> Result<BranchLock, Error> {
        let path = self.root.join(LOCKS_DIR).join(format!("{}{LOCK_SUFFIX}", encode_branch(branch)));
        let ttl_ms = u64::try_from(self.config.lock_ttl.as_millis()).unwrap_or(u64::MAX);
        let token = self.services.token();
        let body = encode_state(&path, &LockWire { expires_ms: now_ms.saturating_add(ttl_ms), token: token.clone() })?;
        for _ in 0..self.config.lock_attempts {
            if link_new(&path, body.as_bytes())? == CreateOutcome::Created {
                return Ok(BranchLock { path, token });
            }
            // Held, or just released: look at it, and take over only when it ran out.
            let Some(text) = read_state_file(&path)? else {
                continue;
            };
            let held: LockWire = parse_state(&path, &text)?;
            if held.expires_ms > now_ms {
                return Err(Error::Locked { branch: branch.to_string(), expires_ms: held.expires_ms });
            }
            self.clear_expired(&path, &text)?;
        }
        Err(layout_error(&path, "could not take the lock"))
    }

    /// Removes the lock at `path` if it still holds `expired`, the text that was seen to have run
    /// out. The lock is first renamed to a name only this call uses, so of several writers
    /// clearing the same lock exactly one gets the file, and only then is what it got compared:
    /// a lock another writer took over in the meantime is put back, not deleted.
    ///
    /// shortcut: between the rename and the put-back that fresh lock is absent for a moment, and
    /// a third writer arriving then can take it. Closing that needs `flock`, which a store on a
    /// network file system cannot rely on.
    fn clear_expired(&self, path: &Path, expired: &str) -> Result<(), Error> {
        let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let parked = path.with_file_name(format!("{name}.stale-{}", self.services.token()));
        match fs::rename(path, &parked) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io_error(path)(e)),
        }
        if read_state_file(&parked)?.as_deref() != Some(expired) {
            match fs::hard_link(&parked, path) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(io_error(path)(e)),
            }
        }
        fs::remove_file(&parked).map_err(io_error(&parked))
    }

    /// The last version a deleted model of `branch` had, `0` when none was deleted.
    fn read_floor(&self, branch: &BranchName) -> Result<u64, Error> {
        let path = self.branch_dir(branch).join(FLOOR_FILE);
        match read_state_file(&path)? {
            Some(text) => Ok(parse_state::<FloorWire>(&path, &text)?.version),
            None => Ok(0),
        }
    }

    fn prune(&self, branch_dir: &Path, live: u64) {
        let Ok(entries) = fs::read_dir(branch_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let version =
                entry.file_name().to_str().and_then(|name| name.strip_prefix(VERSION_PREFIX)?.parse::<u64>().ok());
            if version.is_some_and(|v| v.saturating_add(KEPT_VERSIONS) <= live) {
                // Best effort: a version that stays costs disk space only, and the next write
                // removes it.
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
}

impl ModelStore for LocalDirStore {
    fn backend(&self) -> BackendId {
        BackendId::LOCAL_DIR
    }

    fn location(&self) -> &str {
        &self.location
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
        self.ensure_marker()?;
        Ok(Arc::new(FileLayerStore::new(self.root.join(LAYERS_DIR), &self.config, self.services.clone())))
    }

    fn branches(&self) -> Result<Vec<BranchName>, Error> {
        let dir = self.root.join(BRANCHES_DIR);
        if plain_dir(&dir)?.is_none() {
            return Ok(Vec::new());
        }
        let mut found = BTreeSet::new();
        for entry in fs::read_dir(&dir).map_err(io_error(&dir))? {
            let entry = entry.map_err(io_error(&dir))?;
            let path = entry.path();
            let name = entry.file_name().into_string().map_err(|_| layout_error(&path, "name is not UTF-8"))?;
            let branch = decode_branch(&name).ok_or_else(|| layout_error(&path, "not a branch directory"))?;
            if self.read_current(&branch)?.is_some() {
                found.insert(branch);
            }
        }
        Ok(found.into_iter().collect())
    }

    fn content_at(&self, at: &ModelAt<'_>) -> Result<Option<ContentId>, Error> {
        Ok(self.read(at)?.map(|model| model.content))
    }

    /// A `Revision` other than the current one is read from the version directory the store still
    /// keeps (the last `KEPT_VERSIONS`), without its metadata: only `current.json` records that.
    fn read(&self, at: &ModelAt<'_>) -> Result<Option<StoredModel>, Error> {
        match at {
            ModelAt::Working { branch } | ModelAt::Branch(branch) => self.read_branch(branch),
            ModelAt::Revision { branch, rev } => {
                let Some(version) = rev.as_str().strip_prefix('s').and_then(|n| n.parse::<u64>().ok()) else {
                    return Ok(None);
                };
                match self.read_current(branch)? {
                    Some(current) if current.version == version => self.load(branch, &current),
                    Some(_) => self.load(branch, &Current { version, meta: None }),
                    None => Ok(None),
                }
            }
            ModelAt::ProjectRev(_) => {
                Err(Error::UnsupportedModelAt { backend: BackendId::LOCAL_DIR.to_string(), what: "a project revision" })
            }
        }
    }

    fn write(&self, req: &WriteRequest<'_>) -> Result<Revision, Error> {
        check_canvas_files(req.files)?;
        self.ensure_marker()?;
        let _lock = self.lock(req.branch, req.when_ms)?;
        let current = self.read_current(req.branch)?;
        let stale = || Error::StaleModel { branch: req.branch.to_string() };
        match (req.expected, &current) {
            (Expected::Absent, Some(_)) => return Err(Error::ModelExists(req.branch.to_string())),
            (Expected::At(_), None) => return Err(stale()),
            (Expected::At(revision), Some(live)) if Revision::of_version(live.version) != *revision => {
                return Err(stale());
            }
            _ => {}
        }
        if let Some(live) = &current
            && let Some(stored) = self.load(req.branch, live)?
            && *stored.files == *req.files
            && stored.meta.as_ref() == req.meta
        {
            return Ok(stored.revision);
        }
        let previous = current.as_ref().map_or(0, |live| live.version).max(self.read_floor(req.branch)?);
        let version = previous
            .checked_add(1)
            .ok_or_else(|| layout_error(&self.branch_dir(req.branch), "version counter overflows"))?;
        let branch_dir = self.branch_dir(req.branch);
        let version_dir = branch_dir.join(format!("{VERSION_PREFIX}{version}"));
        // A crash after staging but before `current.json` leaves a directory nobody points at.
        if fs::symlink_metadata(&version_dir).is_ok() {
            fs::remove_dir_all(&version_dir).map_err(io_error(&version_dir))?;
        }
        fs::create_dir_all(version_dir.join(".canvas")).map_err(io_error(&version_dir))?;
        let writes: Vec<_> =
            req.files.iter().map(|(path, text)| (version_dir.join(path), text.clone().into_bytes())).collect();
        commit_files(&writes, &[])?;
        let wire = CurrentWire { version, meta: req.meta.map(meta_to_wire) };
        let pointer = branch_dir.join(CURRENT_FILE);
        write_atomic(&pointer, encode_state(&pointer, &wire)?.as_bytes())?;
        self.prune(&branch_dir, version);
        Ok(Revision::of_version(version))
    }

    fn delete(&self, branch: &BranchName, expected: &Revision, when_ms: u64) -> Result<(), Error> {
        let _lock = self.lock(branch, when_ms)?;
        let current = self.read_current(branch)?.ok_or_else(|| Error::NoStoredModel { branch: branch.to_string() })?;
        if Revision::of_version(current.version) != *expected {
            return Err(Error::StaleModel { branch: branch.to_string() });
        }
        let dir = self.branch_dir(branch);
        let floor = dir.join(FLOOR_FILE);
        write_atomic(&floor, encode_state(&floor, &FloorWire { version: current.version })?.as_bytes())?;
        // The branch stops existing the moment `current.json` goes; the floor stays.
        let pointer = dir.join(CURRENT_FILE);
        fs::remove_file(&pointer).map_err(io_error(&pointer))?;
        for entry in fs::read_dir(&dir).map_err(io_error(&dir))? {
            let entry = entry.map_err(io_error(&dir))?;
            if entry.file_name() == FLOOR_FILE {
                continue;
            }
            let path = entry.path();
            let removed = if entry.file_type().map_err(io_error(&path))?.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            removed.map_err(io_error(&path))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::testutil::scratch_repo;

    const NOW_MS: u64 = 1_000_000;

    fn store_in(dir: &Path) -> (tempfile::TempDir, LocalDirStore) {
        let (project, repo) = scratch_repo();
        let store = LocalDirStore::new(
            &repo,
            dir.to_str().expect("utf8"),
            StoreConfig::default(),
            Services::system().expect("services"),
        )
        .expect("store");
        (project, store)
    }

    fn after_ttl(store: &LocalDirStore) -> u64 {
        NOW_MS + u64::try_from(store.config.lock_ttl.as_millis()).expect("ttl") + 1
    }

    #[test]
    fn test_local_dir_lock_release_leaves_a_lock_taken_over_meanwhile() {
        let dir = tempfile::tempdir().expect("dir");
        let (_project, store) = store_in(dir.path());
        let branch = BranchName::new("main").expect("branch");
        let first = store.lock(&branch, NOW_MS).expect("first");
        let second = store.lock(&branch, after_ttl(&store)).expect("takes over the expired lock");
        drop(first);
        let result = store.lock(&branch, after_ttl(&store));
        assert!(matches!(result, Err(Error::Locked { .. })), "the new holder's lock survived: {:?}", result.err());
        drop(second);
        drop(store.lock(&branch, NOW_MS).expect("released by its holder"));
    }

    #[test]
    fn test_local_dir_lock_takeover_leaves_nothing_behind() {
        let dir = tempfile::tempdir().expect("dir");
        let (_project, store) = store_in(dir.path());
        let branch = BranchName::new("main").expect("branch");
        // A writer that died holding the lock never drops its guard.
        std::mem::forget(store.lock(&branch, NOW_MS).expect("first"));
        let taken = store.lock(&branch, after_ttl(&store)).expect("takeover");
        drop(taken);
        let left: Vec<_> = fs::read_dir(dir.path().join(LOCKS_DIR)).expect("locks").collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn test_branch_encoding_round_trips_and_refuses_strangers() {
        for name in ["main", "feature/x", "a/b/c", "v1.2"] {
            let branch = BranchName::new(name).unwrap();
            assert_eq!(decode_branch(&encode_branch(&branch)), Some(branch), "{name}");
        }
        assert_eq!(encode_branch(&BranchName::new("a/b").unwrap()), "a%2Fb");
        for bad in ["a/b", "a%2fb", "a%zz", "%252F", "", ".hidden", "a%25b"] {
            assert_eq!(decode_branch(bad), None, "{bad:?}");
        }
    }
}
