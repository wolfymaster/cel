mod common;

use common::Fixture;
use serde_json::{Value, json};

const BILLING: &str =
    "export function charge(cents: number): number {\n  return cents * 2;\n}\nexport const FEE = 3;\n";

/// `main` holds the model and the code; `feat` edits, adds, renames and deletes files without
/// touching the model, so every owner comes from the unchanged node refs. `src/misc.ts` and
/// `src/new.ts` are named by no node but sit in `src` beside files that are; `ops/tool.ts` has no
/// node anywhere near it.
fn repo_with_a_feature_branch() -> Fixture {
    let repo = Fixture::new();
    repo.write("src/auth.ts", "export function login(): void {}\n")
        .write("src/billing.ts", BILLING)
        .write("src/legacy.ts", "export const OLD = 1;\n")
        .write("src/misc.ts", "export const M = 1;\n")
        .write("docs/guide.md", "# Guide\n")
        .write("ops/tool.ts", "export const T = 1;\n")
        .write("notes.txt", "scratch\n");
    repo.commit("code");
    repo.init_cel();
    repo.node("auth", "module", None, &[("src/auth.ts", "login")])
        .node("billing", "module", None, &[("src/billing.ts", "")])
        .node("legacy", "module", None, &[("src/legacy.ts", "")])
        .node("docs", "module", None, &[("docs", "")]);
    repo.commit("model");
    repo.git(&["switch", "-q", "-c", "feat"]);
    repo.write("src/auth.ts", "export function login(): void { /* changed */ }\n")
        .write("src/new.ts", "export const N = 1;\n")
        .write("src/misc.ts", "export const M = 2;\n")
        .write("docs/guide.md", "# Guide\n\nMore.\n")
        .write("ops/tool.ts", "export const T = 2;\n")
        .write("notes.txt", "scratch 2\n");
    std::fs::remove_file(repo.path().join("src/legacy.ts")).unwrap();
    repo.git(&["mv", "src/billing.ts", "src/payments.ts"]);
    repo.commit("feature code");
    repo
}

fn files(node: &Value) -> Vec<String> {
    node["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            let near = if f["home"] == true { " (nearby)" } else { "" };
            let (status, path) = (f["status"].as_str().unwrap(), f["path"].as_str().unwrap());
            match f["from"].as_str() {
                Some(from) => format!("{status} {from} -> {path}{near}"),
                None => format!("{status} {path}{near}"),
            }
        })
        .collect()
}

