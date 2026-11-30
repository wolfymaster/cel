mod common;

use cel_core::{NodePatch, Op};
use common::*;
use serde_json::json;

#[tokio::test]
async fn test_stream_sends_wholesale_snapshot_on_connect() {
    let app = app_with_base();
    let served = serve(app).await;
    let mut sse = SseReader::open(&served, json!({"layers": [], "focus": ""})).await;
    let containers = sse.until(r#"<g id="containers">"#).await;
    assert!(containers.contains("data: namespace svg"));
    let api = ["node", "container", "status-unchanged", "area-core", "drill"];
    assert!(has_classes(&containers, "n-api", &api), "{containers}");
    let edges = sse.until(r#"<g id="edges">"#).await;
    assert!(edges.contains("event: datastar-patch-elements") && edges.contains("data: namespace svg"));
    assert!(edges.contains(r#"id="e-e1""#));
    let nodes = sse.until(r#"<g id="nodes">"#).await;
    assert!(nodes.contains("data: namespace svg"));
    assert!(nodes.contains(r#"id="n-db""#) && nodes.contains(r#"id="n-handler""#), "the container holds its child");
    assert!(!nodes.contains("transform") && !containers.contains("transform") && !edges.contains("transform"));
}

fn app_with_edge_rule() -> std::sync::Arc<cel_app::LiveApp> {
    let app = app_with_base();
    let text = json!({"format": 1, "name": "no-calls", "engine": "predicate", "severity": "must",
        "message": "no calls", "spec": {"kind": "edge-filter", "when": [{"edge_kind": "calls"}]}});
    let rule = cel_core::RuleDef::from_json("rule", &text.to_string()).expect("rule");
    let rules = [(cel_core::RuleName::new("no-calls").expect("name"), rule)].into_iter().collect();
    app.set_base_cel(cel_core::Cel { manifest: None, guide: None, model: app.base(), rules }).expect("base");
    app
}

#[tokio::test]
async fn test_stream_draws_violations_unless_the_rules_signal_is_off() {
    let served = serve(app_with_edge_rule()).await;
    let mut on = SseReader::open(&served, json!({"layers": [], "focus": ""})).await;
    let edges = on.until(r#"<g id="edges">"#).await;
    assert!(has_classes(&edges, "e-e1", &["edge", "violation-must"]), "rules default to on: {edges}");
    let mut off = SseReader::open(&served, json!({"layers": [], "focus": "", "rules": false})).await;
    let edges = off.until(r#"<g id="edges">"#).await;
    assert!(!edges.contains("violation"), "{edges}");
}

#[tokio::test]
async fn test_stream_patches_active_layer_edit_by_id() {
    let app = app_with_base();
    app.create_layer("rel").expect("layer");
    let served = serve(app.clone()).await;
    let mut sse = SseReader::open(&served, json!({"layers": ["rel"], "focus": ""})).await;
    sse.until(r#"<g id="nodes">"#).await;

    app.apply_ops("rel", &[Op::AddNode { node: node("cache", None, &[]) }]).expect("ops");
    let appended = sse.until(r#"id="n-cache""#).await;
    assert!(appended.contains("event: datastar-patch-elements"));
    assert!(appended.contains("data: namespace svg"));
    assert!(appended.contains("data: selector #nodes") && appended.contains("data: mode append"));
    assert!(appended.contains("status-added"));

    let patch = NodePatch { name: Some("renamed".to_owned()), ..NodePatch::default() };
    app.apply_ops("rel", &[Op::UpdateNode { id: id("cache"), patch }]).expect("ops");
    let morphed = sse.until(r#">renamed</text>"#).await;
    assert!(morphed.contains("data: namespace svg") && !morphed.contains("data: mode"), "{morphed}");

    app.apply_ops("rel", &[Op::RemoveNode { id: id("cache") }]).expect("ops");
    let removed = sse.until("data: mode remove").await;
    assert!(removed.contains("data: selector #n-cache"), "{removed}");
}

#[tokio::test]
async fn test_stream_ignores_edits_of_inactive_layers() {
    let app = app_with_base();
    app.create_layer("rel").expect("layer");
    app.create_layer("other").expect("layer");
    let served = serve(app.clone()).await;
    let mut sse = SseReader::open(&served, json!({"layers": ["rel"], "focus": ""})).await;
    sse.until(r#"<g id="nodes">"#).await;
    sse.until(r#"id="layers""#).await;

    app.apply_ops("other", &[Op::AddNode { node: node("ghost", None, &[]) }]).expect("ops");
    app.apply_ops("rel", &[Op::AddNode { node: node("seen", None, &[]) }]).expect("ops");
    let frame = sse.until("n-seen").await;
    assert!(!frame.contains("ghost"));
}

#[tokio::test]
async fn test_stream_marks_conflict_when_second_layer_is_toggled_on() {
    let app = app_with_base();
    for (layer, name) in [("a", "from a"), ("b", "from b")] {
        app.create_layer(layer).expect("layer");
        let patch = NodePatch { name: Some(name.to_owned()), ..NodePatch::default() };
        app.apply_ops(layer, &[Op::UpdateNode { id: id("api"), patch }]).expect("ops");
    }
    let served = serve(app).await;

    let mut one = SseReader::open(&served, json!({"layers": ["a"], "focus": ""})).await;
    let nodes = one.until(r#"<g id="containers">"#).await;
    assert!(has_classes(&nodes, "n-api", &["status-modified", "area-core", "drill"]), "{nodes}");
    assert!(!classes_of(&nodes, "n-api").contains(&"conflict".to_owned()), "{nodes}");

    let mut both = SseReader::open(&served, json!({"layers": ["a", "b"], "focus": ""})).await;
    let nodes = both.until(r#"<g id="containers">"#).await;
    assert!(has_classes(&nodes, "n-api", &["status-modified", "area-core", "conflict", "drill"]), "{nodes}");
    assert!(nodes.contains("from b"), "later layer wins: {nodes}");
}

#[tokio::test]
async fn test_stream_focus_drills_into_children() {
    let served = serve(app_with_base()).await;
    let mut sse = SseReader::open(&served, json!({"layers": [], "focus": "api"})).await;
    let containers = sse.until(r#"<g id="containers">"#).await;
    assert!(has_classes(&containers, "n-api", &["frame"]), "the focus frames its children: {containers}");
    let edges = sse.until(r#"<g id="edges">"#).await;
    assert!(has_classes(&edges, "e-e1", &["edge", "context"]), "{edges}");
    let nodes = sse.until(r#"<g id="nodes">"#).await;
    assert!(has_classes(&nodes, "n-handler", &["leaf"]), "{nodes}");
    assert!(has_classes(&nodes, "n-db", &["context"]), "what api calls is shown outside it: {nodes}");
}

#[tokio::test]
async fn test_stream_answers_unrenderable_views_with_a_signal_reset() {
    let app = app_with_base();
    app.create_layer("rel").expect("layer");
    let served = serve(app).await;
    let cases = [
        (
            json!({"layers": ["nope", "rel", "rel"], "focus": ""}),
            r#"signals {"focus":"","layers":["rel"],"selected":""}"#,
        ),
        (json!({"layers": ["rel"], "focus": "missing"}), r#"signals {"focus":"","layers":["rel"],"selected":""}"#),
        (json!({"layers": [], "focus": "../x"}), r#"signals {"focus":"","layers":[],"selected":""}"#),
    ];
    for (signals, expected) in cases {
        let mut sse = SseReader::open(&served, signals.clone()).await;
        let frame = sse.next_frame().await.expect("reset frame");
        assert!(frame.contains("event: datastar-patch-signals") && frame.contains(expected), "{signals}: {frame}");
        assert!(sse.next_frame().await.is_none(), "the stream ends after the reset");
    }
}

#[tokio::test]
async fn test_stream_rejects_malformed_signals_with_the_error_envelope() {
    let served = serve(app_with_base()).await;
    let response = reqwest::Client::new()
        .get(served.url("/stream"))
        .query(&[("datastar", "{not json")])
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), 400);
    let body: serde_json::Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "invalid_signals");
}

#[tokio::test]
async fn test_unknown_routes_and_methods_use_the_error_envelope() {
    let served = serve(app_with_base()).await;
    let client = reqwest::Client::new();
    let missing = client.get(served.url("/nope")).send().await.expect("request");
    assert_eq!(missing.status(), 404);
    assert_eq!(missing.json::<serde_json::Value>().await.expect("json")["error"]["code"], "not_found");
    let wrong_method = client.post(served.url("/stream")).send().await.expect("request");
    assert_eq!(wrong_method.status(), 405);
    assert_eq!(wrong_method.json::<serde_json::Value>().await.expect("json")["error"]["code"], "method_not_allowed");
}

#[tokio::test]
async fn test_health_and_ready_answer_200_once_serving() {
    let served = serve(app_with_base()).await;
    let client = reqwest::Client::new();
    for (path, status) in [("/healthz", "ok"), ("/ready", "ready")] {
        let response = client.get(served.url(path)).send().await.expect("request");
        assert_eq!(response.status(), 200, "{path}");
        assert_eq!(response.json::<serde_json::Value>().await.expect("json")["status"], status, "{path}");
    }
}

#[tokio::test]
async fn test_stream_patches_the_layers_panel_when_a_change_count_moves() {
    let app = app_with_base();
    app.create_layer("rel").expect("layer");
    let served = serve(app.clone()).await;
    let mut sse = SseReader::open(&served, json!({"layers": ["rel"], "focus": ""})).await;
    let initial = sse.until(r#"id="layers""#).await;
    assert!(initial.contains("0 changes"), "{initial}");
    app.apply_ops("rel", &[Op::AddNode { node: node("cache", None, &[]) }]).expect("ops");
    let panel = sse.until(r#"id="layers""#).await;
    assert!(panel.contains("1 changes") && !panel.contains("data: namespace"), "{panel}");
}

#[tokio::test]
async fn test_stream_ends_and_server_exits_on_shutdown() {
    let served = serve(app_with_base()).await;
    let mut sse = SseReader::open(&served, json!({"layers": [], "focus": ""})).await;
    sse.until(r#"<g id="nodes">"#).await;
    served.shutdown.cancel();
    while sse.next_frame().await.is_some() {}
    let result = tokio::time::timeout(WAIT, served.task).await.expect("server exits in time").expect("join");
    result.expect("clean exit");
}

#[tokio::test]
async fn test_index_and_script_are_served() {
    let app = app_with_base();
    app.create_layer("rel").expect("layer");
    let served = serve(app).await;
    let page = reqwest::get(served.url("/")).await.expect("page").text().await.expect("text");
    assert!(page.contains("includes(&quot;rel&quot;)") && page.contains(r#"id="viewport""#));
    let script = reqwest::get(served.url("/datastar.js")).await.expect("script");
    assert_eq!(script.headers()["content-type"], "text/javascript; charset=utf-8");
    assert!(script.headers()["cache-control"].to_str().expect("ascii").contains("max-age"));
    assert!(script.text().await.expect("text").starts_with("// Datastar v1.0.5"));
}

#[tokio::test]
async fn test_page_urls_name_the_level_and_the_layers() {
    let app = app_with_base();
    app.create_layer("rel").expect("layer");
    let served = serve(app).await;
    let get = |path: &str| {
        let url = served.url(path);
        async move { reqwest::get(url).await.expect("page") }
    };
    let top = get("/").await.text().await.expect("text");
    assert!(top.contains("&quot;layers&quot;:[]") && top.contains("&quot;focus&quot;:&quot;&quot;"), "{top}");
    let drilled = get("/node/api?layer=rel&layer=nope").await;
    assert_eq!(drilled.status(), 200);
    let drilled = drilled.text().await.expect("text");
    for signal in [
        "&quot;layers&quot;:[&quot;rel&quot;]",
        "&quot;focus&quot;:&quot;api&quot;",
        "&quot;_trail&quot;:[&quot;&quot;]",
    ] {
        assert!(drilled.contains(signal), "{signal}: {drilled}");
    }
    let stale = get("/node/gone").await.text().await.expect("text");
    assert!(stale.contains("&quot;focus&quot;:&quot;&quot;"), "a node that is gone opens the top level: {stale}");
}
