//! What agents say about the layers in view, as the page shows it: the banner above the diagram
//! with each active layer's description and layer-level annotations, and the badges that count the
//! open annotations of a drawn node or edge.
//!
//! Descriptions and annotations are written by agents, so every string in them is untrusted and
//! goes through `esc`. Nothing of them is used as a DOM id.

use canvas_app::{Anchor, Annotation, AnnotationStatus, NarrationView};

use crate::page::{banner_toggle_handler, utc_time_of_day};
use crate::render::esc;

/// DOM id of the banner, the only element of it the server patches.
pub const BANNER_ID: &str = "narration-banner";
/// DOM id of the part of the banner the toggle hides.
const BANNER_BODY_ID: &str = "banner-body";
/// What the stale marker says when hovered.
const STALE_TITLE: &str = "the layer changed after this was written";
/// A layer in the view and what was said about it.
#[derive(Clone, Copy, Debug)]
pub struct LayerNarration<'a> {
    pub name: &'a str,
    pub view: &'a NarrationView,
}

fn is_open_layer_note(annotation: &Annotation) -> bool {
    annotation.anchor == Anchor::Layer && annotation.status == AnnotationStatus::Open
}

fn note_html(annotation: &Annotation) -> String {
    format!(
        r#"<li class="note note-{severity}"><span class="severity">{severity}</span><span class="kind">{kind}</span><span class="note-text">{text}</span><span class="note-author">{author}</span></li>"#,
        severity = annotation.severity,
        kind = annotation.kind,
        text = esc(&annotation.text),
        author = esc(&annotation.author),
    )
}

