//! Rule violations in diagrams and `check_rules`, over a base that carries rules.

mod common;

use std::collections::BTreeMap;

use cel_app::{Error, RuleMark};
use cel_core::{Cel, Model, NewRule, Op, RuleDef, RuleName, RuleSeverity};
use common::{Harness, edge, harness, id, node};
use serde_json::json;

fn rule(name: &str, severity: &str, spec: serde_json::Value) -> (RuleName, RuleDef) {
    let text = json!({
        "format": 1, "name": name, "engine": "predicate", "severity": severity,
        "message": format!("{name} broken"), "spec": spec
    })
    .to_string();
    (RuleName::new(name).expect("name"), RuleDef::from_json("test rule", &text).expect("rule"))
}

/// The base of `common::harness` with a rule that flags every `calls` edge and one that flags
/// services without an area.
fn harness_with_rules() -> Harness {
    let h = harness();
    let rules: BTreeMap<_, _> = [
        rule("no-calls", "must", json!({"kind": "edge-filter", "when": [{"edge_kind": "calls"}]})),
        rule("needs-area", "should", json!({"kind": "service-has-area"})),
    ]
    .into_iter()
    .collect();
    h.app.set_base_cel(Cel { manifest: None, guide: None, model: h.app.base(), rules }).expect("base");
    h
}

fn add_arealess_service(h: &Harness) {
    h.app.create_layer("l").expect("layer");
    let svc = node("svc", "service", Some("api"), &[]);
    h.app.apply_ops("l", &[Op::AddNode { node: svc }]).expect("ops");
}

fn mark_rules(marks: &[RuleMark]) -> Vec<&str> {
    marks.iter().map(|m| m.rule.as_str()).collect()
}

#[test]
fn test_diagram_marks_a_violating_edge_in_the_base() {
    let h = harness_with_rules();
    let diagram = h.app.diagram(None, &[]).expect("diagram");
    let e1 = diagram.edges.iter().find(|e| e.edge.id == id("e1")).expect("e1");
    assert_eq!(mark_rules(&e1.violations), ["no-calls"]);
    assert_eq!(e1.violations[0].severity, RuleSeverity::Must);
    assert_eq!(e1.violations[0].message, "no-calls broken");
    assert_eq!(e1.violations[0].invariant_id, None);
}

#[test]
fn test_diagram_marks_a_node_and_its_container_only_in_the_composed_view() {
    let h = harness_with_rules();
    add_arealess_service(&h);

    let base = h.app.diagram(None, &[]).expect("diagram");
    let api = base.nodes.iter().find(|n| n.node.id == id("api")).expect("api");
    assert!(!api.violation_below && api.violations.is_empty());

    let composed = h.app.diagram(None, &["l".to_owned()]).expect("diagram");
    let api = composed.nodes.iter().find(|n| n.node.id == id("api")).expect("api");
    assert!(api.violation_below, "a violating child marks its container");
    assert!(api.violations.is_empty());

    let inside = h.app.diagram(Some(&id("api")), &["l".to_owned()]).expect("diagram");
    let svc = inside.nodes.iter().find(|n| n.node.id == id("svc")).expect("svc");
    assert_eq!(mark_rules(&svc.violations), ["needs-area"]);
    assert_eq!(svc.violations[0].severity, RuleSeverity::Should);
}

#[test]
fn test_diagram_marks_an_edge_between_inner_elements_on_the_common_container() {
    let h = harness_with_rules();
    h.app.create_layer("l").expect("layer");
    let ops = [
        Op::AddNode { node: node("a", "component", Some("api"), &[]) },
        Op::AddNode { node: node("b", "component", Some("api"), &[]) },
        Op::AddEdge { edge: edge("e3", "a", "b") },
    ];
    h.app.apply_ops("l", &ops).expect("ops");
    let diagram = h.app.diagram(None, &["l".to_owned()]).expect("diagram");
    let api = diagram.nodes.iter().find(|n| n.node.id == id("api")).expect("api");
    assert!(api.violation_below);
}

#[test]
fn test_diagram_without_rules_has_no_violations() {
    let h = harness();
    let diagram = h.app.diagram(None, &[]).expect("diagram");
    assert!(diagram.edges.iter().all(|e| e.violations.is_empty()));
    assert!(diagram.nodes.iter().all(|n| n.violations.is_empty() && !n.violation_below));
    let report = h.app.check_rules(&[], &[]).expect("check");
    assert!(report.violations.is_empty() && report.new_violations.is_none());
}

