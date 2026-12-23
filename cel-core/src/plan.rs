//! Plans: ephemeral, agent-authored workflow graphs.
//!
//! A plan is a planning canvas, not system state: a DAG of steps that runs from a fixed `start` node
//! to a fixed `complete` node. Every edit goes through [`Plan::apply`], which takes a batch of
//! [`PlanOp`]s and either returns the new, fully validated plan or refuses the whole batch.
//!
//! Adding a task takes a batch, because a task is only valid once it lies on a path from `start`
//! to `complete`: `add_node` followed by two `add_edge` ops (and a `remove_edge` of the edge it
//! splits) is one batch.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::manifest::is_slug;
use crate::schema::Id;

/// Longest plan name, in bytes.
pub const MAX_PLAN_NAME_LEN: usize = 100;
/// Longest node id, in bytes.
pub const MAX_PLAN_NODE_ID_LEN: usize = 64;
/// Most nodes a plan holds, `start` and `complete` included.
pub const MAX_PLAN_NODES: usize = 200;
/// Most edges a plan holds.
pub const MAX_PLAN_EDGES: usize = 1000;
/// Most file references on one node.
/// A decision offers between these many options.
pub const MIN_OPTIONS: usize = 2;
pub const MAX_OPTIONS: usize = 8;
pub const MAX_REFS_PER_NODE: usize = 32;
/// Longest title, in characters (plan and node titles).
pub const MAX_TITLE_CHARS: usize = 200;
/// Longest notes or description text, in characters.
/// A chat holds at most this many messages, so a plan file stays small.
pub const MAX_MESSAGES: usize = 200;
pub const MAX_MESSAGE_CHARS: usize = 2000;
pub const MAX_TEXT_CHARS: usize = 8000;
/// Longest reference path, symbol or note, in characters.
pub const MAX_REF_CHARS: usize = 500;

/// Id of the node every plan starts from.
pub const START_ID: &str = "start";
/// Id of the node every plan ends at.
pub const COMPLETE_ID: &str = "complete";

/// Checks a plan name: 1 to 100 characters of `[A-Za-z0-9._-]`, starting with a letter or digit,
/// without `..`. Stricter than a layer name (no `/`) because plans are stored one file per name.
pub fn validate_plan_name(name: &str) -> Result<(), PlanError> {
    let invalid = |reason: &'static str| Err(PlanError::InvalidName { name: name.to_owned(), reason });
    if name.is_empty() || name.len() > MAX_PLAN_NAME_LEN {
        return invalid("must be 1 to 100 characters");
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        return invalid("only letters, digits, '.', '_' and '-' are allowed");
    }
    if !name.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return invalid("must start with a letter or digit");
    }
    if name.contains("..") || name.ends_with('.') {
        return invalid("must not contain '..' or end with '.'");
    }
    Ok(())
}

/// The id of a plan node: a slug of 1 to 64 characters of `[a-z0-9-]`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PlanNodeId(String);

impl PlanNodeId {
    /// Fails with `InvalidNodeId` unless `raw` is a slug.
    pub fn new(raw: impl Into<String>) -> Result<Self, PlanError> {
        let raw = raw.into();
        let valid = !raw.is_empty()
            && raw.len() <= MAX_PLAN_NODE_ID_LEN
            && raw.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if valid { Ok(Self(raw)) } else { Err(PlanError::InvalidNodeId(raw)) }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn fixed(raw: &str) -> Self {
        Self(raw.to_owned())
    }
}

impl TryFrom<String> for PlanNodeId {
    type Error = PlanError;

    fn try_from(raw: String) -> Result<Self, PlanError> {
        Self::new(raw)
    }
}

impl From<PlanNodeId> for String {
    fn from(id: PlanNodeId) -> Self {
        id.0
    }
}

impl fmt::Display for PlanNodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl JsonSchema for PlanNodeId {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("PlanNodeId")
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({ "type": "string", "pattern": "^[a-z0-9-]{1,64}$", "maxLength": MAX_PLAN_NODE_ID_LEN })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanNodeKind {
    Start,
    Task,
    /// A question with options. Each option leads on through its own branch; taking the decision
    /// (`decide`) keeps one branch and skips the steps only the others lead to.
    Decision,
    Complete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    Proposed,
    InProgress,
    Done,
    Blocked,
    /// Left out by a decision that went another way. Counts as satisfied for the steps after it
    /// and is not counted in progress. Only `decide` sets it.
    Skipped,
}

impl fmt::Display for PlanStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Proposed => "proposed",
            Self::InProgress => "in_progress",
            Self::Done => "done",
            Self::Blocked => "blocked",
            Self::Skipped => "skipped",
        })
    }
}

/// A pointer at a file, optionally a symbol in it, that a step touches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlanRef {
    /// Which of the project's codebases the path is in, by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codebase: Option<String>,
    /// Repository-relative path (relative to the codebase's folder when it has one): not absolute,
    /// no `..` segment.
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Ties a plan node to a node on a layer. The layer name is checked by the app (it owns layer
/// names); the plan only stores it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LayerLink {
    pub layer: String,
    pub node: Id,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlanNode {
    pub id: PlanNodeId,
    pub kind: PlanNodeKind,
    pub title: String,
    pub status: PlanStatus,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub refs: Vec<PlanRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer_link: Option<LayerLink>,
    /// Ids of the architecture decision records this step follows or produced. Like a layer link,
    /// the plan only stores them; the records live in the model.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adrs: Vec<Id>,
    /// Name of a plan holding this task's inner stages. The app owns the checks that need other
    /// plans (it exists, no cycle, one parent, done only once it is complete); the plan stores
    /// the name and checks only that it is a plan name other than its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_plan: Option<String>,
    /// What the agent needs from the person before this node can go on. Present exactly while the
    /// node is `blocked` through a `block` op.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker: Option<String>,
    /// The ways a `decision` can go, as offered by whoever raised it; empty for other kinds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<DecisionOption>,
    /// The option taken, once the decision is done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<PlanNodeId>,
}

/// Who wrote a [`PlanMessage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Author {
    User,
    Agent,
}

/// One line of a plan's chat between the person watching it and the agent working it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlanMessage {
    /// 1, 2, 3, ... in posting order: the key the agent's read mark counts against.
    pub id: u64,
    pub author: Author,
    /// The node the message is about, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<PlanNodeId>,
    pub text: String,
    /// The question that was open on `node` when the person replied. Answering clears it from the
    /// node, so the reply keeps it for an agent that reads the answer later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    /// Unix milliseconds, taken from the app's clock when the message was posted.
    pub at: u64,
}

/// One way a decision can go. The id names the branch: the edges that leave the decision for this
/// option carry it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DecisionOption {
    pub id: PlanNodeId,
    pub label: String,
    /// What choosing it means, when the label does not say.
    #[serde(default)]
    pub description: String,
}

