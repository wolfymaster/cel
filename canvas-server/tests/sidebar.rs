mod common;

use canvas_core::{NodePatch, Op};
use common::*;
use serde_json::json;

/// What the browser decodes from an HTML attribute value.
fn unescape(text: &str) -> String {
    text.replace("&quot;", "\"").replace("&#39;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// The text between `start` and the next `end` after it.
fn between<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
    let from = text.find(start).unwrap_or_else(|| panic!("no {start:?} in {text}")) + start.len();
    text[from..].split(end).next().expect("end")
}

fn app_with_nested_changes() -> std::sync::Arc<canvas_app::LiveApp> {
    let app = app_with_base();
    app.create_layer("rel").expect("layer");
    let patch = NodePatch { name: Some("renamed handler".to_owned()), ..NodePatch::default() };
    let ops = [
        Op::UpdateNode { id: id("handler"), patch },
        Op::AddNode { node: node("cache", Some("api"), &[]) },
        Op::AddEdge { edge: edge("e2", "handler", "cache") },
    ];
    app.apply_ops("rel", &ops).expect("ops");
    app
}

/// The `(focus, reference)` literals of every row click handler in a sidebar patch.
fn row_clicks(sidebar: &str) -> Vec<(String, String)> {
    sidebar
        .split(r#"data-on:click="if ($focus !== "#)
        .skip(1)
        .map(|rest| {
            let click = unescape(&format!("if ($focus !== {}", rest.split('"').next().expect("handler")));
            let literals: Vec<&str> = click.split('"').skip(1).step_by(2).collect();
            // The focus appears in the test and the assignment, then the reference, then the reveal detail.
            (literals[0].to_owned(), literals[2].to_owned())
        })
        .collect()
}

#[tokio::test]
async fn test_sidebar_row_click_opens_the_focus_and_rings_the_selected_element() {
    let served = serve(app_with_nested_changes()).await;
    let mut sse = SseReader::open(&served, json!({"layers": ["rel"], "focus": ""})).await;
    let sidebar = sse.until(r#"id="sidebar-body""#).await;
    assert!(!sidebar.contains("namespace svg"), "{sidebar}");
    let clicks = row_clicks(&sidebar);
    assert!(clicks.len() >= 3, "a modified node, an added node and an added edge: {clicks:?}");
    assert!(clicks.iter().any(|(_, reference)| reference.starts_with("edge:")), "{clicks:?}");

    for (focus, reference) in clicks {
        assert_eq!(focus, "api", "a nested change opens its parent: {reference}");
        let mut clicked =
            SseReader::open(&served, json!({"layers": ["rel"], "focus": focus, "selected": reference})).await;
        let mut seen = String::new();
        while !(seen.contains(r#"<g id="nodes">"#) && seen.contains(r#"<rect id="selection""#)) {
            seen.push_str(&clicked.next_frame().await.expect("snapshot"));
        }
        let extent = between(&seen, r#"<rect id="extent""#, "/>");
        assert!(extent.contains(&format!(r#"data-view="{focus}""#)), "{reference}: {extent}");
        let ring = between(&seen, r#"<rect id="selection""#, "/>");
        let (ring_focus, dom_id) = between(ring, r#"data-select=""#, "\"").split_once('|').expect("focus|dom id");
        assert_eq!(ring_focus, focus);
        for attr in ["x", "y", "width", "height"] {
            let value = between(ring, &format!(" {attr}=\""), "\"");
            assert!(value.parse::<f64>().is_ok(), "{reference}: {attr}={value}");
        }
        assert!(seen.contains(&format!(r#"id="{dom_id}""#)), "{reference}: {dom_id} is drawn");
    }
}

#[tokio::test]
async fn test_sidebar_patches_keep_svg_and_html_namespaces_apart_over_the_wire() {
    let served = serve(app_with_nested_changes()).await;
    let mut sse =
        SseReader::open(&served, json!({"layers": ["rel"], "focus": "api", "selected": "node:handler"})).await;
    let mut frames = Vec::new();
    while !frames.iter().any(|f: &String| f.contains(r#"id="sidebar-body""#)) {
        frames.push(sse.next_frame().await.expect("frame"));
    }
    assert!(frames.iter().any(|f| f.contains("data-select=")), "the ring is sent");
    for frame in &frames {
        assert!(!frame.contains(r#"id="viewport""#), "{frame}");
        let drawn = frame.contains("<g") || frame.contains("<rect");
        if frame.contains(r#"id="sidebar-body""#) {
            assert!(!frame.contains("namespace svg") && !frame.contains("<g ") && !frame.contains("<rect"), "{frame}");
        } else if drawn {
            assert!(frame.contains("data: namespace svg"), "{frame}");
        }
    }
}

#[tokio::test]
async fn test_sidebar_edit_to_an_active_layer_repatches_the_body_with_the_new_row() {
    let app = app_with_nested_changes();
    let served = serve(app.clone()).await;
    let mut sse = SseReader::open(&served, json!({"layers": ["rel"], "focus": ""})).await;
    let first = sse.until(r#"id="sidebar-body""#).await;
    assert!(!first.contains("fresh name"), "{first}");

    app.apply_ops("rel", &[Op::AddNode { node: node("fresh", Some("api"), &[]) }]).expect("ops");
    let patched = sse.until("fresh name").await;
    assert!(patched.contains(r#"id="sidebar-body""#), "the row arrives in a sidebar patch: {patched}");
    assert!(patched.contains(r#"<span class="count added">"#), "{patched}");
}
