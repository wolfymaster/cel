mod common;

use std::path::Path;

use cel_app::{ProjectEntry, ProjectRegistry, StoreEnv};
use common::{Fixture, Run, cel_with_home, ts_repo};
use tempfile::TempDir;

/// Runs `cel` in `repo` with `home` as the user's config directory: every test owns its registry.
fn cel(repo: &Fixture, home: &TempDir, args: &[&str]) -> Run {
    cel_with_home(repo.path(), home.path(), args)
}

fn registry(home: &TempDir) -> ProjectRegistry {
    ProjectRegistry::load(&home.path().join("cel/projects.toml")).expect("registry")
}

fn canonical(path: &Path) -> std::path::PathBuf {
    path.canonicalize().expect("canonical")
}

#[test]
fn test_init_registers_the_project_and_rerunning_changes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let repo = ts_repo();
    let run = cel(&repo, &home, &["init"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(run.stdout, ".cel/cel.json\n.cel/guide.md\n", "stdout stays the list of files written");
    assert!(run.stderr.contains("registered project widgets"), "{}", run.stderr);
    assert!(run.stderr.contains("http://127.0.0.1:7878/p/widgets/mcp"), "{}", run.stderr);
    let entries = registry(&home);
    assert_eq!(
        entries.entries(),
        [ProjectEntry { name: "widgets".into(), path: canonical(repo.path()), repo: None, store: None, push: None }],
        "the manifest's project name and the repository's real path"
    );

    let again = cel(&repo, &home, &["init"]);
    assert_eq!(again.code, 1, "init still never overwrites the model");
    assert!(again.stderr.contains("already registered project widgets"), "{}", again.stderr);
    assert_eq!(registry(&home), entries);
}

#[test]
fn test_a_project_that_predates_the_registry_registers_when_init_is_run_again() {
    let home = tempfile::tempdir().unwrap();
    let repo = ts_repo();
    let run = cel(&repo, &home, &["init", "--no-register"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(registry(&home).entries().is_empty());

    let legacy = cel(&repo, &home, &["init"]);
    assert_eq!(legacy.code, 1, "the model exists, so init reports it");
    assert!(legacy.stderr.contains("registered project widgets"), "{}", legacy.stderr);
    assert_eq!(registry(&home).entries().len(), 1);
}

#[test]
fn test_a_taken_name_is_an_error_without_a_terminal_and_a_name_flag_resolves_it() {
    let home = tempfile::tempdir().unwrap();
    let (first, second) = (ts_repo(), ts_repo());
    assert_eq!(cel(&first, &home, &["init"]).code, 0);

    let clash = cel(&second, &home, &["init"]);
    assert_eq!(clash.code, 1);
    assert!(clash.stderr.contains("already used by"), "{}", clash.stderr);
    assert!(clash.stderr.contains("--name") && clash.stderr.contains("--no-register"), "{}", clash.stderr);
    assert!(second.path().join(".cel/cel.json").exists(), "the model was still written");
    assert_eq!(registry(&home).entries().len(), 1);

    let explicit = cel(&second, &home, &["init", "--name", "widgets"]);
    assert_eq!(explicit.code, 1, "an explicit name that is taken is refused, not asked about");
    assert!(explicit.stderr.contains("already used by"), "{}", explicit.stderr);

    let renamed = cel(&second, &home, &["init", "--name", "widgets-two"]);
    assert!(renamed.stderr.contains("registered project widgets-two"), "{}", renamed.stderr);
    let names: Vec<_> = registry(&home).entries().iter().map(|e| e.name.clone()).collect();
    assert_eq!(names, ["widgets", "widgets-two"]);

    let invalid = cel(&second, &home, &["init", "--name", "../x"]);
    assert_eq!(invalid.code, 2);
    assert!(invalid.stderr.contains("invalid project name"), "{}", invalid.stderr);
}

#[test]
fn test_without_a_config_directory_init_still_works_and_says_so() {
    let repo = ts_repo();
    let home = tempfile::tempdir().unwrap();
    let relative = ["XDG_CONFIG_HOME", "HOME"];
    let run = common::cel_with_env(repo.path(), home.path(), &[(relative[0], "rel"), (relative[1], "rel")], &["init"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stderr.contains("project not registered"), "{}", run.stderr);
}

#[test]
fn test_projects_add_show_list_and_remove() {
    let home = tempfile::tempdir().unwrap();
    let repo = ts_repo();
    let added = cel(&repo, &home, &["projects", "add"]);
    assert_eq!(added.code, 0, "{}", added.stderr);
    let name = added.stdout.trim().to_owned();
    assert!(!name.is_empty());
    assert_eq!(cel(&repo, &home, &["projects", "add"]).stdout.trim(), name, "adding again is harmless");

    let list = cel(&repo, &home, &["projects", "list"]);
    assert_eq!(list.stdout, format!("{name}  {}\n", canonical(repo.path()).display()));
    let json = cel(&repo, &home, &["projects", "list", "--format", "json"]).json();
    assert_eq!(json["projects"][0]["mcp_url"], format!("http://127.0.0.1:7878/p/{name}/mcp"));

    let show = cel(&repo, &home, &["projects", "show"]);
    assert!(show.stdout.contains(&format!("mcp:  http://127.0.0.1:7878/p/{name}/mcp")), "{}", show.stdout);
    let by_name = cel(&repo, &home, &["projects", "show", &name, "--format", "json"]).json();
    assert_eq!(by_name["name"], name.as_str());

    let renamed = cel(&repo, &home, &["projects", "add", "--name", "shop"]);
    assert_eq!(renamed.stdout.trim(), "shop", "an explicit name renames the registered path");
    assert_eq!(registry(&home).entries().len(), 1);

    assert_eq!(cel(&repo, &home, &["projects", "remove", "shop"]).stdout, "removed shop\n");
    let gone = cel(&repo, &home, &["projects", "remove", "shop"]);
    assert_eq!(gone.code, 1);
    assert!(gone.stderr.contains("no project named"), "{}", gone.stderr);
    let none = cel(&repo, &home, &["projects", "show"]);
    assert_eq!(none.code, 1);
    assert!(cel(&repo, &home, &["projects", "list"]).stdout.is_empty());
}

#[test]
fn test_narration_defaults_to_the_registered_projects_endpoint() {
    let home = tempfile::tempdir().unwrap();
    let env = StoreEnv { config_home: Some(home.path().to_owned()), ..StoreEnv::default() };
    let repo = ts_repo();
    let inside = repo.path().join("src");
    assert_eq!(
        cel_cli::projects::default_server_url(&env, &inside).unwrap(),
        cel_cli::narrate::DEFAULT_SERVER_URL,
        "an unregistered project talks to the single-project endpoint"
    );
    assert_eq!(cel(&repo, &home, &["init", "--name", "shop"]).code, 0);
    assert_eq!(
        cel_cli::projects::default_server_url(&env, &inside).unwrap(),
        "http://127.0.0.1:7878/p/shop/mcp",
        "a directory inside the repository finds its project"
    );
}

#[test]
fn test_serve_all_refuses_a_repository_option() {
    let home = tempfile::tempdir().unwrap();
    let repo = ts_repo();
    let run = common::cel_with_env(repo.path(), home.path(), &[], &["--repo", ".", "serve", "--all"]);
    assert_eq!(run.code, 2);
    assert!(run.stderr.contains("serve --all serves the registry"), "{}", run.stderr);
}
