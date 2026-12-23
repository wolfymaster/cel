//! Linking invariants to rules, selection, and the engine registry.

use crate::common::*;
use cel_core::{Conventions, EngineId, Model, Node, Ref, RuleDef, RuleSeverity};
use cel_rules::{EngineRegistry, Error, Hit, RuleEngine, RuleSet, UNKNOWN_NODE_VIOLATION, UNKNOWN_RULE_VIOLATION};
use serde_json::json;

fn invariant(id: &str, check: Option<&str>, severity: Option<&str>) -> Node {
    let mut node = node(id, "invariant", None, None);
    for (key, value) in [("check", check), ("severity", severity)] {
        if let Some(value) = value {
            node.props.insert(key.to_owned(), value.to_owned());
        }
    }
    node
}

fn breaking_model(invariants: Vec<Node>) -> Model {
    let mut model = with_edge(db_model(), edge("e1", "writes", "api-routes", "db-store"));
    for inv in invariants {
        model.nodes.insert(inv.id.clone(), inv);
    }
    model
}

fn run(model: &Model, defs: Vec<RuleDef>) -> Vec<cel_rules::Violation> {
    violations(model, &Conventions::default(), defs)
}

#[test]
fn test_ruleset_unreferenced_rule_uses_its_own_severity_and_no_invariant() {
    let got = run(&breaking_model(Vec::new()), vec![rule(&DB_ONLY.replace("\"must\"", "\"should\""))]);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].invariant_id, None);
    assert_eq!(got[0].severity, RuleSeverity::Should);
    assert_eq!(got[0].element_refs, vec![Ref::Edge(id("e1"))]);
}

#[test]
fn test_ruleset_referencing_invariant_supplies_id_and_severity() {
    let model = breaking_model(vec![invariant("inv-a", Some("rule:db-only"), Some("should"))]);
    let got = run(&model, vec![rule(DB_ONLY)]);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].invariant_id, Some(id("inv-a")));
    assert_eq!(got[0].severity, RuleSeverity::Should);
}

#[test]
fn test_ruleset_two_referencing_invariants_give_one_violation_each() {
    let model = breaking_model(vec![
        invariant("inv-a", Some("rule:db-only"), Some("must")),
        invariant("inv-b", Some("rule:db-only"), Some("should")),
    ]);
    let got = run(&model, vec![rule(DB_ONLY)]);
    let seen: Vec<_> = got.iter().map(|v| (v.invariant_id.clone(), v.severity)).collect();
    assert_eq!(seen, [(Some(id("inv-a")), RuleSeverity::Must), (Some(id("inv-b")), RuleSeverity::Should)]);
}

#[test]
fn test_ruleset_invariant_without_severity_falls_back_to_the_rules_own() {
    let model = breaking_model(vec![invariant("inv-a", Some("rule:db-only"), None)]);
    assert_eq!(run(&model, vec![rule(DB_ONLY)])[0].severity, RuleSeverity::Must);
}

#[test]
fn test_ruleset_unknown_rule_reference_is_a_must_violation_on_the_invariant() {
    let cases = [
        ("rule:nope", "check names rule nope, which has no rule file"),
        ("rule:Bad Name", "check \"rule:Bad Name\" is not a rule reference"),
    ];
    for (check, message_start) in cases {
        let model = db_model_with(vec![invariant("inv-a", Some(check), Some("should"))]);
        let got = run(&model, Vec::new());
        assert_eq!(got.len(), 1, "{check}");
        assert_eq!(got[0].rule.as_str(), UNKNOWN_RULE_VIOLATION);
        assert_eq!(got[0].severity, RuleSeverity::Must);
        assert_eq!(got[0].element_refs, vec![Ref::Node(id("inv-a"))]);
        assert!(got[0].message.starts_with(message_start), "{check}: {}", got[0].message);
    }
}

fn db_model_with(invariants: Vec<Node>) -> Model {
    let mut model = db_model();
    for inv in invariants {
        model.nodes.insert(inv.id.clone(), inv);
    }
    model
}

#[test]
fn test_ruleset_manual_and_described_checks_are_ignored() {
    let model = db_model_with(vec![
        invariant("inv-a", Some("manual"), Some("must")),
        invariant("inv-b", Some("reviewed by hand"), Some("must")),
        invariant("inv-c", None, Some("must")),
    ]);
    assert_eq!(run(&model, Vec::new()), Vec::new());
}

