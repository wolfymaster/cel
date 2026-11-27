mod common;

use std::path::Path;
use std::process::Command;

use common::{Fixture, Run};

fn ts_repo() -> Fixture {
    let repo = Fixture::new();
    repo.write("package.json", "{\"name\": \"@acme/widgets\"}\n").write("src/a.ts", "export const a = 1;\n");
    repo.commit("fixture");
    repo
}

/// Runs `canvas` from `cwd` with `args` verbatim, so flags are the test's to choose. `HOME` and
/// `XDG_CONFIG_HOME` point at an empty directory: the user's own stores.toml must not matter.
fn canvas_in(cwd: &Path, args: &[&str]) -> Run {
    let empty_home = tempfile::tempdir().expect("temp dir");
    let out = Command::new(env!("CARGO_BIN_EXE_canvas"))
        .current_dir(cwd)
        .env("HOME", empty_home.path())
        .env("XDG_CONFIG_HOME", empty_home.path())
        .args(args)
        .output()
        .expect("run canvas");
    Run {
        code: out.status.code().expect("canvas exited by signal"),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

#[test]
fn test_store_flag_keeps_the_model_out_of_the_worktree() {
    let repo = ts_repo();
    let store = tempfile::tempdir().expect("temp dir");
    let spec = format!("local-dir:{}", store.path().display());
    let project = repo.path().to_str().expect("utf8");
    let elsewhere = tempfile::tempdir().expect("temp dir");

    let init = canvas_in(elsewhere.path(), &["--project", project, "--store", &spec, "init"]);
    assert_eq!(init.code, 0, "{}", init.stderr);
    assert_eq!(init.stdout, ".canvas/canvas.json\n.canvas/guide.md\n");
    let check = canvas_in(elsewhere.path(), &["--project", project, "--store", &spec, "check"]);
    assert_eq!(check.code, 0, "{}{}", check.stdout, check.stderr);

    assert!(!repo.path().join(".canvas").exists(), "the model must not be written into the project");
    assert_eq!(repo.git(&["status", "--porcelain"]), "", "nothing changes in the worktree");
    assert!(store.path().join("canvas-store.json").is_file());
    assert!(store.path().join("branches/main/current.json").is_file());

    let again = canvas_in(elsewhere.path(), &["--project", project, "--store", &spec, "init"]);
    assert_eq!(again.code, 1, "init never overwrites a stored model: {}", again.stderr);
}

#[test]
fn test_committed_config_chooses_the_store_without_flags() {
    let repo = ts_repo();
    let store = tempfile::tempdir().expect("temp dir");
    repo.write("canvas.toml", &format!("[store]\nspec = \"local-dir:{}\"\n", store.path().display()));
    repo.commit("choose a store");

    let init = canvas_in(repo.path(), &["init"]);
    assert_eq!(init.code, 0, "{}", init.stderr);
    assert!(!repo.path().join(".canvas").exists());
    let check = canvas_in(repo.path(), &["check"]);
    assert_eq!(check.code, 0, "{}{}", check.stdout, check.stderr);

    let forced = canvas_in(repo.path(), &["--repo", repo.path().to_str().expect("utf8"), "check"]);
    assert_eq!(forced.code, 2, "--repo forces the in-repo model, which does not exist: {}", forced.stderr);
}

#[test]
fn test_repo_flag_conflicts_with_project_and_store() {
    let repo = ts_repo();
    let path = repo.path().to_str().expect("utf8");
    for extra in [["--project", path], ["--store", "in-repo"]] {
        let run = canvas_in(repo.path(), &["--repo", path, extra[0], extra[1], "scan"]);
        assert_eq!(run.code, 2, "{extra:?}: {}", run.stderr);
    }
}

#[test]
fn test_unknown_backend_and_secrets_are_refused_with_a_clear_message() {
    let repo = ts_repo();
    let unknown = canvas_in(repo.path(), &["--store", "s3:bucket", "scan"]);
    assert_eq!(unknown.code, 2);
    assert!(unknown.stderr.contains("in-repo, local-dir"), "{}", unknown.stderr);
    let secret = canvas_in(repo.path(), &["--store", "local-dir:https://u:pw@h/x", "scan"]);
    assert_eq!(secret.code, 2);
    assert!(secret.stderr.contains("password"), "{}", secret.stderr);
    assert!(!secret.stderr.contains("pw@"), "{}", secret.stderr);
}
