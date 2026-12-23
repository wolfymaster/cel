//! Pure rendering of a `Scene` into SVG fragments, one string per element, keyed by DOM id.
//!
//! Node and edge ids live in separate namespaces in the model, so DOM ids are prefixed
//! (`n-<id>`, `e-<id>`). A drawn edge can stand for several model edges between the same two
//! members; it takes the smallest of their ids. Every coordinate is absolute: no group carries
//! a `transform`, so a node's place never depends on how a client applies one. Everything
//! user-controlled is escaped on the way into markup.

use std::collections::{BTreeMap, BTreeSet};

use cel_app::{ChangeStatus, Diagram, DiagramEdge, DiagramNode, FileChange, RuleMark};
use cel_core::{Id, Ref, RuleSeverity};
use xxhash_rust::xxh3::xxh3_64;

use crate::error::Error;
use crate::impact::{NOTE_ID_PREFIX, Touch, note_markup};
use crate::layout::{
    Bounds, Drawing, LayoutConfig, NodeBox, NodeKey, Point, Route, kind_label, label_text, name_lines,
};
use crate::narration::{Note, badge_markup};
use crate::scene::{Drawn, Member, Role, Scene};

pub const NODE_ID_PREFIX: &str = "n-";
pub const EDGE_ID_PREFIX: &str = "e-";
/// DOM id of the `<style>` element holding the per-area colours.
pub const AREA_STYLE_ID: &str = "area-style";
/// DOM id of the invisible rectangle that carries the drawing's extent to the page.
pub const EXTENT_ID: &str = "extent";
/// DOM id of the rectangle that rings the element picked in the sidebar.
pub const SELECTION_ID: &str = "selection";
/// DOM id of the sidebar's root, the only element of it the server patches.
pub const SIDEBAR_ID: &str = "sidebar-body";
/// DOM id of the header badge that counts the rule violations no element carries.
pub const PROBLEMS_ID: &str = "rule-problems";
/// Area colours, picked by a stable hash of the area slug.
pub const AREA_PALETTE: [&str; 8] =
    ["#4e79a7", "#f28e2b", "#59a14f", "#b07aa1", "#edc948", "#76b7b2", "#ff9da7", "#9c755f"];

const EMPTY_SLUG: &str = "area";
/// Corner radius of a plain box and of a container.
const BOX_RADIUS: f64 = 8.0;
/// Largest radius an orthogonal route's corners are rounded with.
const ROUTE_CORNER_RADIUS: f64 = 6.0;
/// Radius of the circle showing how many edges a drawn edge stands for.
const COUNT_BADGE_RADIUS: f64 = 9.0;
/// Room between an unanchored edge label's centre and the route.
const LABEL_LIFT: f64 = 9.0;
/// Depth of a cylinder's or pipe's end ellipse, as a share of the box side it curves across,
/// and its cap.
const ELLIPSE_SHARE: f64 = 0.15;
const ELLIPSE_MAX: f64 = 9.0;
/// How far a hexagon's points stand out of its sides, at most.
const HEXAGON_INSET: f64 = 14.0;

/// Outline of a leaf node.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    Rounded(f64),
    Pill,
    Cylinder,
    Pipe,
    Hexagon,
}

/// Outline per node kind; other kinds get `DEFAULT_SHAPE`. Strokes and dashes come from the
/// page stylesheet through the `kind-<kind>` class.
const KIND_SHAPES: [(&str, Shape); 9] = [
    ("actor", Shape::Pill),
    ("store", Shape::Cylinder),
    ("queue", Shape::Pipe),
    ("protocol", Shape::Hexagon),
    ("handler", Shape::Rounded(10.0)),
    ("module", Shape::Rounded(2.0)),
    ("library", Shape::Rounded(2.0)),
    ("service", Shape::Rounded(6.0)),
    ("system", Shape::Rounded(6.0)),
];
const DEFAULT_SHAPE: Shape = Shape::Rounded(BOX_RADIUS);

fn shape_of(kind: &str) -> Shape {
    KIND_SHAPES.iter().find(|(k, _)| *k == kind).map_or(DEFAULT_SHAPE, |(_, s)| *s)
}

