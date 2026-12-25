mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

use cel_app::{AppConfig, LayerStoreKind, RepoConfig};
use cel_core::{Model, serialize};
use cel_server::{Cli, Error, ModelSource, ServerConfig};
use clap::Parser;
use common::*;
use serde_json::json;

fn write_cel(dir: &Path, model: &Model) {
    let cel = dir.join(".cel");
    if cel.exists() {
        fs::remove_dir_all(&cel).expect("clear");
    }
    for (path, text) in serialize(model).expect("serialize") {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        fs::write(target, text).expect("write");
    }
}

fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
}

fn parse(args: &[&str]) -> Result<ServerConfig, String> {
    let cli =
        Cli::try_parse_from(std::iter::once("cel-server").chain(args.iter().copied())).map_err(|e| e.to_string())?;
    ServerConfig::from_cli(cli, cel_app::StoreEnv::default()).map_err(|e| e.to_string())
}

#[test]
fn test_config_valid_and_invalid_args() {
    let dir = tempfile::tempdir().expect("tempdir");
    let d = dir.path().to_str().expect("utf8");
    let layer = format!("rel={d}");
    let dup_layers = [format!("a={d}"), format!("a={d}")];
    let bad_name = format!("../x={d}");
    let cases: Vec<(&str, Vec<&str>, Result<(), &str>)> = vec![
        ("base only", vec!["--base", d], Ok(())),
        (
            "layer and bind",
            vec![
                "--base",
                d,
                "--layer",
                &layer,
                "--bind",
                "0.0.0.0:9000",
                "--shutdown-timeout",
                "3",
                "--allow-host",
                "box.lan",
            ],
            Ok(()),
        ),
        ("missing base and repo", vec![], Err("--base")),
        ("base and repo", vec!["--base", d, "--repo", d], Err("cannot be used with")),
        ("layer with repo", vec!["--repo", d, "--layer", &layer], Err("cannot be used with")),
        ("repo only", vec!["--repo", d], Ok(())),
        (
            "repo with every option",
            vec![
                "--repo",
                d,
                "--default-branch",
                "trunk",
                "--include-remote",
                "--include-working-tree",
                "--poll-interval",
                "30",
            ],
            Ok(()),
        ),
        ("project only", vec!["--project", d], Ok(())),
        (
            "project with a store and branch",
            vec!["--project", d, "--store", "local-dir:/x", "--branch", "main"],
            Ok(()),
        ),
        ("project with repo options", vec!["--project", d, "--include-remote", "--fetch-interval", "5"], Ok(())),
        ("project and repo", vec!["--project", d, "--repo", d], Err("cannot be used with")),
        ("project and base", vec!["--project", d, "--base", d], Err("cannot be used with")),
        ("layer with project", vec!["--project", d, "--layer", &layer], Err("cannot be used with")),
        ("store with repo", vec!["--repo", d, "--store", "local-dir:/x"], Err("cannot be used with")),
        ("store with base", vec!["--base", d, "--store", "local-dir:/x"], Err("cannot be used with")),
        ("store without a model flag", vec!["--store", "local-dir:/x"], Err("required")),
        ("branch with base", vec!["--base", d, "--branch", "main"], Err("cannot be used with")),
        ("branch with repo", vec!["--repo", d, "--branch", "main"], Err("cannot be used with")),
        ("bad store backend", vec!["--project", d, "--store", "Nope:/x"], Err("--store")),
        ("bad store branch", vec!["--project", d, "--branch", "a b"], Err("--branch")),
        ("project is not a directory", vec!["--project", "/definitely/not/here"], Err("--project")),
        ("fetch interval", vec!["--repo", d, "--fetch-interval", "300"], Ok(())),
        ("fetch interval zero disables", vec!["--repo", d, "--fetch-interval", "0"], Ok(())),
        ("huge fetch interval", vec!["--repo", d, "--fetch-interval", "100000"], Err("--fetch-interval")),
        ("fetch interval without repo", vec!["--base", d, "--fetch-interval", "5"], Err("cannot be used with")),
        ("git layer store", vec!["--repo", d, "--layer-store", "git"], Ok(())),
        ("memory layer store", vec!["--repo", d, "--layer-store", "memory"], Ok(())),
        ("unknown layer store", vec!["--repo", d, "--layer-store", "disk"], Err("unknown layer store")),
        ("layer store without repo", vec!["--base", d, "--layer-store", "git"], Err("cannot be used with")),
        ("repo is not a directory", vec!["--repo", "/definitely/not/here"], Err("is not a directory")),
        ("zero poll interval", vec!["--repo", d, "--poll-interval", "0"], Err("--poll-interval")),
        ("huge poll interval", vec!["--repo", d, "--poll-interval", "100000"], Err("--poll-interval")),
        ("blank default branch", vec!["--repo", d, "--default-branch", " "], Err("default_branch")),
        ("option-like default branch", vec!["--repo", d, "--default-branch=-x"], Err("default_branch")),
        ("poll interval without repo", vec!["--base", d, "--poll-interval", "5"], Err("cannot be used with")),
        ("include remote without repo", vec!["--base", d, "--include-remote"], Err("cannot be used with")),
        ("base is not a directory", vec!["--base", "/definitely/not/here"], Err("not an existing directory")),
        ("layer without equals", vec!["--base", d, "--layer", "rel"], Err("rel")),
        ("layer bad name", vec!["--base", d, "--layer", &bad_name], Err("invalid layer name")),
        ("layer bad source", vec!["--base", d, "--layer", "rel=/nope"], Err("not an existing directory")),
        (
            "duplicate layer",
            vec!["--base", d, "--layer", &dup_layers[0], "--layer", &dup_layers[1]],
            Err("listed more than once"),
        ),
        ("bad bind", vec!["--base", d, "--bind", "not-an-address"], Err("--bind")),
        ("zero timeout", vec!["--base", d, "--shutdown-timeout", "0"], Err("--shutdown-timeout")),
        ("huge timeout", vec!["--base", d, "--shutdown-timeout", "100000"], Err("--shutdown-timeout")),
        ("bad allowed host", vec!["--base", d, "--allow-host", "http://evil/"], Err("--allow-host")),
    ];
    for (name, args, expected) in cases {
        match (parse(&args), expected) {
            (Ok(_), Ok(())) => {}
            (Err(error), Err(fragment)) => assert!(error.contains(fragment), "{name}: {error}"),
            (got, want) => panic!("{name}: got {got:?}, want {want:?}"),
        }
    }
}

