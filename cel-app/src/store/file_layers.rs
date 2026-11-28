//! Layer records in a directory, for the local-dir store.
//!
//! ```text
//! <dir>/<name>/v<n>/record.json      one immutable directory per version of a layer's record
//! <dir>/<name>/v<n>/spec.md          present when the record has a spec
//! ```
//!
//! `<name>` is the layer name with `/` as `%2F`. A write stages the whole version directory and
//! renames it to `v<n+1>`: a rename onto a directory that exists fails, so of two writers based on
//! the same version exactly one wins and the loser sees the same error `InMemoryLayerStore`
//! gives. A reader takes the highest version, so it sees the old record or the new one.
//!
//! There is no fetch, so a removal needs no tombstone: the layer's directory goes. A layer created
//! again under the name continues the numbering of the removed one (the last version is kept in
//! `<dir>/.floors/<name>`), so a writer holding a version of the removed layer is refused rather
//! than mistaken for the new one. Nothing is read from a remote copy.
//!
//! A removal renames the layer's directory to `<dir>/.trash-<token>` before looking at what moved:
//! a writer's rename into a directory that is gone fails, so a concurrent write either lands in
//! what is removed (and is seen, and refused or restored) or fails; it never resurrects the
//! layer.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::layers::{
    LayerListing, LayerOrigin, LayerRecord, LayerStore, Pruned, RECORD_FILE, SPEC_FILE, check_expected,
    record_from_files, record_to_json, validate_layer_name,
};
use super::local_dir::plain_dir;
use super::services::Services;
use crate::config::StoreConfig;
use crate::error::Error;
use crate::fsutil::{commit_files, io_error, layout_error, read_capped, write_atomic};

const VERSION_PREFIX: &str = "v";
const STAGE_PREFIX: &str = ".stage-";
const TRASH_PREFIX: &str = ".trash-";
const FLOORS_DIR: &str = ".floors";
/// How often a create retries when a removal takes the layer's directory away under it.
const CREATE_ATTEMPTS: u32 = 3;
/// Versions kept per layer: the live one and its predecessor, so a reader that listed the
/// directory just before a write still finds the version it chose.
const KEPT_VERSIONS: u64 = 2;

pub(super) fn encode_name(name: &str) -> String {
    name.replace('/', "%2F")
}

/// The layer name a directory called `encoded` holds; anything `encode_name` would not produce is
/// refused.
pub(super) fn decode_name(encoded: &str) -> Result<String, Error> {
    let name = encoded.replace("%2F", "/");
    validate_layer_name(&name)?;
    if encode_name(&name) != encoded {
        return Err(Error::InvalidLayerName { name, reason: "is not how a layer directory is spelled".to_owned() });
    }
    Ok(name)
}

fn version_of(entry_name: &str) -> Option<u64> {
    entry_name.strip_prefix(VERSION_PREFIX)?.parse().ok().filter(|version| *version > 0)
}

pub struct FileLayerStore {
    dir: PathBuf,
    max_file_bytes: u64,
    read_attempts: u32,
    services: Services,
}

impl FileLayerStore {
    /// Keeps records under `dir`, which need not exist yet. Reads refuse a file over the model
    /// byte limit of `config`, and a symlink or special file anywhere.
    pub fn new(dir: PathBuf, config: &StoreConfig, services: Services) -> Self {
        Self { dir, max_file_bytes: config.model_limits.max_bytes, read_attempts: config.read_attempts, services }
    }

    fn layer_dir(&self, name: &str) -> PathBuf {
        self.dir.join(encode_name(name))
    }

    /// The versions present in `layer_dir`, highest last. Entries that are not versions (staging
    /// directories of a writer that is running or died) are not counted.
    fn versions(layer_dir: &Path) -> Result<BTreeSet<u64>, Error> {
        let mut found = BTreeSet::new();
        for entry in fs::read_dir(layer_dir).map_err(io_error(layer_dir))? {
            let entry = entry.map_err(io_error(layer_dir))?;
            if let Some(version) = entry.file_name().to_str().and_then(version_of) {
                found.insert(version);
            }
        }
        Ok(found)
    }

    /// The newest record of `name`; `None` when the layer has none, and for a name that is not a
    /// valid layer name (which also keeps it from ever becoming a path).
    fn read_named(&self, name: &str) -> Result<Option<LayerRecord>, Error> {
        if validate_layer_name(name).is_err() {
            return Ok(None);
        }
        if plain_dir(&self.dir)?.is_none() {
            return Ok(None);
        }
        Self::read_layer_dir(&self.layer_dir(name), name, self.max_file_bytes, self.read_attempts)
    }

