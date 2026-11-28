//! What agents say about the layers in view, as the page shows it: the banner above the diagram
//! with each active layer's description and layer-level annotations, and the badges that count the
//! open annotations of a drawn node or edge.
//!
//! Descriptions and annotations are written by agents, so every string in them is untrusted and
//! goes through `esc`. Nothing of them is used as a DOM id.

use std::collections::BTreeMap;

use canvas_app::{Anchor, Annotation, AnnotationKind, AnnotationSeverity, AnnotationStatus, NarrationView};
use canvas_core::Ref;

use crate::page::utc_time_of_day;
use crate::render::esc;
use crate::scene::{Scene, World};

/// DOM id of the banner, the only element of it the server patches.
pub const BANNER_ID: &str = "narration-banner";
/// DOM id of the part of the banner the toggle hides; the page's toggle button names it in `aria-controls`.
pub(crate) const BANNER_BODY_ID: &str = "banner-body";
/// Most open layer-level annotations the banner lists per layer, most severe first; the rest are
/// counted. The banner sits above the diagram and scrolls within 30vh, so a long list would bury
/// the layer's description and be resent on every stream patch for nobody to read.
const BANNER_NOTES_PER_LAYER: usize = 8;
/// What the stale marker says when hovered.
const STALE_TITLE: &str = "the layer changed after this was written";
/// Longest first line of an annotation shown in a tooltip before it is cut.
pub(crate) const FIRST_LINE_MAX_CHARS: usize = 120;
/// Radius of a badge's circle.
const BADGE_RADIUS: f64 = 9.0;
/// Most annotations a badge's tooltip lists; the rest are counted.
const BADGE_TITLE_LINES: usize = 8;

/// A layer in the view and what was said about it.
#[derive(Clone, Copy, Debug)]
pub struct LayerNarration<'a> {
    pub name: &'a str,
    pub view: &'a NarrationView,
}

