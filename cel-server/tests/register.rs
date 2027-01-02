//! Registering projects over the server's own MCP endpoint, and filling a project that keeps no
//! committed model through the project's endpoint.

mod common;

use std::path::Path;
use std::process::{Child, Command};
use std::time::Duration;

use cel_app::{ProjectEntry, ProjectRegistry, SshKeys, StoreEnv};
use cel_core::{Cel, Codebase, Conventions, ExtractSettings, Manifest, Project, Vocabulary, serialize_cel};
use cel_server::{Cli, ModelSource, ServerConfig};
use clap::Parser;
use common::*;
use rmcp::model::{CallToolRequestParams, JsonObject};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};

const POLL: Duration = Duration::from_millis(100);

fn object(value: Value) -> JsonObject {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

/// Calls `name` and returns the reply's JSON and whether it was a refusal.
async fn call(
    client: &impl std::ops::Deref<Target = rmcp::Peer<RoleClient>>,
    name: &'static str,
    args: Value,
) -> (Value, bool) {
    let result = client
        .call_tool(CallToolRequestParams::new(name).with_arguments(object(args)))
        .await
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    let text = result.content.iter().find_map(|block| block.as_text().map(|t| t.text.clone())).expect("text reply");
    (
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name} replied {text}: {e}")),
        result.is_error == Some(true),
    )
}

async fn serve_registry(dir: &Path, data: bool) -> Served {
    serve_registry_fetching(dir, data, true).await
}

async fn serve_registry_fetching(dir: &Path, data: bool, fetch: bool) -> Served {
    let file = dir.join("projects.toml");
    let mut args = vec!["cel-server".to_owned(), "--bind".into(), "127.0.0.1:0".into(), "--registry".into()];
    args.push(file.to_str().expect("utf8").to_owned());
    if data {
        args.push("--data-dir".into());
        args.push(dir.join("data").to_str().expect("utf8").to_owned());
        if fetch {
            args.extend(["--fetch-interval".into(), "1".into()]);
        }
    }
    args.extend(["--push-author".into(), "Ada <ada@example.com>".into()]);
    let cli = Cli::try_parse_from(args).expect("cli parses");
    let mut config = ServerConfig::from_cli(cli, StoreEnv::default()).expect("config validates");
    let ModelSource::Registry { hub, .. } = &mut config.source else {
        panic!("--registry makes a registry source");
    };
    hub.registry_poll = POLL;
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

#[tokio::test]
async fn test_a_project_without_a_committed_model_registers_and_is_filled_over_mcp() {
    let dir = tempfile::tempdir().expect("tempdir");
    let served = serve_registry(dir.path(), true).await;
    let hub = tokio::time::timeout(WAIT, ().serve(StreamableHttpClientTransport::from_uri(served.url("/mcp"))))
        .await
        .expect("handshake in time")
        .expect("client");

    let tools = hub.list_all_tools().await.expect("tools");
    let names: Vec<_> = tools.iter().map(|t| t.name.to_string()).collect();
    assert_eq!(names[..4], ["register_project", "unregister_project", "use_project", "list_projects"]);
    assert!(names.contains(&"create_layer".to_owned()), "project tools follow the server tools");

    let (reply, refused) = call(&hub, "register_project", json!({"name": "notes"})).await;
    assert!(!refused, "{reply}");
    assert_eq!(reply["mcp"], "/p/notes/mcp");

    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let (listing, _) = call(&hub, "list_projects", json!({})).await;
        if listing["projects"][0]["state"] == "running" {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "project never started: {listing}");
        tokio::time::sleep(POLL).await;
    }

    let project =
        tokio::time::timeout(WAIT, ().serve(StreamableHttpClientTransport::from_uri(served.url("/p/notes/mcp"))))
            .await
            .expect("handshake in time")
            .expect("client");
    let (created, refused) = call(&project, "create_layer", json!({"name": "first"})).await;
    assert!(!refused, "{created}");
    let cache = serde_json::to_value(node("cache", None, &[])).expect("node json");
    let (applied, refused) = call(&project, "apply_ops", json!({"ops": [{"op": "add_node", "node": cache}]})).await;
    assert!(!refused, "{applied}");

    let (again, refused) = call(&hub, "register_project", json!({"name": "notes"})).await;
    assert!(!refused, "registering the same project again is a no-op: {again}");
    let (clash, refused) =
        call(&hub, "register_project", json!({"name": "notes", "repo": "https://example.invalid/x.git"})).await;
    assert!(refused && clash["error"]["code"] == "settings_differ", "{clash}");

    let (removed, _) = call(&hub, "unregister_project", json!({"name": "notes"})).await;
    assert_eq!(removed["removed"], true);
    let registry = ProjectRegistry::load(&dir.path().join("projects.toml")).expect("registry");
    assert!(registry.entries().is_empty());

    stop(served).await;
}