#[test]
fn test_config_repo_options_reach_the_repo_config() {
    let dir = tempfile::tempdir().expect("tempdir");
    let d = dir.path().to_str().expect("utf8");
    let config = parse(&["--repo", d]).expect("config");
    let ModelSource::Repo { path, config: repo, .. } = config.source else {
        panic!("--repo gives a repo source");
    };
    assert_eq!(path, dir.path());
    assert_eq!(repo, RepoConfig::default());

    let args = ["--repo", d, "--default-branch", "trunk", "--include-remote", "--include-working-tree"];
    let config = parse(&[&args[..], &["--poll-interval", "30"]].concat()).expect("config");
    let ModelSource::Repo { config: repo, .. } = config.source else {
        panic!("--repo gives a repo source");
    };
    let expected = RepoConfig {
        poll_interval: std::time::Duration::from_secs(30),
        include_remote: true,
        include_working_tree: true,
        default_branch: Some("trunk".to_owned()),
        ..RepoConfig::default()
    };
    assert_eq!(repo, expected);
}

#[test]
fn test_config_store_flags_reach_the_store_choice() {
    let dir = tempfile::tempdir().expect("tempdir");
    let d = dir.path().to_str().expect("utf8");
    let choice = |args: &[&str]| {
        let config = parse(args).expect("config");
        let ModelSource::Repo { store, config, .. } = config.source else {
            panic!("a repo source");
        };
        (store, config)
    };
    let (store, _) = choice(&["--repo", d]);
    assert!(store.in_repo && store.spec.is_none() && store.branch.is_none(), "{store:?}");
    let (store, _) = choice(&["--project", d]);
    assert!(!store.in_repo && store.spec.is_none(), "left to cel.toml and stores.toml: {store:?}");
    let (store, config) = choice(&["--project", d, "--store", "local-dir:/models", "--branch", "feat/x"]);
    assert_eq!(store.spec, Some("local-dir:/models".parse().expect("spec")));
    assert_eq!(store.branch, Some("feat/x".parse().expect("branch")));
    assert_eq!(config.fetch_interval, None, "pulling is off until --fetch-interval says otherwise");
    let (_, config) = choice(&["--project", d, "--fetch-interval", "0"]);
    assert_eq!(config.fetch_interval, None, "0 disables fetching and pulling");
    let (_, config) = choice(&["--project", d, "--fetch-interval", "30"]);
    assert_eq!(config.fetch_interval, Some(std::time::Duration::from_secs(30)));
}

