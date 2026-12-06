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
    assert_eq!(names, ["register_project", "unregister_project", "use_project", "list_projects"]);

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

#[tokio::test]
async fn test_one_session_on_the_server_endpoint_works_in_a_project_after_use_project() {
    let dir = tempfile::tempdir().expect("tempdir");
    let served = serve_registry(dir.path(), true).await;
    let hub = tokio::time::timeout(WAIT, ().serve(StreamableHttpClientTransport::from_uri(served.url("/mcp"))))
        .await
        .expect("handshake in time")
        .expect("client");

    let before = hub.list_all_tools().await.expect("tools").len();
    let (missing, refused) = call(&hub, "use_project", json!({"name": "ghost"})).await;
    assert!(refused && missing["error"]["code"] == "unknown_project", "{missing}");
    let unknown =
        hub.call_tool(CallToolRequestParams::new("create_layer").with_arguments(object(json!({"name": "x"})))).await;
    assert!(unknown.is_err(), "project tools are not offered before use_project");

    let (reply, refused) = call(&hub, "register_project", json!({"name": "notes"})).await;
    assert!(!refused, "{reply}");
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let (used, refused) = call(&hub, "use_project", json!({"name": "notes"})).await;
        if !refused {
            assert_eq!(used["project"], "notes");
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "project never started: {used}");
        tokio::time::sleep(POLL).await;
    }

    let after = hub.list_all_tools().await.expect("tools");
    assert!(after.len() > before && after.iter().any(|t| t.name == "create_layer"), "{} tools", after.len());
    let (created, refused) = call(&hub, "create_layer", json!({"name": "first"})).await;
    assert!(!refused, "{created}");

    let (removed, _) = call(&hub, "unregister_project", json!({"name": "notes"})).await;
    assert_eq!(removed["removed"], true);
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if hub.list_all_tools().await.expect("tools").len() == before {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "the selection outlived the project");
        tokio::time::sleep(POLL).await;
    }

    stop(served).await;
}
