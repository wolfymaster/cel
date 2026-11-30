//! Plain-language summaries of what a code change does to each node it touches, written by an
//! agent after it read the change (the MCP `describe_code_change` tool) and shown to every viewer
//! of that change. They are keyed by the commits the change compares, not by the revision names,
//! so `main..HEAD` asked on the page finds what an agent wrote for the same commits, and a summary
//! never outlives the code it describes: once `HEAD` moves, the pair is a different one.

use std::collections::{BTreeMap, VecDeque};

use cel_core::Id;

use crate::error::Error;
use crate::narration::{NarrationField, check_content};

/// Longest summary, in characters: a sentence or two, not a report.
pub const MAX_CHANGE_SUMMARY_CHARS: usize = 280;

/// Commit pairs whose summaries are kept; the oldest is dropped first.
pub const MAX_SUMMARISED_CHANGES: usize = 16;

/// The commits a change compares: `(base, head)`, each a full commit id.
pub type CommitPair = (String, String);

/// The summaries of the most recently described changes.
#[derive(Debug, Default)]
pub(crate) struct ChangeSummaries {
    /// Most recently written last.
    changes: VecDeque<(CommitPair, BTreeMap<Id, String>)>,
}

impl ChangeSummaries {
    /// Adds `summaries` to those of `pair`, replacing any a node already had. Nothing is stored
    /// unless every summary is usable.
    pub(crate) fn set(&mut self, pair: CommitPair, summaries: Vec<(Id, String)>) -> Result<usize, Error> {
        let cleaned =
            summaries.into_iter().map(|(id, text)| Ok((id, clean(&text)?))).collect::<Result<Vec<_>, Error>>()?;
        let count = cleaned.len();
        let at = self.changes.iter().position(|(p, _)| *p == pair);
        let mut entry = match at.and_then(|at| self.changes.remove(at)) {
            Some(entry) => entry,
            None => (pair, BTreeMap::new()),
        };
        entry.1.extend(cleaned);
        self.changes.push_back(entry);
        while self.changes.len() > MAX_SUMMARISED_CHANGES {
            self.changes.pop_front();
        }
        Ok(count)
    }

    pub(crate) fn get(&self, pair: &CommitPair) -> BTreeMap<Id, String> {
        self.changes.iter().find(|(p, _)| p == pair).map(|(_, s)| s.clone()).unwrap_or_default()
    }
}

/// The summary on one line with its runs of whitespace collapsed, or why it cannot be shown.
fn clean(text: &str) -> Result<String, Error> {
    let field = NarrationField::ChangeSummary;
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    check_content(field, &one_line)?;
    let size = one_line.chars().count();
    if size > MAX_CHANGE_SUMMARY_CHARS {
        return Err(Error::NarrationTextTooLong { field, size, limit: MAX_CHANGE_SUMMARY_CHARS });
    }
    Ok(one_line)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(n: usize) -> CommitPair {
        (format!("b{n}"), format!("h{n}"))
    }

    fn id(raw: &str) -> Id {
        Id::new(raw).expect("id")
    }

    #[test]
    fn test_set_merges_per_node_and_collapses_whitespace() {
        let mut s = ChangeSummaries::default();
        s.set(pair(0), vec![(id("a"), "old".into()), (id("b"), "keeps\n  this".into())]).expect("set");
        s.set(pair(0), vec![(id("a"), "new".into())]).expect("set");
        let got = s.get(&pair(0));
        assert_eq!(got.get(&id("a")).map(String::as_str), Some("new"));
        assert_eq!(got.get(&id("b")).map(String::as_str), Some("keeps this"));
        assert!(s.get(&pair(1)).is_empty());
    }

    #[test]
    fn test_set_refuses_blank_long_and_control_text_and_stores_nothing() {
        let mut s = ChangeSummaries::default();
        let long = "x".repeat(MAX_CHANGE_SUMMARY_CHARS + 1);
        for bad in ["   ", long.as_str(), "bell \u{7}"] {
            let result = s.set(pair(0), vec![(id("a"), "fine".into()), (id("b"), bad.into())]);
            assert!(result.is_err(), "{bad:?}");
        }
        assert!(s.get(&pair(0)).is_empty());
    }

    #[test]
    fn test_only_the_latest_changes_are_kept() {
        let mut s = ChangeSummaries::default();
        for n in 0..=MAX_SUMMARISED_CHANGES {
            s.set(pair(n), vec![(id("a"), "x".into())]).expect("set");
        }
        assert!(s.get(&pair(0)).is_empty());
        assert!(!s.get(&pair(MAX_SUMMARISED_CHANGES)).is_empty());
        // Writing to a pair again makes it the newest.
        s.set(pair(1), vec![(id("a"), "x".into())]).expect("set");
        s.set(pair(MAX_SUMMARISED_CHANGES + 1), vec![(id("a"), "x".into())]).expect("set");
        assert!(!s.get(&pair(1)).is_empty());
        assert!(s.get(&pair(2)).is_empty());
    }
}