#[test]
fn test_check_rules_reports_base_violations_without_new_ones() {
    let h = harness_with_rules();
    let report = h.app.check_rules(&[], &[]).expect("check");
    let flagged: Vec<String> =
        report.violations.iter().flat_map(|v| v.element_refs.iter().map(ToString::to_string)).collect();
    assert_eq!(flagged, ["edge:e1", "edge:e2"]);
    assert!(report.new_violations.is_none());
}

#[test]
fn test_check_rules_for_layers_reports_what_the_layer_adds() {
    let h = harness_with_rules();
    add_arealess_service(&h);
    let report = h.app.check_rules(&["l".to_owned()], &[]).expect("check");
    assert_eq!(report.violations.len(), 3);
    let new = report.new_violations.expect("a layer view reports what is new");
    assert_eq!(new.len(), 1);
    assert_eq!(new[0].rule.as_str(), "needs-area");
}

#[test]
fn test_introduced_violations_match_check_rules_per_layer() {
    let h = harness_with_rules();
    add_arealess_service(&h);
    h.app.create_layer("quiet").expect("layer");
    let names = ["l".to_owned(), "quiet".to_owned()];
    let each = h.app.introduced_violations(&names).expect("introduced");
    assert_eq!(each.len(), 2);
    let expected = h.app.check_rules(&names[..1], &[]).expect("check").new_violations.expect("new");
    assert_eq!(each[0], expected);
    assert_eq!(each[0].len(), 1);
    assert!(each[1].is_empty(), "a layer with no changes introduces nothing");
    let unknown = h.app.introduced_violations(&["nope".to_owned()]);
    assert!(matches!(unknown, Err(Error::UnknownLayer(_))), "{unknown:?}");
}

#[test]
fn test_check_rules_selection_limits_the_run_and_rejects_unknown_names() {
    let h = harness_with_rules();
    let only = RuleName::new("needs-area").expect("name");
    assert!(h.app.check_rules(&[], &[only]).expect("check").violations.is_empty());
    let missing = RuleName::new("nope").expect("name");
    assert!(matches!(h.app.check_rules(&[], &[missing]), Err(Error::Rules(cel_rules::Error::UnknownRule(_)))));
}

#[test]
fn test_set_base_cel_refuses_an_unknown_engine_and_keeps_the_previous_base() {
    let h = harness_with_rules();
    let (name, rule) = rule("r", "must", json!({"kind": "service-has-area"}));
    let mut value = serde_json::to_value(&rule).expect("value");
    value["engine"] = json!("datalog");
    let rule = serde_json::from_value(value).expect("rule");
    let cel = Cel { manifest: None, guide: None, model: Model::new(), rules: BTreeMap::from([(name, rule)]) };
    assert!(matches!(h.app.set_base_cel(cel), Err(Error::Rules(cel_rules::Error::UnknownEngine(_)))));
    assert!(!h.app.base().nodes.is_empty(), "the previous base is still installed");
    assert_eq!(h.app.check_rules(&[], &[]).expect("check").violations.len(), 2, "with its rules");
}

#[test]
fn test_diagram_lists_violations_that_flag_no_element_as_rule_problems() {
    let h = harness();
    let (name, rule) = rule(
        "ghost-owner",
        "must",
        json!({"kind": "edge-filter", "when": [{"edge_kind": "calls", "src_owner": "ghost"}]}),
    );
    let cel = Cel { manifest: None, guide: None, model: h.app.base(), rules: BTreeMap::from([(name, rule)]) };
    h.app.set_base_cel(cel).expect("base");
    let diagram = h.app.diagram(None, &[]).expect("diagram");
    assert_eq!(diagram.rule_problems.len(), 1, "{:?}", diagram.rule_problems);
    assert_eq!(diagram.rule_problems[0].rule.as_str(), "rule-unknown-node");
    assert!(diagram.edges.iter().all(|e| e.violations.is_empty()));
}

#[test]
fn test_diagram_judges_a_layer_with_the_rules_of_the_base_only() {
    let h = harness();
    let (name, rule) = rule("no-calls", "must", json!({"kind": "edge-filter", "when": [{"edge_kind": "calls"}]}));
    let dir = tempfile::tempdir().expect("dir");
    let cel = Cel { manifest: None, guide: None, model: h.app.base(), rules: BTreeMap::from([(name, rule)]) };
    for (path, text) in cel_core::serialize_cel(&cel).expect("files") {
        let target = dir.path().join(path);
        std::fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        std::fs::write(target, text).expect("write");
    }
    h.app.load_layer("with-rules", &cel_app::DirSource::new(dir.path())).expect("layer");
    let diagram = h.app.diagram(None, &["with-rules".to_owned()]).expect("diagram");
    assert!(diagram.edges.iter().all(|e| e.violations.is_empty()), "the base has no rules, and a layer brings none");
}

