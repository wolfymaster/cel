//! A git repository as the CLI sees it: the toplevel every command is confined to, and the few
//! git reads the commands share. Every subprocess goes through cel-extract's runner.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cel_app::{
    AppConfig, BranchName, CelFiles, Describes, Expected, GitRepo, InRepoStore, ModelAt, ModelStore, NarrationLimits,
    ProjectIdentity, RepoConfig, Serial, Services, StateMeta, StoreConfig, StoreEnv, StoreRegistry, StoreSpec,
    WriteRequest, describes_after, load_store_choice,
};
use cel_core::{Model, serialize};
use cel_extract::{GitConfig, run_git};

use crate::error::Error;

/// Exit status git uses for "not a repository" and similar fatal usage errors.
const GIT_FATAL_CODE: i32 = 128;
/// Exit status of `rev-parse --verify --quiet` for a name that does not resolve.
const GIT_UNRESOLVED_CODE: i32 = 1;

/// The branch name a detached `HEAD` works under.
const DETACHED_BRANCH: &str = "HEAD";

/// A repository resolved to its toplevel. Commands read code only inside `toplevel`; the model
/// they describe it with lives in `store`, which is the project's own `.cel/` unless the
/// project or the user chose another.
#[derive(Clone)]
pub struct Repo {
    toplevel: PathBuf,
    git_dir: PathBuf,
    git: GitConfig,
    app: GitRepo,
    store: Arc<dyn ModelStore>,
    /// Chosen with `--branch`: the branch whose stored model commands use, whatever is checked out.
    branch_override: Option<BranchName>,
    services: Services,
    /// Built once; every store and freshness check of this run uses it.
    store_config: StoreConfig,
    narration: NarrationLimits,
}

/// The model of the working branch as one read saw it: a write built on it is refused when the
/// store changed since.
#[derive(Clone, Debug)]
pub struct WorkingModel {
    branch: BranchName,
    pub files: CelFiles,
    /// `None` when the store keeps no metadata.
    pub meta: Option<StateMeta>,
    /// What a write over exactly this state expects to find.
    expected: Expected,
}

/// What `write_cel` did.
#[derive(Debug)]
pub struct Written {
    /// Repo-relative paths written or removed, sorted.
    pub touched: Vec<String>,
    /// The stored state after the write, to build the next write on.
    pub model: WorkingModel,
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
    /// the model in the project's own `.cel/` whatever any config says. Fails with `NotARepo`
    /// outside a repository and `Io` when `path` does not exist. `services` is the clock and
    /// randomness every write uses.
    pub fn open(path: &Path, services: Services) -> Result<Self, Error> {
        let path = fs::canonicalize(path).map_err(|source| Error::Io { path: path.to_path_buf(), source })?;
        let git = GitConfig::default();
        let probe = |args: &[&str]| match run_git(&path, args, &git) {
            Err(cel_extract::Error::GitFailed { code: Some(GIT_FATAL_CODE), .. }) => Err(Error::NotARepo(path.clone())),
            other => Ok(other?),
        };
        let toplevel = text(probe(&["rev-parse", "--show-toplevel"])?)?;
        let git_dir = text(probe(&["rev-parse", "--absolute-git-dir"])?)?;
        let toplevel = PathBuf::from(toplevel.trim_end());
        let config = AppConfig::default();
        let app = GitRepo::new(&toplevel, &config, &RepoConfig::default())?;
        let store = Arc::new(InRepoStore::new(app.clone()));
        Ok(Self {
            toplevel,
            git_dir: PathBuf::from(git_dir.trim_end()),
            git,
            app,
            store,
            branch_override: None,
            services,
            store_config: StoreConfig::default(),
            narration: config.narration,
        })
    }

    /// Like `open`, but the model's store is the one `flag`, the project's `cel.toml` or the
    /// user's `stores.toml` chooses, falling back to the project's own `.cel/`. `branch`
    /// replaces the checked-out branch as the one whose stored model is used.
    pub fn open_resolved(
        path: &Path,
        flag: Option<&StoreSpec>,
        branch: Option<BranchName>,
        env: &StoreEnv,
        services: Services,
    ) -> Result<Self, Error> {
        let mut repo = Self::open(path, services.clone())?;
        let resolved = load_store_choice(flag, &repo.app, env)?;
        repo.store = StoreRegistry::builtin().open(
            &resolved.spec,
            repo.app.clone(),
            resolved.working_copy,
            repo.store_config.clone(),
            services,
        )?;
        repo.branch_override = branch;
        Ok(repo)
    }

