//! The git-held stores through the command line: the model never touches the project's worktree,
//! lives where the backend says, and `check` warns when it describes other code than HEAD.

mod common;

use std::path::Path;

use canvas_app::{StoreEnv, StoreSpec};
use canvas_cli::Repo;
use canvas_core::{Id, Kind, Node, deserialize_canvas};
use common::{Fixture, canvas_in, canvas_with_home, ts_repo};

fn bare_remote() -> tempfile::TempDir {
    let remote = tempfile::tempdir().expect("temp dir");
    Fixture::git_at(remote.path(), &["init", "-q", "--bare", "-b", "main"]);
    remote
}

/// One backend under test: its `--store` value, the repository its model refs live in, and the
/// ref that holds the base model there.
/// Where a backend's model refs are, given the project directory and the data home of the run.
type ModelsRepo = fn(&Path, &Path) -> std::path::PathBuf;

struct Backend {
    name: &'static str,
    spec: String,
    models_repo: ModelsRepo,
    model_ref: &'static str,
}

fn backends(remote: &Path) -> Vec<Backend> {
    vec![
        Backend {
            name: "hidden-refs",
            spec: "hidden-refs:".to_owned(),
            models_repo: |project, _home| project.to_path_buf(),
            model_ref: "refs/canvas/models/main",
        },
        Backend {
            name: "sidecar",
            spec: format!("sidecar:{}", remote.display()),
            models_repo: |_project, home| {
                let sidecars = home.join("canvas/sidecars");
                let mut dirs: Vec<_> =
                    std::fs::read_dir(&sidecars).expect("the clone is derived under the data home").collect();
                assert_eq!(dirs.len(), 1, "one clone for one project and sidecar");
                dirs.remove(0).expect("entry").path()
            },
            model_ref: "refs/heads/main",
        },
    ]
}

#[test]
fn test_init_and_check_keep_the_worktree_clean_and_the_model_in_the_backend() {
    let remote = bare_remote();
    for backend in backends(remote.path()) {
        let repo = ts_repo();
        let home = tempfile::tempdir().expect("temp dir");
        let project = repo.path().to_str().expect("utf8");
        let elsewhere = tempfile::tempdir().expect("temp dir");
        let run = |args: &[&str]| {
            let mut full = vec!["--project", project, "--store", backend.spec.as_str()];
            full.extend_from_slice(args);
            canvas_with_home(elsewhere.path(), home.path(), &full)
        };

        let init = run(&["init"]);
        assert_eq!(init.code, 0, "{}: {}", backend.name, init.stderr);
        let check = run(&["check"]);
        assert_eq!(check.code, 0, "{}: {}{}", backend.name, check.stdout, check.stderr);
        assert!(
            !check.stdout.contains("stale-model"),
            "{}: a fresh model is not stale: {}",
            backend.name,
            check.stdout
        );

        assert_eq!(repo.git(&["status", "--porcelain"]), "", "{}: nothing in the worktree", backend.name);
        assert!(!repo.path().join(".canvas").exists(), "{}", backend.name);
        let models = (backend.models_repo)(repo.path(), home.path());
        let listing = Fixture::git_at(&models, &["ls-tree", "-r", "--name-only", backend.model_ref]);
        assert!(listing.contains(".canvas/canvas.json"), "{}: {listing}", backend.name);

        let again = run(&["init"]);
        assert_eq!(again.code, 1, "{}: init never overwrites a stored model: {}", backend.name, again.stderr);
    }
}

#[test]
fn test_check_warns_when_the_model_describes_older_code() {
    let remote = bare_remote();
    for backend in backends(remote.path()) {
        let repo = ts_repo();
        let home = tempfile::tempdir().expect("temp dir");
        let project = repo.path().to_str().expect("utf8");
        let run = |args: &[&str]| {
            let mut full = vec!["--project", project, "--store", backend.spec.as_str()];
            full.extend_from_slice(args);
            canvas_with_home(repo.path(), home.path(), &full)
        };
        assert_eq!(run(&["init"]).code, 0, "{}", backend.name);
        let described = repo.git(&["rev-parse", "HEAD"]).trim().to_owned();
        repo.write("src/b.ts", "export const b = 2;\n");
        let head = repo.commit("more code");

        let check = run(&["check"]);
        assert_eq!(check.code, 0, "a stale model is a warning, not an error: {}{}", check.stdout, check.stderr);
        let want = format!("model describes {}, code is at {} (1 commits later)", &described[..8], &head[..8]);
        assert!(check.stdout.contains(&want), "{}: {}", backend.name, check.stdout);
        assert!(check.stdout.contains("stale-model"), "{}", check.stdout);
    }
}