#[test]
fn test_diagrams_skip_the_rule_run_when_asked() {
    let h = harness_with_rules();
    let both = h.app.diagrams(&[None, Some(&id("api"))], &[], true).expect("diagrams");
    assert!(both[0].edges.iter().any(|e| !e.violations.is_empty()));
    let off = h.app.diagrams(&[None, Some(&id("api"))], &[], false).expect("diagrams");
    assert_eq!(off.len(), 2);
    assert!(off.iter().all(|d| d.edges.iter().all(|e| e.violations.is_empty()) && d.rule_problems.is_empty()));
}

#[test]
fn test_load_base_carries_the_rules_of_the_source() {
    let h = harness();
    let (name, rule) = rule("no-calls", "must", json!({"kind": "edge-filter", "when": [{"edge_kind": "calls"}]}));
    let cel = Cel { manifest: None, guide: None, model: h.app.base(), rules: BTreeMap::from([(name, rule)]) };
    let dir = tempfile::tempdir().expect("dir");
    for (path, text) in cel_core::serialize_cel(&cel).expect("files") {
        let target = dir.path().join(path);
        std::fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        std::fs::write(target, text).expect("write");
    }
    h.app.load_base(&cel_app::DirSource::new(dir.path())).expect("load");
    let report = h.app.check_rules(&[], &[]).expect("check");
    assert_eq!(report.violations.len(), 2);
}

fn new_rule(value: serde_json::Value) -> NewRule {
    let mut rule = json!({"name": "r", "severity": "must", "message": "m"});
    for (key, value) in value.as_object().expect("fields") {
        rule[key] = value.clone();
    }
    serde_json::from_value(rule).expect("rule")
}

#[test]
fn test_preview_rule_shows_missing_nodes_and_rules_about_source_files() {
    let h = harness_with_rules();
    let missing = json!({"spec": {"kind": "edge-filter", "when": [{"src_under": "ghost"}]}});
    let view = h.app.preview_rule(new_rule(missing)).expect("preview");
    assert!(view.violations.is_empty() && view.problems.iter().any(|p| p.contains("ghost")), "{view:?}");

    let source = json!({"spec": {"kind": "forbid-imports", "paths": ["a/*"], "specifiers": ["x"]}});
    let view = h.app.preview_rule(new_rule(source)).expect("preview");
    assert!(view.needs_source && view.violations.is_empty());
    assert_eq!(view.rule.engine().as_str(), "imports");

    let replaced = json!({"name": "no-calls", "spec": {"kind": "edge-filter", "when": [{"edge_kind": "never"}]}});
    assert!(h.app.preview_rule(new_rule(replaced)).expect("preview").violations.is_empty());
    let stored = h.app.rule(&RuleName::new("no-calls").expect("name")).expect("rule");
    assert!(!stored.violations.is_empty(), "the stored rule is unchanged");
}

#[test]
fn test_save_rule_refuses_a_rule_that_means_nothing_and_a_model_it_does_not_own() {
    let h = harness_with_rules();
    let imports = |glob: &str, codebase: Option<&str>| {
        new_rule(
            json!({"codebase": codebase, "spec": {"kind": "forbid-imports", "paths": [glob], "specifiers": ["x"]}}),
        )
    };
    let refused = [
        h.app.save_rule(imports("[", None)),
        h.app.save_rule(imports("a", Some("nowhere"))),
        h.app.save_rule(new_rule(json!({"spec": {"kind": "edge-filter", "when": []}}))),
        h.app.save_rule(new_rule(json!({"spec": {"kind": "max-children"}}))),
    ];
    assert!(matches!(refused[0], Err(Error::Rules(cel_rules::Error::BadGlob { .. }))), "{:?}", refused[0]);
    assert!(matches!(refused[1], Err(Error::UnknownCodebase(_))), "{:?}", refused[1]);
    assert!(matches!(refused[2], Err(Error::Core(cel_core::Error::EmptyRuleWhen(_)))), "{:?}", refused[2]);
    assert!(matches!(refused[3], Err(Error::ModelNotOwned)), "{:?}", refused[3]);
    let unknown = h.app.rule(&RuleName::new("nope").expect("name"));
    assert!(matches!(unknown, Err(Error::Rules(cel_rules::Error::UnknownRule(_)))));
    assert_eq!(h.app.rules().expect("rules").len(), 2);
}
