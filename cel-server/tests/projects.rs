//! A server hosting several projects: routing under `/p/<name>/`, the registry followed live, a
//! project that cannot start, and the Projects page.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use cel_app::{ProjectEntry, ProjectRegistry, StoreEnv};
use cel_core::{
    Cel, Conventions, ExtractSettings, Manifest, Plan, PlanNodeId, PlanOp, Project, Vocabulary, serialize_cel,
};
use cel_server::{Cli, ModelSource, ServerConfig};
use clap::Parser;
use common::*;
use serde_json::Value;

const POLL: Duration = Duration::from_millis(100);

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

/// A repository with a committed base model, at `dir`.
fn init_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir");
    git(dir, &["init", "-q", "-b", "main"]);
    let project = Project { name: "demo".to_owned(), description: String::new(), default_branch: None };
    let manifest = Manifest::new(project, Vocabulary::default(), Conventions::default(), ExtractSettings::default())
        .expect("manifest");
    let files =
        serialize_cel(&Cel { model: base_model(), manifest: Some(manifest), guide: None, rules: Default::default() })
            .expect("serialize");
    for (path, text) in files {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        fs::write(target, text).expect("write");
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "base"]);
}

/// A plan with one step blocked on `question`, written where the server keeps the repository's plans.
fn write_blocked_plan(repo: &Path, name: &str, question: &str) {
    let id = |raw: &str| PlanNodeId::new(raw).expect("id");
    let plan = Plan::new(name, "Plan")
        .expect("plan")
        .apply(&[
            PlanOp::AddNode { id: id("step"), title: "Step".into(), notes: String::new() },
            PlanOp::RemoveEdge { from: id("start"), to: id("complete") },
            PlanOp::AddEdge { from: id("start"), to: id("step") },
            PlanOp::AddEdge { from: id("step"), to: id("complete") },
            PlanOp::SetStatus { id: id("step"), status: cel_core::PlanStatus::InProgress },
            PlanOp::Block { id: id("step"), question: question.to_owned() },
        ])
        .expect("blocked plan");
    let dir = repo.join(".git/cel/plans");
    fs::create_dir_all(&dir).expect("mkdir");
    fs::write(dir.join(format!("{name}.json")), serde_json::to_string_pretty(&plan).expect("json")).expect("write");
}

fn register(file: &Path, projects: &[(&str, &Path)]) {
    let mut registry = ProjectRegistry::default();
    for (name, path) in projects {
        registry
            .add(ProjectEntry {
                name: (*name).to_owned(),
                path: path.to_path_buf(),
                repo: None,
                store: None,
                push: None,
            })
            .expect("add");
    }
    registry.save(file).expect("save");
}

/// A server over the registry at `file`, polling it every 100 ms and retrying failed projects every 300 ms.
async fn serve_registry(file: &Path) -> Served {
    let cli = Cli::try_parse_from([
        "cel-server",
        "--bind",
        "127.0.0.1:0",
        "--poll-interval",
        "1",
        "--registry",
        file.to_str().expect("utf8"),
    ])
    .expect("cli parses");
    let mut config = ServerConfig::from_cli(cli, StoreEnv::default()).expect("config validates");
    let ModelSource::Registry { hub, .. } = &mut config.source else {
        panic!("--registry makes a registry source");
    };
    hub.registry_poll = POLL;
    hub.retry_interval = Duration::from_millis(300);
    let prepared =
        tokio::time::timeout(WAIT, cel_server::prepare(&config)).await.expect("prepares in time").expect("prepares");
    let addr = prepared.local_addr().expect("addr");
    let shutdown = prepared.shutdown_token();
    let stop = shutdown.clone();
    let task = tokio::spawn(prepared.serve(async move { stop.cancelled().await }));
    Served { addr, shutdown, task }
}

async fn stop(served: Served) {
    served.shutdown.cancel();
    tokio::time::timeout(WAIT, served.task).await.expect("exits in time").expect("join").expect("clean exit");
}

