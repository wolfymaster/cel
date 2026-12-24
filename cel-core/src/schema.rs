use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize};

use crate::error::Error;
use crate::statechart::Statechart;

/// Longest id accepted; ids become file names, so the bound keeps paths portable.
pub const MAX_ID_LEN: usize = 64;

/// Names Windows refuses as a file stem in any case, so an id that matches one could not be
/// checked out there.
const WINDOWS_RESERVED_STEMS: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8", "com9", "lpt1", "lpt2",
    "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// A stable element id. Path-safe by construction because it names a file under `.cel/`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Id(String);

impl Id {
    pub fn new(raw: impl Into<String>) -> Result<Self, Error> {
        let raw = raw.into();
        let mut chars = raw.chars();
        let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
        let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if raw.len() > MAX_ID_LEN || !first_ok || !rest_ok {
            return Err(Error::InvalidId(raw));
        }
        if WINDOWS_RESERVED_STEMS.iter().any(|reserved| raw.eq_ignore_ascii_case(reserved)) {
            return Err(Error::ReservedId(raw));
        }
        Ok(Self(raw))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The wire pattern for ids; mirrors the checks in `Id::new` (the Windows reserved stems are
/// checked at load time, not by the pattern).
const ID_PATTERN: &str = "^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$";

impl JsonSchema for Id {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("Id")
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({ "type": "string", "pattern": ID_PATTERN, "maxLength": MAX_ID_LEN })
    }
}

impl JsonSchema for Kind {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("Kind")
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({ "type": "string", "minLength": 1 })
    }
}

impl TryFrom<String> for Id {
    type Error = Error;

    fn try_from(raw: String) -> Result<Self, Error> {
        Self::new(raw)
    }
}

impl FromStr for Id {
    type Err = Error;

    fn from_str(raw: &str) -> Result<Self, Error> {
        Self::new(raw)
    }
}

impl From<Id> for String {
    fn from(id: Id) -> Self {
        id.0
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The kind of node that may own a machine; a machine on any other kind is an inconsistency.
pub const STATECHART_KIND: &str = "statechart";

/// What an element is (system, service, calls, reads, ...). Open-ended on purpose: the set of
/// kinds belongs to the project's conventions, not to the core.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Kind(String);

impl Kind {
    pub fn new(raw: impl Into<String>) -> Result<Self, Error> {
        let raw = raw.into();
        if raw.is_empty() {
            return Err(Error::EmptyKind);
        }
        Ok(Self(raw))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Kind {
    type Error = Error;

    fn try_from(raw: String) -> Result<Self, Error> {
        Self::new(raw)
    }
}

impl From<Kind> for String {
    fn from(kind: Kind) -> Self {
        kind.0
    }
}

/// An anchor from a node into the codebase.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodeRef {
    /// Which of the manifest's codebases the path is in. Needed once there are several.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codebase: Option<String>,
    /// Relative to the codebase's folder, or to the repository when it has none.
    pub path: String,
    pub symbol: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Node {
    pub id: Id,
    pub kind: Kind,
    pub name: String,
    pub parent_id: Option<Id>,
    pub tags: Vec<String>,
    pub contract: String,
    pub code_refs: Vec<CodeRef>,
    /// Markdown design rationale. Omitted from the file when empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
    /// Kind-specific attributes (an invariant's `severity` and `source`). Omitted when empty.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub props: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Edge {
    pub id: Id,
    pub from: Id,
    pub to: Id,
    pub kind: Kind,
    pub label: String,
}

/// Partial node update. `parent_id` is doubly optional: absent leaves the parent alone, `null`
/// detaches the node to the top level.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NodePatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<Kind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "present_or_null", skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<Option<Id>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_refs: Option<Vec<CodeRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub props: Option<BTreeMap<String, String>>,
}

/// Partial edge update; endpoints must still resolve after the patch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EdgePatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<Kind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Tells "field absent" (outer `None`, via `default`) from "field present and null" (`Some(None)`).
fn present_or_null<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

impl Node {
    pub fn patched(&self, patch: &NodePatch) -> Node {
        let mut next = self.clone();
        if let Some(kind) = &patch.kind {
            next.kind = kind.clone();
        }
        if let Some(name) = &patch.name {
            next.name = name.clone();
        }
        if let Some(parent_id) = &patch.parent_id {
            next.parent_id = parent_id.clone();
        }
        if let Some(tags) = &patch.tags {
            next.tags = tags.clone();
        }
        if let Some(contract) = &patch.contract {
            next.contract = contract.clone();
        }
        if let Some(code_refs) = &patch.code_refs {
            next.code_refs = code_refs.clone();
        }
        if let Some(notes) = &patch.notes {
            next.notes = notes.clone();
        }
        if let Some(props) = &patch.props {
            next.props = props.clone();
        }
        next
    }
}

impl Edge {
    pub fn patched(&self, patch: &EdgePatch) -> Edge {
        let mut next = self.clone();
        if let Some(from) = &patch.from {
            next.from = from.clone();
        }
        if let Some(to) = &patch.to {
            next.to = to.clone();
        }
        if let Some(kind) = &patch.kind {
            next.kind = kind.clone();
        }
        if let Some(label) = &patch.label {
            next.label = label.clone();
        }
        next
    }
}

/// Node, edge and machine ids live in separate namespaces, so diff and compose address elements
/// by `Ref`. A machine's id is its owning node's id. Variants sort edge, machine, node, matching
/// the `edge:` < `machine:` < `node:` order of the text form.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Ref {
    Edge(Id),
    Machine(Id),
    Node(Id),
}

impl fmt::Display for Ref {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Ref::Edge(id) => write!(f, "edge:{id}"),
            Ref::Machine(id) => write!(f, "machine:{id}"),
            Ref::Node(id) => write!(f, "node:{id}"),
        }
    }
}

impl FromStr for Ref {
    type Err = Error;

