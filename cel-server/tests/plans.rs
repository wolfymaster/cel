mod common;

use cel_core::{PlanNodeId, PlanOp, PlanStatus};
use common::*;
use serde_json::Value;

fn pid(raw: &str) -> PlanNodeId {
    PlanNodeId::new(raw).expect("plan node id")
}

/// Plan `ship` with one task, `build`, between `start` and `complete`.
fn app_with_plan() -> std::sync::Arc<cel_app::LiveApp> {
    let app = app_with_base();
    app.create_plan("ship", "Ship <it>", "Get it out").expect("plan");
    app.apply_plan_ops(
        "ship",
        &[
            PlanOp::AddNode { id: pid("build"), title: "Build the thing".to_owned(), notes: "careful".to_owned() },
            PlanOp::RemoveEdge { from: pid("start"), to: pid("complete") },
            PlanOp::AddEdge { from: pid("start"), to: pid("build") },
            PlanOp::AddEdge { from: pid("build"), to: pid("complete") },
        ],
    )
    .expect("ops");
    app
}

async fn get(served: &Served, path: &str) -> reqwest::Response {
    reqwest::get(served.url(path)).await.expect("request")
}

#[tokio::test]
async fn test_plans_list_shows_titles_and_progress() {
    let served = serve(app_with_plan()).await;
    let response = get(&served, "/plans").await;
    assert_eq!(response.status(), 200);
    let html = response.text().await.expect("body");
    assert!(html.contains(r#"href="/plans/ship""#) && html.contains("0 of 1 done"), "{html}");
    assert!(html.contains("Ship &lt;it&gt;") && !html.contains("Ship <it>"));
}

#[tokio::test]
async fn test_plans_list_is_friendly_when_empty() {
    let served = serve(app_with_base()).await;
    let html = get(&served, "/plans").await.text().await.expect("body");
    assert!(html.contains("No plans yet"));
}

#[tokio::test]
async fn test_plan_page_draws_nodes_with_statuses_and_inspector() {
    let served = serve(app_with_plan()).await;
    let html = get(&served, "/plans/ship").await.text().await.expect("body");
    assert!(html.contains("Build the thing") && html.contains("careful"), "{html}");
    assert!(html.contains(r#"id="pn-build" class="pn task proposed ready""#), "build is on the frontier: {html}");
    assert!(html.contains("plan-root") && html.contains("/plans/ship/stream"));
    assert!(html.contains(r#"href="/""#) && html.contains(r#"href="/plans""#), "navigation back");
}

#[tokio::test]
async fn test_diagram_page_links_to_plans() {
    let served = serve(app_with_base()).await;
    let html = get(&served, "/").await.text().await.expect("body");
    assert!(html.contains(r#"href="/plans""#));
}

#[tokio::test]
async fn test_unknown_plan_is_a_404_in_the_error_envelope() {
    let served = serve(app_with_base()).await;
    for path in ["/plans/nope", "/plans/nope/stream"] {
        let response = get(&served, path).await;
        assert_eq!(response.status(), 404, "{path}");
        let body: Value = response.json().await.expect("json");
        assert_eq!(body["error"]["code"], "unknown_plan");
    }
}

#[tokio::test]
async fn test_invalid_plan_name_is_a_400() {
    let served = serve(app_with_base()).await;
    let response = get(&served, "/plans/bad%20name").await;
    assert_eq!(response.status(), 400);
    assert_eq!(response.json::<Value>().await.expect("json")["error"]["code"], "invalid_plan_name");
}

async fn open_plan_stream(served: &Served, name: &str) -> SseReader {
    SseReader::open_path(served, &format!("/plans/{name}/stream")).await
}

#[tokio::test]
async fn test_plan_stream_rerenders_when_the_plan_changes() {
    let app = app_with_plan();
    let served = serve(app.clone()).await;
    let mut sse = open_plan_stream(&served, "ship").await;
    let first = sse.until("plan-root").await;
    assert!(first.contains("Build the thing") && first.contains("0 of 1 done"), "{first}");

    app.apply_plan_ops("ship", &[PlanOp::SetStatus { id: pid("build"), status: PlanStatus::InProgress }]).expect("go");
    let patched = sse.until("pn task in-progress").await;
    assert!(patched.contains("event: datastar-patch-elements") && patched.contains("in progress"), "{patched}");
}

#[tokio::test]
async fn test_plan_stream_ignores_other_plans() {
    let app = app_with_plan();
    let served = serve(app.clone()).await;
    let mut sse = open_plan_stream(&served, "ship").await;
    sse.until("plan-root").await;
    app.create_plan("other", "Other", "").expect("plan");
    app.apply_plan_ops("ship", &[PlanOp::SetDescription { description: "changed text".to_owned() }]).expect("ops");
    let next = sse.next_frame().await.expect("frame");
    assert!(next.contains("changed text"), "the other plan's event sent nothing: {next}");
}

#[tokio::test]
async fn test_posting_a_message_stores_it_and_tells_the_page_to_empty_the_chat_box() {
    let app = app_with_plan();
    let served = serve(app.clone()).await;
    let response = reqwest::Client::new()
        .post(served.url("/plans/ship/messages"))
        .json(&serde_json::json!({"chatText": "use postgres", "chatNode": "build"}))
        .send()
        .await
        .expect("post");
    assert_eq!(response.status(), 200);
    let body = response.text().await.expect("body");
    assert!(body.contains("datastar-patch-signals"), "{body}");
    assert!(body.contains(r#""chatText":"""#) && body.contains(r#""chatNode":"""#), "{body}");
    let messages = app.get_plan("ship").expect("plan").messages;
    assert_eq!((messages.len(), messages[0].text.as_str()), (1, "use postgres"));
    assert_eq!(messages[0].node.as_ref().map(PlanNodeId::as_str), Some("build"));

    let empty = reqwest::Client::new()
        .post(served.url("/plans/ship/messages"))
        .json(&serde_json::json!({"chatText": "  ", "chatNode": ""}))
        .send()
        .await
        .expect("post");
    assert_eq!(empty.status(), 400, "an empty message is refused and not stored");
    assert_eq!(app.get_plan("ship").expect("plan").messages.len(), 1);
}

#[tokio::test]
async fn test_chat_form_leaves_clearing_the_box_to_the_server() {
    let served = serve(app_with_plan()).await;
    let html = get(&served, "/plans/ship").await.text().await.expect("body");
    let form = html.split(r#"id="chat-form""#).nth(1).and_then(|rest| rest.split('>').next()).expect("form tag");
    assert!(form.contains("@post(") && !form.contains("= ''"), "{form}");
}
