//! The wire shapes of the narration tools, defined once for every consumer: the arguments a call
//! sends, the replies it gets back and the words they are spelled with. The server builds them
//! (`tools`, `render`) and the CLI client reads and writes the same types, so the two cannot
//! drift apart.

use std::fmt;

use canvas_app::{AnnotationKind, AnnotationSeverity, AnnotationStatus};
use canvas_core::Id;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Declares a wire word enum with its exhaustive conversions to and from the app's enum, so a
/// variant added to the app's enum does not compile until the wire learns it.
macro_rules! word_enum {
    ($(#[$meta:meta])* $name:ident <=> $app:ident { $($variant:ident),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(rename_all = "lowercase")]
        pub enum $name {
            $($variant),+
        }

        impl From<$app> for $name {
            fn from(app: $app) -> Self {
                match app {
                    $($app::$variant => Self::$variant),+
                }
            }
        }

        impl From<$name> for $app {
            fn from(word: $name) -> Self {
                match word {
                    $($name::$variant => Self::$variant),+
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                $app::from(*self).fmt(f)
            }
        }
    };
}

word_enum!(
    /// What an annotation is: `gap`, `risk`, `question`, `decision` or `note`.
    KindWord <=> AnnotationKind { Gap, Risk, Question, Decision, Note }
);
word_enum!(
    /// How much an annotation matters: `must`, `should` or `info`.
    SeverityWord <=> AnnotationSeverity { Info, Should, Must }
);
word_enum!(
    /// Where an annotation stands: `open`, `resolved` or `dismissed`.
    StatusWord <=> AnnotationStatus { Open, Resolved, Dismissed }
);

/// What an annotation is about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum AnchorWire {
    /// The layer as a whole.
    Layer,
    /// One node of the base or of the layer's branch.
    Node {
        /// Id of the node.
        id: String,
    },
    /// One edge of the base or of the layer's branch.
    Edge {
        /// Id of the edge.
        id: String,
    },
}

impl fmt::Display for AnchorWire {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Layer => f.write_str("layer"),
            Self::Node { id } => write!(f, "node:{id}"),
            Self::Edge { id } => write!(f, "edge:{id}"),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetLayerDescriptionArgs {
    /// Layer to describe; defaults to the active layer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    /// Plain text saying what the layer is doing; replaces the previous description.
    pub text: String,
    /// Who is writing; defaults to the MCP client's name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AnnotateArgs {
    /// Layer to annotate; defaults to the active layer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    /// What the annotation is about.
    pub anchor: AnchorWire,
    pub kind: KindWord,
    pub severity: SeverityWord,
    /// Plain text of the remark.
    pub text: String,
    /// Who is writing; defaults to the MCP client's name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListAnnotationsArgs {
    /// Layer to read; defaults to the active layer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    /// Only annotations in this status; omit for all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<StatusWord>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolveAnnotationArgs {
    /// Layer holding the annotation; defaults to the active layer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    /// Id of the annotation, as returned by `annotate` or `list_annotations`.
    pub id: String,
    /// New status: `resolved`, `dismissed`, or `open` to reopen.
    pub status: StatusWord,
    /// Who is changing the status; defaults to the MCP client's name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

/// A layer's description as `set_layer_description` and `list_annotations` return it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DescriptionReply {
    pub text: String,
    pub author: String,
    pub updated_at: u64,
    pub stale: bool,
}

/// What `set_layer_description` returns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DescribeReply {
    pub layer: String,
    pub description: Option<DescriptionReply>,
}

/// An annotation as `annotate`, `resolve_annotation` and `list_annotations` return it;
/// `orphaned` comes only with a listing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnnotationReply {
    pub id: Id,
    pub anchor: AnchorWire,
    pub kind: KindWord,
    pub severity: SeverityWord,
    pub status: StatusWord,
    pub status_by: Option<String>,
    pub text: String,
    pub author: String,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orphaned: Option<bool>,
}

/// What `list_annotations` returns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListReply {
    pub layer: String,
    pub description: Option<DescriptionReply>,
    pub annotations: Vec<AnnotationReply>,
}
