use std::path::PathBuf;

use crate::error::Error;
use crate::git::{GitConfig, run_git};
use crate::hunks::{Hunk, parse_hunks};

/// A file git sees as moved between two revisions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rename {
    pub from: String,
    pub to: String,
    /// Percent of content git found identical, 0..=100.
    pub similarity: u8,
}

/// One entry of `git diff --name-status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NameStatus {
    Added(String),
    Deleted(String),
    Modified(String),
    TypeChanged(String),
    Renamed(Rename),
    Copied { from: String, to: String, similarity: u8 },
}

/// Where rename data comes from. Real use shells out to git; tests can supply fixed lists.
pub trait RenameSource {
    fn renames(&self, from_rev: &str, to_rev: &str) -> Result<Vec<Rename>, Error>;
}

/// Runs `git diff -M --name-status -z` in a repository directory. User and system git config are
/// ignored so output depends only on the repository.
#[derive(Clone, Debug)]
pub struct GitRenames {
    repo: PathBuf,
    config: GitConfig,
}

impl GitRenames {
    pub fn new(repo: impl Into<PathBuf>) -> Self {
        Self::with_config(repo, GitConfig::default())
    }

    pub fn with_config(repo: impl Into<PathBuf>, config: GitConfig) -> Self {
        Self { repo: repo.into(), config }
    }
}

impl GitRenames {
    /// Every file that differs between the two revisions, renames detected. Fails with
    /// `InvalidRev` before running git when a revision could be read as an option.
    pub fn changes(&self, from_rev: &str, to_rev: &str) -> Result<Vec<NameStatus>, Error> {
        // A leading '-' would be read by git as an option.
        for rev in [from_rev, to_rev] {
            if rev.is_empty() || rev.starts_with('-') || rev.chars().any(char::is_control) {
                return Err(Error::InvalidRev(rev.to_string()));
            }
        }
        let rename_limit = format!("diff.renameLimit={}", self.config.rename_limit);
        let args = ["-c", &rename_limit, "diff", "-M", "--name-status", "-z", "--no-ext-diff", from_rev, to_rev, "--"];
        let stdout = run_git(&self.repo, &args, &self.config)?;
        parse_name_status(&stdout)
    }

    /// The changed line ranges of one file between the two revisions. Pass a renamed file under
    /// both of its paths so git pairs them and diffs the contents. Paths are literal, never
    /// patterns.
    pub fn hunks(&self, from_rev: &str, to_rev: &str, paths: &[&str]) -> Result<Vec<Hunk>, Error> {
        for rev in [from_rev, to_rev] {
            if rev.is_empty() || rev.starts_with('-') || rev.chars().any(char::is_control) {
                return Err(Error::InvalidRev(rev.to_string()));
            }
        }
        let rename_limit = format!("diff.renameLimit={}", self.config.rename_limit);
        let mut args = vec![
            "--literal-pathspecs",
            "-c",
            &rename_limit,
            "diff",
            "-M",
            "-U0",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            from_rev,
            to_rev,
            "--",
        ];
        args.extend_from_slice(paths);
        let stdout = run_git(&self.repo, &args, &self.config)?;
        parse_hunks(&String::from_utf8_lossy(&stdout))
    }
}

impl RenameSource for GitRenames {
    fn renames(&self, from_rev: &str, to_rev: &str) -> Result<Vec<Rename>, Error> {
        Ok(self
            .changes(from_rev, to_rev)?
            .into_iter()
            .filter_map(|entry| match entry {
                NameStatus::Renamed(rename) => Some(rename),
                _ => None,
            })
            .collect())
    }
}