/// Everything drawn for one view, as markup keyed by DOM id.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fragments {
    /// The whole `<style id="area-style">` element.
    pub style: String,
    /// The whole `<rect id="extent">` element.
    pub extent: String,
    /// The whole `<rect id="selection">`: the ring around the selected element when this scene
    /// draws it, otherwise a rectangle with no attributes but its id.
    pub selection: String,
    /// The whole `<div id="sidebar-body">`, an HTML element: the changes of every active layer.
    pub sidebar: String,
    /// The whole `<div id="narration-banner">` or `<section id="narration-banner">`, an HTML
    /// element: what the active layers' descriptions and layer-level annotations say.
    pub banner: String,
    /// The whole `<div id="impact-results">`, an HTML element: the nodes and files a code change touches.
    pub impact: String,
    /// The whole header badge `<span id="rule-problems">`, an HTML element rather than SVG: how
    /// many rule violations flag no element, empty when none do.
    pub problems: String,
    /// The focus frame and every container, drawn under the edges.
    pub containers: BTreeMap<String, String>,
    pub edges: BTreeMap<String, String>,
    /// Leaf and context nodes, drawn over the edges.
    pub nodes: BTreeMap<String, String>,
    /// The code-change notes of touched nodes, drawn over everything.
    pub notes: BTreeMap<String, String>,
}

impl Fragments {
    /// The member groups in drawing order, with the DOM id of the group element each lives in.
    pub fn groups(&self) -> [(&'static str, &BTreeMap<String, String>); 4] {
        [("containers", &self.containers), ("edges", &self.edges), ("nodes", &self.nodes), ("notes", &self.notes)]
    }

    /// One whole `<g>` per group.
    pub fn group_elements(&self) -> Vec<String> {
        self.groups().iter().map(|(id, members)| group(id, members)).collect()
    }
}

fn group(id: &str, members: &BTreeMap<String, String>) -> String {
    format!(r#"<g id="{id}">{}</g>"#, members.values().map(String::as_str).collect::<String>())
}

/// Longest first line of an annotation shown in a tooltip or a row before it is cut.
pub(crate) const FIRST_LINE_MAX_CHARS: usize = 120;

/// The first non-blank line of `text`, cut to `FIRST_LINE_MAX_CHARS` with an ellipsis.
pub(crate) fn first_line(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
    if line.chars().count() <= FIRST_LINE_MAX_CHARS {
        return line.to_owned();
    }
    let cut: String = line.chars().take(FIRST_LINE_MAX_CHARS).collect();
    format!("{cut}\u{2026}")
}

pub fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// A class-safe identifier for an area or kind name: lowercase ASCII letters and digits,
/// anything else collapsed to `-`. Names that differ only in punctuation share a slug.
pub fn area_slug(area: &str) -> String {
    let mut slug = String::new();
    for c in area.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() { EMPTY_SLUG.to_owned() } else { slug.to_owned() }
}

/// xxh3 rather than `DefaultHasher`, whose output is not stable across releases: a colour must
/// not change between server versions.
pub fn area_colour(slug: &str) -> &'static str {
    AREA_PALETTE[(xxh3_64(slug.as_bytes()) % AREA_PALETTE.len() as u64) as usize]
}

fn status_class(status: ChangeStatus) -> &'static str {
    match status {
        ChangeStatus::Unchanged => "status-unchanged",
        ChangeStatus::Added => "status-added",
        ChangeStatus::Modified => "status-modified",
        ChangeStatus::Removed => "status-removed",
    }
}

/// `#rrggbb`, the only shape a declared colour may have before it is written into CSS.
fn is_hex_colour(value: &str) -> bool {
    value.len() == 7 && value.starts_with('#') && value[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// The colour of an area: the one the manifest declares for its slug, else the generated one.
fn colour_of<'a>(slug: &str, declared: &'a BTreeMap<String, String>) -> &'a str {
    declared.get(slug).map(String::as_str).filter(|c| is_hex_colour(c)).unwrap_or_else(|| area_colour(slug))
}

