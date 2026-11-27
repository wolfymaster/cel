mod common;

use common::{canvas_in, ts_repo};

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
    repo.write("canvas.toml", "[store]\nspec = \"local-dir:models\"\n");
    repo.commit("choose a store");

    let init = canvas_in(repo.path(), &["init"]);
    assert_eq!(init.code, 0, "{}", init.stderr);
    assert!(!repo.path().join(".canvas").exists());
    assert!(repo.path().join("models/canvas-store.json").is_file(), "a committed location is inside the project");
    let check = canvas_in(repo.path(), &["check"]);
    assert_eq!(check.code, 0, "{}{}", check.stdout, check.stderr);

    let forced = canvas_in(repo.path(), &["--repo", repo.path().to_str().expect("utf8"), "check"]);
    assert_eq!(forced.code, 2, "--repo forces the in-repo model, which does not exist: {}", forced.stderr);
}

#[test]
fn test_committed_config_refuses_a_directory_outside_the_project() {
    let repo = ts_repo();
    let outside = tempfile::tempdir().expect("temp dir");
    repo.write("canvas.toml", &format!("[store]\nspec = \"local-dir:{}\"\n", outside.path().display()));
    repo.commit("choose a store");

    let run = canvas_in(repo.path(), &["check"]);
    assert_eq!(run.code, 2, "{}{}", run.stdout, run.stderr);
    assert!(run.stderr.contains("canvas.toml") && run.stderr.contains("stores.toml"), "{}", run.stderr);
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

#[test]
fn test_default_path_without_flags_or_config_keeps_the_model_in_the_worktree() {
    let repo = ts_repo();
    let home = tempfile::tempdir().expect("temp dir");

    let init = common::canvas_with_home(repo.path(), home.path(), &["init"]);
    assert_eq!(init.code, 0, "{}", init.stderr);
    assert_eq!(init.stdout, ".canvas/canvas.json\n.canvas/guide.md\n");
    assert!(repo.path().join(".canvas/canvas.json").is_file());
    let check = common::canvas_with_home(repo.path(), home.path(), &["check"]);
    assert_eq!(check.code, 0, "{}{}", check.stdout, check.stderr);
    assert_eq!(std::fs::read_dir(home.path()).expect("home").count(), 0, "nothing is created under HOME");

    let opened = canvas_cli::Repo::open_resolved(
        repo.path(),
        None,
        None,
        &canvas_app::StoreEnv::default(),
        canvas_app::Services::system().expect("services"),
    )
    .expect("open");
    let base = opened.working_model().expect("read").expect("the model init wrote");
    assert!(base.meta.is_none(), "the in-repo store keeps no metadata");
    let old = canvas_core::deserialize_canvas(&base.files).expect("load").canvas.model;
    let mut new = old.clone();
    let id = canvas_core::Id::new("added").expect("id");
    new.nodes.insert(
        id.clone(),
        canvas_core::Node {
            id,
            kind: canvas_core::Kind::new("module").expect("kind"),
            name: "added".to_owned(),
            parent_id: None,
            tags: Vec::new(),
            contract: String::new(),
            code_refs: Vec::new(),
            notes: String::new(),
            props: Default::default(),
        },
    );
    let written = opened.write_canvas(&base, &old, &new).expect("write");
    assert_eq!(written.touched, [".canvas/nodes/added.json"]);
    assert!(repo.path().join(".canvas/nodes/added.json").is_file());
}
