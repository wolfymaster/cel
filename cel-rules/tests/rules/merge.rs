//! The merge counterexamples: layers that are each clean and still merge into a rule violation.

use crate::common::*;
use cel_core::{Conventions, Layer, Model, Ref, diff, merge};
use cel_rules::{EngineRegistry, RuleSet, Violation, merge_checked};

fn layer(name: &str, base: &Model, branch: &Model) -> Layer {
    Layer { name: name.to_owned(), changes: diff(base, branch) }
}

fn db_only_violation(edge_id: &str) -> Violation {
    Violation {
        invariant_id: None,
        adr_id: None,
        rule: name("db-only"),
        severity: cel_core::RuleSeverity::Must,
        element_refs: vec![Ref::Edge(id(edge_id))],
        message: "edge into a database store starts outside svc-db".to_owned(),
    }
}

/// Runs `merge_checked` with the db-only rule and `layers`, and checks that each layer alone is
/// clean and that `cel_core::merge` itself sees nothing wrong with all of them.
fn checked(base: &Model, layers: &[Layer]) -> cel_rules::CheckedMerge {
    let rules = rules_of(vec![rule(DB_ONLY)]);
    let conventions = Conventions::default();
    let registry = EngineRegistry::with_defaults().expect("registry");
    let set = RuleSet::new(&rules, &conventions, &registry);
    for alone in layers {
        let result = merge_checked(base, std::slice::from_ref(alone), &set).expect("checks");
        assert_eq!(result.new_violations, Vec::new(), "layer {} alone is clean", alone.name);
    }
    let plain = merge(base, layers);
    assert_eq!(plain.conflicts, Vec::new());
    assert_eq!(plain.issues, Vec::new());
    merge_checked(base, layers, &set).expect("checks")
}

#[test]
fn test_merge_checked_edge_layer_and_node_layer_break_db_only() {
    let base = db_model();
    let add_write = layer("add-write", &base, &with_edge(base.clone(), edge("e-new", "writes", "db-repo", "db-store")));
    let move_repo = layer("move-repo", &base, &reparent(base.clone(), "db-repo", Some("svc-api")));
    let result = checked(&base, &[add_write, move_repo]);
    assert_eq!(result.new_violations, vec![db_only_violation("e-new")]);
}

#[test]
fn test_merge_checked_two_node_layers_break_an_untouched_base_edge() {
    let base = with_edge(db_model(), edge("e-old", "writes", "db-repo", "db-store"));
    let under_pool = layer("under-pool", &base, &reparent(base.clone(), "db-repo", Some("db-pool")));
    let lift_pool = layer("lift-pool", &base, &reparent(base.clone(), "db-pool", None));
    let result = checked(&base, &[under_pool, lift_pool]);
    assert_eq!(result.new_violations, vec![db_only_violation("e-old")]);
}

#[test]
fn test_merge_checked_violation_already_in_base_is_not_new() {
    let base = with_edge(db_model(), edge("e-bad", "writes", "api-routes", "db-store"));
    let unrelated = layer("unrelated", &base, &with_edge(base.clone(), edge("e-ok", "writes", "db-repo", "db-store")));
    let result = checked_allowing_base(&base, &[unrelated]);
    assert_eq!(result.new_violations, Vec::new());
}

#[test]
fn test_merge_checked_reports_only_the_violation_a_layer_adds() {
    let base = with_edge(db_model(), edge("e-bad", "writes", "api-routes", "db-store"));
    let worse = layer("worse", &base, &with_edge(base.clone(), edge("e-worse", "writes", "svc-api", "db-store")));
    let result = checked_allowing_base(&base, &[worse]);
    assert_eq!(result.new_violations, vec![db_only_violation("e-worse")]);
}

#[test]
fn test_merge_checked_removing_the_violating_edge_reports_nothing() {
    let base = with_edge(db_model(), edge("e-bad", "writes", "api-routes", "db-store"));
    let mut fixed = base.clone();
    fixed.edges.clear();
    let result = checked_allowing_base(&base, &[layer("fix", &base, &fixed)]);
    assert_eq!(result.new_violations, Vec::new());
}

#[test]
fn test_merge_checked_unknown_engine_is_an_error_not_a_skip() {
    let text = DB_ONLY.replace("predicate", "datalog");
    let rules = rules_of(vec![rule(&text)]);
    let conventions = Conventions::default();
    let registry = EngineRegistry::with_defaults().expect("registry");
    let set = RuleSet::new(&rules, &conventions, &registry);
    let result = merge_checked(&db_model(), &[], &set);
    assert!(matches!(result, Err(cel_rules::Error::UnknownEngine(engine)) if engine.as_str() == "datalog"));
}

/// Like `checked`, for a base that already breaks the rule, where "each layer alone is clean" is
/// not the premise.
fn checked_allowing_base(base: &Model, layers: &[Layer]) -> cel_rules::CheckedMerge {
    let rules = rules_of(vec![rule(DB_ONLY)]);
    let conventions = Conventions::default();
    let registry = EngineRegistry::with_defaults().expect("registry");
    merge_checked(base, layers, &RuleSet::new(&rules, &conventions, &registry)).expect("checks")
}

fn set_check(base: &Model, invariant: &str, check: &str) -> Model {
    let mut model = base.clone();
    model.nodes.get_mut(&id(invariant)).expect("invariant").props.insert("check".to_owned(), check.to_owned());
    model
}

fn with_invariant(mut model: Model) -> Model {
    let mut inv = node("inv-a", "invariant", None, None);
    inv.props.insert("check".to_owned(), "manual".to_owned());
    inv.props.insert("severity".to_owned(), "must".to_owned());
    model.nodes.insert(inv.id.clone(), inv);
    model
}

#[test]
fn test_merge_checked_linking_an_invariant_does_not_make_old_violations_new() {
    let base = with_invariant(with_edge(db_model(), edge("e-bad", "writes", "api-routes", "db-store")));
    let link = layer("link", &base, &set_check(&base, "inv-a", "rule:db-only"));
    let result = checked_allowing_base(&base, &[link]);
    assert_eq!(result.new_violations, Vec::new());
}

#[test]
fn test_merge_checked_a_layer_linking_an_unknown_rule_adds_one_violation() {
    let base = with_invariant(db_model());
    let link = layer("link", &base, &set_check(&base, "inv-a", "rule:nope"));
    let result = checked_allowing_base(&base, &[link]);
    let flagged: Vec<_> = result.new_violations.iter().map(|v| (v.rule.to_string(), v.element_refs.clone())).collect();
    assert_eq!(flagged, [("invariant-unknown-rule".to_owned(), vec![Ref::Node(id("inv-a"))])]);
}

#[test]
fn test_merge_checked_a_layer_removing_a_referenced_node_adds_an_unknown_node_violation() {
    let text = DB_ONLY.replace("\"src_owner\": \"svc-db\"", "\"src_under\": \"api-routes\"");
    let rules = rules_of(vec![rule(&text)]);
    let conventions = Conventions::default();
    let registry = EngineRegistry::with_defaults().expect("registry");
    let set = RuleSet::new(&rules, &conventions, &registry);
    let base = db_model();
    let mut without = base.clone();
    without.nodes.remove(&id("api-routes"));
    let result = merge_checked(&base, &[layer("drop", &base, &without)], &set).expect("checks");
    assert_eq!(result.new_violations.len(), 1);
    assert_eq!(result.new_violations[0].rule.as_str(), "rule-unknown-node");
    assert_eq!(
        result.new_violations[0].message,
        "rule db-only: src_under names node api-routes, which is not in the model"
    );
}
