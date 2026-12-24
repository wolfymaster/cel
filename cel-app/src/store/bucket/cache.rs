//! What the object-store backend keeps on this machine besides the local models: the cache of what
//! the last fetch (or push) saw in the bucket, and the working state of each branch.
//!
//! ```text
//! <root>/fetched/objects/<sha256>          a model file, verified against its name on write and on read
//! <root>/fetched/pointers/<branch>.json    the pointer a branch had when last seen: its bytes and real ETag
//! <root>/work/<branch>/<generation>.json   the working state of a branch, one file per change
//! <root>/fetched/records/<kind>/<layer>/v<n>   the newest version of a layer record the bucket had, as received
//! <root>/fetched/records/<kind>/<layer>/v<n>.refused   why that version was not kept, in place of the text
//! <root>/records/<kind>/<layer>.json        what a layer record last matched in the bucket
//! <root>/fetched/plans/[releases/]<name>.json   a plan or release as the bucket last had it
//! <root>/plans/[releases/]<name>.json   what a plan or release last matched in the bucket
//! ```
//!
//! `<kind>` is `layers` or `drafts`, `<layer>` the layer name with `/` as `%2F`.
//!
//! `<branch>` is the encoded branch name, as in the bucket's keys. A pointer is written after the
//! objects it names, so a cache that has a pointer has its model, and a crash in between leaves the
//! previous pointer in place.
//!
//! The working state changes by compare-and-swap without a lock: the state of generation `n` is
//! the file with the highest number, and a change creates file `n + 1` exclusively, so of two
//! processes that read generation `n` only one creates `n + 1` and the other finds it taken.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::client::ETag;
use super::wire::{Digest, Pointer, RecordKind, revision_of};
use crate::config::{ModelLimits, StoreConfig};
use crate::error::Error;
use crate::fsutil::{CreateOutcome, io_error, layout_error, link_new, read_capped, write_atomic};
use crate::plans::{DocumentKind, names_in};
use crate::releases::RELEASES_SUBDIR;
use crate::store::branch_key::{decode_branch, encode_branch};
use crate::store::file_layers::{decode_name, encode_name};
use crate::store::working_state::{working_state_from_text, working_state_to_text};
use crate::store::{BranchName, CelFiles, Revision, Services, StateMeta, WorkingState};

const FETCHED_DIR: &str = "fetched";
const OBJECTS_DIR: &str = "objects";
const POINTERS_DIR: &str = "pointers";
const WORK_DIR: &str = "work";
const RECORDS_DIR: &str = "records";
const VERSION_PREFIX: &str = "v";
const REFUSED_SUFFIX: &str = ".refused";
const MARK_FILE_VERSION: u32 = 1;
const MARK_SCHEMA: &str = "cel.record-mark";
/// A mark holds one record version as an escaped JSON string, which can take several times the
/// bytes of the version itself.
const MARK_SIZE_FACTOR: u64 = 8;
const JSON_SUFFIX: &str = ".json";
const POINTER_FILE_VERSION: u32 = 1;
/// The cache holds every branch's model: only the user may enter it.
const DIR_MODE: u32 = 0o700;
/// A working state or a pointer file is a few kilobytes at most; anything bigger is not ours.
const MAX_SMALL_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Generations of a working state kept below the live one: a reader that listed the directory a
/// moment ago still finds the generation it saw.
const KEPT_GENERATIONS: u64 = 2;
const PLANS_DIR: &str = "plans";
const PLAN_COPY_VERSION: u32 = 1;
/// Staging files of `link_new` are `.<file>.tmp<pid>-<n>`.
const STAGING_MARKER: &str = ".tmp";

/// The text of a pointer as it sits in the bucket, and the ETag the server gave it.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PointerFileWire {
    etag: String,
    state: String,
    version: u32,
}

/// What a layer record last matched in the bucket: the version of the bucket's record the local
/// record was last level with, and the local record's version then. A local version other than
/// `matched_local` means the record changed here since; a bucket version above `matched_remote`
/// means it changed there. The counters are independent: the bucket numbers record versions
/// itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Mark {
    /// The text of the bucket's version `matched_remote`, which is the common ancestor of a merge;
    /// `None` when that version removed the record.
    pub(super) base: Option<String>,
    pub(super) matched_local: u64,
    pub(super) matched_remote: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MarkWire {
    base: Option<String>,
    matched_local: u64,
    matched_remote: u64,
    schema: String,
    version: u32,
}

