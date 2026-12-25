mod common;

use common::Fixture;

fn repo_with_sources() -> Fixture {
    let repo = Fixture::new();
    repo.write("src/a.ts", "export function login(): void {}\nexport const x = 1;\n")
        .write("docs/guide.md", "# Guide\n\n## Setup steps\n")
        .write("lib/util.go", "package lib\n\nfunc Helper() {}\n");
    repo.commit("sources");
    repo.init_cel();
    repo
}

fn rules(run: &common::Run) -> Vec<String> {
    run.json()["issues"].as_array().unwrap().iter().map(|i| i["rule"].as_str().unwrap().to_string()).collect()
}

#[test]
fn test_check_code_ref_resolution_table() {
    let cases: [(&str, &str, &str, bool); 12] = [
        ("file only", "src/a.ts", "", true),
        ("ts symbol", "src/a.ts", "login", true),
        ("ts symbol missing", "src/a.ts", "logout", false),
        ("ts symbol only in text is not a symbol", "src/a.ts", "void", false),
        ("markdown heading", "docs/guide.md", "Setup steps", true),
        ("markdown heading with marks", "docs/guide.md", "## Setup steps", true),
        ("markdown partial heading text", "docs/guide.md", "Setup", false),
        ("text symbol", "lib/util.go", "Helper", true),
        ("text symbol missing", "lib/util.go", "Nope", false),
        ("missing file", "src/gone.ts", "", false),
        ("outside the repository", "../escape.ts", "", false),
        ("glob", "src/*.ts", "", true),
    ];
    for (name, path, symbol, resolves) in cases {
        let repo = repo_with_sources();
        repo.node("n1", "module", None, &[(path, symbol)]);
        repo.commit("model");
        let run = repo.cel(&["check", "--json"]);
        let found = rules(&run).contains(&"code-ref-unresolved".to_string());
        assert_eq!(!found, resolves, "{name}: {}", run.stdout);
        assert_eq!(run.code, i32::from(!resolves), "{name}");
    }
}

#[test]
fn test_check_resolves_against_head_not_the_working_tree() {
    let repo = repo_with_sources();
    repo.node("n1", "module", None, &[("src/new.ts", "")]);
    repo.write("src/new.ts", "export const n = 1;\n");
    let run = repo.cel(&["check", "--json"]);
    assert_eq!(run.code, 1, "uncommitted file is not at HEAD: {}", run.stdout);
}

#[test]
fn test_check_reports_model_rule_findings() {
    let repo = repo_with_sources();
    repo.node("n1", "gizmo", None, &[]);
    repo.commit("model");
    let run = repo.cel(&["check", "--json"]);
    assert_eq!(run.code, 1);
    assert!(rules(&run).contains(&"unknown-node-kind".to_string()), "{}", run.stdout);
}