#[tokio::test]
async fn test_registering_is_refused_without_a_data_dir() {
    let dir = tempfile::tempdir().expect("tempdir");
    let served = serve_registry(dir.path(), false).await;
    let hub = ().serve(StreamableHttpClientTransport::from_uri(served.url("/mcp"))).await.expect("client");
    let (reply, refused) = call(&hub, "register_project", json!({"name": "notes"})).await;
    assert!(refused && reply["error"]["code"] == "registration_disabled", "{reply}");
    stop(served).await;
}

#[tokio::test]
async fn test_unsafe_registrations_are_refused_before_anything_is_written() {
    let dir = tempfile::tempdir().expect("tempdir");
    let served = serve_registry(dir.path(), true).await;
    let hub = ().serve(StreamableHttpClientTransport::from_uri(served.url("/mcp"))).await.expect("client");
    for (args, code) in [
        (json!({"name": "../escape"}), "invalid_name"),
        (json!({"name": "a", "repo": "file:///etc"}), "invalid_repo"),
        (json!({"name": "a", "repo": "/srv/repo"}), "invalid_repo"),
        (json!({"name": "a", "store": "local-dir:/etc"}), "invalid_store"),
    ] {
        let (reply, refused) = call(&hub, "register_project", args.clone()).await;
        assert!(refused && reply["error"]["code"] == code, "{args}: {reply}");
    }
    assert!(!dir.path().join("data").exists(), "refusals leave the data directory untouched");
    stop(served).await;
}

async fn wait_until_started(hub: &impl std::ops::Deref<Target = rmcp::Peer<RoleClient>>, name: &str) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let (listing, _) = call(hub, "list_projects", json!({})).await;
        if listing["projects"]
            .as_array()
            .is_some_and(|all| all.iter().any(|p| p["name"] == name && p["state"] == "running"))
        {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "{name} never started: {listing}");
        tokio::time::sleep(POLL).await;
    }
}

#[tokio::test]
async fn test_project_tools_are_listed_from_the_start_and_act_on_the_named_project() {
    let dir = tempfile::tempdir().expect("tempdir");
    let served = serve_registry(dir.path(), true).await;
    let hub = tokio::time::timeout(WAIT, ().serve(StreamableHttpClientTransport::from_uri(served.url("/mcp"))))
        .await
        .expect("handshake in time")
        .expect("client");

    let instructions = hub.peer_info().and_then(|info| info.instructions.clone()).unwrap_or_default();
    assert!(
        instructions.contains("list_projects") && instructions.contains(cel_mcp::INSTRUCTIONS),
        "plan guidance too"
    );

    // A client that reads the list once, before any project is registered, sees every tool.
    let listed = hub.list_all_tools().await.expect("tools");
    let create_layer = listed.iter().find(|t| t.name == "create_layer").expect("create_layer is listed up front");
    assert!(create_layer.input_schema.get("properties").and_then(|p| p.get("project")).is_some(), "takes `project`");
    assert!(listed.iter().any(|t| t.name == "propose"), "lifecycle tools are listed too");

    for name in ["notes", "ideas"] {
        let (reply, refused) = call(&hub, "register_project", json!({"name": name})).await;
        assert!(!refused, "{reply}");
        wait_until_started(&hub, name).await;
    }

    let (no_project, refused) = call(&hub, "create_layer", json!({"name": "first"})).await;
    assert!(refused && no_project["error"]["code"] == "project_required", "{no_project}");
    let (ghost, refused) = call(&hub, "create_layer", json!({"name": "first", "project": "ghost"})).await;
    assert!(refused && ghost["error"]["code"] == "unknown_project", "{ghost}");

    let (created, refused) = call(&hub, "create_layer", json!({"name": "first", "project": "notes"})).await;
    assert!(!refused, "{created}");
    let (layers, _) = call(&hub, "list_layers", json!({"project": "notes"})).await;
    assert!(layers.to_string().contains("first"), "{layers}");
    let (other, _) = call(&hub, "list_layers", json!({"project": "ideas"})).await;
    assert!(!other.to_string().contains("first"), "projects stay separate: {other}");

    let (used, refused) = call(&hub, "use_project", json!({"name": "ideas"})).await;
    assert!(!refused, "{used}");
    let (default, _) = call(&hub, "list_layers", json!({})).await;
    assert!(!default.to_string().contains("first"), "no `project` means the default: {default}");

    let (removed, _) = call(&hub, "unregister_project", json!({"name": "notes"})).await;
    assert_eq!(removed["removed"], true);
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let (gone, refused) = call(&hub, "list_layers", json!({"project": "notes"})).await;
        if refused && gone["error"]["code"] == "unknown_project" {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "an unregistered project kept answering: {gone}");
        tokio::time::sleep(POLL).await;
    }

    stop(served).await;
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).trim_end().to_owned()
}

