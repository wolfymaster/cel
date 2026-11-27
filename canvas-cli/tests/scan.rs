mod common;

use common::{Fixture, golden};

fn mixed_repo() -> Fixture {
    let repo = Fixture::new();
    repo.write("Cargo.toml", "[workspace]\nmembers = [\"crates/core\"]\n")
        .write("crates/core/Cargo.toml", "[package]\nname = \"core\"\n")
        .write("crates/core/src/lib.rs", "pub fn f() {}\n")
        .write("crates/core/src/main.rs", "fn main() {}\n")
        .write("web/package.json", "{\"name\": \"@acme/web\", \"bin\": {\"web\": \"cli.js\"}}\n")
        .write("web/cli.js", "console.log(1);\n")
        .write(
            "web/src/index.ts",
            "import { helper } from \"./util\";\nimport \"./missing\";\nexport const run = () => helper();\n",
        )
        .write("web/src/util.ts", "export function helper(): number { return 1; }\n")
        .write("package.json", "{\"name\": \"@acme/root\"}\n")
        .write("cmd/api/main.go", "package main\n")
        .write("go.mod", "module github.com/acme/api\n")
        .write("api/service.proto", "syntax = \"proto3\";\n")
        .write("docs/openapi.yaml", "openapi: 3.0.0\n")
        .write("README.md", "# hi\n")
        .write(".gitignore", "ignored.rs\n")
        .write("ignored.rs", "fn x() {}\n");
    repo.commit("fixture");
    repo.write("untracked/extra.py", "print(1)\n");
    repo
}

#[test]
fn test_scan_golden_mixed_repo() {
    let repo = mixed_repo();
    let run = repo.canvas(&["scan"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let mut got = run.json();
    // The repository directory name is a temp path; everything else is the fixture's.
    got["name"] = serde_json::Value::String("fixture".into());
    let rendered = format!("{}\n", serde_json::to_string_pretty(&got).expect("json"));
    let path = golden("scan_mixed.json");
    if std::env::var_os("CANVAS_BLESS").is_some() {
        std::fs::write(&path, &rendered).expect("write golden");
    }
    let want = std::fs::read_to_string(&path).expect("read golden");
    assert_eq!(rendered, want);
}

#[test]
fn test_scan_is_deterministic() {
    let repo = mixed_repo();
    assert_eq!(repo.canvas(&["scan"]).stdout, repo.canvas(&["scan"]).stdout);
}

#[test]
fn test_scan_resolves_repo_from_a_subdirectory() {
    let repo = mixed_repo();
    let sub = repo.path().join("crates/core");
    let run = common::run_in(&sub, &["scan"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(run.stdout, repo.canvas(&["scan"]).stdout);
}

#[test]
fn test_scan_outside_a_repository_is_a_usage_error() {
    let dir = tempfile::tempdir().expect("temp dir");
    let run = common::run_in(dir.path(), &["scan"]);
    assert_eq!(run.code, 2);
    assert!(run.stderr.contains("not inside a git repository"), "{}", run.stderr);
}
