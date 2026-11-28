mod common;

use canvas_app::{Anchor, AnnotationKind, AnnotationSeverity, NewAnnotation};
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
