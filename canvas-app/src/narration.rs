use std::fmt;
use std::str::FromStr;

use canvas_core::Id;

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

impl Narration {
    pub fn is_empty(&self) -> bool {
        self.description.is_none() && self.annotations.is_empty()
    }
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
    /// Who last changed `status`; `None` while it never changed from open.
    pub status_by: Option<String>,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnnotationKind {
    Gap,
    Risk,
    Question,
    Decision,
    Note,
}

/// Ordered by urgency, so the most urgent of a set is its `max`: `Must > Should > Info`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AnnotationSeverity {
    Info,
    Should,
    Must,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnnotationStatus {
    Open,
    Resolved,
    Dismissed,
}

/// `Display` and `FromStr` for an enum spelled as lowercase words: the one place a word becomes
/// a variant, so the wire, the CLI and the tools agree.
macro_rules! word_enum {
    ($name:ident, $field:expr, { $($variant:ident => $word:literal),+ $(,)? }) => {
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
                    other => Err(Error::UnknownNarrationWord { field: $field, value: other.to_owned() }),
                }
            }
        }
    };
}

word_enum!(AnnotationKind, NarrationField::Kind, {
    Gap => "gap", Risk => "risk", Question => "question", Decision => "decision", Note => "note",
});
word_enum!(AnnotationSeverity, NarrationField::Severity, { Info => "info", Should => "should", Must => "must" });
word_enum!(AnnotationStatus, NarrationField::Status, { Open => "open", Resolved => "resolved", Dismissed => "dismissed" });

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

/// The piece of narration a refusal is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NarrationField {
    Description,
    Annotation,
    Author,
    Kind,
    Severity,
    Status,
}

impl NarrationField {
    /// What `NarrationLimits` counts the field's length in.
    pub fn unit(self) -> &'static str {
        match self {
            Self::Author => "characters",
            _ => "bytes",
        }
    }

    /// Text spans lines; an author is one line.
    fn allows_line_breaks(self) -> bool {
        !matches!(self, Self::Author)
    }
}

impl fmt::Display for NarrationField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Description => "description",
            Self::Annotation => "annotation",
            Self::Author => "author",
            Self::Kind => "annotation kind",
            Self::Severity => "annotation severity",
            Self::Status => "annotation status",
        })
    }
}

/// Fails unless `text` is usable narration whatever the limits: not blank, and free of control
/// characters (newline and tab excepted, except in an author). Applied to what an agent sends and
/// to what a stored record claims, so a record from outside is held to the same content rules.
pub(crate) fn check_content(field: NarrationField, text: &str) -> Result<(), Error> {
    if text.trim().is_empty() {
        return Err(Error::EmptyNarrationText { field });
    }
    let allowed = |c: char| field.allows_line_breaks() && matches!(c, '\n' | '\t');
    if let Some(character) = text.chars().find(|&c| c.is_control() && !allowed(c)) {
        return Err(Error::NarrationControlChar { field, character });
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
            status_by: None,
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
    fn test_word_enums_round_trip_and_refuse_bad_words() {
        for kind in [
            AnnotationKind::Gap,
            AnnotationKind::Risk,
            AnnotationKind::Question,
            AnnotationKind::Decision,
            AnnotationKind::Note,
        ] {
            assert_eq!(kind.to_string().parse::<AnnotationKind>().expect("parse"), kind);
        }
        for severity in [AnnotationSeverity::Info, AnnotationSeverity::Should, AnnotationSeverity::Must] {
            assert_eq!(severity.to_string().parse::<AnnotationSeverity>().expect("parse"), severity);
        }
        for status in [AnnotationStatus::Open, AnnotationStatus::Resolved, AnnotationStatus::Dismissed] {
            assert_eq!(status.to_string().parse::<AnnotationStatus>().expect("parse"), status);
        }
        assert!(matches!(
            "Gap".parse::<AnnotationKind>(),
            Err(Error::UnknownNarrationWord { field: NarrationField::Kind, .. })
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
