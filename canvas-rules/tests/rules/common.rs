//! Helpers shared by the integration tests.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use canvas_core::{Canvas, Conventions, Edge, Id, Model, Node, Ref, RuleDef, RuleName, deserialize_canvas};
use canvas_rules::{EngineRegistry, RuleSet, Violation};
use serde_json::json;

pub fn id(raw: &str) -> Id {
    Id::new(raw).expect("test ids are valid")
}

pub fn name(raw: &str) -> RuleName {
    RuleName::new(raw).expect("test rule names are valid")
}

pub fn node(id: &str, kind: &str, parent: Option<&str>, area: Option<&str>) -> Node {
    let tags: Vec<String> = area.map(|a| format!("area:{a}")).into_iter().collect();
    serde_json::from_value(json!({
        "id": id, "kind": kind, "name": id, "parent_id": parent, "tags": tags,
        "contract": "", "code_refs": []
    }))
    .expect("valid node")
}

pub fn edge(id: &str, kind: &str, from: &str, to: &str) -> Edge {
    serde_json::from_value(json!({"id": id, "kind": kind, "from": from, "to": to, "label": ""})).expect("valid edge")
}

pub fn model(nodes: Vec<Node>, edges: Vec<Edge>) -> Model {
    let mut model = Model::new();
    for node in nodes {
        model.nodes.insert(node.id.clone(), node);
    }
    for edge in edges {
        model.edges.insert(edge.id.clone(), edge);
    }
    model
}

pub fn with_edge(mut model: Model, edge: Edge) -> Model {
    model.edges.insert(edge.id.clone(), edge);
    model
}

pub fn reparent(mut model: Model, node: &str, parent: Option<&str>) -> Model {
    model.nodes.get_mut(&id(node)).expect("node exists").parent_id = parent.map(id);
    model
}

/// svc-db owns the store through db-pool and db-repo; svc-api sits beside it.
pub fn db_model() -> Model {
    model(
        vec![
            node("svc-db", "service", None, Some("storage")),
            node("db-pool", "module", Some("svc-db"), Some("storage")),
            node("db-repo", "module", Some("svc-db"), Some("storage")),
            node("db-store", "store", Some("svc-db"), Some("storage")),
            node("svc-api", "service", None, Some("ui")),
            node("api-routes", "module", Some("svc-api"), Some("ui")),
        ],
        Vec::new(),
    )
}

pub const DB_ONLY: &str = include_str!("../fixtures/woofx3/.canvas/rules/db-only.json");

pub fn rule(text: &str) -> RuleDef {
    RuleDef::from_json("test rule", text).expect("test rule is valid")
}

/// A rule of a parameterless spec kind, with the given severity.
pub fn unit_rule(name: &str, severity: &str) -> RuleDef {
    rule(
        &json!({
            "format": 1, "name": name, "engine": "predicate", "severity": severity,
            "message": format!("{name} broken"), "spec": {"kind": name}
        })
        .to_string(),
    )
}

pub fn rules_of(defs: Vec<RuleDef>) -> BTreeMap<RuleName, RuleDef> {
    defs.into_iter().map(|d| (d.name().clone(), d)).collect()
}

pub fn violations(model: &Model, conventions: &Conventions, defs: Vec<RuleDef>) -> Vec<Violation> {
    let rules = rules_of(defs);
    let registry = EngineRegistry::with_defaults().expect("registry");
    RuleSet::new(&rules, conventions, &registry).run(model).expect("runs")
}

/// `(rule, flagged refs)` per violation, for compact assertions.
pub fn flagged(violations: &[Violation]) -> Vec<(String, Vec<String>)> {
    violations.iter().map(|v| (v.rule.to_string(), v.element_refs.iter().map(Ref::to_string).collect())).collect()
}

pub fn read_tree(root: &Path) -> BTreeMap<String, String> {
    fn walk(dir: &Path, prefix: &str, files: &mut BTreeMap<String, String>) {
        for entry in fs::read_dir(dir).expect("read dir") {
            let entry = entry.expect("entry");
            let path = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if entry.file_type().expect("type").is_dir() {
                walk(&entry.path(), &format!("{path}/"), files);
            } else {
                files.insert(path, fs::read_to_string(entry.path()).expect("read file"));
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(root, "", &mut files);
    files
}

pub fn load_woofx3() -> Canvas {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/woofx3/.canvas");
    let files = read_tree(&root).into_iter().map(|(path, text)| (format!(".canvas/{path}"), text)).collect();
    deserialize_canvas(&files).expect("fixture loads").canvas
}
