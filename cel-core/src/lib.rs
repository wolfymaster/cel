//! Pure core of cel, the layered architecture map: model, ops, diff, compose and the on-disk
//! format. No I/O, clock or randomness; callers own all three.
//!
//! Layer ordering: layers are applied in the order the caller passes them, and later layers win
//! element values. Which elements conflict does not depend on that order; what the merged model
//! holds does. The caller owns the order.

mod adr;
mod check;
mod codebase;
mod diff_ops;
mod error;
mod ids;
mod layers;
mod lifecycle;
mod manifest;
mod mention;
mod ops;
mod packs;
mod plan;
mod release;
mod rules;
mod schema;
mod schemas;
mod serialize;
mod statechart;

pub use adr::{
    ADR_KIND, Adr, AdrStatus, NewAdr, PROP_DECIDED, PROP_STATUS, RELATES_EDGE, RecordedStatus, SUPERSEDES_EDGE,
    adr_history, adrs, current_adrs,
};
pub use check::{
    CONSTRAINS_EDGE, Finding, INVARIANT_KIND, PROP_CHECK, PROP_SEVERITY, PROP_SOURCE, PROP_SOURCE_CODEBASE, Rule,
    SEVERITY_MUST, SEVERITY_SHOULD, Severity, check, check_rule_codebases,
};
pub use codebase::{
    CodeScope, Codebase, add_codebase, has_url_password, name_codebase, validate_codebases, validate_repo_url,
};
pub use diff_ops::diff_to_ops;
pub use error::{ApplyError, Error};
pub use ids::{Clock, Entropy, IdGenerator};
pub use layers::{
    Change, ChangeKind, Composed, Diff, Layer, Merged, Touch, Touched, compose, diff, materialize, merge,
};
pub use lifecycle::{Facts, Guard, LifecycleEvent, LifecycleState};
pub use manifest::{
    AreaDef, Conventions, DEFAULT_ID_SEPARATOR, DEFAULT_MAX_CHILDREN, DEFAULT_MIN_CHILDREN, EdgeKindDef,
    ExtractSettings, FORMAT_VERSION_V1, FORMAT_VERSION_V2, FormatVersion, IdRules, LevelDef, Manifest, NodeKindDef,
    Project, Shape, Vocabulary, VocabularyList, slug_id,
};
pub use mention::{Mention, Piece, pieces};
pub use ops::{Op, apply_op, apply_ops, apply_raw_ops};
pub use packs::{PACK_FORMAT, PackDef, PackPin, PackVersion};
pub use plan::{
    Author, COMPLETE_ID, DecisionOption, LayerLink, MAX_MESSAGE_CHARS, MAX_MESSAGES, MAX_OPTIONS, MAX_PLAN_EDGES,
    MAX_PLAN_NAME_LEN, MAX_PLAN_NODE_ID_LEN, MAX_PLAN_NODES, MAX_REF_CHARS, MAX_REFS_PER_NODE, MAX_TEXT_CHARS,
    MAX_TITLE_CHARS, MIN_OPTIONS, NewMessage, Plan, PlanEdge, PlanError, PlanMessage, PlanNode, PlanNodeId,
    PlanNodeKind, PlanOp, PlanRef, PlanStatus, START_ID, Topic, validate_plan_name,
};
pub use release::{MAX_RELEASE_NEEDS, PlanFacts, Release, ReleaseError, ReleaseNeed, ReleaseOp, ReleaseStatus};
pub use rules::{
    CHECK_MANUAL, CHECK_RULE_PREFIX, Check, Clause, EngineId, NewRule, PackName, RULE_FORMAT, RuleDef, RuleName,
    RuleSeverity, RuleSpec, UNKNOWN_NODE_VIOLATION, UNKNOWN_RULE_VIOLATION,
};
pub use schema::{
    CodeRef, Edge, EdgePatch, Element, Id, Issue, Kind, MAX_ID_LEN, Model, Node, NodePatch, Ref, STATECHART_KIND,
};
pub use schemas::format_schemas;
pub use serialize::{
    Cel, GUIDE_PATH, Loaded, MANIFEST_PATH, RULES_PATH, Warning, canonical, deserialize, deserialize_cel, element_path,
    serialize, serialize_cel,
};
pub use statechart::{
    Canonical, ChartDiff, Delta, FlatState, FlatTransition, Modified, State, StateField, StateKind, Statechart,
    Transition, TransitionField, Trigger, diff_canonical, diff_charts, spec_skeleton,
};
