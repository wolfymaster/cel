use std::collections::BTreeMap;

use crate::error::Error;
use crate::layers::{ChangeKind, Diff};
use crate::ops::Op;
use crate::schema::{Edge, EdgePatch, Element, Id, Model, Node, NodePatch, Ref};

/// Turns a diff against `base` into ops such that applying them to `base` yields the branch the
/// diff came from. Ops are ordered so every intermediate model stays valid: machines and edges go
/// before the nodes they hang on, moved nodes are detached first so a swap cannot form a transient
/// cycle, added nodes arrive parent-first, removed nodes leave children-first, and final parents
/// are set parent-first in the final tree. Modified elements become full-patch updates.
///
/// Fails with `DiffDoesNotFit` when the diff names an element the base lacks (modified, removed),
/// already has (added), carries the wrong element for its ref, or yields a broken final tree.
pub fn diff_to_ops(base: &Model, diff: &Diff) -> Result<Vec<Op>, Error> {
    let mut plan = Plan::default();
    for (reference, change) in diff {
        let misfit = || Error::DiffDoesNotFit(reference.clone());
        let present = match reference {
            Ref::Node(id) => base.nodes.contains_key(id),
            Ref::Edge(id) => base.edges.contains_key(id),
            Ref::Machine(id) => base.machines.contains_key(id),
        };
        if present == (change.kind == ChangeKind::Added) {
            return Err(misfit());
        }
        if change.kind == ChangeKind::Removed {
            plan.removed.push(reference.clone());
            continue;
        }
        match (reference, &change.after) {
            (Ref::Node(id), Some(Element::Node(node))) if &node.id == id => {
                plan.nodes.insert(id.clone(), (change.kind, node.clone()));
            }
            (Ref::Edge(id), Some(Element::Edge(edge))) if &edge.id == id => {
                plan.edges.insert(id.clone(), (change.kind, edge.clone()));
            }
            (Ref::Machine(id), Some(Element::Machine(chart))) => {
                plan.machines.push(Op::SetMachine { node: id.clone(), chart: chart.clone() });
            }
            _ => return Err(misfit()),
        }
    }
    plan.into_ops(base)
}

#[derive(Default)]
struct Plan {
    removed: Vec<Ref>,
    nodes: BTreeMap<Id, (ChangeKind, Node)>,
    edges: BTreeMap<Id, (ChangeKind, Edge)>,
    machines: Vec<Op>,
}

impl Plan {
    fn into_ops(self, base: &Model) -> Result<Vec<Op>, Error> {
        let final_nodes = self.final_nodes(base);
        let mut ops = Vec::new();

        for reference in &self.removed {
            if let Ref::Machine(node) = reference {
                ops.push(Op::RemoveMachine { node: node.clone() });
            }
        }
        for reference in &self.removed {
            if let Ref::Edge(id) = reference {
                ops.push(Op::RemoveEdge { id: id.clone() });
            }
        }

        for (id, (kind, node)) in &self.nodes {
            if *kind != ChangeKind::Modified {
                continue;
            }
            let base_node = base.nodes.get(id).ok_or_else(|| Error::DiffDoesNotFit(Ref::Node(id.clone())))?;
            if base_node.parent_id != node.parent_id {
                ops.push(Op::UpdateNode {
                    id: id.clone(),
                    patch: NodePatch { parent_id: Some(None), ..NodePatch::default() },
                });
            }
        }

        let mut added = self.nodes_of(ChangeKind::Added);
        sort_by_depth(&mut added, &final_nodes, false)?;
        ops.extend(added.into_iter().map(|node| Op::AddNode { node: node.clone() }));

        for (id, (kind, edge)) in &self.edges {
            if *kind == ChangeKind::Modified {
                let patch = EdgePatch {
                    from: Some(edge.from.clone()),
                    to: Some(edge.to.clone()),
                    kind: Some(edge.kind.clone()),
                    label: Some(edge.label.clone()),
                };
                ops.push(Op::UpdateEdge { id: id.clone(), patch });
            }
        }

        let mut gone: Vec<&Node> =
            self.removed.iter().filter_map(|r| if let Ref::Node(id) = r { base.nodes.get(id) } else { None }).collect();
        sort_by_depth(&mut gone, &base.nodes, true)?;
        ops.extend(gone.into_iter().map(|node| Op::RemoveNode { id: node.id.clone() }));

        let mut modified = self.nodes_of(ChangeKind::Modified);
        sort_by_depth(&mut modified, &final_nodes, false)?;
        for node in modified {
            let patch = NodePatch {
                kind: Some(node.kind.clone()),
                name: Some(node.name.clone()),
                parent_id: Some(node.parent_id.clone()),
                tags: Some(node.tags.clone()),
                contract: Some(node.contract.clone()),
                code_refs: Some(node.code_refs.clone()),
                notes: Some(node.notes.clone()),
                props: Some(node.props.clone()),
            };
            ops.push(Op::UpdateNode { id: node.id.clone(), patch });
        }

        for (kind, edge) in self.edges.values() {
            if *kind == ChangeKind::Added {
                ops.push(Op::AddEdge { edge: edge.clone() });
            }
        }
        ops.extend(self.machines);
        Ok(ops)
    }

    fn nodes_of(&self, wanted: ChangeKind) -> Vec<&Node> {
        self.nodes.values().filter(|(kind, _)| *kind == wanted).map(|(_, node)| node).collect()
    }

    /// The node set after the diff, which is what depth in the final tree is measured on.
    fn final_nodes(&self, base: &Model) -> BTreeMap<Id, Node> {
        let mut nodes = base.nodes.clone();
        for reference in &self.removed {
            if let Ref::Node(id) = reference {
                nodes.remove(id);
            }
        }
        for (id, (_, node)) in &self.nodes {
            nodes.insert(id.clone(), node.clone());
        }
        nodes
    }
}

/// Orders nodes by distance from the top of `tree`: shallowest first, or deepest first when
/// `deepest_first`. Ties keep their id order. A missing parent or a cycle means the tree cannot
/// come from a valid model, so the diff does not fit.
fn sort_by_depth(nodes: &mut Vec<&Node>, tree: &BTreeMap<Id, Node>, deepest_first: bool) -> Result<(), Error> {
    let mut keyed = Vec::with_capacity(nodes.len());
    for node in nodes.drain(..) {
        keyed.push((depth(node, tree)?, node));
    }
    keyed.sort_by_key(|(depth, _)| *depth);
    if deepest_first {
        keyed.reverse();
    }
    nodes.extend(keyed.into_iter().map(|(_, node)| node));
    Ok(())
}

fn depth(node: &Node, tree: &BTreeMap<Id, Node>) -> Result<usize, Error> {
    let mut steps = 0;
    let mut cursor = node.parent_id.as_ref();
    while let Some(parent) = cursor {
        steps += 1;
        if steps > tree.len() {
            return Err(Error::DiffDoesNotFit(Ref::Node(node.id.clone())));
        }
        cursor = tree.get(parent).ok_or_else(|| Error::DiffDoesNotFit(Ref::Node(node.id.clone())))?.parent_id.as_ref();
    }
    Ok(steps)
}
