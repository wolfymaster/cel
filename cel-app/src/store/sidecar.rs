//! Models in a separate git repository, the sidecar, shared through one remote.
//!
//! The working copy is a local non-bare repository that is never checked out: `git init` plus
//! `origin` set to the sidecar's location. Model commits sit on its branches, one branch per
//! project branch, so the sidecar's base model (the project's default branch name) and every
//! other branch mirror the project's. A directory that already exists at the clone path is
//! refused unless it is this very clone (same `origin`), so the store never writes into a
//! repository it did not make.

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use super::git_models::{GitModelStore, RepoSource};
use super::git_remote::GitRemote;
use super::resolve::working_copy_key;
use super::services::Services;
use super::types::{BackendId, ProjectIdentity, strip_userinfo};
use crate::error::Error;
use crate::repo::{GitRepo, SIDECAR_MARKER_KEY};

/// `HEAD` of the clone names this branch, which stays unborn: the clone is never checked out.
const CLONE_HEAD_BRANCH: &str = "main";
const MODEL_BRANCH_PREFIX: &str = "refs/heads/";
/// Only the user may enter the working copy: it holds every branch's model.
const CLONE_DIR_MODE: u32 = 0o700;
/// Schemes a sidecar location may use; git reaches the rest through remote helpers or programs.
const ALLOWED_SCHEMES: [&str; 4] = ["https", "ssh", "git", "file"];

/// The sidecar whose remote is `location`, with its working copy at `clone_dir`. The working copy
/// is made by the first write; until then there is no model and nothing exists on disk. A
/// directory that is already there must be this project's clone of this sidecar.
pub(super) fn open(
    project: &GitRepo,
    location: &str,
    clone_dir: &Path,
    services: Services,
) -> Result<GitModelStore, Error> {
    check_location(location)?;
    let identity = ProjectIdentity::of_project(project.origin_url()?.as_deref(), project.toplevel())?;
    let clone = SidecarClone {
        project: project.clone(),
        location: location.to_owned(),
        clone_dir: clone_dir.to_path_buf(),
        marker: working_copy_key(&identity, location),
        services,
        opened: Mutex::new(None),
    };
    clone.existing()?;
    Ok(GitModelStore::new(BackendId::SIDECAR, location, clone, MODEL_BRANCH_PREFIX, Some(GitRemote::origin_branches())))
}

struct SidecarClone {
    project: GitRepo,
    location: String,
    clone_dir: PathBuf,
    /// What `cel.sidecar` holds in a clone made for this project and location.
    marker: String,
    services: Services,
    opened: Mutex<Option<GitRepo>>,
}

impl SidecarClone {
    fn io(&self, path: &Path) -> impl FnOnce(std::io::Error) -> Error {
        let path = path.display().to_string();
        move |source| Error::Io { path, source }
    }

    fn cached(&self) -> Option<GitRepo> {
        self.opened.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn remember(&self, repo: &GitRepo) {
        *self.opened.lock().unwrap_or_else(PoisonError::into_inner) = Some(repo.clone());
    }

    /// Opens what is at `clone_dir`, which must be a clone cel made: a plain directory holding
    /// a repository of its own that carries this store's marker, has this `origin` and was never
    /// checked out. Anything else (a user's own clone of the same remote included) is refused, so
    /// the store never moves refs in a repository it did not make.
    fn open_existing(&self) -> Result<GitRepo, Error> {
        let refuse = |reason: String| Error::StoreLayout { path: self.clone_dir.display().to_string(), reason };
        let meta = fs::symlink_metadata(&self.clone_dir).map_err(self.io(&self.clone_dir))?;
        if !meta.is_dir() {
            return Err(refuse("exists and is not a directory".to_owned()));
        }
        let foreign = || refuse(format!("exists and is not the sidecar clone of {}", strip_userinfo(&self.location)));
        let clone = self.project.open_sibling(&self.clone_dir).map_err(|e| match e {
            Error::InvalidRepo { .. } => foreign(),
            other => other,
        })?;
        // A directory inside another repository answers with that repository's top level.
        let same_dir =
            |a: &Path, b: &Path| matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b);
        let checked_out = || fs::symlink_metadata(clone.toplevel().join(".git/index")).is_ok();
        if !same_dir(clone.toplevel(), &self.clone_dir)
            || clone.origin_url()?.as_deref() != Some(self.location.as_str())
            || clone.local_config(SIDECAR_MARKER_KEY)?.as_deref() != Some(self.marker.as_str())
            || checked_out()
        {
            return Err(foreign());
        }
        Ok(clone)
    }

