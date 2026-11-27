use super::*;
use canvas_core::{ChangeKind, Edge, Element, Id, Layer, Ref, diff, merge};
use proptest::prelude::*;
use serde_json::json;

const SPEC: &str = include_str!("../../rules.json");

fn spec() -> Spec {
    Spec::from_json(SPEC).expect("rules.json parses")
}

fn node(id: &str, kind: &str, parent: Option<&str>, area: Option<&str>) -> Node {
    let tags: Vec<String> = area.map(|a| format!("area:{a}")).into_iter().collect();
    serde_json::from_value(json!({
        "id": id, "kind": kind, "name": id, "parent_id": parent, "tags": tags,
        "contract": "", "code_refs": []
    }))
    .expect("valid node")
}

fn edge(id: &str, kind: &str, from: &str, to: &str) -> Edge {
    serde_json::from_value(json!({"id": id, "kind": kind, "from": from, "to": to, "label": ""})).expect("valid edge")
}

/// svc-db owns the store through db-repo and db-pool; svc-api sits beside it.
fn base() -> Model {
    let mut m = Model::new();
    for n in [
        node("svc-db", "service", None, Some("storage")),
        node("db-pool", "module", Some("svc-db"), Some("storage")),
        node("db-repo", "module", Some("svc-db"), Some("storage")),
        node("db-store", "store", Some("svc-db"), Some("storage")),
        node("svc-api", "service", None, Some("ui")),
        node("api-routes", "module", Some("svc-api"), Some("ui")),
    ] {
        m.nodes.insert(n.id.clone(), n);
    }
    m
}

fn with_edge(mut m: Model, e: Edge) -> Model {
    m.edges.insert(e.id.clone(), e);
    m
}

fn reparent(mut m: Model, id: &str, parent: Option<&str>) -> Model {
    let key = Id::new(id).expect("id");
    let n = m.nodes.get_mut(&key).expect("node exists");
    n.parent_id = parent.map(|p| Id::new(p).expect("id"));
    m
}

fn layer(name: &str, base: &Model, branch: &Model) -> Layer {
    Layer { name: name.to_owned(), changes: diff(base, branch) }
}

#[test]
fn test_spec_real_file_loads() {
    assert_eq!(spec().rules.len(), 3);
}

#[test]
fn test_spec_empty_clause_is_error() {
    let text = r#"{"format":1,"rules":[{"name":"x","code":1,"invariant":"i","message":"m","when":[{}],"unless":[]}]}"#;
    assert!(matches!(Spec::from_json(text), Err(Error::SpecEmptyClause(name)) if name == "x"));
}