/// What a fetch kept of one version of a record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum FetchedBody {
    /// The text as the bucket sent it. It is untrusted: the reader decides whether it is a record.
    Text(String),
    /// The bucket sent something this client does not keep (too large, not UTF-8); carries why.
    Refused(String),
}

/// The newest version of a record that a fetch brought in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FetchedRecord {
    pub(super) version: u64,
    pub(super) body: FetchedBody,
}

/// A version of a fetched record on disk.
struct VersionFile {
    version: u64,
    path: PathBuf,
    refused: bool,
}

/// What a branch's pointer was when the cache last saw it.
#[derive(Clone, Debug)]
pub(super) struct CachedPointer {
    pub(super) etag: ETag,
    pub(super) pointer: Pointer,
}

impl CachedPointer {
    /// The revision of the model, `None` for a deletion marker.
    pub(super) fn revision(&self) -> Result<Option<Revision>, Error> {
        match &self.pointer {
            Pointer::Model(state) => revision_of(state.serial, &self.etag).map(Some),
            Pointer::Deleted(_) => Ok(None),
        }
    }

    pub(super) fn meta(&self) -> Option<StateMeta> {
        match &self.pointer {
            Pointer::Model(state) => Some(state.meta()),
            Pointer::Deleted(_) => None,
        }
    }
}

