mod common;

use std::fs;
use std::path::Path;

use common::{Fixture, run_in};
use serde_json::{Value, json};

const MUST_RULE: &str = "no-direct-calls";
const SHOULD_RULE: &str = "services-have-areas";

fn rule_file(name: &str, severity: &str, spec: &Value) -> String {
    let rule = json!({
        "format": 1, "name": name, "engine": "predicate", "severity": severity,
        "message": format!("{name} broken"), "spec": spec
    });
    format!("{}\n", serde_json::to_string_pretty(&rule).expect("json"))
}

fn must_rule() -> String {
    rule_file(
        MUST_RULE,
        "must",
        &json!({"kind": "edge-filter", "when": [{"edge_kind": "calls", "cross_service": true}]}),
    )
}

fn should_rule() -> String {
    rule_file(SHOULD_RULE, "should", &json!({"kind": "service-has-area"}))
}

fn write_edge(repo: &Fixture, id: &str, from: &str, to: &str) {
    let edge = json!({"id": id, "from": from, "to": to, "kind": "calls", "label": ""});
    repo.write(&format!(".cel/edges/{id}.json"), &format!("{edge}\n"));
}

/// Two services whose modules call each other: one `must` violation (edge e1), and two `should`
/// violations (the services lack an area).
fn calling_services() -> Fixture {
    let repo = services_without_call();
    write_edge(&repo, "e1", "m1", "n1");
    repo
}

fn services_without_call() -> Fixture {
    let repo = Fixture::new();
    repo.write("a.txt", "x");
    repo.commit("code");
    repo.init_cel();
    repo.node("s1", "service", None, &[]).node("s2", "service", None, &[]);
    for (service, prefix) in [("s1", "m"), ("s2", "n")] {
        for i in 1..=3 {
            repo.node(&format!("{prefix}{i}"), "module", Some(service), &[]);
        }
    }
    repo
}

fn with_rules(repo: &Fixture, files: &[(&str, String)]) {
    for (name, body) in files {
        repo.write(&format!(".cel/rules/{name}.json"), body);
    }
    repo.commit("rules");
}

fn rule_names(run: &common::Run) -> Vec<String> {
    run.json()["violations"]
        .as_array()
        .expect("violations")
        .iter()
        .map(|v| v["rule"].as_str().unwrap().into())
        .collect()
}

#[test]
fn test_check_rules_runs_every_rule() {
    let repo = calling_services();
    with_rules(&repo, &[(MUST_RULE, must_rule()), (SHOULD_RULE, should_rule())]);
    let run = repo.cel(&["check", "--rules", "--json"]);
    assert_eq!(run.code, 1, "{}", run.stdout);
    assert_eq!(rule_names(&run), [MUST_RULE, SHOULD_RULE, SHOULD_RULE]);
}

#[test]
fn test_check_rules_json_shape_wraps_findings_and_violations() {
    let repo = calling_services();
    with_rules(&repo, &[(MUST_RULE, must_rule())]);
    let got = repo.cel(&["check", "--rules", "--json"]).json();
    assert_eq!(got["findings"]["errors"], 0);
    assert_eq!(
        got["violations"],
        json!([{
            "invariant_id": null, "rule": MUST_RULE, "severity": "must",
            "element_refs": ["edge:e1"], "message": "no-direct-calls broken"
        }])
    );
}

#[test]
fn test_check_rules_selection_runs_only_the_named_rules() {
    let repo = calling_services();
    with_rules(&repo, &[(MUST_RULE, must_rule()), (SHOULD_RULE, should_rule())]);
    let run = repo.cel(&["check", &format!("--rules={SHOULD_RULE}"), "--json"]);
    assert_eq!(rule_names(&run), [SHOULD_RULE, SHOULD_RULE]);
    let both = repo.cel(&["check", &format!("--rules={MUST_RULE},{SHOULD_RULE}"), "--json"]);
    assert_eq!(rule_names(&both).len(), 3);
}

#[test]
fn test_check_rules_unknown_name_is_a_usage_error() {
    let repo = calling_services();
    with_rules(&repo, &[(MUST_RULE, must_rule())]);
    let run = repo.cel(&["check", "--rules=nope"]);
    assert_eq!(run.code, 2);
    assert!(run.stderr.contains("nope"), "{}", run.stderr);
    assert_eq!(repo.cel(&["check", "--rules=Not_Kebab"]).code, 2);
}