    /// The newest record in `layer_dir`, which is the directory of the layer `name` (possibly
    /// renamed since: the name is not read from the path).
    fn read_layer_dir(
        layer_dir: &Path,
        name: &str,
        max_file_bytes: u64,
        read_attempts: u32,
    ) -> Result<Option<LayerRecord>, Error> {
        for _ in 0..read_attempts {
            if plain_dir(layer_dir)?.is_none() {
                return Ok(None);
            }
            let Some(&newest) = Self::versions(layer_dir)?.last() else {
                return Ok(None);
            };
            let version_dir = layer_dir.join(format!("{VERSION_PREFIX}{newest}"));
            if plain_dir(&version_dir)?.is_none() {
                // A writer pruned the version between the listing and the check: look again.
                continue;
            }
            let record_path = version_dir.join(RECORD_FILE);
            let Some(json) = read_capped(&record_path, max_file_bytes)? else {
                // A writer pruned the version between the listing and the read: look again.
                continue;
            };
            let spec = read_capped(&version_dir.join(SPEC_FILE), max_file_bytes)?.map(String::into_bytes);
            let record = record_from_files(name, json.as_bytes(), spec)?;
            if record.version != newest {
                return Err(layout_error(&record_path, "the record's version is not its directory's"));
            }
            return Ok(Some(record));
        }
        Err(layout_error(layer_dir, "the newest version keeps disappearing"))
    }

    fn names(&self) -> Result<Vec<String>, Error> {
        if plain_dir(&self.dir)?.is_none() {
            return Ok(Vec::new());
        }
        let mut found = Vec::new();
        for entry in fs::read_dir(&self.dir).map_err(io_error(&self.dir))? {
            let entry = entry.map_err(io_error(&self.dir))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            // Staging, trash and floor entries start with a dot, which no layer directory does.
            if !name.starts_with('.') {
                found.push(name);
            }
        }
        found.sort();
        Ok(found)
    }

    fn prune(layer_dir: &Path, live: u64) {
        let Ok(versions) = Self::versions(layer_dir) else {
            return;
        };
        for version in versions.into_iter().filter(|version| version.saturating_add(KEPT_VERSIONS) <= live) {
            // Best effort: a version that stays costs disk space only, and the next write
            // removes it.
            let _ = fs::remove_dir_all(layer_dir.join(format!("{VERSION_PREFIX}{version}")));
        }
    }

    fn floor_path(&self, name: &str) -> PathBuf {
        self.dir.join(FLOORS_DIR).join(encode_name(name))
    }

    /// The last version a removed layer `name` had, `0` when none was removed.
    fn read_floor(&self, name: &str) -> Result<u64, Error> {
        let path = self.floor_path(name);
        match read_capped(&path, self.max_file_bytes)? {
            Some(text) => text.trim().parse().map_err(|_| layout_error(&path, "does not hold a version number")),
            None => Ok(0),
        }
    }

    /// Removes the layer that was read as `seen`, unless what is there now is not it: the layer's
    /// directory is renamed away first, and what moved is looked at. Another version than `seen`
    /// (a writer got in between), or a record `keep` says stays, is put back and refused, as
    /// `StaleVersion` and `LayerExists`. A put back that finds the name taken again is the one case
    /// that loses nothing yet cannot undo itself: the moved directory stays as `.trash-*`.
    fn delete_layer(&self, seen: &LayerRecord, keep: impl Fn(&LayerRecord) -> bool) -> Result<LayerRecord, Error> {
        let layer_dir = self.layer_dir(&seen.name);
        let trash = self.dir.join(format!("{TRASH_PREFIX}{}", self.services.token()?));
        match fs::rename(&layer_dir, &trash) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Err(Error::UnknownLayer(seen.name.clone())),
            Err(e) => return Err(io_error(&layer_dir)(e)),
        }
        let moved = Self::read_layer_dir(&trash, &seen.name, self.max_file_bytes, self.read_attempts)?
            .ok_or_else(|| layout_error(&trash, "the removed layer holds no record"))?;
        let refusal = if keep(&moved) {
            Some(Error::LayerExists(seen.name.clone()))
        } else if moved.version != seen.version {
            Some(Error::StaleVersion { name: seen.name.clone(), expected: seen.version, actual: moved.version })
        } else {
            None
        };
        if let Some(refusal) = refusal {
            fs::rename(&trash, &layer_dir).map_err(io_error(&trash))?;
            return Err(refusal);
        }
        let floor = self.floor_path(&seen.name);
        write_atomic(&floor, format!("{}\n", moved.version).as_bytes())?;
        fs::remove_dir_all(&trash).map_err(io_error(&trash))?;
        Ok(moved)
    }
}

impl LayerStore for FileLayerStore {
    fn get(&self, name: &str) -> Result<Option<LayerRecord>, Error> {
        self.read_named(name)
    }