    pub fn toplevel(&self) -> &Path {
        &self.toplevel
    }

    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// cel-app's reader for `.cel/` at any revision and in the working tree.
    pub fn cel_repo(&self) -> &GitRepo {
        &self.app
    }

    pub fn store(&self) -> &Arc<dyn ModelStore> {
        &self.store
    }

    pub fn services(&self) -> &Services {
        &self.services
    }

    pub fn store_config(&self) -> &StoreConfig {
        &self.store_config
    }

    /// The limits narration is merged under when records are brought in from a remote.
    pub fn narration(&self) -> &NarrationLimits {
        &self.narration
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
            Err(cel_extract::Error::GitFailed { code: Some(GIT_UNRESOLVED_CODE), .. }) => Ok(None),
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

    /// The branch whose model commands work on: `--branch`, else the checked-out one. Only a store
    /// that tracks the checkout may work on a detached `HEAD` (or a branch name `BranchName`
    /// refuses): it addresses the working tree, not a name. Every other store needs a name it can
    /// keep.
    pub fn working_branch(&self) -> Result<BranchName, Error> {
        if let Some(branch) = &self.branch_override {
            return Ok(branch.clone());
        }
        let tracks_checkout = self.store.tracks_checkout();
        match self.app.current_branch() {
            Ok(name) => match BranchName::new(&name) {
                Err(_) if tracks_checkout => Ok(BranchName::new(DETACHED_BRANCH)?),
                other => Ok(other?),
            },
            Err(cel_app::Error::DetachedHead) if tracks_checkout => Ok(BranchName::new(DETACHED_BRANCH)?),
            Err(cel_app::Error::DetachedHead) => Err(Error::DetachedHead),
            Err(other) => Err(other.into()),
        }
    }

    /// The working branch's stored model. A git-held store has no model for a branch until its
    /// first write, so the project's default branch's model stands in for it, and the first write
    /// then creates the branch (`Expected::Absent`).
    fn working(&self) -> Result<Option<WorkingModel>, Error> {
        let branch = self.working_branch()?;
        let model = |branch: BranchName, stored: cel_app::StoredModel, expected| WorkingModel {
            branch,
            files: Arc::unwrap_or_clone(stored.files),
            meta: stored.meta,
            expected,
        };
        if let Some(stored) = self.store.read(&ModelAt::Working { branch: &branch })? {
            let expected = Expected::At(stored.revision.clone());
            return Ok(Some(model(branch, stored, expected)));
        }
        if !self.store.forks_base_model() {
            return Ok(None);
        }
        let base = match self.app.default_branch(None, None) {
            Ok(name) => BranchName::new(&name)?,
            Err(cel_app::Error::NoDefaultBranch) => return Ok(None),
            Err(other) => return Err(other.into()),
        };
        if base == branch {
            return Ok(None);
        }
        Ok(self.store.read(&ModelAt::Branch(&base))?.map(|stored| model(branch, stored, Expected::Absent)))
    }

    /// The model of the working branch's working copy, or `None` when the store has none.
    pub fn working_cel(&self) -> Result<Option<CelFiles>, Error> {
        Ok(self.working_model()?.map(|model| model.files))
    }

    /// Like `working_cel`, with the store's metadata (lineage, serial, the described commit)
    /// and the state a write built on this read expects.
    pub fn working_model(&self) -> Result<Option<WorkingModel>, Error> {
        self.working()
    }

    /// The model at `rev`: any project revision for a store that tracks the checkout, a branch
    /// name for the others. `None` when there is none.
    pub fn cel_at(&self, rev: &str) -> Result<Option<Arc<CelFiles>>, Error> {
        let model = if self.store.tracks_checkout() {
            self.store.read(&ModelAt::ProjectRev(rev))?
        } else {
            self.store.read(&ModelAt::Branch(&BranchName::new(rev)?))?
        };
        Ok(model.map(|model| model.files))
    }

    /// Stores the model `new`, whose predecessor was `old` and whose stored form `base` is: only
    /// the files that differ between the two serializations change, everything else `base` holds
    /// is kept byte for byte. Fails with `StaleModel`, writing nothing, when the store changed
    /// since `base` was read.
    pub fn write_cel(&self, base: &WorkingModel, old: &Model, new: &Model) -> Result<Written, Error> {
        let (before, after) = (serialize(old)?, serialize(new)?);
        let mut files = base.files.clone();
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
            return Ok(Written { touched, model: base.clone() });
        }
        let meta = match (&base.meta, self.store.keeps_meta()) {
            (Some(previous), true) => Some(self.meta_after(previous, &files)?),
            _ => None,
        };
        let req = WriteRequest {
            branch: &base.branch,
            files: &files,
            meta: meta.as_ref(),
            expected: &base.expected,
            merged_from: None,
            when_ms: self.services.now_millis(),
        };
        let revision = self.store.write(&req)?;
        touched.sort();
        let model = WorkingModel { branch: base.branch.clone(), files, meta, expected: Expected::At(revision) };
        Ok(Written { touched, model })
    }

