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
use std::path::Path;

use super::git_models::GitModelStore;
use super::types::{BackendId, ProjectIdentity, strip_userinfo};
use crate::error::Error;
use crate::repo::GitRepo;

/// `HEAD` of the clone names this branch, which stays unborn: the clone is never checked out.
const CLONE_HEAD_BRANCH: &str = "main";
const MODEL_BRANCH_PREFIX: &str = "refs/heads/";

/// Opens the sidecar whose remote is `location`, with its working copy at `clone_dir`, creating
/// the working copy when `clone_dir` does not exist. Nothing is fetched or pushed.
pub(super) fn open(project: &GitRepo, location: &str, clone_dir: &Path) -> Result<GitModelStore, Error> {
    check_location(location)?;
    let clone = match fs::symlink_metadata(clone_dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => project.init_sibling(clone_dir, location, CLONE_HEAD_BRANCH)?,
        Err(source) => return Err(Error::Io { path: clone_dir.display().to_string(), source }),
        Ok(_) => open_existing(project, location, clone_dir)?,
    };
    Ok(GitModelStore::new(BackendId::SIDECAR, location, clone, MODEL_BRANCH_PREFIX))
}

fn open_existing(project: &GitRepo, location: &str, clone_dir: &Path) -> Result<GitRepo, Error> {
    let refuse = |reason: String| Error::StoreLayout { path: clone_dir.display().to_string(), reason };
    let meta = fs::symlink_metadata(clone_dir)
        .map_err(|source| Error::Io { path: clone_dir.display().to_string(), source })?;
    if !meta.is_dir() {
        return Err(refuse("exists and is not a directory".to_owned()));
    }
    let foreign = || refuse(format!("exists and is not the sidecar clone of {}", strip_userinfo(location)));
    let clone = project.open_sibling(clone_dir).map_err(|e| match e {
        Error::InvalidRepo { .. } => foreign(),
        other => other,
    })?;
    // A directory inside another repository answers with that repository's top level.
    let same_dir = |a: &Path, b: &Path| matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b);
    if !same_dir(clone.toplevel(), clone_dir) || clone.origin_url()?.as_deref() != Some(location) {
        return Err(foreign());
    }
    Ok(clone)
}

/// A sidecar location is where git fetches from: an absolute path, a URL, or the scp form. A
/// relative path would mean something else in every directory, `::` is git's remote-helper
/// syntax (which can name a program to run), and a leading `-` would read as an option.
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
    let is_path = Path::new(location).is_absolute();
    if !is_path && location.split_once("://").is_none() && ProjectIdentity::from_remote_url(location).is_err() {
        return Err(bad("must be an absolute path, a URL or user@host:path"));
    }
    Ok(())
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
            ("", false),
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