#[test]
fn test_config_a_password_in_the_store_is_refused_without_echoing_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let d = dir.path().to_str().expect("utf8");
    for spec in ["sidecar:https://user:hunter2@host.example/m.git", "sidecar:ssh://git:hunter2@host/m.git"] {
        let error = parse(&["--project", d, "--store", spec]).expect_err("refused");
        assert!(error.contains("--store"), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
    }
}

#[test]
fn test_config_fetch_and_layer_store_options_reach_the_repo_config() {
    let dir = tempfile::tempdir().expect("tempdir");
    let d = dir.path().to_str().expect("utf8");
    let repo_config = |args: &[&str]| {
        let config = parse(&[&["--repo", d][..], args].concat()).expect("config");
        let ModelSource::Repo { config, .. } = config.source else {
            panic!("--repo gives a repo source");
        };
        config
    };
    let defaults = repo_config(&[]);
    assert_eq!((defaults.fetch_interval, defaults.layer_store), (None, LayerStoreKind::Memory));
    assert_eq!(repo_config(&["--fetch-interval", "0"]).fetch_interval, None);
    let set = repo_config(&["--fetch-interval", "300", "--layer-store", "git"]);
    assert_eq!(set.fetch_interval, Some(std::time::Duration::from_secs(300)));
    assert_eq!(set.layer_store, LayerStoreKind::Store);

    let minute = std::time::Duration::from_secs(60);
    assert!(defaults.auto_sync.is_none());
    let sync = repo_config(&["--sync"]);
    assert!(sync.auto_sync.is_some());
    assert_eq!((sync.fetch_interval, sync.layer_store), (Some(minute), LayerStoreKind::Store));
    let own = repo_config(&["--sync", "--fetch-interval", "300", "--layer-store", "memory"]);
    assert_eq!((own.fetch_interval, own.layer_store), (Some(minute * 5), LayerStoreKind::Memory));
    let refused = parse(&["--repo", d, "--sync", "--fetch-interval", "0"]).expect_err("nothing would sync");
    assert!(refused.to_string().contains("fetch interval"), "{refused}");
}

#[test]
fn test_config_git_layer_store_needs_repo_mode_even_without_clap() {
    let dir = tempfile::tempdir().expect("tempdir");
    let d = dir.path().to_str().expect("utf8");
    let mut cli = Cli::try_parse_from(["cel-server", "--base", d]).expect("parses");
    cli.layer_store = Some(LayerStoreKind::Store);
    assert!(matches!(
        ServerConfig::from_cli(cli, cel_app::StoreEnv::default()),
        Err(Error::LayerStoreNeedsRepo(LayerStoreKind::Store))
    ));
}

#[test]
fn test_config_defaults() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = parse(&["--base", dir.path().to_str().expect("utf8")]).expect("config");
    assert_eq!(config.bind.to_string(), cel_server::DEFAULT_BIND);
    assert_eq!(config.shutdown_timeout.as_secs(), cel_server::DEFAULT_SHUTDOWN_TIMEOUT_SECS);
}

#[test]
fn test_config_error_is_typed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let d = dir.path().to_str().expect("utf8");
    let cli =
        Cli::try_parse_from(["cel-server", "--base", d, "--layer", &format!("a={d}"), "--layer", &format!("a={d}")])
            .expect("clap accepts");
    assert!(matches!(ServerConfig::from_cli(cli, cel_app::StoreEnv::default()), Err(Error::Layers(_))));
    let cli = Cli::try_parse_from(["cel-server", "--base", d, "--allow-host", "a/b"]).expect("clap accepts");
    assert!(matches!(ServerConfig::from_cli(cli, cel_app::StoreEnv::default()), Err(Error::AllowedHost(_))));
}