/// The style of every area in `slugs`; `declared` maps area slugs to the manifest's colours.
pub fn area_style(slugs: &BTreeSet<String>, declared: &BTreeMap<String, String>) -> String {
    let mut css = String::new();
    for slug in slugs {
        css.push_str(&format!(".area-{slug} .body{{fill:{};fill-opacity:.28}}", colour_of(slug, declared)));
    }
    format!(r#"<style id="{AREA_STYLE_ID}">{css}</style>"#)
}

/// The rectangle the page fits into view when the focus changes. `data-view` names the focus,
/// so the page fits once per focus rather than on every relayout.
pub fn extent(focus: Option<&Id>, bounds: &Bounds) -> String {
    let view = focus.map_or("", |f| f.as_str());
    format!(
        r#"<rect id="{EXTENT_ID}" data-view="{view}" x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{h:.1}"/>"#,
        view = esc(view),
        x = bounds.min_x,
        y = bounds.min_y,
        w = bounds.width(),
        h = bounds.height(),
    )
}

/// The ring around `selected` when `scene` draws it. `data-select` is `<focus>|<DOM id>`, the
/// view's focus and the element's DOM id, so the page can tell a ring for another view from one
/// for this view.
pub fn selection(scene: &Scene, drawing: &Drawing, selected: Option<&Ref>, focus: Option<&Id>) -> String {
    let empty = format!(r#"<rect id="{SELECTION_ID}"/>"#);
    let Some(drawn) = selected.and_then(|r| scene.drawn(r)) else {
        return empty;
    };
    let Some(dom) = scene.dom_id(&drawn) else {
        return empty;
    };
    let bounds = match &drawn {
        Drawn::Node(key) => drawing.nodes.get(key).map(|b| Bounds {
            min_x: b.left(),
            min_y: b.top(),
            max_x: b.right(),
            max_y: b.bottom(),
        }),
        Drawn::Link(from, to) => {
            drawing.routes.get(&(from.clone(), to.clone())).and_then(|r| Bounds::of_points(r.points.iter().copied()))
        }
    };
    let Some(bounds) = bounds else {
        return empty;
    };
    format!(
        r#"<rect id="{SELECTION_ID}" class="selection-ring" data-select="{select}" x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{h:.1}" rx="{r:.1}"/>"#,
        select = esc(&format!("{}|{dom}", focus.map_or("", |f| f.as_str()))),
        x = bounds.min_x - SELECTION_OUTSET,
        y = bounds.min_y - SELECTION_OUTSET,
        w = bounds.width() + 2.0 * SELECTION_OUTSET,
        h = bounds.height() + 2.0 * SELECTION_OUTSET,
        r = BOX_RADIUS + SELECTION_OUTSET,
    )
}

fn role_class(role: Role) -> &'static str {
    match role {
        Role::Leaf => "leaf",
        Role::Container => "container",
        Role::Frame => "frame",
        Role::Context => "context",
    }
}

fn shape_markup(shape: Shape, b: &NodeBox) -> String {
    let (l, t, r, btm, w, h) = (b.left(), b.top(), b.right(), b.bottom(), b.width, b.height);
    match shape {
        Shape::Rounded(radius) => {
            format!(r#"<rect class="body" x="{l:.1}" y="{t:.1}" width="{w:.1}" height="{h:.1}" rx="{radius:.1}"/>"#)
        }
        Shape::Pill => {
            let radius = h / 2.0;
            format!(r#"<rect class="body" x="{l:.1}" y="{t:.1}" width="{w:.1}" height="{h:.1}" rx="{radius:.1}"/>"#)
        }
        Shape::Cylinder => {
            let (rx, ry) = (w / 2.0, (h * ELLIPSE_SHARE).min(ELLIPSE_MAX));
            let (top, bottom) = (t + ry, btm - ry);
            format!(
                concat!(
                    r#"<path class="body" d="M{l:.1} {top:.1}A{rx:.1} {ry:.1} 0 0 1 {r:.1} {top:.1}V{bottom:.1}"#,
                    r#"A{rx:.1} {ry:.1} 0 0 1 {l:.1} {bottom:.1}Z"/>"#,
                    r#"<path class="rim" d="M{l:.1} {top:.1}A{rx:.1} {ry:.1} 0 0 0 {r:.1} {top:.1}"/>"#,
                ),
                l = l,
                r = r,
                top = top,
                bottom = bottom,
                rx = rx,
                ry = ry,
            )
        }
        Shape::Pipe => {
            let (rx, ry) = ((w * ELLIPSE_SHARE).min(ELLIPSE_MAX), h / 2.0);
            let (left, right) = (l + rx, r - rx);
            format!(
                concat!(
                    r#"<path class="body" d="M{left:.1} {t:.1}H{right:.1}A{rx:.1} {ry:.1} 0 0 1 {right:.1} {b:.1}"#,
                    r#"H{left:.1}A{rx:.1} {ry:.1} 0 0 1 {left:.1} {t:.1}Z"/>"#,
                    r#"<path class="rim" d="M{right:.1} {t:.1}A{rx:.1} {ry:.1} 0 0 0 {right:.1} {b:.1}"/>"#,
                ),
                left = left,
                right = right,
                t = t,
                b = btm,
                rx = rx,
                ry = ry,
            )
        }
        Shape::Hexagon => {
            let inset = (h / 2.0).min(HEXAGON_INSET);
            let cy = b.centre.y;
            format!(
                r#"<polygon class="body" points="{a:.1},{t:.1} {z:.1},{t:.1} {r:.1},{cy:.1} {z:.1},{btm:.1} {a:.1},{btm:.1} {l:.1},{cy:.1}"/>"#,
                a = l + inset,
                z = r - inset,
            )
        }
    }
}

/// The name lines and kind line of a label, centred on `centre_y` inside a block `height` tall.
fn label_markup(name: &str, kind: &str, x: f64, top: f64, height: f64, config: &LayoutConfig) -> String {
    let lines = name_lines(name, config);
    let block = lines.len() as f64 * config.name_line_height + config.kind_line_height;
    let start = top + (height - block) / 2.0;
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        let y = start + (i as f64 + 0.5) * config.name_line_height;
        out.push_str(&format!(r#"<text class="name" x="{x:.1}" y="{y:.1}">{}</text>"#, esc(line)));
    }
    let y = start + lines.len() as f64 * config.name_line_height + config.kind_line_height / 2.0;
    out.push_str(&format!(r#"<text class="kind" x="{x:.1}" y="{y:.1}">{}</text>"#, esc(kind)));
    out
}

/// A container's outline and its title bar: the bar is rounded on top and square below, so it
/// reads as the head of the box. Only the bar takes clicks, so a click inside the box reaches the
/// nodes drawn there.
fn container_markup(b: &NodeBox) -> String {
    let (l, t, r, w, h, head) = (b.left(), b.top(), b.right(), b.width, b.height, b.header);
    let radius = BOX_RADIUS.min(head / 2.0);
    format!(
        concat!(
            r#"<rect class="body" x="{l:.1}" y="{t:.1}" width="{w:.1}" height="{h:.1}" rx="{radius:.1}"/>"#,
            r#"<path class="title-bar" d="M{l:.1} {hb:.1}V{tr:.1}Q{l:.1} {t:.1} {lr:.1} {t:.1}H{rr:.1}Q{r:.1} {t:.1} {r:.1} {tr:.1}V{hb:.1}Z"/>"#,
        ),
        l = l,
        t = t,
        r = r,
        w = w,
        h = h,
        radius = radius,
        hb = t + head,
        tr = t + radius,
        lr = l + radius,
        rr = r - radius,
    )
}

/// The class for the worst violation among `marks`: a `must` outranks any `should`. The one place
/// a severity becomes a class name.
fn violation_class<'a>(marks: impl IntoIterator<Item = &'a RuleMark>) -> Option<&'static str> {
    marks.into_iter().map(|m| m.severity).reduce(|worst, s| if s == RuleSeverity::Must { s } else { worst }).map(
        |severity| match severity {
            RuleSeverity::Must => "violation-must",
            RuleSeverity::Should => "violation-should",
        },
    )
}

/// One tooltip line per mark, naming the severity, the message and the invariant or decision it comes from,
/// each starting with `prefix`.
fn violation_lines(marks: &[RuleMark], prefix: &str) -> String {
    marks
        .iter()
        .map(|m| match (&m.invariant_id, &m.adr_id) {
            (Some(invariant), _) => {
                format!("\n{prefix}[{}] {} ({}, invariant {invariant})", m.severity, m.message, m.rule)
            }
            (None, Some(adr)) => format!("\n{prefix}[{}] {} ({}, decision {adr})", m.severity, m.message, m.rule),
            (None, None) => format!("\n{prefix}[{}] {} ({})", m.severity, m.message, m.rule),
        })
        .collect()
}

/// How far along its route an edge's annotation badge sits: off the middle, where the label and
/// the fold count are.
const EDGE_BADGE_SHARE: f64 = 0.25;

/// How far a node's rule ring stands off its box.
const RING_OUTSET: f64 = 4.0;
/// How far the selection ring stands off the box or route it marks: beyond the rule ring, so
/// both stay visible on one element.
const SELECTION_OUTSET: f64 = 8.0;

/// A separate outline around a node's box, so a rule violation never replaces the stroke that
/// shows the node's change status or conflict.
fn ring_markup(b: &NodeBox, violation: &str) -> String {
    format!(
        r#"<rect class="rule-ring {violation}" x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" rx="{:.1}"/>"#,
        b.left() - RING_OUTSET,
        b.top() - RING_OUTSET,
        b.width + 2.0 * RING_OUTSET,
        b.height + 2.0 * RING_OUTSET,
        BOX_RADIUS + RING_OUTSET,
    )
}

fn node_fragment(
    key: &NodeKey,
    member: &Member,
    status: &DiagramNode,
    b: &NodeBox,
    notes: &[Note],
    touch: Option<Touch>,
    config: &LayoutConfig,
) -> String {
    let id = key.id.as_str();
    let kind = member.kind.as_str();
    let mut class =
        format!("node {} {} kind-{}", role_class(member.role), status_class(status.status), area_slug(kind));
    if let Some(area) = &member.area {
        class.push_str(&format!(" area-{}", area_slug(area)));
    }
    if member.retired {
        class.push_str(" retired");
    }
    if status.conflicted {
        class.push_str(" conflict");
    }
    if status.changed_below {
        class.push_str(" changed-below");
    }
    match touch {
        Some(Touch::Direct { .. }) => class.push_str(" impacted"),
        Some(Touch::Below) => class.push_str(" impacted-below"),
        None => {}
    }
    let marks = &status.violations[..];
    let violation = violation_class(marks);
    let ring = violation.map(|v| ring_markup(b, v)).unwrap_or_default();
    if let Some(violation) = violation {
        class.push(' ');
        class.push_str(violation);
    }
    if status.violation_below {
        class.push_str(" violation-below");
    }
    let drill = if member.child_count > 0 && member.role != Role::Frame {
        class.push_str(" drill");
        format!(r#" data-focus="{}""#, esc(id))
    } else {
        String::new()
    };
    let kind_line = kind_label(kind, member.child_count);
    // A leaf another source fills with children keeps that container's place, drawn empty.
    let body = if b.header > 0.0 {
        let label = label_markup(&member.name, &kind_line, b.centre.x, b.top(), b.header, config);
        format!("{}{label}", container_markup(b))
    } else {
        let label = label_markup(&member.name, &kind_line, b.centre.x, b.top(), b.height, config);
        format!("{}{label}", shape_markup(shape_of(kind), b))
    };
    format!(
        r#"<g id="{NODE_ID_PREFIX}{id}" class="{class}"{drill}><title>{id} ({layers}){rules}{code}</title>{body}{ring}{badge}</g>"#,
        id = esc(id),
        class = esc(&class),
        layers = esc(&status.layers.join(", ")),
        rules = esc(&violation_lines(marks, "")),
        code = esc(&touch_line(touch)),
        badge = badge_markup(b.right(), b.top(), notes),
    )
}

/// The tooltip line telling how a code change reaches a node; empty for a node it does not reach.
fn touch_line(touch: Option<Touch>) -> String {
    match touch {
        Some(Touch::Direct { files }) => format!("\ncode change: {files} file{}", if files == 1 { "" } else { "s" }),
        Some(Touch::Below) => "\ncode change inside".to_owned(),
        None => String::new(),
    }
}

/// An orthogonal polyline with its corners rounded, as path data.
fn route_path(points: &[Point]) -> String {
    let mut d = String::new();
    let Some(first) = points.first() else {
        return d;
    };
    d.push_str(&format!("M{:.1} {:.1}", first.x, first.y));
    for i in 1..points.len() {
        let (p, c) = (points[i - 1], points[i]);
        let Some(n) = points.get(i + 1).copied() else {
            d.push_str(&format!("L{:.1} {:.1}", c.x, c.y));
            break;
        };
        let (into, out) = (distance(p, c), distance(c, n));
        let radius = ROUTE_CORNER_RADIUS.min(into / 2.0).min(out / 2.0);
        if radius <= 0.0 {
            d.push_str(&format!("L{:.1} {:.1}", c.x, c.y));
            continue;
        }
        let before = towards(c, p, radius);
        let after = towards(c, n, radius);
        d.push_str(&format!("L{:.1} {:.1}Q{:.1} {:.1} {:.1} {:.1}", before.x, before.y, c.x, c.y, after.x, after.y));
    }
    d
}

fn distance(a: Point, b: Point) -> f64 {
    (b.x - a.x).hypot(b.y - a.y)
}

/// The point `by` along the segment from `from` towards `to`.
fn towards(from: Point, to: Point, by: f64) -> Point {
    let length = distance(from, to);
    if length == 0.0 {
        return from;
    }
    Point { x: from.x + (to.x - from.x) * by / length, y: from.y + (to.y - from.y) * by / length }
}

/// The point `share` (0 to 1) of the way along a polyline.
fn point_along(points: &[Point], share: f64) -> Option<Point> {
    let total: f64 = points.windows(2).map(|w| distance(w[0], w[1])).sum();
    let mut left = total * share;
    for w in points.windows(2) {
        let length = distance(w[0], w[1]);
        if left <= length {
            return Some(towards(w[0], w[1], left));
        }
        left -= length;
    }
    points.first().copied()
}

fn midpoint(points: &[Point]) -> Option<Point> {
    point_along(points, 0.5)
}

/// One status for several edges: theirs when they agree, modified otherwise.
fn combined_status(edges: &[&DiagramEdge]) -> ChangeStatus {
    let mut statuses = edges.iter().map(|e| e.status);
    let Some(first) = statuses.next() else {
        return ChangeStatus::Unchanged;
    };
    if statuses.all(|s| s == first) { first } else { ChangeStatus::Modified }
}

fn edge_fragment(
    edges: &[&DiagramEdge],
    route: &Route,
    context: bool,
    notes: &[Note],
    config: &LayoutConfig,
) -> Option<(String, String)> {
    let first = edges.iter().min_by(|a, b| a.edge.id.cmp(&b.edge.id))?;
    let id = format!("{EDGE_ID_PREFIX}{}", first.edge.id);
    let mut class = format!("edge {}", status_class(combined_status(edges)));
    if edges.iter().any(|e| e.conflicted) {
        class.push_str(" conflict");
    }
    let violation = violation_class(edges.iter().flat_map(|e| &e.violations));
    if let Some(violation) = violation {
        class.push(' ');
        class.push_str(violation);
    }
    if context {
        class.push_str(" context");
    }
    let mut layers: Vec<&str> = Vec::new();
    let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
    for edge in edges {
        *kinds.entry(edge.edge.kind.as_str()).or_default() += 1;
        for layer in &edge.layers {
            if !layers.contains(&layer.as_str()) {
                layers.push(layer);
            }
        }
    }
    let kinds: Vec<String> =
        kinds.iter().map(|(kind, n)| if *n > 1 { format!("{kind} \u{d7}{n}") } else { (*kind).to_owned() }).collect();
    let title = if edges.len() > 1 {
        format!("{} edges: {} ({})", edges.len(), kinds.join(", "), layers.join(", "))
    } else {
        format!("{} ({})", kinds.join(", "), layers.join(", "))
    };
    let rule_lines: String = edges
        .iter()
        .map(|e| {
            let prefix = if edges.len() > 1 { format!("{}: ", e.edge.id) } else { String::new() };
            violation_lines(&e.violations, &prefix)
        })
        .collect();
    let title = title + &rule_lines;
    let d = route_path(&route.points);
    let halo = violation.map(|v| format!(r#"<path class="rule-ring {v}" d="{d}"/>"#)).unwrap_or_default();
    let anchored = route.label.is_some();
    let middle = route.label.or_else(|| midpoint(&route.points));
    // A reserved label room is centred on the anchor; without one the text sits above the route.
    let lift = if anchored { 0.0 } else { LABEL_LIFT };
    let extra = match (edges.len(), middle) {
        (1, Some(m)) if !first.edge.label.is_empty() => format!(
            r#"<text class="label" x="{:.1}" y="{:.1}">{}</text>"#,
            m.x,
            m.y - lift,
            esc(&label_text(&first.edge.label, config))
        ),
        (n, Some(m)) if n > 1 => format!(
            r#"<g class="count"><circle cx="{x:.1}" cy="{y:.1}" r="{COUNT_BADGE_RADIUS:.1}"/><text x="{x:.1}" y="{y:.1}">{n}</text></g>"#,
            x = m.x,
            y = m.y,
        ),
        _ => String::new(),
    };
    let markup = format!(
        r#"<g id="{id}" class="{class}"><title>{title}</title>{halo}<path class="route" d="{d}" marker-end="url(#arrow)"/>{extra}{badge}</g>"#,
        badge =
            point_along(&route.points, EDGE_BADGE_SHARE).map(|at| badge_markup(at.x, at.y, notes)).unwrap_or_default(),
        id = esc(&id),
        class = esc(&class),
        title = esc(&title),
    );
    Some((id, markup))
}

fn problems_badge(problems: &[RuleMark]) -> String {
    if problems.is_empty() {
        return format!(r#"<span id="{PROBLEMS_ID}"></span>"#);
    }
    let lines: String = problems.iter().map(|m| format!("{}: {}\n", m.rule, m.message)).collect();
    format!(
        r#"<span id="{PROBLEMS_ID}" class="rule-problems" title="{}">{} rule problem{}</span>"#,
        esc(lines.trim_end()),
        problems.len(),
        if problems.len() == 1 { "" } else { "s" },
    )
}

/// What is drawn over the scene's elements beyond their model status.
#[derive(Clone, Copy, Debug)]
pub struct Overlays<'a> {
    /// The element ringed when the scene draws it.
    pub selected: Option<&'a Ref>,
    /// Open annotations by the DOM id of the element that carries their badge; see `badge_notes`.
    pub badges: &'a BTreeMap<String, Vec<Note>>,
    /// The nodes a code change touches, and those holding one that does.
    pub impacted: &'a BTreeMap<Id, Touch>,
    /// The files a code change edits, by the node they belong to; each drawn one gets a note.
    pub code: &'a BTreeMap<Id, Vec<FileChange>>,
    /// What an agent wrote about the code change to each node, shown in its note.
    pub summaries: &'a BTreeMap<Id, String>,
}

impl Overlays<'_> {
    fn notes_of(&self, dom: Option<&str>) -> &[Note] {
        dom.and_then(|dom| self.badges.get(dom)).map_or(&[], Vec::as_slice)
    }
}

/// Draws `scene` at the places `drawing` gives. `diagrams` are the app's views of every level
/// the scene draws from (the focus, its ancestors and each expanded container), which supply
/// each node's and edge's status. Fails when the drawing or the diagrams lack an element of the
/// scene, which would mean they were built for another view. `area_colours` maps area slugs to
/// the colours the base manifest declares; other areas get a generated colour.
pub fn render(
    scene: &Scene,
    drawing: &Drawing,
    diagrams: &[Diagram],
    focus: Option<&Id>,
    overlays: Overlays,
    config: &LayoutConfig,
    area_colours: &BTreeMap<String, String>,
) -> Result<Fragments, Error> {
    let node_status: BTreeMap<&Id, &DiagramNode> =
        diagrams.iter().flat_map(|d| &d.nodes).map(|n| (&n.node.id, n)).collect();
    let edge_status: BTreeMap<&Id, &DiagramEdge> =
        diagrams.iter().flat_map(|d| &d.edges).map(|e| (&e.edge.id, e)).collect();
    let mut fragments = Fragments {
        extent: extent(focus, &drawing.bounds),
        selection: selection(scene, drawing, overlays.selected, focus),
        ..Fragments::default()
    };
    let mut slugs = BTreeSet::new();
    for (key, member) in &scene.members {
        if let Some(area) = &member.area {
            slugs.insert(area_slug(area));
        }
        let at = drawing.nodes.get(key).ok_or_else(|| Error::MissingPosition(key.clone()))?;
        let status = node_status.get(&key.id).ok_or_else(|| Error::MissingNodeStatus(key.id.clone()))?;
        let dom = format!("{NODE_ID_PREFIX}{}", key.id);
        let touch = overlays.impacted.get(&key.id).copied();
        let markup = node_fragment(key, member, status, at, overlays.notes_of(Some(&dom)), touch, config);
        if let Some(files) = overlays.code.get(&key.id).filter(|files| !files.is_empty()) {
            let expanded = matches!(overlays.selected, Some(Ref::Node(selected)) if *selected == key.id);
            fragments.notes.insert(format!("{NOTE_ID_PREFIX}{}", key.id), {
                let summary = overlays.summaries.get(&key.id).map(String::as_str);
                note_markup(&key.id, at, files, summary, expanded)
            });
        }
        if at.header > 0.0 {
            fragments.containers.insert(dom, markup);
        } else {
            fragments.nodes.insert(dom, markup);
        }
    }
    for ((from, to), ids) in &scene.links {
        let route = drawing
            .routes
            .get(&(from.clone(), to.clone()))
            .ok_or_else(|| Error::MissingRoute(from.clone(), to.clone()))?;
        let edges: Vec<&DiagramEdge> = ids
            .iter()
            .map(|id| edge_status.get(id).copied().ok_or_else(|| Error::MissingEdgeStatus(id.clone())))
            .collect::<Result<_, _>>()?;
        let context = [from, to].iter().any(|k| scene.members.get(*k).is_some_and(|m| m.role == Role::Context));
        let notes = overlays.notes_of(scene.dom_id(&Drawn::Link(from.clone(), to.clone())).as_deref());
        if let Some((dom, markup)) = edge_fragment(&edges, route, context, notes, config) {
            fragments.edges.insert(dom, markup);
        }
    }
    fragments.style = area_style(&slugs, area_colours);
    fragments.problems = problems_badge(diagrams.first().map_or(&[], |d| &d.rule_problems[..]));
    Ok(fragments)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn test_area_slug_is_class_safe() {
        let cases = [
            ("Core", "core"),
            ("a b/c", "a-b-c"),
            ("--x--", "x"),
            ("\"><script>", "script"),
            ("日本", EMPTY_SLUG),
            ("", EMPTY_SLUG),
        ];
        for (input, expected) in cases {
            assert_eq!(area_slug(input), expected, "{input}");
        }
    }

    #[test]
    fn test_area_colour_is_stable_and_from_palette() {
        assert_eq!(area_colour("core"), area_colour("core"));
        assert!(AREA_PALETTE.contains(&area_colour("anything")));
        // ASCII letters 8 apart share their low three bits; a hash that only used those would colour them alike.
        let apart: BTreeSet<_> = ["a", "i", "q", "y"].iter().map(|s| area_colour(s)).collect();
        assert!(apart.len() > 1);
    }

    #[test]
    fn test_area_style_fills_each_area() {
        let style = area_style(&["core".to_owned()].into_iter().collect(), &BTreeMap::new());
        assert!(style.starts_with(r#"<style id="area-style">.area-core .body{fill:#"#), "{style}");
    }

    #[test]
    fn test_area_style_colour_selection() {
        let declared: BTreeMap<String, String> = [("core", "#123abc"), ("evil", "red;}</style>")]
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let cases = [
            ("declared", "core", "#123abc"),
            ("undeclared keeps the generated colour", "edge", area_colour("edge")),
            ("malformed declared colour falls back", "evil", area_colour("evil")),
        ];
        for (name, slug, expected) in cases {
            let style = area_style(&[slug.to_owned()].into_iter().collect(), &declared);
            assert!(style.contains(&format!(".area-{slug} .body{{fill:{expected};")), "{name}: {style}");
        }
    }

    #[test]
    fn test_extent_never_carries_nan() {
        let cases = [
            (None, Bounds::default(), r#"data-view="" x="0.0" y="0.0" width="0.0" height="0.0""#),
            (
                Some(Id::new("svc").expect("id")),
                Bounds { min_x: 40.0, min_y: 40.0, max_x: 140.0, max_y: 90.0 },
                r#"data-view="svc" x="40.0" y="40.0" width="100.0" height="50.0""#,
            ),
        ];
        for (focus, bounds, expected) in cases {
            let out = extent(focus.as_ref(), &bounds);
            assert!(out.contains(expected) && !out.contains("NaN"), "{out}");
        }
    }

    #[test]
    fn test_shape_of_kind() {
        let cases = [
            ("actor", Shape::Pill),
            ("store", Shape::Cylinder),
            ("queue", Shape::Pipe),
            ("protocol", Shape::Hexagon),
            ("module", Shape::Rounded(2.0)),
            ("anything", DEFAULT_SHAPE),
        ];
        for (kind, shape) in cases {
            assert_eq!(shape_of(kind), shape, "{kind}");
        }
    }

    #[test]
    fn test_route_path_rounds_corners_and_handles_short_routes() {
        let p = |x: f64, y: f64| Point { x, y };
        let cases = [
            (vec![], ""),
            (vec![p(0.0, 0.0), p(10.0, 0.0)], "M0.0 0.0L10.0 0.0"),
            (vec![p(0.0, 0.0), p(20.0, 0.0), p(20.0, 20.0)], "M0.0 0.0L14.0 0.0Q20.0 0.0 20.0 6.0L20.0 20.0"),
        ];
        for (points, expected) in cases {
            assert_eq!(route_path(&points), expected);
        }
    }

    #[test]
    fn test_midpoint_halves_the_length() {
        let p = |x: f64, y: f64| Point { x, y };
        assert_eq!(midpoint(&[p(0.0, 0.0), p(10.0, 0.0), p(10.0, 10.0)]), Some(p(10.0, 0.0)));
        assert_eq!(midpoint(&[]), None);
    }
}
