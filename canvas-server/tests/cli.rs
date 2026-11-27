mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

use canvas_app::{AppConfig, LayerStoreKind, RepoConfig};
use canvas_core::{Model, serialize};
use canvas_server::{Cli, ConfigError, ModelSource, ServerConfig};
use clap::Parser;
use common::*;
use serde_json::json;

fn write_canvas(dir: &Path, model: &Model) {
    let canvas = dir.join(".canvas");
    if canvas.exists() {
        fs::remove_dir_all(&canvas).expect("clear");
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
        Cli::try_parse_from(std::iter::once("canvas-server").chain(args.iter().copied())).map_err(|e| e.to_string())?;
    ServerConfig::try_from(cli).map_err(|e| e.to_string())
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
    let ModelSource::Repo { path, config: repo } = config.source else {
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
}

#[test]
fn test_config_git_layer_store_needs_repo_mode_even_without_clap() {
    let dir = tempfile::tempdir().expect("tempdir");
    let d = dir.path().to_str().expect("utf8");
    let mut cli = Cli::try_parse_from(["canvas-server", "--base", d]).expect("parses");
    cli.layer_store = Some(LayerStoreKind::Store);
    assert!(matches!(ServerConfig::try_from(cli), Err(ConfigError::LayerStoreNeedsRepo(LayerStoreKind::Store))));
}

#[test]
fn test_config_defaults() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = parse(&["--base", dir.path().to_str().expect("utf8")]).expect("config");
    assert_eq!(config.bind.to_string(), canvas_server::DEFAULT_BIND);
    assert_eq!(config.shutdown_timeout.as_secs(), canvas_server::DEFAULT_SHUTDOWN_TIMEOUT_SECS);
}

#[test]
fn test_config_error_is_typed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let d = dir.path().to_str().expect("utf8");
    let cli =
        Cli::try_parse_from(["canvas-server", "--base", d, "--layer", &format!("a={d}"), "--layer", &format!("a={d}")])
            .expect("clap accepts");
    assert!(matches!(ServerConfig::try_from(cli), Err(ConfigError::Layers(_))));
    let cli = Cli::try_parse_from(["canvas-server", "--base", d, "--allow-host", "a/b"]).expect("clap accepts");
    assert!(matches!(ServerConfig::try_from(cli), Err(ConfigError::AllowedHost(_))));
}

#[tokio::test]
async fn test_git_sources_load_into_a_served_layer() {
    let repo = tempfile::tempdir().expect("tempdir");
    git(repo.path(), &["init", "-q", "-b", "main"]);
    let first = base_model();
    write_canvas(repo.path(), &first);
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "base"]);
    let mut second = first.clone();
    let extra = node("cache", None, &["area:core"]);
    second.nodes.insert(extra.id.clone(), extra);
    let link = edge("e2", "api", "cache");
    second.edges.insert(link.id.clone(), link);
    write_canvas(repo.path(), &second);
    git(repo.path(), &["add", "-A"]);
    git(repo.path(), &["commit", "-q", "-m", "release"]);

    let r = repo.path().to_str().expect("utf8");
    let config = parse(&["--base", &format!("{r}@HEAD~1"), "--layer", &format!("rel={r}@HEAD")]).expect("config");
    let ModelSource::Fixed { base, layers } = &config.source else {
        panic!("--base gives a fixed source: {config:?}");
    };
    let app = std::sync::Arc::new(canvas_app::live_app(base, layers, AppConfig::default()).expect("app"));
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
