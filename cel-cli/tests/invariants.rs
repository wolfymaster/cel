mod common;

use std::path::Path;

use cel_cli::agent::ReplayRunner;
use cel_cli::curate::UnitStatus;
use cel_cli::curation::CurateConfig;
use cel_cli::invariants::import;
use cel_cli::{Repo, Reporter};
use common::Fixture;
use serde_json::{Value, json};

const DOC: &str =
    "# Project rules\n\n## Commits\n\nNever add AI attribution.\n\n## Branches\n\nNever merge before CI is green.\n";

fn repo_with_doc() -> Fixture {
    let repo = Fixture::new();
    repo.write("CLAUDE.md", DOC).write("src/a.ts", "export const a = 1;\n");
    repo.commit("code");
    repo.init_cel();
    repo.node("ci", "service", None, &[]);
    repo.commit("cel");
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

fn run(repo: &Fixture, answers: Vec<String>, dry_run: bool) -> (cel_cli::curate::CurateReport, ReplayRunner) {
    let runner = ReplayRunner::new(answers);
    let opened = repo.opened();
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
    let written = std::fs::read_to_string(repo.path().join(".cel/nodes/inv-no-ai-attribution.json")).unwrap();
    assert!(written.contains("CLAUDE.md#Commits"));
    assert_eq!(repo.cel(&["check"]).code, 0, "{}", repo.cel(&["check"]).stdout);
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
        assert!(!repo.path().join(".cel/nodes/inv-rule.json").exists(), "{name}: nothing written");
    }
}

#[test]
fn test_invariants_import_rejects_files_outside_the_repository() {
    let repo = repo_with_doc();
    let opened = Repo::open(repo.path(), cel_app::Services::system().unwrap()).unwrap();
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
    if std::env::var_os("CEL_BLESS").is_some() {
        std::fs::write(&path, got).unwrap();
    }
    let want = std::fs::read_to_string(&path).expect("golden; regenerate with CEL_BLESS=1");
    assert_eq!(*got, want);
}