#[tokio::test]
async fn test_git_sources_load_into_a_served_layer() {
    let repo = tempfile::tempdir().expect("tempdir");
    git(repo.path(), &["init", "-q", "-b", "main"]);
    let first = base_model();
    write_cel(repo.path(), &first);
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "base"]);
    let mut second = first.clone();
    let extra = node("cache", None, &["area:core"]);
    second.nodes.insert(extra.id.clone(), extra);
    let link = edge("e2", "api", "cache");
    second.edges.insert(link.id.clone(), link);
    write_cel(repo.path(), &second);
    git(repo.path(), &["add", "-A"]);
    git(repo.path(), &["commit", "-q", "-m", "release"]);

    let r = repo.path().to_str().expect("utf8");
    let config = parse(&["--base", &format!("{r}@HEAD~1"), "--layer", &format!("rel={r}@HEAD")]).expect("config");
    let ModelSource::Fixed { base, layers } = &config.source else {
        panic!("--base gives a fixed source: {config:?}");
    };
    let app = std::sync::Arc::new(cel_app::live_app(base, layers, AppConfig::default()).expect("app"));
    assert_eq!(app.layer("rel").expect("layer").change_count, 2);

    let served = serve(app).await;
    let page = reqwest::get(served.url("/")).await.expect("page").text().await.expect("text");
    assert!(page.contains("includes(&quot;rel&quot;)"), "{page}");

    let mut sse = SseReader::open(&served, json!({"layers": ["rel"], "focus": ""})).await;
    let edges = sse.until(r#"<g id="edges">"#).await;
    assert!(edges.contains(r#"id="e-e2" class="edge status-added""#), "{edges}");
    let nodes = sse.until(r#"<g id="nodes">"#).await;
    assert!(has_classes(&nodes, "n-cache", &["node", "status-added", "area-core"]), "{nodes}");
    assert!(has_classes(&nodes, "n-db", &["node", "status-unchanged"]), "{nodes}");
}

#[test]
fn test_config_store_and_branch_need_a_project_even_without_clap() {
    let dir = tempfile::tempdir().expect("tempdir");
    let d = dir.path().to_str().expect("utf8");
    type Row<'a> = (&'a str, &'a [&'a str], fn(&mut Cli));
    let table: [Row<'_>; 4] = [
        ("--store with --base", &["--base", d], |cli| cli.store = Some("sidecar:x".to_owned())),
        ("--store with --repo", &["--repo", d], |cli| cli.store = Some("sidecar:x".to_owned())),
        ("--branch with --base", &["--base", d], |cli| cli.branch = Some("main".to_owned())),
        ("--branch with --repo", &["--repo", d], |cli| cli.branch = Some("main".to_owned())),
    ];
    for (name, args, set) in table {
        let mut cli = Cli::try_parse_from(std::iter::once("cel-server").chain(args.iter().copied())).expect("parses");
        set(&mut cli);
        let refused = ServerConfig::from_cli(cli, cel_app::StoreEnv::default());
        let expected_store = name.starts_with("--store");
        assert!(
            matches!(
                (&refused, expected_store),
                (Err(Error::StoreNeedsProject), true) | (Err(Error::BranchNeedsProject), false)
            ),
            "{name}: {refused:?}"
        );
    }
    assert!(parse(&["--repo", d, "--branch", "main"]).is_err(), "clap refuses --branch with --repo");
}

#[test]
fn test_registry_flag_takes_no_value_or_a_file() {
    let env = cel_app::StoreEnv { config_home: Some("/cfg".into()), ..cel_app::StoreEnv::default() };
    for args in [["--registry"].as_slice(), ["--registry", "/elsewhere/projects.toml"].as_slice()] {
        let cli = Cli::try_parse_from(std::iter::once("cel-server").chain(args.iter().copied())).expect("parses");
        ServerConfig::from_cli(cli, env.clone()).unwrap_or_else(|e| panic!("{args:?}: {e}"));
    }
}