/// The first non-blank line of `text`, cut to `FIRST_LINE_MAX_CHARS` with an ellipsis.
pub(crate) fn first_line(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
    if line.chars().count() <= FIRST_LINE_MAX_CHARS {
        return line.to_owned();
    }
    let cut: String = line.chars().take(FIRST_LINE_MAX_CHARS).collect();
    format!("{cut}\u{2026}")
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
    let mut notes: Vec<&Annotation> =
        layer.view.annotations.iter().map(|view| &view.annotation).filter(|a| is_open_layer_note(a)).collect();
    notes.sort_by_key(|annotation| std::cmp::Reverse(annotation.severity));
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
        let hidden = notes.len().saturating_sub(BANNER_NOTES_PER_LAYER);
        out.push_str(r#"<ul class="banner-notes">"#);
        out.extend(notes.into_iter().take(BANNER_NOTES_PER_LAYER).map(note_html));
        out.push_str("</ul>");
        if hidden > 0 {
            out.push_str(&format!(r#"<p class="banner-meta">+{hidden} more</p>"#));
        }
    }
    out.push_str("</article>");
    Some(out)
}

/// The whole `#narration-banner` for the active `layers` in toggle order. With nothing to say it
/// is an empty element, so the banner takes no room and the page's static toggle (see `page`) hides
/// itself. The toggle's state is the page's `$_bannerHidden` signal, which the server never sees.
pub fn banner_html(layers: &[LayerNarration]) -> String {
    let blocks: String = layers.iter().filter_map(layer_html).collect();
    if blocks.is_empty() {
        return format!(r#"<div id="{BANNER_ID}"></div>"#);
    }
    format!(
        concat!(
            r#"<section id="{id}" class="banner" aria-label="Layer descriptions">"#,
            r#"<div id="{body}" data-preserve-attr="style" data-show="!$_bannerHidden">{blocks}</div></section>"#,
        ),
        id = BANNER_ID,
        body = BANNER_BODY_ID,
        blocks = blocks,
    )
}

/// One open annotation as a badge's tooltip lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub kind: AnnotationKind,
    pub severity: AnnotationSeverity,
    pub first_line: String,
}

/// The open annotations on drawn elements, keyed by the DOM id of the element that draws them.
/// A node whose own box is not drawn here (it sits inside a container the depth cuts off) counts
/// toward its nearest drawn ancestor; an edge counts only where it is drawn itself, since several
/// edges fold into one link and the fold has no single owner to credit. Orphaned annotations and
/// annotations on the layer itself belong to no element.
pub fn badge_notes(scene: &Scene, world: &World, layers: &[LayerNarration]) -> BTreeMap<String, Vec<Note>> {
    let mut notes: BTreeMap<String, Vec<Note>> = BTreeMap::new();
    for annotation in layers.iter().flat_map(|layer| &layer.view.annotations) {
        if annotation.orphaned || annotation.annotation.status != AnnotationStatus::Open {
            continue;
        }
        let drawn = match &annotation.annotation.anchor {
            Anchor::Layer => None,
            Anchor::Node(id) => std::iter::once(id.clone())
                .chain(world.ancestors(id))
                .find_map(|candidate| scene.drawn(&Ref::Node(candidate))),
            Anchor::Edge(id) => scene.drawn(&Ref::Edge(id.clone())),
        };
        let Some(dom) = drawn.and_then(|drawn| scene.dom_id(&drawn)) else {
            continue;
        };
        let source = &annotation.annotation;
        notes.entry(dom).or_default().push(Note {
            kind: source.kind,
            severity: source.severity,
            first_line: first_line(&source.text),
        });
    }
    notes
}

/// The badge for `notes` centred on `(x, y)`: a circle with the count, classed by the highest
/// severity, and a tooltip with each annotation's first line. Empty for no notes. Positions are
/// absolute, like every other coordinate in the drawing.
pub fn badge_markup(x: f64, y: f64, notes: &[Note]) -> String {
    let Some(highest) = notes.iter().map(|note| note.severity).max() else {
        return String::new();
    };
    let mut lines: Vec<String> = notes
        .iter()
        .take(BADGE_TITLE_LINES)
        .map(|note| format!("{} {}: {}", note.severity, note.kind, note.first_line))
        .collect();
    if notes.len() > BADGE_TITLE_LINES {
        lines.push(format!("+{} more", notes.len() - BADGE_TITLE_LINES));
    }
    format!(
        r#"<g class="badge badge-{highest}"><title>{title}</title><circle cx="{x:.1}" cy="{y:.1}" r="{BADGE_RADIUS:.1}"/><text x="{x:.1}" y="{y:.1}">{count}</text></g>"#,
        title = esc(&lines.join("\n")),
        count = notes.len(),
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
    fn test_banner_html_body_follows_the_hidden_signal_and_holds_no_toggle() {
        let view = narration(Some(described("x", false)), Vec::new());
        let html = banner_of(&[("rel", &view)]);
        assert!(
            html.contains(&format!(r#"id="{BANNER_BODY_ID}" data-preserve-attr="style" data-show="!$_bannerHidden""#)),
            "{html}"
        );
        assert!(!html.contains("<button"), "the toggle is in the page shell: {html}");
    }

    #[test]
    fn test_banner_html_caps_layer_notes_most_severe_first() {
        let mut views: Vec<_> = (0..BANNER_NOTES_PER_LAYER + 2)
            .map(|n| viewed(annotation(&format!("i{n}"), Anchor::Layer, AnnotationSeverity::Info, "minor")))
            .collect();
        views.push(viewed(annotation("m", Anchor::Layer, AnnotationSeverity::Must, "urgent")));
        let html = banner_of(&[("rel", &narration(None, views))]);
        assert_eq!(html.matches(r#"<li class="note"#).count(), BANNER_NOTES_PER_LAYER, "{html}");
        assert!(html.contains("urgent"), "the most severe survives the cap: {html}");
        assert!(html.contains(r#"<p class="banner-meta">+3 more</p>"#), "{html}");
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

    use canvas_app::AnnotationKind;
    use canvas_core::{Edge, Kind, Model};

    use crate::scene::scene;
    use crate::testing::{id, node};

    fn note(severity: AnnotationSeverity, first_line: &str) -> Note {
        Note { kind: AnnotationKind::Risk, severity, first_line: first_line.to_owned() }
    }

    #[test]
    fn test_badge_markup_counts_and_takes_the_highest_severity() {
        use AnnotationSeverity::{Info, Must, Should};
        let cases = [
            (vec![note(Info, "a")], "badge-info", ">1</text>"),
            (vec![note(Info, "a"), note(Should, "b")], "badge-should", ">2</text>"),
            (vec![note(Should, "a"), note(Must, "b"), note(Info, "c")], "badge-must", ">3</text>"),
        ];
        for (notes, class, count) in cases {
            let html = badge_markup(10.0, 20.0, &notes);
            assert!(html.starts_with(&format!(r#"<g class="badge {class}">"#)), "{html}");
            assert!(html.contains(count) && html.contains(r#"cx="10.0" cy="20.0""#), "{html}");
        }
        assert_eq!(badge_markup(0.0, 0.0, &[]), "");
    }

    #[test]
    fn test_badge_markup_title_lists_first_lines_escaped_and_capped() {
        let hostile = note(AnnotationSeverity::Must, &first_line(HOSTILE));
        let html = badge_markup(0.0, 0.0, &[hostile]);
        assert!(!html.contains("<script>") && html.matches("</title>").count() == 1, "{html}");
        assert!(
            html.contains("must risk: &lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;&lt;/title&gt;&#39;&amp;"),
            "{html}"
        );
        assert!(!html.contains("second line"), "only the first line: {html}");

        let many: Vec<Note> =
            (0..BADGE_TITLE_LINES + 3).map(|n| note(AnnotationSeverity::Info, &n.to_string())).collect();
        let html = badge_markup(0.0, 0.0, &many);
        assert!(html.contains("+3 more") && html.contains(&format!(">{}</text>", many.len())), "{html}");
    }

    #[test]
    fn test_first_line_cases() {
        let long = "x".repeat(FIRST_LINE_MAX_CHARS + 5);
        let cases = [
            ("one line", "one line".to_owned()),
            ("\n  \n  padded  \nsecond", "padded".to_owned()),
            ("", String::new()),
            (long.as_str(), format!("{}\u{2026}", "x".repeat(FIRST_LINE_MAX_CHARS))),
        ];
        for (input, expected) in cases {
            assert_eq!(first_line(input), expected);
        }
    }

    /// sys holds svc, which holds m; ext sits at the top; ext calls sys and m calls ext.
    fn world() -> World {
        let mut model = Model::new();
        let child = |raw: &str, parent: Option<&str>| canvas_core::Node { parent_id: parent.map(id), ..node(raw) };
        for n in [child("sys", None), child("svc", Some("sys")), child("m", Some("svc")), child("ext", None)] {
            model.nodes.insert(n.id.clone(), n);
        }
        for (raw, from, to) in [("e-in", "ext", "sys"), ("e-deep", "m", "svc")] {
            let edge = Edge {
                id: id(raw),
                from: id(from),
                to: id(to),
                kind: Kind::new("calls").expect("kind"),
                label: String::new(),
            };
            model.edges.insert(edge.id.clone(), edge);
        }
        World::compose(&model, &[])
    }

    #[test]
    fn test_badge_notes_count_open_annotations_on_the_nearest_drawn_element() {
        use AnnotationSeverity::{Info, Must};
        let world = world();
        let mut resolved = annotation("r", Anchor::Node(id("ext")), Must, "done");
        resolved.status = AnnotationStatus::Resolved;
        let mut orphan = viewed(annotation("o", Anchor::Node(id("ext")), Must, "gone"));
        orphan.orphaned = true;
        let view = narration(
            None,
            vec![
                viewed(annotation("a", Anchor::Node(id("ext")), Info, "on ext")),
                viewed(annotation("b", Anchor::Node(id("m")), Must, "deep inside sys")),
                viewed(annotation("c", Anchor::Edge(id("e-in")), Info, "on the edge")),
                viewed(annotation("d", Anchor::Edge(id("e-deep")), Info, "folded away")),
                viewed(annotation("e", Anchor::Layer, Must, "layer wide")),
                viewed(resolved),
                orphan,
            ],
        );
        let layers = [LayerNarration { name: "rel", view: &view }];
        let top = badge_notes(&scene(&world, None, 1), &world, &layers);
        let keys: Vec<&str> = top.keys().map(String::as_str).collect();
        assert_eq!(keys, ["e-e-in", "n-ext", "n-sys"], "{top:?}");
        assert_eq!(top["n-ext"].len(), 1, "resolved and orphaned annotations are not counted");
        assert_eq!(top["n-sys"][0].first_line, "deep inside sys");

        let deeper = badge_notes(&scene(&world, None, 3), &world, &layers);
        assert!(deeper.contains_key("n-m") && !deeper.contains_key("n-sys"), "{deeper:?}");
    }
}
