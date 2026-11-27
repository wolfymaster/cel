mod common;

use std::collections::BTreeMap;

use canvas_core::{
    ChangeKind, Element, Error, Issue, Layer, Model, Node, Op, Ref, STATECHART_KIND, State, StateKind, Statechart,
    apply_ops, deserialize, diff, merge, serialize,
};
use common::{evolve, id, kind};

fn node(raw_id: &str, node_kind: &str) -> Node {
    Node {
        id: id(raw_id),
        kind: kind(node_kind),
        name: String::new(),
        parent_id: None,
        tags: Vec::new(),
        contract: String::new(),
        code_refs: Vec::new(),
        notes: String::new(),
        props: Default::default(),
    }
}

fn chart(root: &str) -> Statechart {
    Statechart {
        root: State {
            id: id(root),
            name: root.to_owned(),
            kind: StateKind::Atomic,
            initial: None,
            entry: Vec::new(),
            exit: Vec::new(),
            transitions: Vec::new(),
            states: Vec::new(),
        },
    }
}

/// A broken chart: an atomic state cannot have an initial child.
fn broken_chart() -> Statechart {
    let mut bad = chart("r");
    bad.root.initial = Some(id("x"));
    bad
}

/// Node `m` of kind statechart owning a machine, plus a plain service `s`.
fn base() -> Model {
    evolve(
        &Model::new(),
        &[
            Op::AddNode { node: node("m", STATECHART_KIND) },
            Op::AddNode { node: node("s", "service") },
            Op::SetMachine { node: id("m"), chart: chart("r") },
        ],
    )
}

#[test]
fn test_serialize_round_trips_machines_to_the_machines_dir() {
    let model = base();
    let files = serialize(&model).expect("serializes");
    assert!(files.contains_key(".canvas/machines/m.json"));
    assert_eq!(deserialize(&files).expect("round trips"), model);
}

#[test]
fn test_deserialize_rejects_inconsistent_machine_files() {
    let machine_text = serialize(&base()).expect("serializes")[".canvas/machines/m.json"].clone();
    type Check = fn(&Error) -> bool;
    let cases: Vec<(&str, &str, Check)> = vec![
        (
            "orphan machine",
            ".canvas/machines/ghost.json",
            |e| matches!(e, Error::InvalidModel(i) if matches!(i[..], [Issue::MachineWithoutNode(_)])),
        ),
        (
            "wrong-kind owner",
            ".canvas/machines/s.json",
            |e| matches!(e, Error::InvalidModel(i) if matches!(i[..], [Issue::MachineOnWrongKind { .. }])),
        ),
        ("unsafe file stem", ".canvas/machines/a b.json", |e| matches!(e, Error::UnexpectedPath(_))),
    ];
    for (name, path, check) in cases {
        let mut files = serialize(&base()).expect("serializes");
        files.insert(path.to_owned(), machine_text.clone());
        let err = deserialize(&files).expect_err(name);
        assert!(check(&err), "{name}: got {err}");
    }
}

#[test]
fn test_deserialize_rejects_bad_machine_content() {
    let mut files = serialize(&base()).expect("serializes");
    files.insert(".canvas/machines/m.json".to_owned(), "{".to_owned());
    assert!(matches!(deserialize(&files), Err(Error::BadJson { .. })));

    let mut files = serialize(&base()).expect("serializes");
    files.insert(".canvas/machines/m.json".to_owned(), canvas_core::canonical(&broken_chart()).expect("encodes"));
    let err = deserialize(&files).expect_err("chart fails canonical");
    assert!(matches!(err, Error::InvalidModel(i) if matches!(i[..], [Issue::InvalidMachine { .. }])));
}