#[test]
fn test_check_warnings_alone_exit_zero() {
    let repo = repo_with_sources();
    repo.node("n1", "module", None, &[]);
    repo.commit("model");
    let run = repo.cel(&["check", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stdout);
    assert_eq!(run.json()["errors"], 0);
}

#[test]
fn test_check_format_failures_exit_one() {
    let cases: [(&str, &str, &str); 3] = [
        ("malformed node", ".cel/nodes/n1.json", "{ not json"),
        ("stray file", ".cel/notes.txt", "hello"),
        ("bad manifest", ".cel/cel.json", "{\"format_version\": 9}"),
    ];
    for (name, path, body) in cases {
        let repo = repo_with_sources();
        repo.write(path, body);
        let run = repo.cel(&["check", "--json"]);
        assert_eq!(run.code, 1, "{name}: {}{}", run.stdout, run.stderr);
        assert_eq!(rules(&run), ["format"], "{name}");
    }
}

#[test]
fn test_check_rejects_symlinks_in_the_model() {
    let repo = repo_with_sources();
    std::os::unix::fs::symlink("/etc/hostname", repo.path().join(".cel/nodes-link.json")).unwrap();
    let run = repo.cel(&["check", "--json"]);
    assert_eq!(run.code, 1, "{}{}", run.stdout, run.stderr);
    assert_eq!(rules(&run), ["format"]);
}

#[test]
fn test_check_legacy_v0_warns_and_still_checks_code_refs() {
    let repo = repo_with_sources();
    std::fs::remove_file(repo.path().join(".cel/cel.json")).unwrap();
    std::fs::remove_file(repo.path().join(".cel/guide.md")).unwrap();
    repo.node("n1", "anything", None, &[("src/a.ts", "login"), ("lib", "")]);
    repo.commit("v0 model");
    let run = repo.cel(&["check", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stdout);
    assert_eq!(rules(&run), ["legacy-v0"]);
    repo.node("n2", "anything", None, &[("src/gone.ts", "")]);
    repo.commit("bad ref");
    let run = repo.cel(&["check", "--json"]);
    assert_eq!(run.code, 1);
    assert_eq!(rules(&run), ["legacy-v0", "code-ref-unresolved"]);
}

fn unowned_subjects(run: &common::Run) -> Vec<String> {
    run.json()["issues"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["rule"] == "unowned-module")
        .map(|i| i["subject"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn test_check_unowned_module_warns_for_code_no_node_covers() {
    struct Case {
        name: &'static str,
        refs: &'static [(&'static str, &'static str)],
        unowned: &'static [&'static str],
    }
    let case = |name, refs, unowned| Case { name, refs, unowned };
    let cases = [
        case("one file covered", &[("src/a.ts", "login")], &["lib"]),
        case("directory covers its files", &[("src", ""), ("lib", "")], &[]),
        case("glob covers matching files", &[("src/*.ts", ""), ("lib", "")], &[]),
        case("no refs at all", &[], &["lib", "src/a.ts"]),
    ];
    for Case { name, refs, unowned: want } in cases {
        let repo = repo_with_sources();
        repo.node("n1", "module", None, refs);
        repo.commit("model");
        let run = repo.cel(&["check", "--json"]);
        assert_eq!(run.code, 0, "{name}: warnings alone pass: {}", run.stdout);
        assert_eq!(unowned_subjects(&run), want, "{name}: {}", run.stdout);
    }
}

#[test]
fn test_check_a_file_beside_a_covered_one_has_a_home_and_is_not_flagged() {
    let repo = repo_with_sources();
    repo.write("src/b.ts", "export const B = 1;\n").write("src/deep/c.ts", "export const C = 1;\n");
    repo.node("n1", "module", None, &[("src/a.ts", "login")]);
    repo.commit("model");
    let run = repo.cel(&["check", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stdout);
    assert_eq!(unowned_subjects(&run), ["lib"], "src/b.ts and src/deep/c.ts sit under src/a.ts: {}", run.stdout);
}

#[test]
fn test_check_unowned_module_respects_the_manifest_extract_scope() {
    let repo = repo_with_sources();
    repo.node("n1", "module", None, &[("src/a.ts", "")]);
    let manifest = std::fs::read_to_string(repo.path().join(".cel/cel.json")).unwrap();
    let mut json: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    json["extract"] = serde_json::json!({ "exclude": ["lib", "lib/**"] });
    std::fs::write(repo.path().join(".cel/cel.json"), serde_json::to_string_pretty(&json).unwrap()).unwrap();
    repo.commit("model");
    let run = repo.cel(&["check", "--json"]);
    assert_eq!(unowned_subjects(&run), Vec::<String>::new(), "{}", run.stdout);
}

#[test]
fn test_check_text_output_and_missing_cel() {
    let repo = repo_with_sources();
    repo.node("n1", "module", None, &[("src/gone.ts", "")]);
    let run = repo.cel(&["check"]);
    assert_eq!(run.code, 1);
    assert!(
        run.stdout
            .contains("error[code-ref-unresolved] node:n1: code ref src/gone.ts: no such file or directory at HEAD"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.ends_with(" warnings\n"), "{}", run.stdout);

    let bare = Fixture::new();
    bare.write("a.txt", "x");
    bare.commit("c");
    let run = bare.cel(&["check"]);
    assert_eq!(run.code, 2);
    assert!(run.stderr.contains("cel init"), "{}", run.stderr);
}

#[test]
fn test_check_output_is_deterministic() {
    let repo = repo_with_sources();
    repo.node("b", "module", None, &[("src/gone.ts", "")]).node("a", "module", None, &[("src/gone2.ts", "")]);
    repo.commit("model");
    assert_eq!(repo.cel(&["check", "--json"]).stdout, repo.cel(&["check", "--json"]).stdout);
}

#[test]
fn test_check_without_commits_skips_code_refs_with_a_warning() {
    let repo = Fixture::new();
    repo.write("a.txt", "x").init_cel();
    repo.node("n1", "module", None, &[("a.txt", "")]);
    let run = repo.cel(&["check", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stdout);
    assert!(rules(&run).contains(&"code-refs-unchecked".to_string()));
}

fn tree_repo() -> Fixture {
    let repo = Fixture::new();
    repo.write("src/a.ts", "export function login(): void {}\n")
        .write("src/deep/only.ts", "export const only = 1;\n")
        .write("src/m.ts", "export default class SceneManager {}\n")
        .write("svc/internal/engine/run.go", "package engine\n\nfunc Engine() {}\n")
        .write("svc/internal/engine/deeper/x.go", "package deeper\n\nfunc Deep() {}\n")
        .write("svc/README.md", "# Svc\n");
    repo.commit("sources");
    repo.init_cel();
    repo
}

fn resolves(repo: &Fixture, path: &str, symbol: &str) -> (bool, String) {
    repo.node("n1", "module", None, &[(path, symbol)]);
    let run = repo.cel(&["check", "--json"]);
    let ok = !rules(&run).contains(&"code-ref-unresolved".to_string());
    (ok, run.stdout)
}

#[test]
fn test_check_directory_and_glob_refs_table() {
    let cases: [(&str, &str, &str, bool); 14] = [
        ("dir without symbol", "svc", "", true),
        ("nested dir without symbol", "svc/internal/engine", "", true),
        ("dir with a symbol found as text", "svc/internal", "Engine", true),
        ("dir with a symbol found in a nested file", "svc/internal/engine", "Deep", true),
        ("dir with a TypeScript symbol", "src", "login", true),
        ("dir with an absent symbol", "svc/internal/engine", "Nope", false),
        ("dir that does not exist", "svc/nothing", "", false),
        ("a path that only starts like a directory", "sv", "", false),
        ("default-exported class by its declared name", "src/m.ts", "SceneManager", true),
        ("default-exported class in a directory", "src", "SceneManager", true),
        ("glob stays within one segment", "src/*.ts", "", true),
        ("glob that only matches nested files", "svc/*.go", "", false),
        ("recursive glob reaches nested files", "svc/**/*.go", "", true),
        ("invalid glob", "src/[a.ts", "", false),
    ];
    for (name, path, symbol, want) in cases {
        let repo = tree_repo();
        let (ok, stdout) = resolves(&repo, path, symbol);
        assert_eq!(ok, want, "{name}: {stdout}");
    }
}

#[test]
fn test_check_directory_ref_message_says_which_part_failed() {
    let repo = tree_repo();
    let (ok, stdout) = resolves(&repo, "svc/internal/engine", "Nope");
    assert!(!ok);
    assert!(
        stdout.contains(
            "neither an extracted symbol of a source module nor text in any file under directory svc/internal/engine"
        ),
        "{stdout}"
    );
    let repo = tree_repo();
    let (_, stdout) = resolves(&repo, "src/[a.ts", "");
    assert!(stdout.contains("invalid glob"), "{stdout}");
    assert!(!stdout.contains("no such file"), "{stdout}");
}

#[test]
fn test_check_skips_non_utf8_paths_with_a_warning() {
    use std::os::unix::ffi::OsStrExt;
    let repo = tree_repo();
    std::fs::write(repo.path().join(std::ffi::OsStr::from_bytes(b"src/bad\xff.txt")), "x").unwrap();
    repo.commit("bytes in a name");
    let (ok, stdout) = resolves(&repo, "src/*.ts", "");
    assert!(ok, "{stdout}");
    let run = repo.cel(&["check"]);
    assert_eq!(run.code, 0, "{}{}", run.stdout, run.stderr);
    assert!(run.stderr.contains("not valid UTF-8"), "{}", run.stderr);
}

fn problems(repo: &Fixture, path: &str, symbol: &str) -> Vec<String> {
    repo.node("n1", "module", None, &[(path, symbol)]);
    repo.commit("model");
    let run = repo.cel(&["check", "--json"]);
    run.json()["issues"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["rule"] == "code-ref-unresolved")
        .map(|i| i["message"].as_str().unwrap().to_string())
        .collect()
}

fn go_repo() -> Fixture {
    let repo = Fixture::new();
    repo.write("go.mod", "module example.com/m\n\ngo 1.22\n")
        .write("db/app/a.go", "package app\n\nfunc Open() int {\n\treturn 1\n}\n")
        .write("db/app/x.go", "package app\n\nfunc Foo() int {\n\treturn 2\n}\n")
        .write("db/app/a_test.go", "package app\n\nfunc TestOpen() {}\n");
    repo.commit("go sources");
    repo.init_cel();
    repo
}

#[test]
fn test_check_go_symbol_resolves_in_its_defining_file() {
    let found = problems(&go_repo(), "db/app/x.go", "Foo");
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn test_check_go_symbol_in_another_file_names_the_defining_file() {
    let found = problems(&go_repo(), "db/app/a.go", "Foo");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("is defined in db/app/x.go, not in this file"), "{}", found[0]);
}

#[test]
fn test_check_go_test_file_is_searched_as_text_and_says_why_otherwise() {
    let found = problems(&go_repo(), "db/app/a_test.go", "TestOpen");
    assert!(found.is_empty(), "{found:?}");
    let repo = go_repo();
    let found = problems(&repo, "db/app/a_test.go", "Nope");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("the file is not extracted (a Go test file)"), "{}", found[0]);
}

fn rust_repo() -> Fixture {
    let repo = Fixture::new();
    repo.write("Cargo.toml", "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")
        .write("src/lib.rs", "pub mod a;\npub mod b;\n")
        .write("src/a.rs", "pub struct Thing;\n")
        .write("src/b.rs", "pub fn other() {}\n")
        .write("src/orphan.rs", "pub fn lost() {}\n");
    repo.commit("rust sources");
    repo.init_cel();
    repo
}

#[test]
fn test_check_rust_symbol_resolves_and_missing_fails() {
    assert!(problems(&rust_repo(), "src/a.rs", "Thing").is_empty());
    let found = problems(&rust_repo(), "src/a.rs", "Missing");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("not found in the file at HEAD"), "{}", found[0]);
}

#[test]
fn test_check_rust_symbol_in_another_module_names_it() {
    let found = problems(&rust_repo(), "src/a.rs", "other");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("is defined in src/b.rs, not in this file"), "{}", found[0]);
}

#[test]
fn test_check_rust_orphan_file_says_it_is_not_extracted() {
    assert!(problems(&rust_repo(), "src/orphan.rs", "lost").is_empty(), "text fallback");
    let found = problems(&rust_repo(), "src/orphan.rs", "gone");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("the file is not extracted (no crate root reaches it"), "{}", found[0]);
}

#[test]
fn test_check_go_duplicate_declaration_names_the_kept_file() {
    let repo = go_repo();
    repo.write("db/app/y.go", "//go:build other\n\npackage app\n\nfunc Foo() int {\n\treturn 9\n}\n");
    repo.commit("duplicate");
    let found = problems(&repo, "db/app/y.go", "Foo");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("duplicate of the declaration kept in db/app/x.go"), "{}", found[0]);
}

fn canonical_repo() -> Fixture {
    let repo = repo_with_sources();
    repo.commit("model");
    repo
}

fn not_canonical_subjects(run: &common::Run) -> Vec<String> {
    run.json()["issues"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["rule"] == "not-canonical")
        .map(|i| i["subject"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn test_check_ci_passes_on_a_canonical_cel() {
    let repo = canonical_repo();
    let run = repo.cel(&["check", "--ci", "--json"]);
    assert_eq!(run.code, 0, "{}{}", run.stdout, run.stderr);
    assert_eq!(run.json(), repo.cel(&["check", "--json"]).json(), "same report shape as without --ci");
}

#[test]
fn test_check_ci_flags_each_kind_of_hand_edit_by_path() {
    type Edit = fn(&str) -> String;
    let cases: [(&str, Edit); 3] = [
        ("reordered keys", |text| {
            let value: serde_json::Value = serde_json::from_str(text).unwrap();
            let map = value.as_object().unwrap();
            let mut keys: Vec<&String> = map.keys().collect();
            keys.reverse();
            let body: Vec<String> = keys.iter().map(|k| format!("  {:?}: {}", k, map[*k])).collect();
            format!("{{\n{}\n}}\n", body.join(",\n"))
        }),
        ("missing trailing newline", |text| text.trim_end().to_string()),
        ("wrong indent", |text| text.replace("\n  ", "\n    ")),
    ];
    for (name, edit) in cases {
        let repo = canonical_repo();
        repo.node("n1", "module", None, &[]);
        repo.commit("node");
        let path = repo.path().join(".cel/nodes/n1.json");
        let edited = edit(&std::fs::read_to_string(&path).unwrap());
        std::fs::write(&path, edited).unwrap();
        let run = repo.cel(&["check", "--ci", "--json"]);
        assert_eq!(run.code, 1, "{name}: {}", run.stdout);
        assert_eq!(not_canonical_subjects(&run), [".cel/nodes/n1.json"], "{name}");
        assert_eq!(repo.cel(&["check"]).code, 0, "{name}: plain check still accepts it");
    }
}

#[test]
fn test_check_ci_rejects_a_file_with_fields_the_format_does_not_know() {
    let repo = canonical_repo();
    repo.write(
        ".cel/nodes/n1.json",
        "{\"id\":\"n1\",\"kind\":\"module\",\"name\":\"n1\",\"parent_id\":null,\"tags\":[],\"contract\":\"\",\"code_refs\":[],\"extra\":1}\n",
    );
    let run = repo.cel(&["check", "--ci", "--json"]);
    assert_eq!(run.code, 1, "{}", run.stdout);
    assert!(run.stdout.contains(".cel/nodes/n1.json"), "{}", run.stdout);
}

#[test]
fn test_check_ci_combines_with_rules_and_keeps_the_rules_json_shape() {
    let repo = canonical_repo();
    let path = repo.path().join(".cel/guide.md");
    std::fs::write(&path, "x").unwrap();
    let run = repo.cel(&["check", "--ci", "--rules", "--json"]);
    assert_eq!(run.code, 0, "guide is verbatim, so any text is canonical: {}", run.stdout);
    repo.node("n1", "module", None, &[]);
    let node = repo.path().join(".cel/nodes/n1.json");
    let text = std::fs::read_to_string(&node).unwrap();
    std::fs::write(&node, text.trim_end()).unwrap();
    let run = repo.cel(&["check", "--ci", "--rules", "--json"]);
    assert_eq!(run.code, 1, "{}", run.stdout);
    let got = run.json();
    assert_eq!(got["findings"]["issues"][0]["rule"], "not-canonical");
    assert_eq!(got["violations"], serde_json::json!([]));
}

#[test]
fn test_check_ci_help_says_it_is_offline() {
    let repo = canonical_repo();
    let help = repo.cel(&["check", "--help"]).stdout;
    assert!(help.contains("never fetches"), "{help}");
}

#[test]
fn test_version_flag_prints_the_workspace_version() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_cel")).arg("--version").output().expect("run cel");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), format!("cel {}", env!("CARGO_PKG_VERSION")));
}

#[test]
fn test_a_project_that_lists_codebases_is_never_read_as_one_repository() {
    let repo = repo_with_sources();
    repo.node("n1", "module", None, &[("src/gone.ts", "")]);
    let edit = |path: &str, change: &dyn Fn(&mut serde_json::Value)| {
        let file = repo.path().join(path);
        let mut value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        change(&mut value);
        repo.write(path, &format!("{}\n", serde_json::to_string_pretty(&value).unwrap()));
    };
    edit(".cel/cel.json", &|v| {
        v["format_version"] = 2.into();
        v["codebases"] = serde_json::json!([
            {"name": "backend", "repo": "https://h/api"},
            {"name": "frontend", "repo": "https://h/web"},
        ]);
    });
    edit(".cel/nodes/n1.json", &|v| v["code_refs"][0]["codebase"] = "backend".into());
    repo.commit("codebases");

    let run = repo.cel(&["check", "--json", "--rules"]);
    assert_eq!(run.code, 0, "{}", run.stdout);
    assert!(run.stdout.contains("code-refs-unchecked"), "{}", run.stdout);
    assert!(!run.stdout.contains("code-ref-unresolved") && !run.stdout.contains("unowned-module"), "{}", run.stdout);
    let sync = repo.cel(&["sync"]);
    assert_ne!(sync.code, 0);
    assert!(sync.stderr.contains("backend, frontend"), "{}", sync.stderr);

    repo.git(&["remote", "add", "origin", "https://h/web.git"]);
    let run = repo.cel(&["check", "--json"]);
    assert_eq!(run.code, 1);
    assert!(rules(&run).contains(&"model-in-codebase".to_string()), "{}", run.stdout);
    repo.git(&["remote", "remove", "origin"]);

    edit(".cel/nodes/n1.json", &|v| v["code_refs"][0]["codebase"] = "ghost".into());
    let run = repo.cel(&["check", "--json"]);
    assert_eq!(run.code, 1);
    assert!(rules(&run).contains(&"unknown-codebase".to_string()), "{}", run.stdout);
}

#[test]
fn test_check_reads_the_codebases_this_repository_holds() {
    let repo = Fixture::new();
    repo.write("server/main.ts", "export function serve(): void {}\n")
        .write("server/extra/jobs.ts", "export const J = 1;\n")
        .write("apps/web/main.ts", "export function page(): void {}\n")
        .write("tools/build.ts", "export const B = 1;\n");
    repo.commit("code");
    repo.init_cel();
    repo.node("api", "module", None, &[("main.ts", "serve")]).node("web", "module", None, &[("main.ts", "serve")]);
    repo.list_two_folders(&[("api", "api"), ("web", "web")]);
    repo.commit("model");

    let run = repo.cel(&["check", "--json"]);
    let found = run.json()["issues"].as_array().unwrap().clone();
    let of = |rule: &str| -> Vec<String> {
        let of_rule = found.iter().filter(|i| i["rule"] == rule);
        of_rule.map(|i| i["subject"].as_str().unwrap_or_default().to_string()).collect()
    };
    assert_eq!(of("code-ref-unresolved"), ["node:web"], "{}", run.stdout);
    assert!(run.stdout.contains("web: main.ts#serve"), "{}", run.stdout);
    assert_eq!(of("unowned-module"), Vec::<String>::new(), "tools/ is in no codebase: {}", run.stdout);
    assert_eq!(of("code-refs-unchecked"), Vec::<String>::new(), "{}", run.stdout);

    std::fs::remove_file(repo.path().join(".cel/nodes/web.json")).unwrap();
    let run = repo.cel(&["check", "--json"]);
    assert!(run.stdout.contains("cover apps/web/main.ts"), "{}", run.stdout);
}

#[test]
fn test_rules_hold_in_each_codebase_in_one_of_them_or_between_them() {
    let repo = Fixture::new();
    repo.write("server/main.ts", "import x from \"lodash\";\n")
        .write("apps/web/main.ts", "import x from \"lodash\";\n")
        .write("tools/build.ts", "import x from \"lodash\";\n");
    repo.commit("code");
    repo.init_cel();
    repo.node("api", "module", None, &[("main.ts", "")]).node("web", "module", None, &[("main.ts", "")]);
    let edge = serde_json::json!({"from": "web", "id": "web-api", "kind": "calls", "label": "", "to": "api"});
    repo.write(".cel/edges/web-api.json", &format!("{}\n", serde_json::to_string_pretty(&edge).unwrap()));
    repo.list_two_folders(&[("api", "api"), ("web", "web")]);
    let rule = |name: &str, codebase: Option<&str>, engine: &str, spec: serde_json::Value| {
        let mut rule = serde_json::json!({
            "format": 1, "name": name, "engine": engine, "severity": "must", "message": "no", "spec": spec
        });
        if let Some(codebase) = codebase {
            rule["codebase"] = codebase.into();
        }
        format!("{}\n", serde_json::to_string_pretty(&rule).unwrap())
    };
    let lodash = serde_json::json!({"kind": "forbid-imports", "paths": ["*"], "specifiers": ["lodash"]});
    let between =
        serde_json::json!({"kind": "edge-filter", "when": [{"src_under": "web", "dst_under": "api"}], "unless": []});
    repo.write(".cel/rules/everywhere.json", &rule("everywhere", None, "imports", lodash.clone()))
        .write(".cel/rules/only-web.json", &rule("only-web", Some("web"), "imports", lodash.clone()))
        .write(".cel/rules/web-to-api.json", &rule("web-to-api", None, "predicate", between));
    repo.commit("model");

    let run = repo.cel(&["check", "--json", "--rules"]);
    let found: Vec<(String, String, String)> = run.json()["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            let text = |value: &serde_json::Value| value.as_str().unwrap_or_default().to_owned();
            (text(&v["rule"]), text(&v["element_refs"][0]), text(&v["message"]))
        })
        .collect();
    let of = |rule: &str| -> Vec<(&str, &str)> {
        found.iter().filter(|v| v.0 == rule).map(|v| (v.1.as_str(), v.2.as_str())).collect()
    };
    let api = "no: api: main.ts:1 imports \"lodash\"";
    let web = "no: web: main.ts:1 imports \"lodash\"";
    assert_eq!(of("everywhere").iter().map(|v| v.1).collect::<Vec<_>>(), [api, web], "{}", run.stdout);
    assert_ne!(of("everywhere")[0].0, of("everywhere")[1].0, "each lands on its codebase's own node: {}", run.stdout);
    assert_eq!(of("only-web").iter().map(|v| v.1).collect::<Vec<_>>(), [web], "{}", run.stdout);
    assert_eq!(of("web-to-api").len(), 1, "{}", run.stdout);
    assert!(!run.stdout.contains("not checked"), "{}", run.stdout);

    let more = tempfile::tempdir().expect("temp dir");
    std::fs::write(more.path().join("lost.json"), rule("lost", Some("ios"), "imports", lodash)).unwrap();
    let run = repo.cel(&["check", "--json", "--rules", "--rules-dir", more.path().to_str().unwrap()]);
    assert!(run.stdout.contains("rule lost names codebase"), "{}", run.stdout);
}