#[test]
fn test_check_rules_should_only_violations_exit_zero() {
    let repo = calling_services();
    with_rules(&repo, &[(SHOULD_RULE, should_rule())]);
    let run = repo.cel(&["check", "--rules"]);
    assert_eq!(run.code, 0, "{}", run.stdout);
    assert!(run.stdout.contains("should[services-have-areas] node:s1: services-have-areas broken"), "{}", run.stdout);
    assert!(run.stdout.contains("2 rule violations"), "{}", run.stdout);
}

#[test]
fn test_check_rules_must_violation_exits_one() {
    let repo = calling_services();
    with_rules(&repo, &[(MUST_RULE, must_rule())]);
    let run = repo.cel(&["check", "--rules"]);
    assert_eq!(run.code, 1);
    assert!(run.stdout.contains("must[no-direct-calls] edge:e1"), "{}", run.stdout);
}

#[test]
fn test_check_rules_without_rule_files_exits_zero() {
    let repo = calling_services();
    repo.commit("model");
    let run = repo.cel(&["check", "--rules", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stdout);
    assert_eq!(run.json()["violations"], json!([]));
}

#[test]
fn test_check_rules_clean_model_with_rules_exits_zero() {
    let repo = services_without_call();
    with_rules(&repo, &[(MUST_RULE, must_rule())]);
    let run = repo.cel(&["check", "--rules"]);
    assert_eq!(run.code, 0, "{}", run.stdout);
    assert!(run.stdout.ends_with("0 errors, 0 warnings, 0 rule violations\n"), "{}", run.stdout);
    assert!(!run.stdout.contains("rule violations:"), "{}", run.stdout);
}

#[test]
fn test_check_rules_text_lists_violations_under_a_header_before_one_summary() {
    let repo = calling_services();
    with_rules(&repo, &[(MUST_RULE, must_rule())]);
    let run = repo.cel(&["check", "--rules"]);
    assert!(
        run.stdout.ends_with(
            "rule violations:\n  must[no-direct-calls] edge:e1: no-direct-calls broken\n\
             0 errors, 0 warnings, 1 rule violations\n"
        ),
        "{}",
        run.stdout
    );
}

#[test]
fn test_check_rules_violation_without_elements_has_no_stray_separator() {
    let repo = services_without_call();
    let spec = json!({"kind": "edge-filter", "when": [{"dst_owner": "ghost"}]});
    with_rules(&repo, &[("ghost-owner", rule_file("ghost-owner", "must", &spec))]);
    let run = repo.cel(&["check", "--rules"]);
    assert!(run.stdout.contains("rule-unknown-node"), "{}", run.stdout);
    assert!(!run.stdout.contains("] :") && !run.stdout.contains("]  "), "{}", run.stdout);
}

#[test]
fn test_check_rules_invariant_severity_overrides_the_rules_own() {
    let repo = calling_services();
    with_rules(&repo, &[(SHOULD_RULE, should_rule())]);
    let invariant = json!({
        "id": "inv-areas", "kind": "invariant", "name": "inv", "parent_id": null, "tags": [], "contract": "",
        "code_refs": [], "props": {"check": format!("rule:{SHOULD_RULE}"), "severity": "must"}
    });
    repo.write(".cel/nodes/inv-areas.json", &format!("{invariant}\n"));
    let run = repo.cel(&["check", "--rules", "--json"]);
    let violations = run.json()["violations"].as_array().unwrap().clone();
    assert!(!violations.is_empty());
    assert!(violations.iter().all(|v| v["severity"] == "must" && v["invariant_id"] == "inv-areas"), "{violations:?}");
    assert_eq!(run.code, 1);
}

#[test]
fn test_check_rules_unknown_engine_is_a_usage_error() {
    let repo = calling_services();
    let rule = must_rule().replace("\"predicate\"", "\"nope-engine\"");
    with_rules(&repo, &[(MUST_RULE, rule)]);
    let run = repo.cel(&["check", "--rules"]);
    assert_eq!(run.code, 2);
    assert!(run.stderr.contains("nope-engine"), "{}", run.stderr);
}

#[test]
fn test_check_rules_unknown_name_is_a_usage_error_even_when_the_cel_does_not_load() {
    let repo = calling_services();
    with_rules(&repo, &[(MUST_RULE, "{".to_string())]);
    assert_eq!(repo.cel(&["check", "--rules=nope"]).code, 2);
    assert_eq!(repo.cel(&["check", &format!("--rules={MUST_RULE}")]).code, 1);
}

#[test]
fn test_check_rules_malformed_flags_are_usage_errors() {
    let repo = calling_services();
    for args in [&["check", "--rules", "a"][..], &["check", "--rules="], &["check", "--rules=a,,b"]] {
        assert_eq!(repo.cel(args).code, 2, "{args:?}");
    }
}

#[test]
fn test_check_rules_missing_rules_dir_is_a_usage_error() {
    let repo = calling_services();
    let run = repo.cel(&["check", "--rules", "--rules-dir", "/nonexistent/rules-dir"]);
    assert_eq!(run.code, 2);
    assert!(run.stderr.contains("/nonexistent/rules-dir"), "{}", run.stderr);
}

#[test]
fn test_check_rules_dir_errors_name_the_real_path() {
    let repo = calling_services();
    let dir = rules_dir(&[(MUST_RULE, "{".to_string())]);
    let run = repo.cel(&["check", "--rules", "--rules-dir", &arg(dir.path())]);
    assert_eq!(run.code, 2);
    assert!(run.stderr.contains(&arg(dir.path())), "{}", run.stderr);
    let mismatched = rules_dir(&[("other-name", must_rule())]);
    assert_eq!(repo.cel(&["check", "--rules", "--rules-dir", &arg(mismatched.path())]).code, 2);
}

#[test]
fn test_check_rules_on_a_legacy_cel_runs_directory_rules() {
    let repo = Fixture::new();
    repo.node("n1", "module", None, &[]);
    repo.commit("legacy model");
    let dir = rules_dir(&[(MUST_RULE, must_rule())]);
    let run = repo.cel(&["check", "--rules", "--rules-dir", &arg(dir.path()), "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(run.json()["violations"], json!([]));
    assert_eq!(run.json()["findings"]["issues"][0]["rule"], "legacy-v0");
}

#[test]
fn test_check_without_rules_keeps_the_plain_report_shape() {
    let repo = calling_services();
    with_rules(&repo, &[(MUST_RULE, must_rule())]);
    let run = repo.cel(&["check", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stdout);
    let keys: Vec<_> = run.json().as_object().unwrap().keys().cloned().collect();
    assert_eq!(keys, ["errors", "issues", "warnings"]);
    let text = repo.cel(&["check"]);
    repo.git(&["rm", "-r", "-q", ".cel/rules"]);
    repo.commit("drop rules");
    assert_eq!(repo.cel(&["check", "--json"]).stdout, run.stdout);
    assert_eq!(repo.cel(&["check"]).stdout, text.stdout);
}

#[test]
fn test_check_rules_bad_rule_file_is_a_format_error() {
    let repo = calling_services();
    with_rules(&repo, &[(MUST_RULE, "{".to_string())]);
    let run = repo.cel(&["check", "--rules", "--json"]);
    assert_eq!(run.code, 1);
    assert_eq!(run.json()["findings"]["issues"][0]["rule"], "format");
    assert_eq!(run.json()["violations"], json!([]));
}

fn rules_dir(files: &[(&str, String)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    for (name, body) in files {
        fs::write(dir.path().join(format!("{name}.json")), body).expect("write rule");
    }
    dir
}

fn arg(dir: &Path) -> String {
    dir.display().to_string()
}

#[test]
fn test_check_rules_dir_adds_rules_the_cel_lacks() {
    let repo = calling_services();
    repo.commit("model");
    let dir = rules_dir(&[(MUST_RULE, must_rule())]);
    let run = repo.cel(&["check", "--rules", "--rules-dir", &arg(dir.path()), "--json"]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert_eq!(rule_names(&run), [MUST_RULE]);
}

#[test]
fn test_check_rules_dir_name_in_both_places_is_an_error() {
    let repo = calling_services();
    with_rules(&repo, &[(MUST_RULE, must_rule())]);
    let dir = rules_dir(&[(MUST_RULE, must_rule())]);
    let run = repo.cel(&["check", "--rules", "--rules-dir", &arg(dir.path())]);
    assert_eq!(run.code, 2);
    assert!(run.stderr.contains("both"), "{}", run.stderr);
}

#[test]
fn test_check_rules_dir_rejects_a_file_that_is_not_a_rule() {
    let repo = calling_services();
    repo.commit("model");
    let dir = rules_dir(&[(MUST_RULE, must_rule())]);
    fs::write(dir.path().join("notes.txt"), "hi").unwrap();
    assert_eq!(repo.cel(&["check", "--rules", "--rules-dir", &arg(dir.path())]).code, 2);
}

#[test]
fn test_check_rules_dir_needs_rules() {
    let repo = calling_services();
    let dir = rules_dir(&[]);
    assert_eq!(repo.cel(&["check", "--rules-dir", &arg(dir.path())]).code, 2);
}

#[test]
fn test_check_rules_woofx3_fixture_reports_twelve_bus_violations() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../cel-rules/tests/fixtures/woofx3/.cel");
    let repo = Fixture::new();
    repo.write("a.txt", "x");
    for dir in ["nodes", "edges"] {
        for entry in fs::read_dir(fixture.join(dir)).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap();
            repo.write(&format!(".cel/{dir}/{name}"), &fs::read_to_string(&path).unwrap());
        }
    }
    repo.write(".cel/cel.json", &fs::read_to_string(fixture.join("cel.json")).unwrap());
    repo.commit("model");
    let run = repo.cel(&["check", "--rules=bus-cloudevents", "--rules-dir", &arg(&fixture.join("rules")), "--json"]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    let violations = run.json()["violations"].as_array().unwrap().clone();
    assert_eq!(violations.len(), 12, "{violations:?}");
    assert!(violations.iter().all(|v| v["invariant_id"] == "inv-bus-cloudevents"));
}

#[test]
fn test_diff_reports_a_violation_the_head_introduces() {
    let repo = services_without_call();
    with_rules(&repo, &[(MUST_RULE, must_rule())]);
    repo.git(&["switch", "-q", "-c", "feat"]);
    write_edge(&repo, "e1", "m1", "n1");
    repo.commit("add call");
    let run = repo.cel(&["diff", "main", "feat", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let got = run.json();
    assert_eq!(got["new_violations"][0]["rule"], MUST_RULE);
    assert_eq!(got["new_violations"][0]["element_refs"], json!(["edge:e1"]));
    let text = repo.cel(&["diff", "main", "feat"]).stdout;
    assert!(text.contains("new rule violations:\n  must[no-direct-calls] edge:e1"), "{text}");
}

#[test]
fn test_diff_does_not_report_a_violation_the_base_already_has() {
    let repo = calling_services();
    with_rules(&repo, &[(MUST_RULE, must_rule())]);
    repo.git(&["switch", "-q", "-c", "feat"]);
    repo.node("m4", "module", Some("s1"), &[]);
    repo.commit("unrelated change");
    let run = repo.cel(&["diff", "main", "feat", "--json"]);
    assert_eq!(run.json()["new_violations"], json!([]));
    assert!(!repo.cel(&["diff", "main", "feat"]).stdout.contains("new rule violations"));
}

#[test]
fn test_schema_kind_rule_prints_the_rule_schema() {
    let dir = tempfile::tempdir().unwrap();
    let all = run_in(dir.path(), &["schema"]).json();
    let one = run_in(dir.path(), &["schema", "--kind", "rule"]);
    assert_eq!(one.code, 0, "{}", one.stderr);
    assert_eq!(one.json(), all["rule"]);
}

#[test]
fn test_diff_unknown_engine_in_head_is_a_usage_error() {
    let repo = services_without_call();
    repo.commit("model");
    repo.git(&["switch", "-q", "-c", "feat"]);
    with_rules(&repo, &[(MUST_RULE, must_rule().replace("\"predicate\"", "\"nope-engine\""))]);
    assert_eq!(repo.cel(&["diff", "main", "feat"]).code, 2);
}

#[test]
fn test_diff_against_a_base_without_a_model_reports_every_head_violation() {
    let repo = Fixture::new();
    repo.write("a.txt", "x");
    repo.commit("code");
    repo.git(&["switch", "-q", "-c", "feat"]);
    repo.init_cel();
    for (service, prefix) in [("s1", "m"), ("s2", "n")] {
        repo.node(service, "service", None, &[]);
        for i in 1..=3 {
            repo.node(&format!("{prefix}{i}"), "module", Some(service), &[]);
        }
    }
    write_edge(&repo, "e1", "m1", "n1");
    with_rules(&repo, &[(MUST_RULE, must_rule())]);
    let run = repo.cel(&["diff", "feat", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(run.json()["new_violations"][0]["element_refs"], json!(["edge:e1"]));
}

/// A clean base with the must rule committed, and a draft layer `feat` that adds the violating
/// call edge `e1` between the services' modules.
fn repo_with_layer(changes: cel_core::Diff) -> Fixture {
    let repo = services_without_call();
    with_rules(&repo, &[(MUST_RULE, must_rule())]);
    put_layer(&repo, "feat", changes);
    repo
}

fn put_layer(repo: &Fixture, name: &str, changes: cel_core::Diff) {
    let project = cel_cli::Repo::open(repo.path(), cel_app::Services::system().expect("services")).expect("open");
    let layers = cel_app::GitLayerStore::new(project.cel_repo().clone());
    cel_app::LayerStore::put(
        &layers,
        cel_app::LayerRecord {
            name: name.to_owned(),
            origin: cel_app::LayerOrigin::Draft,
            state: cel_core::LifecycleState::Drafting,
            changes,
            spec: None,
            spec_base: None,
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_000,
            narration: Default::default(),
            branches: Vec::new(),
            pushed: None,
            version: 0,
        },
    )
    .expect("put layer");
}

fn call_edge_change() -> cel_core::Diff {
    let edge = cel_core::Edge {
        id: cel_core::Id::new("e1").expect("id"),
        from: cel_core::Id::new("m1").expect("id"),
        to: cel_core::Id::new("n1").expect("id"),
        kind: cel_core::Kind::new("calls").expect("kind"),
        label: String::new(),
    };
    [(
        cel_core::Ref::Edge(edge.id.clone()),
        cel_core::Change { kind: cel_core::ChangeKind::Added, after: Some(cel_core::Element::Edge(edge)) },
    )]
    .into()
}

#[test]
fn test_check_layers_fails_on_a_must_violation_the_layer_introduces() {
    let repo = repo_with_layer(call_edge_change());
    let run = repo.cel(&["check", "--layers", "feat", "--format", "json"]);
    assert_eq!(run.code, 1, "{}", run.stdout);
    let got = run.json();
    assert_eq!(got["layers"], json!(["feat"]));
    assert_eq!(got["new_violations"].as_array().unwrap().len(), 1);
    assert_eq!(got["new_violations"][0]["rule"], MUST_RULE);
    assert_eq!(got["new_violations"][0]["severity"], "must");
    assert_eq!(got["violations"], got["new_violations"], "the base has none of its own");
}

#[test]
fn test_check_layers_passes_when_the_layer_breaks_nothing() {
    let repo = repo_with_layer(Default::default());
    let run = repo.cel(&["check", "--layers", "feat", "--format", "json"]);
    assert_eq!(run.code, 0, "{}", run.stdout);
    assert_eq!(run.json()["violations"], json!([]));
    assert_eq!(run.json()["new_violations"], json!([]));
}

#[test]
fn test_check_layers_unknown_layer_could_not_run() {
    let repo = repo_with_layer(Default::default());
    let run = repo.cel(&["check", "--layers", "nope"]);
    assert_eq!(run.code, 2, "{}", run.stderr);
    assert!(run.stderr.contains("nope"), "{}", run.stderr);
}

#[test]
fn test_diff_layer_reports_the_layer_changes_and_new_violations() {
    let repo = repo_with_layer(call_edge_change());
    let run = repo.cel(&["diff", "--layer", "feat", "--format", "json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let got = run.json();
    assert_eq!(got["head"], "layer:feat");
    assert_eq!(got["added"], json!(["edge:e1"]));
    assert_eq!(got["new_violations"].as_array().unwrap().len(), 1);
    let markdown = repo.cel(&["diff", "--layer", "feat", "--format", "markdown"]);
    assert!(markdown.stdout.contains("### New rule violations"), "{}", markdown.stdout);
    assert!(markdown.stdout.contains("edge:e1"), "{}", markdown.stdout);
}

#[test]
fn test_diff_layer_unknown_layer_could_not_run() {
    let repo = repo_with_layer(Default::default());
    assert_eq!(repo.cel(&["diff", "--layer", "nope"]).code, 2);
}
