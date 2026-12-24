//! The code of a project that lists several codebases: a checkout per repository, cloned once,
//! fetched after that, and read at the commit `origin` was last seen at.

use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::time::Duration;

use cel_core::Codebase;
use cel_extract::CancelFlag;
use sha2::{Digest as _, Sha256};

use crate::checkout::clone_codebase;
use crate::error::Error;
use crate::repo::GitRepo;
use crate::store::ProjectIdentity;
use crate::watcher::redact;

/// Where a project's codebases are cloned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloneSettings {
    /// A directory of this project alone, created when the first codebase is cloned.
    pub dir: PathBuf,
    /// Deadline for one clone.
    pub timeout: Duration,
}

/// How a codebase stands on this machine. Problems are redacted: no credential of a URL.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CodebaseState {
    /// Not looked at yet: it may be being cloned.
    #[default]
    Pending,
    /// Its code can be read at `commit`, the head of `branch` as last fetched.
    Ready {
        branch: String,
        commit: String,
        /// Why the last fetch failed, which makes `commit` older than it should be.
        problem: Option<String>,
    },
    /// Its code cannot be read.
    Unavailable { problem: String },
}

impl CodebaseState {
    pub fn problem(&self) -> Option<&str> {
        match self {
            Self::Pending => None,
            Self::Ready { problem, .. } => problem.as_deref(),
            Self::Unavailable { problem } => Some(problem),
        }
    }
}

/// What went wrong, for a person: of a failed git command only what git said, not its command line.
fn problem(error: &Error) -> String {
    match error {
        Error::GitFailed { stderr, .. } if !stderr.trim().is_empty() => redact(stderr.trim()),
        other => redact(&other.to_string()),
    }
}

/// Opens, clones and fetches the repositories of one project's codebases.
#[derive(Clone)]
pub struct CodebaseCheckouts {
    /// The project's own checkout, which serves the codebases of the same repository. Whoever
    /// watches the project fetches it, so it is never fetched here.
    project: GitRepo,
    /// `None` on a server that makes no clones.
    clones: Option<CloneSettings>,
    cancel: CancelFlag,
}

impl CodebaseCheckouts {
    pub fn new(project: GitRepo, clones: Option<CloneSettings>) -> Self {
        Self { project, clones, cancel: CancelFlag::new() }
    }

    /// The same checkouts with a new cancel switch, so stopping the work of one leaves the other's.
    pub fn restarted(&self) -> Self {
        Self { cancel: CancelFlag::new(), ..self.clone() }
    }

    /// Stops the git command in progress and every later one.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// How `codebases`, all in the repository at `url`, stand, in their order. Clones the
    /// repository when it is not here yet; otherwise fetches it first when `fetch` says so. Blocks on
    /// git and the network.
    pub fn look(&self, url: &str, codebases: &[Codebase], fetch: bool) -> Vec<CodebaseState> {
        let (repo, stale) = match self.open(url, fetch) {
            Ok((repo, fetched)) => (repo, fetched.err().map(|e| format!("fetch failed: {}", problem(&e)))),
            Err(e) => {
                let unavailable = CodebaseState::Unavailable { problem: problem(&e) };
                return vec![unavailable; codebases.len()];
            }
        };
        let read = |codebase: &Codebase| {
            let (branch, commit) = repo.origin_branch(codebase.default_branch.as_deref())?;
            if let Some(folder) = &codebase.folder
                && !repo.has_folder(&commit, folder)?
            {
                return Err(Error::CodebaseFolder { folder: folder.clone(), branch });
            }
            Ok(CodebaseState::Ready { branch, commit, problem: stale.clone() })
        };
        codebases
            .iter()
            .map(|codebase| {
                read(codebase).unwrap_or_else(|e| CodebaseState::Unavailable {
                    // A branch that is missing after a failed fetch may only be new.
                    problem: stale.iter().cloned().chain([problem(&e)]).collect::<Vec<_>>().join("; "),
                })
            })
            .collect()
    }

