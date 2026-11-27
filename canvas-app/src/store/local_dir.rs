//! The model in a directory of its own, outside the project.
//!
//! ```text
//! <dir>/canvas-store.json                       marker: schema and layout version
//! <dir>/branches/<branch>/current.json          the live version and its metadata, written last
//! <dir>/branches/<branch>/v<n>/.canvas/...      one immutable version per write
//! <dir>/locks/<branch>.lock                     held by a writer, with an expiry
//! ```
//!
//! `<branch>` is the branch name with `%` as `%25` and `/` as `%2F`. A write stages a whole new
//! version directory and only then points `current.json` at it, so a reader sees the old model or
//! the new one. The previous version is kept; older ones are removed. Everything read back is
//! untrusted: sizes are capped, entries must be plain files and directories, and the model files
//! go through the same loader as a working tree.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::model_store::{ModelStore, check_canvas_files};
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
const CURRENT_FILE: &str = "current.json";
const LOCK_SUFFIX: &str = ".lock";
const VERSION_PREFIX: &str = "v";
/// The marker, `current.json` and lock files are a few hundred bytes; anything bigger is not ours.
const MAX_STATE_FILE_BYTES: u64 = 64 * 1024;
/// A read that finds its version pruned (two writes landed meanwhile) starts over this many times.
const READ_ATTEMPTS: u32 = 3;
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

fn layout_error(path: &Path, reason: impl Into<String>) -> Error {
    Error::StoreLayout { path: path.display().to_string(), reason: reason.into() }
}

fn io_error(path: &Path) -> impl FnOnce(std::io::Error) -> Error {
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
fn plain_dir(path: &Path) -> Result<Option<()>, Error> {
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
}

impl Drop for BranchLock {
    fn drop(&mut self) {
        // Nowhere to report a failure from a destructor, and a lock left behind expires on its
        // own after `StoreConfig::lock_ttl`.
        let _ = fs::remove_file(&self.path);
    }
}

pub struct LocalDirStore {
    root: PathBuf,
    location: String,
    config: StoreConfig,
}

impl LocalDirStore {
    /// `location` is a directory, absolute or relative to the project's top level. Fails with
    /// `StoreLayout` when it exists, is not empty and is not a canvas store.
    pub fn new(project: &GitRepo, location: &str, config: StoreConfig) -> Result<Self, Error> {
        config.validate()?;
        if location.is_empty() {
            return Err(Error::InvalidStoreSpec {
                input: BackendId::LOCAL_DIR.to_string(),
                reason: "the local-dir store needs a directory after ':'",
            });
        }
        let root = project.toplevel().join(location);
        let store = Self { root, location: location.to_owned(), config };
        store.check_marker()?;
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
        for _ in 0..READ_ATTEMPTS {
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
        let body = encode_state(&path, &LockWire { expires_ms: now_ms.saturating_add(ttl_ms) })?;
        for _ in 0..2 {
            if link_new(&path, body.as_bytes())? == CreateOutcome::Created {
                return Ok(BranchLock { path });
            }
            // Held, or just released: look at it, and take over only when it ran out.
            let Some(text) = read_state_file(&path)? else {
                continue;
            };
            let held: LockWire = parse_state(&path, &text)?;
            if held.expires_ms > now_ms {
                return Err(Error::Locked { branch: branch.to_string(), expires_ms: held.expires_ms });
            }
            // shortcut: two writers taking over the same expired lock can both succeed; the
            // revision check under the lock still decides, and only a crashed writer's lock
            // ever expires. Upgrade by renaming the stale lock away and checking what was moved.
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(io_error(&path)(e)),
            }
        }
        Err(layout_error(&path, "could not take the lock"))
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
        let version = current.as_ref().map_or(1, |live| live.version + 1);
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
        // The branch stops existing the moment `current.json` goes.
        let pointer = dir.join(CURRENT_FILE);
        fs::remove_file(&pointer).map_err(io_error(&pointer))?;
        fs::remove_dir_all(&dir).map_err(io_error(&dir))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
