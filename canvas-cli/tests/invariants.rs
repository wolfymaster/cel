mod common;

use std::path::Path;

use canvas_cli::agent::ReplayRunner;
use canvas_cli::curate::UnitStatus;
use canvas_cli::curation::CurateConfig;
use canvas_cli::invariants::import;
use canvas_cli::{Repo, Reporter};
use common::Fixture;
use serde_json::{Value, json};

const DOC: &str =
    "# Project rules\n\n## Commits\n\nNever add AI attribution.\n\n## Branches\n\nNever merge before CI is green.\n";

fn repo_with_doc() -> Fixture {
    let repo = Fixture::new();
    repo.write("CLAUDE.md", DOC).write("src/a.ts", "export const a = 1;\n");
    repo.commit("code");
    repo.init_canvas();
    repo.node("ci", "service", None, &[]);
    repo.commit("canvas");
    repo
}

fn invariant(id: &str, name: &str, props: Value) -> Value {
    json!({"op": "add_node", "node": {
        "id": id, "kind": "invariant", "name": name, "parent_id": null, "tags": [], "contract": "rule",
        "code_refs": [], "props": props}})
}

fn good_props() -> Value {
    json!({"severity": "must", "source": "CLAUDE.md#Commits", "check": "manual"})
}

fn constrains(id: &str, from: &str, to: &str) -> Value {
    json!({"op": "add_edge", "edge": {"id": id, "from": from, "to": to, "kind": "constrains", "label": ""}})
}

fn run(repo: &Fixture, answers: Vec<String>, dry_run: bool) -> (canvas_cli::curate::CurateReport, ReplayRunner) {
    let runner = ReplayRunner::new(answers);
    let opened = Repo::open(repo.path(), canvas_app::Services::system().unwrap()).unwrap();
    let config = CurateConfig { max_attempts: 1 };
    let report = import(&opened, Path::new("CLAUDE.md"), dry_run, &config, &runner, &Reporter::silent()).unwrap();
    (report, runner)
}

fn text(ops: &[Value]) -> String {
    serde_json::to_string(ops).unwrap()
}

#[test]
fn test_invariants_import_writes_validated_invariants() {
    let repo = repo_with_doc();
    let ops = text(&[invariant("i1", "No AI attribution", good_props()), constrains("c1", "i1", "ci")]);
    let (report, runner) = run(&repo, vec![ops], false);
    let unit = &report.units[0];
    assert_eq!(unit.status, UnitStatus::Written, "{:?}", unit.errors);
    assert_eq!(unit.unit, "invariants:CLAUDE.md");
    assert!(runner.prompts()[0].contains("`ci` (service)"), "existing nodes are listed");
    let written = std::fs::read_to_string(repo.path().join(".canvas/nodes/inv-no-ai-attribution.json")).unwrap();
    assert!(written.contains("CLAUDE.md#Commits"));
    assert_eq!(repo.canvas(&["check"]).code, 0, "{}", repo.canvas(&["check"]).stdout);
}

#[test]
fn test_invariants_import_validation_table() {
    let cases: Vec<(&str, Vec<Value>, &str)> = vec![
        (
            "missing source",
            vec![invariant("i1", "Rule", json!({"severity": "must", "check": "manual"})), constrains("c1", "i1", "ci")],
            "must be CLAUDE.md#<heading>",
        ),
        (
            "source of another file",
            vec![
                invariant("i1", "Rule", json!({"severity": "must", "source": "AGENTS.md#Commits", "check": "manual"})),
                constrains("c1", "i1", "ci"),
            ],
            "must be CLAUDE.md#<heading>",
        ),
        (
            "heading that does not exist",
            vec![
                invariant("i1", "Rule", json!({"severity": "must", "source": "CLAUDE.md#Nowhere", "check": "manual"})),
                constrains("c1", "i1", "ci"),
            ],
            "is not a heading of CLAUDE.md",
        ),
        (
            "bad severity",
            vec![
                invariant("i1", "Rule", json!({"severity": "maybe", "source": "CLAUDE.md#Commits", "check": "manual"})),
                constrains("c1", "i1", "ci"),
            ],
            "severity",
        ),
        (
            "missing check",
            vec![
                invariant("i1", "Rule", json!({"severity": "must", "source": "CLAUDE.md#Commits"})),
                constrains("c1", "i1", "ci"),
            ],
            "prop check is required",
        ),
        ("no constrains edge", vec![invariant("i1", "Rule", good_props())], "no constrains edge to an existing node"),
        (
            "constrains only another new node",
            vec![
                invariant("i1", "Rule", good_props()),
                invariant("i2", "Other", good_props()),
                constrains("c1", "i1", "i2"),
            ],
            "no constrains edge to an existing node",
        ),
        (
            "not an invariant",
            vec![json!({"op": "add_node", "node": {"id": "n1", "kind": "service", "name": "X", "parent_id": null,
                "tags": [], "contract": "", "code_refs": []}})],
            "only invariant nodes may be added",
        ),
        (
            "other edge kinds",
            vec![
                invariant("i1", "Rule", good_props()),
                constrains("c1", "i1", "ci"),
                json!({"op": "add_edge", "edge": {"id": "c2", "from": "i1", "to": "ci", "kind": "calls", "label": ""}}),
            ],
            "only constrains edges may be added",
        ),
        ("changing existing nodes", vec![json!({"op": "remove_node", "id": "ci"})], "may only add elements"),
    ];
    for (name, ops, needle) in cases {
        let repo = repo_with_doc();
        let (report, _) = run(&repo, vec![text(&ops)], false);
        let unit = &report.units[0];
        assert_eq!(unit.status, UnitStatus::Failed, "{name}: {unit:?}");
        assert!(unit.errors.iter().any(|e| e.contains(needle)), "{name}: {:?}", unit.errors);
        assert!(!repo.path().join(".canvas/nodes/inv-rule.json").exists(), "{name}: nothing written");
    }
}

