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
//! There is no fetch, so a removal needs no tombstone: the layer's directory goes, and a layer
//! created again under the name starts at version 1. Nothing is read from a remote copy.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::layers::{
    LayerListing, LayerOrigin, LayerRecord, LayerStore, Pruned, RECORD_FILE, SPEC_FILE, check_expected,
    record_from_files, record_to_json, validate_layer_name,
};
use super::local_dir::{io_error, layout_error, plain_dir};
use super::services::Services;
use crate::config::StoreConfig;
use crate::error::Error;
use crate::fsutil::{commit_files, read_capped};

const VERSION_PREFIX: &str = "v";
const STAGE_PREFIX: &str = ".stage-";
/// Versions kept per layer: the live one and its predecessor, so a reader that listed the
/// directory just before a write still finds the version it chose.
const KEPT_VERSIONS: u64 = 2;

fn encode_name(name: &str) -> String {
    name.replace('/', "%2F")
}

/// The layer name a directory called `encoded` holds; anything `encode_name` would not produce is
/// refused.
fn decode_name(encoded: &str) -> Result<String, Error> {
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
        let layer_dir = self.layer_dir(name);
        for _ in 0..self.read_attempts {
            if plain_dir(&layer_dir)?.is_none() {
                return Ok(None);
            }
            let Some(&newest) = Self::versions(&layer_dir)?.last() else {
                return Ok(None);
            };
            let version_dir = layer_dir.join(format!("{VERSION_PREFIX}{newest}"));
            let record_path = version_dir.join(RECORD_FILE);
            let Some(json) = read_capped(&record_path, self.max_file_bytes)? else {
                // A writer pruned the version between the listing and the read: look again.
                continue;
            };
            let spec = read_capped(&version_dir.join(SPEC_FILE), self.max_file_bytes)?.map(String::into_bytes);
            let record = record_from_files(name, json.as_bytes(), spec)?;
            if record.version != newest {
                return Err(layout_error(&record_path, "the record's version is not its directory's"));
            }
            return Ok(Some(record));
        }
        Err(layout_error(&layer_dir, "the newest version keeps disappearing"))
    }

    fn names(&self) -> Result<Vec<String>, Error> {
        if plain_dir(&self.dir)?.is_none() {
            return Ok(Vec::new());
        }
        let mut found = Vec::new();
        for entry in fs::read_dir(&self.dir).map_err(io_error(&self.dir))? {
            let entry = entry.map_err(io_error(&self.dir))?;
            found.push(entry.file_name().to_string_lossy().into_owned());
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

    fn delete_layer(&self, record: &LayerRecord) -> Result<LayerRecord, Error> {
        let layer_dir = self.layer_dir(&record.name);
        fs::remove_dir_all(&layer_dir).map_err(io_error(&layer_dir))?;
        Ok(record.clone())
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
        check_expected(&record.name, expected, self.read_named(&record.name)?.as_ref())?;
        let stored = LayerRecord { version: expected + 1, ..record };
        let layer_dir = self.layer_dir(&stored.name);
        let stage = layer_dir.join(format!("{STAGE_PREFIX}{}", self.services.token()));
        let mut writes = vec![(stage.join(RECORD_FILE), record_to_json(&stored)?.into_bytes())];
        if let Some(spec) = &stored.spec {
            writes.push((stage.join(SPEC_FILE), spec.clone().into_bytes()));
        }
        commit_files(&writes, &[])?;
        let target = layer_dir.join(format!("{VERSION_PREFIX}{}", stored.version));
        match fs::rename(&stage, &target) {
            Ok(()) => {
                Self::prune(&layer_dir, stored.version);
                Ok(stored)
            }
            Err(e) if matches!(e.kind(), ErrorKind::AlreadyExists | ErrorKind::DirectoryNotEmpty) => {
                fs::remove_dir_all(&stage).map_err(io_error(&stage))?;
                check_expected(&stored.name, expected, self.read_named(&stored.name)?.as_ref())?;
                Err(Error::RefMovedUnderVersion { layer: stored.name })
            }
            Err(e) => Err(io_error(&target)(e)),
        }
    }

    fn remove(&self, name: &str) -> Result<LayerRecord, Error> {
        let record = self.read_named(name)?.ok_or_else(|| Error::UnknownLayer(name.to_owned()))?;
        self.delete_layer(&record)
    }

    fn remove_branch(&self, name: &str) -> Result<LayerRecord, Error> {
        let record = self.read_named(name)?.ok_or_else(|| Error::UnknownLayer(name.to_owned()))?;
        if record.origin == LayerOrigin::Draft {
            return Err(Error::LayerExists(name.to_owned()));
        }
        self.delete_layer(&record)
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
            match self.delete_layer(&record) {
                Ok(_) => pruned.removed.push(record.name),
                Err(e) => pruned.failed.push((record.name, e)),
            }
        }
        Ok(pruned)
    }

    fn seed_from_remote(&self, _source: &str) -> Result<Option<LayerRecord>, Error> {
        Ok(None)
    }
}
