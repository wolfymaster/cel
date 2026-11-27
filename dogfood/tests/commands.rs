use std::fs;
use std::path::Path;

use dogfood::{Error, apply, check, layer};
use serde_json::json;
use tempfile::TempDir;

fn add_node(id: &str, parent: Option<&str>, path: &str) -> serde_json::Value {
    json!({"op": "add_node", "node": {
        "id": id, "kind": "service", "name": id, "parent_id": parent, "tags": [],
        "contract": "c", "code_refs": [{"path": path, "symbol": ""}]
    }})
}

fn add_edge(id: &str, from: &str, to: &str) -> serde_json::Value {
    json!({"op": "add_edge", "edge": {"id": id, "from": from, "to": to, "kind": "calls", "label": "x"}})
}

fn write_ops(dir: &Path, name: &str, ops: serde_json::Value) -> std::path::PathBuf {
    let path = dir.join(name);
    fs::write(&path, ops.to_string()).unwrap();
    path
}

fn repo_with_file() -> TempDir {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("real.txt"), "x").unwrap();
    dir
}

#[test]
fn test_check_cases() {
    let cases = [
        ("all refs resolve", "real.txt", true),
        ("missing path is reported", "gone.txt", false),
    ];
    for (name, path, clean) in cases {
        let repo = repo_with_file();
        let ops = write_ops(repo.path(), "ops.json", json!([add_node("a", None, path)]));
        apply(repo.path(), &ops).unwrap();
        let report = check(repo.path()).unwrap();
        assert_eq!(report.is_clean(), clean, "{name}");
        assert_eq!(report.node_kinds["service"], 1, "{name}");
        assert_eq!(report.unresolved.len(), usize::from(!clean), "{name}");
    }
}

#[test]
fn test_apply_rejections_leave_dir_untouched() {
    let cases = [
        ("dangling edge", json!([add_node("a", None, "real.txt"), add_edge("e", "a", "nope")])),
        ("not an array", json!({"op": "add_node"})),
    ];
    for (name, ops) in cases {
        let repo = repo_with_file();
        let file = write_ops(repo.path(), "ops.json", ops);
        assert!(apply(repo.path(), &file).is_err(), "{name}");
        assert!(!repo.path().join(".canvas").exists(), "{name}");
    }
}

#[test]
fn test_apply_removal_deletes_files() {
    let repo = repo_with_file();
    let first = write_ops(repo.path(), "1.json", json!([add_node("a", None, "real.txt"), add_node("b", Some("a"), "real.txt")]));
    apply(repo.path(), &first).unwrap();
    assert!(repo.path().join(".canvas/nodes/b.json").exists());
    let second = write_ops(repo.path(), "2.json", json!([{"op": "remove_node", "id": "b"}]));
    apply(repo.path(), &second).unwrap();
    assert!(!repo.path().join(".canvas/nodes/b.json").exists());
    assert!(repo.path().join(".canvas/nodes/a.json").exists());
}

#[test]
fn test_check_rejects_corrupt_model() {
    let repo = repo_with_file();
    let nodes = repo.path().join(".canvas/nodes");
    fs::create_dir_all(&nodes).unwrap();
    fs::write(nodes.join("a.json"), "{not json").unwrap();
    assert!(matches!(check(repo.path()), Err(Error::Canvas(_))));
}

#[test]
fn test_layer_counts_added_modified_removed() {
    let base = repo_with_file();
    let seed = write_ops(
        base.path(),
        "seed.json",
        json!([add_node("a", None, "real.txt"), add_node("b", None, "real.txt"), add_edge("e1", "a", "b")]),
    );
    apply(base.path(), &seed).unwrap();
    let branch = repo_with_file();
    apply(branch.path(), &seed).unwrap();
    let change = write_ops(
        branch.path(),
        "change.json",
        json!([
            {"op": "remove_edge", "id": "e1"},
            {"op": "update_node", "id": "a", "patch": {"contract": "new"}},
            add_node("c", None, "real.txt"),
        ]),
    );
    apply(branch.path(), &change).unwrap();
    let summary = layer(base.path(), branch.path()).unwrap();
    assert_eq!(summary.added["node/service"].len(), 1);
    assert_eq!(summary.modified["node/service"].len(), 1);
    assert_eq!(summary.removed["edge/calls"], vec!["a -> b: x".to_owned()]);
    assert!(summary.to_string().contains("added: 1"));
}