    /// Makes the working copy in a sibling directory and renames it into place, so a half-made
    /// clone is never at `clone_dir` and of two first writers racing exactly one makes it.
    fn create(&self) -> Result<(), Error> {
        let parent = self.clone_dir.parent().ok_or_else(|| Error::StoreLayout {
            path: self.clone_dir.display().to_string(),
            reason: "has no parent directory".to_owned(),
        })?;
        fs::create_dir_all(parent).map_err(self.io(parent))?;
        let name = self.clone_dir.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let staging = parent.join(format!(".{name}.new-{}", self.services.token()?));
        fs::DirBuilder::new().mode(CLONE_DIR_MODE).create(&staging).map_err(self.io(&staging))?;
        let made = self.project.init_sibling(&staging, &self.location, CLONE_HEAD_BRANCH, &self.marker);
        let placed = made.and_then(|()| match fs::rename(&staging, &self.clone_dir) {
            Ok(()) => Ok(()),
            // Someone else placed theirs first: use it, after checking it like any other.
            Err(_) if fs::symlink_metadata(&self.clone_dir).is_ok() => Ok(()),
            Err(e) => Err(self.io(&self.clone_dir)(e)),
        });
        // Whatever is left at the staging path is ours alone: a failed init, or the loser's copy.
        let cleaned = fs::remove_dir_all(&staging);
        placed?;
        match cleaned {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(self.io(&staging)(e)),
            _ => Ok(()),
        }
    }
}

impl RepoSource for SidecarClone {
    fn existing(&self) -> Result<Option<GitRepo>, Error> {
        if let Some(repo) = self.cached() {
            return Ok(Some(repo));
        }
        match fs::symlink_metadata(&self.clone_dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(self.io(&self.clone_dir)(e)),
            Ok(_) => {
                let repo = self.open_existing()?;
                self.remember(&repo);
                Ok(Some(repo))
            }
        }
    }

    fn ensure(&self) -> Result<GitRepo, Error> {
        if let Some(repo) = self.existing()? {
            return Ok(repo);
        }
        self.create()?;
        self.existing()?.ok_or_else(|| Error::StoreLayout {
            path: self.clone_dir.display().to_string(),
            reason: "the working copy disappeared right after it was made".to_owned(),
        })
    }
}

/// A sidecar location is where git fetches from: an absolute path, a URL of an allowed scheme, or
/// the scp form. A relative path would mean something else in every directory, `::` is git's
/// remote-helper syntax (which can name a program to run), other schemes are helpers too, and a
/// leading `-` would read as an option.
fn check_location(location: &str) -> Result<(), Error> {
    let bad = |reason| Error::InvalidStoreSpec {
        input: format!("{}:{}", BackendId::SIDECAR, strip_userinfo(location)),
        reason,
    };
    if location.is_empty() {
        return Err(bad("needs the path or URL of the sidecar repository"));
    }
    if location.starts_with('-') || location.contains("::") || location.chars().any(char::is_control) {
        return Err(bad("must not start with '-', contain '::' or contain control characters"));
    }
    if Path::new(location).is_absolute() {
        return Ok(());
    }
    match location.split_once("://") {
        Some((scheme, _)) if ALLOWED_SCHEMES.contains(&scheme) => Ok(()),
        Some(_) => Err(bad("the URL scheme must be https, ssh, git or file")),
        None if ProjectIdentity::from_remote_url(location).is_ok() => Ok(()),
        None => Err(bad("must be an absolute path, a URL or user@host:path")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sidecar_locations_are_checked() {
        let table = [
            ("/srv/models.git", true),
            ("https://host/o/r.git", true),
            ("ssh://git@host/o/r", true),
            ("git@host:o/r.git", true),
            ("git://host/o/r.git", true),
            ("file:///srv/models.git", true),
            ("", false),
            ("foo://host/o/r", false),
            ("ext://sh", false),
            ("http://host/o/r", false),
            ("HTTPS://host/o/r", false),
            ("relative/dir", false),
            ("../models.git", false),
            ("-oProxyCommand=x", false),
            ("ext::sh -c touch% /tmp/x", false),
            ("/srv/a\nb", false),
        ];
        for (location, ok) in table {
            assert_eq!(check_location(location).is_ok(), ok, "{location:?}");
        }
    }
}
