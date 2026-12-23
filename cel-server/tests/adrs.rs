mod common;

use cel_core::{NewAdr, PlanNodeId, PlanOp};
use common::*;
use serde_json::{Value, json};

fn record(app: &cel_app::LiveApp, value: Value) -> cel_core::Id {
    let new: NewAdr = serde_json::from_value(value).expect("record");
    app.record_adr("decisions", &new).expect("recorded").adr.id
}

async fn body(served: &Served, path: &str) -> String {
    let response = reqwest::get(served.url(path)).await.expect("request");
    assert_eq!(response.status(), 200, "{path}");
    response.text().await.expect("body")
}

#[tokio::test]
async fn test_decisions_page_lists_layer_records_escaped_with_history_apart() {
    let app = app_with_base();
    app.create_layer("decisions").expect("layer");
    let old = record(&app, json!({"title": "Use <b>", "decision": "<script>", "reasoning": "r"}));
    let new = record(&app, json!({"title": "Use the bus", "decision": "d", "reasoning": "r", "supersedes": [old]}));
    let served = serve(app).await;

    let mut stream = SseReader::open(&served, json!({"layers": ["decisions"]})).await;
    let frame = stream.until(&format!(r#"id="n-{old}""#)).await;
    assert!(has_classes(&frame, &format!("n-{old}"), &["kind-adr", "retired"]), "{frame}");
    assert!(!has_classes(&frame, &format!("n-{new}"), &["retired"]), "{frame}");

    let html = body(&served, "/adrs").await;
    assert!(html.contains("Use &lt;b&gt;") && !html.contains("Use <b>") && html.contains("&lt;script&gt;"), "{html}");
    assert!(html.contains("on layer decisions"), "{html}");
    let at = |needle: String| html.find(&needle).unwrap_or_else(|| panic!("{needle} in {html}"));
    let history = at("<h2>History</h2>".to_owned());
    assert!(at(format!(r#"id="{new}""#)) < history && history < at(format!(r#"id="{old}""#)));
}

#[tokio::test]
async fn test_decisions_page_is_friendly_when_empty_and_linked_from_the_diagram() {
    let served = serve(app_with_base()).await;
    assert!(body(&served, "/adrs").await.contains("No decisions recorded yet"));
    assert!(body(&served, "/").await.contains(r#"href="/adrs""#));
}

#[tokio::test]
async fn test_plan_step_links_to_the_record_it_follows() {
    let app = app_with_base();
    app.create_plan("p", "P", "").expect("plan");
    let start = PlanNodeId::new("start").expect("id");
    let adr = cel_core::Id::new("adr-use-the-bus").expect("id");
    app.apply_plan_ops("p", &[PlanOp::LinkAdr { id: start, adr }]).expect("link");
    let served = serve(app).await;
    assert!(body(&served, "/plans/p").await.contains(r#"href="/adrs#adr-use-the-bus""#));
}