async fn get(served: &Served, path: &str) -> (u16, String) {
    let response = reqwest::get(served.url(path)).await.expect("request");
    (response.status().as_u16(), response.text().await.expect("text"))
}

/// Polls `path` until `done(status, body)`, for at most `WAIT`.
async fn wait_until(served: &Served, path: &str, done: impl Fn(u16, &str) -> bool) -> String {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let (status, body) = get(served, path).await;
        if done(status, &body) {
            return body;
        }
        assert!(tokio::time::Instant::now() < deadline, "{path} never got there: {status} {body}");
        tokio::time::sleep(POLL).await;
    }
}

fn two_projects() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let root = tempfile::tempdir().expect("tempdir");
    let (api, web) = (root.path().join("api"), root.path().join("web"));
    init_repo(&api);
    init_repo(&web);
    let file = root.path().join("projects.toml");
    register(&file, &[("api", &api), ("web", &web)]);
    (root, api, web, file)
}

#[tokio::test]
async fn test_each_registered_project_is_served_under_its_own_path() {
    let (_root, _api, _web, file) = two_projects();
    let served = serve_registry(&file).await;

    let (status, projects) = get(&served, "/projects").await;
    assert_eq!(status, 200);
    assert!(projects.contains("/p/api/plans") && projects.contains("/p/web/plans"), "{projects}");
    assert_eq!(get(&served, "/").await.1, projects, "with two projects the root is the Projects page");

    let (status, api) = get(&served, "/p/api/").await;
    assert_eq!(status, 200);
    assert!(api.contains(r#"href="/p/api/plans""#) && api.contains("&#39;/p/api/stream&#39;"), "{api}");
    let (status, plans) = get(&served, "/p/web/plans").await;
    assert_eq!(status, 200);
    assert!(plans.contains(r#"href="/p/web/releases""#) && !plans.contains("/p/api/"), "{plans}");
    assert_eq!(get(&served, "/p/api/healthz").await.0, 200);
    assert_eq!(get(&served, "/healthz").await.0, 200);

    let (status, body) = get(&served, "/p/ghost/plans").await;
    let body: Value = serde_json::from_str(&body).expect("envelope");
    assert_eq!((status, body["error"]["code"].as_str()), (404, Some("unknown_project")));
    assert_eq!(get(&served, "/plans").await.0, 404, "no root pages once there are several projects");
    stop(served).await;
}

#[tokio::test]
async fn test_mcp_lives_under_each_project_and_the_bare_endpoint_is_the_servers() {
    let (_root, _api, _web, file) = two_projects();
    let served = serve_registry(&file).await;

    let initialize = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}},
    });
    for (path, marker) in [("/p/api/mcp", "serverInfo"), ("/mcp", "use_project")] {
        let response = reqwest::Client::new()
            .post(served.url(path))
            .header("accept", "application/json, text/event-stream")
            .json(&initialize)
            .send()
            .await
            .expect("initialize");
        assert_eq!(response.status(), 200, "{path}");
        assert!(response.text().await.expect("text").contains(marker), "{path}");
    }
    stop(served).await;
}