/// `git daemon` serving the repositories in a directory, killed on drop.
struct Daemon {
    child: Child,
    port: u16,
}

impl Daemon {
    fn start(dir: &Path) -> Self {
        let port = std::net::TcpListener::bind("127.0.0.1:0").expect("free port").local_addr().expect("addr").port();
        // The daemon itself, not `git daemon`: killing that leaves the server it started running.
        let exec_path = git(dir, &["--exec-path"]);
        let child = Command::new(Path::new(&exec_path).join("git-daemon"))
            .args(["--listen=127.0.0.1", "--reuseaddr", "--export-all"])
            .args([format!("--port={port}"), format!("--base-path={}", dir.display())])
            .spawn()
            .expect("git-daemon starts");
        Self { child, port }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn test_codebases_are_cloned_and_followed_and_a_broken_one_stops_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let api = dir.path().join("remotes/api");
    let shop = dir.path().join("shop");
    for repo in [&api, &shop] {
        std::fs::create_dir_all(repo).expect("mkdir");
        git(repo, &["init", "-q", "-b", "main"]);
    }
    git(&api, &["commit", "-q", "--allow-empty", "-m", "one"]);
    let daemon = Daemon::start(&dir.path().join("remotes"));

    let codebase = |name: &str, repo: String| Codebase {
        name: name.to_owned(),
        repo,
        default_branch: None,
        folder: None,
        description: String::new(),
    };
    let project = Project { name: "shop".to_owned(), description: String::new(), default_branch: None };
    let manifest = Manifest::new(project, Vocabulary::default(), Conventions::default(), ExtractSettings::default())
        .expect("manifest")
        .with_codebases(vec![
            codebase("api", format!("git://127.0.0.1:{}/api", daemon.port)),
            codebase("web", "https://127.0.0.1:9/web.git".to_owned()),
        ])
        .expect("codebases");
    let model = Cel { model: base_model(), manifest: Some(manifest), guide: None, rules: Default::default() };
    for (path, text) in serialize_cel(&model).expect("serialize") {
        let target = shop.join(path);
        std::fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        std::fs::write(target, text).expect("write");
    }
    git(&shop, &["add", "-A"]);
    git(&shop, &["commit", "-q", "-m", "model"]);
    let mut registry = ProjectRegistry::default();
    // The same model, committed inside the codebase `web`.
    let inside = dir.path().join("web");
    git(dir.path(), &["clone", "-q", "shop", "web"]);
    git(&inside, &["remote", "set-url", "origin", "https://127.0.0.1:9/web.git"]);
    for (name, path) in [("shop", shop), ("web", inside)] {
        registry.add(ProjectEntry { name: name.into(), path, repo: None, store: None, push: None }).expect("add");
    }
    registry.save(&dir.path().join("projects.toml")).expect("save");

    let served = serve_registry(dir.path(), true).await;
    let hub = ().serve(StreamableHttpClientTransport::from_uri(served.url("/mcp"))).await.expect("client");
    // The second commit arrives while the server runs, so it can only come from a fetch.
    for message in ["one", "two"] {
        if message == "two" {
            git(&api, &["commit", "-q", "--allow-empty", "-m", message]);
        }
        let head = git(&api, &["rev-parse", "HEAD"]);
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let (listing, _) = call(&hub, "list_projects", json!({})).await;
            let project = &listing["projects"][0];
            let (api, web) = (&project["codebases"][0], &project["codebases"][1]);
            if api["commit"] == *head && web["state"] == "unavailable" {
                assert_eq!((&project["state"], &api["branch"]), (&json!("running"), &json!("main")), "{listing}");
                assert!(web["problem"].is_string(), "{listing}");
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "commit {message} never shown: {listing}");
            tokio::time::sleep(POLL).await;
        }
    }
    let (listing, _) = call(&hub, "list_projects", json!({})).await;
    let refused = &listing["projects"][1];
    assert_eq!(refused["state"], "failed", "{listing}");
    assert!(refused["error"].as_str().is_some_and(|e| e.contains("inside one of them, codebase web")), "{listing}");
    let page = reqwest::get(served.url("/projects")).await.expect("page").text().await.expect("text");
    assert!(page.contains("project-codebases") && page.contains("unavailable"), "{page}");
    stop(served).await;
}

