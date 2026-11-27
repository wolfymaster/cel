mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use canvas_core::{
    Edge, EdgePatch, Error, Id, Issue, Layer, Model, Node, NodePatch, Op, Ref, apply_ops, apply_raw_ops, canonical,
    deserialize, diff, merge, serialize,
};
use common::{evolve, id, kind};
use serde_json::json;

fn node(raw_id: &str, parent: Option<&str>) -> Node {
    Node {
        id: id(raw_id),
        kind: kind("k"),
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

/// a (top level) > b, with edge e1: a -> b.
fn base() -> Model {
    evolve(
        &Model::new(),
        &[
            Op::AddNode { node: node("a", None) },
            Op::AddNode { node: node("b", Some("a")) },
            Op::AddEdge { edge: edge("e1", "a", "b") },
        ],
    )
}

#[test]
fn test_apply_ops_rejections_table() {
    type Check = fn(&Error) -> bool;
    let cases: Vec<(&str, Vec<Op>, Check)> = vec![
        ("update of unknown node", vec![Op::UpdateNode { id: id("q"), patch: NodePatch::default() }], |e| {
            matches!(e, Error::UnknownNode(_))
        }),
        ("duplicate node", vec![Op::AddNode { node: node("a", None) }], |e| matches!(e, Error::DuplicateNode(_))),
        ("duplicate edge", vec![Op::AddEdge { edge: edge("e1", "a", "b") }], |e| matches!(e, Error::DuplicateEdge(_))),
        ("unknown parent on add", vec![Op::AddNode { node: node("c", Some("q")) }], |e| {
            matches!(e, Error::UnknownParent { .. })
        }),
        (
            "cycle through a descendant",
            vec![Op::UpdateNode {
                id: id("a"),
                patch: NodePatch { parent_id: Some(Some(id("b"))), ..NodePatch::default() },
            }],
            |e| matches!(e, Error::Cycle(_)),
        ),
        (
            "node as its own parent",
            vec![Op::UpdateNode {
                id: id("a"),
                patch: NodePatch { parent_id: Some(Some(id("a"))), ..NodePatch::default() },
            }],
            |e| matches!(e, Error::Cycle(_)),
        ),
        ("edge into unknown node", vec![Op::AddEdge { edge: edge("e2", "a", "q") }], |e| {
            matches!(e, Error::DanglingEdge { .. })
        }),
        (
            "edge update into unknown node",
            vec![Op::UpdateEdge { id: id("e1"), patch: EdgePatch { to: Some(id("q")), ..EdgePatch::default() } }],
            |e| matches!(e, Error::DanglingEdge { .. }),
        ),
        ("update of unknown edge", vec![Op::UpdateEdge { id: id("nope"), patch: EdgePatch::default() }], |e| {
            matches!(e, Error::UnknownEdge(_))
        }),
        ("remove node with children", vec![Op::RemoveNode { id: id("a") }], |e| matches!(e, Error::HasChildren { .. })),
        ("remove node with edges", vec![Op::RemoveNode { id: id("b") }], |e| matches!(e, Error::HasEdges { .. })),
        (
            "second op fails, first rolled back",
            vec![Op::AddNode { node: node("c", None) }, Op::RemoveEdge { id: id("nope") }],
            |e| matches!(e, Error::UnknownEdge(_)),
        ),
    ];

    let start = base();
    for (name, ops, check) in cases {
        let err = apply_ops(&start, &ops).expect_err(name);
        assert!(check(&err.source), "{name}: got {err}");
        assert_eq!(start, base(), "{name}: input model changed");
    }
}

#[test]
fn test_apply_ops_rolls_back_to_failing_index() {
    let ops = [Op::AddNode { node: node("c", None) }, Op::RemoveEdge { id: id("nope") }];
    let err = apply_ops(&base(), &ops).expect_err("second op fails");
    assert_eq!(err.index, 1);
}

#[test]
fn test_apply_ops_update_edge_changes_label_and_endpoints() {
    let with_c = evolve(&base(), &[Op::AddNode { node: node("c", None) }]);
    let patch = EdgePatch { to: Some(id("c")), label: Some("now to c".into()), ..EdgePatch::default() };
    let next = apply_ops(&with_c, &[Op::UpdateEdge { id: id("e1"), patch }]).expect("valid update");
    let updated = &next.edges[&id("e1")];
    assert_eq!((updated.to.as_str(), updated.label.as_str()), ("c", "now to c"));
}

#[test]
fn test_apply_ops_patch_distinguishes_absent_parent_from_null() {
    let detach = json!({ "op": "update_node", "id": "b", "patch": { "parent_id": null } });
    let rename = json!({ "op": "update_node", "id": "b", "patch": { "name": "B" } });

    let detached = apply_raw_ops(&base(), &[detach]).expect("detach");
    assert_eq!(detached.nodes[&id("b")].parent_id, None);

    let renamed = apply_raw_ops(&base(), &[rename]).expect("rename");
    assert_eq!(renamed.nodes[&id("b")].parent_id, Some(id("a")));
}

#[test]
fn test_apply_raw_ops_rejects_malformed_ops_at_their_index() {
    let cases = [
        ("path-unsafe id", json!({ "op": "add_node", "node": { "id": "../x" } })),
        ("unknown op", json!({ "op": "explode", "id": "a" })),
        ("unknown field", json!({ "op": "remove_edge", "id": "e1", "force": true })),
        (
            "empty kind",
            json!({ "op": "add_edge", "edge": { "id": "e2", "from": "a", "to": "b", "kind": "", "label": "" } }),
        ),
    ];
    for (name, bad) in cases {
        let ok = json!({ "op": "remove_edge", "id": "e1" });
        let err = apply_raw_ops(&base(), &[ok, bad]).expect_err(name);
        assert_eq!(err.index, 1, "{name}");
        assert!(matches!(err.source, Error::InvalidOp(_)), "{name}: {err}");
    }
}

#[test]
fn test_id_new_accepts_and_rejects() {
    for ok in ["a", "A9", "node-1", "node_1", &"a".repeat(64)] {
        assert!(Id::new(ok).is_ok(), "{ok}");
    }
    for bad in ["", "-a", "_a", "a b", "a/b", "../x", "é", &"a".repeat(65)] {
        assert!(matches!(Id::new(bad), Err(Error::InvalidId(_))), "{bad:?}");
    }
    assert!(matches!("a b".parse::<Id>(), Err(Error::InvalidId(_))));
}

/// Spike finding: layers can be disjoint element by element and still merge into a broken model.
#[test]
fn test_merge_reports_semantic_conflict_between_disjoint_layers() {
    let start = base();
    let removes_b = evolve(&start, &[Op::RemoveEdge { id: id("e1") }, Op::RemoveNode { id: id("b") }]);
    let adds_edge_to_b = evolve(&start, &[Op::AddEdge { edge: edge("e2", "a", "b") }]);
    let a = Layer { name: "removes-b".into(), changes: diff(&start, &removes_b) };
    let b = Layer { name: "edge-to-b".into(), changes: diff(&start, &adds_edge_to_b) };

    let merged = merge(&start, &[a, b]);
    assert!(merged.conflicts.is_empty(), "element sets are disjoint: {:?}", merged.conflicts);
    assert!(
        merged.issues.contains(&Issue::DanglingEdge { edge: id("e2"), node: id("b") }),
        "issues: {:?}",
        merged.issues
    );
}

/// Documents the current conflict policy: touching the same element is a conflict even when both
/// layers make the identical change.
#[test]
fn test_merge_flags_identical_changes_as_conflicts() {
    let start = base();
    let renamed = evolve(
        &start,
        &[Op::UpdateNode { id: id("a"), patch: NodePatch { name: Some("A".into()), ..NodePatch::default() } }],
    );
    let layer = |name: &str| Layer { name: name.into(), changes: diff(&start, &renamed) };
    let merged = merge(&start, &[layer("one"), layer("two")]);
    assert_eq!(merged.conflicts, vec![Ref::Node(id("a"))]);
    assert!(merged.issues.is_empty());
}

#[test]
fn test_serialize_keys_are_sorted_in_the_text() {
    let files = serialize(&base()).expect("serializes");
    let text = &files[".canvas/nodes/a.json"];
    let keys: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with("  \""))
        .map(|l| l.trim_start().split('"').nth(1).expect("quoted key"))
        .collect();
    let mut sorted = keys.clone();
    sorted.sort_unstable();
    assert_eq!(keys, sorted);
    assert_eq!(keys.first(), Some(&"code_refs"));
}

#[test]
fn test_deserialize_rejects_bad_input_table() {
    let a = canonical(&node("a", None)).expect("encodes");
    let b_with_missing_parent = canonical(&node("b", Some("zzz"))).expect("encodes");
    let dangling_edge = canonical(&edge("x", "a", "b")).expect("encodes");
    type Case<'a> = (&'a str, &'a str, String, fn(&Error) -> bool);
    let cases: Vec<Case> = vec![
        ("truncated JSON", ".canvas/nodes/a.json", "{".into(), |e| matches!(e, Error::BadJson { .. })),
        ("id differs from file name", ".canvas/nodes/b.json", a.clone(), |e| matches!(e, Error::IdMismatch { .. })),
        ("path outside .canvas", "other/x.json", "{}".into(), |e| matches!(e, Error::UnexpectedPath(_))),
        ("unknown directory", ".canvas/other/a.json", a.clone(), |e| matches!(e, Error::UnexpectedPath(_))),
        ("path-unsafe file name", ".canvas/nodes/a b.json", a.clone(), |e| matches!(e, Error::UnexpectedPath(_))),
        ("missing extension", ".canvas/nodes/a", a.clone(), |e| matches!(e, Error::UnexpectedPath(_))),
        ("nested path", ".canvas/nodes/a/b.json", a.clone(), |e| matches!(e, Error::UnexpectedPath(_))),
        ("sibling directory with the prefix", ".canvasx/nodes/a.json", a.clone(), |e| {
            matches!(e, Error::UnexpectedPath(_))
        }),
        ("empty stem", ".canvas/nodes/.json", a.clone(), |e| matches!(e, Error::UnexpectedPath(_))),
        ("double extension", ".canvas/nodes/a.json.json", a.clone(), |e| matches!(e, Error::UnexpectedPath(_))),
        ("machines dir without a file", ".canvas/machines", "{}".into(), |e| matches!(e, Error::UnexpectedPath(_))),
        ("machine file with unknown fields", ".canvas/machines/a.json", "{\"root\": {}, \"extra\": 1}".into(), |e| {
            matches!(e, Error::BadJson { .. })
        }),
        ("unknown field", ".canvas/nodes/a.json", a.replace("\"id\"", "\"extra\": 1,\n  \"id\""), |e| {
            matches!(e, Error::BadJson { .. })
        }),
        ("dangling edge", ".canvas/edges/x.json", dangling_edge, |e| matches!(e, Error::InvalidModel(_))),
        ("unknown parent", ".canvas/nodes/b.json", b_with_missing_parent, |e| matches!(e, Error::InvalidModel(_))),
    ];
    for (name, path, text, check) in cases {
        let files = BTreeMap::from([(path.to_owned(), text)]);
        let err = deserialize(&files).expect_err(name);
        assert!(check(&err), "{name}: got {err}");
    }
}

fn write_tree(root: &Path, files: &BTreeMap<String, String>) {
    for (path, text) in files {
        let target = root.join(path);
        fs::create_dir_all(target.parent().expect("file has a parent")).expect("mkdir");
        fs::write(target, text).expect("write");
    }
}

fn read_tree(root: &Path) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    for sub in ["nodes", "edges", "machines"] {
        let dir = root.join(".canvas").join(sub);
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let entry = entry.expect("dir entry");
            let name = entry.file_name().into_string().expect("utf-8 name");
            files.insert(format!(".canvas/{sub}/{name}"), fs::read_to_string(entry.path()).expect("read"));
        }
    }
    files
}

