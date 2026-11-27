//! A git repository as the CLI sees it: the toplevel every command is confined to, and the few
//! git reads the commands share. Every subprocess goes through canvas-extract's runner.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use canvas_app::{
    AppConfig, BackendId, BranchName, CanvasFiles, Describes, Expected, GitRepo, InRepoStore, Lineage, ModelAt,
    ModelStore, OsEntropy, ProjectIdentity, RepoConfig, Serial, StateMeta, StoreConfig, StoreEnv, StoreRegistry,
    StoreSpec, SystemClock, WriteRequest, load_store_choice,
};
use canvas_core::{Clock, Model, serialize};
use canvas_extract::{GitConfig, run_git};

use crate::error::Error;

/// Exit status git uses for "not a repository" and similar fatal usage errors.
const GIT_FATAL_CODE: i32 = 128;
/// Exit status of `rev-parse --verify --quiet` for a name that does not resolve.
const GIT_UNRESOLVED_CODE: i32 = 1;

/// The branch name a detached `HEAD` works under.
const DETACHED_BRANCH: &str = "HEAD";

/// A repository resolved to its toplevel. Commands read code only inside `toplevel`; the model
/// they describe it with lives in `store`, which is the project's own `.canvas/` unless the
/// project or the user chose another.
#[derive(Clone)]
pub struct Repo {
    toplevel: PathBuf,
    git_dir: PathBuf,
    git: GitConfig,
    app: GitRepo,
    store: Arc<dyn ModelStore>,
    clock: SystemClock,
}

/// The working-tree file list, plus names that could not be used.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Listing {
    /// Sorted, deduplicated, repo-relative with `/` separators; files deleted from the working
    /// tree but still in the index are left out.
    pub files: Vec<String>,
    /// Paths that are not valid UTF-8 (lossily spelled); they cannot become facts.
    pub skipped: Vec<String>,
}