#[tokio::test]
async fn test_a_project_of_several_repositories_registers_and_checks_the_codebases_references_name() {
    let dir = tempfile::tempdir().expect("tempdir");
    let api = dir.path().join("remotes/api");
    std::fs::create_dir_all(&api).expect("mkdir");
    git(&api, &["init", "-q", "-b", "main"]);
    git(&api, &["commit", "-q", "--allow-empty", "-m", "one"]);
    let head = git(&api, &["rev-parse", "HEAD"]);
    let daemon = Daemon::start(&dir.path().join("remotes"));

    let served = serve_registry(dir.path(), true).await;
    let hub = ().serve(StreamableHttpClientTransport::from_uri(served.url("/mcp"))).await.expect("client");
    let codebases = json!([
        {"name": "api", "repo": format!("git://127.0.0.1:{}/api", daemon.port)},
        {"name": "web", "repo": "https://127.0.0.1:9/web.git"},
    ]);
    let (reply, refused) = call(&hub, "register_project", json!({"name": "shop", "codebases": codebases})).await;
    assert!(!refused, "{reply}");
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let (listing, _) = call(&hub, "list_projects", json!({})).await;
        if listing["projects"][0]["codebases"][0]["commit"] == *head {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "api was never cloned: {listing}");
        tokio::time::sleep(POLL).await;
    }

    let (created, refused) = call(&hub, "create_layer", json!({"project": "shop", "name": "first"})).await;
    assert!(!refused, "{created}");
    let steps = json!([
        {"op": "add_node", "id": "a", "title": "A"},
        {"op": "add_edge", "from": "start", "to": "a"},
        {"op": "add_edge", "from": "a", "to": "complete"},
    ]);
    let (plan, refused) = call(&hub, "create_plan", json!({"project": "shop", "name": "work", "title": "Work"})).await;
    assert!(!refused, "{plan}");
    let (plan, refused) = call(&hub, "update_plan", json!({"project": "shop", "name": "work", "ops": steps})).await;
    assert!(!refused, "{plan}");
    for (codebase, problem) in
        [(json!("ios"), Some("unknown_codebase")), (Value::Null, Some("codebase_required")), (json!("web"), None)]
    {
        let mut reference = json!({"path": "src/main.rs", "symbol": "main"});
        if !codebase.is_null() {
            reference["codebase"] = codebase.clone();
        }
        let mut cache = serde_json::to_value(node("cache", None, &[])).expect("node json");
        cache["code_refs"] = json!([reference]);
        let add = json!({"project": "shop", "ops": [{"op": "add_node", "node": cache}]});
        let link = json!({"project": "shop", "name": "work", "ops": [{"op": "add_ref", "id": "a", "ref": reference}]});
        for (tool, args) in [("apply_ops", add), ("update_plan", link)] {
            let (reply, refused) = call(&hub, tool, args).await;
            assert_eq!(refused.then(|| reply["error"]["code"].as_str().expect("code")), problem, "{tool}: {reply}");
        }
    }

    // A branch that shares the layer's name is offered, and the layer follows it once linked.
    git(&api, &["checkout", "-q", "-b", "first"]);
    std::fs::write(api.join("main.rs"), "fn main() {}\n").expect("write");
    git(&api, &["add", "-A"]);
    git(&api, &["commit", "-qm", "work"]);
    let mut page = SseReader::open_at(&served, "/p/shop/stream", json!({"layers": ["first"], "focus": ""})).await;
    page.until("same name, not linked").await;
    let branch = served.url("/p/shop/branches?layer=first&codebase=api&branch=first");
    let client = reqwest::Client::new();
    assert!(client.post(&branch).send().await.expect("link").status().is_success());
    page.until("not merged").await;
    git(&api, &["checkout", "-q", "main"]);
    git(&api, &["merge", "-q", "--squash", "first"]);
    git(&api, &["commit", "-qm", "squashed"]);
    git(&api, &["branch", "-D", "first"]);
    page.until(r#"<span class="branch-merged">merged</span>"#).await;
    let (layers, _) = call(&hub, "list_layers", json!({"project": "shop"})).await;
    assert_eq!(layers["layers"][0]["branches"][0]["merged"], true, "{layers}");

    assert!(client.delete(&branch).send().await.expect("unlink").status().is_success());
    assert_eq!(client.delete(&branch).send().await.expect("again").status(), 404);
    let gone = json!({"project": "shop", "layer": "first", "codebase": "api", "branch": "first"});
    let (reply, refused) = call(&hub, "link_branch", gone).await;
    assert!(refused && reply["error"]["code"] == "unknown_revision", "{reply}");
    let main = json!({"project": "shop", "codebase": "api", "branch": "main"});
    let (linked, refused) = call(&hub, "link_branch", main.clone()).await;
    assert!(!refused && linked["branches"][0]["branch"] == "main", "{linked}");
    let (unlinked, refused) = call(&hub, "unlink_branch", main).await;
    assert!(!refused && unlinked["branches"] == json!([]), "{unlinked}");
    stop(served).await;
}