/// One layer's block, or nothing when it has neither a description nor an open layer-level
/// annotation.
fn layer_html(layer: &LayerNarration) -> Option<String> {
    let notes: Vec<&Annotation> =
        layer.view.annotations.iter().map(|view| &view.annotation).filter(|a| is_open_layer_note(a)).collect();
    if layer.view.description.is_none() && notes.is_empty() {
        return None;
    }
    let mut out = format!(r#"<article class="banner-layer"><h3 class="banner-name">{}</h3>"#, esc(layer.name));
    if let Some(shown) = &layer.view.description {
        let stale = if shown.stale {
            format!(r#" <span class="stale" title="{}">stale</span>"#, esc(STALE_TITLE))
        } else {
            String::new()
        };
        out.push_str(&format!(
            r#"<p class="banner-text">{}</p><p class="banner-meta">{} at {}{stale}</p>"#,
            esc(&shown.description.text),
            esc(&shown.description.author),
            utc_time_of_day(shown.description.updated_at),
        ));
    }
    if !notes.is_empty() {
        out.push_str(r#"<ul class="banner-notes">"#);
        out.extend(notes.into_iter().map(note_html));
        out.push_str("</ul>");
    }
    out.push_str("</article>");
    Some(out)
}

/// The whole `#narration-banner` for the active `layers` in toggle order. With nothing to say it
/// is an empty element, so the banner takes no room. The toggle's state is the page's
/// `$_bannerHidden` signal, which the server never sees.
pub fn banner_html(layers: &[LayerNarration]) -> String {
    let blocks: String = layers.iter().filter_map(layer_html).collect();
    if blocks.is_empty() {
        return format!(r#"<div id="{BANNER_ID}"></div>"#);
    }
    format!(
        concat!(
            r#"<section id="{id}" class="banner" aria-label="Layer descriptions">"#,
            r#"<button type="button" class="banner-toggle" aria-controls="{body}" "#,
            r#"data-attr="{{'aria-expanded': $_bannerHidden ? 'false' : 'true'}}" data-on:click="{toggle}" "#,
            r#"data-text="$_bannerHidden ? 'Show description' : 'Hide description'">Hide description</button>"#,
            r#"<div id="{body}" data-preserve-attr="style" data-show="!$_bannerHidden">{blocks}</div></section>"#,
        ),
        id = BANNER_ID,
        body = BANNER_BODY_ID,
        toggle = esc(&banner_toggle_handler()),
        blocks = blocks,
    )
}

#[cfg(test)]
pub(crate) mod fixtures {
    use canvas_app::{
        Anchor, Annotation, AnnotationKind, AnnotationSeverity, AnnotationStatus, AnnotationView, Description,
        DescriptionView, NarrationView,
    };

    use crate::testing::id;

    pub const HOSTILE: &str = "<script>alert(\"x\")</script></title>'&\nsecond line";

    pub fn annotation(raw: &str, anchor: Anchor, severity: AnnotationSeverity, text: &str) -> Annotation {
        Annotation {
            id: id(raw),
            anchor,
            kind: AnnotationKind::Risk,
            severity,
            status: AnnotationStatus::Open,
            status_by: None,
            text: text.to_owned(),
            author: "agent-1".to_owned(),
            created_at: 0,
            updated_at: 0,
        }
    }

    pub fn viewed(annotation: Annotation) -> AnnotationView {
        AnnotationView { annotation, orphaned: false }
    }

    pub fn described(text: &str, stale: bool) -> DescriptionView {
        DescriptionView {
            description: Description {
                text: text.to_owned(),
                author: "agent-1".to_owned(),
                updated_at: 1_764_252_202_000,
                changes_digest: String::new(),
            },
            stale,
        }
    }

    pub fn narration(description: Option<DescriptionView>, annotations: Vec<AnnotationView>) -> NarrationView {
        NarrationView { description, annotations }
    }
}

#[cfg(test)]
mod tests {
    use canvas_app::{AnnotationSeverity, AnnotationStatus};

    use super::fixtures::*;
    use super::*;

    fn banner_of(layers: &[(&str, &NarrationView)]) -> String {
        let layers: Vec<LayerNarration> = layers.iter().map(|(name, view)| LayerNarration { name, view }).collect();
        banner_html(&layers)
    }

    #[test]
    fn test_banner_html_is_empty_when_there_is_nothing_to_say() {
        let silent = narration(None, Vec::new());
        let node_only = narration(
            None,
            vec![viewed(annotation("n1", Anchor::Node(crate::testing::id("a")), AnnotationSeverity::Must, "x"))],
        );
        let mut resolved = annotation("l1", Anchor::Layer, AnnotationSeverity::Must, "done");
        resolved.status = AnnotationStatus::Resolved;
        let resolved = narration(None, vec![viewed(resolved)]);
        let cases: Vec<(&str, Vec<(&str, &NarrationView)>)> = vec![
            ("no layers", vec![]),
            ("a layer without narration", vec![("rel", &silent)]),
            ("only element annotations", vec![("rel", &node_only)]),
            ("only a resolved layer annotation", vec![("rel", &resolved)]),
        ];
        for (name, layers) in cases {
            assert_eq!(banner_of(&layers), format!(r#"<div id="{BANNER_ID}"></div>"#), "{name}");
        }
    }

    #[test]
    fn test_banner_html_shows_description_author_time_and_stale_marker() {
        let fresh = narration(Some(described("Splits billing.\nSecond line.", false)), Vec::new());
        let html = banner_of(&[("rel", &fresh)]);
        assert!(html.starts_with(&format!(r#"<section id="{BANNER_ID}""#)), "{html}");
        assert!(html.contains(r#"<h3 class="banner-name">rel</h3>"#), "{html}");
        assert!(html.contains("Splits billing.\nSecond line."), "newlines survive for pre-wrap: {html}");
        assert!(html.contains("agent-1 at 14:03:22 UTC"), "{html}");
        assert!(!html.contains("stale"), "{html}");

        let stale = narration(Some(described("Old.", true)), Vec::new());
        let html = banner_of(&[("rel", &stale)]);
        assert!(html.contains(r#"<span class="stale" title="the layer changed after this was written">stale</span>"#));
    }

    #[test]
    fn test_banner_html_lists_open_layer_annotations_with_kind_and_severity() {
        let view = narration(
            None,
            vec![
                viewed(annotation("l1", Anchor::Layer, AnnotationSeverity::Must, "no rollback plan")),
                viewed(annotation("l2", Anchor::Layer, AnnotationSeverity::Info, "fyi")),
                viewed(annotation("n1", Anchor::Node(crate::testing::id("a")), AnnotationSeverity::Must, "elsewhere")),
            ],
        );
        let html = banner_of(&[("rel", &view)]);
        assert!(html.contains(r#"<li class="note note-must"><span class="severity">must</span><span class="kind">risk</span><span class="note-text">no rollback plan</span>"#), "{html}");
        assert!(html.contains(r#"class="note note-info""#) && !html.contains("elsewhere"), "{html}");
    }

    #[test]
    fn test_banner_html_has_one_block_per_layer_with_something_to_say_in_order() {
        let a = narration(Some(described("first", false)), Vec::new());
        let quiet = narration(None, Vec::new());
        let b = narration(Some(described("second", false)), Vec::new());
        let html = banner_of(&[("zeta", &a), ("quiet", &quiet), ("alpha", &b)]);
        assert_eq!(html.matches("<article").count(), 2, "{html}");
        assert!(html.find("zeta").expect("zeta") < html.find("alpha").expect("alpha"), "{html}");
        assert!(!html.contains("quiet"), "{html}");
    }

    #[test]
    fn test_banner_html_toggle_follows_the_hidden_signal() {
        let view = narration(Some(described("x", false)), Vec::new());
        let html = banner_of(&[("rel", &view)]);
        assert!(html.contains("$_bannerHidden = !$_bannerHidden"), "{html}");
        assert!(html.contains(r#"data-show="!$_bannerHidden""#) && html.contains("Show description"), "{html}");
    }

    #[test]
    fn test_banner_html_escapes_hostile_text() {
        let view = narration(
            Some(described(HOSTILE, false)),
            vec![viewed(annotation("l1", Anchor::Layer, AnnotationSeverity::Must, HOSTILE))],
        );
        let html = banner_of(&[(HOSTILE, &view)]);
        assert!(!html.contains("<script>") && !html.contains("</title>"), "{html}");
        assert_eq!(
            html.matches("&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;&lt;/title&gt;&#39;&amp;").count(),
            3,
            "{html}"
        );
    }
}
