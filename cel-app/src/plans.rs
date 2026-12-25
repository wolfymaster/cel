//! Where plans live: one JSON file per plan in a directory outside `.cel/`, or in memory.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use cel_core::{Plan, Release, validate_plan_name};
use serde::Serialize;

use crate::error::Error;
use crate::fsutil::{CreateOutcome, io_error, layout_error, link_new, read_capped, write_atomic};
use crate::releases::RELEASES_SUBDIR;
use crate::store::ModelStore;
use crate::store::plan_merge::{merge_plans, merge_releases};

/// Largest plan file read back; a plan within its caps is far smaller.
const MAX_PLAN_FILE_BYTES: u64 = 4 * 1024 * 1024;
const PLAN_FILE_EXTENSION: &str = "json";
/// Where plans live inside the git directory, next to the other local state (`cel/sync.json`).
const PLANS_DIR: &str = "cel/plans";
/// Held while a file of the directory it is in changes.
const LOCK_FILE: &str = ".lock";
/// Beside plans that were copied into a store: the directories they were copied to, one per line.
const COPIED_FILE: &str = ".copied-to";

/// Which of the two kinds of document a [`PlanStore`] keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum DocumentKind {
    Plan,
    Release,
}

/// A plan or a release, whole, to carry from one [`PlanStore`] to another. Two are equal when the
/// stores hold the same thing under the same name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanDocument {
    kind: DocumentKind,
    name: String,
    text: String,
}

impl PlanDocument {
    /// `plan <name>` or `release <name>`.
    pub fn label(&self) -> String {
        label(self.kind, &self.name)
    }
}

/// Every plan and release of a [`PlanStore`].
#[derive(Debug, Default)]
pub struct PlanDocuments {
    /// Plans first, then releases, each ordered by name.
    pub documents: Vec<PlanDocument>,
    /// The label of each one that cannot be read, with why.
    pub unreadable: Vec<(String, Error)>,
}

fn label(kind: DocumentKind, name: &str) -> String {
    match kind {
        DocumentKind::Plan => format!("plan {name}"),
        DocumentKind::Release => format!("release {name}"),
    }
}

/// Keeps other processes from changing a directory of plans; released when dropped.
pub(crate) struct DirLock {
    _file: Option<fs::File>,
}

/// Waits for the lock of `dir`, which is created when missing. Without a directory there is no
/// other process to keep out.
pub(crate) fn lock_dir(dir: Option<&Path>) -> Result<DirLock, Error> {
    let Some(dir) = dir else {
        return Ok(DirLock { _file: None });
    };
    fs::create_dir_all(dir).map_err(io_error(dir))?;
    let path = dir.join(LOCK_FILE);
    let file = fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path).map_err(io_error(&path))?;
    file.lock().map_err(io_error(&path))?;
    Ok(DirLock { _file: Some(file) })
}

fn to_text<T: Serialize>(document: &T) -> Result<String, Error> {
    serde_json::to_string_pretty(document).map(|text| text + "\n").map_err(|e| Error::Store(Box::new(e)))
}

/// Plans are not part of the model and not tracked by git. With a directory every plan is
/// `<dir>/<name>.json`, written atomically; without one they live and die with the process.
///
/// One lock serializes every access within the process and a lock file every change between
/// processes, so a read-modify-write of a plan never interleaves with another.
pub struct PlanStore {
    pub(crate) dir: Option<PathBuf>,
    memory: Mutex<BTreeMap<String, Plan>>,
    /// The releases, in `releases.rs`: they live beside the plans and share the directory's parent.
    pub(crate) releases: Mutex<BTreeMap<String, Release>>,
}

impl PlanStore {
    pub fn in_memory() -> Self {
        Self { dir: None, memory: Mutex::new(BTreeMap::new()), releases: Mutex::new(BTreeMap::new()) }
    }

    /// Files under `dir`, which is created on the first write.
    pub fn in_dir(dir: PathBuf) -> Self {
        Self { dir: Some(dir), memory: Mutex::new(BTreeMap::new()), releases: Mutex::new(BTreeMap::new()) }
    }

    /// The plans of the repository whose git directory is `git_dir`.
    pub fn in_git_dir(git_dir: &Path) -> Self {
        Self::in_dir(git_dir.join(PLANS_DIR))
    }

    /// The plans of a project whose model is kept in `store`: in the store's own place when it has
    /// one for plans, else in the git directory `git_dir`. The first time a store with a place is
    /// opened, the plans of the git directory are copied into it and the originals stay.
    ///
    /// The second value names the files that were not copied because the store holds a different
    /// document under the name.
    pub fn open(store: &dyn ModelStore, git_dir: &Path) -> Result<(Self, Vec<String>), Error> {
        let local = git_dir.join(PLANS_DIR);
        let Some(dir) = store.plans_dir()? else {
            return Ok((Self::in_dir(local), Vec::new()));
        };
        let left = copy_once(&local, &dir)?;
        Ok((Self::in_dir(dir), left))
    }