#[tokio::test]
async fn test_a_codebase_is_added_over_mcp_and_fetched_when_asked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let api = dir.path().join("remotes/api");
    std::fs::create_dir_all(&api).expect("mkdir");
    git(&api, &["init", "-q", "-b", "main"]);
    git(&api, &["commit", "-q", "--allow-empty", "-m", "one"]);
    let daemon = Daemon::start(&dir.path().join("remotes"));

    // Never fetches by itself, so a later commit can only show because the tool asked.
    let served = serve_registry_fetching(dir.path(), true, false).await;
    let hub = ().serve(StreamableHttpClientTransport::from_uri(served.url("/mcp"))).await.expect("client");
    let codebase = json!({"name": "api", "repo": format!("git://127.0.0.1:{}/api", daemon.port)});
    let (reply, refused) = call(&hub, "register_project", json!({"name": "notes", "codebases": [codebase]})).await;
    assert!(!refused, "{reply}");
    wait_until_started(&hub, "notes").await;

    let web = json!({"name": "web", "repo": "https://127.0.0.1:9/web.git"});
    let (reply, refused) = call(&hub, "add_codebase", json!({"codebase": web})).await;
    assert_eq!((refused, &reply["error"]["code"]), (true, &json!("project_required")), "{reply}");
    let bad = json!({"project": "notes", "codebase": {"name": "web", "repo": "/etc"}});
    let (reply, refused) = call(&hub, "add_codebase", bad).await;
    assert_eq!((refused, &reply["error"]["code"]), (true, &json!("invalid_codebase")), "{reply}");
    for added in [true, false] {
        let (reply, refused) = call(&hub, "add_codebase", json!({"project": "notes", "codebase": web})).await;
        assert_eq!((refused, &reply["added"]), (false, &json!(added)), "{reply}");
    }

    let shows = async |commit: &str| {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let (listing, _) = call(&hub, "list_projects", json!({})).await;
            let codebases = &listing["projects"][0]["codebases"];
            if codebases[0]["commit"] == *commit && codebases[1]["state"] == "unavailable" {
                return;
            }
            assert!(tokio::time::Instant::now() < deadline, "{commit} never shown: {listing}");
            tokio::time::sleep(POLL).await;
        }
    };
    shows(&git(&api, &["rev-parse", "HEAD"])).await;
    git(&api, &["commit", "-q", "--allow-empty", "-m", "two"]);
    let (reply, refused) = call(&hub, "sync_project", json!({"project": "notes"})).await;
    assert!(!refused, "{reply}");
    shows(&git(&api, &["rev-parse", "HEAD"])).await;

    for (tool, args, code) in [
        ("list_conflicts", json!({"project": "notes"}), "no_remote"),
        (
            "settle_conflict",
            json!({"project": "notes", "branch": "main", "target": "node:a", "keep": "ours"}),
            "no_remote",
        ),
        (
            "settle_conflict",
            json!({"project": "notes", "branch": "main", "target": "a", "keep": "ours"}),
            "invalid_value",
        ),
        ("sync_project", json!({"project": "nope"}), "unknown_project"),
    ] {
        let (reply, refused) = call(&hub, tool, args).await;
        assert_eq!((refused, &reply["error"]["code"]), (true, &json!(code)), "{tool}: {reply}");
    }
    stop(served).await;
}