    /// The checkout of `url`, and how the fetch went if there was one.
    fn open(&self, url: &str, fetch: bool) -> Result<(GitRepo, Result<(), Error>), Error> {
        if self.is_project(url)? {
            let own = self.project.open_sibling_under(self.project.toplevel(), self.cancel.clone())?;
            return Ok((own, Ok(())));
        }
        let CloneSettings { dir, timeout } = self.clones.as_ref().ok_or(Error::NoCloneDir)?;
        // Named after the URL, so a codebase that moves to another repository never reads the old one.
        let name: String = Sha256::digest(url).iter().take(16).map(|b| format!("{b:02x}")).collect();
        let path = dir.join(&name);
        let io = |path: &PathBuf, source| Error::Io { path: path.display().to_string(), source };
        let missing = !path.try_exists().map_err(|e| io(&path, e))?;
        if missing {
            // shortcut: a clone whose codebase left the manifest stays on disk, until the control
            // panel can delete it.
            let partial = format!("{name}.partial");
            let unfinished = dir.join(&partial);
            match fs::remove_dir_all(&unfinished) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(io(&unfinished, e)),
                _ => {}
            }
            fs::create_dir_all(dir).map_err(|e| io(dir, e))?;
            clone_codebase(dir, &partial, url, *timeout, &self.cancel)?;
            fs::rename(&unfinished, &path).map_err(|e| io(&path, e))?;
        }
        let repo = self.project.open_sibling_under(&path, self.cancel.clone())?;
        let fetched = if fetch && !missing { repo.fetch(true) } else { Ok(()) };
        Ok((repo, fetched))
    }

    /// Whether `url` names the repository the project itself is a checkout of.
    fn is_project(&self, url: &str) -> Result<bool, Error> {
        let origin = self.project.origin_url()?;
        Ok(origin.is_some_and(|origin| {
            matches!(
                (ProjectIdentity::from_remote_url(&origin), ProjectIdentity::from_remote_url(url)),
                (Ok(own), Ok(asked)) if own == asked
            )
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use super::*;
    use crate::config::{AppConfig, RepoConfig};

    /// Never reached: the clone of it is put in place beforehand, or the test wants it to fail.
    const URL: &str = "https://127.0.0.1:9/acme/api.git";

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).trim_end().to_owned()
    }

    /// Commits `file` and returns the commit.
    fn commit(repo: &Path, file: &str) -> String {
        let path = repo.join(file);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, file).expect("write");
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-q", "-m", file]);
        git(repo, &["rev-parse", "HEAD"])
    }

    struct Rig {
        dir: tempfile::TempDir,
        checkouts: CodebaseCheckouts,
    }

    impl Rig {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            for name in ["project", "api"] {
                fs::create_dir(dir.path().join(name)).expect("mkdir");
                git(&dir.path().join(name), &["init", "-q", "-b", "trunk"]);
            }
            let project = GitRepo::new(&dir.path().join("project"), &AppConfig::default(), &RepoConfig::default())
                .expect("project");
            let clones = CloneSettings { dir: dir.path().join("clones"), timeout: Duration::from_secs(20) };
            Self { checkouts: CodebaseCheckouts::new(project, Some(clones)), dir }
        }

        fn api(&self) -> PathBuf {
            self.dir.path().join("api")
        }

        /// Puts a clone of `api` where the clone of `URL` belongs. git may not clone a local path here.
        fn place_clone(&self) -> PathBuf {
            let clones = self.dir.path().join("clones");
            fs::create_dir_all(&clones).expect("mkdir");
            let name: String = Sha256::digest(URL).iter().take(16).map(|b| format!("{b:02x}")).collect();
            git(&clones, &["clone", "-q", "--no-checkout", self.api().to_str().expect("utf8"), &name]);
            clones.join(name)
        }
    }

    fn codebase(branch: Option<&str>, folder: Option<&str>) -> Codebase {
        Codebase {
            name: "api".to_owned(),
            repo: URL.to_owned(),
            default_branch: branch.map(str::to_owned),
            folder: folder.map(str::to_owned),
            description: String::new(),
        }
    }

    fn ready(branch: &str, commit: &str) -> CodebaseState {
        CodebaseState::Ready { branch: branch.to_owned(), commit: commit.to_owned(), problem: None }
    }

    #[test]
    fn test_look_reads_each_codebase_at_its_own_branch_and_folder() {
        let rig = Rig::new();
        let trunk = commit(&rig.api(), "apps/web/main.ts");
        git(&rig.api(), &["branch", "next"]);
        rig.place_clone();
        let asked = [
            codebase(None, Some("apps/web")),
            codebase(Some("next"), None),
            codebase(Some("gone"), None),
            codebase(None, Some("apps/ios")),
            codebase(None, Some("apps/web/main.ts")),
        ];
        let states = rig.checkouts.look(URL, &asked, false);
        assert_eq!(states[0], ready("trunk", &trunk));
        assert_eq!(states[1], ready("next", &trunk));
        for (state, reason) in states[2..].iter().zip(["branch gone", "folder apps/ios", "folder apps/web/main.ts"]) {
            assert!(
                matches!(state, CodebaseState::Unavailable { problem } if problem.contains(reason)),
                "{reason}: {state:?}"
            );
        }
    }

    #[test]
    fn test_look_fetches_only_when_asked_and_keeps_the_last_commit_when_that_fails() {
        let rig = Rig::new();
        let first = commit(&rig.api(), "a");
        rig.place_clone();
        let second = commit(&rig.api(), "b");
        let asked = [codebase(None, None)];
        assert_eq!(rig.checkouts.look(URL, &asked, false), [ready("trunk", &first)]);
        assert_eq!(rig.checkouts.look(URL, &asked, true), [ready("trunk", &second)]);

        fs::remove_dir_all(rig.api()).expect("remove");
        let states = rig.checkouts.look(URL, &asked, true);
        assert!(
            matches!(&states[0], CodebaseState::Ready { commit, problem: Some(problem), .. }
                if *commit == second && problem.starts_with("fetch failed")),
            "{states:?}"
        );
    }

    #[test]
    fn test_look_says_why_a_repository_cannot_be_cloned_and_leaves_no_clone() {
        let rig = Rig::new();
        let states = rig.checkouts.look(URL, &[codebase(None, None), codebase(Some("next"), None)], true);
        assert_eq!(states.len(), 2);
        for state in &states {
            assert!(
                matches!(state, CodebaseState::Unavailable { problem }
                    if problem.contains("127.0.0.1:9") && !problem.contains("--no-checkout")),
                "{state:?}"
            );
        }
        let left = fs::read_dir(rig.dir.path().join("clones")).expect("clones").count();
        assert_eq!(left, 0);

        let without = CodebaseCheckouts { clones: None, ..rig.checkouts };
        let states = without.look(URL, &[codebase(None, None)], true);
        assert!(
            matches!(&states[0], CodebaseState::Unavailable { problem } if problem.contains("--data-dir")),
            "{states:?}"
        );
    }

    #[test]
    fn test_look_reads_the_projects_own_checkout_without_cloning_or_fetching() {
        let rig = Rig::new();
        let project = rig.dir.path().join("project");
        let head = commit(&project, "a");
        git(&project, &["remote", "add", "origin", "git@127.0.0.1:acme/api"]);
        git(&project, &["update-ref", "refs/remotes/origin/main", &head]);
        assert_eq!(rig.checkouts.look(URL, &[codebase(None, None)], true), [ready("main", &head)]);
        assert!(!rig.dir.path().join("clones").exists());
    }

    #[test]
    fn test_cancel_stops_these_checkouts_but_not_restarted_ones_or_the_project() {
        let rig = Rig::new();
        let head = commit(&rig.api(), "a");
        rig.place_clone();
        let restarted = rig.checkouts.restarted();
        rig.checkouts.cancel();
        let asked = [codebase(None, None)];
        assert!(matches!(rig.checkouts.look(URL, &asked, false)[0], CodebaseState::Unavailable { .. }));
        assert_eq!(restarted.look(URL, &asked, false), [ready("trunk", &head)]);
        rig.checkouts.project.check_cancelled().expect("the project goes on");
    }
}
