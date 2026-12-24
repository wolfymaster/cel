mod common;

use common::{Fixture, Run};
use serde_json::json;

const LOGIN: &str = "export function login(user: string): string {\n  const normalized = user.trim().toLowerCase();\n  return `session:${normalized}:${normalized.length * 31}`;\n}\n";
const OTHER: &str = "export function other(n: number): number {\n  const doubled = n * 2;\n  return doubled + 7;\n}\n";

fn modeled_repo() -> Fixture {
    let repo = Fixture::new();
    repo.write("src/auth.ts", LOGIN).write("src/other.ts", OTHER).write("docs/a.md", "# A\n");
    repo.commit("code");
    repo.init_cel();
    repo.node("auth", "module", None, &[("src/auth.ts", "login"), ("docs/a.md", "A")]);
    repo.node("other", "module", None, &[("src/other.ts", "other")]);
    repo.commit("model");
    repo
}

/// Every entry of a report as `(node, status, applied)`, in report order.
fn entries(run: &Run) -> Vec<(String, String, bool)> {
    run.json()["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["node"].as_str().unwrap().to_string(),
                e["status"].as_str().unwrap().to_string(),
                e["applied"].as_bool().unwrap(),
            )
        })
        .collect()
}

fn row(node: &str, status: &str, applied: bool) -> (String, String, bool) {
    (node.to_string(), status.to_string(), applied)
}

fn sync_state(repo: &Fixture) -> String {
    std::fs::read_to_string(repo.path().join(".git/cel/sync.json")).unwrap()
}