#[tokio::test]
async fn test_a_model_kept_in_its_repository_takes_no_codebase_from_the_server() {
    let dir = tempfile::tempdir().expect("tempdir");
    let shop = dir.path().join("shop");
    std::fs::create_dir_all(&shop).expect("mkdir");
    git(&shop, &["init", "-q", "-b", "main"]);
    for (path, text) in repo_model_files() {
        let target = shop.join(path);
        std::fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        std::fs::write(target, text).expect("write");
    }
    git(&shop, &["add", "-A"]);
    git(&shop, &["commit", "-q", "-m", "model"]);
    let mut registry = ProjectRegistry::default();
    registry
        .add(ProjectEntry { name: "shop".into(), path: shop.clone(), repo: None, store: None, push: None })
        .expect("add");
    registry.save(&dir.path().join("projects.toml")).expect("save");

    let served = serve_registry(dir.path(), true).await;
    let hub = ().serve(StreamableHttpClientTransport::from_uri(served.url("/mcp"))).await.expect("client");
    let args = json!({"project": "shop", "codebase": {"name": "web", "repo": "https://h/web"}});
    let (reply, refused) = call(&hub, "add_codebase", args).await;
    assert_eq!((refused, &reply["error"]["code"]), (true, &json!("model_not_owned")), "{reply}");
    assert_eq!(git(&shop, &["status", "--porcelain"]), "");
    stop(served).await;
}

fn repo_model_files() -> cel_app::CelFiles {
    let project = Project { name: "shop".into(), description: String::new(), default_branch: None };
    let manifest = Manifest::new(project, Vocabulary::default(), Conventions::default(), ExtractSettings::default())
        .expect("manifest");
    serialize_cel(&Cel { model: base_model(), manifest: Some(manifest), guide: None, rules: Default::default() })
        .expect("serialize")
}

#[cfg(unix)]
fn make_key(path: &Path) -> String {
    let made = Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(path).status();
    assert!(made.expect("ssh-keygen runs").success());
    std::fs::read_to_string(path).expect("key")
}

/// Lets the key at `allowed` in and serves `repository`, as an ssh server would.
#[cfg(unix)]
fn fake_ssh(dir: &Path, allowed: &Path, repository: &Path) -> std::path::PathBuf {
    let script = dir.join("fake-ssh");
    let text = format!(
        "#!/bin/sh\nkey=$(printf '%s\\n' \"$@\" | sed -n 's/^IdentityFile=\"\\(.*\\)\"$/\\1/p' | sed 's/%%/%/g')\n\
         if [ -n \"$key\" ] && cmp -s \"$key\" '{}'; then exec git upload-pack '{}'; fi\n\
         echo 'git@host.test: Permission denied (publickey).' >&2\nexit 255\n",
        allowed.display(),
        repository.display()
    );
    std::fs::write(&script, text).expect("script");
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).expect("chmod");
    script
}

