mod common;

use canvas_core::Manifest;
use common::Fixture;

fn ts_repo() -> Fixture {
    let repo = Fixture::new();
    repo.write("package.json", "{\"name\": \"@acme/widgets\"}\n").write("src/a.ts", "export const a = 1;\n");
    repo.commit("fixture");
    repo
}

fn read_manifest(repo: &Fixture) -> Manifest {
    Manifest::from_json(&std::fs::read_to_string(repo.path().join(".canvas/canvas.json")).unwrap()).unwrap()
}

#[test]
fn test_init_writes_a_valid_manifest_and_guide() {
    let repo = ts_repo();
    let run = repo.canvas(&["init"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(run.stdout, ".canvas/canvas.json\n.canvas/guide.md\n");
    let manifest = read_manifest(&repo);
    assert_eq!(manifest.project().name, "widgets");
    assert_eq!(manifest.extract().languages, ["typescript"]);
    assert_eq!(manifest.extract().include, ["**/*.ts", "**/*.tsx"]);
    let guide = std::fs::read_to_string(repo.path().join(".canvas/guide.md")).unwrap();
    for heading in
        ["## Terminology", "## What counts as a component", "## What to leave out", "## Naming", "## Invariants"]
    {
        assert!(guide.contains(heading), "{heading}");
    }
}

#[test]
fn test_init_names_the_file_it_refuses_to_overwrite() {
    let cases = [(".canvas/canvas.json", ".canvas/guide.md"), (".canvas/guide.md", ".canvas/canvas.json")];
    for (existing, other) in cases {
        let repo = ts_repo();
        repo.write(existing, "keep me\n");
        let run = repo.canvas(&["init"]);
        assert_eq!(run.code, 1, "{existing}");
        assert!(run.stderr.contains(existing), "{}", run.stderr);
        assert_eq!(std::fs::read_to_string(repo.path().join(existing)).unwrap(), "keep me\n");
        assert!(!repo.path().join(other).exists(), "nothing is written when a file exists");
    }
}

#[test]
fn test_init_then_check_passes() {
    let repo = ts_repo();
    repo.init_canvas();
    let run = repo.canvas(&["check"]);
    assert_eq!(run.code, 0, "{}{}", run.stdout, run.stderr);
}

#[test]
fn test_init_falls_back_to_the_directory_name() {
    let repo = Fixture::new();
    repo.write("main.go", "package main\n");
    repo.commit("fixture");
    repo.init_canvas();
    let dir = repo.path().file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(read_manifest(&repo).project().name, dir);
}

#[test]
fn test_plan_is_stored_in_the_git_directory_and_printed() {
    let repo = ts_repo();
    repo.init_canvas();
    let run = repo.canvas(&["plan"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let stored = std::fs::read_to_string(repo.path().join(".git/canvas/plan.json")).expect("plan file");
    assert_eq!(serde_json::from_str::<serde_json::Value>(&stored).unwrap(), run.json());
    assert!(!repo.path().join(".canvas/plan.json").exists());
    let units = run.json()["units"].as_array().unwrap().clone();
    assert_eq!(units.len(), 1);
    assert_eq!(units[0]["id"], "dir:src");
    assert_eq!(units[0]["id_prefix"], "src");
    assert_eq!(units[0]["budget"]["max_nodes"], 5);
}

#[test]
fn test_plan_respects_manifest_include_and_exclude() {
    let repo = Fixture::new();
    repo.write("web/package.json", "{}\n")
        .write("web/a.ts", "export const a = 1;\n")
        .write("web/a.test.ts", "export const t = 1;\n")
        .write("tools/gen.ts", "export const g = 1;\n");
    repo.commit("fixture");
    repo.init_canvas();
    let manifest_path = repo.path().join(".canvas/canvas.json");
    let mut manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    manifest["extract"]["include"] = serde_json::json!(["web/**"]);
    manifest["extract"]["exclude"] = serde_json::json!(["**/*.test.ts"]);
    std::fs::write(&manifest_path, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
    let run = repo.canvas(&["plan"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let units = run.json()["units"].as_array().unwrap().clone();
    assert_eq!(units.len(), 1, "{units:?}");
    assert_eq!(units[0]["id"], "component:web");
    assert_eq!(units[0]["facts"]["file_count"], 2, "package.json and a.ts");
}

const LAYERS_SPEC: &str = "+refs/canvas/layers/*:refs/canvas/remotes/origin/layers/*";
const DRAFTS_SPEC: &str = "+refs/canvas/drafts/*:refs/canvas/remotes/origin/drafts/*";

/// A repository whose `origin` is a local bare repository in another temp dir.
fn repo_with_origin() -> (Fixture, tempfile::TempDir) {
    let repo = ts_repo();
    let bare = tempfile::tempdir().unwrap();
    git_in(bare.path(), &["init", "-q", "--bare"]);
    repo.git(&["remote", "add", "origin", bare.path().to_str().unwrap()]);
    (repo, bare)
}

fn git_in(dir: &std::path::Path, args: &[&str]) -> String {
    let out = canvas_extract::run_git(dir, args, &canvas_extract::GitConfig::default()).unwrap();
    String::from_utf8(out).unwrap()
}

fn fetch_specs(repo: &Fixture) -> Vec<String> {
    repo.git(&["config", "--get-all", "remote.origin.fetch"]).lines().map(str::to_string).collect()
}

#[test]
fn test_init_adds_the_canvas_fetch_refspecs_to_origin_once() {
    let (repo, _bare) = repo_with_origin();
    let run = repo.canvas(&["init"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let specs = fetch_specs(&repo);
    assert_eq!(specs.len(), 3, "{specs:?}");
    assert!(specs.contains(&LAYERS_SPEC.to_string()) && specs.contains(&DRAFTS_SPEC.to_string()), "{specs:?}");
    assert!(specs[0].starts_with("+refs/heads/"), "the default refspec stays first: {specs:?}");
}

#[test]
fn test_init_keeps_the_refspecs_when_run_again() {
    let (repo, _bare) = repo_with_origin();
    repo.init_canvas();
    let again = repo.canvas(&["init"]);
    assert_eq!(again.code, 1, "init still refuses to overwrite: {}", again.stderr);
    assert_eq!(fetch_specs(&repo).len(), 3);
    let reporter = canvas_cli::Reporter::silent();
    let repo_handle = canvas_cli::Repo::open(repo.path(), canvas_app::Services::system().unwrap()).unwrap();
    canvas_cli::init::add_canvas_refspecs(&repo_handle, &reporter).unwrap();
    canvas_cli::init::add_canvas_refspecs(&repo_handle, &reporter).unwrap();
    assert_eq!(fetch_specs(&repo).len(), 3, "calling the step again adds nothing");
}

#[test]
fn test_init_in_a_repository_with_a_model_still_ensures_the_refspecs() {
    let (repo, _bare) = repo_with_origin();
    repo.init_canvas();
    repo.git(&["config", "--unset-all", "remote.origin.fetch", "refs/canvas"]);
    assert_eq!(fetch_specs(&repo).len(), 1);
    let again = repo.canvas(&["init"]);
    assert_eq!(again.code, 1, "the model is still never overwritten: {}", again.stderr);
    let specs = fetch_specs(&repo);
    assert!(specs.contains(&LAYERS_SPEC.to_string()) && specs.contains(&DRAFTS_SPEC.to_string()), "{specs:?}");
}

#[test]
fn test_init_adds_only_the_missing_refspec() {
    let (repo, _bare) = repo_with_origin();
    repo.git(&["config", "--add", "remote.origin.fetch", DRAFTS_SPEC]);
    repo.init_canvas();
    let specs = fetch_specs(&repo);
    assert_eq!(specs.iter().filter(|s| *s == DRAFTS_SPEC).count(), 1, "{specs:?}");
    assert_eq!(specs.iter().filter(|s| *s == LAYERS_SPEC).count(), 1, "{specs:?}");
}

#[test]
fn test_init_without_origin_skips_the_refspecs_with_a_note() {
    let repo = ts_repo();
    let run = repo.canvas(&["init"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stderr.contains("no origin remote"), "{}", run.stderr);
    assert!(
        !repo
            .path()
            .join(".git/config")
            .to_str()
            .is_some_and(|c| std::fs::read_to_string(c).unwrap().contains("canvas"))
    );
}

#[test]
fn test_init_refspecs_fetch_remote_layers_without_clobbering_local_refs() {
    let (repo, bare) = repo_with_origin();
    let head = repo.git(&["rev-parse", "HEAD"]).trim().to_string();
    repo.init_canvas();
    git_in(bare.path(), &["fetch", "-q", repo.path().to_str().unwrap(), "HEAD:refs/canvas/layers/main"]);
    repo.git(&["update-ref", "refs/canvas/layers/main", &head]);
    repo.git(&["fetch", "-q", "origin"]);
    assert_eq!(repo.git(&["rev-parse", "refs/canvas/remotes/origin/layers/main"]).trim(), head);
    assert_eq!(repo.git(&["rev-parse", "refs/canvas/layers/main"]).trim(), head);
    repo.git(&["commit", "-q", "--allow-empty", "-m", "local only"]);
    let local = repo.git(&["rev-parse", "HEAD"]).trim().to_string();
    repo.git(&["update-ref", "refs/canvas/layers/main", &local]);
    repo.git(&["fetch", "-q", "origin"]);
    assert_eq!(
        repo.git(&["rev-parse", "refs/canvas/layers/main"]).trim(),
        local,
        "unpushed local ref survives a fetch"
    );
}
