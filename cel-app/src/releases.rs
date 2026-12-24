//! Where releases live: one JSON file per release in a `releases` folder inside the plans
//! directory, or in memory.
//! They are kept by the same [`PlanStore`] as plans so one value carries both.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{MutexGuard, PoisonError};

use cel_core::{Release, validate_plan_name};

use crate::error::Error;
use crate::fsutil::{io_error, layout_error, read_capped, write_atomic};
use crate::plans::{PlanStore, lock_dir, names_in, parse_release};

/// Largest release file read back; a release within its caps is far smaller.
const MAX_RELEASE_FILE_BYTES: u64 = 1024 * 1024;
const RELEASE_FILE_EXTENSION: &str = "json";
/// Inside the plans directory: its listing skips anything that is not `<name>.json`.
pub(crate) const RELEASES_SUBDIR: &str = "releases";

type Releases = BTreeMap<String, Release>;

impl PlanStore {
    pub(crate) fn releases_dir(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|plans| plans.join(RELEASES_SUBDIR))
    }

    pub(crate) fn release_lock(&self) -> MutexGuard<'_, Releases> {
        self.releases.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn release_path(dir: &Path, name: &str) -> Result<PathBuf, Error> {
        validate_plan_name(name)?;
        Ok(dir.join(format!("{name}.{RELEASE_FILE_EXTENSION}")))
    }

    pub(crate) fn read_release(&self, memory: &Releases, name: &str) -> Result<Option<Release>, Error> {
        let Some(dir) = self.releases_dir() else {
            validate_plan_name(name)?;
            return Ok(memory.get(name).cloned());
        };
        let path = Self::release_path(&dir, name)?;
        let Some(text) = read_capped(&path, MAX_RELEASE_FILE_BYTES)? else {
            return Ok(None);
        };
        parse_release(name, &text).map(Some).map_err(|reason| layout_error(&path, reason))
    }

    pub(crate) fn write_release(&self, memory: &mut Releases, release: &Release) -> Result<(), Error> {
        let Some(dir) = self.releases_dir() else {
            memory.insert(release.name.clone(), release.clone());
            return Ok(());
        };
        let mut bytes = serde_json::to_vec_pretty(release).map_err(|e| Error::Store(Box::new(e)))?;
        bytes.push(b'\n');
        write_atomic(&Self::release_path(&dir, &release.name)?, &bytes)
    }

    /// Every release, ordered by name.
    pub fn list_releases(&self) -> Result<Vec<Release>, Error> {
        let memory = self.release_lock();
        let Some(dir) = self.releases_dir() else {
            return Ok(memory.values().cloned().collect());
        };
        let names = names_in(&dir)?;
        let mut releases = Vec::new();
        for name in names {
            releases.extend(self.read_release(&memory, &name)?);
        }
        Ok(releases)
    }

    pub fn get_release(&self, name: &str) -> Result<Option<Release>, Error> {
        self.read_release(&self.release_lock(), name)
    }

    /// Stores `release` as new; fails with `ReleaseExists` when its name is taken.
    pub fn create_release(&self, release: &Release) -> Result<(), Error> {
        let mut memory = self.release_lock();
        let _dir = lock_dir(self.releases_dir().as_deref())?;
        if self.read_release(&memory, &release.name)?.is_some() {
            return Err(Error::ReleaseExists(release.name.clone()));
        }
        self.write_release(&mut memory, release)
    }

    /// Replaces the release `name` with what `change` makes of it; fails with `UnknownRelease`,
    /// or with what `change` fails with, leaving the stored release as it was.
    pub fn modify_release(
        &self,
        name: &str,
        change: impl FnOnce(&Release) -> Result<Release, Error>,
    ) -> Result<Release, Error> {
        let mut memory = self.release_lock();
        let _dir = lock_dir(self.releases_dir().as_deref())?;
        let current = self.read_release(&memory, name)?.ok_or_else(|| Error::UnknownRelease(name.to_owned()))?;
        let next = change(&current)?;
        self.write_release(&mut memory, &next)?;
        Ok(next)
    }

    pub fn delete_release(&self, name: &str) -> Result<(), Error> {
        let mut memory = self.release_lock();
        let _dir = lock_dir(self.releases_dir().as_deref())?;
        self.remove_release(&mut memory, name)
    }

    pub(crate) fn remove_release(&self, memory: &mut Releases, name: &str) -> Result<(), Error> {
        let Some(dir) = self.releases_dir() else {
            validate_plan_name(name)?;
            return memory.remove(name).map(|_| ()).ok_or_else(|| Error::UnknownRelease(name.to_owned()));
        };
        let path = Self::release_path(&dir, name)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(Error::UnknownRelease(name.to_owned())),
            Err(e) => Err(io_error(&path)(e)),
        }
    }
}
