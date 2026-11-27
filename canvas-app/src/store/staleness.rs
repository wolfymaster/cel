//! How a stored model relates to the code it describes: current, behind, or describing a commit
//! that history was rewritten away from.

use super::types::Describes;
use crate::config::StoreConfig;
use crate::error::Error;
use crate::repo::GitRepo;

/// A stored model's `Canvas-Describes` commit judged against the project branch's head.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Freshness {
    /// The model describes the head.
    Current,
    /// The model describes an ancestor of the head: the code moved on by this many commits.
    Behind { commits: usize },
    /// The described commit is not in the head's history, but a commit there makes the same
    /// change (the same stable patch id): the branch was rebased, and `equivalent` is the
    /// rewritten commit.
    Rebased { equivalent: String },
    /// None of the above: the described commit is gone, unrelated, newer than the head, or its
    /// rewritten copy is further back than `StoreConfig::max_rebase_scan` commits.
    Unknown,
}

/// Judges `describes` against `head` (a full commit id). Compares patch ids of at most
/// `config.max_rebase_scan` commits, the newest of the range from the merge base to `head`.
pub fn freshness(
    project: &GitRepo,
    describes: &Describes,
    head: &str,
    config: &StoreConfig,
) -> Result<Freshness, Error> {
    let described = describes.commit();
    if described == head {
        return Ok(Freshness::Current);
    }
    if !project.commit_exists(described)? {
        return Ok(Freshness::Unknown);
    }
    if project.is_ancestor(described, head)? {
        return Ok(Freshness::Behind { commits: project.count_commits(described, head)? });
    }
    let Some(base) = project.merge_base(described, head)? else {
        return Ok(Freshness::Unknown);
    };
    let Some((wanted, _)) = project.patch_ids(described, 1)?.into_iter().next() else {
        return Ok(Freshness::Unknown);
    };
    let range = format!("{base}..{head}");
    let candidates = project.patch_ids(&range, config.max_rebase_scan)?;
    Ok(candidates
        .into_iter()
        .find(|(id, _)| *id == wanted)
        .map_or(Freshness::Unknown, |(_, equivalent)| Freshness::Rebased { equivalent }))
}

#[cfg(test)]
mod tests {
    use canvas_extract::{GitConfig, run_git};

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
            Describes::new(
                ProjectIdentity::from_remote_url("example.com/o/r").unwrap_or_else(|_| "p".parse().unwrap()),
                commit,
            )
            .expect("describes")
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
        assert_eq!(at(&"f".repeat(40), &head), Freshness::Unknown, "a commit that does not exist");
        assert_eq!(at(&head, &first), Freshness::Unknown, "a model newer than the head");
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
        assert_eq!(found, Freshness::Unknown, "the rewritten copy is beyond the scan cap");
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
        assert_eq!(found, Freshness::Unknown);
    }
}
