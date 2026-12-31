//! The code of a project that lists several codebases: a checkout per repository, cloned once,
//! fetched after that, and read at the commit `origin` was last seen at.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cel_core::{CodeScope, Codebase};
use cel_extract::CancelFlag;
use sha2::{Digest as _, Sha256};

use crate::branches::LinkedBranch;
use crate::checkout::clone_codebase;
use crate::config::StoreConfig;
use crate::error::Error;
use crate::repo::GitRepo;
use crate::store::{Describes, Freshness, ProjectIdentity, code_relation};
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
        /// How `commit` stands to the one the model was last saved from; `None` when no save was
        /// recorded for this repository.
        diagram: Option<Freshness>,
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
pub(crate) fn problem(error: &Error) -> String {
    match error {
        Error::GitFailed { stderr, .. } if !stderr.trim().is_empty() => redact(stderr.trim()),
        other => redact(&other.to_string()),
    }
}

/// The directory a repository is cloned to, named after its URL, so a codebase that moves to another
/// repository never reads the old one.
fn clone_name(url: &str) -> String {
    Sha256::digest(url).iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// Whether `url` names the repository whose `origin` is `origin`.
fn is_origin(origin: Option<&str>, url: &str) -> bool {
    origin.is_some_and(|origin| {
        matches!(
            (ProjectIdentity::from_remote_url(origin), ProjectIdentity::from_remote_url(url)),
            (Ok(own), Ok(asked)) if own == asked
        )
    })
}

/// The code of a project that `repo` itself holds: those of the `listed` codebases that are in this
/// repository, or all of it for a project that lists none.
pub fn scopes_in(repo: &GitRepo, listed: &[Codebase]) -> Result<Vec<CodeScope>, Error> {
    if listed.is_empty() {
        return Ok(vec![CodeScope::whole_project()]);
    }
    let origin = repo.origin_url()?;
    let here = listed.iter().filter(|codebase| is_origin(origin.as_deref(), &codebase.repo));
    Ok(here.filter_map(|codebase| CodeScope::of(listed, &codebase.name)).collect())
}

const HEAD: &str = "HEAD";

/// The code of one codebase, or of a project that lists none.
#[derive(Clone)]
pub struct Code {
    pub repo: GitRepo,
    /// Which references of the model point into `repo`.
    pub scope: CodeScope,
    default_branch: Option<String>,
    /// `repo` is a clone the server made, where nothing is checked out and only the branches of
    /// `origin` move.
    cloned: bool,
}

impl Code {
    /// The revisions a comparison means: the default branch and `HEAD` for those left out. In a clone
    /// the server made, a name means the branch of `origin`, and `HEAD` its default branch.
    pub fn revisions(&self, base: Option<&str>, head: Option<&str>) -> Result<(String, String), Error> {
        let head = head.unwrap_or(HEAD);
        match (base, &self.default_branch) {
            (Some(base), Some(branch)) if self.cloned => {
                Ok((self.of_origin(base, branch)?, self.of_origin(head, branch)?))
            }
            (None, Some(branch)) if self.cloned => Ok((self.of_origin(branch, branch)?, self.of_origin(head, branch)?)),
            (Some(base), _) => Ok((base.to_owned(), head.to_owned())),
            (None, branch) => Ok((self.repo.default_branch(branch.as_deref(), None)?, head.to_owned())),
        }
    }

    /// The branch `name` of this codebase, to link to a layer. Fails with `BranchNotFound` when
    /// neither `origin` nor, in the project's own checkout, the repository has it.
    pub fn branch(&self, name: &str) -> Result<LinkedBranch, Error> {
        let commit = self.branch_head(name)?.ok_or_else(|| Error::BranchNotFound(name.to_owned()))?;
        let codebase = self.scope.codebase().unwrap_or_default().to_owned();
        self.branch_now(&LinkedBranch { codebase, branch: name.to_owned(), commit, merged: false })
    }

    /// `known` as it is now. A branch that is gone is judged by its last known commit, and stays as
    /// it was known when that commit is not here either.
    pub fn branch_now(&self, known: &LinkedBranch) -> Result<LinkedBranch, Error> {
        let commit = self.branch_head(&known.branch)?.unwrap_or_else(|| known.commit.clone());
        if (known.merged && commit == known.commit) || !self.repo.commit_exists(&commit)? {
            return Ok(known.clone());
        }
        let (_, main) = self.repo.origin_branch(self.default_branch.as_deref())?;
        let merged = self.repo.has_all_of(&main, &commit)?;
        Ok(LinkedBranch { commit, merged, ..known.clone() })
    }

    fn branch_head(&self, name: &str) -> Result<Option<String>, Error> {
        match self.repo.origin_branch(Some(name)) {
            Ok((_, commit)) => Ok(Some(commit)),
            Err(Error::BranchNotFound(_)) if self.cloned => Ok(None),
            Err(Error::BranchNotFound(_)) => self.repo.local_branch_commit(name),
            Err(other) => Err(other),
        }
    }

    /// The names of the branches `branch` finds.
    pub fn branch_names(&self) -> Result<BTreeSet<String>, Error> {
        let listed = self.repo.branches(true)?.branches.into_iter().map(|branch| branch.name);
        Ok(listed
            .filter_map(|name| match name.strip_prefix("origin/") {
                Some(name) => Some(name.to_owned()),
                None => (!self.cloned).then_some(name),
            })
            .collect())
    }

    fn of_origin(&self, rev: &str, default_branch: &str) -> Result<String, Error> {
        // `HEAD~2` counts back from the default branch; `HEADER` is a branch of its own.
        let rev = match rev.strip_prefix(HEAD) {
            Some(rest) if rest.is_empty() || rest.starts_with(['~', '^']) => format!("{default_branch}{rest}"),
            _ => rev.to_owned(),
        };
        let fetched = self.repo.branch_commit(&format!("remotes/origin/{rev}"))?;
        Ok(if fetched.is_some() { format!("origin/{rev}") } else { rev })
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
    /// By codebase, the last commits compared and what came of it. The search for a rebased copy reads
    /// many commits, and nothing changes between most looks.
    compared: Arc<Mutex<BTreeMap<String, Compared>>>,
}

struct Compared {
    described: String,
    head: String,
    found: Freshness,
}

impl CodebaseCheckouts {
    pub fn new(project: GitRepo, clones: Option<CloneSettings>) -> Self {
        Self { project, clones, cancel: CancelFlag::new(), compared: Arc::default() }
    }

    /// The same checkouts with a new cancel switch, so stopping the work of one leaves the other's.
    pub fn restarted(&self) -> Self {
        Self { cancel: CancelFlag::new(), ..self.clone() }
    }

    /// Stops the git command in progress and every later one.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// How `codebases`, all in the repository at `url`, stand, in their order, to their branches and to
    /// `describes`, the commits the model describes. Clones the
    /// repository when it is not here yet; otherwise fetches it first when `fetch` says so. Blocks on
    /// git and the network.
    pub fn look(&self, url: &str, codebases: &[Codebase], describes: &[Describes], fetch: bool) -> Vec<CodebaseState> {
        let (repo, stale) = match self.open(url, fetch) {
            Ok((repo, fetched)) => (repo, fetched.err().map(|e| format!("fetch failed: {}", problem(&e)))),
            Err(e) => {
                let unavailable = CodebaseState::Unavailable { problem: problem(&e) };
                return vec![unavailable; codebases.len()];
            }
        };
        let identity = ProjectIdentity::from_remote_url(url).ok();
        let described = describes.iter().find(|describes| Some(&describes.project) == identity.as_ref());
        let read = |codebase: &Codebase| {
            let (branch, commit) = repo.origin_branch(codebase.default_branch.as_deref())?;
            if let Some(folder) = &codebase.folder
                && !repo.has_folder(&commit, folder)?
            {
                return Err(Error::CodebaseFolder { folder: folder.clone(), branch });
            }
            let diagram =
                described.map(|describes| self.compare(&repo, codebase, describes.commit(), &commit)).transpose()?;
            Ok(CodebaseState::Ready { branch, commit, diagram, problem: stale.clone() })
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

    /// How `head` stands to the commit `described`, counting only what changed the codebase's folder.
    fn compare(&self, repo: &GitRepo, codebase: &Codebase, described: &str, head: &str) -> Result<Freshness, Error> {
        let known = |compared: &&Compared| compared.described == described && compared.head == head;
        let compared = || self.compared.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(compared) = compared().get(&codebase.name).filter(known) {
            return Ok(compared.found.clone());
        }
        let found = match (code_relation(repo, described, head, &StoreConfig::default())?, &codebase.folder) {
            (Freshness::Behind { .. }, Some(folder)) => match repo.count_commits(described, head, Some(folder))? {
                0 => Freshness::Current,
                commits => Freshness::Behind { commits },
            },
            (found, _) => found,
        };
        let entry = Compared { described: described.to_owned(), head: head.to_owned(), found: found.clone() };
        compared().insert(codebase.name.clone(), entry);
        Ok(found)
    }

    /// The code of the codebase `name`, or without a name of the only one, among `listed`, the
    /// codebases of the project; for a project that lists none, its own checkout. Never clones or
    /// fetches: fails with `CodebaseNotCloned` until `look` has cloned it, with `UnknownCodebase`, and
    /// with `CodebaseRequired` when several are listed and none is named.
    pub fn code_of(&self, listed: &[Codebase], name: Option<&str>) -> Result<Code, Error> {
        let codebase = match (name, listed) {
            (None, []) => return Ok(self.own(CodeScope::whole_project(), None)),
            (None, [only]) => only,
            (None, _) => return Err(Error::CodebaseRequired(listed.iter().map(|c| c.name.clone()).collect())),
            (Some(name), _) => {
                listed.iter().find(|c| c.name == name).ok_or_else(|| Error::UnknownCodebase(name.to_owned()))?
            }
        };
        let scope =
            CodeScope::of(listed, &codebase.name).ok_or_else(|| Error::UnknownCodebase(codebase.name.clone()))?;
        if self.is_project(&codebase.repo)? {
            return Ok(self.own(scope, codebase.default_branch.clone()));
        }
        let path = self.clones.as_ref().ok_or(Error::NoCloneDir)?.dir.join(clone_name(&codebase.repo));
        if !path.is_dir() {
            return Err(Error::CodebaseNotCloned(codebase.name.clone()));
        }
        let repo = self.project.open_sibling_under(&path, self.cancel.clone())?;
        let (branch, _) = repo.origin_branch(codebase.default_branch.as_deref())?;
        Ok(Code { repo, scope, default_branch: Some(branch), cloned: true })
    }

    fn own(&self, scope: CodeScope, default_branch: Option<String>) -> Code {
        Code { repo: self.project.clone(), scope, default_branch, cloned: false }
    }

    /// The checkout of `url`, and how the fetch went if there was one.
    fn open(&self, url: &str, fetch: bool) -> Result<(GitRepo, Result<(), Error>), Error> {
        if self.is_project(url)? {
            let own = self.project.open_sibling_under(self.project.toplevel(), self.cancel.clone())?;
            return Ok((own, Ok(())));
        }
        let CloneSettings { dir, timeout } = self.clones.as_ref().ok_or(Error::NoCloneDir)?;
        let name = clone_name(url);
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
            clone_codebase(dir, &partial, url, self.project.ssh_keys(), *timeout, &self.cancel)?;
            fs::rename(&unfinished, &path).map_err(|e| io(&path, e))?;
        }
        let repo = self.project.open_sibling_under(&path, self.cancel.clone())?;
        let fetched = if fetch && !missing { repo.fetch(true) } else { Ok(()) };
        Ok((repo, fetched))
    }

    fn is_project(&self, url: &str) -> Result<bool, Error> {
        Ok(is_origin(self.project.origin_url()?.as_deref(), url))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use cel_core::{CodeRef, Id, Kind, Node};

    use super::*;
    use crate::config::{AppConfig, RepoConfig};
    use crate::impact::CodeChange;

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
            let name = clone_name(URL);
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
        CodebaseState::Ready { branch: branch.to_owned(), commit: commit.to_owned(), diagram: None, problem: None }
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
        let states = rig.checkouts.look(URL, &asked, &[], false);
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
    fn test_look_says_how_far_the_code_is_ahead_of_the_diagram() {
        let rig = Rig::new();
        let described = commit(&rig.api(), "apps/web/a.ts");
        commit(&rig.api(), "apps/ios/a.swift");
        commit(&rig.api(), "apps/web/b.ts");
        commit(&rig.api(), "apps/web/c.ts");
        rig.place_clone();
        let named = |name: &str, folder: Option<&str>| Codebase { name: name.to_owned(), ..codebase(None, folder) };
        let asked = [named("all", None), named("web", Some("apps/web")), named("ios", Some("apps/ios"))];
        let found = |describes: &[Describes]| -> Vec<Option<Freshness>> {
            let states = rig.checkouts.look(URL, &asked, describes, false);
            let diagram = |state| match state {
                CodebaseState::Ready { diagram, .. } => diagram,
                other => panic!("{other:?}"),
            };
            states.into_iter().map(diagram).collect()
        };
        let at = |url: &str, commit: &str| {
            Describes::new(ProjectIdentity::from_remote_url(url).expect("identity"), commit).expect("describes")
        };
        let behind = |commits| Some(Freshness::Behind { commits });
        assert_eq!(found(&[at("https://h/o/web", &described)]), [None, None, None], "of another repository");
        assert_eq!(found(&[at(URL, &described)]), [behind(3), behind(2), behind(1)]);
        let ios = git(&rig.api(), &["rev-parse", "HEAD~2"]);
        assert_eq!(found(&[at(URL, &ios)]), [behind(2), behind(2), Some(Freshness::Current)], "saved since");
        assert_eq!(found(&[at(URL, &"a".repeat(40))])[0], Some(Freshness::CommitMissing));
    }

    #[test]
    fn test_look_fetches_only_when_asked_and_keeps_the_last_commit_when_that_fails() {
        let rig = Rig::new();
        let first = commit(&rig.api(), "a");
        rig.place_clone();
        let second = commit(&rig.api(), "b");
        let asked = [codebase(None, None)];
        assert_eq!(rig.checkouts.look(URL, &asked, &[], false), [ready("trunk", &first)]);
        assert_eq!(rig.checkouts.look(URL, &asked, &[], true), [ready("trunk", &second)]);

        fs::remove_dir_all(rig.api()).expect("remove");
        let states = rig.checkouts.look(URL, &asked, &[], true);
        assert!(
            matches!(&states[0], CodebaseState::Ready { commit, problem: Some(problem), .. }
                if *commit == second && problem.starts_with("fetch failed")),
            "{states:?}"
        );
    }

    #[test]
    fn test_look_says_why_a_repository_cannot_be_cloned_and_leaves_no_clone() {
        let rig = Rig::new();
        let states = rig.checkouts.look(URL, &[codebase(None, None), codebase(Some("next"), None)], &[], true);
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
        let states = without.look(URL, &[codebase(None, None)], &[], true);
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
        assert_eq!(rig.checkouts.look(URL, &[codebase(None, None)], &[], true), [ready("main", &head)]);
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
        assert!(matches!(rig.checkouts.look(URL, &asked, &[], false)[0], CodebaseState::Unavailable { .. }));
        assert_eq!(restarted.look(URL, &asked, &[], false), [ready("trunk", &head)]);
        rig.checkouts.project.check_cancelled().expect("the project goes on");
    }

    #[test]
    fn test_code_of_compares_the_branches_origin_has() {
        let rig = Rig::new();
        let old = commit(&rig.api(), "a");
        let trunk = commit(&rig.api(), "b");
        let listed = [codebase(None, None)];
        assert!(matches!(rig.checkouts.code_of(&listed, None), Err(Error::CodebaseNotCloned(name)) if name == "api"));
        rig.place_clone();
        git(&rig.api(), &["checkout", "-q", "-b", "feat"]);
        let feat = commit(&rig.api(), "c");
        rig.checkouts.look(URL, &listed, &[], true);

        let code = rig.checkouts.code_of(&listed, None).expect("code");
        for (base, head, want) in [
            (None, None, [&trunk, &trunk]),
            (None, Some("feat"), [&trunk, &feat]),
            (Some("HEAD~1"), Some("HEAD"), [&old, &trunk]),
            (Some(old.as_str()), Some("feat"), [&old, &feat]),
        ] {
            let (from, to) = code.revisions(base, head).expect("revisions");
            let commits = [from, to].map(|rev| code.repo.resolve_commit(&rev).expect("commit"));
            assert_eq!(commits.each_ref(), want, "{base:?} {head:?}");
        }
    }

    #[test]
    fn test_code_of_needs_a_listed_name_when_there_are_several() {
        let rig = Rig::new();
        let web = Codebase { name: "web".to_owned(), ..codebase(None, None) };
        let listed = [codebase(None, None), web];
        assert!(
            matches!(rig.checkouts.code_of(&listed, None), Err(Error::CodebaseRequired(names)) if names.len() == 2)
        );
        assert!(matches!(rig.checkouts.code_of(&listed, Some("ios")), Err(Error::UnknownCodebase(_))));
        let own = rig.checkouts.code_of(&[], None).expect("own");
        assert_eq!((own.repo.toplevel(), own.scope), (rig.checkouts.project.toplevel(), CodeScope::whole_project()));
    }

    #[test]
    fn test_a_change_touches_only_the_nodes_of_its_codebase() {
        let rig = Rig::new();
        commit(&rig.api(), "README");
        git(&rig.api(), &["checkout", "-q", "-b", "feat"]);
        commit(&rig.api(), "server/main.ts");
        commit(&rig.api(), "ios/main.ts");
        rig.place_clone();
        let api = codebase(Some("trunk"), Some("server"));
        let web = Codebase { name: "web".to_owned(), repo: "https://h/web".to_owned(), ..codebase(None, None) };
        let listed = [api, web];
        let node = |id: &str, codebase: &str| {
            let id = Id::new(id).expect("id");
            let node = Node {
                id: id.clone(),
                kind: Kind::new("component").expect("kind"),
                name: codebase.to_owned(),
                parent_id: None,
                tags: Vec::new(),
                contract: String::new(),
                code_refs: vec![CodeRef {
                    codebase: Some(codebase.to_owned()),
                    path: "main.ts".to_owned(),
                    symbol: String::new(),
                }],
                notes: String::new(),
                props: BTreeMap::new(),
            };
            (id, node)
        };
        let nodes = BTreeMap::from([node("n-api", "api"), node("n-web", "web")]);

        let code = rig.checkouts.code_of(&listed, Some("api")).expect("code");
        let (base, head) = code.revisions(None, Some("feat")).expect("revisions");
        let (change, _) = CodeChange::read(&code.repo, &base, &head, None, &code.scope).expect("change");
        let report = change.report(&nodes, &nodes);
        assert_eq!(report.codebase.as_deref(), Some("api"));
        let touched: Vec<_> = report.nodes.iter().map(|n| (n.node.as_str(), n.files[0].path.as_str())).collect();
        assert_eq!(touched, [("node:n-api", "server/main.ts")]);
        assert!(report.unmapped.is_empty(), "{:?}", report.unmapped);
    }

    #[test]
    fn test_a_branch_is_merged_once_nothing_on_it_is_left_to_merge() {
        let rig = Rig::new();
        let api = rig.api();
        commit(&api, "main.rs");
        for name in ["merge", "squash", "conflict", "open"] {
            git(&api, &["checkout", "-q", "-b", name, "trunk"]);
            commit(&api, &format!("{name}.rs"));
        }
        fs::write(api.join("main.rs"), "theirs").expect("write");
        git(&api, &["commit", "-qam", "on open"]);
        git(&api, &["checkout", "-q", "trunk"]);
        let clone = rig.place_clone();
        let listed = [codebase(None, None)];
        let code = || rig.checkouts.code_of(&listed, Some("api")).expect("code");
        assert!(code().branch_names().expect("names").contains("squash"));
        assert!(matches!(code().branch("gone"), Err(Error::BranchNotFound(_))));
        let names = ["merge", "squash", "conflict", "open"];
        let known = names.map(|name| code().branch(name).expect("branch"));
        assert!(known.iter().all(|branch| !branch.merged && branch.codebase == "api"), "{known:?}");

        git(&api, &["merge", "-q", "--no-ff", "-m", "merge", "merge"]);
        git(&api, &["merge", "-q", "--squash", "squash"]);
        git(&api, &["commit", "-qm", "squashed"]);
        fs::write(api.join("conflict.rs"), "ours").expect("write");
        git(&api, &["add", "-A"]);
        git(&api, &["commit", "-qm", "another conflict.rs"]);
        git(&api, &["branch", "-D", "merge", "squash"]);
        git(&clone, &["fetch", "-q", "--prune"]);
        let now = known.each_ref().map(|branch| code().branch_now(branch).expect("look"));
        assert_eq!(now.each_ref().map(|branch| branch.merged), [true, true, false, false], "{now:?}");
        // Its last commit is not here to judge it by: it stays as it was known.
        let lost = LinkedBranch { commit: "1".repeat(40), branch: "lost".to_owned(), ..known[0].clone() };
        assert_eq!(code().branch_now(&lost).expect("look"), lost);
    }
}