    /// Stores `files` as the working branch's first model. Fails with `AlreadyExists` naming what
    /// is in the way, and writes nothing then.
    pub fn create_cel(&self, files: &CelFiles) -> Result<(), Error> {
        let branch = self.working_branch()?;
        let meta = if self.store.keeps_meta() {
            let describes = describes_after(files, &[], self.describes()?)?;
            Some(StateMeta { lineage: self.services.lineage()?, serial: Serial::FIRST, describes })
        } else {
            None
        };
        let req = WriteRequest {
            branch: &branch,
            files,
            meta: meta.as_ref(),
            expected: &Expected::Absent,
            merged_from: None,
            when_ms: self.services.now_millis(),
        };
        match self.store.write(&req) {
            Err(cel_app::Error::ModelExists(what)) => Err(Error::AlreadyExists(what)),
            other => Ok(other.map(|_| ())?),
        }
    }

    fn meta_after(&self, previous: &StateMeta, files: &CelFiles) -> Result<StateMeta, Error> {
        Ok(StateMeta {
            lineage: previous.lineage.clone(),
            serial: previous.serial.next()?,
            describes: describes_after(files, &previous.describes, self.describes()?)?,
        })
    }

    /// The commit of the code the working branch's model describes: the head of `--branch` when
    /// given (which fails with `BranchNotFound` for a branch the project lacks), else `HEAD`.
    /// `None` in a repository without commits.
    pub fn code_head(&self) -> Result<Option<String>, Error> {
        match &self.branch_override {
            Some(branch) => match self.app.local_branch_commit(branch.as_str())? {
                Some(commit) => Ok(Some(commit)),
                None => Err(cel_app::Error::BranchNotFound(branch.to_string()).into()),
            },
            None => self.head(),
        }
    }

    /// The commit of the code the model of `branch` describes: the head of the working branch's
    /// code for the working branch itself, the project branch of that name otherwise. `None` when
    /// the project has no such branch.
    pub fn describes_of(&self, branch: &BranchName) -> Result<Option<Describes>, Error> {
        let head = if self.working_branch()? == *branch {
            self.code_head()?
        } else {
            self.app.local_branch_commit(branch.as_str())?
        };
        head.map(|commit| Ok(Describes::new(self.identity()?, &commit)?)).transpose()
    }

    /// The identity of this project, as models and stores name it.
    pub fn identity(&self) -> Result<ProjectIdentity, Error> {
        let origin = self.app.origin_url()?;
        Ok(ProjectIdentity::of_project(origin.as_deref(), &self.toplevel)?)
    }

    /// The code head and the project it belongs to, when there is a commit.
    fn describes(&self) -> Result<Option<Describes>, Error> {
        let Some(head) = self.code_head()? else {
            return Ok(None);
        };
        Ok(Some(Describes::new(self.identity()?, &head)?))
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