impl Repo {
    /// Resolves `path` (any directory inside a repository) to the repository toplevel, keeping
    /// the model in the project's own `.canvas/` whatever any config says. Fails with `NotARepo`
    /// outside a repository and `Io` when `path` does not exist.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let path = fs::canonicalize(path).map_err(|source| Error::Io { path: path.to_path_buf(), source })?;
        let git = GitConfig::default();
        let probe = |args: &[&str]| match run_git(&path, args, &git) {
            Err(canvas_extract::Error::GitFailed { code: Some(GIT_FATAL_CODE), .. }) => {
                Err(Error::NotARepo(path.clone()))
            }
            other => Ok(other?),
        };
        let toplevel = text(probe(&["rev-parse", "--show-toplevel"])?)?;
        let git_dir = text(probe(&["rev-parse", "--absolute-git-dir"])?)?;
        let toplevel = PathBuf::from(toplevel.trim_end());
        let app = GitRepo::new(&toplevel, &AppConfig::default(), &RepoConfig::default())?;
        let store = Arc::new(InRepoStore::new(app.clone()));
        Ok(Self { toplevel, git_dir: PathBuf::from(git_dir.trim_end()), git, app, store, clock: SystemClock::new()? })
    }

    /// Like `open`, but the model's store is the one `flag`, the project's `canvas.toml` or the
    /// user's `stores.toml` chooses, falling back to the project's own `.canvas/`.
    pub fn open_resolved(path: &Path, flag: Option<&StoreSpec>, env: &StoreEnv) -> Result<Self, Error> {
        let mut repo = Self::open(path)?;
        let resolved = load_store_choice(flag, &repo.app, env)?;
        repo.store = StoreRegistry::builtin().open(&resolved.spec, repo.app.clone(), StoreConfig::default())?;
        Ok(repo)
    }

    pub fn toplevel(&self) -> &Path {
        &self.toplevel
    }

    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// canvas-app's reader for `.canvas/` at any revision and in the working tree.
    pub fn canvas_repo(&self) -> &GitRepo {
        &self.app
    }

    pub fn store(&self) -> &dyn ModelStore {
        self.store.as_ref()
    }

    pub fn git_config(&self) -> &GitConfig {
        &self.git
    }

    /// Stdout of `git <args>` at the toplevel as text.
    pub fn git_text(&self, args: &[&str]) -> Result<String, Error> {
        text(run_git(&self.toplevel, args, &self.git)?)
    }

    /// The commit HEAD names, or `None` in a repository without commits.
    pub fn head(&self) -> Result<Option<String>, Error> {
        match run_git(&self.toplevel, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"], &self.git) {
            Ok(out) => Ok(Some(text(out)?.trim().to_string())),
            Err(canvas_extract::Error::GitFailed { code: Some(GIT_UNRESOLVED_CODE), .. }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// The working-tree listing: tracked files plus untracked files that are not ignored.
    pub fn list_files(&self) -> Result<Listing, Error> {
        let raw =
            run_git(&self.toplevel, &["ls-files", "-z", "--cached", "--others", "--exclude-standard"], &self.git)?;
        let mut names = BTreeSet::new();
        let mut listing = Listing::default();
        for entry in raw.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            match std::str::from_utf8(entry) {
                Ok(name) => {
                    names.insert(name.to_string());
                }
                Err(_) => listing.skipped.push(String::from_utf8_lossy(entry).into_owned()),
            }
        }
        listing.files = names
            .into_iter()
            .filter(|name| fs::symlink_metadata(self.toplevel.join(name)).is_ok_and(|m| m.is_file()))
            .collect();
        Ok(listing)
    }

    /// The branch whose model commands work on: the checked-out one, or `HEAD` when detached. The
    /// in-repo store addresses the working tree, not a name, so it gets whatever git's branch is
    /// even where `BranchName` would refuse it; every other store needs a valid name.
    fn working_branch(&self) -> Result<BranchName, Error> {
        let name = match self.app.current_branch() {
            Ok(name) => name,
            Err(canvas_app::Error::DetachedHead) => DETACHED_BRANCH.to_owned(),
            Err(other) => return Err(other.into()),
        };
        match BranchName::new(&name) {
            Err(_) if self.store.backend() == BackendId::IN_REPO => Ok(BranchName::new(DETACHED_BRANCH)?),
            other => Ok(other?),
        }
    }

    /// The model of the working branch's working copy, or `None` when the store has none.
    pub fn working_canvas(&self) -> Result<Option<CanvasFiles>, Error> {
        let branch = self.working_branch()?;
        let stored = self.store.read(&ModelAt::Working { branch: &branch })?;
        Ok(stored.map(|model| Arc::unwrap_or_clone(model.files)))
    }

    /// The model at `rev`: any project revision for the in-repo store, a branch name for the
    /// others. `None` when there is none.
    pub fn canvas_at(&self, rev: &str) -> Result<Option<Arc<CanvasFiles>>, Error> {
        Ok(self.store.read(&ModelAt::Rev(rev))?.map(|model| model.files))
    }

    /// Stores the model `new`, whose predecessor was `old`: only the files that differ between
    /// the two serializations change, everything else the store holds is kept byte for byte.
    /// Returns the repo-relative paths written or removed, sorted. Fails with `NoCanvas` when the
    /// store has no model yet and with `StaleModel` when it changed since it was read here.
    pub fn write_canvas(&self, old: &Model, new: &Model) -> Result<Vec<String>, Error> {
        let branch = self.working_branch()?;
        let stored = self
            .store
            .read(&ModelAt::Working { branch: &branch })?
            .ok_or_else(|| Error::NoCanvas(self.toplevel.display().to_string()))?;
        let (before, after) = (serialize(old)?, serialize(new)?);
        let mut files = (*stored.files).clone();
        let mut touched = Vec::new();
        for (path, text) in &after {
            if before.get(path) != Some(text) {
                files.insert(path.clone(), text.clone());
                touched.push(path.clone());
            }
        }
        for path in before.keys().filter(|path| !after.contains_key(*path)) {
            files.remove(path);
            touched.push(path.clone());
        }
        if touched.is_empty() {
            return Ok(touched);
        }
        let meta = match &stored.meta {
            Some(previous) => Some(self.meta_after(previous)?),
            None => None,
        };
        let req = WriteRequest {
            branch: &branch,
            files: &files,
            meta: meta.as_ref(),
            expected: &Expected::At(stored.revision),
            when_ms: self.clock.now_millis(),
        };
        self.store.write(&req)?;
        touched.sort();
        Ok(touched)
    }

    /// Stores `files` as the working branch's first model. Fails with `AlreadyExists` naming what
    /// is in the way, and writes nothing then.
    pub fn create_canvas(&self, files: &CanvasFiles) -> Result<(), Error> {
        let branch = self.working_branch()?;
        let meta = StateMeta {
            lineage: Lineage::from_entropy(&mut OsEntropy::new()?),
            serial: Serial::FIRST,
            describes: self.describes()?,
        };
        let req = WriteRequest {
            branch: &branch,
            files,
            meta: Some(&meta),
            expected: &Expected::Absent,
            when_ms: self.clock.now_millis(),
        };
        match self.store.write(&req) {
            Err(canvas_app::Error::ModelExists(what)) => Err(Error::AlreadyExists(what)),
            other => Ok(other.map(|_| ())?),
        }
    }

    fn meta_after(&self, previous: &StateMeta) -> Result<StateMeta, Error> {
        Ok(StateMeta {
            lineage: previous.lineage.clone(),
            serial: previous.serial.next()?,
            describes: self.describes()?,
        })
    }

    /// The commit of `HEAD` and the project it belongs to, when there is a commit.
    fn describes(&self) -> Result<Option<Describes>, Error> {
        let Some(head) = self.head()? else {
            return Ok(None);
        };
        let origin = self.app.origin_url()?;
        let project = ProjectIdentity::of_project(origin.as_deref(), &self.toplevel)?;
        Ok(Some(Describes::new(project, &head)?))
    }

    /// Reads a working-tree file inside the repository; `None` when it does not exist. Fails with
    /// `UnsafePath` when the file or any directory above it is a symlink, so a link cannot make
    /// the read leave the repository.
    pub fn read_working_file(&self, relative: &str) -> Result<Option<String>, Error> {
        let mut path = self.toplevel.clone();
        let mut parts = relative.split('/').peekable();
        while let Some(part) = parts.next() {
            path.push(part);
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_symlink() => return Err(Error::UnsafePath(relative.to_string())),
                Ok(meta) if parts.peek().is_none() && !meta.is_file() => {
                    return Err(Error::UnsafePath(relative.to_string()));
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(source) => return Err(Error::Io { path, source }),
            }
        }
        match fs::read(&path) {
            Ok(bytes) => String::from_utf8(bytes).map(Some).map_err(|_| Error::NotUtf8(relative.to_string())),
            Err(source) => Err(Error::Io { path, source }),
        }
    }
}

fn text(bytes: Vec<u8>) -> Result<String, Error> {
    String::from_utf8(bytes).map_err(|_| Error::BadGitOutput("output is not UTF-8".into()))
}