    /// The inverse of `Display`. Fails with `InvalidRef` for an unknown prefix or a missing
    /// separator, and with `InvalidId` for an id that is not valid.
    fn from_str(raw: &str) -> Result<Self, Error> {
        let (prefix, id) = raw.split_once(':').ok_or_else(|| Error::InvalidRef(raw.to_owned()))?;
        let build = match prefix {
            "edge" => Ref::Edge,
            "machine" => Ref::Machine,
            "node" => Ref::Node,
            _ => return Err(Error::InvalidRef(raw.to_owned())),
        };
        Ok(build(Id::new(id)?))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Element {
    Node(Node),
    Edge(Edge),
    Machine(Statechart),
}

/// The whole diagram graph. Ordered maps make iteration, and therefore serialization, independent
/// of insertion order. Elements are replaced, never mutated in place. `machines` is keyed by the
/// id of the owning node, which must be of kind `STATECHART_KIND`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Model {
    pub nodes: BTreeMap<Id, Node>,
    pub edges: BTreeMap<Id, Edge>,
    pub machines: BTreeMap<Id, Statechart>,
}

impl Model {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn elements(&self) -> impl Iterator<Item = (Ref, Element)> + '_ {
        let nodes = self.nodes.values().map(|n| (Ref::Node(n.id.clone()), Element::Node(n.clone())));
        let edges = self.edges.values().map(|e| (Ref::Edge(e.id.clone()), Element::Edge(e.clone())));
        let machines = self.machines.iter().map(|(id, m)| (Ref::Machine(id.clone()), Element::Machine(m.clone())));
        nodes.chain(edges).chain(machines)
    }

    /// Whole-model invariants, for models assembled outside `apply_ops` (compose, deserialize).
    pub fn validate(&self) -> Vec<Issue> {
        let mut issues = Vec::new();
        for node in self.nodes.values() {
            if let Some(parent) = &node.parent_id
                && !self.nodes.contains_key(parent)
            {
                issues.push(Issue::UnknownParent { node: node.id.clone(), parent: parent.clone() });
            }
            if self.is_inside_cycle(node) {
                issues.push(Issue::ContainmentCycle(node.id.clone()));
            }
        }
        for edge in self.edges.values() {
            for endpoint in [&edge.from, &edge.to] {
                if !self.nodes.contains_key(endpoint) {
                    issues.push(Issue::DanglingEdge { edge: edge.id.clone(), node: endpoint.clone() });
                }
            }
        }
        collect_case_collisions("node", self.nodes.keys(), &mut issues);
        collect_case_collisions("edge", self.edges.keys(), &mut issues);
        collect_case_collisions("machine", self.machines.keys(), &mut issues);
        for (node, chart) in &self.machines {
            match self.nodes.get(node) {
                None => issues.push(Issue::MachineWithoutNode(node.clone())),
                Some(owner) if owner.kind.as_str() != STATECHART_KIND => {
                    issues.push(Issue::MachineOnWrongKind { node: node.clone(), kind: owner.kind.clone() });
                }
                Some(_) => {}
            }
            if let Err(e) = chart.canonical() {
                issues.push(Issue::InvalidMachine { node: node.clone(), reason: e.to_string() });
            }
        }
        issues
    }

