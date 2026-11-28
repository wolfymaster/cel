mod common;

use common::Fixture;

fn ts_repo() -> Fixture {
    let repo = Fixture::new();
    repo.write("package.json", "{\"name\": \"widgets\"}\n").write("src/a.ts", "export const a = 1;\n");
    repo.commit("fixture");
    repo
}

#[test]
fn test_init_refuses_to_write_through_a_symlinked_cel_directory() {
    let repo = ts_repo();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), repo.path().join(".cel")).unwrap();
    let run = repo.cel(&["init"]);
    assert_eq!(run.code, 2, "{}", run.stdout);
    assert!(run.stderr.contains(".cel"), "{}", run.stderr);
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0, "nothing was written outside the repository");
}

#[test]
fn test_writes_refuse_a_symlinked_element_directory() {
    let repo = ts_repo();
    repo.init_cel();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), repo.path().join(".cel/nodes")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let answer = dir.path().join("answer.json");
    std::fs::write(&answer, "[{\"op\":\"add_node\",\"node\":{\"id\":\"t\",\"kind\":\"module\",\"name\":\"Alpha\",\"parent_id\":null,\"tags\":[],\"contract\":\"\",\"code_refs\":[]}}]").unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        format!("[agent]\ncommand = [\"sh\", \"-c\", \"cat >/dev/null; cat {}\"]\n", answer.display()),
    )
    .unwrap();
    let run = repo.cel(&["curate", "src", "--agent-config", config.to_str().unwrap()]);
    assert_ne!(run.code, 0, "{}", run.stdout);
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0, "nothing was written outside the repository");
}

#[test]
fn test_plan_with_a_bad_manifest_exits_two() {
    let cases: [(&str, &str, &str); 3] = [
        ("unsupported version", "{\"format_version\": 9}", "cel.json"),
        ("not json", "{ nope", "cel.json"),
        (
            "bad include glob",
            "{\"format_version\": 1, \"project\": {\"name\": \"p\"}, \"extract\": {\"include\": [\"src/[a\"]}}",
            "invalid glob",
        ),
    ];
    for (name, manifest, needle) in cases {
        let repo = ts_repo();
        repo.write(".cel/cel.json", manifest);
        let run = repo.cel(&["plan"]);
        assert_eq!(run.code, 2, "{name}: {}", run.stdout);
        assert!(run.stderr.contains(needle), "{name}: {}", run.stderr);
        assert!(!repo.path().join(".git/cel/plan.json").exists(), "{name}: no plan is stored");
    }
}

#[test]
fn test_plan_does_not_follow_a_symlinked_manifest() {
    let repo = ts_repo();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("cel.json");
    std::fs::write(&target, "{\"format_version\": 1, \"project\": {\"name\": \"p\"}}").unwrap();
    std::fs::create_dir_all(repo.path().join(".cel")).unwrap();
    std::os::unix::fs::symlink(&target, repo.path().join(".cel/cel.json")).unwrap();
    let run = repo.cel(&["plan"]);
    assert_eq!(run.code, 2, "{}", run.stdout);
    assert!(run.stderr.contains("symlink"), "{}", run.stderr);
}

#[test]
fn test_diff_with_unusable_revisions_exits_two() {
    let repo = ts_repo();
    repo.init_cel();
    repo.commit("cel");
    for args in [
        &["diff", "no-such-branch"][..],
        &["diff", "--", "-x"],
        &["diff", "--", "--upload-pack=x", "main"],
        &["diff", "main", "no-such-branch"],
    ] {
        let run = repo.cel(args);
        assert_eq!(run.code, 2, "{args:?}: {}", run.stdout);
        assert!(run.stdout.is_empty(), "{args:?}");
    }
}

#[test]
fn test_invariants_import_does_not_follow_a_symlinked_document() {
    let repo = ts_repo();
    repo.init_cel();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("rules.md"), "# Rules\n").unwrap();
    std::os::unix::fs::symlink(outside.path().join("rules.md"), repo.path().join("CLAUDE.md")).unwrap();
    let run = repo.cel(&["invariants", "import", "CLAUDE.md", "--dry-run", "--agent-config", "/nonexistent.toml"]);
    assert_eq!(run.code, 2, "{}", run.stdout);
}
