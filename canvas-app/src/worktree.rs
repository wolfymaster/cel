//! The worktrees of a repository, as `git worktree list --porcelain -z` reports them.

use std::path::PathBuf;
use std::str::FromStr;

use crate::error::Error;
use crate::repo::GitRepo;

const COMMAND: &str = "worktree list --porcelain -z";
const BRANCH_PREFIX: &str = "refs/heads/";

/// What a worktree has checked out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorktreeCheckout {
    /// A local branch, by its short name (`feat/x`).
    Branch(String),
    /// A commit without a branch.
    Detached,
    /// The repository is bare: there is no working tree.
    Bare,
}

/// One entry of `git worktree list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Worktree {
    /// Absolute path of the worktree's top level, as git prints it.
    pub path: PathBuf,
    pub checkout: WorktreeCheckout,
    /// git says the directory is gone, so nothing can be read there.
    pub prunable: bool,
}

impl Worktree {
    /// The branch checked out here, when the worktree is a readable checkout of one: not bare,
    /// detached or prunable.
    pub fn branch(&self) -> Option<&str> {
        match &self.checkout {
            WorktreeCheckout::Branch(name) if !self.prunable => Some(name),
            _ => None,
        }
    }
}

/// Parses one record of `git worktree list --porcelain -z`: its lines joined by NUL, the first
/// `worktree <path>`. Lines this parser does not know (`HEAD`, `locked`, ones a later git adds)
/// are ignored. Fails with `GitOutput` when the record does not start with a path, or names a
/// branch outside `refs/heads/`.
impl FromStr for Worktree {
    type Err = Error;

    fn from_str(record: &str) -> Result<Self, Error> {
        let bad = |reason: String| Error::GitOutput { command: COMMAND.to_owned(), reason };
        let mut lines = record.split('\0').filter(|line| !line.is_empty());
        let path = lines
            .next()
            .and_then(|line| line.strip_prefix("worktree "))
            .filter(|path| !path.is_empty())
            .ok_or_else(|| bad(format!("record {record:?} does not start with a worktree path")))?;
        let mut checkout = WorktreeCheckout::Detached;
        let mut prunable = false;
        for line in lines {
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            match key {
                "branch" => {
                    let name = value.strip_prefix(BRANCH_PREFIX).filter(|name| !name.is_empty());
                    let name = name.ok_or_else(|| bad(format!("branch {value:?} is not under {BRANCH_PREFIX}")))?;
                    checkout = WorktreeCheckout::Branch(name.to_owned());
                }
                "bare" => checkout = WorktreeCheckout::Bare,
                "prunable" => prunable = true,
                _ => {}
            }
        }
        Ok(Self { path: PathBuf::from(path), checkout, prunable })
    }
}

/// What `GitRepo::worktrees` found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorktreeListing {
    /// In git's order: the main worktree first.
    pub worktrees: Vec<Worktree>,
    /// Records that are not valid UTF-8 (a path or branch name), lossily decoded.
    pub unreadable: Vec<String>,
}

/// Splits `git worktree list --porcelain -z` output into records (each ends with an empty line)
/// and parses them. A record that is not UTF-8 costs only itself; a malformed one fails the
/// listing, since git never prints one.
pub(crate) fn parse_worktrees(output: &[u8]) -> Result<WorktreeListing, Error> {
    let mut listing = WorktreeListing::default();
    for record in output.split_inclusive(|b| *b == 0).collect::<Vec<_>>().split(|line| *line == [0]) {
        let bytes: Vec<u8> = record.concat();
        if bytes.is_empty() {
            continue;
        }
        match std::str::from_utf8(&bytes) {
            Ok(text) => listing.worktrees.push(text.parse()?),
            Err(_) => listing.unreadable.push(String::from_utf8_lossy(&bytes).replace('\0', "\n")),
        }
    }
    Ok(listing)
}

impl GitRepo {
    /// Every worktree of the repository, the main one first, from one `git worktree list`.
    pub fn worktrees(&self) -> Result<WorktreeListing, Error> {
        parse_worktrees(&self.git(&["worktree", "list", "--porcelain", "-z"])?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(path: &str, checkout: WorktreeCheckout, prunable: bool) -> Worktree {
        Worktree { path: PathBuf::from(path), checkout, prunable }
    }

    #[test]
    fn test_worktree_from_str_table() {
        let sha = "1".repeat(40);
        let cases = [
            (
                format!("worktree /r\0HEAD {sha}\0branch refs/heads/main\0"),
                Some(tree("/r", WorktreeCheckout::Branch("main".to_owned()), false)),
            ),
            (
                format!("worktree /w/a b\0HEAD {sha}\0branch refs/heads/feat/x\0locked why not\0"),
                Some(tree("/w/a b", WorktreeCheckout::Branch("feat/x".to_owned()), false)),
            ),
            (format!("worktree /d\0HEAD {sha}\0detached\0"), Some(tree("/d", WorktreeCheckout::Detached, false))),
            (
                format!("worktree /p\0HEAD {sha}\0branch refs/heads/p\0prunable gitdir file points nowhere\0"),
                Some(tree("/p", WorktreeCheckout::Branch("p".to_owned()), true)),
            ),
            ("worktree /bare.git\0bare\0".to_owned(), Some(tree("/bare.git", WorktreeCheckout::Bare, false))),
            (
                "worktree /n\nl\0branch refs/heads/x\0future-key 1\0".to_owned(),
                Some(tree("/n\nl", WorktreeCheckout::Branch("x".to_owned()), false)),
            ),
            (format!("HEAD {sha}\0"), None),
            ("worktree \0".to_owned(), None),
            ("worktree /x\0branch refs/tags/v1\0".to_owned(), None),
            ("worktree /x\0branch refs/heads/\0".to_owned(), None),
        ];
        for (record, expected) in cases {
            let parsed = record.parse::<Worktree>();
            match expected {
                Some(expected) => assert_eq!(parsed.expect("parses"), expected, "{record:?}"),
                None => assert!(matches!(parsed, Err(Error::GitOutput { .. })), "{record:?}: {parsed:?}"),
            }
        }
    }

    #[test]
    fn test_worktree_branch_only_for_readable_branch_checkouts() {
        let branch = || WorktreeCheckout::Branch("b".to_owned());
        assert_eq!(tree("/a", branch(), false).branch(), Some("b"));
        assert_eq!(tree("/a", branch(), true).branch(), None, "prunable");
        assert_eq!(tree("/a", WorktreeCheckout::Detached, false).branch(), None);
        assert_eq!(tree("/a", WorktreeCheckout::Bare, false).branch(), None);
    }

    #[test]
    fn test_parse_worktrees_splits_records_and_reports_non_utf8() {
        let mut output = b"worktree /r\0branch refs/heads/main\0\0worktree /bad\xff\0detached\0\0".to_vec();
        output.extend_from_slice(b"worktree /d\0detached\0\0");
        let listing = parse_worktrees(&output).expect("parses");
        let paths: Vec<_> = listing.worktrees.iter().map(|w| w.path.display().to_string()).collect();
        assert_eq!(paths, ["/r", "/d"]);
        assert_eq!(listing.unreadable, ["worktree /bad\u{fffd}\ndetached\n"]);
        assert_eq!(parse_worktrees(b"").expect("empty"), WorktreeListing::default());
        assert!(matches!(parse_worktrees(b"nonsense\0\0"), Err(Error::GitOutput { .. })));
    }
}