/// Parses NUL-separated `git diff --name-status -z` output: `status NUL path NUL` and, for
/// renames and copies, `status NUL old NUL new NUL`.
pub fn parse_name_status(raw: &[u8]) -> Result<Vec<NameStatus>, Error> {
    let bad = |reason: String| Error::BadGitOutput(reason);
    let text = std::str::from_utf8(raw).map_err(|e| bad(format!("not UTF-8: {e}")))?;
    let mut tokens = text.split('\0');
    let mut entries = Vec::new();
    while let Some(status) = tokens.next() {
        if status.is_empty() {
            continue;
        }
        let mut path = || {
            tokens
                .next()
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .ok_or_else(|| bad(format!("status {status:?} has no path")))
        };
        let letter = status.chars().next().unwrap_or_default();
        let score = &status[letter.len_utf8()..];
        let similarity = |score: &str| -> Result<u8, Error> {
            match score.parse::<u8>() {
                Ok(n) if n <= 100 => Ok(n),
                _ => Err(bad(format!("bad similarity in status {status:?}"))),
            }
        };
        let entry = match letter {
            'A' => NameStatus::Added(path()?),
            'D' => NameStatus::Deleted(path()?),
            'M' => NameStatus::Modified(path()?),
            'T' => NameStatus::TypeChanged(path()?),
            'R' => {
                let (from, to) = (path()?, path()?);
                NameStatus::Renamed(Rename { from, to, similarity: similarity(score)? })
            }
            'C' => {
                let (from, to) = (path()?, path()?);
                NameStatus::Copied { from, to, similarity: similarity(score)? }
            }
            _ => return Err(bad(format!("unknown status {status:?}"))),
        };
        entries.push(entry);
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rename(from: &str, to: &str, similarity: u8) -> NameStatus {
        NameStatus::Renamed(Rename { from: from.into(), to: to.into(), similarity })
    }

    #[test]
    fn test_parse_name_status_table() {
        let cases: Vec<(&str, &str, Vec<NameStatus>)> = vec![
            ("empty", "", vec![]),
            ("rename with score", "R095\0a.ts\0b.ts\0", vec![rename("a.ts", "b.ts", 95)]),
            ("rename 100", "R100\0a.ts\0dir/a.ts\0", vec![rename("a.ts", "dir/a.ts", 100)]),
            ("added", "A\0new.ts\0", vec![NameStatus::Added("new.ts".into())]),
            ("deleted", "D\0old.ts\0", vec![NameStatus::Deleted("old.ts".into())]),
            ("modified", "M\0m.ts\0", vec![NameStatus::Modified("m.ts".into())]),
            ("type change", "T\0t.ts\0", vec![NameStatus::TypeChanged("t.ts".into())]),
            (
                "copy",
                "C070\0a.ts\0b.ts\0",
                vec![NameStatus::Copied { from: "a.ts".into(), to: "b.ts".into(), similarity: 70 }],
            ),
            ("spaces", "R090\0my dir/a b.ts\0my dir/c d.ts\0", vec![rename("my dir/a b.ts", "my dir/c d.ts", 90)]),
            (
                "unicode",
                "R100\0src/caf\u{e9}.ts\0src/\u{4e2d}\u{6587}.ts\0",
                vec![rename("src/caf\u{e9}.ts", "src/\u{4e2d}\u{6587}.ts", 100)],
            ),
            (
                "mixed",
                "M\0a.ts\0R080\0b.ts\0c.ts\0A\0d.ts\0D\0e.ts\0",
                vec![
                    NameStatus::Modified("a.ts".into()),
                    rename("b.ts", "c.ts", 80),
                    NameStatus::Added("d.ts".into()),
                    NameStatus::Deleted("e.ts".into()),
                ],
            ),
        ];
        for (name, raw, want) in cases {
            assert_eq!(parse_name_status(raw.as_bytes()).unwrap(), want, "{name}");
        }
    }

    #[test]
    fn test_parse_name_status_failures() {
        let cases: [(&str, &[u8]); 6] = [
            ("unknown status", b"X\0a.ts\0"),
            ("missing path", b"A\0"),
            ("rename missing target", b"R100\0a.ts\0"),
            ("bad score", b"Rxx\0a.ts\0b.ts\0"),
            ("score over 100", b"R101\0a.ts\0b.ts\0"),
            ("not utf-8", b"A\0\xff\xfe\0"),
        ];
        for (name, raw) in cases {
            assert!(matches!(parse_name_status(raw), Err(Error::BadGitOutput(_))), "{name}");
        }
    }

    #[test]
    fn test_git_renames_rejects_option_like_revs() {
        let source = GitRenames::new(".");
        for rev in ["", "--output=x", "-p", "a\nb", "a\0b"] {
            assert!(matches!(source.renames(rev, "HEAD"), Err(Error::InvalidRev(_))), "{rev:?}");
        }
    }

    #[test]
    fn test_git_renames_reports_git_failure() {
        let dir = tempfile::tempdir().unwrap();
        let err = GitRenames::new(dir.path()).renames("HEAD", "HEAD").unwrap_err();
        assert!(matches!(err, Error::GitFailed { .. }), "{err}");
    }
}