#[cfg(unix)]
#[tokio::test]
async fn test_a_repository_with_an_ssh_address_is_cloned_with_a_stored_key() {
    let dir = tempfile::tempdir().expect("tempdir");
    let source = dir.path().join("source");
    std::fs::create_dir(&source).expect("mkdir");
    git(&source, &["init", "-q", "-b", "main"]);
    git(&source, &["commit", "-q", "--allow-empty", "-m", "one"]);
    let key = dir.path().join("id");
    let text = make_key(&key);
    // The clones are made below this directory, so git reads its settings.
    git(dir.path(), &["init", "-q"]);
    let ssh = fake_ssh(dir.path(), &key, &source);
    git(dir.path(), &["config", "core.sshCommand", ssh.to_str().expect("utf8")]);

    let served = serve_registry_fetching(dir.path(), true, false).await;
    let hub = ().serve(StreamableHttpClientTransport::from_uri(served.url("/mcp"))).await.expect("client");
    let project = json!({"name": "app", "repo": "git@host.test:acme/app.git"});
    let (reply, refused) = call(&hub, "register_project", project.clone()).await;
    assert!(refused && reply["error"]["code"] == "git_failed", "{reply}");
    assert!(reply["error"]["message"].as_str().is_some_and(|m| m.contains("/ssh-keys")), "{reply}");

    SshKeys::new(dir.path().join("data/ssh-keys")).add("laptop", &text, 1).expect("stored");
    let (reply, refused) = call(&hub, "register_project", project).await;
    assert!(!refused, "the key is used without a restart: {reply}");
    assert!(dir.path().join("data/repos/app/.git").exists());
    stop(served).await;
}

#[cfg(unix)]
#[tokio::test]
async fn test_a_caller_cannot_choose_the_repository_layers_are_pushed_to() {
    let dir = tempfile::tempdir().expect("tempdir");
    let source = dir.path().join("source");
    std::fs::create_dir(&source).expect("mkdir");
    git(&source, &["init", "-q", "-b", "main"]);
    for (path, text) in repo_model_files() {
        let path = source.join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }
    git(&source, &["add", "-A"]);
    git(&source, &["commit", "-q", "-m", "one"]);
    let key = dir.path().join("id");
    let text = make_key(&key);
    git(dir.path(), &["init", "-q"]);
    let ssh = fake_ssh(dir.path(), &key, &source);
    git(dir.path(), &["config", "core.sshCommand", ssh.to_str().expect("utf8")]);
    SshKeys::new(dir.path().join("data/ssh-keys")).add("laptop", &text, 1).expect("stored");

    let served = serve_registry_fetching(dir.path(), true, false).await;
    let hub = ().serve(StreamableHttpClientTransport::from_uri(served.url("/mcp"))).await.expect("client");
    let project = json!({"name": "app", "repo": "git@host.test:acme/app.git"});
    let (reply, refused) = call(&hub, "register_project", project).await;
    assert!(!refused, "{reply}");
    wait_until_started(&hub, "app").await;
    let (reply, refused) = call(&hub, "create_layer", json!({"project": "app", "name": "idea"})).await;
    assert!(!refused, "{reply}");
    let (reply, refused) = call(&hub, "push_layer", json!({"project": "app", "layer": "idea"})).await;
    assert!(refused && reply["error"]["code"] == "push_not_set_up", "{reply}");
    stop(served).await;
}

#[tokio::test]
async fn test_changes_are_refused_under_a_name_that_is_not_the_servers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let served = serve_registry(dir.path(), true).await;
    let client = reqwest::Client::new();
    for path in ["/p/app/push?layer=idea", "/p/app/promote?layer=idea", "/ssh-keys", "/push?layer=idea"] {
        let request = client.post(served.url(path)).header("host", "evil.test").json(&json!({}));
        let reply = request.send().await.expect("post");
        assert_eq!(reply.status(), 403, "{path}");
        assert!(reply.text().await.expect("text").contains("host_not_allowed"), "{path}");
        let own = client.post(served.url(path)).json(&json!({})).send().await.expect("post");
        assert_ne!(own.status(), 403, "{path}");
    }
    let page = client.get(served.url("/projects")).header("host", "evil.test").send().await.expect("get");
    assert!(page.status().is_success(), "pages are still read under any name");
    stop(served).await;
}