#[test]
fn test_diff_and_the_model_refs_read_stored_models_unchanged() {
    let repo = ts_repo();
    let project = repo.path().to_str().expect("utf8");
    let init = canvas_in(repo.path(), &["--project", project, "--store", "hidden-refs:", "init"]);
    assert_eq!(init.code, 0, "{}", init.stderr);

    let stored = canvas_in(repo.path(), &["--project", project, "--store", "hidden-refs:", "diff", "main", "main"]);
    assert_eq!(stored.code, 0, "{}", stored.stderr);
    let by_ref =
        canvas_in(repo.path(), &["--repo", project, "diff", "refs/canvas/models/main", "refs/canvas/models/main"]);
    assert_eq!(by_ref.code, 0, "the in-repo reader takes the model ref as a revision: {}", by_ref.stderr);
    let counts = |text: &str| text.split(" (").next().unwrap_or("").to_owned();
    assert_eq!(counts(&stored.stdout), counts(&by_ref.stdout));
}

#[test]
fn test_canvas_cli_branch_without_a_model_reads_the_default_and_first_write_creates_it() {
    let repo = ts_repo();
    let project = repo.path().to_str().expect("utf8");
    let init = canvas_in(repo.path(), &["--project", project, "--store", "hidden-refs:", "init"]);
    assert_eq!(init.code, 0, "{}", init.stderr);
    repo.git(&["switch", "-q", "-c", "feature/x"]);

    let check = canvas_in(repo.path(), &["--project", project, "--store", "hidden-refs:", "check"]);
    assert_eq!(check.code, 0, "{}{}", check.stdout, check.stderr);
    let before = repo.git(&["for-each-ref", "--format=%(refname)", "refs/canvas"]);
    assert_eq!(before.trim(), "refs/canvas/models/main", "reading creates nothing");

    let spec: StoreSpec = "hidden-refs".parse().expect("spec");
    let opened = Repo::open_resolved(
        repo.path(),
        Some(&spec),
        None,
        &StoreEnv::default(),
        canvas_app::Services::system().unwrap(),
    )
    .expect("open");
    let base = opened.working_model().expect("read").expect("the default branch's model");
    let old = deserialize_canvas(&base.files).expect("load").canvas.model;
    let mut new = old.clone();
    let id = Id::new("added").expect("id");
    let added = Node {
        id: id.clone(),
        kind: Kind::new("module").expect("kind"),
        name: "added".to_owned(),
        parent_id: None,
        tags: Vec::new(),
        contract: String::new(),
        code_refs: Vec::new(),
        notes: String::new(),
        props: Default::default(),
    };
    new.nodes.insert(id, added);
    let touched = opened.write_canvas(&base, &old, &new).expect("write").touched;
    assert_eq!(touched, [".canvas/nodes/added.json"]);

    let after = repo.git(&["for-each-ref", "--format=%(refname)", "refs/canvas"]);
    assert_eq!(after.trim(), "refs/canvas/models/feature/x\nrefs/canvas/models/main");
    let on_main = repo.git(&["ls-tree", "-r", "--name-only", "refs/canvas/models/main"]);
    assert!(!on_main.contains("added.json"), "the base model is untouched: {on_main}");
    let on_feature = repo.git(&["ls-tree", "-r", "--name-only", "refs/canvas/models/feature/x"]);
    assert!(on_feature.contains(".canvas/nodes/added.json"), "{on_feature}");
}

