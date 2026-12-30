//! Makes the git checkouts a server needs: of a project that is added to it, and of the codebases a
//! project lists.

use std::path::Path;
use std::time::Duration;

use cel_extract::{CancelFlag, GitConfig, run_git};

use crate::Error;
use crate::repo::{PROTOCOL_PINS, redact_userinfo};
use crate::source::git_error;
use crate::ssh_keys::SshKeys;

/// Comes after `PROTOCOL_PINS`, so it wins: a URL sent by a caller must not read the disk of the
/// machine that clones it.
const NO_LOCAL_CLONES: [&str; 2] = ["-c", "protocol.file.allow=never"];

/// Clones `url` into `name`, a new directory in `parent`. Only https, ssh and git URLs work. The
/// user's git configuration applies, so credential helpers do, and `ssh_keys` are tried on an ssh
/// URL, but nothing ever prompts. Fails with `GitFailed`, whose text carries no credentials,
/// `GitTimeout`, `GitSpawn`, or `Extract(Cancelled)` once `cancel` is tripped; the directory may then
/// be half made.
pub fn clone_project(
    parent: &Path,
    name: &str,
    url: &str,
    ssh_keys: Option<&SshKeys>,
    timeout: Duration,
    cancel: &CancelFlag,
) -> Result<(), Error> {
    clone(parent, name, url, &[], ssh_keys, timeout, cancel)
}

/// `clone_project` without writing the files out: a codebase is only ever read at a commit.
pub(crate) fn clone_codebase(
    parent: &Path,
    name: &str,
    url: &str,
    ssh_keys: Option<&SshKeys>,
    timeout: Duration,
    cancel: &CancelFlag,
) -> Result<(), Error> {
    clone(parent, name, url, &["--no-checkout"], ssh_keys, timeout, cancel)
}

fn clone(
    parent: &Path,
    name: &str,
    url: &str,
    options: &[&str],
    ssh_keys: Option<&SshKeys>,
    timeout: Duration,
    cancel: &CancelFlag,
) -> Result<(), Error> {
    let args =
        [PROTOCOL_PINS.as_slice(), &NO_LOCAL_CLONES, &["clone", "--quiet"], options, &["--", url, name]].concat();
    let config = GitConfig { timeout, user_config: true, cancel: Some(cancel.clone()), ..GitConfig::default() };
    // Git removes what a failed clone made, so each attempt starts clean.
    let attempt = |config: &GitConfig| match run_git(parent, &args, config) {
        Ok(_) => Ok(()),
        Err(e) => Err(match git_error(&args, timeout, e) {
            Error::GitFailed { command, code, stderr } => {
                Error::GitFailed { command: redact_userinfo(&command), code, stderr: redact_userinfo(&stderr) }
            }
            other => other,
        }),
    };
    match ssh_keys {
        Some(keys) => keys.run(url, &config, attempt),
        None => attempt(&config),
    }
}

/// Makes the existing directory `dir` a repository with one empty commit, which gives a project
/// without code a branch to hang its model on.
pub fn init_project(dir: &Path, timeout: Duration, cancel: &CancelFlag) -> Result<(), Error> {
    let config = GitConfig { timeout, cancel: Some(cancel.clone()), ..GitConfig::default() };
    let author = ["-c", "user.name=cel", "-c", "user.email=cel@localhost"];
    let commit = [author.as_slice(), &["commit", "--quiet", "--allow-empty", "-m", "cel: new project"]].concat();
    for args in [["init", "--quiet"].as_slice(), &commit] {
        run_git(dir, args, &config).map_err(|e| git_error(args, timeout, e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(20);

    #[test]
    fn test_clone_project_never_reads_a_local_repository() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source");
        std::fs::create_dir(&source).expect("mkdir");
        init_project(&source, TIMEOUT, &CancelFlag::default()).expect("init");
        for url in [source.display().to_string(), format!("file://{}", source.display())] {
            let refused = clone_project(dir.path(), "copy", &url, None, TIMEOUT, &CancelFlag::default());
            assert!(
                matches!(&refused, Err(Error::GitFailed { stderr, .. }) if stderr.contains("not allowed")),
                "{refused:?}"
            );
            assert!(!dir.path().join("copy").exists());
        }
    }

    #[test]
    fn test_clone_project_stops_when_cancelled_and_shows_no_credentials() {
        let dir = tempfile::tempdir().expect("tempdir");
        let url = "https://me:secret@127.0.0.1:9/x.git";
        let failed =
            clone_project(dir.path(), "copy", url, None, TIMEOUT, &CancelFlag::default()).expect_err("unreachable");
        assert!(!failed.to_string().contains("secret"), "{failed}");

        let cancel = CancelFlag::default();
        cancel.cancel();
        let stopped = clone_project(dir.path(), "copy", url, None, TIMEOUT, &cancel);
        assert!(matches!(stopped, Err(Error::Extract(cel_extract::Error::Cancelled { .. }))), "{stopped:?}");
    }
}