/// `from` must finish before `to` can start.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlanEdge {
    pub from: PlanNodeId,
    pub to: PlanNodeId,
    /// For an edge that leaves a decision: the option whose branch it belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option: Option<PlanNodeId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Plan {
    pub name: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// In insertion order, `start` first.
    pub nodes: Vec<PlanNode>,
    /// In insertion order.
    pub edges: Vec<PlanEdge>,
    /// The chat about this plan, oldest first. Written through [`Plan::post`], never through ops.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<PlanMessage>,
    /// The release this plan ships with. Only a top-level plan names one: a plan nested under a
    /// step of another plan ships with that plan's release. The app owns the checks that need
    /// other records (the release exists and has not shipped, the plan is top level).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    /// Id of the last message the agent has read; 0 before it reads any.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub agent_read: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// One edit of a plan. A batch of these goes through [`Plan::apply`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PlanOp {
    /// Adds a `task` node in status `proposed`. The batch must also connect it with `add_edge`.
    AddNode {
        id: PlanNodeId,
        title: String,
        #[serde(default)]
        notes: String,
    },
    /// Adds a `decision` node in status `proposed`: `question` is its title and `options` (two to
    /// eight) are the ways it can go. Connect it into the plan with `add_edge` for what comes
    /// before it and `add_branch` for what each option leads to.
    AddDecision {
        id: PlanNodeId,
        question: String,
        #[serde(default)]
        notes: String,
        options: Vec<DecisionOption>,
    },
    /// Connects the decision to `to` as part of the branch of `option`.
    AddBranch {
        decision: PlanNodeId,
        option: PlanNodeId,
        to: PlanNodeId,
    },
    /// Takes the decision: marks it done with `option` as the way it went, and skips the steps that
    /// only the other options lead to. Needs every predecessor done.
    Decide {
        id: PlanNodeId,
        option: PlanNodeId,
    },
    /// Changes the title and/or notes of any node; omitted fields stay.
    UpdateNode {
        id: PlanNodeId,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        notes: Option<String>,
    },
    /// Removes a `task` that is `proposed` or `blocked`, with its edges; the batch must reconnect
    /// whatever it leaves dangling.
    RemoveNode {
        id: PlanNodeId,
    },
    AddEdge {
        from: PlanNodeId,
        to: PlanNodeId,
    },
    RemoveEdge {
        from: PlanNodeId,
        to: PlanNodeId,
    },
    /// Blocks a `proposed` or `in_progress` node on something only the person can supply. The
    /// question is shown at the top of the plans page; the person's reply in the chat moves the node
    /// back to `proposed`.
    Block {
        id: PlanNodeId,
        question: String,
    },
    /// Moves a node along the status guards documented on [`Plan::apply`].
    SetStatus {
        id: PlanNodeId,
        status: PlanStatus,
    },
    AddRef {
        id: PlanNodeId,
        #[serde(rename = "ref")]
        reference: PlanRef,
    },
    /// Links the node to a layer node, or unlinks it with `null`.
    LinkLayer {
        id: PlanNodeId,
        link: Option<LayerLink>,
    },
    /// Notes that the node follows, or led to, the architecture decision record `adr`.
    LinkAdr {
        id: PlanNodeId,
        adr: Id,
    },
    UnlinkAdr {
        id: PlanNodeId,
        adr: Id,
    },
    SetDescription {
        description: String,
    },
    /// Moves the plan into a release, or out of any with `null`.
    SetRelease {
        release: Option<String>,
    },
    /// Links a `task` to the plan holding its inner stages, or unlinks it with `null`.
    LinkPlan {
        id: PlanNodeId,
        plan: Option<String>,
    },
}

