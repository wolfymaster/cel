mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::*;
use rmcp::model::{CallToolRequestParams, JsonObject};
use rmcp::service::NotificationContext;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::{ClientHandler, RoleClient, ServiceExt};
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct Recorder(Arc<AtomicUsize>);

impl ClientHandler for Recorder {
    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn object(value: Value) -> JsonObject {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

async fn call(client: &impl std::ops::Deref<Target = rmcp::Peer<RoleClient>>, name: &'static str, args: Value) {
    let result = client
        .call_tool(CallToolRequestParams::new(name).with_arguments(object(args)))
        .await
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    assert_eq!(result.is_error, Some(false), "{name}: {result:?}");
}

#[tokio::test]
async fn test_mcp_edit_reaches_the_sse_view_and_list_changes_are_pushed() {
    let app = app_with_base();
    let served = serve(app.clone()).await;
    let recorder = Recorder::default();
    let notifications = Arc::clone(&recorder.0);
    let transport = StreamableHttpClientTransport::from_uri(served.url("/mcp"));
    let client =
        tokio::time::timeout(WAIT, recorder.serve(transport)).await.expect("handshake in time").expect("client");

    let instructions = client.peer_info().and_then(|info| info.instructions.clone());
    assert_eq!(instructions.as_deref(), Some(cel_mcp::INSTRUCTIONS));

    call(&client, "create_layer", json!({"name": "rel"})).await;
    let mut sse = SseReader::open(&served, json!({"layers": ["rel"], "focus": ""})).await;
    sse.until(r#"<g id="nodes">"#).await;

    let cache = serde_json::to_value(node("cache", None, &[])).expect("node json");
    call(&client, "apply_ops", json!({"ops": [{"op": "add_node", "node": cache}]})).await;
    let patch = sse.until(r#"id="n-cache""#).await;
    assert!(patch.contains("event: datastar-patch-elements") && patch.contains("data: namespace svg"), "{patch}");
    assert!(patch.contains("status-added"));

    let before = notifications.load(Ordering::SeqCst);
    call(&client, "propose", json!({})).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while notifications.load(Ordering::SeqCst) == before {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("tools/list_changed arrives after propose");
}

#[tokio::test]
async fn test_mcp_rejects_foreign_host_header() {
    let served = serve(app_with_base()).await;
    let response = reqwest::Client::new()
        .post(served.url("/mcp"))
        .header("host", "evil.example")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body("{}")
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), 403);
}

#[tokio::test]
async fn test_mcp_session_ends_with_server_shutdown() {
    let served = serve(app_with_base()).await;
    let transport = StreamableHttpClientTransport::from_uri(served.url("/mcp"));
    let client =
        tokio::time::timeout(WAIT, Recorder::default().serve(transport)).await.expect("in time").expect("client");
    call(&client, "create_layer", json!({"name": "rel"})).await;
    served.shutdown.cancel();
    let result = tokio::time::timeout(WAIT, served.task).await.expect("server exits in time").expect("join");
    result.expect("clean exit");
}
