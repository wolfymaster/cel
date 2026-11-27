//! A git repository as the CLI sees it: the toplevel every command is confined to, and the few
//! git reads the commands share. Every subprocess goes through canvas-extract's runner.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use canvas_app::{AppConfig, GitRepo, RepoConfig};
use canvas_extract::{GitConfig, run_git};

use crate::error::Error;

/// Exit status git uses for "not a repository" and similar fatal usage errors.
const GIT_FATAL_CODE: i32 = 128;
/// Exit status of `rev-parse --verify --quiet` for a name that does not resolve.
const GIT_UNRESOLVED_CODE: i32 = 1;

/// A repository resolved to its toplevel. Commands read only inside `toplevel`.
#[derive(Clone)]
pub struct Repo {
    toplevel: PathBuf,
    git_dir: PathBuf,
    git: GitConfig,
    app: GitRepo,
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
    /// Resolves `path` (any directory inside a repository) to the repository toplevel. Fails with
    /// `NotARepo` outside a repository and `Io` when `path` does not exist.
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
        Ok(Self { toplevel, git_dir: PathBuf::from(git_dir.trim_end()), git, app })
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

    /// Fails with `UnsafeCanvasDir` unless `.canvas` and its element directories are each absent
    /// or a real directory, so a write can never be redirected through a symlink.
    pub fn require_plain_canvas_dir(&self) -> Result<(), Error> {
        for relative in [".canvas", ".canvas/nodes", ".canvas/edges", ".canvas/machines"] {
            match fs::symlink_metadata(self.toplevel.join(relative)) {
                Ok(meta) if !meta.is_dir() => return Err(Error::UnsafeCanvasDir(relative.to_string())),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => return Err(Error::Io { path: self.toplevel.join(relative), source }),
            }
        }
        Ok(())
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