#[test]
fn test_spec_duplicate_code_is_error() {
    let rule = r#"{"name":"NAME","code":1,"invariant":"i","message":"m","when":[{"edge_kind":"calls"}],"unless":[]}"#;
    let text = format!(r#"{{"format":1,"rules":[{},{}]}}"#, rule.replace("NAME", "a"), rule.replace("NAME", "b"));
    assert!(matches!(Spec::from_json(&text), Err(Error::SpecDuplicate { what: "code", .. })));
}

#[test]
fn test_spec_unknown_field_is_error() {
    let text = r#"{"format":1,"rules":[{"name":"x","code":1,"invariant":"i","message":"m","when":[{"src_kind":"a"}],"unless":[]}]}"#;
    assert!(matches!(Spec::from_json(text), Err(Error::SpecJson(_))));
}

#[test]
fn test_check_flags_write_from_outside_svc_db() {
    let m = with_edge(base(), edge("e1", "writes", "api-routes", "db-store"));
    let got = check(&spec(), &m, Plant::None);
    let rules: Vec<_> = got.iter().map(|v| (v.rule.as_str(), v.element.as_str())).collect();
    assert_eq!(rules, vec![("db-only", "edge:e1")]);
}

#[test]
fn test_check_allows_write_from_inside_svc_db() {
    let m = with_edge(base(), edge("e1", "writes", "db-repo", "db-store"));
    assert_eq!(check(&spec(), &m, Plant::None), vec![]);
}

#[test]
fn test_check_planted_bug_changes_owner_of_nested_service() {
    // A service nested in svc-db: its topmost owner is svc-db, its nearest is itself.
    let mut m = base();
    let inner = node("db-inner", "service", Some("svc-db"), Some("storage"));
    m.nodes.insert(inner.id.clone(), inner);
    let m = with_edge(m, edge("e1", "writes", "db-inner", "db-store"));
    assert_eq!(check(&spec(), &m, Plant::None), vec![]);
    assert_eq!(check(&spec(), &m, Plant::NearestOwner).len(), 1);
}

/// Refutation 1: an edge layer and a node layer, disjoint, each clean alone, merge into a violation
/// that canvas-core's merge does not report.
#[test]
fn test_merge_edge_and_node_layers_break_db_only() {
    let b = base();
    let add_write = layer("add-write", &b, &with_edge(b.clone(), edge("e-new", "writes", "db-repo", "db-store")));
    let move_repo = layer("move-repo", &b, &reparent(b.clone(), "db-repo", Some("svc-api")));
    for alone in [&add_write, &move_repo] {
        let merged = merge(&b, std::slice::from_ref(alone));
        assert_eq!(check(&spec(), &merged.model, Plant::None), vec![], "{} alone is clean", alone.name);
    }
    let merged = merge(&b, &[add_write, move_repo]);
    assert!(merged.conflicts.is_empty());
    assert!(merged.issues.is_empty());
    let got = check(&spec(), &merged.model, Plant::None);
    assert_eq!(got.iter().map(|v| v.element.as_str()).collect::<Vec<_>>(), vec!["edge:e-new"]);
}

/// Refutation 2: two node-only layers break an edge that is in the base and that neither touches.
#[test]
fn test_merge_two_node_layers_break_untouched_edge() {
    let b = with_edge(base(), edge("e-old", "writes", "db-repo", "db-store"));
    let under_pool = layer("under-pool", &b, &reparent(b.clone(), "db-repo", Some("db-pool")));
    let lift_pool = layer("lift-pool", &b, &reparent(b.clone(), "db-pool", None));
    for alone in [&under_pool, &lift_pool] {
        let merged = merge(&b, std::slice::from_ref(alone));
        assert_eq!(check(&spec(), &merged.model, Plant::None), vec![], "{} alone is clean", alone.name);
    }
    let merged = merge(&b, &[under_pool, lift_pool]);
    assert!(merged.conflicts.is_empty());
    assert!(merged.issues.is_empty());
    let got = check(&spec(), &merged.model, Plant::None);
    assert_eq!(got.iter().map(|v| v.element.as_str()).collect::<Vec<_>>(), vec!["edge:e-old"]);
}

const NODE_IDS: [&str; 6] = ["svc-db", "db-pool", "db-repo", "db-store", "svc-api", "api-routes"];
const EDGE_KINDS: [&str; 2] = ["writes", "calls"];

/// One edit to a branch's edges: `Some((from, to, kind))` puts edge `id`, `None` removes it.
type Edit = (usize, Option<(usize, usize, usize)>);

fn edit_strategy() -> impl Strategy<Value = Edit> {
    (0usize..5, proptest::option::of((0usize..6, 0usize..6, 0usize..2)))
}

fn apply_edits(mut m: Model, edits: &[Edit]) -> Model {
    for (id, put) in edits {
        let key = format!("e{id}");
        match put {
            Some((from, to, kind)) => {
                m = with_edge(m, edge(&key, EDGE_KINDS[*kind], NODE_IDS[*from], NODE_IDS[*to]));
            }
            None => {
                m.edges.remove(&Id::new(&key).expect("id"));
            }
        }
    }
    m
}

/// The merge of `layers.bend`: edges as a list, each change replacing or removing its id in turn.
fn bend_merge(base: &Model, layers: &[Layer]) -> BTreeMap<String, Edge> {
    let mut xs: Vec<Edge> = base.edges.values().cloned().collect();
    for l in layers {
        for (reference, change) in &l.changes {
            let Ref::Edge(id) = reference else {
                panic!("edge-only layers");
            };
            xs.retain(|e| &e.id != id);
            if let Some(Element::Edge(e)) = &change.after {
                assert_ne!(change.kind, ChangeKind::Removed);
                xs.insert(0, e.clone());
            }
        }
    }
    xs.into_iter().map(|e| (e.id.to_string(), e)).collect()
}

proptest! {
    /// The encoding in layers.bend computes the same edges as canvas-core's compose + materialize.
    #[test]
    fn test_bend_merge_matches_canvas_merge(
        base_edits in proptest::collection::vec(edit_strategy(), 0..6),
        branches in proptest::collection::vec(proptest::collection::vec(edit_strategy(), 0..5), 0..4),
    ) {
        let b = apply_edits(base(), &base_edits);
        let layers: Vec<Layer> =
            branches.iter().enumerate().map(|(i, e)| layer(&format!("l{i}"), &b, &apply_edits(b.clone(), e))).collect();
        let merged = merge(&b, &layers);
        let ours: BTreeMap<String, Edge> = merged.model.edges.values().map(|e| (e.id.to_string(), e.clone())).collect();
        prop_assert_eq!(ours, bend_merge(&b, &layers));
        prop_assert_eq!(merged.model.nodes, b.nodes);
    }

    /// The Bend law merge_keeps_db_only, sampled through the real canvas-core merge.
    #[test]
    fn test_edge_only_layers_keep_db_only(
        base_edits in proptest::collection::vec(edit_strategy(), 0..6),
        branches in proptest::collection::vec(proptest::collection::vec(edit_strategy(), 0..5), 0..4),
    ) {
        let s = spec();
        let db_only = |m: &Model| check(&s, m, Plant::None).into_iter().filter(|v| v.rule == "db-only").count();
        let b = apply_edits(base(), &base_edits);
        prop_assume!(db_only(&b) == 0);
        let layers: Vec<Layer> =
            branches.iter().enumerate().map(|(i, e)| layer(&format!("l{i}"), &b, &apply_edits(b.clone(), e))).collect();
        prop_assume!(layers.iter().all(|l| db_only(&merge(&b, std::slice::from_ref(l)).model) == 0));
        prop_assert_eq!(db_only(&merge(&b, &layers).model), 0);
    }
}
