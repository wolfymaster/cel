//! The predicate engine, one rule kind at a time: a model that satisfies it and one that does not.

use crate::common::*;
use canvas_core::Conventions;

fn flags(model: &canvas_core::Model, defs: Vec<canvas_core::RuleDef>) -> Vec<(String, Vec<String>)> {
    flagged(&violations(model, &Conventions::default(), defs))
}

fn one(rule: &str, element: &str) -> Vec<(String, Vec<String>)> {
    vec![(rule.to_owned(), vec![element.to_owned()])]
}

#[test]
fn test_edge_filter_flags_write_from_outside_svc_db() {
    let model = with_edge(db_model(), edge("e1", "writes", "api-routes", "db-store"));
    assert_eq!(flags(&model, vec![rule(DB_ONLY)]), one("db-only", "edge:e1"));
}

#[test]
fn test_edge_filter_allows_write_from_inside_svc_db() {
    let model = with_edge(db_model(), edge("e1", "writes", "db-repo", "db-store"));
    assert_eq!(flags(&model, vec![rule(DB_ONLY)]), Vec::new());
}

#[test]
fn test_edge_filter_owner_is_the_topmost_service() {
    let mut model = with_edge(db_model(), edge("e1", "writes", "db-inner", "db-store"));
    let inner = node("db-inner", "service", Some("svc-db"), Some("storage"));
    model.nodes.insert(inner.id.clone(), inner);
    assert_eq!(flags(&model, vec![rule(DB_ONLY)]), Vec::new());
}

#[test]
fn test_edge_filter_dangling_target_matches_no_target_clause() {
    let mut model = with_edge(db_model(), edge("e1", "writes", "api-routes", "gone"));
    model.nodes.remove(&id("gone"));
    assert_eq!(flags(&model, vec![rule(DB_ONLY)]), Vec::new());
}

/// svc-db with a nested service, and a top-level module that no service owns.
fn clause_model(kind: &str, from: &str, to: &str) -> canvas_core::Model {
    let mut model = with_edge(db_model(), edge("e1", kind, from, to));
    for extra in [node("db-inner", "service", Some("svc-db"), Some("storage")), node("loose", "module", None, None)] {
        model.nodes.insert(extra.id.clone(), extra);
    }
    model
}

fn probe(when: &str, unless: &str) -> canvas_core::RuleDef {
    let when: serde_json::Value = serde_json::from_str(when).expect("when json");
    let unless: serde_json::Value = serde_json::from_str(unless).expect("unless json");
    rule(
        &serde_json::json!({
            "format": 1, "name": "probe", "engine": "predicate", "severity": "must", "message": "probe",
            "spec": {"kind": "edge-filter", "when": [when], "unless": [unless]}
        })
        .to_string(),
    )
}