#[test]
fn test_apply_ops_machine_rejections_table() {
    type Check = fn(&Error) -> bool;
    let cases: Vec<(&str, Vec<Op>, Check)> = vec![
        ("machine on unknown node", vec![Op::SetMachine { node: id("q"), chart: chart("r") }], |e| {
            matches!(e, Error::UnknownNode(_))
        }),
        ("machine on wrong kind", vec![Op::SetMachine { node: id("s"), chart: chart("r") }], |e| {
            matches!(e, Error::WrongKindForMachine { .. })
        }),
        ("invalid chart", vec![Op::SetMachine { node: id("m"), chart: broken_chart() }], |e| {
            matches!(e, Error::InvalidState { .. })
        }),
        ("remove missing machine", vec![Op::RemoveMachine { node: id("s") }], |e| {
            matches!(e, Error::UnknownMachine(_))
        }),
        ("remove node that owns a machine", vec![Op::RemoveNode { id: id("m") }], |e| {
            matches!(e, Error::HasMachine(_))
        }),
        (
            "change kind away from statechart while owning a machine",
            vec![Op::UpdateNode {
                id: id("m"),
                patch: canvas_core::NodePatch { kind: Some(kind("service")), ..Default::default() },
            }],
            |e| matches!(e, Error::WrongKindForMachine { .. }),
        ),
    ];
    let start = base();
    for (name, ops, check) in cases {
        let err = apply_ops(&start, &ops).expect_err(name);
        assert!(check(&err.source), "{name}: got {err}");
    }
}

#[test]
fn test_apply_ops_set_machine_replaces_and_remove_machine_unblocks_node_removal() {
    let replaced = apply_ops(&base(), &[Op::SetMachine { node: id("m"), chart: chart("r2") }]).expect("replaces");
    assert_eq!(replaced.machines[&id("m")], chart("r2"));

    let gone =
        apply_ops(&base(), &[Op::RemoveMachine { node: id("m") }, Op::RemoveNode { id: id("m") }]).expect("removes");
    assert!(gone.machines.is_empty() && !gone.nodes.contains_key(&id("m")));
}

#[test]
fn test_diff_reports_added_modified_and_removed_machines() {
    let with_both = evolve(
        &base(),
        &[Op::AddNode { node: node("n", STATECHART_KIND) }, Op::SetMachine { node: id("n"), chart: chart("r") }],
    );
    let branch = evolve(
        &with_both,
        &[Op::SetMachine { node: id("m"), chart: chart("changed") }, Op::RemoveMachine { node: id("n") }],
    );
    let added = evolve(
        &base(),
        &[Op::AddNode { node: node("p", STATECHART_KIND) }, Op::SetMachine { node: id("p"), chart: chart("r") }],
    );

    let kinds = |from: &Model, to: &Model| -> BTreeMap<Ref, ChangeKind> {
        diff(from, to).into_iter().map(|(r, c)| (r, c.kind)).collect()
    };
    assert_eq!(
        kinds(&with_both, &branch),
        BTreeMap::from([(Ref::Machine(id("m")), ChangeKind::Modified), (Ref::Machine(id("n")), ChangeKind::Removed),])
    );
    let added_diff = diff(&base(), &added);
    assert_eq!(added_diff[&Ref::Machine(id("p"))].kind, ChangeKind::Added);
    assert_eq!(added_diff[&Ref::Machine(id("p"))].after, Some(Element::Machine(chart("r"))));
}

#[test]
fn test_merge_flags_machine_whose_node_another_layer_removed() {
    let owner_gone = evolve(&base(), &[Op::RemoveMachine { node: id("m") }, Op::RemoveNode { id: id("m") }]);
    let machine_edited = evolve(&base(), &[Op::SetMachine { node: id("m"), chart: chart("edited") }]);
    let layers = [
        Layer { name: "removes-node".into(), changes: diff(&base(), &owner_gone) },
        Layer { name: "edits-machine".into(), changes: diff(&base(), &machine_edited) },
    ];
    let merged = merge(&base(), &layers);
    assert_eq!(merged.issues, vec![Issue::MachineWithoutNode(id("m"))]);
    assert_eq!(merged.conflicts, vec![Ref::Machine(id("m"))]);
}

#[test]
fn test_compose_order_changes_the_value_but_not_the_conflicts() {
    let set = |name: &str| evolve(&base(), &[Op::SetMachine { node: id("m"), chart: chart(name) }]);
    let a = Layer { name: "A".into(), changes: diff(&base(), &set("from_a")) };
    let b = Layer { name: "B".into(), changes: diff(&base(), &set("from_b")) };

    let ab = merge(&base(), &[a.clone(), b.clone()]);
    let ba = merge(&base(), &[b, a]);

    assert_eq!(ab.model.machines[&id("m")], chart("from_b"));
    assert_eq!(ba.model.machines[&id("m")], chart("from_a"));
    assert_eq!(ab.conflicts, vec![Ref::Machine(id("m"))]);
    assert_eq!(ab.conflicts, ba.conflicts);
}
