//! References inside chat text to something cel can show: `[[step:build]]`,
//! `[[step:other-plan/build]]`, `[[plan:other-plan]]`, `[[release:v2]]` and `[[node:svc-api]]` (an
//! element of the diagram, decision records included).
//!
//! This only reads the text. Whether a reference leads anywhere is for a caller that can see the
//! plans and the model.

use std::fmt;
use std::str::FromStr;

use crate::plan::{PlanNodeId, validate_plan_name};
use crate::schema::Id;

const OPEN: &str = "[[";
const CLOSE: &str = "]]";
const STEP: &str = "step:";
const PLAN: &str = "plan:";
const RELEASE: &str = "release:";
const NODE: &str = "node:";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Mention {
    /// A step of `plan`, or of the plan whose chat the text is in.
    Step {
        plan: Option<String>,
        node: PlanNodeId,
    },
    Plan(String),
    Release(String),
    Node(Id),
}

impl fmt::Display for Mention {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Step { plan: Some(plan), node } => write!(f, "{OPEN}{STEP}{plan}/{node}{CLOSE}"),
            Self::Step { plan: None, node } => write!(f, "{OPEN}{STEP}{node}{CLOSE}"),
            Self::Plan(name) => write!(f, "{OPEN}{PLAN}{name}{CLOSE}"),
            Self::Release(name) => write!(f, "{OPEN}{RELEASE}{name}{CLOSE}"),
            Self::Node(id) => write!(f, "{OPEN}{NODE}{id}{CLOSE}"),
        }
    }
}

/// The text between the brackets is not a reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotAMention;

impl FromStr for Mention {
    type Err = NotAMention;

    /// Reads what stands between the brackets, such as `step:build`.
    fn from_str(inner: &str) -> Result<Self, NotAMention> {
        let name = |raw: &str| validate_plan_name(raw).map(|()| raw.to_owned()).map_err(|_| NotAMention);
        let step = |raw: &str| PlanNodeId::new(raw).map_err(|_| NotAMention);
        if let Some(rest) = inner.strip_prefix(STEP) {
            Ok(match rest.split_once('/') {
                Some((plan, node)) => Self::Step { plan: Some(name(plan)?), node: step(node)? },
                None => Self::Step { plan: None, node: step(rest)? },
            })
        } else if let Some(rest) = inner.strip_prefix(PLAN) {
            Ok(Self::Plan(name(rest)?))
        } else if let Some(rest) = inner.strip_prefix(RELEASE) {
            Ok(Self::Release(name(rest)?))
        } else if let Some(rest) = inner.strip_prefix(NODE) {
            Ok(Self::Node(Id::new(rest).map_err(|_| NotAMention)?))
        } else {
            Err(NotAMention)
        }
    }
}

/// A stretch of chat text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Piece<'a> {
    Text(&'a str),
    Mention(Mention),
    /// An `http://` or `https://` address.
    Url(&'a str),
    /// What stands between two backticks on one line. References and addresses in it are not read.
    Code(&'a str),
}

/// Splits `text` into its pieces, in order and without losing any: brackets that hold no valid
/// reference stay text.
pub fn pieces(text: &str) -> Vec<Piece<'_>> {
    let mut out = Vec::new();
    let (mut from, mut at) = (0, 0);
    while let Some(rest) = text.get(at..).filter(|rest| !rest.is_empty()) {
        if let Some((piece, len)) = special(rest) {
            if from < at {
                out.push(Piece::Text(&text[from..at]));
            }
            out.push(piece);
            at += len;
            from = at;
        } else {
            at += rest.chars().next().map_or(1, char::len_utf8);
        }
    }
    if from < text.len() {
        out.push(Piece::Text(&text[from..]));
    }
    out
}

/// The piece that is not plain text at the start of `rest`, with its length in bytes.
fn special(rest: &str) -> Option<(Piece<'_>, usize)> {
    if let Some(after) = rest.strip_prefix(OPEN) {
        let inner = &after[..after.find(CLOSE)?];
        let mention = inner.parse().ok()?;
        return Some((Piece::Mention(mention), OPEN.len() + inner.len() + CLOSE.len()));
    }
    if let Some(after) = rest.strip_prefix('`') {
        let inner = &after[..after.find(['`', '\n'])?];
        let closed = after[inner.len()..].starts_with('`') && !inner.is_empty();
        return closed.then_some((Piece::Code(inner), inner.len() + 2));
    }
    let scheme = ["https://", "http://"].into_iter().find(|scheme| rest.starts_with(scheme))?;
    let end = rest.find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '`')).unwrap_or(rest.len());
    // Punctuation after an address belongs to the sentence around it.
    let url = rest[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '\'']);
    (url.len() > scheme.len()).then_some((Piece::Url(url), url.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mentions_read_back_what_they_print() {
        for raw in
            ["[[step:build]]", "[[step:other.plan/build]]", "[[plan:v1.2]]", "[[release:v2]]", "[[node:svc-api]]"]
        {
            let found = pieces(raw);
            let [Piece::Mention(mention)] = found.as_slice() else { panic!("{raw}") };
            assert_eq!(mention.to_string(), raw);
        }
    }

    #[test]
    fn test_pieces_splits_text_references_addresses_and_code() {
        let cases: [(&str, Vec<Piece<'_>>); 8] = [
            ("", vec![]),
            ("plain é text", vec![Piece::Text("plain é text")]),
            (
                "see [[node:api]], then",
                vec![
                    Piece::Text("see "),
                    Piece::Mention(Mention::Node(Id::new("api").expect("id"))),
                    Piece::Text(", then"),
                ],
            ),
            ("if [[ -f x ]]; then", vec![Piece::Text("if [[ -f x ]]; then")]),
            ("[[step:Not A Slug]] [[step:a", vec![Piece::Text("[[step:Not A Slug]] [[step:a")]),
            ("`[[node:api]]`", vec![Piece::Code("[[node:api]]")]),
            ("a ` alone", vec![Piece::Text("a ` alone")]),
            (
                "(https://x.dev/a?b=1). http://",
                vec![Piece::Text("("), Piece::Url("https://x.dev/a?b=1"), Piece::Text("). http://")],
            ),
        ];
        for (text, want) in cases {
            assert_eq!(pieces(text), want, "{text}");
        }
    }
}