#[test]
fn test_canvas_cli_detached_head_needs_branch_for_every_store_but_in_repo() {
    let repo = ts_repo();
    let store = tempfile::tempdir().expect("temp dir");
    let spec = format!("local-dir:{}", store.path().display());
    let project = repo.path().to_str().expect("utf8");
    let init = canvas_in(repo.path(), &["--project", project, "--store", &spec, "init"]);
    assert_eq!(init.code, 0, "{}", init.stderr);
    repo.git(&["checkout", "-q", "--detach"]);

    let without = canvas_in(repo.path(), &["--project", project, "--store", &spec, "check"]);
    assert_eq!(without.code, 2, "{}{}", without.stdout, without.stderr);
    assert!(without.stderr.contains("detached") && without.stderr.contains("--branch"), "{}", without.stderr);

    let with = canvas_in(repo.path(), &["--project", project, "--store", &spec, "--branch", "main", "check"]);
    assert_eq!(with.code, 0, "{}{}", with.stdout, with.stderr);

    let bad = canvas_in(repo.path(), &["--project", project, "--store", &spec, "--branch", "bad name", "check"]);
    assert_eq!(bad.code, 2, "{}", bad.stderr);

    let in_repo = canvas_in(repo.path(), &["--repo", project, "init"]);
    assert_eq!(in_repo.code, 0, "the in-repo store keeps working on a detached HEAD: {}", in_repo.stderr);
}

#[test]
fn test_branch_flag_conflicts_with_repo() {
    let repo = ts_repo();
    let path = repo.path().to_str().expect("utf8");
    let run = canvas_in(repo.path(), &["--repo", path, "--branch", "main", "scan"]);
    assert_eq!(run.code, 2, "{}", run.stderr);
}

#[test]
fn test_check_judges_a_branch_flag_by_that_branchs_head() {
    let repo = ts_repo();
    let project = repo.path().to_str().expect("utf8");
    repo.git(&["branch", "feature", "HEAD"]);
    repo.write("src/b.ts", "export const b = 2;\n");
    let main_head = repo.commit("more code");
    let feature_head = repo.git(&["rev-parse", "feature"]).trim().to_owned();
    let args = |tail: &[&'static str]| {
        let mut full = vec!["--project", project, "--store", "hidden-refs:", "--branch", "feature"];
        full.extend_from_slice(tail);
        full
    };

    let init = canvas_in(repo.path(), &args(&["init"]));
    assert_eq!(init.code, 0, "{}", init.stderr);
    let trailers = repo.git(&["log", "-1", "--format=%B", "refs/canvas/models/feature"]);
    assert!(trailers.contains(&format!("Canvas-Describes: {feature_head}")), "{trailers}");
    assert!(!trailers.contains(&main_head), "{trailers}");
    let check = canvas_in(repo.path(), &args(&["check"]));
    assert_eq!(check.code, 0, "{}{}", check.stdout, check.stderr);
    assert!(!check.stdout.contains("stale-model"), "the model is current for the branch it names: {}", check.stdout);

    let missing =
        canvas_in(repo.path(), &["--project", project, "--store", "hidden-refs:", "--branch", "nowhere", "init"]);
    assert_eq!(missing.code, 2, "{}", missing.stderr);
}

#[test]
fn test_check_says_when_a_shallow_clone_cannot_judge_freshness() {
    let source = ts_repo();
    let parent = tempfile::tempdir().expect("temp dir");
    let target = parent.path().join("shallow");
    let url = format!("file://{}", source.path().display());
    Fixture::git_at(parent.path(), &["clone", "-q", "--depth", "1", &url, target.to_str().expect("utf8")]);
    let project = target.to_str().expect("utf8");
    let run = |tail: &[&str]| {
        let mut full = vec!["--project", project, "--store", "hidden-refs:"];
        full.extend_from_slice(tail);
        canvas_in(&target, &full)
    };
    assert_eq!(run(&["init"]).code, 0);
    Fixture::git_at(&target, &["commit", "-q", "--allow-empty", "-m", "later"]);
    let check = run(&["check"]);
    assert_eq!(check.code, 0, "{}{}", check.stdout, check.stderr);
    assert!(check.stdout.contains("shallow clone"), "{}", check.stdout);
}