#[test]
fn test_serialize_round_trips_through_disk() {
    let model = evolve(
        &base(),
        &[Op::UpdateNode {
            id: id("a"),
            patch: NodePatch {
                name: Some("A".into()),
                tags: Some(vec!["x".into()]),
                contract: Some("c".into()),
                ..NodePatch::default()
            },
        }],
    );
    let dir = tempfile::tempdir().expect("tempdir");
    write_tree(dir.path(), &serialize(&model).expect("serializes"));
    let back = deserialize(&read_tree(dir.path())).expect("reads back");
    assert_eq!(back, model);
}

#[test]
fn test_id_new_rejects_windows_reserved_stems_in_any_case() {
    let reserved = ["con", "PRN", "Aux", "nul", "com1", "COM9", "lpt1", "Lpt9"];
    for raw in reserved {
        assert!(matches!(Id::new(raw), Err(Error::ReservedId(_))), "{raw}");
    }
    for raw in ["com0", "com10", "console", "lpt", "conn", "a-con", "con_"] {
        assert!(Id::new(raw).is_ok(), "{raw}");
    }
}

#[test]
fn test_validate_and_deserialize_reject_ids_differing_only_by_case() {
    type Case = (&'static str, Model, &'static str);
    let nodes = evolve(&Model::new(), &[Op::AddNode { node: node("a", None) }, Op::AddNode { node: node("A", None) }]);
    let edges = evolve(&nodes, &[Op::AddEdge { edge: edge("x", "a", "A") }, Op::AddEdge { edge: edge("X", "a", "A") }]);
    let cases: Vec<Case> = vec![("nodes", nodes, "node"), ("edges", edges, "edge")];
    for (name, model, element) in cases {
        let issues = model.validate();
        assert!(
            issues.iter().any(|i| matches!(i, Issue::IdCaseCollision { element: e, .. } if *e == element)),
            "{name}: {issues:?}"
        );
        let files = serialize(&model).expect("serializes");
        let err = deserialize(&files).expect_err(name);
        assert!(
            matches!(&err, Error::InvalidModel(i) if i.iter().any(|x| matches!(x, Issue::IdCaseCollision { .. }))),
            "{name}: {err}"
        );
    }
}

#[test]
fn test_invalid_model_message_lists_the_issues() {
    let files =
        BTreeMap::from([(".canvas/nodes/b.json".to_owned(), canonical(&node("b", Some("zzz"))).expect("encodes"))]);
    let message = deserialize(&files).expect_err("unknown parent").to_string();
    assert!(message.contains("1 issues") && message.contains("unknown parent zzz"), "{message}");
}
