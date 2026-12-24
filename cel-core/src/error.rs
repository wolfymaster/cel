use thiserror::Error;

use crate::lifecycle::{Guard, LifecycleEvent, LifecycleState};
use crate::manifest::VocabularyList;
use crate::rules::{PackName, RuleName};
use crate::schema::{Id, Issue, Ref, STATECHART_KIND};
use crate::statechart::StateKind;

/// Every way the core can refuse input. One enum for the crate, so callers match in one place.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum Error {
    #[error("invalid id {0:?}: expected 1 to 64 characters of [A-Za-z0-9_-], starting with a letter or digit")]
    InvalidId(String),
    #[error("id {0:?} is a reserved file name on Windows")]
    ReservedId(String),
    #[error("invalid element reference {0:?}: expected node:<id>, edge:<id> or machine:<id>")]
    InvalidRef(String),
    #[error("kind must not be empty")]
    EmptyKind,
    #[error("unknown node {0}")]
    UnknownNode(Id),
    #[error("no decision record {0}")]
    UnknownAdr(Id),
    #[error("invalid decision record: {0}")]
    InvalidAdr(String),
    #[error("unknown edge {0}")]
    UnknownEdge(Id),
    #[error("node {0} already exists")]
    DuplicateNode(Id),
    #[error("edge {0} already exists")]
    DuplicateEdge(Id),
    #[error("node {node} names unknown parent {parent}")]
    UnknownParent { node: Id, parent: Id },
    #[error("moving node {0} would put it under itself")]
    Cycle(Id),
    #[error("edge {edge} references unknown node {node}")]
    DanglingEdge { edge: Id, node: Id },
    #[error("node {node} still has child {child}")]
    HasChildren { node: Id, child: Id },
    #[error("node {node} still has edge {edge}")]
    HasEdges { node: Id, edge: Id },
    #[error("unknown machine on node {0}")]
    UnknownMachine(Id),
    #[error("node {node} has kind {kind}; only {STATECHART_KIND} nodes can own a machine")]
    WrongKindForMachine { node: Id, kind: String },
    #[error("node {0} still owns a machine")]
    HasMachine(Id),
    #[error("diff does not fit the base model at {0}")]
    DiffDoesNotFit(Ref),
    #[error("clock reading {0} ms does not fit in 48 bits")]
    ClockOutOfRange(u64),
    #[error("random part exhausted within millisecond {0}")]
    EntropyExhausted(u64),
    #[error("randomness is unavailable: {0}")]
    EntropyUnavailable(String),
    #[error("malformed op: {0}")]
    InvalidOp(String),
    #[error("unexpected path {0}")]
    UnexpectedPath(String),
    #[error("{path}: malformed JSON: {reason}")]
    BadJson { path: String, reason: String },
    #[error("{path}: file holds id {id}")]
    IdMismatch { path: String, id: Id },
    #[error("could not encode element: {0}")]
    Encode(String),
    #[error("model is inconsistent ({} issues): {}", .0.len(), join_issues(.0))]
    InvalidModel(Vec<Issue>),
    #[error("unsupported format_version {0}: this build reads versions 1 and 2")]
    UnsupportedFormatVersion(u32),
    #[error("format_version {0} does not fit: a manifest with codebases has version 2, one without has version 1")]
    CodebaseVersion(u32),
    #[error("the model has no cel.json (format v0)")]
    MissingManifest,
    #[error("codebase {name:?}: {reason}")]
    InvalidCodebase { name: String, reason: &'static str },
    #[error("project name must not be empty")]
    EmptyProjectName,
    #[error(
        "default_branch {0:?} is not a safe branch name: use [A-Za-z0-9._/-], no '..', no leading '-' or '/', no trailing '/', no '.lock' suffix"
    )]
    InvalidDefaultBranch(String),
    #[error("{0} name must not be empty")]
    EmptyVocabularyName(VocabularyList),
    #[error("duplicate {list} name {name:?}")]
    DuplicateVocabularyName { list: VocabularyList, name: String },
    #[error("area name {0:?} must be 1 or more of lowercase letters, digits and '-'")]
    InvalidAreaName(String),
    #[error("color {0:?} must look like #rrggbb")]
    InvalidColor(String),
    #[error("level {0} has an empty name")]
    EmptyLevelName(u32),
    #[error("duplicate level depth {0}")]
    DuplicateLevelDepth(u32),
    #[error("child bounds must satisfy 1 <= min_children <= max_children, got {min} and {max}")]
    InvalidChildBounds { min: u32, max: u32 },
    #[error("id separator {0:?} must be '-' or '_'")]
    InvalidSeparator(char),
    #[error("name {0:?} has no letters or digits to build an id from")]
    EmptySlug(String),
    #[error("unknown check rule {0:?}")]
    UnknownRule(String),
    #[error(
        "invalid rule name {0:?}: expected lowercase letters and digits joined by single '-', at most 64 characters"
    )]
    InvalidRuleName(String),
    #[error(
        "invalid engine id {0:?}: expected lowercase letters and digits joined by single '-', at most 64 characters"
    )]
    InvalidEngineId(String),
    #[error("unknown rule severity {0:?}: expected \"must\" or \"should\"")]
    UnknownRuleSeverity(String),
    #[error("unsupported rule format {0}: this build reads only format 1")]
    UnsupportedRuleFormat(u32),
    #[error("rule name {0} is reserved for violations the rule runner raises itself")]
    ReservedRuleName(RuleName),
    #[error("rule {0} has an empty message")]
    EmptyRuleMessage(RuleName),
    #[error("rule {0} is an edge filter with no `when` clause, so it can flag nothing")]
    EmptyRuleWhen(RuleName),
    #[error("rule {0} has a clause that sets no field, which would match every edge")]
    EmptyRuleClause(RuleName),
    #[error(
        "{0:?} is not a pack name: use lowercase letters and digits joined by single hyphens, at most 64 characters"
    )]
    InvalidPackName(String),
    #[error("{0:?} is not a pack version: use MAJOR.MINOR.PATCH, each a number")]
    InvalidPackVersion(String),
    #[error("pack {0} lists rule {1} twice")]
    DuplicatePackRule(PackName, RuleName),
    #[error("unsupported pack format {0}")]
    UnsupportedPackFormat(u32),
    #[error("pack {0} lists no rules")]
    EmptyPack(PackName),
    #[error("the manifest pins pack {0} twice")]
    DuplicatePackPin(PackName),
    #[error("rule {0} has an empty glob list or a blank glob, so it can flag nothing or everything")]
    EmptyRuleGlobs(RuleName),
    #[error("rule {0} names a codebase, but its kind checks the model and reads no source files")]
    RuleCodebaseUnused(RuleName),
    #[error("{path}: file holds rule {name}")]
    RuleNameMismatch { path: String, name: RuleName },
    #[error("duplicate state id {0}")]
    DuplicateStateId(Id),
    #[error("duplicate transition id {0}")]
    DuplicateTransitionId(Id),
    #[error("transition {transition} targets unknown state {target}")]
    UnknownTarget { transition: Id, target: Id },
    #[error("state {state}: a {kind} state cannot have child states")]
    StateChildrenOnLeaf { state: Id, kind: StateKind },
    #[error("state {state}: a {kind} state needs at least one child state")]
    StateWithoutChildren { state: Id, kind: StateKind },
    #[error("state {state}: a compound state needs an initial child")]
    StateMissingInitial { state: Id },
    #[error("state {state}: only a compound state has an initial child")]
    StateUnexpectedInitial { state: Id },
    #[error("state {state}: initial {initial} is not a direct child")]
    StateInitialNotChild { state: Id, initial: Id },
    #[error("state {state}: a final state cannot have transitions")]
    StateFinalWithTransitions { state: Id },
    #[error("unknown lifecycle state {0:?}")]
    UnknownState(String),
    #[error("unknown lifecycle event {0:?}")]
    UnknownEvent(String),
    #[error("event {event} is not accepted in state {from}")]
    InvalidTransition { from: LifecycleState, event: LifecycleEvent },
    #[error("event {event} in state {from} is blocked: {guard} does not hold")]
    GuardFailed { from: LifecycleState, event: LifecycleEvent, guard: Guard },
}

/// A failed op batch: which op failed and why. The model the batch started from is unchanged.
#[derive(Debug, Error, PartialEq, Eq)]
#[error("op {index}: {source}")]
pub struct ApplyError {
    pub index: usize,
    pub source: Error,
}

fn join_issues(issues: &[Issue]) -> String {
    issues.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ")
}