    /// True when walking up from `node` revisits an id, so the visited set bounds the walk even on
    /// a corrupt model.
    fn is_inside_cycle(&self, node: &Node) -> bool {
        let mut seen = vec![&node.id];
        let mut cursor = node.parent_id.as_ref();
        while let Some(parent) = cursor {
            if seen.contains(&parent) {
                return true;
            }
            seen.push(parent);
            cursor = self.nodes.get(parent).and_then(|n| n.parent_id.as_ref());
        }
        false
    }

    /// True when `ancestor` is `start` or one of its ancestors. Bounded like `is_inside_cycle`.
    pub(crate) fn is_ancestor_or_self(&self, ancestor: &Id, start: &Id) -> bool {
        let mut seen = vec![start];
        let mut cursor = Some(start);
        while let Some(id) = cursor {
            if id == ancestor {
                return true;
            }
            cursor = self.nodes.get(id).and_then(|n| n.parent_id.as_ref());
            if let Some(next) = cursor {
                if seen.contains(&next) {
                    return false;
                }
                seen.push(next);
            }
        }
        false
    }
}

/// A broken whole-model invariant found by `Model::validate`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Issue {
    UnknownParent {
        node: Id,
        parent: Id,
    },
    ContainmentCycle(Id),
    DanglingEdge {
        edge: Id,
        node: Id,
    },
    /// Two ids of one element type that differ only by ASCII case would share a file on
    /// case-insensitive file systems. `element` is `node`, `edge` or `machine`.
    IdCaseCollision {
        element: &'static str,
        first: Id,
        second: Id,
    },
    MachineWithoutNode(Id),
    MachineOnWrongKind {
        node: Id,
        kind: Kind,
    },
    InvalidMachine {
        node: Id,
        reason: String,
    },
}

impl fmt::Display for Issue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Issue::UnknownParent { node, parent } => {
                write!(f, "node {node}: unknown parent {parent}")
            }
            Issue::ContainmentCycle(node) => write!(f, "node {node}: containment cycle"),
            Issue::DanglingEdge { edge, node } => {
                write!(f, "edge {edge}: dangling endpoint {node}")
            }
            Issue::IdCaseCollision { element, first, second } => {
                write!(f, "{element} ids {first} and {second} differ only by case")
            }
            Issue::MachineWithoutNode(node) => {
                write!(f, "machine {node}: owning node does not exist")
            }
            Issue::MachineOnWrongKind { node, kind } => {
                write!(f, "machine {node}: owner has kind {}, expected {STATECHART_KIND}", kind.as_str())
            }
            Issue::InvalidMachine { node, reason } => write!(f, "machine {node}: {reason}"),
        }
    }
}

/// Reports each id whose lowercase form was already taken by an earlier id in sorted order.
fn collect_case_collisions<'a>(element: &'static str, ids: impl Iterator<Item = &'a Id>, issues: &mut Vec<Issue>) {
    let mut seen: BTreeMap<String, &Id> = BTreeMap::new();
    for id in ids {
        match seen.get(&id.as_str().to_ascii_lowercase()) {
            Some(first) => issues.push(Issue::IdCaseCollision { element, first: (*first).clone(), second: id.clone() }),
            None => {
                seen.insert(id.as_str().to_ascii_lowercase(), id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ref_from_str_inverts_display() {
        let id = |raw: &str| Id::new(raw).expect("id");
        let cases = [
            ("node:a-1", Ok(Ref::Node(id("a-1")))),
            ("edge:e_2", Ok(Ref::Edge(id("e_2")))),
            ("machine:m", Ok(Ref::Machine(id("m")))),
            ("node", Err(Error::InvalidRef("node".to_owned()))),
            ("", Err(Error::InvalidRef(String::new()))),
            ("thing:a", Err(Error::InvalidRef("thing:a".to_owned()))),
            ("Node:a", Err(Error::InvalidRef("Node:a".to_owned()))),
            ("node:", Err(Error::InvalidId(String::new()))),
            ("node:a:b", Err(Error::InvalidId("a:b".to_owned()))),
        ];
        for (text, expected) in cases {
            assert_eq!(text.parse::<Ref>(), expected, "{text}");
            if let Ok(reference) = expected {
                assert_eq!(reference.to_string(), text);
            }
        }
    }

    #[test]
    fn test_id_pattern_tracks_the_length_limit() {
        assert_eq!(ID_PATTERN, format!("^[A-Za-z0-9][A-Za-z0-9_-]{{0,{}}}$", MAX_ID_LEN - 1));
    }

    #[test]
    fn test_id_new_length_limit_is_inclusive() {
        assert!(Id::new("a".repeat(MAX_ID_LEN)).is_ok());
        assert!(matches!(Id::new("a".repeat(MAX_ID_LEN + 1)), Err(Error::InvalidId(_))));
    }
}
