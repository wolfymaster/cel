//! How a stored model relates to the code it describes: current, behind, or describing a commit
//! that history was rewritten away from.

use serde::Serialize;

use super::describes::described_in;
use super::types::{Describes, ProjectIdentity, StoredModel};
use crate::config::StoreConfig;
use crate::error::Error;
use crate::repo::GitRepo;

/// A stored model's `Cel-Describes` commit judged against the project branch's head.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum Freshness {
    /// The model describes the head.
    Current,
    /// The model describes an ancestor of the head: the code moved on by this many commits.
    Behind { commits: usize },
    /// The described commit is not in the head's history, but a commit there makes the same
    /// change (the same stable patch id): the branch was rebased, and `equivalent` is the
    /// rewritten commit.
    Rebased { equivalent: String },
    /// The model describes another project than this repository's.
    ForeignProject,
    /// The described commit is not in this repository at all.
    CommitMissing,
    /// The described commit exists but is not in the head's history, and no commit there makes
    /// the same change (or its rewritten copy is further back than `StoreConfig::max_rebase_scan`
    /// commits, or too much history to compare).
    NotInHistory,
    /// The repository is a shallow clone: its history stops short, so a commit it lacks may only
    /// be out of reach.
    Shallow,
}

/// `freshness` of `model` for the repository `project`; `None` when the model says nothing about its
/// code, or there is no `head`.
pub(crate) fn model_freshness(
    project: &GitRepo,
    model: Option<&StoredModel>,
    head: Option<&str>,
    config: &StoreConfig,
) -> Result<Option<Freshness>, Error> {
    let (Some(model), Some(head)) = (model, head) else { return Ok(None) };
    let Some(meta) = &model.meta else { return Ok(None) };
    let identity = ProjectIdentity::of_project(project.origin_url()?.as_deref(), project.toplevel())?;
    match described_in(&model.files, &meta.describes, &identity)? {
        Some(describes) => Ok(Some(freshness(project, describes, head, config)?)),
        None => Ok(None),
    }
}

/// Judges `describes` against `head` (a full commit id). Compares patch ids of at most
/// `config.max_rebase_scan` commits, the newest of the range from the merge base to `head`.
pub fn freshness(
    project: &GitRepo,
    describes: &Describes,
    head: &str,
    config: &StoreConfig,
) -> Result<Freshness, Error> {
    if describes.commit() != head
        && ProjectIdentity::of_project(project.origin_url()?.as_deref(), project.toplevel())? != describes.project
    {
        return Ok(Freshness::ForeignProject);
    }
    code_relation(project, describes.commit(), head, config)
}

/// `freshness` of the commit `described`, known to be one of `project`.
pub fn code_relation(project: &GitRepo, described: &str, head: &str, config: &StoreConfig) -> Result<Freshness, Error> {
    if described == head {
        return Ok(Freshness::Current);
    }
    if project.is_shallow()? {
        return Ok(Freshness::Shallow);
    }
    if !project.commit_exists(described)? {
        return Ok(Freshness::CommitMissing);
    }
    if project.is_ancestor(described, head)? {
        return Ok(Freshness::Behind { commits: project.count_commits(described, head, None)? });
    }
    let Some(base) = project.merge_base(described, head)? else {
        return Ok(Freshness::NotInHistory);
    };
    let Some((wanted, _)) = project.patch_ids(described, 1)?.into_iter().next() else {
        return Ok(Freshness::NotInHistory);
    };
    let range = format!("{base}..{head}");
    let candidates = match project.patch_ids(&range, config.max_rebase_scan) {
        Ok(candidates) => candidates,
        // More history than one read may hold is a range nobody compared, not a failure.
        Err(Error::Extract(cel_extract::Error::GitOutputTooLarge { .. })) => Vec::new(),
        Err(other) => return Err(other),
    };
    Ok(candidates
        .into_iter()
        .find(|(id, _)| *id == wanted)
        .map_or(Freshness::NotInHistory, |(_, equivalent)| Freshness::Rebased { equivalent }))
}

#[cfg(test)]
mod tests {
    use cel_extract::{GitConfig, run_git};

    use super::*;
    use crate::store::testutil::scratch_repo;
    use crate::store::types::ProjectIdentity;

    struct Rig {
        dir: tempfile::TempDir,
        repo: GitRepo,
    }

    impl Rig {
        fn new() -> Self {
            let (dir, repo) = scratch_repo();
            Self { dir, repo }
        }

