//! Generators. Ids come from tiny pools on purpose: random ops then collide often enough that
//! duplicates, cycles, overlaps between layers and removals all actually happen.

use cel_core::{
    CodeRef, Edge, EdgePatch, Id, Model, Node, NodePatch, Op, State, StateKind, Statechart, Transition, Trigger,
};
use proptest::collection::vec;
use proptest::option;
use proptest::prelude::*;
use proptest::sample::{select, subsequence};

use crate::common::{evolve, id, kind};

const SHORT_BATCH_MAX: usize = 3;
const MOVE_BATCH_MAX: usize = 6;

pub fn node_id() -> impl Strategy<Value = Id> {
    select(vec!["a", "b", "c", "d", "e"]).prop_map(id)
}

pub fn edge_id() -> impl Strategy<Value = Id> {
    select(vec!["x", "y", "z"]).prop_map(id)
}

fn parent() -> impl Strategy<Value = Option<Id>> {
    prop_oneof![2 => Just(None), 1 => node_id().prop_map(Some)]
}

fn code_ref() -> impl Strategy<Value = CodeRef> {
    (select(vec!["a.ts", "b.ts"]), select(vec!["f", "g"])).prop_map(|(path, symbol)| CodeRef {
        codebase: None,
        path: path.to_owned(),
        symbol: symbol.to_owned(),
    })
}

fn node() -> impl Strategy<Value = Node> {
    (
        node_id(),
        select(vec!["system", "service", "statechart"]),
        select(vec!["", "N1", "N2"]),
        parent(),
        subsequence(vec!["t1", "t2"], 0..=2),
        select(vec!["", "c1"]),
        vec(code_ref(), 0..=2),
        select(vec!["", "why"]),
        proptest::collection::btree_map(select(vec!["source", "severity"]), select(vec!["a", "must"]), 0..=2),
    )
        .prop_map(|(id, k, name, parent_id, tags, contract, code_refs, notes, props)| Node {
            id,
            kind: kind(k),
            name: name.to_owned(),
            parent_id,
            tags: tags.into_iter().map(str::to_owned).collect(),
            contract: contract.to_owned(),
            code_refs,
            notes: notes.to_owned(),
            props: props.into_iter().map(|(k, v)| (k.to_owned(), v.to_owned())).collect(),
        })
}

fn edge() -> impl Strategy<Value = Edge> {
    (edge_id(), node_id(), node_id(), select(vec!["calls", "reads"]), select(vec!["", "l"]))
        .prop_map(|(id, from, to, k, label)| Edge { id, from, to, kind: kind(k), label: label.to_owned() })
}

fn node_patch() -> impl Strategy<Value = NodePatch> {
    (option::of(select(vec!["", "N3"])), option::of(parent()), option::of(select(vec!["system", "statechart"])))
        .prop_map(|(name, parent_id, k)| NodePatch {
            name: name.map(str::to_owned),
            parent_id,
            kind: k.map(kind),
            ..NodePatch::default()
        })
}

fn edge_patch() -> impl Strategy<Value = EdgePatch> {
    (option::of(node_id()), option::of(node_id()), option::of(select(vec!["", "l2"])))
        .prop_map(|(from, to, label)| EdgePatch { from, to, label: label.map(str::to_owned), ..EdgePatch::default() })
}

fn leaf(raw: &str, kind: StateKind) -> State {
    State {
        id: id(raw),
        name: raw.to_owned(),
        kind,
        initial: None,
        entry: Vec::new(),
        exit: Vec::new(),
        transitions: Vec::new(),
        states: Vec::new(),
    }
}

/// One of two small valid charts: a lone state, or a compound with a self-loop on its child.
pub fn chart() -> impl Strategy<Value = Statechart> {
    prop_oneof![
        Just(Statechart { root: leaf("r", StateKind::Atomic) }),
        Just({
            let mut child = leaf("c", StateKind::Atomic);
            child.transitions = vec![Transition {
                id: id("t"),
                trigger: Trigger::Event("GO".to_owned()),
                target: Some(id("c")),
                guard: None,
                actions: Vec::new(),
            }];
            let mut root = leaf("r", StateKind::Compound);
            root.initial = Some(id("c"));
            root.states = vec![child];
            Statechart { root }
        }),
    ]
}

pub fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        node().prop_map(|node| Op::AddNode { node }),
        (node_id(), node_patch()).prop_map(|(id, patch)| Op::UpdateNode { id, patch }),
        node_id().prop_map(|id| Op::RemoveNode { id }),
        edge().prop_map(|edge| Op::AddEdge { edge }),
        (edge_id(), edge_patch()).prop_map(|(id, patch)| Op::UpdateEdge { id, patch }),
        edge_id().prop_map(|id| Op::RemoveEdge { id }),
        (node_id(), chart()).prop_map(|(node, chart)| Op::SetMachine { node, chart }),
        node_id().prop_map(|node| Op::RemoveMachine { node }),
    ]
}

/// A model together with re-parentings of nodes that exist in it (including to the top level), so
/// batches reliably contain moves and swaps instead of rejected updates of absent nodes.
pub fn model_and_moves() -> impl Strategy<Value = (Model, Vec<Op>)> {
    model().prop_flat_map(|base| {
        let ids: Vec<Id> = base.nodes.keys().cloned().collect();
        let moves = if ids.is_empty() {
            Just(Vec::new()).boxed()
        } else {
            let parents = prop_oneof![1 => Just(None), 3 => select(ids.clone()).prop_map(Some)];
            vec(
                (select(ids), parents).prop_map(|(id, parent_id)| Op::UpdateNode {
                    id,
                    patch: NodePatch { parent_id: Some(parent_id), ..NodePatch::default() },
                }),
                0..=MOVE_BATCH_MAX,
            )
            .boxed()
        };
        (Just(base), moves)
    })
}

pub fn ops() -> impl Strategy<Value = Vec<Op>> {
    vec(op(), 0..=24)
}

/// Short batches: long random ones almost always hit a rejection, so these keep the accepting path
/// well represented.
pub fn short_ops() -> impl Strategy<Value = Vec<Op>> {
    vec(op(), 0..=SHORT_BATCH_MAX)
}

pub fn model() -> impl Strategy<Value = Model> {
    ops().prop_map(|list| evolve(&Model::new(), &list))
}
