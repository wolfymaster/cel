mod common;

use common::Fixture;
use serde_json::json;

fn repo() -> Fixture {
    let repo = Fixture::new();
    repo.write("web/package.json", "{\"name\": \"web\"}\n")
        .write("web/src/index.ts", "export function run(): number { return 1; }\n");
    repo.commit("code");
    repo.init_canvas();
    repo.commit("canvas");
    repo
}

/// Writes an agent config whose agent prints the contents of `answer_file` and returns its path.
fn agent_config(dir: &std::path::Path, answer: &str) -> std::path::PathBuf {
    let answer_file = dir.join("answer.json");
    std::fs::write(&answer_file, answer).unwrap();
    let config = dir.join("config.toml");
    let script = format!("cat >/dev/null; cat {}", answer_file.display());
    std::fs::write(&config, format!("[agent]\ncommand = [\"sh\", \"-c\", {script:?}]\ntimeout_secs = 30\n")).unwrap();
    config
}

fn valid() -> String {
    serde_json::to_string(&[
        json!({"op": "add_node", "node": {"id": "t1", "kind": "service", "name": "Web App", "parent_id": null,
            "tags": [], "contract": "", "code_refs": [{"path": "web/src/index.ts", "symbol": "run"}]}}),
    ])
    .unwrap()
}

#[test]
fn test_curate_runs_the_configured_agent_end_to_end() {
    let repo = repo();
    let dir = tempfile::tempdir().unwrap();
    let config = agent_config(dir.path(), &valid());
    let config = config.to_str().unwrap();

    let dry = repo.canvas(&["curate", "web", "--dry-run", "--agent-config", config]);
    assert_eq!(dry.code, 0, "{}{}", dry.stdout, dry.stderr);
    assert!(dry.stdout.contains("component:web [dry run] after 1 attempt(s)"), "{}", dry.stdout);
    assert!(!repo.path().join(".canvas/nodes").exists());

    let real = repo.canvas(&["curate", "--all", "--json", "--agent-config", config]);
    assert_eq!(real.code, 0, "{}{}", real.stdout, real.stderr);
    assert_eq!(real.json()["units"][0]["status"], "written");
    assert!(repo.path().join(".canvas/nodes/web-web-app.json").exists());
    assert_eq!(repo.canvas(&["check"]).code, 0);
}

#[test]
fn test_curate_exits_one_and_writes_nothing_when_the_agent_never_answers_validly() {
    let repo = repo();
    let dir = tempfile::tempdir().unwrap();
    let config = agent_config(dir.path(), "I could not do it.");
    let run = repo.canvas(&["curate", "web", "--agent-config", config.to_str().unwrap()]);
    assert_eq!(run.code, 1, "{}{}", run.stdout, run.stderr);
    assert!(run.stdout.contains("[failed] after 3 attempt(s)"), "{}", run.stdout);
    assert!(!repo.path().join(".canvas/nodes").exists());
}

#[test]
fn test_curate_usage_and_environment_errors_exit_two() {
    let repo = repo();
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("none.toml");
    let broken = dir.path().join("broken.toml");
    std::fs::write(&broken, "[agent]\ncommand = []\n").unwrap();
    let cases: [(&str, Vec<&str>); 4] = [
        ("no selection", vec!["curate"]),
        ("unit and --all", vec!["curate", "web", "--all"]),
        ("missing config", vec!["curate", "web", "--agent-config", missing.to_str().unwrap()]),
        ("invalid config", vec!["curate", "web", "--agent-config", broken.to_str().unwrap()]),
    ];
    for (name, args) in cases {
        assert_eq!(repo.canvas(&args).code, 2, "{name}");
    }
}

#[test]
fn test_invariants_import_runs_the_configured_agent() {
    let repo = repo();
    repo.write("AGENTS.md", "# Rules\n\n## Style\n\nUse braces.\n");
    repo.node("web-core", "service", None, &[]);
    repo.commit("doc and node");
    let answer = serde_json::to_string(&[
        json!({"op": "add_node", "node": {"id": "i1", "kind": "invariant", "name": "Braces everywhere", "parent_id": null,
            "tags": [], "contract": "", "code_refs": [],
            "props": {"severity": "must", "source": "AGENTS.md#Style", "check": "lint"}}}),
        json!({"op": "add_edge", "edge": {"id": "c1", "from": "i1", "to": "web-core", "kind": "constrains", "label": ""}}),
    ])
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let config = agent_config(dir.path(), &answer);
    let run = repo.canvas(&["invariants", "import", "AGENTS.md", "--agent-config", config.to_str().unwrap()]);
    assert_eq!(run.code, 0, "{}{}", run.stdout, run.stderr);
    assert!(repo.path().join(".canvas/nodes/inv-braces-everywhere.json").exists());
}