    fn list(&self) -> Result<LayerListing, Error> {
        let mut listing = LayerListing::default();
        for encoded in self.names()? {
            match decode_name(&encoded).and_then(|name| Ok((self.read_named(&name)?, name))) {
                Ok((Some(record), _)) => listing.records.push(record),
                Ok((None, _)) => {}
                Err(e) => listing.unreadable.push((encoded, e)),
            }
        }
        Ok(listing)
    }

    fn put(&self, record: LayerRecord) -> Result<LayerRecord, Error> {
        validate_layer_name(&record.name)?;
        let expected = record.version;
        let current = self.read_named(&record.name)?;
        check_expected(&record.name, expected, current.as_ref())?;
        let last = match &current {
            Some(live) => live.version,
            None => self.read_floor(&record.name)?,
        };
        let stored = LayerRecord { version: last + 1, ..record };
        let layer_dir = self.layer_dir(&stored.name);
        let stage = self.dir.join(format!("{STAGE_PREFIX}{}", self.services.token()?));
        let mut writes = vec![(stage.join(RECORD_FILE), record_to_json(&stored)?.into_bytes())];
        if let Some(spec) = &stored.spec {
            writes.push((stage.join(SPEC_FILE), spec.clone().into_bytes()));
        }
        fs::create_dir_all(&self.dir).map_err(io_error(&self.dir))?;
        plain_dir(&self.dir)?;
        if let Err(e) = commit_files(&writes, &[]) {
            // Best effort: whatever was staged is ours and worth nothing now.
            let _ = fs::remove_dir_all(&stage);
            return Err(e);
        }
        let target = layer_dir.join(format!("{VERSION_PREFIX}{}", stored.version));
        for _ in 0..CREATE_ATTEMPTS {
            if expected == 0 {
                match fs::create_dir(&layer_dir) {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(io_error(&layer_dir)(e)),
                }
            }
            // The rename is the whole write: into a directory a removal took away it fails, so a
            // removed layer is never written back to life.
            match fs::rename(&stage, &target) {
                Ok(()) => {
                    Self::prune(&layer_dir, stored.version);
                    return Ok(stored);
                }
                Err(e) if matches!(e.kind(), ErrorKind::AlreadyExists | ErrorKind::DirectoryNotEmpty) => {
                    fs::remove_dir_all(&stage).map_err(io_error(&stage))?;
                    check_expected(&stored.name, expected, self.read_named(&stored.name)?.as_ref())?;
                    return Err(Error::RefMovedUnderVersion { layer: stored.name });
                }
                Err(e) if e.kind() == ErrorKind::NotFound && expected == 0 => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    fs::remove_dir_all(&stage).map_err(io_error(&stage))?;
                    return Err(Error::UnknownLayer(stored.name));
                }
                Err(e) => return Err(io_error(&target)(e)),
            }
        }
        fs::remove_dir_all(&stage).map_err(io_error(&stage))?;
        Err(Error::RefMovedUnderVersion { layer: stored.name })
    }

    fn remove(&self, name: &str) -> Result<LayerRecord, Error> {
        let record = self.read_named(name)?.ok_or_else(|| Error::UnknownLayer(name.to_owned()))?;
        self.delete_layer(&record, |_| false)
    }

    fn remove_seen(&self, seen: &LayerRecord) -> Result<LayerRecord, Error> {
        self.delete_layer(seen, |moved| moved.origin != seen.origin)
    }

    fn remove_branch(&self, name: &str) -> Result<LayerRecord, Error> {
        let record = self.read_named(name)?.ok_or_else(|| Error::UnknownLayer(name.to_owned()))?;
        if record.origin == LayerOrigin::Draft {
            return Err(Error::LayerExists(name.to_owned()));
        }
        self.delete_layer(&record, |moved| moved.origin == LayerOrigin::Draft)
    }

    fn branch_layers(&self) -> Result<BTreeSet<String>, Error> {
        Ok(self
            .list()?
            .records
            .into_iter()
            .filter(|record| record.origin == LayerOrigin::Branch)
            .map(|record| record.name)
            .collect())
    }

    fn prune_orphans(&self, keep: &BTreeSet<String>) -> Result<Pruned, Error> {
        let mut pruned = Pruned::default();
        for record in self.list()?.records {
            if record.origin != LayerOrigin::Branch || keep.contains(&record.name) {
                continue;
            }
            match self.delete_layer(&record, |moved| moved.origin == LayerOrigin::Draft) {
                Ok(_) => pruned.removed.push(record.name),
                // A record that moved or vanished since it was listed is left alone.
                Err(Error::StaleVersion { .. } | Error::UnknownLayer(_) | Error::LayerExists(_)) => {}
                Err(e) => pruned.failed.push((record.name, e)),
            }
        }
        Ok(pruned)
    }

    fn seed_from_remote(&self, _source: &str) -> Result<Option<LayerRecord>, Error> {
        Ok(None)
    }
}
