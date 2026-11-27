//! Models in the project's own repository, on hidden refs: `refs/canvas/models/<branch>`.
//!
//! Nothing is written to the working tree, and the refs are outside `refs/heads` and
//! `refs/remotes`, so branch listings and `git status` never see them. The location is empty
//! (models stay local) or the name of a remote that will share them.

use super::git_models::GitModelStore;
use super::git_remote::GitRemote;
use super::types::BackendId;
use crate::error::Error;
use crate::namespace::CANVAS_MODELS_PREFIX;
use crate::repo::GitRepo;

const MAX_REMOTE_NAME_LEN: usize = 64;

/// Opens the store in `project`. Fails with `InvalidStoreSpec` when `location` is neither empty
/// nor a plausible remote name. Whether the remote exists is not checked here: only a push or
/// fetch needs it.
pub(super) fn open(project: &GitRepo, location: &str) -> Result<GitModelStore, Error> {
    if !location.is_empty() {
        check_remote_name(location).map_err(|reason| Error::InvalidStoreSpec {
            input: format!("{}:{location}", BackendId::HIDDEN_REFS),
            reason,
        })?;
    }
    let remote = (!location.is_empty()).then(|| GitRemote::named(location));
    Ok(GitModelStore::new(BackendId::HIDDEN_REFS, location, project.clone(), CANVAS_MODELS_PREFIX, remote))
}

/// A remote name becomes a ref path segment (`refs/canvas/remotes/<name>/models/`), so it must be
/// safe there: letters, digits, `.`, `_` and `-`, not starting with `-` or `.`.
fn check_remote_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() || name.len() > MAX_REMOTE_NAME_LEN {
        return Err("a remote name has 1 to 64 characters");
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        return Err("a remote name has only letters, digits, '.', '_' and '-'");
    }
    if name.starts_with(['-', '.']) || name.ends_with('.') || name.contains("..") || name.ends_with(".lock") {
        return Err("a remote name must not start with '-' or '.', end with '.' or '.lock', or contain '..'");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_remote_names_are_checked_for_use_in_ref_paths() {
        let long = "r".repeat(65);
        let table = [
            ("origin", true),
            ("my-fork_2.x", true),
            ("", false),
            ("-x", false),
            (".x", false),
            ("a..b", false),
            ("a.lock", false),
            ("a/b", false),
            ("a b", false),
            ("a:b", false),
            ("é", false),
            (long.as_str(), false),
        ];
        for (name, ok) in table {
            assert_eq!(check_remote_name(name).is_ok(), ok, "{name:?}");
        }
    }
}