#[test]
fn test_ruleset_select_restricts_the_run_and_rejects_unknown_names() {
    let rules = rules_of(vec![rule(DB_ONLY), unit_rule("service-has-area", "must")]);
    let conventions = Conventions::default();
    let registry = EngineRegistry::with_defaults().expect("registry");
    let mut model = breaking_model(Vec::new());
    let bare = node("svc-bare", "service", None, None);
    model.nodes.insert(bare.id.clone(), bare);

    let all = RuleSet::new(&rules, &conventions, &registry).run(&model).expect("runs");
    assert_eq!(flagged(&all).len(), 2);
    let only = RuleSet::new(&rules, &conventions, &registry).select(&[name("db-only")]).expect("selects");
    assert_eq!(flagged(&only.run(&model).expect("runs")), vec![("db-only".to_owned(), vec!["edge:e1".to_owned()])]);

    let missing = RuleSet::new(&rules, &conventions, &registry).select(&[name("nope")]);
    assert!(matches!(missing, Err(Error::UnknownRule(n)) if n.as_str() == "nope"));
}

#[test]
fn test_ruleset_output_is_sorted_and_serializes_with_text_refs() {
    let model = with_edge(breaking_model(Vec::new()), edge("a-first", "writes", "api-routes", "db-store"));
    let got = run(&model, vec![rule(DB_ONLY)]);
    let json = serde_json::to_value(&got).expect("serializes");
    assert_eq!(
        json,
        json!([
            {"invariant_id": null, "rule": "db-only", "severity": "must", "element_refs": ["edge:a-first"],
             "message": "edge into a database store starts outside svc-db"},
            {"invariant_id": null, "rule": "db-only", "severity": "must", "element_refs": ["edge:e1"],
             "message": "edge into a database store starts outside svc-db"},
        ])
    );
}

/// An engine with a configurable id that flags a fixed hit, for registry and misbehaviour tests.
struct StubEngine {
    id: EngineId,
    hit: Option<Hit>,
}

impl RuleEngine for StubEngine {
    fn id(&self) -> &EngineId {
        &self.id
    }

    fn run(&self, _: &Model, _: &Conventions, _: &[&RuleDef]) -> Result<Vec<Hit>, Error> {
        Ok(self.hit.iter().cloned().collect())
    }
}

fn stub(engine: &str, hit: Option<Hit>) -> Box<StubEngine> {
    Box::new(StubEngine { id: EngineId::new(engine).expect("engine id"), hit })
}

#[test]
fn test_registry_duplicate_engine_is_an_error() {
    let mut registry = EngineRegistry::with_defaults().expect("registry");
    let again = registry.register(stub("predicate", None));
    assert!(matches!(again, Err(Error::DuplicateEngine(id)) if id.as_str() == "predicate"));
}

#[test]
fn test_registry_missing_engine_is_an_error() {
    let registry = EngineRegistry::new();
    let missing = registry.get(&EngineId::new("predicate").expect("engine id"));
    assert!(matches!(missing, Err(Error::UnknownEngine(id)) if id.as_str() == "predicate"));
}

#[test]
fn test_registry_a_registered_engine_runs_the_rules_that_name_it() {
    let mut registry = EngineRegistry::new();
    let hit = Hit::on_element(name("db-only"), Ref::Node(id("svc-db")));
    registry.register(stub("custom", Some(hit))).expect("registers");
    let rules = rules_of(vec![rule(&DB_ONLY.replace("predicate", "custom"))]);
    let conventions = Conventions::default();
    let got = RuleSet::new(&rules, &conventions, &registry).run(&db_model()).expect("runs");
    assert_eq!(flagged(&got), vec![("db-only".to_owned(), vec!["node:svc-db".to_owned()])]);
}

#[test]
fn test_ruleset_engine_hit_for_an_unknown_rule_is_an_error() {
    let mut registry = EngineRegistry::new();
    let hit = Hit::on_element(name("ghost"), Ref::Node(id("svc-db")));
    registry.register(stub("custom", Some(hit))).expect("registers");
    let rules = rules_of(vec![rule(&DB_ONLY.replace("predicate", "custom"))]);
    let conventions = Conventions::default();
    let result = RuleSet::new(&rules, &conventions, &registry).run(&db_model());
    assert!(matches!(result, Err(Error::UnknownRule(n)) if n.as_str() == "ghost"));
}

fn owner_rule(owner: &str) -> RuleDef {
    rule(
        &json!({
            "format": 1, "name": "owned", "engine": "predicate", "severity": "should", "message": "owned broken",
            "spec": {"kind": "edge-filter", "when": [{"src_owner": owner}], "unless": []}
        })
        .to_string(),
    )
}

#[test]
fn test_ruleset_clause_naming_a_missing_node_is_a_must_violation_without_elements() {
    let got = run(&db_model(), vec![owner_rule("svc-gone")]);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].rule.as_str(), UNKNOWN_NODE_VIOLATION);
    assert_eq!(got[0].severity, RuleSeverity::Must);
    assert_eq!(got[0].element_refs, Vec::new());
    assert_eq!(got[0].invariant_id, None);
    assert_eq!(got[0].message, "rule owned: src_owner names node svc-gone, which is not in the model");
}

