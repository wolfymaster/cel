mod common;

use cel_cli::agent::ReplayRunner;
use cel_cli::curate::{CurateOptions, CurateReport, Selection, UnitStatus, curate};
use cel_cli::curation::CurateConfig;
use cel_cli::{Repo, Reporter};
use common::Fixture;
use serde_json::{Value, json};

fn web_repo() -> Fixture {
    let repo = Fixture::new();
    repo.write("web/package.json", "{\"name\": \"web\"}\n")
        .write("web/src/index.ts", "export function run(): number { return 1; }\n")
        .write("web/src/util.ts", "export function helper(): number { return 2; }\n");
    repo.commit("code");
    repo.init_cel();
    repo.commit("cel");
    repo
}

fn add_node(id: &str, name: &str, kind: &str, parent: Option<&str>, refs: Value) -> Value {
    json!({"op": "add_node", "node": {
        "id": id, "kind": kind, "name": name, "parent_id": parent, "tags": [], "contract": "", "code_refs": refs}})
}

fn add_edge(id: &str, from: &str, to: &str) -> Value {
    json!({"op": "add_edge", "edge": {"id": id, "from": from, "to": to, "kind": "calls", "label": ""}})
}

fn answer(ops: &[Value]) -> String {
    serde_json::to_string(ops).unwrap()
}

fn valid_answer() -> String {
    answer(&[
        add_node("t1", "Web App", "service", None, json!([{"path": "web/src/index.ts", "symbol": "run"}])),
        add_node("t2", "Helpers", "module", None, json!([{"path": "web/src/util.ts", "symbol": "helper"}])),
        add_edge("e1", "t1", "t2"),
    ])
}

fn options(update: bool, dry_run: bool, max_attempts: u32) -> CurateOptions {
    CurateOptions { selection: Selection::One("web".into()), update, dry_run, config: CurateConfig { max_attempts } }
}

fn run(repo: &Fixture, answers: Vec<String>, options: &CurateOptions) -> (CurateReport, ReplayRunner) {
    let runner = ReplayRunner::new(answers);
    let opened = repo.opened();
    let report = curate(&opened, options, &runner, &Reporter::silent()).unwrap();
    (report, runner)
}

