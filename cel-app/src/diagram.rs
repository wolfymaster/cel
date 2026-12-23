use std::collections::{BTreeMap, BTreeSet};

use cel_core::{Composed, Edge, Element, Id, Issue, Merged, Model, Node, Ref, RuleName, RuleSeverity};
use cel_rules::Violation;
use serde::Serialize;

use crate::error::Error;

/// Tag prefix that assigns a node to a named area, as in `area:billing`.
const AREA_TAG_PREFIX: &str = "area:";

/// How the composed layers changed an element relative to the base.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeStatus {
    Unchanged,
    Added,
    Modified,
    /// Gone from the composed model but still drawn, from its base value.
    Removed,
}

/// A rule violation as one element shows it. A violation flagging several elements yields one mark
/// per element.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RuleMark {
    pub rule: RuleName,
    pub severity: RuleSeverity,
    /// The invariant node that references the rule, when one does.
    pub invariant_id: Option<Id>,
    /// The architecture decision record the element goes against, when one references the rule.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adr_id: Option<Id>,
    pub message: String,
}

impl From<&Violation> for RuleMark {
    fn from(violation: &Violation) -> Self {
        Self {
            rule: violation.rule.clone(),
            severity: violation.severity,
            invariant_id: violation.invariant_id.clone(),
            adr_id: violation.adr_id.clone(),
            message: violation.message.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagramNode {
    pub node: Node,
    pub status: ChangeStatus,
    /// Layers that touched this node, in the order they were composed, even when the net effect
    /// is no change.
    pub layers: Vec<String>,
    /// Name from the node's first `area:<name>` tag.
    pub area: Option<String>,
    /// Direct children, so a renderer can offer a drill-down.
    pub child_count: usize,
    /// Some element inside this node changed: a descendant node, or an edge between elements
    /// inside it. Lets a collapsed node hint at changes a drill-down would show.
    pub changed_below: bool,
    /// More than one composed layer touched this node.
    pub conflicted: bool,
    /// Rules the composed model breaks at this node.
    pub violations: Vec<RuleMark>,
    /// Some element inside this node breaks a rule: a descendant node, or an edge between
    /// elements inside it.
    pub violation_below: bool,
}

/// An edge between two visible nodes. `from` and `to` are the visible endpoints; when an endpoint
/// sits inside a child of the focus they differ from `edge.from` and `edge.to`, which keep the
/// real endpoints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagramEdge {
    pub edge: Edge,
    pub from: Id,
    pub to: Id,
    pub status: ChangeStatus,
    pub layers: Vec<String>,
    /// More than one composed layer touched this edge.
    pub conflicted: bool,
    /// Rules the composed model breaks at this edge.
    pub violations: Vec<RuleMark>,
}

/// One level of the composed model, ready to draw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagram {
    pub focus: Option<Id>,
    /// Children of the focus, ordered by id.
    pub nodes: Vec<DiagramNode>,
    /// Edges between visible nodes, ordered by edge id. Edges inside one child, or leaving the
    /// focus, are not drawn at this level.
    pub edges: Vec<DiagramEdge>,
    /// Elements touched by more than one of the composed layers, over the whole model.
    pub conflicts: Vec<Ref>,
    /// Broken invariants of the composed model, over the whole model.
    pub issues: Vec<Issue>,
    /// Violations that flag no element, such as a rule that could not be evaluated against this
    /// model; there is nothing to mark them on, so they are listed here. Over the whole model.
    pub rule_problems: Vec<RuleMark>,
}

/// The area a node belongs to: the name in its first `area:<name>` tag with a non-empty name.
pub fn area_of(node: &Node) -> Option<String> {
    node.tags.iter().filter_map(|t| t.strip_prefix(AREA_TAG_PREFIX)).find(|name| !name.is_empty()).map(str::to_owned)
}

/// Everything drawable: the composed model plus the base value of every removed element.
struct Universe {
    nodes: BTreeMap<Id, Node>,
    edges: BTreeMap<Id, Edge>,
}

fn universe(base: &Model, composed: &Composed, merged: &Model) -> Universe {
    let mut nodes = merged.nodes.clone();
    let mut edges = merged.edges.clone();
    for (reference, touched) in &composed.touched {
        if touched.value.is_some() {
            continue;
        }
        match reference {
            Ref::Node(id) => {
                if let Some(node) = base.nodes.get(id) {
                    nodes.insert(id.clone(), node.clone());
                }
            }
            Ref::Edge(id) => {
                if let Some(edge) = base.edges.get(id) {
                    edges.insert(id.clone(), edge.clone());
                }
            }
            Ref::Machine(_) => {}
        }
    }
    Universe { nodes, edges }
}

fn base_element(base: &Model, reference: &Ref) -> Option<Element> {
    match reference {
        Ref::Node(id) => base.nodes.get(id).cloned().map(Element::Node),
        Ref::Edge(id) => base.edges.get(id).cloned().map(Element::Edge),
        Ref::Machine(id) => base.machines.get(id).cloned().map(Element::Machine),
    }
}

/// An element whose composed value equals the base's is `Unchanged` even when a layer touched it,
/// which happens when the base moved to the value the layer set.
fn status_of(base: &Model, composed: &Composed, reference: &Ref) -> (ChangeStatus, Vec<String>) {
    let Some(touched) = composed.touched.get(reference) else {
        return (ChangeStatus::Unchanged, Vec::new());
    };
    let layers = touched.touches.iter().map(|t| t.layer.clone()).collect();
    let status = match (&touched.value, base_element(base, reference)) {
        (None, _) => ChangeStatus::Removed,
        (Some(after), Some(before)) if *after == before => ChangeStatus::Unchanged,
        (Some(_), Some(_)) => ChangeStatus::Modified,
        (Some(_), None) => ChangeStatus::Added,
    };
    (status, layers)
}

/// The ancestor of `start` (or `start` itself) whose parent is `focus`, if there is one. Bounded
/// by the node count so a containment cycle in a merged model ends the walk instead of looping.
fn visible_ancestor(nodes: &BTreeMap<Id, Node>, start: &Id, focus: Option<&Id>) -> Option<Id> {
    let mut cursor = start;
    for _ in 0..=nodes.len() {
        let node = nodes.get(cursor)?;
        if node.parent_id.as_ref() == focus {
            return Some(node.id.clone());
        }
        cursor = node.parent_id.as_ref()?;
    }
    None
}

/// Ids of the nodes that have a flagged element inside them, whatever the flag (changed by a
/// layer, or breaking a rule). Each flagged node marks its ancestors, and each flagged edge marks
/// the common ancestors of its endpoints (and the endpoints themselves when one contains the
/// other). A mark stops climbing at an already marked
/// node, so the pass is linear in the number of nodes plus the depth of each changed edge.
fn nodes_flagged_below(nodes: &BTreeMap<Id, Node>, flagged_nodes: &[&Id], flagged_edges: &[&Edge]) -> BTreeSet<Id> {
    let mut marked = BTreeSet::new();
    let mut climb = |from: Option<&Id>| {
        let mut cursor = from;
        for _ in 0..=nodes.len() {
            let Some(id) = cursor else { return };
            if !marked.insert(id.clone()) {
                return;
            }
            cursor = nodes.get(id).and_then(|n| n.parent_id.as_ref());
        }
    };
    for id in flagged_nodes {
        climb(nodes.get(*id).and_then(|n| n.parent_id.as_ref()));
    }
    for edge in flagged_edges {
        let chain = |start: &Id| {
            let mut out = vec![start.clone()];
            let mut cursor = nodes.get(start).and_then(|n| n.parent_id.as_ref());
            while let Some(id) = cursor.filter(|_| out.len() <= nodes.len()) {
                out.push(id.clone());
                cursor = nodes.get(id).and_then(|n| n.parent_id.as_ref());
            }
            out
        };
        let from_chain = chain(&edge.from);
        let meeting = chain(&edge.to).into_iter().find(|id| from_chain.contains(id));
        climb(meeting.as_ref());
    }
    marked
}

pub(crate) fn build_diagram(
    base: &Model,
    composed: &Composed,
    merged: &Merged,
    focus: Option<&Id>,
    violations: &[Violation],
) -> Result<Diagram, Error> {
    let world = universe(base, composed, &merged.model);
    if let Some(focus) = focus
        && !world.nodes.contains_key(focus)
    {
        return Err(cel_core::Error::UnknownNode(focus.clone()).into());
    }

    let conflicts: BTreeSet<&Ref> = merged.conflicts.iter().collect();
    let mut child_counts: BTreeMap<&Id, usize> = BTreeMap::new();
    for parent in world.nodes.values().filter_map(|n| n.parent_id.as_ref()) {
        *child_counts.entry(parent).or_default() += 1;
    }

    let node_status: BTreeMap<&Id, (ChangeStatus, Vec<String>)> =
        world.nodes.keys().map(|id| (id, status_of(base, composed, &Ref::Node(id.clone())))).collect();
    let edge_status: BTreeMap<&Id, (ChangeStatus, Vec<String>)> =
        world.edges.keys().map(|id| (id, status_of(base, composed, &Ref::Edge(id.clone())))).collect();
    let changed_nodes: Vec<&Id> =
        node_status.iter().filter(|(_, (status, _))| *status != ChangeStatus::Unchanged).map(|(id, _)| *id).collect();
    let changed_edges: Vec<&Edge> = world
        .edges
        .values()
        .filter(|e| edge_status.get(&e.id).is_some_and(|(status, _)| *status != ChangeStatus::Unchanged))
        .collect();
    let below = nodes_flagged_below(&world.nodes, &changed_nodes, &changed_edges);

    let mut marks: BTreeMap<&Ref, Vec<RuleMark>> = BTreeMap::new();
    for violation in violations {
        for reference in &violation.element_refs {
            marks.entry(reference).or_default().push(RuleMark::from(violation));
        }
    }
    let flagged_nodes: Vec<&Id> =
        world.nodes.keys().filter(|id| marks.contains_key(&Ref::Node((*id).clone()))).collect();
    let flagged_edges: Vec<&Edge> =
        world.edges.values().filter(|e| marks.contains_key(&Ref::Edge(e.id.clone()))).collect();
    let violating_below = nodes_flagged_below(&world.nodes, &flagged_nodes, &flagged_edges);

    let nodes = world
        .nodes
        .values()
        .filter(|node| node.parent_id.as_ref() == focus)
        .map(|node| {
            let (status, layers) = node_status.get(&node.id).cloned().unwrap_or((ChangeStatus::Unchanged, Vec::new()));
            DiagramNode {
                node: node.clone(),
                status,
                layers,
                area: area_of(node),
                child_count: child_counts.get(&node.id).copied().unwrap_or(0),
                changed_below: below.contains(&node.id),
                conflicted: conflicts.contains(&Ref::Node(node.id.clone())),
                violations: marks.get(&Ref::Node(node.id.clone())).cloned().unwrap_or_default(),
                violation_below: violating_below.contains(&node.id),
            }
        })
        .collect();

    let mut edges = Vec::new();
    for edge in world.edges.values() {
        let from = visible_ancestor(&world.nodes, &edge.from, focus);
        let to = visible_ancestor(&world.nodes, &edge.to, focus);
        if let (Some(from), Some(to)) = (from, to)
            && from != to
        {
            let (status, layers) = edge_status.get(&edge.id).cloned().unwrap_or((ChangeStatus::Unchanged, Vec::new()));
            let conflicted = conflicts.contains(&Ref::Edge(edge.id.clone()));
            let violations = marks.get(&Ref::Edge(edge.id.clone())).cloned().unwrap_or_default();
            edges.push(DiagramEdge { edge: edge.clone(), from, to, status, layers, conflicted, violations });
        }
    }

    let rule_problems = violations.iter().filter(|v| v.element_refs.is_empty()).map(RuleMark::from).collect();
    Ok(Diagram {
        focus: focus.cloned(),
        nodes,
        edges,
        conflicts: merged.conflicts.clone(),
        issues: merged.issues.clone(),
        rule_problems,
    })
}
