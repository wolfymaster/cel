mod common;
mod strategies;

use std::cell::Cell;

use canvas_core::{
    Change, ChangeKind, Diff, Edge, Element, Error, Model, Node, Op, Ref, STATECHART_KIND, apply_ops, diff, diff_to_ops,
};
use common::{evolve, id, kind};
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{Config, TestRunner};
use strategies::{chart, model_and_moves, ops, short_ops};

const CASES: u32 = 500;
const MIN_PER_BRANCH: u32 = 20;

fn node(raw_id: &str, node_kind: &str, parent: Option<&str>) -> Node {
    Node {
        id: id(raw_id),
        kind: kind(node_kind),
        name: String::new(),
        parent_id: parent.map(id),
        tags: Vec::new(),
        contract: String::new(),
        code_refs: Vec::new(),
        notes: String::new(),
        props: Default::default(),
    }
}

fn edge(raw_id: &str, from: &str, to: &str) -> Edge {
    Edge { id: id(raw_id), from: id(from), to: id(to), kind: kind("k"), label: String::new() }
}

fn tree(nodes: &[(&str, Option<&str>)]) -> Vec<Op> {
    nodes.iter().map(|(n, parent)| Op::AddNode { node: node(n, "k", *parent) }).collect()
}

fn assert_round_trips(name: &str, base: &Model, branch: &Model) {
    let ops = diff_to_ops(base, &diff(base, branch)).unwrap_or_else(|e| panic!("{name}: {e}"));
    assert_eq!(apply_ops(base, &ops).unwrap_or_else(|e| panic!("{name}: {e}")), *branch, "{name}");
}

/// The ordering traps from the spec, each as a (base, branch) pair of valid models.
#[test]
fn test_diff_to_ops_tricky_orderings_table() {
    let flat = || evolve(&Model::new(), &tree(&[("a", None), ("b", Some("a")), ("c", Some("b"))]));
    let with_edges = |m: &Model| {
        evolve(m, &[Op::AddEdge { edge: edge("e1", "a", "b") }, Op::AddEdge { edge: edge("e2", "b", "c") }])
    };
    let reparent = |m: &Model, node_id: &str, parent: Option<&str>| {
        let patch = canvas_core::NodePatch { parent_id: Some(parent.map(id)), ..Default::default() };
        evolve(m, &[Op::UpdateNode { id: id(node_id), patch }])
    };
    let with_machine = evolve(
        &Model::new(),
        &[
            Op::AddNode { node: node("m", STATECHART_KIND, None) },
            Op::SetMachine { node: id("m"), chart: chart_value() },
        ],
    );

    let swapped = evolve(&Model::new(), &tree(&[("b", None), ("a", Some("b"))]));
    let base_ab = evolve(&Model::new(), &tree(&[("a", None), ("b", Some("a"))]));

    let cases: Vec<(&str, Model, Model)> = vec![
        ("swap a>b into b>a", base_ab.clone(), swapped),
        ("remove a whole subtree with edges", with_edges(&flat()), Model::new()),
        (
            "add a whole subtree, child sorted before parent by id",
            Model::new(),
            evolve(&Model::new(), &tree(&[("z", None), ("a", Some("z")), ("b", Some("a"))])),
        ),
        (
            "move child out then remove its parent",
            flat(),
            evolve(&Model::new(), &tree(&[("b", None), ("c", Some("b"))])),
        ),
        (
            "move a node under a brand new parent",
            base_ab.clone(),
            reparent(&evolve(&base_ab, &tree(&[("n", None)])), "b", Some("n")),
        ),
        (
            "rotate three nodes",
            flat(),
            evolve(&Model::new(), &tree(&[("c", None), ("a", Some("c")), ("b", Some("a"))])),
        ),
        (
            "edge re-pointed away from a removed node",
            with_edges(&flat()),
            evolve(&Model::new(), &tree(&[("a", None), ("b", Some("a"))])),
        ),
        ("remove machine together with its node", with_machine.clone(), Model::new()),
        ("add node and machine", Model::new(), with_machine.clone()),
        (
            "machine node turns plain while machine goes",
            with_machine,
            evolve(&Model::new(), &[Op::AddNode { node: node("m", "service", None) }]),
        ),
        ("reparent without other change", flat(), reparent(&flat(), "c", None)),
    ];
    for (name, base, branch) in cases {
        assert_round_trips(name, &base, &branch);
    }
}

/// Notes-only and props-only edits count as modifications, and the emitted ops replay them.
#[test]
fn test_diff_notes_and_props_changes_are_modified_and_round_trip() {
    let base = evolve(&Model::new(), &tree(&[("a", None)]));
    let cases: Vec<(&str, canvas_core::NodePatch)> = vec![
        ("notes only", canvas_core::NodePatch { notes: Some("why".to_owned()), ..Default::default() }),
        (
            "props only",
            canvas_core::NodePatch {
                props: Some([("severity".to_owned(), "must".to_owned())].into_iter().collect()),
                ..Default::default()
            },
        ),
    ];
    for (name, patch) in cases {
        let branch = evolve(&base, &[Op::UpdateNode { id: id("a"), patch }]);
        let changes = diff(&base, &branch);
        assert_eq!(changes.get(&Ref::Node(id("a"))).map(|c| c.kind), Some(ChangeKind::Modified), "{name}");
        assert_round_trips(name, &base, &branch);
    }
}

