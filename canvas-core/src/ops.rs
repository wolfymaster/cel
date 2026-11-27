use std::slice;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::{ApplyError, Error};
use crate::schema::{Edge, EdgePatch, Id, Model, Node, NodePatch, STATECHART_KIND};
use crate::statechart::Statechart;

/// The command set shared by the UI and agents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Op {
    AddNode {
        node: Node,
    },
    UpdateNode {
        id: Id,
        patch: NodePatch,
    },
    RemoveNode {
        id: Id,
    },
    AddEdge {
        edge: Edge,
    },
    UpdateEdge {
        id: Id,
        patch: EdgePatch,
    },
    RemoveEdge {
        id: Id,
    },
    /// Creates or replaces the machine of `node`, which must exist and be of kind `statechart`.
    SetMachine {
        node: Id,
        chart: Statechart,
    },
    RemoveMachine {
        node: Id,
    },
}

/// Applies a batch atomically: works on a copy and returns it only if every op succeeded, so a
/// rejected batch changes nothing. Removal is strict (no cascade), which keeps every deleted edge
/// visible as its own op in a layer's diff.
pub fn apply_ops(model: &Model, ops: &[Op]) -> Result<Model, ApplyError> {
    let mut work = model.clone();
    for (index, op) in ops.iter().enumerate() {
        apply_one(&mut work, op).map_err(|source| ApplyError { index, source })?;
    }
    Ok(work)
}

/// Same as `apply_ops` for ops that have not been parsed yet (HTTP and MCP bodies). A value that
/// is not a valid op fails at its own index like any other rejected op.
pub fn apply_raw_ops(model: &Model, raw: &[serde_json::Value]) -> Result<Model, ApplyError> {
    let mut ops = Vec::with_capacity(raw.len());
    for (index, value) in raw.iter().enumerate() {
        let op = serde_json::from_value::<Op>(value.clone())
            .map_err(|e| ApplyError { index, source: Error::InvalidOp(e.to_string()) })?;
        ops.push(op);
    }
    apply_ops(model, &ops)
}

/// Applies one op in isolation, for callers that stream ops and report per-op outcomes.
pub fn apply_op(model: &Model, op: &Op) -> Result<Model, ApplyError> {
    apply_ops(model, slice::from_ref(op))
}

fn apply_one(model: &mut Model, op: &Op) -> Result<(), Error> {
    match op {
        Op::AddNode { node } => add_node(model, node),
        Op::UpdateNode { id, patch } => update_node(model, id, patch),
        Op::RemoveNode { id } => remove_node(model, id),
        Op::AddEdge { edge } => add_edge(model, edge),
        Op::UpdateEdge { id, patch } => update_edge(model, id, patch),
        Op::RemoveEdge { id } => model.edges.remove(id).map(|_| ()).ok_or_else(|| Error::UnknownEdge(id.clone())),
        Op::SetMachine { node, chart } => set_machine(model, node, chart),
        Op::RemoveMachine { node } => {
            model.machines.remove(node).map(|_| ()).ok_or_else(|| Error::UnknownMachine(node.clone()))
        }
    }
}

fn add_node(model: &mut Model, node: &Node) -> Result<(), Error> {
    if model.nodes.contains_key(&node.id) {
        return Err(Error::DuplicateNode(node.id.clone()));
    }
    if let Some(parent) = &node.parent_id
        && !model.nodes.contains_key(parent)
    {
        return Err(Error::UnknownParent { node: node.id.clone(), parent: parent.clone() });
    }
    model.nodes.insert(node.id.clone(), node.clone());
    Ok(())
}

fn update_node(model: &mut Model, id: &Id, patch: &NodePatch) -> Result<(), Error> {
    let current = model.nodes.get(id).ok_or_else(|| Error::UnknownNode(id.clone()))?;
    let next = current.patched(patch);
    if let Some(parent) = &next.parent_id {
        if !model.nodes.contains_key(parent) {
            return Err(Error::UnknownParent { node: id.clone(), parent: parent.clone() });
        }
        if model.is_ancestor_or_self(id, parent) {
            return Err(Error::Cycle(id.clone()));
        }
    }
    if model.machines.contains_key(id) && next.kind.as_str() != STATECHART_KIND {
        return Err(Error::WrongKindForMachine { node: id.clone(), kind: next.kind.as_str().to_owned() });
    }
    model.nodes.insert(id.clone(), next);
    Ok(())
}

fn set_machine(model: &mut Model, node: &Id, chart: &Statechart) -> Result<(), Error> {
    let owner = model.nodes.get(node).ok_or_else(|| Error::UnknownNode(node.clone()))?;
    if owner.kind.as_str() != STATECHART_KIND {
        return Err(Error::WrongKindForMachine { node: node.clone(), kind: owner.kind.as_str().to_owned() });
    }
    chart.canonical()?;
    model.machines.insert(node.clone(), chart.clone());
    Ok(())
}

fn remove_node(model: &mut Model, id: &Id) -> Result<(), Error> {
    if !model.nodes.contains_key(id) {
        return Err(Error::UnknownNode(id.clone()));
    }
    if let Some(child) = model.nodes.values().find(|n| n.parent_id.as_ref() == Some(id)) {
        return Err(Error::HasChildren { node: id.clone(), child: child.id.clone() });
    }
    if let Some(edge) = model.edges.values().find(|e| &e.from == id || &e.to == id) {
        return Err(Error::HasEdges { node: id.clone(), edge: edge.id.clone() });
    }
    if model.machines.contains_key(id) {
        return Err(Error::HasMachine(id.clone()));
    }
    model.nodes.remove(id);
    Ok(())
}

fn require_endpoints(model: &Model, edge: &Edge) -> Result<(), Error> {
    for endpoint in [&edge.from, &edge.to] {
        if !model.nodes.contains_key(endpoint) {
            return Err(Error::DanglingEdge { edge: edge.id.clone(), node: endpoint.clone() });
        }
    }
    Ok(())
}

fn add_edge(model: &mut Model, edge: &Edge) -> Result<(), Error> {
    if model.edges.contains_key(&edge.id) {
        return Err(Error::DuplicateEdge(edge.id.clone()));
    }
    require_endpoints(model, edge)?;
    model.edges.insert(edge.id.clone(), edge.clone());
    Ok(())
}

fn update_edge(model: &mut Model, id: &Id, patch: &EdgePatch) -> Result<(), Error> {
    let current = model.edges.get(id).ok_or_else(|| Error::UnknownEdge(id.clone()))?;
    let next = current.patched(patch);
    require_endpoints(model, &next)?;
    model.edges.insert(id.clone(), next);
    Ok(())
}
