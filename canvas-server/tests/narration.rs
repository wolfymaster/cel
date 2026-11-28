mod common;

use std::sync::Arc;

use canvas_app::{
    Anchor, Annotation, AnnotationKind, AnnotationSeverity, AnnotationStatus, AppConfig, InMemoryLayerStore,
    LayerStore, NewAnnotation,
};
use common::*;
use serde_json::json;

fn note(anchor: Anchor, severity: AnnotationSeverity, text: &str) -> NewAnnotation {
    NewAnnotation { anchor, kind: AnnotationKind::Risk, severity, text: text.to_owned(), author: "agent-1".to_owned() }
}

#[tokio::test]
async fn test_narration_page_has_an_empty_banner_slot_and_the_stream_fills_it() {
    let app = app_with_base();
    app.create_layer("rel").expect("layer");
    app.set_layer_description("rel", "Splits the api from <b>billing</b>", "agent-1").expect("description");
    app.annotate("rel", note(Anchor::Layer, AnnotationSeverity::Must, "no rollback plan")).expect("annotation");
    let served = serve(app.clone()).await;

    let page = reqwest::get(served.url("/")).await.expect("page").text().await.expect("text");
    assert!(page.contains(r#"<div id="narration-banner"></div>"#), "the shell carries an empty slot");
    assert!(page.contains("&quot;_bannerHidden&quot;:false") && page.contains("canvas.bannerHidden"), "{page}");

    let mut sse = SseReader::open(&served, json!({"layers": ["rel"], "focus": ""})).await;
    let banner = sse.until(r#"id="narration-banner""#).await;
    assert!(!banner.contains("namespace svg"), "{banner}");
    assert!(banner.contains("Splits the api from &lt;b&gt;billing&lt;/b&gt;"), "{banner}");
    assert!(banner.contains("no rollback plan") && banner.contains("note-must"), "{banner}");

    app.set_layer_description("rel", "Now only the api", "agent-2").expect("description");
    let patched = sse.until("Now only the api").await;
    assert!(patched.contains(r#"id="narration-banner""#) && patched.contains("agent-2"), "{patched}");
    assert!(!patched.contains("namespace svg"), "{patched}");
}

#[tokio::test]
async fn test_narration_banner_is_empty_without_active_layers() {
    let app = app_with_base();
    app.create_layer("rel").expect("layer");
    app.set_layer_description("rel", "hidden while the layer is off", "agent-1").expect("description");
    let served = serve(app).await;
    let mut sse = SseReader::open(&served, json!({"layers": [], "focus": ""})).await;
    let banner = sse.until(r#"id="narration-banner""#).await;
    assert!(banner.contains(r#"<div id="narration-banner"></div>"#), "{banner}");
}

const HOSTILE: &str = "<script>alert(\"x\")</script></title>'&\nsecond line";

#[tokio::test]
async fn test_narration_badges_ride_with_their_elements_and_patch_on_change() {
    let app = app_with_base();
    app.create_layer("rel").expect("layer");
    app.annotate("rel", note(Anchor::Node(id("db")), AnnotationSeverity::Should, HOSTILE)).expect("node note");
    app.annotate("rel", note(Anchor::Edge(id("e1")), AnnotationSeverity::Must, "edge risk")).expect("edge note");
    let served = serve(app.clone()).await;
    let mut sse = SseReader::open(&served, json!({"layers": ["rel"], "focus": ""})).await;
    let edges = sse.until(r#"<g id="edges">"#).await;
    let nodes = sse.until(r#"<g id="nodes">"#).await;
    assert!(nodes.contains("badge-should") && nodes.contains(">1</text>"), "{nodes}");
    assert!(
        nodes.contains("should risk: &lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;&lt;/title&gt;&#39;&amp;"),
        "{nodes}"
    );
    assert!(!nodes.contains("<script>") && !nodes.contains("second line"), "{nodes}");
    assert!(edges.contains("badge-must") && edges.contains("must risk: edge risk"), "{edges}");

    app.annotate("rel", note(Anchor::Node(id("db")), AnnotationSeverity::Must, "second")).expect("another");
    let patched = sse.until(r#"id="n-db""#).await;
    assert!(patched.contains("data: namespace svg") && patched.contains("badge-must"), "{patched}");
    assert!(patched.contains(">2</text>") && !patched.contains(r#"id="n-api""#), "only the touched node: {patched}");
}

#[tokio::test]
async fn test_narration_sidebar_lists_annotations_escaped_and_updates_on_status_change() {
    let app = app_with_base();
    app.create_layer("rel").expect("layer");
    let added = app.annotate("rel", note(Anchor::Node(id("db")), AnnotationSeverity::Must, HOSTILE)).expect("note");
    let served = serve(app.clone()).await;
    let mut sse = SseReader::open(&served, json!({"layers": ["rel"], "focus": ""})).await;
    let sidebar = sse.until(r#"id="sidebar-body""#).await;
    assert!(sidebar.contains(r#"<div class="annotations">"#) && sidebar.contains("node:db"), "{sidebar}");
    assert!(sidebar.contains("&lt;script&gt;alert(&quot;x&quot;)"), "{sidebar}");
    assert!(!sidebar.contains("<script>") && !sidebar.contains("namespace svg"), "{sidebar}");

    app.set_annotation_status("rel", &added.id, canvas_app::AnnotationStatus::Resolved, "bob").expect("resolve");
    let patched = sse.until("resolved by bob").await;
    assert!(patched.contains(r#"id="sidebar-body""#), "{patched}");
}

#[tokio::test]
async fn test_narration_banner_and_badges_rerender_when_a_record_arrives() {
    let store = Arc::new(InMemoryLayerStore::new());
    let app = app_over_store(store.clone(), AppConfig::default());
    app.create_layer("rel").expect("layer");
    app.set_layer_description("rel", "Local words", "agent-1").expect("description");
    let served = serve(app.clone()).await;
    let mut sse = SseReader::open(&served, json!({"layers": ["rel"], "focus": ""})).await;
    let banner = sse.until(r#"id="narration-banner""#).await;
    assert!(banner.contains("Local words"), "{banner}");

    app.record_arrived("ghost").expect("an unknown layer is not an error");

    let mut record = store.get("rel").expect("read").expect("record");
    let mut description = record.narration.description.clone().expect("description");
    description.text = "Words from the remote".to_owned();
    record.narration.description = Some(description);
    record.narration.annotations.push(Annotation {
        id: id("remote-note"),
        anchor: Anchor::Node(id("db")),
        kind: AnnotationKind::Risk,
        severity: AnnotationSeverity::Must,
        status: AnnotationStatus::Open,
        status_by: None,
        text: "remote risk".to_owned(),
        author: "teammate".to_owned(),
        created_at: 1,
        updated_at: 1,
    });
    store.put(record).expect("write behind the app's back");
    app.record_arrived("rel").expect("arrived");

    let patched = sse.until("Words from the remote").await;
    assert!(patched.contains(r#"id="narration-banner""#), "{patched}");
    let badge = sse.until(r#"id="n-db""#).await;
    assert!(badge.contains("badge-must") && badge.contains("must risk: remote risk"), "{badge}");
}