#[test]
fn test_invariants_import_twice_is_idempotent() {
    let repo = repo_with_doc();
    let ops = text(&[invariant("i1", "No AI attribution", good_props()), constrains("c1", "i1", "ci")]);
    let (first, _) = run(&repo, vec![ops.clone()], false);
    assert_eq!(first.units[0].status, UnitStatus::Written, "{:?}", first.units[0].errors);
    repo.commit("imported");
    let before = std::fs::read_to_string(repo.path().join(".cel/nodes/inv-no-ai-attribution.json")).unwrap();

    let (second, runner) = run(&repo, vec![ops], false);
    let unit = &second.units[0];
    assert_eq!(unit.status, UnitStatus::Written, "{:?}", unit.errors);
    assert!(unit.files.is_empty(), "nothing is rewritten: {:?}", unit.files);
    let summary = unit.summary.as_ref().unwrap();
    assert_eq!((summary.nodes.added, summary.edges.added), (0, 0));
    assert!(runner.prompts()[0].contains("Invariants already recorded"));
    assert!(runner.prompts()[0].contains("source: CLAUDE.md#Commits"));
    assert_eq!(std::fs::read_to_string(repo.path().join(".cel/nodes/inv-no-ai-attribution.json")).unwrap(), before);
    assert_eq!(repo.cel(&["check"]).code, 0);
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

#[test]
fn test_invariants_help_names_only_import() {
    let repo = Fixture::new();
    for args in [&["invariants", "--help"][..], &["--help"][..]] {
        let help = repo.cel(args);
        assert_eq!(help.code, 0, "{args:?}: {}", help.stderr);
        let line = help.stdout.lines().find(|line| line.contains("nvariants")).expect("invariants is described");
        assert!(line.contains("Import the invariants a document states"), "{args:?}: {line}");
        assert!(!help.stdout.to_lowercase().contains("export invariants"), "{args:?}: {}", help.stdout);
    }
}

#[test]
fn test_invariants_import_of_a_large_document_finishes_promptly() {
    const SECTIONS: usize = 3000;
    const MAX_SECONDS: u64 = 20;
    let repo = Fixture::new();
    let doc: String =
        (0..SECTIONS).map(|i| format!("## Rule {i}\n\n{}\n\n", "Never do this thing. ".repeat(10))).collect();
    repo.write("CLAUDE.md", &doc).write("src/a.ts", "export const a = 1;\n");
    repo.commit("code");
    repo.init_cel();
    repo.node("ci", "service", None, &[]);
    repo.commit("cel");
    let mut ops = Vec::new();
    for i in 0..SECTIONS {
        let props = json!({"severity": "must", "source": format!("CLAUDE.md#Rule {i}"), "check": "manual"});
        ops.push(invariant(&format!("i{i}"), &format!("Rule number {i}"), props));
        ops.push(constrains(&format!("c{i}"), &format!("i{i}"), "ci"));
    }
    let started = std::time::Instant::now();
    let (report, _) = run(&repo, vec![text(&ops)], false);
    let unit = &report.units[0];
    assert_eq!(unit.status, UnitStatus::Written, "{:?}", &unit.errors[..unit.errors.len().min(3)]);
    assert!(started.elapsed().as_secs() < MAX_SECONDS, "import took {:?}", started.elapsed());
}

fn exported(repo: &Fixture) -> Value {
    let out = repo.cel(&["invariants", "export"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    serde_json::from_str(&out.stdout).unwrap()
}

#[test]
fn test_invariants_export_edit_import_replace_round_trip() {
    let repo = repo_with_doc();
    let ops = text(&[
        invariant("i1", "No AI attribution", good_props()),
        invariant("i2", "Green CI", good_props()),
        constrains("c1", "i1", "ci"),
        constrains("c2", "i2", "ci"),
    ]);
    run(&repo, vec![ops], false);
    let mut set = exported(&repo);
    assert_eq!(set["invariants"].as_array().unwrap().len(), 2);
    assert_eq!(set["constrains"].as_array().unwrap().len(), 2);

    set["invariants"].as_array_mut().unwrap().retain(|n| n["id"] != "inv-green-ci");
    set["constrains"].as_array_mut().unwrap().retain(|e| e["from"] != "inv-green-ci");
    set["invariants"][0]["contract"] = json!("Edited in the file.");
    repo.write("invariants.json", &set.to_string());
    let file = repo.path().join("invariants.json");
    let file = file.to_str().unwrap();

    let refused = repo.cel(&["invariants", "import", file]);
    assert_eq!(refused.code, 1, "without --replace a differing invariant is refused: {}", refused.stdout);
    let applied = repo.cel(&["invariants", "import", "--replace", file]);
    assert_eq!(applied.code, 0, "{}{}", applied.stdout, applied.stderr);
    assert!(!repo.path().join(".cel/nodes/inv-green-ci.json").exists());
    assert_eq!(exported(&repo), set);
    assert_eq!(repo.cel(&["check"]).code, 0);
    let again = repo.cel(&["invariants", "import", "--replace", file]);
    assert_eq!(again.code, 0);
    assert_eq!(exported(&repo), set);
}

#[test]
fn test_invariants_import_replace_refuses_a_set_that_does_not_fit() {
    let repo = repo_with_doc();
    let set = json!({"invariants": [], "constrains": [{"id": "c9", "from": "ghost", "to": "ci", "kind": "constrains", "label": ""}]});
    repo.write("bad.json", &set.to_string());
    let file = repo.path().join("bad.json");
    let out = repo.cel(&["invariants", "import", "--replace", file.to_str().unwrap()]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let doc = repo.cel(&["invariants", "import", "--replace", "CLAUDE.md"]);
    assert_eq!(doc.code, 2, "--replace needs a json file: {}", doc.stderr);
}

#[test]
fn test_invariants_import_says_which_codebase_the_file_is_in() {
    let repo = Fixture::new();
    repo.write("CLAUDE.md", DOC);
    repo.commit("code");
    repo.share_model_with_api();
    let opened = repo.opened();
    let empty = cel_core::Model::new();
    let ci = json!({"op": "add_node", "node": {
        "id": "ci", "kind": "service", "name": "ci", "parent_id": null, "tags": [], "contract": "", "code_refs": []}});
    let with_ci = cel_core::apply_raw_ops(&empty, &[ci]).unwrap();
    opened.write_cel(&opened.working_model().unwrap().unwrap(), &empty, &with_ci).unwrap();
    let ops = text(&[invariant("i1", "No AI attribution", good_props()), constrains("c1", "i1", "ci")]);
    for attempt in ["first", "again"] {
        let (report, _) = run(&repo, vec![ops.clone()], false);
        assert_eq!(report.units[0].status, UnitStatus::Written, "{attempt}: {:?}", report.units[0].errors);
    }
    assert_eq!(repo.stored_node("inv-no-ai-attribution").props["source_codebase"], "web");

    repo.git(&["remote", "set-url", "origin", "https://h/api"]);
    let (report, _) = run(&repo, vec![ops], false);
    assert!(report.units[0].errors[0].contains("already imported"), "{:?}", report.units[0].errors);
}
