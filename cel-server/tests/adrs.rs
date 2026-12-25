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
async fn test_decisions_table_lists_layer_records_escaped_with_retired_ones_last() {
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
    assert!(at(format!(r#"<tr id="{new}">"#)) < at(format!(r#"<tr id="{old}" class="retired">"#)));
}

#[tokio::test]
async fn test_decisions_search_needs_every_word_and_looks_everywhere() {
    let app = app_with_base();
    app.create_layer("decisions").expect("layer");
    record(&app, json!({"title": "Use the bus", "decision": "d", "reasoning": "Cheap TICKETS", "governs": ["api"]}));
    record(&app, json!({"title": "Walk", "decision": "d", "reasoning": "r", "status": "rejected"}));
    let served = serve(app).await;
    let table = [
        ("", true, true, "2 of 2"),
        ("tickets%20BUS", true, false, "1 of 2"),
        ("tickets%20walk", false, false, "0 of 2"),
        ("rejected", false, true, "1 of 2"),
        ("api%20name", true, false, "1 of 2"),
    ];
    for (search, bus, walk, count) in table {
        for route in ["/adrs", "/adr-rows"] {
            let html = body(&served, &format!("{route}?q={search}")).await;
            assert_eq!(html.contains(">Use the bus</a>"), bus, "{route} {search}: {html}");
            assert_eq!(html.contains(">Walk</a>"), walk, "{route} {search}: {html}");
            assert!(html.contains(count), "{route} {search}: {html}");
        }
    }
    let rows = body(&served, "/adr-rows").await;
    assert!(rows.starts_with(r#"<div id="adr-list">"#), "only what the search replaces: {rows}");
    let hostile = body(&served, "/adrs?q=%22%3E%3Cscript%3E").await;
    assert!(hostile.contains(r#"value="&quot;&gt;&lt;script&gt;""#) && hostile.contains("No decision matches"));
}

#[tokio::test]
async fn test_decision_page_shows_the_records_around_it() {
    let app = app_with_base();
    app.create_layer("decisions").expect("layer");
    let first = record(&app, json!({"title": "Walk <b>", "decision": "d", "reasoning": "r"}));
    let second = record(&app, json!({"title": "Cycle", "decision": "d", "reasoning": "r", "supersedes": [first]}));
    let third = record(
        &app,
        json!({"title": "Use the bus", "decision": "Take <i>", "reasoning": "r", "supersedes": [second], "governs": ["api"]}),
    );
    let beside = record(&app, json!({"title": "Buy a pass", "decision": "d", "reasoning": "r", "relates": [third]}));
    let next = record(
        &app,
        json!({"title": "Fly", "decision": "d", "reasoning": "r", "status": "proposed", "supersedes": [third]}),
    );
    let served = serve(app).await;

    let html = body(&served, &format!("/adrs/{third}")).await;
    let related = |relation: &str, id: &cel_core::Id| {
        html.contains(&format!(r#"<td class="fixed">{relation}</td><td><a href="/adrs/{id}">"#))
    };
    assert!(related("Supersedes", &second) && related("Earlier history", &first), "{html}");
    assert!(related("Related", &beside) && related("Would be superseded by", &next), "{html}");
    assert!(html.contains(r#"<a href="/node/api">api name</a>"#), "nodes go by name: {html}");
    assert!(html.contains("Take &lt;i&gt;") && !html.contains("<b>") && !html.contains("No longer in force"), "{html}");

    let old = body(&served, &format!("/adrs/{first}")).await;
    let follow = format!(r#"No longer in force.</strong> Follow <a href="/adrs/{third}">Use the bus</a> instead."#);
    assert!(old.contains(&follow), "the end of the chain, not its next step: {old}");

    for missing in ["adr-nope", "api"] {
        let response = reqwest::get(served.url(&format!("/adrs/{missing}"))).await.expect("request");
        assert_eq!(response.status(), 404, "{missing}");
    }
}

#[tokio::test]
async fn test_decisions_page_is_friendly_when_empty_and_linked_from_the_diagram() {
    let served = serve(app_with_base()).await;
    assert!(body(&served, "/adrs").await.contains("No decisions recorded yet"));
    assert!(body(&served, "/").await.contains(r#"href="/adrs""#));
}

#[tokio::test]
async fn test_plan_step_links_to_the_record_it_follows_by_its_title() {
    let app = app_with_base();
    app.create_plan("p", "P", "").expect("plan");
    app.create_layer("decisions").expect("layer");
    let known = record(&app, json!({"title": "Use the bus", "decision": "d", "reasoning": "r"}));
    let gone = cel_core::Id::new("adr-gone").expect("id");
    for adr in [known, gone] {
        let start = PlanNodeId::new("start").expect("id");
        app.apply_plan_ops("p", &[PlanOp::LinkAdr { id: start, adr }]).expect("link");
    }
    let served = serve(app).await;
    let html = body(&served, "/plans/p").await;
    assert!(html.contains(r#"<a href="/adrs/adr-use-the-bus">Use the bus</a>"#), "{html}");
    assert!(
        html.contains("adr-gone <span class=\"muted\">(not recorded)</span>"),
        "no link that leads nowhere: {html}"
    );
}
