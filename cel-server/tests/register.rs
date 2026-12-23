//! Registering projects over the server's own MCP endpoint, and filling a project that keeps no
//! committed model through the project's endpoint.

mod common;

use std::time::Duration;

use cel_app::{ProjectRegistry, StoreEnv};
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

async fn serve_registry(dir: &std::path::Path, data: bool) -> Served {
    let file = dir.join("projects.toml");
    let mut args = vec!["cel-server".to_owned(), "--bind".into(), "127.0.0.1:0".into(), "--registry".into()];
    args.push(file.to_str().expect("utf8").to_owned());
    if data {
        args.push("--data-dir".into());
        args.push(dir.join("data").to_str().expect("utf8").to_owned());
    }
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