#[test]
fn test_sync_first_run_records_head_and_reports_only() {
    let repo = modeled_repo();
    let head = repo.git(&["rev-parse", "HEAD"]).trim().to_string();
    let run = repo.cel(&["sync", "--apply", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let got = run.json();
    assert_eq!(got["first_run"], true);
    assert_eq!(got["checked"], 2);
    assert_eq!(got["entries"], json!([]));
    assert_eq!(got["unchecked"].as_array().unwrap().len(), 1, "the markdown ref is not covered");
    assert!(sync_state(&repo).contains(&head));
}

#[test]
fn test_sync_reports_a_move_and_apply_rewrites_only_that_ref() {
    let repo = modeled_repo();
    assert_eq!(repo.cel(&["sync"]).code, 0);
    repo.git(&["mv", "src/auth.ts", "src/identity.ts"]);
    repo.commit("rename");

    let report = repo.cel(&["sync", "--json"]);
    assert_eq!(report.code, 0, "{}", report.stderr);
    assert_eq!(entries(&report), [row("node:auth", "moved", false)]);
    assert_eq!(report.json()["entries"][0]["targets"], json!([{"path": "src/identity.ts", "symbol": "login"}]));
    let before = std::fs::read_to_string(repo.path().join(".cel/nodes/auth.json")).unwrap();
    assert!(before.contains("src/auth.ts"), "report-only changes nothing");
    assert_eq!(repo.cel(&["sync", "--json"]).stdout, report.stdout, "same report until applied");

    let applied = repo.cel(&["sync", "--apply", "--json"]);
    assert_eq!(applied.code, 0, "{}", applied.stderr);
    assert_eq!(entries(&applied), [row("node:auth", "moved", true)]);
    assert_eq!(applied.json()["baseline_advanced"], true);
    let after = std::fs::read_to_string(repo.path().join(".cel/nodes/auth.json")).unwrap();
    assert!(after.contains("src/identity.ts") && !after.contains("src/auth.ts"), "{after}");
    assert!(after.contains("docs/a.md"), "other refs stay");

    assert_eq!(entries(&repo.cel(&["sync", "--json"])), []);
}

#[test]
fn test_sync_apply_does_not_advance_past_unresolved_refs() {
    let repo = modeled_repo();
    assert_eq!(repo.cel(&["sync"]).code, 0);
    let baseline = sync_state(&repo);
    repo.git(&["mv", "src/auth.ts", "src/identity.ts"]);
    repo.write("src/other.ts", &OTHER.replace("doubled + 7", "doubled + 8"));
    repo.commit("move one, edit the other");

    let applied = repo.cel(&["sync", "--apply", "--json"]);
    assert_eq!(applied.code, 0, "drift alone is not an exit-1 finding: {}", applied.stderr);
    assert_eq!(entries(&applied), [row("node:auth", "moved", true), row("node:other", "drifted", false)]);
    assert_eq!(applied.json()["baseline_advanced"], false);
    assert_eq!(sync_state(&repo), baseline, "the baseline stays where it was");

    let again = repo.cel(&["sync", "--json"]);
    assert_eq!(entries(&again), [row("node:other", "drifted", false)], "the drift is still reported");
    assert!(repo.cel(&["sync"]).stdout.contains("baseline not advanced"));
}

#[test]
fn test_sync_reports_drift_then_missing_and_missing_exits_one() {
    let repo = modeled_repo();
    assert_eq!(repo.cel(&["sync"]).code, 0);
    repo.write("src/auth.ts", &LOGIN.replace("toLowerCase()", "toUpperCase()"));
    repo.commit("edit body");
    let drifted = repo.cel(&["sync", "--json"]);
    assert_eq!((drifted.code, entries(&drifted)), (0, vec![row("node:auth", "drifted", false)]));

    repo.git(&["rm", "-q", "src/auth.ts"]);
    repo.commit("delete");
    let missing = repo.cel(&["sync", "--apply", "--json"]);
    assert_eq!(missing.code, 1, "{}", missing.stdout);
    assert_eq!(entries(&missing), [row("node:auth", "missing", false)], "missing refs are never rewritten");
}

#[test]
fn test_sync_never_applies_a_probable_move() {
    let repo = Fixture::new();
    repo.write("src/auth.ts", &format!("{LOGIN}export const keep = 1;\n")).write("docs/a.md", "# A\n");
    repo.commit("code");
    repo.init_cel();
    repo.node("auth", "module", None, &[("src/auth.ts", "login")]);
    repo.commit("model");
    assert_eq!(repo.cel(&["sync"]).code, 0);
    repo.write("src/auth.ts", "export const keep = 1;\n").write("src/elsewhere.ts", LOGIN);
    repo.commit("move the function to another file");

    let applied = repo.cel(&["sync", "--apply", "--json"]);
    let got = applied.json();
    assert_eq!(got["entries"].as_array().unwrap().len(), 1, "{}", applied.stdout);
    assert_eq!(got["entries"][0]["status"], "moved");
    assert_eq!(got["entries"][0]["probable"], true);
    assert_eq!(got["entries"][0]["applied"], false);
    assert_eq!(got["baseline_advanced"], false);
    let node = std::fs::read_to_string(repo.path().join(".cel/nodes/auth.json")).unwrap();
    assert!(node.contains("src/auth.ts") && !node.contains("elsewhere"), "{node}");
}

#[test]
fn test_sync_text_output_names_the_move() {
    let repo = modeled_repo();
    assert_eq!(repo.cel(&["sync"]).code, 0);
    repo.git(&["mv", "src/auth.ts", "src/identity.ts"]);
    repo.commit("rename");
    let run = repo.cel(&["sync"]);
    assert!(run.stdout.contains("moved node:auth src/auth.ts#login -> src/identity.ts#login"), "{}", run.stdout);
}

#[test]
fn test_sync_text_has_no_trailing_hash_for_module_refs() {
    let repo = Fixture::new();
    repo.write("src/a.ts", "export const a = 1;\n");
    repo.commit("code");
    repo.init_cel();
    repo.node("a", "module", None, &[("src/a.ts", "")]);
    repo.commit("model");
    assert_eq!(repo.cel(&["sync"]).code, 0);
    repo.git(&["mv", "src/a.ts", "src/b.ts"]);
    repo.commit("rename");
    let run = repo.cel(&["sync"]);
    assert!(run.stdout.contains("moved node:a src/a.ts -> src/b.ts\n"), "{}", run.stdout);
}

#[test]
fn test_sync_rejects_a_damaged_state_file() {
    let head = "a".repeat(40);
    let gone = "b".repeat(40);
    let cases: Vec<(&str, String, &str)> = vec![
        ("not json", "{ nope".into(), "invalid JSON"),
        (
            "unknown field",
            format!("{{\"format_version\": 1, \"synced_commit\": \"{head}\", \"x\": 1}}"),
            "invalid JSON",
        ),
        ("not an object id", "{\"format_version\": 1, \"synced_commit\": \"HEAD\"}".into(), "not a full object id"),
        (
            "option-like",
            "{\"format_version\": 1, \"synced_commit\": \"--upload-pack=x\"}".into(),
            "not a full object id",
        ),
        ("wrong version", format!("{{\"format_version\": 9, \"synced_commit\": \"{head}\"}}"), "format_version 9"),
        (
            "vanished commit",
            format!("{{\"format_version\": 1, \"synced_commit\": \"{gone}\"}}"),
            "no longer in this repository",
        ),
    ];
    for (name, body, needle) in cases {
        let repo = modeled_repo();
        repo.write(".git/cel/sync.json", &body);
        let run = repo.cel(&["sync"]);
        assert_eq!(run.code, 2, "{name}: {}", run.stdout);
        assert!(run.stderr.contains(needle), "{name}: {}", run.stderr);
    }
}

#[test]
fn test_sync_skips_non_utf8_paths_with_a_warning() {
    use std::os::unix::ffi::OsStrExt;
    let repo = modeled_repo();
    std::fs::write(repo.path().join(std::ffi::OsStr::from_bytes(b"src/bad\xff.ts")), "export const x = 1;\n").unwrap();
    repo.commit("a path git stores as bytes");
    let run = repo.cel(&["sync", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stderr.contains("not valid UTF-8"), "{}", run.stderr);
    assert_eq!(run.json()["checked"], 2);
}

#[test]
fn test_sync_checks_go_and_rust_file_refs() {
    let repo = Fixture::new();
    repo.write("go.mod", "module example.com/m\n\ngo 1.22\n")
        .write("db/a.go", "package db\n\nfunc Open() int {\n\treturn 1\n}\n")
        .write("db/b.go", "package db\n\nfunc Close() int {\n\treturn 2\n}\n")
        .write("Cargo.toml", "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")
        .write("src/lib.rs", "pub mod a;\n")
        .write("src/a.rs", "pub fn thing() -> u32 {\n    1\n}\n");
    repo.commit("code");
    repo.init_cel();
    repo.node("n1", "module", None, &[("db/a.go", ""), ("db/b.go", "Close"), ("src/a.rs", ""), ("src/a.rs", "thing")]);
    repo.commit("model");
    let first = repo.cel(&["sync", "--json"]);
    assert_eq!(first.code, 0, "{}", first.stderr);
    assert_eq!(first.json()["checked"], 4, "{}", first.stdout);
    assert_eq!(first.json()["unchecked"], json!([]), "{}", first.stdout);

    repo.write("db/b.go", "package db\n\nfunc Close() int {\n\treturn 3\n}\n");
    repo.commit("edit");
    let second = repo.cel(&["sync", "--json"]);
    let drifted: Vec<(String, String)> = second.json()["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["code_ref"]["path"].as_str().unwrap().to_string(), e["status"].as_str().unwrap().to_string()))
        .collect();
    assert!(drifted.contains(&("db/b.go".to_string(), "drifted".to_string())), "{}", second.stdout);
}

#[test]
fn test_sync_go_file_rename_in_package_keeps_a_file_ref() {
    let repo = Fixture::new();
    repo.write("go.mod", "module example.com/m\n\ngo 1.22\n")
        .write("store/limits.go", "package store\n\nfunc Limit() int {\n\treturn 1\n}\n")
        .write("store/other.go", "package store\n\nfunc Other() int {\n\treturn 2\n}\n");
    repo.commit("code");
    repo.init_cel();
    repo.node("n1", "module", None, &[("store/limits.go", "Limit")]);
    repo.commit("model");
    assert_eq!(repo.cel(&["sync"]).code, 0);

    repo.git(&["mv", "store/limits.go", "store/limit.go"]);
    repo.commit("rename");
    let report = repo.cel(&["sync", "--json"]);
    assert_eq!(report.code, 0, "{}", report.stderr);
    assert_eq!(entries(&report), [row("node:n1", "moved", false)]);
    assert_eq!(report.json()["entries"][0]["targets"], json!([{"path": "store/limit.go", "symbol": "Limit"}]));

    let applied = repo.cel(&["sync", "--apply", "--json"]);
    assert_eq!(entries(&applied), [row("node:n1", "moved", true)]);
    let after = std::fs::read_to_string(repo.path().join(".cel/nodes/n1.json")).unwrap();
    assert!(after.contains("store/limit.go") && !after.contains("store/limits.go"), "{after}");
}

#[test]
fn test_sync_rewrites_a_ref_as_its_codebase_spells_it() {
    let repo = Fixture::new();
    repo.write("server/auth.ts", LOGIN).write("server/other.ts", OTHER);
    repo.write(
        "server/lost.ts",
        "export function lost(s: string): string {\n  return s.split(\"\").reverse().join(\"-\");\n}\n",
    );
    repo.commit("code");
    repo.init_cel();
    repo.node("auth", "module", None, &[("auth.ts", "login")])
        .node("lost", "module", None, &[("lost.ts", "lost")])
        .node("other", "module", None, &[("other.ts", "other")]);
    repo.list_two_folders(&[("auth", "api"), ("lost", "api"), ("other", "api")]);
    repo.commit("model");
    assert_eq!(repo.cel(&["sync"]).code, 0);

    std::fs::create_dir_all(repo.path().join("server/lib")).unwrap();
    std::fs::create_dir_all(repo.path().join("apps/web")).unwrap();
    std::fs::create_dir_all(repo.path().join("tools")).unwrap();
    repo.git(&["mv", "server/auth.ts", "server/lib/auth.ts"]);
    repo.git(&["mv", "server/other.ts", "apps/web/other.ts"]);
    repo.git(&["mv", "server/lost.ts", "tools/lost.ts"]);
    repo.commit("move");
    let run = repo.cel(&["sync", "--apply", "--json"]);
    assert_eq!(
        entries(&run),
        [row("node:auth", "moved", true), row("node:lost", "moved", false), row("node:other", "moved", true)]
    );
    let lost = &run.json()["entries"][1];
    assert_eq!(lost["targets"][0]["path"], "tools/lost.ts");
    assert!(lost["detail"].as_str().unwrap().contains("moved out of every listed codebase"));
    assert_eq!(run.json()["baseline_advanced"], false);

    let code_ref = |node: &str| {
        let text = std::fs::read_to_string(repo.path().join(format!(".cel/nodes/{node}.json"))).unwrap();
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["code_refs"][0].clone()
    };
    assert_eq!(code_ref("auth"), json!({"codebase": "api", "path": "lib/auth.ts", "symbol": "login"}));
    assert_eq!(code_ref("other"), json!({"codebase": "web", "path": "other.ts", "symbol": "other"}));
    assert_eq!(code_ref("lost"), json!({"codebase": "api", "path": "lost.ts", "symbol": "lost"}));
}