    /// The names of the stored documents of `kind`, whether or not each can be read.
    pub(crate) fn document_names(&self, kind: DocumentKind) -> Result<BTreeSet<String>, Error> {
        match (kind, &self.dir) {
            (DocumentKind::Plan, None) => Ok(self.lock().keys().cloned().collect()),
            (DocumentKind::Release, None) => Ok(self.release_lock().keys().cloned().collect()),
            (DocumentKind::Plan, Some(dir)) => names_in(dir),
            (DocumentKind::Release, Some(dir)) => names_in(&dir.join(RELEASES_SUBDIR)),
        }
    }

    /// The document `name` as the text it is stored as.
    pub(crate) fn document(&self, kind: DocumentKind, name: &str) -> Result<Option<String>, Error> {
        match kind {
            DocumentKind::Plan => self.get(name)?.as_ref().map(to_text).transpose(),
            DocumentKind::Release => self.get_release(name)?.as_ref().map(to_text).transpose(),
        }
    }

    /// Every plan and release; one that cannot be read does not hide the others.
    pub fn documents(&self) -> Result<PlanDocuments, Error> {
        let mut found = PlanDocuments::default();
        for kind in [DocumentKind::Plan, DocumentKind::Release] {
            for name in self.document_names(kind)? {
                match self.document(kind, &name) {
                    Ok(Some(text)) => found.documents.push(PlanDocument { kind, name, text }),
                    // Deleted since its name was listed.
                    Ok(None) => {}
                    Err(e) => found.unreadable.push((label(kind, &name), e)),
                }
            }
        }
        Ok(found)
    }

    /// What this store holds under the kind and name of `document`.
    pub fn namesake(&self, document: &PlanDocument) -> Result<Option<PlanDocument>, Error> {
        let text = self.document(document.kind, &document.name)?;
        Ok(text.map(|text| PlanDocument { text, ..document.clone() }))
    }

    /// Stores `document` if its [`PlanStore::namesake`] still is `expected`; `false`, with nothing
    /// changed, when it is not.
    pub fn put_document(&self, document: &PlanDocument, expected: Option<&PlanDocument>) -> Result<bool, Error> {
        let expected = expected.map(|expected| expected.text.as_str());
        self.swap_document(document.kind, &document.name, expected, Some(&document.text))
    }

    /// `json` as this store would write it. The text is untrusted: it fails when it is not a valid
    /// document of `kind` called `name`.
    pub(crate) fn normalize(kind: DocumentKind, name: &str, json: &str) -> Result<String, String> {
        match kind {
            DocumentKind::Plan => parse_plan(name, json).and_then(|plan| to_text(&plan).map_err(|e| e.to_string())),
            DocumentKind::Release => {
                parse_release(name, json).and_then(|release| to_text(&release).map_err(|e| e.to_string()))
            }
        }
    }

    /// The document `name` with the changes both sides made to `base`, given as `[base, ours,
    /// theirs]`, or what keeps them from being combined.
    pub(crate) fn merge(kind: DocumentKind, name: &str, texts: [&str; 3]) -> Result<String, String> {
        match kind {
            DocumentKind::Plan => {
                let [base, ours, theirs] = texts.map(|text| parse_plan(name, text));
                to_text(&merge_plans(&base?, &ours?, &theirs?)?)
            }
            DocumentKind::Release => {
                let [base, ours, theirs] = texts.map(|text| parse_release(name, text));
                to_text(&merge_releases(&base?, &ours?, &theirs?)?)
            }
        }
        .map_err(|e| e.to_string())
    }

    /// Makes the document `name` be `next` (`None`: absent) if it still is `expected`; `false`, with
    /// nothing changed, when it is not. `next` is a text [`PlanStore::normalize`] gave.
    pub(crate) fn swap_document(
        &self,
        kind: DocumentKind,
        name: &str,
        expected: Option<&str>,
        next: Option<&str>,
    ) -> Result<bool, Error> {
        let refused = |reason: String| Error::StoreLayout { path: name.to_owned(), reason };
        match kind {
            DocumentKind::Plan => {
                let mut memory = self.lock();
                let _dir = lock_dir(self.dir.as_deref())?;
                let current = self.read(&memory, name)?.as_ref().map(to_text).transpose()?;
                if current.as_deref() != expected {
                    return Ok(false);
                }
                match next {
                    Some(next) => self.write(&mut memory, &parse_plan(name, next).map_err(refused)?)?,
                    None if current.is_some() => self.remove(&mut memory, name)?,
                    None => {}
                }
            }
            DocumentKind::Release => {
                let mut memory = self.release_lock();
                let _dir = lock_dir(self.releases_dir().as_deref())?;
                let current = self.read_release(&memory, name)?.as_ref().map(to_text).transpose()?;
                if current.as_deref() != expected {
                    return Ok(false);
                }
                match next {
                    Some(next) => self.write_release(&mut memory, &parse_release(name, next).map_err(refused)?)?,
                    None if current.is_some() => self.remove_release(&mut memory, name)?,
                    None => {}
                }
            }
        }
        Ok(true)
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
        parse_plan(name, &text).map(Some).map_err(|reason| layout_error(&path, reason))
    }