fn node_files(repo: &Fixture) -> Vec<String> {
    let dir = repo.path().join(".cel/nodes");
    let mut names: Vec<String> = match std::fs::read_dir(dir) {
        Ok(entries) => entries.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

#[test]
fn test_curate_retries_with_the_exact_errors_and_writes_only_the_valid_result() {
    let repo = web_repo();
    let unknown_kind = answer(&[
        add_node("t1", "Web App", "gizmo", None, json!([])),
        add_node("t2", "Helpers", "module", None, json!([])),
        add_edge("e1", "t1", "t2"),
    ]);
    let dangling = answer(&[add_node("t1", "Web App", "service", None, json!([])), add_edge("e1", "t1", "ghost")]);
    let (report, runner) = run(&repo, vec![unknown_kind, dangling, valid_answer()], &options(false, false, 3));

    let unit = &report.units[0];
    assert_eq!(unit.status, UnitStatus::Written, "{:?}", unit.errors);
    assert_eq!(unit.attempts, 3);
    let prompts = runner.prompts();
    assert_eq!(prompts.len(), 3);
    assert!(!prompts[0].contains("Errors from your previous attempt"));
    assert!(prompts[1].contains("Errors from your previous attempt"));
    assert!(prompts[1].contains("rule unknown-node-kind on node:web-web-app"), "{}", prompts[1]);
    assert!(prompts[2].contains("op 1:") && prompts[2].contains("ghost"), "{}", prompts[2]);
    assert!(!prompts[2].contains("unknown-node-kind"), "only the latest errors are fed back");

    assert_eq!(node_files(&repo), ["web-helpers.json", "web-web-app.json"]);
    let edges: Vec<_> = std::fs::read_dir(repo.path().join(".cel/edges")).unwrap().collect();
    assert_eq!(edges.len(), 1);
    assert_eq!(repo.cel(&["check"]).code, 0, "{}", repo.cel(&["check"]).stdout);
}

#[test]
fn test_curate_that_never_succeeds_writes_nothing() {
    let repo = web_repo();
    let bad = answer(&[add_node("t1", "Web App", "gizmo", None, json!([]))]);
    let (report, runner) = run(&repo, vec![bad.clone(), bad.clone(), bad], &options(false, false, 3));
    let unit = &report.units[0];
    assert_eq!((unit.status, unit.attempts), (UnitStatus::Failed, 3));
    assert!(unit.errors.iter().any(|e| e.contains("unknown-node-kind")), "{:?}", unit.errors);
    assert_eq!(runner.prompts().len(), 3);
    assert!(node_files(&repo).is_empty());
    assert!(report.failed());
}

#[test]
fn test_curate_validation_table() {
    let outside = |repo: &Fixture| {
        repo.node("ext-a", "service", None, &[]).node("ext-b", "service", None, &[]);
        repo.commit("outside nodes");
    };
    type Setup = fn(&Fixture);
    let nothing: Setup = |_| {};
    let cases: Vec<(&str, Setup, bool, String, &str)> = vec![
        ("prose", nothing, false, "Sure! Here you go: []".into(), "no prose"),
        (
            "code fence",
            nothing,
            false,
            format!("```json\n{}\n```", answer(&[add_node("t1", "A", "service", None, json!([]))])),
            "no code fence",
        ),
        (
            "unknown kind",
            nothing,
            false,
            answer(&[add_node("t1", "Alpha", "gizmo", None, json!([]))]),
            "unknown-node-kind",
        ),
        (
            "container too small",
            nothing,
            false,
            answer(&[
                add_node("t1", "Parent", "service", None, json!([])),
                add_node("t2", "Only child", "module", Some("t1"), json!([])),
            ]),
            "container-too-small",
        ),
        (
            "same name under one parent",
            nothing,
            false,
            answer(&[
                add_node("t1", "Authz", "service", None, json!([])),
                add_node("t2", "Auth z", "service", None, json!([])),
            ]),
            "have the same name",
        ),
        (
            "slug collision",
            nothing,
            false,
            answer(&[
                add_node("t1", "Core", "service", None, json!([])),
                add_node("t2", "core", "service", None, json!([])),
            ]),
            "already taken",
        ),
        (
            "duplicate edge",
            nothing,
            false,
            answer(&[
                add_node("t1", "One", "service", None, json!([])),
                add_node("t2", "Two", "service", None, json!([])),
                add_edge("e1", "t1", "t2"),
                add_edge("e2", "t1", "t2"),
            ]),
            "already taken",
        ),
        (
            "missing code ref file",
            nothing,
            false,
            answer(&[add_node("t1", "One", "service", None, json!([{"path": "web/src/gone.ts", "symbol": ""}]))]),
            "no such file or directory at HEAD",
        ),
        (
            "code ref symbol not exported",
            nothing,
            false,
            answer(&[add_node("t1", "One", "service", None, json!([{"path": "web/src/index.ts", "symbol": "nope"}]))]),
            "not found in the file at HEAD",
        ),
        (
            "edge touching nothing of the unit",
            outside,
            false,
            answer(&[add_node("t1", "One", "service", None, json!([])), add_edge("e1", "ext-a", "ext-b")]),
            "touches no node of this unit",
        ),
        (
            "over budget",
            nothing,
            false,
            answer(
                &(1..=6)
                    .map(|i| add_node(&format!("t{i}"), &format!("Part {i}"), "module", None, json!([])))
                    .collect::<Vec<_>>(),
            ),
            "over its budget of 5",
        ),
        (
            "changing an existing node when only adding",
            outside,
            false,
            answer(&[json!({"op": "update_node", "id": "ext-a", "patch": {"contract": "x"}})]),
            "may only add elements",
        ),
        (
            "changing a node outside the unit in update mode",
            outside,
            true,
            answer(&[json!({"op": "update_node", "id": "ext-a", "patch": {"contract": "x"}})]),
            "not part of this unit",
        ),
        (
            "edge to a missing node",
            nothing,
            false,
            answer(&[add_node("t1", "One", "service", None, json!([])), add_edge("e1", "t1", "ghost")]),
            "ghost",
        ),
    ];
    for (name, setup, update, reply, needle) in cases {
        let repo = web_repo();
        setup(&repo);
        let (report, _) = run(&repo, vec![reply], &options(update, false, 1));
        let unit = &report.units[0];
        assert_eq!(unit.status, UnitStatus::Failed, "{name}: {unit:?}");
        assert!(unit.errors.iter().any(|e| e.contains(needle)), "{name}: {:?}", unit.errors);
        assert!(!node_files(&repo).iter().any(|f| f.starts_with("web-")), "{name}: nothing written");
    }
}

#[test]
fn test_curate_refuses_a_unit_already_in_the_model_without_update() {
    let repo = web_repo();
    let (first, _) = run(&repo, vec![valid_answer()], &options(false, false, 1));
    assert_eq!(first.units[0].status, UnitStatus::Written);
    let (second, runner) = run(&repo, vec![valid_answer()], &options(false, false, 1));
    assert_eq!(second.units[0].status, UnitStatus::Failed);
    assert!(second.units[0].errors[0].contains("--update"));
    assert!(runner.prompts().is_empty(), "the agent is not asked");
}

#[test]
fn test_curate_update_keeps_ids_and_rewrites_only_changed_files() {
    let repo = web_repo();
    run(&repo, vec![valid_answer()], &options(false, false, 1));
    repo.commit("curated");
    let untouched = std::fs::read_to_string(repo.path().join(".cel/nodes/web-helpers.json")).unwrap();
    let update = answer(&[
        json!({"op": "update_node", "id": "web-web-app", "patch": {"contract": "serves the pages"}}),
        add_node("t9", "Router", "module", None, json!([])),
        add_edge("e9", "web-web-app", "t9"),
    ]);
    let (report, runner) = run(&repo, vec![update], &options(true, false, 1));
    let unit = &report.units[0];
    assert_eq!(unit.status, UnitStatus::Written, "{:?}", unit.errors);
    assert!(runner.prompts()[0].contains("web-web-app"), "the existing elements are in the prompt");
    assert_eq!(node_files(&repo), ["web-helpers.json", "web-router.json", "web-web-app.json"]);
    assert_eq!(std::fs::read_to_string(repo.path().join(".cel/nodes/web-helpers.json")).unwrap(), untouched);
    let changed = std::fs::read_to_string(repo.path().join(".cel/nodes/web-web-app.json")).unwrap();
    assert!(changed.contains("serves the pages"));
    let summary = unit.summary.as_ref().unwrap();
    assert_eq!((summary.nodes.added, summary.nodes.modified, summary.edges.added), (1, 1, 1));
}

/// A rule that no `calls` edge may leave the Web App node.
const NO_CALLS_FROM_WEB_APP: &str = r#"{
  "engine": "predicate",
  "format": 1,
  "message": "the web app calls nothing",
  "name": "web-app-calls-nothing",
  "severity": "must",
  "spec": {"kind": "edge-filter", "when": [{"edge_kind": "calls", "src_under": "web-web-app"}]}
}
"#;

#[test]
fn test_curate_update_runs_the_architecture_rules() {
    let repo = web_repo();
    let first =
        answer(&[add_node("t1", "Web App", "service", None, json!([{"path": "web/src/index.ts", "symbol": "run"}]))]);
    let (written, _) = run(&repo, vec![first], &options(false, false, 1));
    assert_eq!(written.units[0].status, UnitStatus::Written, "{:?}", written.units[0].errors);
    repo.write(".cel/rules/web-app-calls-nothing.json", NO_CALLS_FROM_WEB_APP);
    repo.commit("curated, with a rule");
    let breaking = answer(&[add_node("t9", "Router", "module", None, json!([])), add_edge("e9", "web-web-app", "t9")]);
    let (report, _) = run(&repo, vec![breaking], &options(true, false, 1));
    let unit = &report.units[0];
    assert_eq!(unit.status, UnitStatus::Failed);
    assert!(unit.errors.iter().any(|e| e.contains("must[web-app-calls-nothing]")), "{:?}", unit.errors);
    assert_eq!(node_files(&repo), ["web-web-app.json"], "nothing is written");
}

#[test]
fn test_curate_dry_run_writes_nothing_and_reports_ops_and_gaps() {
    let repo = web_repo();
    let one_node =
        answer(&[add_node("t1", "Web App", "service", None, json!([{"path": "web/src/util.ts", "symbol": ""}]))]);
    let (report, _) = run(&repo, vec![one_node], &options(false, true, 1));
    let unit = &report.units[0];
    assert_eq!(unit.status, UnitStatus::DryRun, "{:?}", unit.errors);
    assert!(node_files(&repo).is_empty());
    assert!(unit.files.is_empty());
    let ops = unit.ops.as_ref().unwrap();
    assert_eq!(ops.len(), 1);
    let summary = unit.summary.as_ref().unwrap();
    assert!(summary.uncovered.iter().any(|u| u.contains("web/src/index.ts")), "{:?}", summary.uncovered);
    assert_eq!(summary.uncovered.len(), 1, "a manifest is covered once a node refers into its directory");
    assert!(report.render_text().unwrap().contains("[dry run]"));
}

#[test]
fn test_curate_unknown_unit_lists_the_known_ones() {
    let repo = web_repo();
    let opened = Repo::open(repo.path(), cel_app::Services::system().unwrap()).unwrap();
    let mut wanted = options(false, false, 1);
    wanted.selection = Selection::One("nope".into());
    let err = curate(&opened, &wanted, &ReplayRunner::new(vec![]), &Reporter::silent()).unwrap_err();
    assert!(err.to_string().contains("component:web"), "{err}");
}

fn golden_check(name: &str, got: &str) {
    let path = common::golden(name);
    if std::env::var_os("CEL_BLESS").is_some() {
        std::fs::write(&path, got).unwrap();
    }
    let want = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{name}: {e}; regenerate with CEL_BLESS=1"));
    assert_eq!(got, want, "{name} differs; regenerate with CEL_BLESS=1 cargo test -p cel-cli --test curate");
}

#[test]
fn test_curate_prompts_match_the_golden_files() {
    let repo = web_repo();
    let (_, runner) = run(&repo, vec!["not json".into(), valid_answer()], &options(false, false, 2));
    let prompts = runner.prompts();
    golden_check("curate_create.md", &prompts[0]);
    golden_check("curate_retry.md", &prompts[1]);
    repo.commit("curated");
    let (_, runner) = run(&repo, vec![valid_answer()], &options(true, true, 1));
    golden_check("curate_update.md", &runner.prompts()[0]);
}

/// An agent that edits `.cel/` while it runs, then answers.
struct MeddlingRunner {
    repo: std::path::PathBuf,
    answer: String,
}

impl cel_cli::agent::AgentRunner for MeddlingRunner {
    fn run(&self, _prompt: &str) -> Result<String, cel_cli::Error> {
        std::fs::write(self.repo.join(".cel/guide.md"), "meddled\n").unwrap();
        Ok(self.answer.clone())
    }
}

#[test]
fn test_curate_rejects_a_run_that_changed_the_cel_directory() {
    let repo = web_repo();
    let runner = MeddlingRunner { repo: repo.path().to_path_buf(), answer: valid_answer() };
    let opened = Repo::open(repo.path(), cel_app::Services::system().unwrap()).unwrap();
    let report = curate(&opened, &options(false, false, 3), &runner, &Reporter::silent()).unwrap();
    let unit = &report.units[0];
    assert_eq!((unit.status, unit.attempts), (UnitStatus::Failed, 1), "no retry after a meddling run");
    assert!(unit.errors[0].contains("changed .cel/"), "{:?}", unit.errors);
    assert!(node_files(&repo).is_empty());
}

/// Answers with a script; before its second answer it makes the node directory unwritable.
struct LockingRunner {
    repo: std::path::PathBuf,
    calls: std::cell::Cell<usize>,
}

impl cel_cli::agent::AgentRunner for LockingRunner {
    fn run(&self, _prompt: &str) -> Result<String, cel_cli::Error> {
        use std::os::unix::fs::PermissionsExt;
        let call = self.calls.get();
        self.calls.set(call + 1);
        if call == 1 {
            let nodes = self.repo.join(".cel/nodes");
            std::fs::set_permissions(&nodes, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        Ok(answer(&[add_node("t1", &format!("Part {call}"), "module", None, json!([]))]))
    }
}

#[test]
fn test_curate_write_failure_fails_that_unit_and_keeps_earlier_reports() {
    use std::os::unix::fs::PermissionsExt;
    let repo = Fixture::new();
    repo.write("a/package.json", "{}\n").write("a/x.ts", "export const a = 1;\n");
    repo.write("b/package.json", "{}\n").write("b/y.ts", "export const b = 1;\n");
    repo.commit("code");
    repo.init_cel();
    repo.commit("cel");
    let runner = LockingRunner { repo: repo.path().to_path_buf(), calls: std::cell::Cell::new(0) };
    let opened = Repo::open(repo.path(), cel_app::Services::system().unwrap()).unwrap();
    let mut all = options(false, false, 1);
    all.selection = Selection::All;
    let report = curate(&opened, &all, &runner, &Reporter::silent()).unwrap();
    std::fs::set_permissions(repo.path().join(".cel/nodes"), std::fs::Permissions::from_mode(0o755)).unwrap();

    let statuses: Vec<_> = report.units.iter().map(|u| (u.unit.as_str(), u.status)).collect();
    assert_eq!(statuses, [("component:a", UnitStatus::Written), ("component:b", UnitStatus::Failed)]);
    assert!(report.units[1].errors[0].contains("could not write"), "{:?}", report.units[1].errors);
    assert_eq!(node_files(&repo), ["a-part-0.json"], "the failed unit left nothing, not even temporary files");
}

#[test]
fn test_curate_tags_levels_and_warns_about_missing_areas() {
    let repo = web_repo();
    let manifest_path = repo.path().join(".cel/cel.json");
    let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    manifest["vocabulary"]["areas"] = json!([{"name": "frontend", "color": "#112233", "description": ""}]);
    std::fs::write(&manifest_path, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
    repo.commit("areas");
    let reply = answer(&[
        add_node("t1", "Web App", "service", None, json!([])),
        add_node("t2", "Pages", "module", Some("t1"), json!([])),
        add_node("t3", "Router", "module", Some("t1"), json!([])),
        add_node("t4", "Layout", "module", Some("t1"), json!([])),
    ]);
    let (report, runner) = run(&repo, vec![reply], &options(false, false, 1));
    let unit = &report.units[0];
    assert_eq!(unit.status, UnitStatus::Written, "{:?}", unit.errors);
    let top = std::fs::read_to_string(repo.path().join(".cel/nodes/web-web-app.json")).unwrap();
    let child = std::fs::read_to_string(repo.path().join(".cel/nodes/web-pages.json")).unwrap();
    assert!(top.contains("level:1") && child.contains("level:2"), "{top}{child}");
    let warnings = &unit.summary.as_ref().unwrap().warnings;
    assert!(warnings.iter().any(|w| w.contains("web-web-app has no area: tag")), "{warnings:?}");
    assert!(runner.prompts()[0].contains("Give every node exactly one tag `area:<name>`"));
}

#[test]
fn test_curate_names_the_codebase_it_read_and_leaves_the_others_alone() {
    let repo = Fixture::new();
    repo.write("web/src/index.ts", "export function run(): number { return 1; }\n")
        .write("web/src/util.ts", "export function helper(): number { return 2; }\n");
    repo.commit("code");
    repo.share_model_with_api();
    let (report, _) = run(&repo, vec![valid_answer()], &options(false, false, 1));
    assert_eq!(report.units[0].status, UnitStatus::Written, "{:?}", report.units[0].errors);
    assert_eq!(repo.stored_node("web-helpers").code_refs[0].codebase.as_deref(), Some("web"));

    // The same model seen from the other repository, which has a unit of the same name.
    repo.git(&["remote", "set-url", "origin", "https://h/api"]);
    let (report, runner) = run(&repo, vec![valid_answer()], &options(true, false, 1));
    assert!(report.units[0].errors[0].contains("codebase web"), "{:?}", report.units[0].errors);
    assert!(runner.prompts().is_empty(), "the agent is not asked");
}

#[test]
fn test_curate_needs_a_repository_that_is_one_codebase() {
    let repo = web_repo();
    repo.list_two_folders(&[]);
    let opened = Repo::open(repo.path(), cel_app::Services::system().unwrap()).unwrap();
    let refused = curate(&opened, &options(false, true, 1), &ReplayRunner::new(vec![]), &Reporter::silent());
    assert!(matches!(refused, Err(cel_cli::Error::NotOneCodebase)));
}