#[test]
fn test_invariants_import_rejects_files_outside_the_repository() {
    let repo = repo_with_doc();
    let opened = Repo::open(repo.path(), canvas_app::Services::system().unwrap()).unwrap();
    let config = CurateConfig::default();
    for file in ["../outside.md", "/etc/hostname", "missing.md", "src"] {
        let runner = ReplayRunner::new(vec![]);
        assert!(import(&opened, Path::new(file), true, &config, &runner, &Reporter::silent()).is_err(), "{file}");
        assert!(runner.prompts().is_empty(), "{file}");
    }
}

#[test]
fn test_invariants_prompt_matches_the_golden_file() {
    let repo = repo_with_doc();
    let (_, runner) = run(&repo, vec!["[]".into()], true);
    let path = common::golden("invariants.md");
    let got = &runner.prompts()[0];
    if std::env::var_os("CANVAS_BLESS").is_some() {
        std::fs::write(&path, got).unwrap();
    }
    let want = std::fs::read_to_string(&path).expect("golden; regenerate with CANVAS_BLESS=1");
    assert_eq!(*got, want);
}

#[test]
fn test_invariants_import_twice_is_idempotent() {
    let repo = repo_with_doc();
    let ops = text(&[invariant("i1", "No AI attribution", good_props()), constrains("c1", "i1", "ci")]);
    let (first, _) = run(&repo, vec![ops.clone()], false);
    assert_eq!(first.units[0].status, UnitStatus::Written, "{:?}", first.units[0].errors);
    repo.commit("imported");
    let before = std::fs::read_to_string(repo.path().join(".canvas/nodes/inv-no-ai-attribution.json")).unwrap();

    let (second, runner) = run(&repo, vec![ops], false);
    let unit = &second.units[0];
    assert_eq!(unit.status, UnitStatus::Written, "{:?}", unit.errors);
    assert!(unit.files.is_empty(), "nothing is rewritten: {:?}", unit.files);
    let summary = unit.summary.as_ref().unwrap();
    assert_eq!((summary.nodes.added, summary.edges.added), (0, 0));
    assert!(runner.prompts()[0].contains("Invariants already recorded"));
    assert!(runner.prompts()[0].contains("source: CLAUDE.md#Commits"));
    assert_eq!(std::fs::read_to_string(repo.path().join(".canvas/nodes/inv-no-ai-attribution.json")).unwrap(), before);
    assert_eq!(repo.canvas(&["check"]).code, 0);
}

#[test]
fn test_invariants_import_of_a_clashing_name_from_another_source_says_already_imported() {
    let repo = repo_with_doc();
    let first = text(&[invariant("i1", "A rule", good_props()), constrains("c1", "i1", "ci")]);
    run(&repo, vec![first], false);
    repo.commit("imported");
    let other_source = json!({"severity": "must", "source": "CLAUDE.md#Branches", "check": "manual"});
    let clash = text(&[invariant("i1", "A rule", other_source), constrains("c1", "i1", "ci")]);
    let (report, _) = run(&repo, vec![clash], false);
    let unit = &report.units[0];
    assert_eq!(unit.status, UnitStatus::Failed);
    assert!(unit.errors.iter().any(|e| e.contains("already imported (source CLAUDE.md#Commits)")), "{:?}", unit.errors);
}