    fn write(&self, memory: &mut BTreeMap<String, Plan>, plan: &Plan) -> Result<(), Error> {
        let Some(dir) = &self.dir else {
            memory.insert(plan.name.clone(), plan.clone());
            return Ok(());
        };
        write_atomic(&Self::path(dir, &plan.name)?, to_text(plan)?.as_bytes())
    }

    /// Every plan, ordered by name. Fails on a file that is not a valid plan of that name.
    pub fn list(&self) -> Result<Vec<Plan>, Error> {
        let memory = self.lock();
        let Some(dir) = &self.dir else {
            return Ok(memory.values().cloned().collect());
        };
        let names = names_in(dir)?;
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
        let _dir = lock_dir(self.dir.as_deref())?;
        if self.read(&memory, &plan.name)?.is_some() {
            return Err(Error::PlanExists(plan.name.clone()));
        }
        self.write(&mut memory, plan)
    }

    /// Replaces the plan `name` with what `change` makes of it. Fails with `UnknownPlan`, or with
    /// what `change` fails with, leaving the stored plan as it was.
    pub fn modify(&self, name: &str, change: impl FnOnce(&Plan) -> Result<Plan, Error>) -> Result<Plan, Error> {
        let mut memory = self.lock();
        let _dir = lock_dir(self.dir.as_deref())?;
        let current = self.read(&memory, name)?.ok_or_else(|| Error::UnknownPlan(name.to_owned()))?;
        let next = change(&current)?;
        self.write(&mut memory, &next)?;
        Ok(next)
    }

    /// Fails with `UnknownPlan` when there is no such plan.
    pub fn delete(&self, name: &str) -> Result<(), Error> {
        let mut memory = self.lock();
        let _dir = lock_dir(self.dir.as_deref())?;
        self.remove(&mut memory, name)
    }

    fn remove(&self, memory: &mut BTreeMap<String, Plan>, name: &str) -> Result<(), Error> {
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

fn parse_plan(name: &str, json: &str) -> Result<Plan, String> {
    let plan: Plan = serde_json::from_str(json).map_err(|e| format!("not a plan: {e}"))?;
    if plan.name != name {
        return Err(format!("holds the plan {:?}", plan.name));
    }
    // Settled as it is read, so a plan written before `complete` followed the steps is not stuck.
    let plan = plan.settled();
    plan.validate().map_err(|e| e.to_string())?;
    Ok(plan)
}

pub(crate) fn parse_release(name: &str, json: &str) -> Result<Release, String> {
    let release: Release = serde_json::from_str(json).map_err(|e| format!("not a release: {e}"))?;
    if release.name != name {
        return Err(format!("holds the release {:?}", release.name));
    }
    release.validate().map_err(|e| e.to_string())?;
    Ok(release)
}

/// The names of the documents in `dir`; none when it does not exist. Staging files start with '.',
/// and anything else foreign is not ours to read.
pub(crate) fn names_in(dir: &Path) -> Result<BTreeSet<String>, Error> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(io_error(dir)(e)),
    };
    let mut names = BTreeSet::new();
    for entry in entries {
        let path = entry.map_err(io_error(dir))?.path();
        let is_document = path.extension().is_some_and(|ext| ext == PLAN_FILE_EXTENSION);
        let stem = path.file_stem().and_then(|stem| stem.to_str());
        if let (true, Some(stem)) = (is_document, stem)
            && validate_plan_name(stem).is_ok()
        {
            names.insert(stem.to_owned());
        }
    }
    Ok(names)
}

/// Copies the plans and releases of `from` into `to`, once: a directory already copied there is left
/// alone, so what was deleted from `to` since does not come back. Files are copied as they are, a
/// damaged one included, and never over a file that exists; the ones that differ are returned.
fn copy_once(from: &Path, to: &Path) -> Result<Vec<String>, Error> {
    if !from.is_dir() {
        return Ok(Vec::new());
    }
    let _from = lock_dir(Some(from))?;
    let done_path = from.join(COPIED_FILE);
    let target = to.display().to_string();
    let done = read_capped(&done_path, MAX_PLAN_FILE_BYTES)?.unwrap_or_default();
    if done.lines().any(|line| line == target) {
        return Ok(Vec::new());
    }
    let mut left = Vec::new();
    for (sub, prefix) in [(PathBuf::new(), "plan"), (PathBuf::from(RELEASES_SUBDIR), "release")] {
        let (from, to) = (from.join(&sub), to.join(&sub));
        for name in names_in(&from)? {
            let file = format!("{name}.{PLAN_FILE_EXTENSION}");
            let (source, copy) = (from.join(&file), to.join(&file));
            let bytes = fs::read(&source).map_err(io_error(&source))?;
            if link_new(&copy, &bytes)? == CreateOutcome::AlreadyExists
                && fs::read(&copy).map_err(io_error(&copy))? != bytes
            {
                left.push(format!("{prefix} {name}"));
            }
        }
    }
    let mut record = fs::OpenOptions::new().create(true).append(true).open(&done_path).map_err(io_error(&done_path))?;
    writeln!(record, "{target}").map_err(io_error(&done_path))?;
    Ok(left)
}