/// A plan or release as an object of the bucket once held it: the newest one fetched, or the one the
/// local document last matched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PlanCopy {
    pub(super) etag: ETag,
    pub(super) body: PlanBody,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PlanBody {
    /// The document, as [`PlanStore`](crate::plans::PlanStore) writes it.
    Live(String),
    /// The object says the document was removed.
    Gone,
    /// The object is not one this client reads; carries why.
    Refused(String),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanCopyWire {
    body: PlanBody,
    etag: String,
    version: u32,
}

/// The two sets of plan copies the cache keeps.
#[derive(Clone, Copy, Debug)]
pub(super) enum PlanSet {
    /// What the last fetch or push saw in the bucket.
    Fetched,
    /// What each local document last matched, the common ancestor when both sides change.
    Matched,
}

#[derive(Clone)]
pub(super) struct Cache {
    root: PathBuf,
    store: String,
    limits: ModelLimits,
    max_object_bytes: u64,
    staging_ttl: Duration,
    read_attempts: u32,
    services: Services,
}

impl Cache {
    /// The cache under `root`, which nothing creates until the first write. `store` names the
    /// bucket in errors; the clock of `services` ages staging files.
    pub(super) fn new(root: &Path, store: &str, config: &StoreConfig, services: Services) -> Self {
        Self {
            root: root.to_path_buf(),
            store: store.to_owned(),
            limits: config.model_limits,
            max_object_bytes: config.object_store.max_object_bytes,
            staging_ttl: config.object_store.staging_ttl,
            read_attempts: config.read_attempts,
            services,
        }
    }

    pub(super) fn limits(&self) -> &ModelLimits {
        &self.limits
    }

    fn objects_dir(&self) -> PathBuf {
        self.root.join(FETCHED_DIR).join(OBJECTS_DIR)
    }

    fn pointers_dir(&self) -> PathBuf {
        self.root.join(FETCHED_DIR).join(POINTERS_DIR)
    }

    fn pointer_path(&self, branch: &BranchName) -> PathBuf {
        self.pointers_dir().join(format!("{}{JSON_SUFFIX}", encode_branch(branch)))
    }

    fn fetched_record_dir(&self, kind: RecordKind, layer: &str) -> PathBuf {
        self.root.join(FETCHED_DIR).join(RECORDS_DIR).join(kind.dir()).join(encode_name(layer))
    }

    fn mark_path(&self, kind: RecordKind, layer: &str) -> PathBuf {
        self.root.join(RECORDS_DIR).join(kind.dir()).join(format!("{}{JSON_SUFFIX}", encode_name(layer)))
    }

    fn work_dir(&self, branch: &BranchName) -> PathBuf {
        self.root.join(WORK_DIR).join(encode_branch(branch))
    }

    /// Creates `dir` and its parents, private to the user.
    fn ensure_dir(dir: &Path) -> Result<(), Error> {
        fs::DirBuilder::new().recursive(true).mode(DIR_MODE).create(dir).map_err(io_error(dir))
    }

    fn corrupt_object(&self, digest: &Digest) -> Error {
        Error::CorruptStore {
            store: self.store.clone(),
            key: format!("objects/{}", digest.as_str()),
            reason: "does not hash to its name",
        }
    }

    /// Keeps `bytes` as the object `digest`. Fails with `CorruptStore` when they do not hash to it:
    /// nothing is written then.
    pub(super) fn put_object(&self, digest: &Digest, bytes: &[u8]) -> Result<(), Error> {
        if Digest::of(bytes) != *digest {
            return Err(self.corrupt_object(digest));
        }
        let dir = self.objects_dir();
        Self::ensure_dir(&dir)?;
        write_atomic(&dir.join(digest.as_str()), bytes)
    }

    /// The text of the object `digest`; `None` when the cache lacks it. Fails with `CorruptStore`
    /// when what is on disk does not hash to its name.
    pub(super) fn object(&self, digest: &Digest) -> Result<Option<String>, Error> {
        let Some(text) = read_capped(&self.objects_dir().join(digest.as_str()), self.max_object_bytes)? else {
            return Ok(None);
        };
        if Digest::of(text.as_bytes()) != *digest {
            return Err(self.corrupt_object(digest));
        }
        Ok(Some(text))
    }

    /// The pointer of `branch` as last seen; `None` when the cache has never seen one.
    pub(super) fn pointer(&self, branch: &BranchName) -> Result<Option<CachedPointer>, Error> {
        let path = self.pointer_path(branch);
        let Some(text) = read_capped(&path, MAX_SMALL_FILE_BYTES)? else {
            return Ok(None);
        };
        let wire: PointerFileWire = serde_json::from_str(&text).map_err(|e| layout_error(&path, e.to_string()))?;
        if wire.version != POINTER_FILE_VERSION {
            return Err(layout_error(&path, "not a version 1 pointer file"));
        }
        let pointer = Pointer::parse(wire.state.as_bytes(), &self.limits).map_err(|e| Error::CorruptStore {
            store: self.store.clone(),
            key: format!("states/{}{JSON_SUFFIX}", encode_branch(branch)),
            reason: e.reason(),
        })?;
        Ok(Some(CachedPointer { etag: ETag::from_cached(&wire.etag), pointer }))
    }

    /// Records that `branch`'s pointer holds `state_text` under `etag`.
    pub(super) fn put_pointer(&self, branch: &BranchName, etag: &ETag, state_text: &str) -> Result<(), Error> {
        let dir = self.pointers_dir();
        Self::ensure_dir(&dir)?;
        let wire = PointerFileWire {
            etag: etag.as_str().to_owned(),
            state: state_text.to_owned(),
            version: POINTER_FILE_VERSION,
        };
        let path = self.pointer_path(branch);
        let text = serde_json::to_string_pretty(&wire).map_err(|e| layout_error(&path, e.to_string()))? + "\n";
        write_atomic(&path, text.as_bytes())
    }

    /// Forgets the pointer of `branch`; one that is not there is already forgotten.
    pub(super) fn drop_pointer(&self, branch: &BranchName) -> Result<(), Error> {
        let path = self.pointer_path(branch);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_error(&path)(e)),
        }
    }

    /// Every branch the cache holds a pointer for, deletion markers included, sorted.
    pub(super) fn pointer_branches(&self) -> Result<Vec<BranchName>, Error> {
        let dir = self.pointers_dir();
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io_error(&dir)(e)),
        };
        let mut branches = Vec::new();
        for entry in entries {
            let entry = entry.map_err(io_error(&dir))?;
            let name = entry.file_name();
            // Staging files of an interrupted write have other names and are not pointers.
            let branch = name.to_str().and_then(|name| name.strip_suffix(JSON_SUFFIX)).and_then(decode_branch);
            branches.extend(branch);
        }
        branches.sort();
        Ok(branches)
    }

    /// The model `branch`'s cached pointer names, read from the cached objects. `None` for no
    /// pointer or a deletion marker; a missing object is a cache that needs fetching again.
    pub(super) fn model_files(&self, branch: &BranchName, pointer: &CachedPointer) -> Result<Option<CelFiles>, Error> {
        let Pointer::Model(state) = &pointer.pointer else {
            return Ok(None);
        };
        let mut files = CelFiles::new();
        for (path, digest) in &state.files {
            let text = self.object(digest)?.ok_or_else(|| {
                layout_error(
                    &self.objects_dir().join(digest.as_str()),
                    format!("the fetched copy of {branch} lacks a file: fetch again"),
                )
            })?;
            files.insert(path.clone(), text);
        }
        Ok(Some(files))
    }

    /// Keeps `body` as version `version` of the fetched record, in place of every other version
    /// held, higher ones included: a record the bucket lost and got again restarts its numbering.
    /// The others go first, so a crash leaves no copy rather than a stale one that reads as newest.
    pub(super) fn put_fetched_record(
        &self,
        kind: RecordKind,
        layer: &str,
        version: u64,
        body: &FetchedBody,
    ) -> Result<(), Error> {
        let dir = self.fetched_record_dir(kind, layer);
        Self::ensure_dir(&dir)?;
        for held in Self::record_versions(&dir)? {
            match fs::remove_file(&held.path) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(io_error(&held.path)(e)),
            }
        }
        let (suffix, bytes) = match body {
            FetchedBody::Text(text) => ("", text.as_bytes()),
            FetchedBody::Refused(reason) => (REFUSED_SUFFIX, reason.as_bytes()),
        };
        write_atomic(&dir.join(format!("{VERSION_PREFIX}{version}{suffix}")), bytes)
    }

    /// The newest fetched version of a record; `None` when none was fetched.
    pub(super) fn fetched_record(&self, kind: RecordKind, layer: &str) -> Result<Option<FetchedRecord>, Error> {
        let dir = self.fetched_record_dir(kind, layer);
        let Some(newest) = Self::record_versions(&dir)?.into_iter().max_by_key(|file| file.version) else {
            return Ok(None);
        };
        let Some(text) = read_capped(&newest.path, self.max_object_bytes)? else {
            return Ok(None);
        };
        let body = if newest.refused { FetchedBody::Refused(text) } else { FetchedBody::Text(text) };
        Ok(Some(FetchedRecord { version: newest.version, body }))
    }

    /// Forgets every fetched version of a record.
    pub(super) fn drop_fetched_record(&self, kind: RecordKind, layer: &str) -> Result<(), Error> {
        let dir = self.fetched_record_dir(kind, layer);
        match fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_error(&dir)(e)),
        }
    }

    /// Every record with a fetched version, and the version, sorted.
    pub(super) fn fetched_records(&self) -> Result<Vec<(RecordKind, String, u64)>, Error> {
        let mut found = Vec::new();
        for kind in RecordKind::ALL {
            let dir = self.root.join(FETCHED_DIR).join(RECORDS_DIR).join(kind.dir());
            for encoded in Self::entry_names(&dir)? {
                // A directory that is not how a layer is spelled is not ours.
                let Ok(layer) = decode_name(&encoded) else {
                    continue;
                };
                let newest = Self::record_versions(&dir.join(&encoded))?.into_iter().map(|file| file.version).max();
                found.extend(newest.map(|version| (kind, layer, version)));
            }
        }
        Ok(found)
    }

    fn record_versions(dir: &Path) -> Result<Vec<VersionFile>, Error> {
        let mut found = Vec::new();
        for name in Self::entry_names(dir)? {
            let Some(rest) = name.strip_prefix(VERSION_PREFIX) else {
                continue;
            };
            let (number, refused) = match rest.strip_suffix(REFUSED_SUFFIX) {
                Some(number) => (number, true),
                None => (rest, false),
            };
            if let Ok(version) = number.parse::<u64>() {
                found.push(VersionFile { version, path: dir.join(&name), refused });
            }
        }
        Ok(found)
    }

    /// The names inside `dir`; none when it does not exist.
    fn entry_names(dir: &Path) -> Result<Vec<String>, Error> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io_error(dir)(e)),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(io_error(dir))?;
            names.extend(entry.file_name().to_str().map(str::to_owned));
        }
        names.sort();
        Ok(names)
    }

    /// What the record last matched; `None` when it never matched the bucket. A file that is not
    /// a mark is refused.
    pub(super) fn mark(&self, kind: RecordKind, layer: &str) -> Result<Option<Mark>, Error> {
        let path = self.mark_path(kind, layer);
        let Some(text) = read_capped(&path, self.max_object_bytes.saturating_mul(MARK_SIZE_FACTOR))? else {
            return Ok(None);
        };
        let wire: MarkWire = serde_json::from_str(&text).map_err(|e| layout_error(&path, e.to_string()))?;
        if wire.schema != MARK_SCHEMA || wire.version != MARK_FILE_VERSION {
            return Err(layout_error(&path, "not a version 1 record mark"));
        }
        Ok(Some(Mark { base: wire.base, matched_local: wire.matched_local, matched_remote: wire.matched_remote }))
    }

    pub(super) fn put_mark(&self, kind: RecordKind, layer: &str, mark: &Mark) -> Result<(), Error> {
        let path = self.mark_path(kind, layer);
        if let Some(dir) = path.parent() {
            Self::ensure_dir(dir)?;
        }
        let wire = MarkWire {
            base: mark.base.clone(),
            matched_local: mark.matched_local,
            matched_remote: mark.matched_remote,
            schema: MARK_SCHEMA.to_owned(),
            version: MARK_FILE_VERSION,
        };
        let text = serde_json::to_string_pretty(&wire).map_err(|e| layout_error(&path, e.to_string()))? + "\n";
        write_atomic(&path, text.as_bytes())
    }

    /// Forgets what the record matched; one that never matched is already forgotten.
    pub(super) fn drop_mark(&self, kind: RecordKind, layer: &str) -> Result<(), Error> {
        let path = self.mark_path(kind, layer);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_error(&path)(e)),
        }
    }

    /// Every record that has a mark.
    pub(super) fn marks(&self) -> Result<Vec<(RecordKind, String)>, Error> {
        let mut found = Vec::new();
        for kind in RecordKind::ALL {
            let dir = self.root.join(RECORDS_DIR).join(kind.dir());
            for name in Self::entry_names(&dir)? {
                let layer = name.strip_suffix(JSON_SUFFIX).and_then(|encoded| decode_name(encoded).ok());
                found.extend(layer.map(|layer| (kind, layer)));
            }
        }
        Ok(found)
    }

    fn plan_copies_dir(&self, set: PlanSet, kind: DocumentKind) -> PathBuf {
        let root = match set {
            PlanSet::Fetched => self.root.join(FETCHED_DIR).join(PLANS_DIR),
            PlanSet::Matched => self.root.join(PLANS_DIR),
        };
        match kind {
            DocumentKind::Plan => root,
            DocumentKind::Release => root.join(RELEASES_SUBDIR),
        }
    }

    pub(super) fn plan_copy(&self, set: PlanSet, kind: DocumentKind, name: &str) -> Result<Option<PlanCopy>, Error> {
        let path = self.plan_copies_dir(set, kind).join(format!("{name}{JSON_SUFFIX}"));
        let Some(text) = read_capped(&path, self.max_object_bytes.saturating_mul(MARK_SIZE_FACTOR))? else {
            return Ok(None);
        };
        let wire: PlanCopyWire = serde_json::from_str(&text).map_err(|e| layout_error(&path, e.to_string()))?;
        if wire.version != PLAN_COPY_VERSION {
            return Err(layout_error(&path, "not a version 1 plan copy"));
        }
        Ok(Some(PlanCopy { etag: ETag::from_cached(&wire.etag), body: wire.body }))
    }

    pub(super) fn put_plan_copy(
        &self,
        set: PlanSet,
        kind: DocumentKind,
        name: &str,
        copy: &PlanCopy,
    ) -> Result<(), Error> {
        let dir = self.plan_copies_dir(set, kind);
        Self::ensure_dir(&dir)?;
        let path = dir.join(format!("{name}{JSON_SUFFIX}"));
        let wire =
            PlanCopyWire { body: copy.body.clone(), etag: copy.etag.as_str().to_owned(), version: PLAN_COPY_VERSION };
        let text = serde_json::to_string_pretty(&wire).map_err(|e| layout_error(&path, e.to_string()))? + "\n";
        write_atomic(&path, text.as_bytes())
    }

    /// Forgets a plan copy; one that is not there is already forgotten.
    pub(super) fn drop_plan_copy(&self, set: PlanSet, kind: DocumentKind, name: &str) -> Result<(), Error> {
        let path = self.plan_copies_dir(set, kind).join(format!("{name}{JSON_SUFFIX}"));
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_error(&path)(e)),
        }
    }

    pub(super) fn plan_copy_names(&self, set: PlanSet, kind: DocumentKind) -> Result<BTreeSet<String>, Error> {
        names_in(&self.plan_copies_dir(set, kind))
    }

    /// The highest generation of `branch`'s working state and the state it holds; generation 0 and
    /// the default when none was ever saved.
    fn latest_state(&self, branch: &BranchName) -> Result<(u64, WorkingState), Error> {
        let dir = self.work_dir(branch);
        for _ in 0..self.read_attempts {
            let Some(generation) = Self::latest_generation(&dir)? else {
                return Ok((0, WorkingState::default()));
            };
            // A newer generation may have pruned this one between the listing and the read.
            let Some(text) = read_capped(&Self::generation_path(&dir, generation), MAX_SMALL_FILE_BYTES)? else {
                continue;
            };
            return Ok((generation, working_state_from_text(branch, &text)?));
        }
        Err(layout_error(&dir, "the working state keeps changing under the reader"))
    }

    fn generation_path(dir: &Path, generation: u64) -> PathBuf {
        dir.join(format!("{generation}{JSON_SUFFIX}"))
    }

    fn latest_generation(dir: &Path) -> Result<Option<u64>, Error> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error(dir)(e)),
        };
        let mut latest = None;
        for entry in entries {
            let entry = entry.map_err(io_error(dir))?;
            let generation =
                entry.file_name().to_str().and_then(|name| name.strip_suffix(JSON_SUFFIX)?.parse::<u64>().ok());
            latest = latest.max(generation);
        }
        Ok(latest)
    }

    pub(super) fn working_state(&self, branch: &BranchName) -> Result<WorkingState, Error> {
        self.latest_state(branch).map(|(_, state)| state)
    }

    /// Replaces the working state of `branch` with `state` if it still is `expected`. Fails with
    /// `WorkingStateChanged` when it is not, also when another process saved first.
    pub(super) fn swap_working_state(
        &self,
        branch: &BranchName,
        expected: &WorkingState,
        state: &WorkingState,
    ) -> Result<(), Error> {
        let (generation, held) = self.latest_state(branch)?;
        self.swap_from(branch, generation, &held, expected, state)
    }

    /// The swap of `swap_working_state` given the generation `held` was read at. A generation
    /// number that was pruned meanwhile is free again, so after creating `generation + 1` the
    /// directory is looked at once more: if a higher generation exists, this one was created
    /// behind the live state, where nobody reads it, and it is removed instead of reported saved.
    fn swap_from(
        &self,
        branch: &BranchName,
        generation: u64,
        held: &WorkingState,
        expected: &WorkingState,
        state: &WorkingState,
    ) -> Result<(), Error> {
        let changed = || Error::WorkingStateChanged { branch: branch.to_string() };
        if held != expected {
            return Err(changed());
        }
        let text = working_state_to_text(branch, state)?;
        let dir = self.work_dir(branch);
        let next = generation.checked_add(1).ok_or_else(|| layout_error(&dir, "generation overflows"))?;
        Self::ensure_dir(&dir)?;
        let path = Self::generation_path(&dir, next);
        if link_new(&path, text.as_bytes())? == CreateOutcome::AlreadyExists {
            return Err(changed());
        }
        if Self::latest_generation(&dir)?.is_some_and(|latest| latest > next) {
            fs::remove_file(&path).map_err(io_error(&path))?;
            return Err(changed());
        }
        self.prune(&dir, next);
        Ok(())
    }

    /// Removes generations more than `KEPT_GENERATIONS` below `live`, and staging files a crash
    /// left behind. Best effort: what stays costs a few bytes and the next save removes it, and
    /// nothing reads a generation that is not the highest.
    fn prune(&self, dir: &Path, live: u64) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let now_ms = self.services.now_millis();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let old_generation = name
                .strip_suffix(JSON_SUFFIX)
                .and_then(|number| number.parse::<u64>().ok())
                .is_some_and(|generation| generation.saturating_add(KEPT_GENERATIONS) < live);
            if old_generation || self.is_abandoned_staging(name, &entry, now_ms) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    /// Whether `name` is a staging file of `link_new` untouched for `staging_ttl`: one that old
    /// belongs to a writer that died, not to one still between creating and linking it.
    fn is_abandoned_staging(&self, name: &str, entry: &fs::DirEntry, now_ms: u64) -> bool {
        if !name.starts_with('.') || !name.contains(STAGING_MARKER) {
            return false;
        }
        let modified_ms = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(now_ms, |age| u64::try_from(age.as_millis()).unwrap_or(u64::MAX));
        u128::from(now_ms.saturating_sub(modified_ms)) >= self.staging_ttl.as_millis()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{ConflictChange, ConflictTarget, ElementConflict};

    fn cache() -> (tempfile::TempDir, Cache) {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path(), "s3://b/p", &StoreConfig::default(), Services::system().unwrap());
        (dir, cache)
    }

    fn main() -> BranchName {
        BranchName::new("main").unwrap()
    }

    fn conflicted() -> WorkingState {
        WorkingState {
            conflicts: vec![ElementConflict {
                target: "node:api".parse::<ConflictTarget>().unwrap(),
                ours: ConflictChange::Added,
                theirs: ConflictChange::Removed,
            }],
            ..WorkingState::default()
        }
    }

    #[test]
    fn test_cache_object_round_trips_and_is_verified_both_ways() {
        let (dir, cache) = cache();
        let digest = Digest::of(b"hello");
        assert_eq!(cache.object(&digest).unwrap(), None);
        cache.put_object(&digest, b"hello").unwrap();
        assert_eq!(cache.object(&digest).unwrap().as_deref(), Some("hello"));

        let wrong = cache.put_object(&digest, b"other");
        assert!(
            matches!(&wrong, Err(Error::CorruptStore { key, .. }) if *key == format!("objects/{digest}", digest = digest.as_str())),
            "{wrong:?}"
        );

        fs::write(dir.path().join("fetched/objects").join(digest.as_str()), "tampered").unwrap();
        let read = cache.object(&digest);
        assert!(matches!(&read, Err(Error::CorruptStore { reason: "does not hash to its name", .. })), "{read:?}");
    }

    #[test]
    fn test_cache_pointer_round_trips_with_its_etag_and_forgets() {
        let (_dir, cache) = cache();
        let text = "{\"deleted\":true,\"lineage\":\"0123456789abcdef0123456789abcdef\",\"schema\":\"cel.store-state\",\"serial\":2,\"version\":1}";
        assert!(cache.pointer(&main()).unwrap().is_none());
        cache.put_pointer(&main(), &ETag::from_cached("\"e1\""), text).unwrap();
        let cached = cache.pointer(&main()).unwrap().expect("cached");
        assert_eq!(cached.etag.as_str(), "\"e1\"");
        assert!(matches!(cached.pointer, Pointer::Deleted(_)));
        assert_eq!(cached.revision().unwrap(), None);
        assert_eq!(cache.pointer_branches().unwrap(), vec![main()]);
        cache.drop_pointer(&main()).unwrap();
        cache.drop_pointer(&main()).unwrap();
        assert!(cache.pointer(&main()).unwrap().is_none());
        assert!(cache.pointer_branches().unwrap().is_empty());
    }

    #[test]
    fn test_cache_pointer_with_an_invalid_state_is_corrupt() {
        let (_dir, cache) = cache();
        cache.put_pointer(&main(), &ETag::from_cached("\"e\""), "{\"nope\":1}").unwrap();
        let read = cache.pointer(&main());
        assert!(matches!(&read, Err(Error::CorruptStore { key, .. }) if key == "states/main.json"), "{read:?}");
    }

    #[test]
    fn test_cache_working_state_swaps_only_over_what_was_read() {
        let (_dir, cache) = cache();
        let branch = main();
        assert_eq!(cache.working_state(&branch).unwrap(), WorkingState::default());
        let state = conflicted();
        cache.swap_working_state(&branch, &WorkingState::default(), &state).unwrap();
        assert_eq!(cache.working_state(&branch).unwrap(), state);

        let stale = cache.swap_working_state(
            &branch,
            &WorkingState::default(),
            &WorkingState { tombstone: true, ..WorkingState::default() },
        );
        assert!(matches!(stale, Err(Error::WorkingStateChanged { .. })), "{stale:?}");
        assert_eq!(cache.working_state(&branch).unwrap(), state, "a refused swap changes nothing");

        cache.swap_working_state(&branch, &state, &WorkingState::default()).unwrap();
        assert_eq!(cache.working_state(&branch).unwrap(), WorkingState::default());
    }

    #[test]
    fn test_cache_working_state_has_one_winner_among_racing_swappers() {
        let (_dir, cache) = cache();
        let cache = std::sync::Arc::new(cache);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (cache, barrier) = (std::sync::Arc::clone(&cache), std::sync::Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    cache.swap_working_state(&main(), &WorkingState::default(), &conflicted())
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "{results:?}");
        assert!(results.iter().filter(|r| r.is_err()).all(|r| matches!(r, Err(Error::WorkingStateChanged { .. }))));
    }

    #[test]
    fn test_cache_working_state_keeps_few_generations() {
        let (dir, cache) = cache();
        let mut held = WorkingState::default();
        for round in 0..6 {
            let next = WorkingState {
                tombstone: round % 2 == 0,
                conflicts: if round % 3 == 0 { conflicted().conflicts } else { Vec::new() },
                pulled: None,
            };
            let next = if next == held { WorkingState { tombstone: !next.tombstone, ..next } } else { next };
            cache.swap_working_state(&main(), &held, &next).unwrap();
            held = next;
        }
        let kept = fs::read_dir(dir.path().join("work/main")).unwrap().count();
        assert!(kept <= 3, "{kept} generations kept");
        assert_eq!(cache.working_state(&main()).unwrap(), held);
    }

    #[test]
    fn test_cache_working_state_swap_over_a_pruned_generation_is_refused() {
        let (dir, cache) = cache();
        let mut held = WorkingState::default();
        for round in 0..4 {
            let next = WorkingState { tombstone: round % 2 == 0, ..WorkingState::default() };
            let next = if next == held { WorkingState { tombstone: !next.tombstone, ..next } } else { next };
            cache.swap_working_state(&main(), &held, &next).unwrap();
            held = next;
        }
        let work = dir.path().join("work/main");
        assert!(!work.join("1.json").exists(), "generation 1 was pruned");

        let late = WorkingState { tombstone: true, conflicts: conflicted().conflicts, pulled: None };
        let refused = cache.swap_from(&main(), 0, &WorkingState::default(), &WorkingState::default(), &late);
        assert!(matches!(refused, Err(Error::WorkingStateChanged { .. })), "{refused:?}");
        assert!(!work.join("1.json").exists(), "the stale write left nothing behind");
        assert_eq!(cache.working_state(&main()).unwrap(), held);
    }

    #[test]
    fn test_cache_working_state_directories_are_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, cache) = cache();
        cache.swap_working_state(&main(), &WorkingState::default(), &conflicted()).unwrap();
        for sub in ["work", "work/main"] {
            let mode = fs::metadata(dir.path().join(sub)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, DIR_MODE, "{sub}");
        }
    }

    #[test]
    fn test_cache_working_state_save_sweeps_old_staging_files_only() {
        let (dir, cache) = cache();
        let work = dir.path().join("work/main");
        fs::create_dir_all(&work).unwrap();
        let abandoned = work.join(".1.json.tmp999-0");
        let in_flight = work.join(".1.json.tmp998-0");
        for path in [&abandoned, &in_flight] {
            fs::write(path, "half").unwrap();
        }
        fs::File::options().write(true).open(&abandoned).unwrap().set_modified(UNIX_EPOCH).unwrap();
        cache.swap_working_state(&main(), &WorkingState::default(), &conflicted()).unwrap();
        assert!(!abandoned.exists(), "a staging file from long ago is removed");
        assert!(in_flight.exists(), "a recent one may belong to a writer still at work");
    }
}
