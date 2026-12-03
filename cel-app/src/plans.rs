//! Where plans live: one JSON file per plan in a directory outside `.cel/`, or in memory.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use cel_core::{Plan, validate_plan_name};

use crate::error::Error;
use crate::fsutil::{io_error, layout_error, read_capped, write_atomic};

/// Largest plan file read back; a plan within its caps is far smaller.
const MAX_PLAN_FILE_BYTES: u64 = 4 * 1024 * 1024;
const PLAN_FILE_EXTENSION: &str = "json";
/// Where plans live inside the git directory, next to the other local state (`cel/sync.json`).
const PLANS_DIR: &str = "cel/plans";

/// Plans are ephemeral: not part of the model, not tracked by git. With a directory every plan is
/// `<dir>/<name>.json`, written atomically; without one they live and die with the process.
///
/// One lock serializes every access, so a read-modify-write of a plan never interleaves with
/// another.
pub struct PlanStore {
    pub(crate) dir: Option<PathBuf>,
    memory: Mutex<BTreeMap<String, Plan>>,
    /// The releases, in `releases.rs`: they live beside the plans and share the directory's parent.
    pub(crate) releases: Mutex<BTreeMap<String, cel_core::Release>>,
}

impl PlanStore {
    pub fn in_memory() -> Self {
        Self { dir: None, memory: Mutex::new(BTreeMap::new()), releases: Mutex::new(BTreeMap::new()) }
    }

    /// Files under `dir`, which is created on the first write.
    pub fn in_dir(dir: PathBuf) -> Self {
        Self { dir: Some(dir), memory: Mutex::new(BTreeMap::new()), releases: Mutex::new(BTreeMap::new()) }
    }

    /// The plans of the repository whose git directory is `git_dir`: the store the server uses.
    pub fn in_git_dir(git_dir: &Path) -> Self {
        Self::in_dir(git_dir.join(PLANS_DIR))
    }

    fn path(dir: &Path, name: &str) -> Result<PathBuf, Error> {
        validate_plan_name(name)?;
        Ok(dir.join(format!("{name}.{PLAN_FILE_EXTENSION}")))
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Plan>> {
        // A plan is replaced whole, so a panic elsewhere cannot leave the map half-edited.
        self.memory.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read(&self, memory: &BTreeMap<String, Plan>, name: &str) -> Result<Option<Plan>, Error> {
        let Some(dir) = &self.dir else {
            validate_plan_name(name)?;
            return Ok(memory.get(name).cloned());
        };
        let path = Self::path(dir, name)?;
        let Some(text) = read_capped(&path, MAX_PLAN_FILE_BYTES)? else {
            return Ok(None);
        };
        let plan: Plan = serde_json::from_str(&text).map_err(|e| layout_error(&path, format!("not a plan: {e}")))?;
        if plan.name != name {
            return Err(layout_error(&path, format!("holds the plan {:?}", plan.name)));
        }
        plan.validate().map_err(|e| layout_error(&path, e.to_string()))?;
        Ok(Some(plan))
    }

    fn write(&self, memory: &mut BTreeMap<String, Plan>, plan: &Plan) -> Result<(), Error> {
        let Some(dir) = &self.dir else {
            memory.insert(plan.name.clone(), plan.clone());
            return Ok(());
        };
        let mut bytes = serde_json::to_vec_pretty(plan).map_err(|e| Error::Store(Box::new(e)))?;
        bytes.push(b'\n');
        write_atomic(&Self::path(dir, &plan.name)?, &bytes)
    }

    /// Every plan, ordered by name. Fails on a file that is not a valid plan of that name.
    pub fn list(&self) -> Result<Vec<Plan>, Error> {
        let memory = self.lock();
        let Some(dir) = &self.dir else {
            return Ok(memory.values().cloned().collect());
        };
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io_error(dir)(e)),
        };
        let mut names = Vec::new();
        for entry in entries {
            let path = entry.map_err(io_error(dir))?.path();
            let is_plan_file = path.extension().is_some_and(|ext| ext == PLAN_FILE_EXTENSION);
            let stem = path.file_stem().and_then(|stem| stem.to_str());
            // Staging files start with '.', and anything else foreign is not ours to read.
            if let (true, Some(stem)) = (is_plan_file, stem)
                && validate_plan_name(stem).is_ok()
            {
                names.push(stem.to_owned());
            }
        }
        names.sort();
        let mut plans = Vec::new();
        for name in names {
            plans.extend(self.read(&memory, &name)?);
        }
        Ok(plans)
    }

    pub fn get(&self, name: &str) -> Result<Option<Plan>, Error> {
        self.read(&self.lock(), name)
    }

    /// Stores `plan` as new; fails with `PlanExists` when its name is taken.
    pub fn create(&self, plan: &Plan) -> Result<(), Error> {
        let mut memory = self.lock();
        if self.read(&memory, &plan.name)?.is_some() {
            return Err(Error::PlanExists(plan.name.clone()));
        }
        self.write(&mut memory, plan)
    }

    /// Replaces the plan `name` with what `change` makes of it. Fails with `UnknownPlan`, or with
    /// what `change` fails with, leaving the stored plan as it was.
    pub fn modify(&self, name: &str, change: impl FnOnce(&Plan) -> Result<Plan, Error>) -> Result<Plan, Error> {
        let mut memory = self.lock();
        let current = self.read(&memory, name)?.ok_or_else(|| Error::UnknownPlan(name.to_owned()))?;
        let next = change(&current)?;
        self.write(&mut memory, &next)?;
        Ok(next)
    }

    /// Fails with `UnknownPlan` when there is no such plan.
    pub fn delete(&self, name: &str) -> Result<(), Error> {
        let mut memory = self.lock();
        let Some(dir) = &self.dir else {
            validate_plan_name(name)?;
            return memory.remove(name).map(|_| ()).ok_or_else(|| Error::UnknownPlan(name.to_owned()));
        };
        let path = Self::path(dir, name)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(Error::UnknownPlan(name.to_owned())),
            Err(e) => Err(io_error(&path)(e)),
        }
    }
}