#[cfg(unix)]
/// Waits until the page at `path` holds `needle`.
#[cfg(unix)]
async fn page_with(served: &Served, path: &str, needle: &str) -> String {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let page = reqwest::get(served.url(path)).await.expect("page").text().await.expect("text");
        if page.contains(needle) {
            return page;
        }
        assert!(tokio::time::Instant::now() < deadline, "{needle} never on {path}: {page}");
        tokio::time::sleep(POLL).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn test_a_key_given_on_the_page_pulls_the_codebase_that_failed_at_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let source = dir.path().join("source");
    std::fs::create_dir(&source).expect("mkdir");
    git(&source, &["init", "-q", "-b", "main"]);
    git(&source, &["commit", "-q", "--allow-empty", "-m", "one"]);
    let right = make_key(&dir.path().join("right"));
    let wrong = make_key(&dir.path().join("wrong"));
    git(dir.path(), &["init", "-q"]);
    let ssh = fake_ssh(dir.path(), &dir.path().join("right"), &source);
    git(dir.path(), &["config", "core.sshCommand", ssh.to_str().expect("utf8")]);

    // Nothing is fetched on a timer, so only the page can have asked for the later tries in time.
    let served = serve_registry_fetching(dir.path(), true, false).await;
    let hub = ().serve(StreamableHttpClientTransport::from_uri(served.url("/mcp"))).await.expect("client");
    let codebases = json!([{"name": "api", "repo": "git@host.test:acme/api.git"}]);
    let (reply, refused) = call(&hub, "register_project", json!({"name": "shop", "codebases": codebases})).await;
    assert!(!refused, "{reply}");
    let card = page_with(&served, "/projects", "unavailable").await;
    assert!(card.contains(r#"href="/ssh-keys">Add an SSH key"#), "{card}");
    let page = page_with(&served, "/ssh-keys", "could not be pulled").await;
    assert!(page.contains("codebase api") && page.contains("No keys yet"), "{page}");

    let client = reqwest::Client::new();
    let post = |path: String, form: Option<[(&'static str, String); 2]>, from_page: bool| {
        let mut request = client.post(served.url(&path));
        if let Some(form) = form {
            let body = urlencoded(&form);
            request = request.header("content-type", "application/x-www-form-urlencoded").body(body);
        }
        if from_page {
            request = request.header("datastar-request", "true");
        }
        async move {
            let reply = request.send().await.expect("reply");
            (reply.status().as_u16(), reply.text().await.expect("text"))
        }
    };
    let form = |name: &str, key: &str| Some([("name", name.to_owned()), ("key", key.to_owned())]);
    let secret = |key: &str| key.lines().nth(1).expect("a line of the key").to_owned();

    assert_eq!(post("/ssh-keys".into(), form("evil", &right), false).await.0, 400, "another site's form");
    let cut = right.lines().take(3).collect::<Vec<_>>().join("\n");
    let (status, html) = post("/ssh-keys".into(), form("cut", &cut), true).await;
    assert!(status == 200 && html.contains("was not stored") && !html.contains(&secret(&right)), "{html}");

    let (_, html) = post("/ssh-keys".into(), form("old laptop", &wrong), true).await;
    assert!(html.contains("old laptop is stored") && !html.contains(&secret(&wrong)), "{html}");
    page_with(&served, "/ssh-keys", "the stored SSH key was not accepted").await;

    let mut live = SseReader::open_path(&served, "/ssh-keys/stream").await;
    let (_, html) = post("/ssh-keys".into(), form("laptop", &right), true).await;
    assert!(html.contains("Pulling the repositories that failed again"), "{html}");
    live.until(">pulled<").await;
    let page = page_with(&served, "/ssh-keys", ">pulled<").await;
    assert!(page.contains("ssh-ed25519 ") && !page.contains("PRIVATE KEY") && !page.contains(&secret(&right)));

    let id = SshKeys::new(dir.path().join("data/ssh-keys")).list().expect("keys")[0].id();
    let remove = format!("/ssh-keys/remove?id={id}");
    assert_eq!(post(remove.clone(), None, false).await.0, 400);
    let (_, html) = post(remove, None, true).await;
    assert!(html.contains("The key is removed") && !html.contains("old laptop"), "{html}");
    stop(served).await;
}

/// `fields` as a form posts them.
#[cfg(unix)]
fn urlencoded(fields: &[(&str, String)]) -> String {
    let encode = |text: &str| text.bytes().map(|b| format!("%{b:02X}")).collect::<String>();
    fields.iter().map(|(name, value)| format!("{name}={}", encode(value))).collect::<Vec<_>>().join("&")
}