#[test]
fn test_impact_maps_changed_files_to_nodes_and_lists_the_unmapped() {
    let repo = repo_with_a_feature_branch();
    let run = repo.cel(&["impact", "main", "feat", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let got = run.json();
    assert_eq!((got["base"].as_str(), got["head"].as_str()), (Some("main"), Some("feat")));
    let nodes: Vec<(String, Vec<String>)> =
        got["nodes"].as_array().unwrap().iter().map(|n| (n["node"].as_str().unwrap().to_string(), files(n))).collect();
    let want: Vec<(String, Vec<String>)> = [
        ("node:auth", vec!["modified src/auth.ts", "modified src/misc.ts (nearby)", "added src/new.ts (nearby)"]),
        (
            "node:billing",
            vec![
                "modified src/misc.ts (nearby)",
                "added src/new.ts (nearby)",
                "renamed src/billing.ts -> src/payments.ts",
            ],
        ),
        ("node:docs", vec!["modified docs/guide.md"]),
        ("node:legacy", vec!["deleted src/legacy.ts", "modified src/misc.ts (nearby)", "added src/new.ts (nearby)"]),
    ]
    .into_iter()
    .map(|(node, files)| (node.to_string(), files.into_iter().map(String::from).collect()))
    .collect();
    assert_eq!(nodes, want, "{}", run.stdout);
    let unmapped: Vec<&str> = got["unmapped"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert_eq!(unmapped, ["ops/tool.ts"], "notes.txt is outside the extract scope: {}", run.stdout);
}

#[test]
fn test_impact_one_revision_compares_with_the_default_branch() {
    let repo = repo_with_a_feature_branch();
    let one = repo.cel(&["impact", "feat", "--json"]);
    let two = repo.cel(&["impact", "main", "feat", "--json"]);
    assert_eq!(one.code, 0, "{}", one.stderr);
    assert_eq!(one.json(), two.json());
}

#[test]
fn test_impact_no_code_change_is_empty() {
    let repo = repo_with_a_feature_branch();
    let run = repo.cel(&["impact", "feat", "feat", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let got = run.json();
    assert_eq!(got["nodes"], json!([]));
    assert_eq!(got["unmapped"], json!([]));
}

#[test]
fn test_impact_text_names_nodes_files_and_unmapped_files() {
    let repo = repo_with_a_feature_branch();
    let run = repo.cel(&["impact", "main", "feat"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    for line in [
        "main..feat: 4 nodes touched, 1 unmapped files",
        "node:auth",
        "  M src/auth.ts",
        "  M src/misc.ts (nearby)",
        "  R src/billing.ts -> src/payments.ts",
        "  D src/legacy.ts",
        "unmapped (no node covers these):",
        "  M ops/tool.ts",
    ] {
        assert!(run.stdout.contains(line), "missing {line:?} in:\n{}", run.stdout);
    }
}

#[test]
fn test_impact_unknown_revision_fails_to_run() {
    let repo = repo_with_a_feature_branch();
    let run = repo.cel(&["impact", "main", "no-such-branch"]);
    assert_eq!(run.code, 2, "{}{}", run.stdout, run.stderr);
}

type SymbolsByPath = std::collections::BTreeMap<String, Vec<String>>;

/// Each changed file's path with the compact `change name` strings of its symbols, across nodes
/// and unmapped files.
fn symbols_by_path(got: &Value) -> SymbolsByPath {
    let in_nodes = got["nodes"].as_array().unwrap().iter().flat_map(|n| n["files"].as_array().unwrap());
    in_nodes
        .chain(got["unmapped"].as_array().unwrap())
        .map(|f| {
            let symbols = f["symbols"].as_array().map_or_else(Vec::new, |symbols| {
                symbols
                    .iter()
                    .map(|s| format!("{} {}", s["change"].as_str().unwrap(), s["name"].as_str().unwrap()))
                    .collect()
            });
            (f["path"].as_str().unwrap().to_string(), symbols)
        })
        .collect()
}

#[test]
fn test_impact_lists_the_symbols_that_changed_in_each_file() {
    let repo = repo_with_a_feature_branch();
    let run = repo.cel(&["impact", "main", "feat", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let want: SymbolsByPath = [
        ("src/auth.ts", vec!["changed login"]),
        ("src/payments.ts", vec![]),
        ("docs/guide.md", vec![]),
        ("src/legacy.ts", vec!["removed OLD"]),
        ("src/misc.ts", vec!["changed M"]),
        ("src/new.ts", vec!["added N"]),
        ("ops/tool.ts", vec!["changed T"]),
    ]
    .into_iter()
    .map(|(path, symbols)| (path.to_string(), symbols.into_iter().map(String::from).collect()))
    .collect();
    assert_eq!(symbols_by_path(&run.json()), want, "{}", run.stdout);
}

/// Each changed file's path with its hunks written `old_start,old_len>new_start,new_len`.
fn hunks_by_path(got: &Value) -> SymbolsByPath {
    let in_nodes = got["nodes"].as_array().unwrap().iter().flat_map(|n| n["files"].as_array().unwrap());
    in_nodes
        .chain(got["unmapped"].as_array().unwrap())
        .map(|f| {
            let hunks = f["hunks"].as_array().map_or_else(Vec::new, |hunks| {
                let n = |h: &Value, key: &str| h[key].as_u64().unwrap();
                hunks
                    .iter()
                    .map(|h| {
                        let (old_start, old_len) = (n(h, "old_start"), n(h, "old_len"));
                        format!("{old_start},{old_len}>{},{}", n(h, "new_start"), n(h, "new_len"))
                    })
                    .collect()
            });
            (f["path"].as_str().unwrap().to_string(), hunks)
        })
        .collect()
}

#[test]
fn test_impact_lists_the_changed_line_ranges_of_each_file() {
    let repo = repo_with_a_feature_branch();
    let run = repo.cel(&["impact", "main", "feat", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let want: SymbolsByPath = [
        ("src/auth.ts", vec!["1,1>1,1"]),
        ("src/payments.ts", vec![]),
        ("docs/guide.md", vec!["1,0>2,2"]),
        ("src/legacy.ts", vec!["1,1>0,0"]),
        ("src/misc.ts", vec!["1,1>1,1"]),
        ("src/new.ts", vec!["0,0>1,1"]),
        ("ops/tool.ts", vec!["1,1>1,1"]),
    ]
    .into_iter()
    .map(|(path, hunks)| (path.to_string(), hunks.into_iter().map(String::from).collect()))
    .collect();
    assert_eq!(hunks_by_path(&run.json()), want, "{}", run.stdout);
}

#[test]
fn test_impact_paths_with_glob_characters_are_literal() {
    let repo = Fixture::new();
    repo.write("src/[id].ts", "export const A = 1;\n").write("src/i.ts", "export const B = 1;\n");
    repo.commit("code");
    repo.init_cel();
    repo.node("pages", "module", None, &[("src/[id].ts", "")]);
    repo.commit("model");
    repo.git(&["switch", "-q", "-c", "feat"]);
    repo.write("src/[id].ts", "export const A = 2;\n").write("src/i.ts", "export const B = 2;\n");
    repo.commit("edit both");
    let run = repo.cel(&["impact", "main", "feat", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let got = run.json();
    assert_eq!(hunks_by_path(&got).get("src/[id].ts"), Some(&vec!["1,1>1,1".to_string()]), "{}", run.stdout);
    assert_eq!(files(&got["nodes"][0]), ["modified src/[id].ts", "modified src/i.ts (nearby)"], "{}", run.stdout);
}

#[test]
fn test_impact_text_shows_line_ranges_under_their_file() {
    let repo = repo_with_a_feature_branch();
    let run = repo.cel(&["impact", "main", "feat"]);
    for block in [
        "  M src/auth.ts\n      lines 1\n",
        "  M docs/guide.md\n      lines 2-3\n",
        "  D src/legacy.ts\n      lines del 1\n",
    ] {
        assert!(run.stdout.contains(block), "missing {block:?} in:\n{}", run.stdout);
    }
}

#[test]
fn test_impact_text_shows_symbols_under_their_file() {
    let repo = repo_with_a_feature_branch();
    let run = repo.cel(&["impact", "main", "feat"]);
    for block in [
        "  M src/auth.ts\n      lines 1\n      ~ login 1 (edited 1)\n",
        "  D src/legacy.ts\n      lines del 1\n      - OLD 1\n",
        "  A src/new.ts (nearby)\n      lines 1\n      + N 1\n",
    ] {
        assert!(run.stdout.contains(block), "missing {block:?} in:\n{}", run.stdout);
    }
}

const BIG_BEFORE: &str = "export const A = 1;\n\nexport function big(): number {\n  const a = 1;\n  const b = 2;\n  const c = 3;\n  return a + b + c;\n}\n";

#[test]
fn test_impact_points_at_the_edited_lines_inside_a_symbol() {
    let repo = Fixture::new();
    repo.write("src/big.ts", BIG_BEFORE);
    repo.commit("code");
    repo.init_cel();
    repo.node("big", "module", None, &[("src/big.ts", "")]);
    repo.commit("model");
    repo.git(&["switch", "-q", "-c", "feat"]);
    repo.write("src/big.ts", &BIG_BEFORE.replace("const b = 2;", "const b = 20;"));
    repo.commit("edit one line");
    let run = repo.cel(&["impact", "main", "feat", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let symbols = run.json()["nodes"][0]["files"][0]["symbols"].clone();
    assert_eq!(
        symbols,
        json!([{
            "name": "big",
            "kind": "function",
            "change": "changed",
            "lines": { "start": 3, "end": 8 },
            "edited": [{ "start": 5, "end": 5 }],
        }]),
        "A is untouched and not listed; only line 5 of big's lines 3-8 is edited: {}",
        run.stdout
    );
    let text = repo.cel(&["impact", "main", "feat"]);
    assert!(text.stdout.contains("      ~ big 3-8 (edited 5)\n"), "{}", text.stdout);
}

#[test]
fn test_impact_compares_the_codebase_it_is_told() {
    let repo = Fixture::new();
    repo.write("server/main.ts", "export const A = 1;\n").write("apps/web/main.ts", "export const W = 1;\n");
    repo.commit("code");
    repo.init_cel();
    repo.node("api", "module", None, &[("main.ts", "")]).node("web", "module", None, &[("main.ts", "")]);
    repo.list_two_folders(&[("api", "api"), ("web", "web")]);
    repo.commit("model");
    repo.git(&["switch", "-q", "-c", "feat"]);
    repo.write("server/main.ts", "export const A = 2;\n").write("apps/web/main.ts", "export const W = 2;\n");
    repo.commit("change");

    let unnamed = repo.cel(&["impact", "feat"]);
    assert_ne!(unnamed.code, 0);
    assert!(unnamed.stderr.contains("--codebase: api, web"), "{}", unnamed.stderr);
    let run = repo.cel(&["impact", "feat", "--codebase", "web", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let got = run.json();
    assert_eq!((&got["codebase"], &got["nodes"][0]["node"]), (&"web".into(), &"node:web".into()));
    assert_eq!(files(&got["nodes"][0]), ["modified apps/web/main.ts"]);
    assert_eq!((got["nodes"].as_array().unwrap().len(), got["unmapped"].as_array().unwrap().len()), (1, 0));
}