        fn git(&self, args: &[&str]) -> String {
            let mut full = vec!["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"];
            full.extend_from_slice(args);
            let out = run_git(self.dir.path(), &full, &GitConfig::default()).expect("git");
            String::from_utf8(out).expect("utf8").trim().to_owned()
        }

        /// Commits a new file `name` on the current branch and returns the commit.
        fn commit(&self, name: &str) -> String {
            std::fs::write(self.dir.path().join(name), name).expect("write");
            self.git(&["add", name]);
            self.git(&["commit", "-q", "-m", name]);
            self.git(&["rev-parse", "HEAD"])
        }

        fn describes(&self, commit: &str) -> Describes {
            let project = ProjectIdentity::of_project(None, self.repo.toplevel()).expect("identity");
            Describes::new(project, commit).expect("describes")
        }
    }

    #[test]
    fn test_freshness_current_behind_and_unknown() {
        let rig = Rig::new();
        let first = rig.commit("a");
        let config = StoreConfig::default();
        let at =
            |commit: &str, head: &str| freshness(&rig.repo, &rig.describes(commit), head, &config).expect("freshness");
        assert_eq!(at(&first, &first), Freshness::Current);
        rig.commit("b");
        let head = rig.commit("c");
        assert_eq!(at(&first, &head), Freshness::Behind { commits: 2 });
        assert_eq!(at(&"f".repeat(40), &head), Freshness::CommitMissing, "a commit that does not exist");
        assert_eq!(at(&head, &first), Freshness::NotInHistory, "a model newer than the head");
        let stranger = Describes::new("example.com/o/r".parse().unwrap(), &first).unwrap();
        let foreign = freshness(&rig.repo, &stranger, &head, &config).expect("freshness");
        assert_eq!(foreign, Freshness::ForeignProject);
    }

    #[test]
    fn test_freshness_recognises_a_rebased_commit_by_patch_id() {
        let rig = Rig::new();
        rig.commit("base");
        rig.git(&["switch", "-q", "-c", "feature"]);
        let before = rig.commit("feature-file");
        rig.git(&["switch", "-q", "main"]);
        rig.commit("main-moved");
        rig.git(&["switch", "-q", "feature"]);
        rig.git(&["rebase", "-q", "main"]);
        let head = rig.git(&["rev-parse", "HEAD"]);
        assert_ne!(before, head);

        let config = StoreConfig::default();
        let found = freshness(&rig.repo, &rig.describes(&before), &head, &config).expect("freshness");
        assert_eq!(found, Freshness::Rebased { equivalent: head.clone() });

        let narrow = StoreConfig { max_rebase_scan: 1, ..StoreConfig::default() };
        rig.commit("later");
        let moved = rig.git(&["rev-parse", "HEAD"]);
        let found = freshness(&rig.repo, &rig.describes(&before), &moved, &narrow).expect("freshness");
        assert_eq!(found, Freshness::NotInHistory, "the rewritten copy is beyond the scan cap");
        let found = freshness(&rig.repo, &rig.describes(&before), &moved, &config).expect("freshness");
        assert_eq!(found, Freshness::Rebased { equivalent: head });
    }

    #[test]
    fn test_freshness_of_a_dropped_commit_is_unknown() {
        let rig = Rig::new();
        rig.commit("base");
        rig.git(&["switch", "-q", "-c", "feature"]);
        let dropped = rig.commit("never-merged");
        rig.git(&["switch", "-q", "main"]);
        let head = rig.commit("other");
        let found = freshness(&rig.repo, &rig.describes(&dropped), &head, &StoreConfig::default()).expect("freshness");
        assert_eq!(found, Freshness::NotInHistory);
    }

    #[test]
    fn test_freshness_of_a_shallow_clone_is_not_judged() {
        let rig = Rig::new();
        let first = rig.commit("a");
        rig.commit("b");
        let head = rig.commit("c");
        let shallow = tempfile::tempdir().expect("temp dir");
        let url = format!("file://{}", rig.dir.path().display());
        let target = shallow.path().join("clone");
        rig.git(&["clone", "-q", "--depth", "1", &url, target.to_str().unwrap()]);
        let clone = GitRepo::new(&target, &crate::config::AppConfig::default(), &crate::config::RepoConfig::default())
            .expect("repo");
        let project = ProjectIdentity::of_project(clone.origin_url().unwrap().as_deref(), clone.toplevel()).unwrap();
        let describes = Describes::new(project, &first).expect("describes");
        let found = freshness(&clone, &describes, &head, &StoreConfig::default()).expect("freshness");
        assert_eq!(found, Freshness::Shallow, "the first commit is out of reach, not missing");
    }
}