fn chart_value() -> canvas_core::Statechart {
    let mut runner = TestRunner::deterministic();
    chart().new_tree(&mut runner).expect("chart strategy yields").current()
}

#[test]
fn test_diff_to_ops_rejects_diffs_that_do_not_fit_the_base() {
    let base = evolve(&Model::new(), &tree(&[("a", None)]));
    let ghost = node("ghost", "k", None);
    let existing = node("a", "k", None);
    let change = |kind, after: Option<Element>| Change { kind, after };
    let cases: Vec<(&str, Ref, Change)> = vec![
        (
            "modified node the base lacks",
            Ref::Node(id("ghost")),
            change(ChangeKind::Modified, Some(Element::Node(ghost.clone()))),
        ),
        ("removed node the base lacks", Ref::Node(id("ghost")), change(ChangeKind::Removed, None)),
        ("removed edge the base lacks", Ref::Edge(id("e")), change(ChangeKind::Removed, None)),
        ("removed machine the base lacks", Ref::Machine(id("a")), change(ChangeKind::Removed, None)),
        (
            "added node the base has",
            Ref::Node(id("a")),
            change(ChangeKind::Added, Some(Element::Node(existing.clone()))),
        ),
        ("added without an element", Ref::Node(id("n")), change(ChangeKind::Added, None)),
        (
            "element of the wrong type",
            Ref::Edge(id("n")),
            change(ChangeKind::Added, Some(Element::Node(ghost.clone()))),
        ),
        ("element with another id", Ref::Node(id("n")), change(ChangeKind::Added, Some(Element::Node(ghost)))),
        (
            "added node under a missing parent",
            Ref::Node(id("n")),
            change(ChangeKind::Added, Some(Element::Node(node("n", "k", Some("nope"))))),
        ),
    ];
    for (name, reference, change) in cases {
        let diff = Diff::from([(reference, change)]);
        assert!(matches!(diff_to_ops(&base, &diff), Err(Error::DiffDoesNotFit(_))), "{name}");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(CASES))]

    /// For any valid base and valid branch, the converted ops rebuild the branch exactly.
    #[test]
    fn test_diff_to_ops_round_trips((base, moves) in model_and_moves(), list in ops()) {
        assert_round_trips_prop(&base, &evolve(&evolve(&base, &moves), &list))?;
    }

    /// Same property on short batches, which stay on the accepting path more often.
    #[test]
    fn test_diff_to_ops_round_trips_short_batches((base, moves) in model_and_moves(), list in short_ops()) {
        assert_round_trips_prop(&base, &evolve(&evolve(&base, &moves), &list))?;
    }
}

fn assert_round_trips_prop(base: &Model, branch: &Model) -> Result<(), TestCaseError> {
    let converted =
        diff_to_ops(base, &diff(base, branch)).map_err(|e| TestCaseError::fail(format!("diff_to_ops: {e}")))?;
    let applied = apply_ops(base, &converted).map_err(|e| TestCaseError::fail(format!("apply_ops: {e}")))?;
    prop_assert_eq!(&applied, branch);
    Ok(())
}

/// Guards the round-trip property against passing vacuously: reparenting, machine changes and
/// removals must all actually show up in the generated diffs.
#[test]
fn test_diff_to_ops_generator_covers_moves_machines_and_removals() {
    let (moved_count, machine_changes, removals) = (Cell::new(0u32), Cell::new(0u32), Cell::new(0u32));
    let mut runner = TestRunner::new(Config::with_cases(CASES));
    runner
        .run(&(model_and_moves(), ops()), |((base, moves), list)| {
            let branch = evolve(&evolve(&base, &moves), &list);
            let changes = diff(&base, &branch);
            let moved = changes.iter().any(|(r, c)| match (r, &c.after) {
                (Ref::Node(n), Some(Element::Node(after))) => {
                    base.nodes.get(n).is_some_and(|b| b.parent_id != after.parent_id)
                }
                _ => false,
            });
            moved_count.set(moved_count.get() + u32::from(moved));
            machine_changes
                .set(machine_changes.get() + u32::from(changes.keys().any(|r| matches!(r, Ref::Machine(_)))));
            removals.set(removals.get() + u32::from(changes.values().any(|c| c.kind == ChangeKind::Removed)));
            Ok(())
        })
        .expect("property holds");
    assert!(moved_count.get() > MIN_PER_BRANCH, "too few re-parentings: {}", moved_count.get());
    assert!(machine_changes.get() > MIN_PER_BRANCH, "too few machine changes: {}", machine_changes.get());
    assert!(removals.get() > MIN_PER_BRANCH, "too few removals: {}", removals.get());
}