#[test]
fn test_edge_filter_clause_fields_table() {
    // (clause, edge kind, from, to, flagged)
    let cases: [(&str, &str, &str, &str, bool); 14] = [
        (r#"{"edge_kind": "calls"}"#, "calls", "api-routes", "db-repo", true),
        (r#"{"edge_kind": "calls"}"#, "reads", "api-routes", "db-repo", false),
        (r#"{"dst_owner": "svc-db"}"#, "calls", "api-routes", "db-repo", true),
        (r#"{"src_under": "svc-api", "dst_under": "svc-db"}"#, "calls", "api-routes", "db-repo", true),
        (r#"{"src_under": "svc-db"}"#, "calls", "api-routes", "db-repo", false),
        (r#"{"cross_service": true}"#, "calls", "api-routes", "db-repo", true),
        (r#"{"cross_service": false}"#, "calls", "api-routes", "db-repo", false),
        (r#"{"cross_service": false}"#, "calls", "loose", "api-routes", true),
        (r#"{"cross_service": true}"#, "calls", "loose", "api-routes", false),
        (r#"{"dst_owner": "svc-db"}"#, "calls", "api-routes", "db-inner", true),
        (r#"{"dst_owner": "db-inner"}"#, "calls", "api-routes", "db-inner", false),
        (r#"{"src_owner": "svc-db"}"#, "calls", "db-inner", "api-routes", true),
        (r#"{"src_under": "svc-db"}"#, "calls", "db-inner", "api-routes", true),
        (r#"{"dst_kind": "store", "dst_area": "storage"}"#, "writes", "api-routes", "db-store", true),
    ];
    for (clause, kind, from, to, expect_flag) in cases {
        let model = clause_model(kind, from, to);
        assert_eq!(
            !flags(&model, vec![probe(clause, r#"{"edge_kind": "never"}"#)]).is_empty(),
            expect_flag,
            "{clause} on {from} -{kind}-> {to}"
        );
    }
}

#[test]
fn test_edge_filter_unless_suppresses_when() {
    let model = clause_model("calls", "api-routes", "db-repo");
    let when = r#"{"edge_kind": "calls"}"#;
    assert_eq!(flags(&model, vec![probe(when, r#"{"dst_owner": "svc-db"}"#)]), Vec::new());
    assert_eq!(flags(&model, vec![probe(when, r#"{"dst_owner": "svc-api"}"#)]), one("probe", "edge:e1"));
}

#[test]
fn test_service_has_area_flags_a_service_without_one() {
    let mut model = db_model();
    let bare = node("svc-bare", "service", None, None);
    model.nodes.insert(bare.id.clone(), bare);
    let module = node("mod-bare", "module", None, None);
    model.nodes.insert(module.id.clone(), module);
    assert_eq!(flags(&model, vec![unit_rule("service-has-area", "must")]), one("service-has-area", "node:svc-bare"));
    assert_eq!(flags(&db_model(), vec![unit_rule("service-has-area", "must")]), Vec::new());
}

#[test]
fn test_single_writer_flags_every_writer_of_a_shared_store() {
    let model = model_with_two_writers();
    assert_eq!(
        flags(&model, vec![unit_rule("single-writer", "must")]),
        vec![
            ("single-writer".to_owned(), vec!["edge:w-api".to_owned()]),
            ("single-writer".to_owned(), vec!["edge:w-db".to_owned()]),
        ]
    );
}

fn model_with_two_writers() -> canvas_core::Model {
    let model = with_edge(db_model(), edge("w-db", "writes", "db-repo", "db-store"));
    with_edge(model, edge("w-api", "writes", "api-routes", "db-store"))
}

#[test]
fn test_single_writer_allows_several_writers_inside_one_service() {
    let model = with_edge(db_model(), edge("w1", "writes", "db-repo", "db-store"));
    let model = with_edge(model, edge("w2", "writes", "db-pool", "db-store"));
    assert_eq!(flags(&model, vec![unit_rule("single-writer", "must")]), Vec::new());
}

#[test]
fn test_max_children_flags_a_container_over_the_bound() {
    let conventions = Conventions { max_children: 2, ..Conventions::default() };
    let rules = vec![unit_rule("max-children", "should")];
    let over = flagged(&violations(&db_model(), &conventions, rules.clone()));
    assert_eq!(over, one("max-children", "node:svc-db"));
    let conventions = Conventions { max_children: 3, ..Conventions::default() };
    assert_eq!(flagged(&violations(&db_model(), &conventions, rules)), Vec::new());
}

#[test]
fn test_containment_acyclic_flags_nodes_that_climb_back_to_themselves() {
    let model = model(vec![node("a", "module", Some("b"), None), node("b", "module", Some("a"), None)], Vec::new());
    assert_eq!(
        flags(&model, vec![unit_rule("containment-acyclic", "must")]),
        vec![
            ("containment-acyclic".to_owned(), vec!["node:a".to_owned()]),
            ("containment-acyclic".to_owned(), vec!["node:b".to_owned()]),
        ]
    );
    assert_eq!(flags(&db_model(), vec![unit_rule("containment-acyclic", "must")]), Vec::new());
}

#[test]
fn test_service_depends_acyclic_flags_services_on_a_cycle() {
    let model = with_edge(db_model(), edge("d1", "depends", "api-routes", "db-repo"));
    assert_eq!(flags(&model, vec![unit_rule("service-depends-acyclic", "must")]), Vec::new());
    let cyclic = with_edge(model, edge("d2", "depends", "db-pool", "svc-api"));
    assert_eq!(
        flags(&cyclic, vec![unit_rule("service-depends-acyclic", "must")]),
        vec![
            ("service-depends-acyclic".to_owned(), vec!["node:svc-api".to_owned()]),
            ("service-depends-acyclic".to_owned(), vec!["node:svc-db".to_owned()]),
        ]
    );
}
