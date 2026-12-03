mod common;

use common::{cel_in, ts_repo};

#[test]
fn test_store_flag_keeps_the_model_out_of_the_worktree() {
    let repo = ts_repo();
    let store = tempfile::tempdir().expect("temp dir");
    let spec = format!("local-dir:{}", store.path().display());
    let project = repo.path().to_str().expect("utf8");
    let elsewhere = tempfile::tempdir().expect("temp dir");

    let init = cel_in(elsewhere.path(), &["--project", project, "--store", &spec, "init"]);
    assert_eq!(init.code, 0, "{}", init.stderr);
    assert_eq!(init.stdout, ".cel/cel.json\n.cel/guide.md\n");
    let check = cel_in(elsewhere.path(), &["--project", project, "--store", &spec, "check"]);
    assert_eq!(check.code, 0, "{}{}", check.stdout, check.stderr);

    assert!(!repo.path().join(".cel").exists(), "the model must not be written into the project");
    assert_eq!(repo.git(&["status", "--porcelain"]), "", "nothing changes in the worktree");
    assert!(store.path().join("cel-store.json").is_file());
    assert!(store.path().join("branches/main/current.json").is_file());

    let again = cel_in(elsewhere.path(), &["--project", project, "--store", &spec, "init"]);
    assert_eq!(again.code, 1, "init never overwrites a stored model: {}", again.stderr);
}

#[test]
fn test_committed_config_chooses_the_store_without_flags() {
    let repo = ts_repo();
    repo.write("cel.toml", "[store]\nspec = \"local-dir:models\"\n");
    repo.commit("choose a store");

    let init = cel_in(repo.path(), &["init"]);
    assert_eq!(init.code, 0, "{}", init.stderr);
    assert!(!repo.path().join(".cel").exists());
    assert!(repo.path().join("models/cel-store.json").is_file(), "a committed location is inside the project");
    let check = cel_in(repo.path(), &["check"]);
    assert_eq!(check.code, 0, "{}{}", check.stdout, check.stderr);

    let forced = cel_in(repo.path(), &["--repo", repo.path().to_str().expect("utf8"), "check"]);
    assert_eq!(forced.code, 2, "--repo forces the in-repo model, which does not exist: {}", forced.stderr);
}

#[test]
fn test_committed_config_refuses_a_directory_outside_the_project() {
    let repo = ts_repo();
    let outside = tempfile::tempdir().expect("temp dir");
    repo.write("cel.toml", &format!("[store]\nspec = \"local-dir:{}\"\n", outside.path().display()));
    repo.commit("choose a store");

    let run = cel_in(repo.path(), &["check"]);
    assert_eq!(run.code, 2, "{}{}", run.stdout, run.stderr);
    assert!(run.stderr.contains("cel.toml") && run.stderr.contains("stores.toml"), "{}", run.stderr);
}

#[test]
fn test_repo_flag_conflicts_with_project_and_store() {
    let repo = ts_repo();
    let path = repo.path().to_str().expect("utf8");
    for extra in [["--project", path], ["--store", "in-repo"]] {
        let run = cel_in(repo.path(), &["--repo", path, extra[0], extra[1], "scan"]);
        assert_eq!(run.code, 2, "{extra:?}: {}", run.stderr);
    }
}

#[test]
fn test_unknown_backend_and_secrets_are_refused_with_a_clear_message() {
    let repo = ts_repo();
    let unknown = cel_in(repo.path(), &["--store", "s3:bucket", "scan"]);
    assert_eq!(unknown.code, 2);
    assert!(unknown.stderr.contains("in-repo, local-dir"), "{}", unknown.stderr);
    let secret = cel_in(repo.path(), &["--store", "local-dir:https://u:pw@h/x", "scan"]);
    assert_eq!(secret.code, 2);
    assert!(secret.stderr.contains("password"), "{}", secret.stderr);
    assert!(!secret.stderr.contains("pw@"), "{}", secret.stderr);
}

#[test]
fn test_default_path_without_flags_or_config_keeps_the_model_in_the_worktree() {
    let repo = ts_repo();
    let home = tempfile::tempdir().expect("temp dir");

    let init = common::cel_with_home(repo.path(), home.path(), &["init", "--no-register"]);
    assert_eq!(init.code, 0, "{}", init.stderr);
    assert_eq!(init.stdout, ".cel/cel.json\n.cel/guide.md\n");
    assert!(repo.path().join(".cel/cel.json").is_file());
    let check = common::cel_with_home(repo.path(), home.path(), &["check"]);
    assert_eq!(check.code, 0, "{}{}", check.stdout, check.stderr);
    assert_eq!(std::fs::read_dir(home.path()).expect("home").count(), 0, "nothing is created under HOME");

    let opened = cel_cli::Repo::open_resolved(
        repo.path(),
        None,
        None,
        &cel_app::StoreEnv::default(),
        cel_app::Services::system().expect("services"),
    )
    .expect("open");
    let base = opened.working_model().expect("read").expect("the model init wrote");
    assert!(base.meta.is_none(), "the in-repo store keeps no metadata");
    let old = cel_core::deserialize_cel(&base.files).expect("load").cel.model;
    let mut new = old.clone();
    let id = cel_core::Id::new("added").expect("id");
    new.nodes.insert(
        id.clone(),
        cel_core::Node {
            id,
            kind: cel_core::Kind::new("module").expect("kind"),
            name: "added".to_owned(),
            parent_id: None,
            tags: Vec::new(),
            contract: String::new(),
            code_refs: Vec::new(),
            notes: String::new(),
            props: Default::default(),
        },
    );
    let written = opened.write_cel(&base, &old, &new).expect("write");
    assert_eq!(written.touched, [".cel/nodes/added.json"]);
    assert!(repo.path().join(".cel/nodes/added.json").is_file());
}
