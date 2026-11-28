use serde::{Deserialize, Serialize};

use crate::error::Error;

/// An inclusive range of 1-based line numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LineRange {
    pub start: u32,
    pub end: u32,
}

impl LineRange {
    /// Whether the two ranges share a line.
    pub fn overlaps(self, other: LineRange) -> bool {
        self.start <= other.end && other.start <= self.end
    }
}

/// One run of changed lines: `old_len` lines starting at `old_start` of the older file became
/// `new_len` lines starting at `new_start` of the newer one. A zero length is a pure insertion or
/// deletion; its start is then the line before the gap, as in a unified diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Hunk {
    pub old_start: u32,
    pub old_len: u32,
    pub new_start: u32,
    pub new_len: u32,
}

impl Hunk {
    /// The lines of the newer file this hunk wrote; `None` for a pure deletion.
    pub fn new_lines(&self) -> Option<LineRange> {
        range(self.new_start, self.new_len)
    }

    /// The lines of the older file this hunk replaced; `None` for a pure insertion.
    pub fn old_lines(&self) -> Option<LineRange> {
        range(self.old_start, self.old_len)
    }
}

fn range(start: u32, len: u32) -> Option<LineRange> {
    (len > 0).then(|| LineRange { start, end: start + len - 1 })
}

/// Reads the hunks out of `git diff -U0` output for one file. Everything but `@@` lines is
/// ignored, so a binary file, a mode change or a pure rename yields no hunks.
pub fn parse_hunks(patch: &str) -> Result<Vec<Hunk>, Error> {
    patch.lines().filter(|line| line.starts_with("@@ ")).map(parse_header).collect()
}

fn parse_header(line: &str) -> Result<Hunk, Error> {
    let bad = || Error::BadGitOutput(format!("bad hunk header {line:?}"));
    let mut words = line.split(' ').skip(1);
    let old = words.next().and_then(|w| w.strip_prefix('-')).ok_or_else(bad)?;
    let new = words.next().and_then(|w| w.strip_prefix('+')).ok_or_else(bad)?;
    let (old_start, old_len) = parse_span(old).ok_or_else(bad)?;
    let (new_start, new_len) = parse_span(new).ok_or_else(bad)?;
    Ok(Hunk { old_start, old_len, new_start, new_len })
}

/// `12,3` is three lines from line 12; `12` is one line.
fn parse_span(text: &str) -> Option<(u32, u32)> {
    match text.split_once(',') {
        Some((start, len)) => Some((start.parse().ok()?, len.parse().ok()?)),
        None => Some((text.parse().ok()?, 1)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hunk(old_start: u32, old_len: u32, new_start: u32, new_len: u32) -> Hunk {
        Hunk { old_start, old_len, new_start, new_len }
    }

    #[test]
    fn test_parse_hunks_table() {
        let cases: [(&str, &str, Vec<Hunk>); 6] = [
            ("one changed line", "@@ -3 +3 @@ fn f() {\n-a\n+b\n", vec![hunk(3, 1, 3, 1)]),
            ("explicit lengths", "@@ -10,2 +10,4 @@\n", vec![hunk(10, 2, 10, 4)]),
            ("pure insertion", "@@ -5,0 +6,2 @@\n+x\n+y\n", vec![hunk(5, 0, 6, 2)]),
            ("pure deletion", "@@ -7,3 +6,0 @@\n-x\n-y\n-z\n", vec![hunk(7, 3, 6, 0)]),
            (
                "several hunks and file headers",
                "diff --git a/x b/x\nindex 1..2 100644\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n@@ -9,0 +10 @@\n+c\n",
                vec![hunk(1, 1, 1, 1), hunk(9, 0, 10, 1)],
            ),
            ("binary or rename only", "similarity index 100%\nrename from a\nrename to b\n", vec![]),
        ];
        for (name, patch, want) in cases {
            assert_eq!(parse_hunks(patch).unwrap(), want, "{name}");
        }
    }

    #[test]
    fn test_parse_hunks_rejects_a_malformed_header() {
        for patch in ["@@ -x +1 @@\n", "@@ -1 @@\n", "@@ -1,a +1 @@\n"] {
            assert!(matches!(parse_hunks(patch), Err(Error::BadGitOutput(_))), "{patch:?}");
        }
    }

    #[test]
    fn test_hunk_line_ranges_are_inclusive_and_empty_for_pure_edits() {
        assert_eq!(hunk(3, 2, 3, 0).new_lines(), None);
        assert_eq!(hunk(3, 0, 4, 2).old_lines(), None);
        assert_eq!(hunk(3, 2, 3, 4).new_lines(), Some(LineRange { start: 3, end: 6 }));
        assert_eq!(hunk(3, 2, 3, 4).old_lines(), Some(LineRange { start: 3, end: 4 }));
    }

    #[test]
    fn test_line_range_overlaps_when_they_share_a_line() {
        let r = |start, end| LineRange { start, end };
        assert!(r(1, 3).overlaps(r(3, 5)));
        assert!(r(3, 5).overlaps(r(1, 3)));
        assert!(r(2, 2).overlaps(r(1, 9)));
        assert!(!r(1, 2).overlaps(r(3, 4)));
    }
}