/// Every way a plan or an edit of it is refused.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum PlanError {
    #[error("invalid plan name {name:?}: {reason}")]
    InvalidName { name: String, reason: &'static str },
    #[error("invalid plan node id {0:?}: expected 1 to 64 characters of [a-z0-9-]")]
    InvalidNodeId(String),
    #[error("{field} is invalid: {reason}")]
    InvalidText { field: &'static str, reason: &'static str },
    #[error("{field} is longer than {limit} characters")]
    TextTooLong { field: &'static str, limit: usize },
    #[error("invalid reference path {path:?}: {reason}")]
    InvalidRefPath { path: String, reason: &'static str },
    #[error("a plan holds at most {limit} {what}")]
    TooMany { what: &'static str, limit: usize },
    #[error("unknown plan node {0}")]
    UnknownNode(PlanNodeId),
    #[error("plan node {0} already exists")]
    DuplicateNode(PlanNodeId),
    #[error("edge {from} -> {to} already exists")]
    DuplicateEdge { from: PlanNodeId, to: PlanNodeId },
    #[error("no edge {from} -> {to}")]
    UnknownEdge { from: PlanNodeId, to: PlanNodeId },
    #[error("edge {from} -> {to} names an unknown node")]
    DanglingEdge { from: PlanNodeId, to: PlanNodeId },
    #[error("edge {0} -> {0} loops onto itself")]
    SelfLoop(PlanNodeId),
    #[error("the plan has a cycle")]
    Cycle,
    #[error("a plan needs exactly one {kind:?} node, found {count}")]
    WrongFixedCount { kind: PlanNodeKind, count: usize },
    #[error("the {kind:?} node must have id {expected:?}, found {found}")]
    WrongFixedId { kind: PlanNodeKind, expected: &'static str, found: PlanNodeId },
    #[error("no edge may enter start")]
    EdgeIntoStart,
    #[error("no edge may leave complete")]
    EdgeOutOfComplete,
    #[error("node {0} is not on a path from start to complete")]
    OffPath(PlanNodeId),
    #[error("node {0} is start or complete and cannot be removed or given another kind")]
    FixedNode(PlanNodeId),
    #[error("node {node} is {status} and cannot be removed")]
    NodeBusy { node: PlanNodeId, status: PlanStatus },
    #[error("node {0} is start or complete and cannot have a child plan")]
    ChildPlanOnFixedNode(PlanNodeId),
    #[error("plan {0} cannot be its own child plan")]
    ChildPlanIsSelf(String),
    #[error("node {0} cannot be set blocked without a question: use the block op")]
    BlockerRequired(PlanNodeId),
    #[error("node {0} holds a blocker but is not blocked")]
    StrayBlocker(PlanNodeId),
    #[error("message {0}")]
    InvalidMessage(&'static str),
    #[error("message refers to unknown node {0}")]
    MessageNode(PlanNodeId),
    #[error("node {0} is a decision: take it with the decide op")]
    DecideRequired(PlanNodeId),
    #[error("node {0} is not a decision")]
    NotADecision(PlanNodeId),
    #[error("decision {node} has no option {option}")]
    UnknownOption { node: PlanNodeId, option: PlanNodeId },
    #[error("decision {0} has been taken")]
    DecisionTaken(PlanNodeId),
    #[error("decision {node} is invalid: {reason}")]
    InvalidDecision { node: PlanNodeId, reason: &'static str },
    #[error("edge {from} -> {to} is invalid: {reason}")]
    InvalidBranch { from: PlanNodeId, to: PlanNodeId, reason: &'static str },
    #[error("start is always done")]
    StartIsDone,
    #[error("node {node} cannot go from {from} to {to}")]
    InvalidTransition { node: PlanNodeId, from: PlanStatus, to: PlanStatus },
    #[error("node {node} cannot be {status} while {pending} before it is not done")]
    PredecessorNotDone { node: PlanNodeId, status: PlanStatus, pending: PlanNodeId },
}

impl PlanNode {
    fn fixed(id: &str, kind: PlanNodeKind, title: &str, status: PlanStatus) -> Self {
        Self {
            id: PlanNodeId::fixed(id),
            kind,
            title: title.to_owned(),
            status,
            notes: String::new(),
            refs: Vec::new(),
            layer_link: None,
            adrs: Vec::new(),
            child_plan: None,
            blocker: None,
            options: Vec::new(),
            decision: None,
        }
    }
}

fn check_text(field: &'static str, text: &str, limit: usize, multiline: bool) -> Result<(), PlanError> {
    if text.chars().count() > limit {
        return Err(PlanError::TextTooLong { field, limit });
    }
    let bad = |c: char| c.is_control() && !(multiline && matches!(c, '\n' | '\t'));
    if text.chars().any(bad) {
        return Err(PlanError::InvalidText { field, reason: "contains a control character" });
    }
    Ok(())
}

fn check_ref(reference: &PlanRef) -> Result<(), PlanError> {
    let path = &reference.path;
    let invalid = |reason: &'static str| Err(PlanError::InvalidRefPath { path: path.clone(), reason });
    if path.trim().is_empty() {
        return invalid("must not be empty");
    }
    if path.chars().any(char::is_control) {
        return invalid("contains a control character");
    }
    let drive_letter = path.as_bytes().get(1) == Some(&b':') && path.as_bytes()[0].is_ascii_alphabetic();
    if path.starts_with('/') || path.starts_with('\\') || drive_letter {
        return invalid("must be relative");
    }
    if path.split(['/', '\\']).any(|segment| segment == "..") {
        return invalid("must not contain a '..' segment");
    }
    if path.chars().count() > MAX_REF_CHARS {
        return Err(PlanError::TextTooLong { field: "ref path", limit: MAX_REF_CHARS });
    }
    if reference.codebase.as_deref().is_some_and(|name| !is_slug(name)) {
        return Err(PlanError::InvalidText {
            field: "ref codebase",
            reason: "must be lowercase letters, digits and '-'",
        });
    }
    if let Some(symbol) = &reference.symbol {
        check_text("ref symbol", symbol, MAX_REF_CHARS, false)?;
    }
    if let Some(note) = &reference.note {
        check_text("ref note", note, MAX_REF_CHARS, false)?;
    }
    Ok(())
}

impl Plan {
    /// A plan with `start` (done) joined to `complete` (proposed). Fails when the name or title
    /// does not validate.
    pub fn new(name: &str, title: &str) -> Result<Self, PlanError> {
        let plan = Self {
            name: name.to_owned(),
            title: title.to_owned(),
            description: String::new(),
            nodes: vec![
                PlanNode::fixed(START_ID, PlanNodeKind::Start, "Start", PlanStatus::Done),
                PlanNode::fixed(COMPLETE_ID, PlanNodeKind::Complete, "Complete", PlanStatus::Proposed),
            ],
            edges: vec![PlanEdge {
                from: PlanNodeId::fixed(START_ID),
                to: PlanNodeId::fixed(COMPLETE_ID),
                option: None,
            }],
            release: None,
            messages: Vec::new(),
            agent_read: 0,
        };
        plan.validate()?;
        Ok(plan)
    }

    pub fn node(&self, id: &PlanNodeId) -> Option<&PlanNode> {
        self.nodes.iter().find(|node| &node.id == id)
    }

    fn node_mut(&mut self, id: &PlanNodeId) -> Result<&mut PlanNode, PlanError> {
        self.nodes.iter_mut().find(|node| &node.id == id).ok_or_else(|| PlanError::UnknownNode(id.clone()))
    }

    fn predecessors<'a>(&'a self, id: &'a PlanNodeId) -> impl Iterator<Item = &'a PlanNode> {
        self.edges.iter().filter(move |edge| &edge.to == id).filter_map(|edge| self.node(&edge.from))
    }

    fn first_pending_predecessor<'a>(&'a self, id: &'a PlanNodeId) -> Option<&'a PlanNode> {
        self.predecessors(id).find(|pred| !matches!(pred.status, PlanStatus::Done | PlanStatus::Skipped))
    }

    /// The frontier: nodes that are `proposed` with every predecessor `done`, so work on them may
    /// begin now.
    pub fn ready(&self) -> Vec<&PlanNode> {
        self.nodes
            .iter()
            .filter(|node| node.status == PlanStatus::Proposed && self.first_pending_predecessor(&node.id).is_none())
            .collect()
    }

    /// `(done, total)` over the task nodes; `start` and `complete` are not counted.
    pub fn progress(&self) -> (usize, usize) {
        let tasks =
            || self.nodes.iter().filter(|node| node.kind == PlanNodeKind::Task && node.status != PlanStatus::Skipped);
        (tasks().filter(|node| node.status == PlanStatus::Done).count(), tasks().count())
    }

    /// Whether `complete` is done.
    pub fn is_complete(&self) -> bool {
        self.nodes.iter().any(|node| node.kind == PlanNodeKind::Complete && node.status == PlanStatus::Done)
    }

    /// Applies `ops` in order to a copy and validates the result: the new plan, or the first
    /// refusal and no change at all.
    ///
    /// Status guards: a task goes `proposed -> in_progress` (and `blocked -> in_progress`) only
    /// when every predecessor is done; `in_progress -> done` is the only way to `done` for a
    /// task; `complete` goes `proposed -> done` when every predecessor is done; `proposed` and
    /// `in_progress` may become `blocked`, and `blocked` goes back to `proposed`. `done` is final
    /// and `start` is always done.
    pub fn apply(&self, ops: &[PlanOp]) -> Result<Plan, PlanError> {
        let mut next = self.clone();
        for op in ops {
            next.apply_one(op)?;
        }
        next.validate()?;
        Ok(next)
    }

    fn apply_one(&mut self, op: &PlanOp) -> Result<(), PlanError> {
        match op {
            PlanOp::AddNode { id, title, notes } => {
                if self.node(id).is_some() {
                    return Err(PlanError::DuplicateNode(id.clone()));
                }
                self.nodes.push(PlanNode {
                    id: id.clone(),
                    kind: PlanNodeKind::Task,
                    title: title.clone(),
                    status: PlanStatus::Proposed,
                    notes: notes.clone(),
                    refs: Vec::new(),
                    layer_link: None,
                    adrs: Vec::new(),
                    child_plan: None,
                    blocker: None,
                    options: Vec::new(),
                    decision: None,
                });
            }
            PlanOp::UpdateNode { id, title, notes } => {
                let node = self.node_mut(id)?;
                if let Some(title) = title {
                    node.title = title.clone();
                }
                if let Some(notes) = notes {
                    node.notes = notes.clone();
                }
            }
            PlanOp::RemoveNode { id } => {
                let node = self.node(id).ok_or_else(|| PlanError::UnknownNode(id.clone()))?;
                if matches!(node.kind, PlanNodeKind::Start | PlanNodeKind::Complete) {
                    return Err(PlanError::FixedNode(id.clone()));
                }
                if matches!(node.status, PlanStatus::InProgress | PlanStatus::Done) {
                    return Err(PlanError::NodeBusy { node: id.clone(), status: node.status });
                }
                self.nodes.retain(|node| &node.id != id);
                self.edges.retain(|edge| &edge.from != id && &edge.to != id);
            }
            PlanOp::AddDecision { id, question, notes, options } => {
                if self.node(id).is_some() {
                    return Err(PlanError::DuplicateNode(id.clone()));
                }
                self.nodes.push(PlanNode {
                    id: id.clone(),
                    kind: PlanNodeKind::Decision,
                    title: question.clone(),
                    status: PlanStatus::Proposed,
                    notes: notes.clone(),
                    refs: Vec::new(),
                    layer_link: None,
                    adrs: Vec::new(),
                    child_plan: None,
                    blocker: None,
                    options: options.clone(),
                    decision: None,
                });
            }
            PlanOp::AddBranch { decision, option, to } => {
                if self.edges.iter().any(|edge| &edge.from == decision && &edge.to == to) {
                    return Err(PlanError::DuplicateEdge { from: decision.clone(), to: to.clone() });
                }
                self.edges.push(PlanEdge { from: decision.clone(), to: to.clone(), option: Some(option.clone()) });
            }
            PlanOp::Decide { id, option } => self.decide(id, option)?,
            PlanOp::AddEdge { from, to } => {
                if self.edges.iter().any(|edge| &edge.from == from && &edge.to == to) {
                    return Err(PlanError::DuplicateEdge { from: from.clone(), to: to.clone() });
                }
                self.edges.push(PlanEdge { from: from.clone(), to: to.clone(), option: None });
            }
            PlanOp::RemoveEdge { from, to } => {
                let before = self.edges.len();
                self.edges.retain(|edge| !(&edge.from == from && &edge.to == to));
                if self.edges.len() == before {
                    return Err(PlanError::UnknownEdge { from: from.clone(), to: to.clone() });
                }
            }
            PlanOp::Block { id, question } => {
                if question.trim().is_empty() {
                    return Err(PlanError::InvalidText { field: "blocker question", reason: "must not be empty" });
                }
                check_text("blocker question", question, MAX_TEXT_CHARS, true)?;
                self.set_status(id, PlanStatus::Blocked)?;
                self.node_mut(id)?.blocker = Some(question.clone());
            }
            PlanOp::SetStatus { id, status } => {
                self.set_status(id, *status)?;
                if *status == PlanStatus::Blocked {
                    // `apply` works on a copy, so the refused edit leaves no trace.
                    return Err(PlanError::BlockerRequired(id.clone()));
                }
            }
            PlanOp::AddRef { id, reference } => self.node_mut(id)?.refs.push(reference.clone()),
            PlanOp::LinkLayer { id, link } => self.node_mut(id)?.layer_link = link.clone(),
            PlanOp::LinkAdr { id, adr } => {
                let adrs = &mut self.node_mut(id)?.adrs;
                if !adrs.contains(adr) {
                    adrs.push(adr.clone());
                }
            }
            PlanOp::UnlinkAdr { id, adr } => self.node_mut(id)?.adrs.retain(|linked| linked != adr),
            PlanOp::SetDescription { description } => self.description = description.clone(),
            PlanOp::SetRelease { release } => {
                if let Some(release) = release {
                    validate_plan_name(release)?;
                }
                self.release.clone_from(release);
            }
            PlanOp::LinkPlan { id, plan } => {
                if let Some(plan) = plan {
                    validate_plan_name(plan)?;
                }
                self.node_mut(id)?.child_plan = plan.clone();
            }
        }
        Ok(())
    }

    /// Marks the decision `id` taken as `option`, then skips every proposed step that has no live
    /// way in left: a way in is live unless it comes from a skipped step or from the decision by
    /// an option not taken. Steps that already started stay where they are.
    fn decide(&mut self, id: &PlanNodeId, option: &PlanNodeId) -> Result<(), PlanError> {
        let node = self.node(id).ok_or_else(|| PlanError::UnknownNode(id.clone()))?;
        if node.kind != PlanNodeKind::Decision {
            return Err(PlanError::NotADecision(id.clone()));
        }
        if node.status == PlanStatus::Done {
            return Err(PlanError::DecisionTaken(id.clone()));
        }
        if !node.options.iter().any(|o| &o.id == option) {
            return Err(PlanError::UnknownOption { node: id.clone(), option: option.clone() });
        }
        if let Some(pending) = self.first_pending_predecessor(id) {
            return Err(PlanError::PredecessorNotDone {
                node: id.clone(),
                status: PlanStatus::Done,
                pending: pending.id.clone(),
            });
        }
        let node = self.node_mut(id)?;
        node.status = PlanStatus::Done;
        node.blocker = None;
        node.decision = Some(option.clone());
        loop {
            let skip: Vec<PlanNodeId> = self
                .nodes
                .iter()
                .filter(|n| n.status == PlanStatus::Proposed && n.kind != PlanNodeKind::Complete)
                .filter(|n| {
                    let mut ways_in = self.edges.iter().filter(|e| e.to == n.id).peekable();
                    ways_in.peek().is_some() && ways_in.all(|e| self.way_in_is_dead(e))
                })
                .map(|n| n.id.clone())
                .collect();
            if skip.is_empty() {
                return Ok(());
            }
            for id in skip {
                self.node_mut(&id)?.status = PlanStatus::Skipped;
            }
        }
    }

    fn way_in_is_dead(&self, edge: &PlanEdge) -> bool {
        match self.node(&edge.from) {
            Some(from) if from.status == PlanStatus::Skipped => true,
            Some(from) if from.kind == PlanNodeKind::Decision && from.status == PlanStatus::Done => {
                edge.option != from.decision
            }
            _ => false,
        }
    }

    fn set_status(&mut self, id: &PlanNodeId, to: PlanStatus) -> Result<(), PlanError> {
        let node = self.node(id).ok_or_else(|| PlanError::UnknownNode(id.clone()))?;
        let (kind, from) = (node.kind, node.status);
        if kind == PlanNodeKind::Start {
            return Err(PlanError::StartIsDone);
        }
        if kind == PlanNodeKind::Decision && to == PlanStatus::Done {
            return Err(PlanError::DecideRequired(id.clone()));
        }
        let invalid = || Err(PlanError::InvalidTransition { node: id.clone(), from, to });
        let needs_done_predecessors = match (kind, from, to) {
            (
                PlanNodeKind::Task | PlanNodeKind::Decision,
                PlanStatus::Proposed | PlanStatus::Blocked,
                PlanStatus::InProgress,
            )
            | (PlanNodeKind::Complete, PlanStatus::Proposed, PlanStatus::Done) => true,
            (PlanNodeKind::Task, PlanStatus::InProgress, PlanStatus::Done)
            | (_, PlanStatus::Proposed | PlanStatus::InProgress, PlanStatus::Blocked)
            | (_, PlanStatus::Blocked, PlanStatus::Proposed) => false,
            _ => return invalid(),
        };
        if needs_done_predecessors && let Some(pending) = self.first_pending_predecessor(id) {
            return Err(PlanError::PredecessorNotDone { node: id.clone(), status: to, pending: pending.id.clone() });
        }
        let node = self.node_mut(id)?;
        node.status = to;
        if to != PlanStatus::Blocked {
            node.blocker = None;
        }
        Ok(())
    }

    /// The nodes waiting on the person, in plan order.
    pub fn blocked(&self) -> Vec<&PlanNode> {
        self.nodes.iter().filter(|node| node.status == PlanStatus::Blocked).collect()
    }

    /// The plan with one more chat line from `author` at `at` (unix milliseconds). Fails when the
    /// text is empty, too long or has a control character, when `node` is not in the plan, or
    /// when the chat is full.
    pub fn post(&self, author: Author, node: Option<PlanNodeId>, text: &str, at: u64) -> Result<Plan, PlanError> {
        if text.trim().is_empty() {
            return Err(PlanError::InvalidMessage("must not be empty"));
        }
        check_text("message", text, MAX_MESSAGE_CHARS, true)?;
        if let Some(node) = &node
            && self.node(node).is_none()
        {
            return Err(PlanError::MessageNode(node.clone()));
        }
        if self.messages.len() >= MAX_MESSAGES {
            return Err(PlanError::TooMany { what: "messages", limit: MAX_MESSAGES });
        }
        let id = self.messages.last().map_or(1, |last| last.id + 1);
        let mut next = self.clone();
        next.messages.push(PlanMessage { id, author, node, text: text.to_owned(), question: None, at });
        Ok(next)
    }

    /// The plan with a chat line from the person. A line about a blocked node answers its
    /// question: the node goes back to `proposed`. A blocked decision stays blocked, because only
    /// an option takes it. A line that names no node is about the one blocked node when there is
    /// exactly one. Fails like `post`.
    pub fn reply(&self, node: Option<PlanNodeId>, text: &str, at: u64) -> Result<Plan, PlanError> {
        let blocked = self.blocked();
        let node = node.or_else(|| match blocked.as_slice() {
            [only] => Some(only.id.clone()),
            _ => None,
        });
        let asked = blocked.into_iter().find(|open| Some(&open.id) == node.as_ref());
        let mut next = self.post(Author::User, node.clone(), text, at)?;
        if let Some(asked) = asked {
            if let Some(line) = next.messages.last_mut() {
                line.question = asked.blocker.clone();
            }
            if asked.kind != PlanNodeKind::Decision {
                next.set_status(&asked.id, PlanStatus::Proposed)?;
            }
        }
        Ok(next)
    }

    /// The user's messages the agent has not read yet, oldest first.
    pub fn unread_for_agent(&self) -> Vec<&PlanMessage> {
        self.messages.iter().filter(|m| m.author == Author::User && m.id > self.agent_read).collect()
    }

    /// The plan with every message up to id `up_to` counted as read by the agent. The mark never
    /// moves back, nor past the newest message, so a message still to come cannot be marked.
    pub fn read_by_agent(&self, up_to: u64) -> Plan {
        let newest = self.messages.last().map_or(0, |last| last.id);
        let mut next = self.clone();
        next.agent_read = self.agent_read.max(up_to.min(newest));
        next
    }

    /// Checks every invariant of a plan. `new` and `apply` call it; call it on a plan read from
    /// storage.
    pub fn validate(&self) -> Result<(), PlanError> {
        validate_plan_name(&self.name)?;
        if let Some(release) = &self.release {
            validate_plan_name(release)?;
        }
        check_text("plan title", &self.title, MAX_TITLE_CHARS, false)?;
        check_text("plan description", &self.description, MAX_TEXT_CHARS, true)?;
        if self.nodes.len() > MAX_PLAN_NODES {
            return Err(PlanError::TooMany { what: "nodes", limit: MAX_PLAN_NODES });
        }
        if self.edges.len() > MAX_PLAN_EDGES {
            return Err(PlanError::TooMany { what: "edges", limit: MAX_PLAN_EDGES });
        }
        self.validate_nodes()?;
        self.validate_graph()?;
        self.validate_statuses()?;
        self.validate_messages()
    }

    fn validate_messages(&self) -> Result<(), PlanError> {
        if self.messages.len() > MAX_MESSAGES {
            return Err(PlanError::TooMany { what: "messages", limit: MAX_MESSAGES });
        }
        for (index, message) in self.messages.iter().enumerate() {
            if message.id != index as u64 + 1 {
                return Err(PlanError::InvalidMessage("ids must count up from 1"));
            }
            check_text("message", &message.text, MAX_MESSAGE_CHARS, true)?;
        }
        Ok(())
    }

    /// A node that is in progress or done needs every predecessor done.
    fn validate_statuses(&self) -> Result<(), PlanError> {
        for node in &self.nodes {
            if matches!(node.status, PlanStatus::InProgress | PlanStatus::Done)
                && let Some(pending) = self.first_pending_predecessor(&node.id)
            {
                return Err(PlanError::PredecessorNotDone {
                    node: node.id.clone(),
                    status: node.status,
                    pending: pending.id.clone(),
                });
            }
        }
        Ok(())
    }

    fn check_decision_fields(&self, node: &PlanNode) -> Result<(), PlanError> {
        let invalid = |reason| Err(PlanError::InvalidDecision { node: node.id.clone(), reason });
        if node.kind != PlanNodeKind::Decision {
            return if node.options.is_empty() && node.decision.is_none() {
                Ok(())
            } else {
                invalid("only a decision has options")
            };
        }
        if !(MIN_OPTIONS..=MAX_OPTIONS).contains(&node.options.len()) {
            return invalid("needs two to eight options");
        }
        let mut seen = BTreeSet::new();
        for option in &node.options {
            if !seen.insert(&option.id) {
                return invalid("two options share an id");
            }
            if option.label.trim().is_empty() {
                return invalid("an option needs a label");
            }
            check_text("option label", &option.label, MAX_TITLE_CHARS, false)?;
            check_text("option description", &option.description, MAX_TEXT_CHARS, true)?;
        }
        match (&node.decision, node.status) {
            (Some(taken), PlanStatus::Done) if seen.contains(taken) => Ok(()),
            (None, PlanStatus::Done) => invalid("is done without an option taken"),
            (None, _) => Ok(()),
            (Some(_), _) => invalid("holds an option that is not one of its options, or is not done"),
        }
    }

    fn validate_nodes(&self) -> Result<(), PlanError> {
        let mut seen = BTreeSet::new();
        for node in &self.nodes {
            if !seen.insert(&node.id) {
                return Err(PlanError::DuplicateNode(node.id.clone()));
            }
            check_text("node title", &node.title, MAX_TITLE_CHARS, false)?;
            check_text("node notes", &node.notes, MAX_TEXT_CHARS, true)?;
            if node.adrs.len() > MAX_REFS_PER_NODE {
                return Err(PlanError::TooMany { what: "decision records on a node", limit: MAX_REFS_PER_NODE });
            }
            if node.refs.len() > MAX_REFS_PER_NODE {
                return Err(PlanError::TooMany { what: "references on a node", limit: MAX_REFS_PER_NODE });
            }
            node.refs.iter().try_for_each(check_ref)?;
            self.check_decision_fields(node)?;
            if node.blocker.is_some() && node.status != PlanStatus::Blocked {
                return Err(PlanError::StrayBlocker(node.id.clone()));
            }
            if let Some(child) = &node.child_plan {
                validate_plan_name(child)?;
                if child == &self.name {
                    return Err(PlanError::ChildPlanIsSelf(child.clone()));
                }
                if node.kind != PlanNodeKind::Task {
                    return Err(PlanError::ChildPlanOnFixedNode(node.id.clone()));
                }
            }
        }
        for (kind, id) in [(PlanNodeKind::Start, START_ID), (PlanNodeKind::Complete, COMPLETE_ID)] {
            let fixed: Vec<&PlanNode> = self.nodes.iter().filter(|node| node.kind == kind).collect();
            match fixed.as_slice() {
                [only] if only.id.as_str() == id => {}
                [only] => return Err(PlanError::WrongFixedId { kind, expected: id, found: only.id.clone() }),
                other => return Err(PlanError::WrongFixedCount { kind, count: other.len() }),
            }
        }
        if self.nodes.iter().any(|node| node.kind == PlanNodeKind::Start && node.status != PlanStatus::Done) {
            return Err(PlanError::StartIsDone);
        }
        Ok(())
    }

    /// An edge leaving a decision names one of its options, and no other edge names an option.
    fn check_branch(&self, edge: &PlanEdge) -> Result<(), PlanError> {
        let invalid = |reason| Err(PlanError::InvalidBranch { from: edge.from.clone(), to: edge.to.clone(), reason });
        let from = self.node(&edge.from).expect("the caller checked that the edge's ends exist");
        match (&edge.option, from.kind) {
            (Some(option), PlanNodeKind::Decision) if from.options.iter().any(|o| &o.id == option) => Ok(()),
            (Some(_), PlanNodeKind::Decision) => invalid("names an option the decision does not have"),
            (Some(_), _) => invalid("only an edge that leaves a decision can name an option"),
            (None, PlanNodeKind::Decision) => invalid("an edge that leaves a decision must name an option"),
            (None, _) => Ok(()),
        }
    }

    fn validate_graph(&self) -> Result<(), PlanError> {
        let ids: BTreeSet<&PlanNodeId> = self.nodes.iter().map(|node| &node.id).collect();
        let mut seen = BTreeSet::new();
        let mut forward: BTreeMap<&PlanNodeId, Vec<&PlanNodeId>> = BTreeMap::new();
        let mut backward: BTreeMap<&PlanNodeId, Vec<&PlanNodeId>> = BTreeMap::new();
        for edge in &self.edges {
            let PlanEdge { from, to, .. } = edge;
            if !ids.contains(from) || !ids.contains(to) {
                return Err(PlanError::DanglingEdge { from: from.clone(), to: to.clone() });
            }
            if from == to {
                return Err(PlanError::SelfLoop(from.clone()));
            }
            if !seen.insert((from, to)) {
                return Err(PlanError::DuplicateEdge { from: from.clone(), to: to.clone() });
            }
            if to.as_str() == START_ID {
                return Err(PlanError::EdgeIntoStart);
            }
            self.check_branch(edge)?;
            if from.as_str() == COMPLETE_ID {
                return Err(PlanError::EdgeOutOfComplete);
            }
            forward.entry(from).or_default().push(to);
            backward.entry(to).or_default().push(from);
        }
        if has_cycle(&ids, &forward) {
            return Err(PlanError::Cycle);
        }
        let start = PlanNodeId::fixed(START_ID);
        let complete = PlanNodeId::fixed(COMPLETE_ID);
        let from_start = reach(&start, &forward);
        let to_complete = reach(&complete, &backward);
        match self.nodes.iter().find(|node| !from_start.contains(&node.id) || !to_complete.contains(&node.id)) {
            Some(node) => Err(PlanError::OffPath(node.id.clone())),
            None => Ok(()),
        }
    }
}

fn reach<'a>(
    from: &'a PlanNodeId,
    adjacency: &BTreeMap<&'a PlanNodeId, Vec<&'a PlanNodeId>>,
) -> BTreeSet<&'a PlanNodeId> {
    let mut seen = BTreeSet::from([from]);
    let mut stack = vec![from];
    while let Some(id) = stack.pop() {
        for next in adjacency.get(id).into_iter().flatten() {
            if seen.insert(next) {
                stack.push(next);
            }
        }
    }
    seen
}

/// Kahn's algorithm: a cycle exists exactly when some node never reaches in-degree zero.
fn has_cycle(ids: &BTreeSet<&PlanNodeId>, forward: &BTreeMap<&PlanNodeId, Vec<&PlanNodeId>>) -> bool {
    let mut indegree: BTreeMap<&PlanNodeId, usize> = ids.iter().map(|id| (*id, 0)).collect();
    for next in forward.values().flatten() {
        *indegree.entry(next).or_default() += 1;
    }
    let mut queue: Vec<&PlanNodeId> = indegree.iter().filter(|(_, n)| **n == 0).map(|(id, _)| *id).collect();
    let mut visited = 0;
    while let Some(id) = queue.pop() {
        visited += 1;
        for next in forward.get(id).into_iter().flatten() {
            let degree = indegree.entry(next).or_default();
            *degree -= 1;
            if *degree == 0 {
                queue.push(next);
            }
        }
    }
    visited != ids.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nid(raw: &str) -> PlanNodeId {
        PlanNodeId::new(raw).expect("test ids are valid")
    }

    fn add(id: &str) -> PlanOp {
        PlanOp::AddNode { id: nid(id), title: id.to_owned(), notes: String::new() }
    }

    fn edge(from: &str, to: &str) -> PlanOp {
        PlanOp::AddEdge { from: nid(from), to: nid(to) }
    }

    fn unedge(from: &str, to: &str) -> PlanOp {
        PlanOp::RemoveEdge { from: nid(from), to: nid(to) }
    }

    fn status(id: &str, status: PlanStatus) -> PlanOp {
        PlanOp::SetStatus { id: nid(id), status }
    }

    /// start -> a -> b -> complete
    fn chain() -> Plan {
        Plan::new("p", "Plan")
            .unwrap()
            .apply(&[
                add("a"),
                add("b"),
                unedge("start", "complete"),
                edge("start", "a"),
                edge("a", "b"),
                edge("b", "complete"),
            ])
            .unwrap()
    }

    fn step(plan: &Plan, ops: &[PlanOp]) -> Plan {
        plan.apply(ops).unwrap()
    }

    #[test]
    fn test_new_plan_has_start_and_complete() {
        let plan = Plan::new("p", "Plan").unwrap();
        assert_eq!(plan.nodes.len(), 2);
        assert_eq!(plan.node(&nid("start")).unwrap().status, PlanStatus::Done);
        assert_eq!(plan.node(&nid("complete")).unwrap().status, PlanStatus::Proposed);
        assert_eq!(plan.edges, [PlanEdge { from: nid("start"), to: nid("complete"), option: None }]);
        assert_eq!(plan.ready().len(), 1);
        assert_eq!(plan.progress(), (0, 0));
    }

    #[test]
    fn test_names_and_ids_are_validated() {
        for bad in ["", "-x", "a/b", "a..b", "a b", "x.", &"a".repeat(101)] {
            assert!(matches!(Plan::new(bad, "t"), Err(PlanError::InvalidName { .. })), "{bad:?}");
        }
        for bad in ["", "A", "a_b", "a b", &"a".repeat(65)] {
            assert!(matches!(PlanNodeId::new(bad), Err(PlanError::InvalidNodeId(_))), "{bad:?}");
        }
        assert!(serde_json::from_str::<PlanNodeId>("\"Bad\"").is_err());
        assert!(Plan::new("ok.name_1-x", "t").is_ok());
    }

    #[test]
    fn test_apply_refuses_invariant_violations() {
        type Case = (&'static str, Vec<PlanOp>, fn(&PlanError) -> bool);
        let cases: Vec<Case> = vec![
            ("duplicate node", vec![add("a"), add("a")], |e| matches!(e, PlanError::DuplicateNode(_))),
            ("duplicate edge", vec![edge("start", "complete")], |e| matches!(e, PlanError::DuplicateEdge { .. })),
            ("dangling edge", vec![edge("start", "ghost")], |e| matches!(e, PlanError::DanglingEdge { .. })),
            ("self loop", vec![add("a"), edge("a", "a")], |e| matches!(e, PlanError::SelfLoop(_))),
            ("edge into start", vec![add("a"), edge("a", "start")], |e| matches!(e, PlanError::EdgeIntoStart)),
            ("edge out of complete", vec![add("a"), edge("complete", "a")], |e| {
                matches!(e, PlanError::EdgeOutOfComplete)
            }),
            (
                "cycle",
                vec![add("a"), add("b"), edge("start", "a"), edge("a", "b"), edge("b", "a"), edge("b", "complete")],
                |e| matches!(e, PlanError::Cycle),
            ),
            ("orphan node", vec![add("a")], |e| matches!(e, PlanError::OffPath(_))),
            ("dead end", vec![add("a"), edge("start", "a")], |e| matches!(e, PlanError::OffPath(_))),
            ("no path left", vec![unedge("start", "complete")], |e| matches!(e, PlanError::OffPath(_))),
            ("unknown edge", vec![unedge("start", "start")], |e| matches!(e, PlanError::UnknownEdge { .. })),
            ("remove start", vec![PlanOp::RemoveNode { id: nid("start") }], |e| matches!(e, PlanError::FixedNode(_))),
            ("remove complete", vec![PlanOp::RemoveNode { id: nid("complete") }], |e| {
                matches!(e, PlanError::FixedNode(_))
            }),
            ("unknown node", vec![PlanOp::RemoveNode { id: nid("ghost") }], |e| matches!(e, PlanError::UnknownNode(_))),
            (
                "title control char",
                vec![PlanOp::UpdateNode { id: nid("start"), title: Some("a\nb".into()), notes: None }],
                |e| matches!(e, PlanError::InvalidText { .. }),
            ),
            (
                "title too long",
                vec![PlanOp::UpdateNode { id: nid("start"), title: Some("x".repeat(201)), notes: None }],
                |e| matches!(e, PlanError::TextTooLong { .. }),
            ),
        ];
        let base = Plan::new("p", "Plan").unwrap();
        for (name, ops, expected) in cases {
            let error = base.apply(&ops).expect_err(name);
            assert!(expected(&error), "{name}: {error:?}");
        }
    }

    #[test]
    fn test_apply_is_atomic() {
        let base = Plan::new("p", "Plan").unwrap();
        let before = base.clone();
        assert!(base.apply(&[add("a"), edge("start", "a"), edge("a", "complete"), add("a")]).is_err());
        assert_eq!(base, before);
    }

    #[test]
    fn test_caps_are_enforced() {
        let mut ops = Vec::new();
        for n in 0..MAX_PLAN_NODES - 1 {
            ops.push(add(&format!("t{n}")));
            ops.push(edge("start", &format!("t{n}")));
            ops.push(edge(&format!("t{n}"), "complete"));
        }
        assert!(matches!(Plan::new("p", "t").unwrap().apply(&ops), Err(PlanError::TooMany { what: "nodes", .. })));
        let refs =
            vec![PlanRef { codebase: None, path: "a.rs".into(), symbol: None, note: None }; MAX_REFS_PER_NODE + 1];
        let mut plan = Plan::new("p", "t").unwrap();
        plan.nodes[0].refs = refs;
        assert!(matches!(plan.validate(), Err(PlanError::TooMany { .. })));
    }

    #[test]
    fn test_ref_paths_are_validated() {
        let plan = chain();
        for (path, ok) in [
            ("src/lib.rs", true),
            ("", false),
            ("  ", false),
            ("/etc/passwd", false),
            ("C:\\x", false),
            ("a/../b", false),
            ("..", false),
            ("a\0b", false),
        ] {
            let op = PlanOp::AddRef {
                id: nid("a"),
                reference: PlanRef { codebase: None, path: path.into(), symbol: None, note: None },
            };
            assert_eq!(plan.apply(&[op]).is_ok(), ok, "{path:?}");
        }
    }

    #[test]
    fn test_status_guards() {
        let plan = chain();
        let refused = |plan: &Plan, id: &str, to: PlanStatus| plan.apply(&[status(id, to)]).expect_err("refused");
        assert!(matches!(refused(&plan, "b", PlanStatus::InProgress), PlanError::PredecessorNotDone { .. }));
        assert!(matches!(refused(&plan, "a", PlanStatus::Done), PlanError::InvalidTransition { .. }));
        assert!(matches!(refused(&plan, "start", PlanStatus::Blocked), PlanError::StartIsDone));
        assert!(matches!(refused(&plan, "complete", PlanStatus::Done), PlanError::PredecessorNotDone { .. }));
        assert!(matches!(refused(&plan, "complete", PlanStatus::InProgress), PlanError::InvalidTransition { .. }));

        let a_running = step(&plan, &[status("a", PlanStatus::InProgress)]);
        assert!(matches!(refused(&a_running, "b", PlanStatus::InProgress), PlanError::PredecessorNotDone { .. }));
        let a_done = step(&a_running, &[status("a", PlanStatus::Done)]);
        assert!(matches!(refused(&a_done, "a", PlanStatus::Proposed), PlanError::InvalidTransition { .. }));
        assert_eq!(a_done.progress(), (1, 2));
        assert_eq!(a_done.ready().iter().map(|n| n.id.as_str()).collect::<Vec<_>>(), ["b"]);

        let block = |id: &str| PlanOp::Block { id: nid(id), question: "which database?".to_owned() };
        let b_blocked = step(&a_done, &[block("b")]);
        assert!(b_blocked.ready().is_empty());
        let b_back = step(&b_blocked, &[status("b", PlanStatus::Proposed)]);
        assert!(matches!(refused(&b_blocked, "b", PlanStatus::Done), PlanError::InvalidTransition { .. }));

        let b_done = step(&b_back, &[status("b", PlanStatus::InProgress), status("b", PlanStatus::Done)]);
        assert!(!b_done.is_complete());
        let finished = step(&b_done, &[status("complete", PlanStatus::Done)]);
        assert!(finished.is_complete());
        assert_eq!(finished.progress(), (2, 2));
    }

    #[test]
    fn test_block_needs_a_question_and_unblocking_clears_it() {
        let plan = chain();
        let refused = |plan: &Plan, id: &str, to: PlanStatus| plan.apply(&[status(id, to)]).expect_err("refused");
        let block = |question: &str| PlanOp::Block { id: nid("a"), question: question.to_owned() };
        assert!(matches!(refused(&plan, "a", PlanStatus::Blocked), PlanError::BlockerRequired(_)));
        assert!(matches!(plan.apply(&[block("  ")]), Err(PlanError::InvalidText { .. })));
        let blocked = step(&plan, &[block("which database?")]);
        assert_eq!(blocked.node(&nid("a")).and_then(|n| n.blocker.as_deref()), Some("which database?"));
        assert_eq!(blocked.blocked().len(), 1);
        let back = step(&blocked, &[PlanOp::SetStatus { id: nid("a"), status: PlanStatus::Proposed }]);
        assert!(back.blocked().is_empty() && back.node(&nid("a")).is_some_and(|n| n.blocker.is_none()));
        assert!(matches!(blocked.apply(&[block("again?")]), Err(PlanError::InvalidTransition { .. })));
    }

    #[test]
    fn test_validate_refuses_a_blocker_on_a_node_that_is_not_blocked() {
        let mut plan = chain();
        plan.nodes[1].blocker = Some("q".to_owned());
        assert!(matches!(plan.validate(), Err(PlanError::StrayBlocker(_))));
    }

    #[test]
    fn test_a_reply_answers_the_open_question_it_is_about() {
        let block = |id: &str| PlanOp::Block { id: nid(id), question: format!("{id}?") };
        let one = step(&chain(), &[block("a")]);
        for node in [Some(nid("a")), None] {
            let answered = one.reply(node, "postgres", 1).expect("reply");
            assert_eq!(status_of(&answered, "a"), PlanStatus::Proposed);
            let line = &answered.messages[0];
            assert_eq!((line.node.clone(), line.question.as_deref()), (Some(nid("a")), Some("a?")));
            answered.validate().expect("valid");
        }

        let two = step(&chain(), &[block("a"), block("b")]);
        let vague = two.reply(None, "yes", 1).expect("reply");
        assert_eq!((vague.blocked().len(), vague.messages[0].node.clone()), (2, None), "which one is not guessed");

        let decision = step(&forked(), &[block("d")]).reply(None, "the first, I think", 1).expect("reply");
        assert_eq!(status_of(&decision, "d"), PlanStatus::Blocked, "only an option takes a decision");
        assert_eq!(decision.messages[0].question.as_deref(), Some("d?"));
    }

    #[test]
    fn test_chat_posts_number_up_and_the_agent_reads_only_the_users_unread() {
        let plan = chain();
        let said = plan.post(Author::User, Some(nid("a")), "use postgres", 10).expect("post");
        let said = said.post(Author::Agent, None, "ok", 11).expect("post");
        let said = said.post(Author::User, None, "and add an index", 12).expect("post");
        assert_eq!(said.messages.iter().map(|m| m.id).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(said.unread_for_agent().iter().map(|m| m.id).collect::<Vec<_>>(), [1, 3]);
        assert_eq!(said.read_by_agent(1).unread_for_agent().len(), 1, "only what the agent names is read");
        assert_eq!(said.read_by_agent(99).agent_read, 3, "a message still to come stays unread");
        let read = said.read_by_agent(3);
        assert_eq!(read.read_by_agent(1).agent_read, 3, "the mark never moves back");
        assert!(read.unread_for_agent().is_empty());
        let more = read.post(Author::User, None, "one more", 13).expect("post");
        assert_eq!(more.unread_for_agent().len(), 1);
        more.validate().expect("a chatted plan stays valid");
    }

    #[test]
    fn test_chat_refuses_bad_messages() {
        let plan = chain();
        assert!(matches!(plan.post(Author::User, None, " ", 1), Err(PlanError::InvalidMessage(_))));
        assert!(matches!(plan.post(Author::User, None, "bell\u{7}", 1), Err(PlanError::InvalidText { .. })));
        let long = "x".repeat(MAX_MESSAGE_CHARS + 1);
        assert!(matches!(plan.post(Author::User, None, &long, 1), Err(PlanError::TextTooLong { .. })));
        assert!(matches!(plan.post(Author::User, Some(nid("nope")), "hi", 1), Err(PlanError::MessageNode(_))));
        let mut full = plan;
        for _ in 0..MAX_MESSAGES {
            full = full.post(Author::User, None, "hi", 1).expect("post");
        }
        assert!(matches!(full.post(Author::User, None, "hi", 1), Err(PlanError::TooMany { .. })));
    }

    fn opt(id: &str) -> DecisionOption {
        DecisionOption { id: nid(id), label: id.to_uppercase(), description: String::new() }
    }

    fn branch(decision: &str, option: &str, to: &str) -> PlanOp {
        PlanOp::AddBranch { decision: nid(decision), option: nid(option), to: nid(to) }
    }

    /// start -> d; d -a-> x; d -b-> y; x -> complete; y -> complete.
    fn forked() -> Plan {
        Plan::new("p", "Plan")
            .unwrap()
            .apply(&[
                add("x"),
                add("y"),
                PlanOp::AddDecision {
                    id: nid("d"),
                    question: "Which way?".into(),
                    notes: String::new(),
                    options: vec![opt("a"), opt("b")],
                },
                unedge("start", "complete"),
                edge("start", "d"),
                branch("d", "a", "x"),
                branch("d", "b", "y"),
                edge("x", "complete"),
                edge("y", "complete"),
            ])
            .unwrap()
    }

    fn status_of(plan: &Plan, id: &str) -> PlanStatus {
        plan.node(&nid(id)).expect("node").status
    }

    #[test]
    fn test_deciding_keeps_one_branch_and_skips_the_other() {
        let plan = forked();
        let decide = |option: &str| PlanOp::Decide { id: nid("d"), option: nid(option) };
        assert_eq!(plan.ready().iter().map(|n| n.id.as_str()).collect::<Vec<_>>(), ["d"]);
        let decided = step(&plan, &[decide("a")]);
        assert_eq!(status_of(&decided, "d"), PlanStatus::Done);
        assert_eq!(decided.node(&nid("d")).and_then(|n| n.decision.clone()), Some(nid("a")));
        assert_eq!((status_of(&decided, "x"), status_of(&decided, "y")), (PlanStatus::Proposed, PlanStatus::Skipped));
        assert_eq!(decided.progress(), (0, 1), "a skipped step is not counted");
        let finished = step(
            &decided,
            &[status("x", PlanStatus::InProgress), status("x", PlanStatus::Done), status("complete", PlanStatus::Done)],
        );
        assert!(finished.is_complete(), "complete waits for the chosen branch only");
        let other = step(&plan, &[decide("b")]);
        assert_eq!((status_of(&other, "x"), status_of(&other, "y")), (PlanStatus::Skipped, PlanStatus::Proposed));
    }

    #[test]
    fn test_skipping_follows_a_dead_branch_but_not_past_a_live_join() {
        // d -a-> x -> z; d -b-> y -> z; x -> w. Choosing a skips y and w? w hangs only from x: it stays.
        let plan = Plan::new("p", "Plan")
            .unwrap()
            .apply(&[
                add("x"),
                add("y"),
                add("z"),
                add("w"),
                PlanOp::AddDecision {
                    id: nid("d"),
                    question: "Q".into(),
                    notes: String::new(),
                    options: vec![opt("a"), opt("b")],
                },
                unedge("start", "complete"),
                edge("start", "d"),
                branch("d", "a", "x"),
                branch("d", "b", "y"),
                edge("x", "z"),
                edge("y", "z"),
                edge("y", "w"),
                edge("z", "complete"),
                edge("w", "complete"),
            ])
            .unwrap();
        let decided = step(&plan, &[PlanOp::Decide { id: nid("d"), option: nid("a") }]);
        assert_eq!(status_of(&decided, "y"), PlanStatus::Skipped);
        assert_eq!(status_of(&decided, "w"), PlanStatus::Skipped, "its only way in is the skipped y");
        assert_eq!(status_of(&decided, "z"), PlanStatus::Proposed, "x still leads to z");
    }

    #[test]
    fn test_a_step_that_already_started_is_not_skipped() {
        let early = step(&forked(), &[PlanOp::SetStatus { id: nid("d"), status: PlanStatus::InProgress }]);
        let decided = step(&early, &[PlanOp::Decide { id: nid("d"), option: nid("a") }]);
        assert_eq!(status_of(&decided, "y"), PlanStatus::Skipped);
        assert_eq!(status_of(&decided, "x"), PlanStatus::Proposed);
    }

    #[test]
    fn test_decision_refusals() {
        let plan = forked();
        let refused = |ops: &[PlanOp]| plan.apply(ops).expect_err("refused");
        let decide = |id: &str, option: &str| PlanOp::Decide { id: nid(id), option: nid(option) };
        assert!(matches!(refused(&[status("d", PlanStatus::Done)]), PlanError::DecideRequired(_)));
        assert!(matches!(refused(&[decide("d", "zzz")]), PlanError::UnknownOption { .. }));
        assert!(matches!(refused(&[decide("x", "a")]), PlanError::NotADecision(_)));
        let decided = step(&plan, &[decide("d", "a")]);
        assert!(matches!(decided.apply(&[decide("d", "b")]), Err(PlanError::DecisionTaken(_))));
        // A plain edge out of a decision, an option on a plain edge and an unknown option are refused.
        assert!(matches!(refused(&[edge("d", "complete")]), PlanError::InvalidBranch { .. }));
        assert!(matches!(refused(&[branch("x", "a", "y")]), PlanError::InvalidBranch { .. }));
        assert!(matches!(refused(&[branch("d", "zzz", "complete")]), PlanError::InvalidBranch { .. }));
        for options in [vec![opt("a")], vec![opt("a"), opt("a")], (0..9).map(|i| opt(&format!("o{i}"))).collect()] {
            let add_decision =
                PlanOp::AddDecision { id: nid("q"), question: "Q".into(), notes: String::new(), options };
            assert!(matches!(
                chain().apply(&[add_decision]),
                Err(PlanError::InvalidDecision { .. } | PlanError::OffPath(_))
            ));
        }
        let mut nameless = opt("a");
        nameless.label = " ".into();
        let ops = [PlanOp::AddDecision {
            id: nid("q"),
            question: "Q".into(),
            notes: String::new(),
            options: vec![nameless, opt("b")],
        }];
        assert!(matches!(chain().apply(&ops), Err(PlanError::InvalidDecision { .. } | PlanError::OffPath(_))));
    }

    #[test]
    fn test_a_blocked_decision_is_decided_and_its_question_clears() {
        let asked = step(&forked(), &[PlanOp::Block { id: nid("d"), question: "Which way?".into() }]);
        assert_eq!(asked.blocked().len(), 1);
        let decided = step(&asked, &[PlanOp::Decide { id: nid("d"), option: nid("b") }]);
        assert!(decided.blocked().is_empty() && decided.node(&nid("d")).is_some_and(|n| n.blocker.is_none()));
    }

    #[test]
    fn test_link_plan_is_validated() {
        type Case = (&'static str, Vec<PlanOp>, fn(&PlanError) -> bool);
        let link = |id: &str, plan: &str| PlanOp::LinkPlan { id: nid(id), plan: Some(plan.to_owned()) };
        let cases: Vec<Case> = vec![
            ("start", vec![link("start", "kid")], |e| matches!(e, PlanError::ChildPlanOnFixedNode(_))),
            ("complete", vec![link("complete", "kid")], |e| matches!(e, PlanError::ChildPlanOnFixedNode(_))),
            ("self", vec![link("a", "p")], |e| matches!(e, PlanError::ChildPlanIsSelf(_))),
            ("bad name", vec![link("a", "a/b")], |e| matches!(e, PlanError::InvalidName { .. })),
            ("unknown node", vec![link("ghost", "kid")], |e| matches!(e, PlanError::UnknownNode(_))),
        ];
        for (name, ops, expected) in cases {
            let error = chain().apply(&ops).expect_err(name);
            assert!(expected(&error), "{name}: {error:?}");
        }
        let linked = step(&chain(), &[link("a", "kid")]);
        assert_eq!(linked.node(&nid("a")).unwrap().child_plan.as_deref(), Some("kid"));
        let unlinked = step(&linked, &[PlanOp::LinkPlan { id: nid("a"), plan: None }]);
        assert_eq!(unlinked, chain());
    }

    #[test]
    fn test_plan_files_without_child_plan_still_load() {
        let text = serde_json::to_string(&chain()).unwrap();
        assert!(!text.contains("child_plan"));
        assert_eq!(serde_json::from_str::<Plan>(&text).unwrap(), chain());
    }

    #[test]
    fn test_removal_and_edges_respect_progress() {
        let plan = chain();
        let running = step(&plan, &[status("a", PlanStatus::InProgress)]);
        assert!(matches!(running.apply(&[PlanOp::RemoveNode { id: nid("a") }]), Err(PlanError::NodeBusy { .. })));
        let bypass = [PlanOp::RemoveNode { id: nid("b") }, edge("a", "complete")];
        assert_eq!(step(&plan, &bypass).nodes.len(), 3);

        let a_done = step(&running, &[status("a", PlanStatus::Done)]);
        let b_running = step(&a_done, &[status("b", PlanStatus::InProgress)]);
        let added = [add("c"), edge("start", "c"), edge("c", "b")];
        assert!(matches!(b_running.apply(&added), Err(PlanError::PredecessorNotDone { .. })));
    }

    #[test]
    fn test_json_is_deterministic_and_round_trips() {
        let plan = step(
            &chain(),
            &[
                PlanOp::AddRef {
                    id: nid("a"),
                    reference: PlanRef { codebase: None, path: "x.rs".into(), symbol: Some("f".into()), note: None },
                },
                PlanOp::LinkLayer {
                    id: nid("a"),
                    link: Some(LayerLink { layer: "feat/x".into(), node: Id::new("n1").unwrap() }),
                },
                PlanOp::SetDescription { description: "why".into() },
            ],
        );
        let text = serde_json::to_string(&plan).unwrap();
        assert_eq!(text, serde_json::to_string(&plan.clone()).unwrap());
        assert_eq!(serde_json::from_str::<Plan>(&text).unwrap(), plan);
        let op: PlanOp = serde_json::from_str(r#"{"op":"add_ref","id":"a","ref":{"path":"p"}}"#).unwrap();
        assert!(matches!(op, PlanOp::AddRef { .. }));
        let unlink: PlanOp = serde_json::from_str(r#"{"op":"link_layer","id":"a","link":null}"#).unwrap();
        assert!(matches!(unlink, PlanOp::LinkLayer { link: None, .. }));
    }
}
