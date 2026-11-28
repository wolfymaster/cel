use std::fmt;
use std::str::FromStr;

use canvas_core::Id;
use serde::{Deserialize, Serialize};

use crate::config::NarrationLimits;
use crate::error::Error;

/// What agents say about a layer: a description of what it does and annotations anchored on the
/// graph. It lives in the layer's record and never in the shared base model.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Narration {
    pub description: Option<Description>,
    /// In the order they were added; ids are unique within one layer.
    pub annotations: Vec<Annotation>,
}

/// The plain-text account of what a layer is doing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Description {
    pub text: String,
    pub author: String,
    /// Milliseconds since the Unix epoch.
    pub updated_at: u64,
    /// Digest of the layer's changes when the text was written (see `changes_digest`); the
    /// description is stale once the layer's current changes digest differently.
    pub changes_digest: String,
}

/// A remark on one place of the graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Annotation {
    pub id: Id,
    pub anchor: Anchor,
    pub kind: AnnotationKind,
    pub severity: AnnotationSeverity,
    pub status: AnnotationStatus,
    pub text: String,
    pub author: String,
    /// Milliseconds since the Unix epoch.
    pub created_at: u64,
    /// Milliseconds since the Unix epoch; moves on every status change.
    pub updated_at: u64,
}

/// What an annotation is about. An element anchor names an element of the base or of the layer's
/// branch model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Anchor {
    Layer,
    Node(Id),
    Edge(Id),
}

impl fmt::Display for Anchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Layer => f.write_str("layer"),
            Self::Node(id) => write!(f, "node:{}", id.as_str()),
            Self::Edge(id) => write!(f, "edge:{}", id.as_str()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnnotationKind {
    Gap,
    Risk,
    Question,
    Decision,
    Note,
}

/// Ordered by urgency, so the most urgent of a set is its `max`: `Must > Should > Info`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnnotationSeverity {
    Info,
    Should,
    Must,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnnotationStatus {
    Open,
    Resolved,
    Dismissed,
}

/// `Display` and `FromStr` for an enum spelled as lowercase words: the one place a word becomes
/// a variant, so the wire, the CLI and the tools agree.
macro_rules! word_enum {
    ($name:ident, $kind:literal, { $($variant:ident => $word:literal),+ $(,)? }) => {
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(match self {
                    $(Self::$variant => $word),+
                })
            }
        }

        impl FromStr for $name {
            type Err = Error;

            fn from_str(input: &str) -> Result<Self, Error> {
                match input {
                    $($word => Ok(Self::$variant),)+
                    other => Err(Error::UnknownNarrationWord { kind: $kind, value: other.to_owned() }),
                }
            }
        }
    };
}

word_enum!(AnnotationKind, "annotation kind", {
    Gap => "gap", Risk => "risk", Question => "question", Decision => "decision", Note => "note",
});
word_enum!(AnnotationSeverity, "annotation severity", { Info => "info", Should => "should", Must => "must" });
word_enum!(AnnotationStatus, "annotation status", { Open => "open", Resolved => "resolved", Dismissed => "dismissed" });

/// What a caller supplies to add an annotation; the app adds the id, status and timestamps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewAnnotation {
    pub anchor: Anchor,
    pub kind: AnnotationKind,
    pub severity: AnnotationSeverity,
    pub text: String,
    pub author: String,
}