#[tokio::test]
async fn test_a_server_with_one_project_still_answers_at_the_root() {
    let root = tempfile::tempdir().expect("tempdir");
    let only = root.path().join("only");
    init_repo(&only);
    let file = root.path().join("projects.toml");
    register(&file, &[("only", &only)]);
    let served = serve_registry(&file).await;

    let (status, page) = get(&served, "/").await;
    assert_eq!(status, 200);
    assert!(page.contains(r#"href="/plans""#), "root pages carry no prefix: {page}");
    assert_eq!(get(&served, "/plans").await.0, 200);
    assert_eq!(get(&served, "/p/only/plans").await.0, 200);
    assert_eq!(get(&served, "/projects").await.0, 200);
    stop(served).await;
}

#[tokio::test]
async fn test_registry_changes_add_and_remove_projects_while_running() {
    let root = tempfile::tempdir().expect("tempdir");
    let (api, web) = (root.path().join("api"), root.path().join("web"));
    init_repo(&api);
    init_repo(&web);
    let file = root.path().join("projects.toml");
    register(&file, &[("api", &api)]);
    let served = serve_registry(&file).await;
    assert!(get(&served, "/").await.1.contains(r#"id="plans-link""#), "one project: the root is its diagram");

    let mut events = SseReader::open_path(&served, "/projects/stream").await;
    events.until("projects-root").await;
    register(&file, &[("api", &api), ("web", &web)]);
    let frame = events.until("/p/web/plans").await;
    assert!(frame.contains("/p/api/plans"), "{frame}");
    wait_until(&served, "/p/web/", |status, _| status == 200).await;
    wait_until(&served, "/", |_, body| body.contains(r#"id="projects-root""#)).await;

    let mut api_stream = SseReader::open_path(&served, "/p/api/plans/stream").await;
    api_stream.until("plans-root").await;
    register(&file, &[("web", &web)]);
    wait_until(&served, "/p/api/", |status, _| status == 404).await;
    assert!(api_stream.next_frame().await.is_none(), "a removed project's streams end");
    wait_until(&served, "/", |_, body| body.contains(r#"id="plans-link""#)).await;
    stop(served).await;
}

#[tokio::test]
async fn test_a_project_that_cannot_start_is_shown_and_retried_without_stopping_the_others() {
    let root = tempfile::tempdir().expect("tempdir");
    let (api, late) = (root.path().join("api"), root.path().join("late"));
    init_repo(&api);
    let file = root.path().join("projects.toml");
    register(&file, &[("api", &api), ("late", &late)]);
    let served = serve_registry(&file).await;

    let projects = get(&served, "/projects").await.1;
    assert!(projects.contains("Could not start"), "{projects}");
    assert_eq!(get(&served, "/p/api/plans").await.0, 200);
    let (status, body) = get(&served, "/p/late/plans").await;
    let body: Value = serde_json::from_str(&body).expect("envelope");
    assert_eq!((status, body["error"]["code"].as_str()), (503, Some("project_unavailable")));

    init_repo(&late);
    wait_until(&served, "/p/late/plans", |status, _| status == 200).await;
    assert!(!get(&served, "/projects").await.1.contains("Could not start"));
    stop(served).await;
}

#[tokio::test]
async fn test_the_projects_page_lists_what_waits_on_you_in_every_project() {
    let (_root, api, web, file) = two_projects();
    write_blocked_plan(&api, "launch", "which region?");
    write_blocked_plan(&web, "launch", "which colour?");
    let served = serve_registry(&file).await;

    let page = get(&served, "/projects").await.1;
    assert!(
        page.find("Waiting on you").expect("section") < page.find(r#"<ul class="project-cards">"#).expect("cards"),
        "{page}"
    );
    assert!(page.contains("which region?") && page.contains("which colour?"));
    assert!(page.contains(r#"data-blocker="api/launch/Step""#) && page.contains(r#"data-blocker="web/launch/Step""#));
    assert!(page.contains(r#"href="/p/api/plans/launch#plan-chat""#));
    assert!(page.contains(r#"href="/p/web/plans/launch#plan-chat""#));
    stop(served).await;
}

#[tokio::test]
async fn test_routes_with_path_parameters_work_under_a_project() {
    let (_root, api, _web, file) = two_projects();
    write_blocked_plan(&api, "launch", "which region?");
    let served = serve_registry(&file).await;

    let (status, page) = wait_until_ok(&served, "/p/api/plans/launch").await;
    assert_eq!(status, 200, "{page}");
    assert!(page.contains("which region?"), "{page}");
    assert_eq!(get(&served, "/p/api/plans/missing").await.0, 404, "an unknown plan is a 404, not a routing error");
    stop(served).await;
}

/// Polls `path` until it answers 200, for at most `WAIT`, so the project has started.
async fn wait_until_ok(served: &Served, path: &str) -> (u16, String) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let (status, body) = get(served, path).await;
        if status == 200 || tokio::time::Instant::now() >= deadline {
            return (status, body);
        }
        tokio::time::sleep(POLL).await;
    }
}