#[test]
fn test_ruleset_owner_that_is_not_a_service_is_reported() {
    let got = run(&db_model(), vec![owner_rule("db-repo")]);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].message, "rule owned: src_owner names node db-repo, which has kind module instead of service");
}

#[test]
fn test_ruleset_unknown_node_is_reported_once_per_linking_invariant_and_ignores_select() {
    let model = db_model_with(vec![
        invariant("inv-a", Some("rule:owned"), Some("must")),
        invariant("inv-b", Some("rule:owned"), Some("should")),
    ]);
    let rules = rules_of(vec![owner_rule("svc-gone"), unit_rule("service-has-area", "must")]);
    let conventions = Conventions::default();
    let registry = EngineRegistry::with_defaults().expect("registry");
    let set = RuleSet::new(&rules, &conventions, &registry).select(&[name("service-has-area")]).expect("selects");
    let got = set.run(&model).expect("runs");
    let seen: Vec<_> = got.iter().map(|v| (v.rule.to_string(), v.invariant_id.clone())).collect();
    assert_eq!(
        seen,
        [
            (UNKNOWN_NODE_VIOLATION.to_owned(), Some(id("inv-a"))),
            (UNKNOWN_NODE_VIOLATION.to_owned(), Some(id("inv-b")))
        ]
    );
}

#[test]
fn test_ruleset_engine_hit_for_a_rule_of_another_engine_is_an_error() {
    let mut registry = EngineRegistry::with_defaults().expect("registry");
    let hit = Hit::on_element(name("db-only"), Ref::Node(id("svc-db")));
    registry.register(stub("custom", Some(hit))).expect("registers");
    let custom = unit_rule("service-has-area", "must");
    let custom = rule(&serde_json::to_string(&custom).expect("encodes").replace("predicate", "custom"));
    let rules = rules_of(vec![rule(DB_ONLY), custom]);
    let conventions = Conventions::default();
    let result = RuleSet::new(&rules, &conventions, &registry).run(&db_model());
    assert!(matches!(result, Err(Error::UnknownRule(n)) if n.as_str() == "db-only"));
}

fn adr(id: &str, status: &str) -> Node {
    let mut node = node(id, "adr", None, None);
    for (key, value) in [("status", status), ("check", "rule:db-only"), ("severity", "should")] {
        node.props.insert(key.to_owned(), value.to_owned());
    }
    node
}

#[test]
fn test_ruleset_accepted_decision_record_supplies_id_and_severity() {
    let got = run(&breaking_model(vec![adr("adr-a", "accepted")]), vec![rule(DB_ONLY)]);
    assert_eq!(got.len(), 1);
    assert_eq!((got[0].invariant_id.clone(), got[0].adr_id.clone()), (None, Some(id("adr-a"))));
    assert_eq!(got[0].severity, RuleSeverity::Should);
    assert_eq!(got[0].source().as_deref(), Some("adr adr-a"));
}

#[test]
fn test_ruleset_proposed_and_rejected_records_do_not_claim_the_rule() {
    for status in ["proposed", "rejected"] {
        let got = run(&breaking_model(vec![adr("adr-a", status)]), vec![rule(DB_ONLY)]);
        assert_eq!(got.len(), 1, "{status}");
        assert_eq!((got[0].adr_id.clone(), got[0].severity), (None, RuleSeverity::Must), "{status}");
    }
}

#[test]
fn test_ruleset_superseding_a_record_retires_its_rule_unless_something_else_links_it() {
    let superseded = |new_check: &str, extra: Vec<Node>| {
        let mut new = adr("adr-new", "accepted");
        new.props.insert("check".to_owned(), new_check.to_owned());
        let nodes = [vec![adr("adr-old", "accepted"), new], extra].concat();
        with_edge(breaking_model(nodes), edge("s1", "supersedes", "adr-new", "adr-old"))
    };
    assert_eq!(run(&superseded("manual", Vec::new()), vec![rule(DB_ONLY)]), Vec::new());

    let carried_on = run(&superseded("rule:db-only", Vec::new()), vec![rule(DB_ONLY)]);
    let sources: Vec<_> = carried_on.iter().map(|v| v.adr_id.clone()).collect();
    assert_eq!(sources, [Some(id("adr-new"))], "only the latest record is named");

    let kept = superseded("manual", vec![invariant("inv-a", Some("rule:db-only"), None)]);
    assert_eq!(run(&kept, vec![rule(DB_ONLY)])[0].invariant_id, Some(id("inv-a")));
}

#[test]
fn test_ruleset_record_naming_a_missing_rule_is_reported_on_the_record() {
    let got = run(&db_model_with(vec![adr("adr-a", "accepted")]), Vec::new());
    assert_eq!(got.len(), 1);
    assert_eq!((got[0].rule.as_str(), got[0].adr_id.clone()), (UNKNOWN_RULE_VIOLATION, Some(id("adr-a"))));
}