/// A layer's narration as adapters show it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NarrationView {
    pub description: Option<DescriptionView>,
    /// Ordered by `created_at`, then id.
    pub annotations: Vec<AnnotationView>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DescriptionView {
    pub description: Description,
    /// The layer's changes differ from the ones the description was written against.
    pub stale: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnnotationView {
    pub annotation: Annotation,
    /// The anchor names an element that is in neither the base nor the layer's branch model.
    /// A node the layer removes is not orphaned: the base still has it, drawn as removed.
    pub orphaned: bool,
}

impl NarrationLimits {
    /// Fails unless `text` is a usable description: not blank, within `max_description_bytes`,
    /// with no control characters besides newline and tab.
    pub fn check_description(&self, text: &str) -> Result<(), Error> {
        check_text("description", text, self.max_description_bytes)
    }

    /// `check_description` for an annotation, within `max_annotation_bytes`.
    pub fn check_annotation(&self, text: &str) -> Result<(), Error> {
        check_text("annotation", text, self.max_annotation_bytes)
    }

    /// Fails unless `author` is one line of 1 to `max_author_chars` characters that is not blank
    /// and holds no control characters.
    pub fn check_author(&self, author: &str) -> Result<(), Error> {
        let invalid = |reason: &'static str| Err(Error::InvalidAuthor { author: author.to_owned(), reason });
        if author.trim().is_empty() {
            return invalid("must not be blank");
        }
        if author.chars().count() > self.max_author_chars {
            return invalid("is too long");
        }
        if author.chars().any(char::is_control) {
            return invalid("must be one line without control characters");
        }
        Ok(())
    }
}

fn check_text(what: &'static str, text: &str, max_bytes: usize) -> Result<(), Error> {
    if text.trim().is_empty() {
        return Err(Error::EmptyNarrationText { what });
    }
    if text.len() > max_bytes {
        return Err(Error::NarrationTextTooLong { what, bytes: text.len(), limit: max_bytes });
    }
    if let Some(character) = text.chars().find(|c| c.is_control() && !matches!(c, '\n' | '\t')) {
        return Err(Error::NarrationControlChar { what, character });
    }
    Ok(())
}

impl Description {
    /// Validates `text` and `author` against `limits`.
    pub fn new(
        text: &str,
        author: &str,
        updated_at: u64,
        changes_digest: String,
        limits: &NarrationLimits,
    ) -> Result<Self, Error> {
        limits.check_description(text)?;
        limits.check_author(author)?;
        Ok(Self { text: text.to_owned(), author: author.to_owned(), updated_at, changes_digest })
    }
}

impl Annotation {
    /// An open annotation created at `now`; validates `new` against `limits`.
    pub fn new(id: Id, new: NewAnnotation, now: u64, limits: &NarrationLimits) -> Result<Self, Error> {
        limits.check_annotation(&new.text)?;
        limits.check_author(&new.author)?;
        Ok(Self {
            id,
            anchor: new.anchor,
            kind: new.kind,
            severity: new.severity,
            status: AnnotationStatus::Open,
            text: new.text,
            author: new.author,
            created_at: now,
            updated_at: now,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_check_text_table() {
        let limits = NarrationLimits { max_description_bytes: 8, max_annotation_bytes: 4, ..Default::default() };
        let long = "x".repeat(9);
        let cases: [(&str, bool, &str); 9] = [
            ("fine", true, "annotation at the limit"),
            ("a\nb\tc", false, "over the annotation limit by bytes"),
            ("", false, "empty"),
            (" \n\t ", false, "blank"),
            ("a\u{7}b", false, "bell"),
            ("a\rb", false, "carriage return"),
            ("a\u{0}", false, "nul"),
            ("\u{e9}\u{e9}\u{e9}", false, "six bytes of three characters"),
            (&long, false, "nine bytes"),
        ];
        for (text, annotation_ok, why) in cases {
            assert_eq!(limits.check_annotation(text).is_ok(), annotation_ok, "annotation: {why}");
        }
        assert!(limits.check_description("a\nb\tc").is_ok());
        assert!(limits.check_description("\u{e9}\u{e9}\u{e9}").is_ok());
        assert!(matches!(limits.check_description(&long), Err(Error::NarrationTextTooLong { bytes: 9, limit: 8, .. })));
        assert!(matches!(limits.check_description(" "), Err(Error::EmptyNarrationText { what: "description" })));
        assert!(matches!(
            limits.check_description("a\u{7}"),
            Err(Error::NarrationControlChar { character: '\u{7}', .. })
        ));
    }

    #[test]
    fn test_check_author_table() {
        let limits = NarrationLimits { max_author_chars: 4, ..Default::default() };
        let cases = [
            ("bot", true),
            ("\u{e9}\u{e9}\u{e9}\u{e9}", true),
            ("", false),
            ("   ", false),
            ("a\nb", false),
            ("a\tb", false),
            ("a\u{0}", false),
            ("abcde", false),
        ];
        for (author, ok) in cases {
            assert_eq!(limits.check_author(author).is_ok(), ok, "{author:?}");
        }
    }

    #[test]
    fn test_word_enums_round_trip_and_refuse_bad_words() {
        for kind in [
            AnnotationKind::Gap,
            AnnotationKind::Risk,
            AnnotationKind::Question,
            AnnotationKind::Decision,
            AnnotationKind::Note,
        ] {
            assert_eq!(kind.to_string().parse::<AnnotationKind>().expect("parse"), kind);
            assert_eq!(serde_json::to_string(&kind).expect("json"), format!("\"{kind}\""));
        }
        for severity in [AnnotationSeverity::Info, AnnotationSeverity::Should, AnnotationSeverity::Must] {
            assert_eq!(severity.to_string().parse::<AnnotationSeverity>().expect("parse"), severity);
        }
        for status in [AnnotationStatus::Open, AnnotationStatus::Resolved, AnnotationStatus::Dismissed] {
            assert_eq!(status.to_string().parse::<AnnotationStatus>().expect("parse"), status);
        }
        assert!(matches!(
            "Gap".parse::<AnnotationKind>(),
            Err(Error::UnknownNarrationWord { kind: "annotation kind", .. })
        ));
        assert!("".parse::<AnnotationSeverity>().is_err());
        assert!("done".parse::<AnnotationStatus>().is_err());
    }

    #[test]
    fn test_severity_orders_must_above_should_above_info() {
        let all = [AnnotationSeverity::Should, AnnotationSeverity::Must, AnnotationSeverity::Info];
        assert_eq!(all.into_iter().max(), Some(AnnotationSeverity::Must));
        assert!(AnnotationSeverity::Should > AnnotationSeverity::Info);
    }
}
