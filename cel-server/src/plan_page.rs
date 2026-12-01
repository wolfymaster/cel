//! The plan pages: a list of plans and the canvas of one, as server-rendered HTML and SVG.
//!
//! Plan text is written by agents and so is untrusted: every piece of it goes through `esc`
//! before it reaches markup, and ids only ever appear inside escaped attributes.
//!
//! The picked node is the page-local signal `_sel`; every node's inspector panel is in the page and
//! shown by that signal, so picking needs no round trip. `#plan-root` is the one element a live
//! update morphs.

use std::fmt::Write;

use cel_app::PlanSummary;
use cel_core::{LayerLink, Plan, PlanNode, PlanNodeKind, PlanRef, PlanStatus};

use crate::page::{LAYER_PARAM, NODE_ROUTE};
use crate::plan_layout::{PlacedEdge, PlacedNode, PlanLayout, layout};
use crate::render::esc;

pub(crate) const PLANS_ROUTE: &str = "/plans";
pub(crate) const PLAN_ROOT_ID: &str = "plan-root";
/// The picked node's id, or empty for none. Underscore-prefixed signals stay in the browser.
const SELECTED_SIGNAL: &str = "_sel";
/// The graph's zoom in percent on a phone; 100 fits the canvas width.
const ZOOM_SIGNAL: &str = "_zoom";
const ZOOM_FIT: u32 = 100;
const ZOOM_MAX: u32 = 400;
const ZOOM_STEP: u32 = 25;
/// Reconnects Datastar makes to a plan's stream before it gives up; see `page::STREAM_RETRY_MAX_COUNT`.
const STREAM_RETRY_MAX_COUNT: u32 = 1000;
const TITLE_CLIP_CHARS: usize = 26;
const CHIP_CLIP_CHARS: usize = 30;

const STYLE: &str = r#"
  :root { color-scheme: light dark; --bg: #ffffff; --fg: #1f2328; --muted: #656d76; --line: #d0d7de; --panel: #f6f8fa; --accent: #0969da; --ok: #1a7f37; --bad: #cf222e; }
  @media (prefers-color-scheme: dark) { :root { --bg: #0d1117; --fg: #c9d1d9; --muted: #8b949e; --line: #30363d; --panel: #161b22; --accent: #58a6ff; --ok: #3fb950; --bad: #f85149; } }
  body { margin: 0; background: var(--bg); color: var(--fg); font: 13px system-ui, sans-serif; }
  a { color: var(--accent); }
  header { display: flex; flex-wrap: wrap; gap: 8px 16px; align-items: center; padding: 8px 16px; border-bottom: 1px solid var(--line); }
  header a { color: inherit; text-decoration: none; border: 1px solid var(--line); background: var(--panel); border-radius: 6px; padding: 4px 10px; }
  header a[aria-current="page"] { border-color: var(--accent); }
  main { padding: 16px; }
  h1 { margin: 0 0 4px; font-size: 20px; overflow-wrap: anywhere; }
  .muted, .empty { color: var(--muted); }
  .description { margin: 4px 0 12px; white-space: pre-wrap; overflow-wrap: anywhere; }
  .bar { height: 8px; border-radius: 4px; background: var(--line); overflow: hidden; }
  .bar span { display: block; height: 100%; background: var(--ok); }
  .progress { display: flex; gap: 12px; align-items: center; max-width: 28rem; margin-bottom: 16px; }
  .progress .bar { flex: 1 1 auto; }
  .plan-cards { list-style: none; margin: 0; padding: 0; display: grid; gap: 12px; grid-template-columns: repeat(auto-fill, minmax(min(18rem, 100%), 1fr)); }
  .plan-cards a { display: block; padding: 12px; border: 1px solid var(--line); border-radius: 8px; background: var(--panel); color: inherit; text-decoration: none; }
  .plan-cards a:hover, .plan-cards a:focus-visible { border-color: var(--accent); }
  .plan-cards strong { display: block; overflow-wrap: anywhere; }
  .plan-cards .bar { margin: 8px 0 4px; }
  #plan-zoom { display: none; }
  #plan-body { display: flex; gap: 16px; align-items: flex-start; }
  #plan-canvas { flex: 1 1 auto; min-width: 0; overflow: auto; border: 1px solid var(--line); border-radius: 8px; background: var(--panel); }
  #plan-canvas svg { display: block; max-width: none; }
  #plan-inspector { flex: none; width: 22rem; border: 1px solid var(--line); border-radius: 8px; padding: 12px; background: var(--panel); }
  #plan-close { float: right; font: inherit; color: inherit; background: var(--bg); border: 1px solid var(--line); border-radius: 6px; padding: 4px 10px; cursor: pointer; }
  #plan-inspector h2 { margin: 0 0 4px; font-size: 15px; overflow-wrap: anywhere; }
  #plan-inspector h3 { margin: 12px 0 4px; font-size: 11px; text-transform: uppercase; color: var(--muted); }
  #plan-inspector ul { margin: 0; padding-left: 18px; }
  #plan-inspector li { overflow-wrap: anywhere; margin-bottom: 4px; }
  #plan-inspector .notes { white-space: pre-wrap; overflow-wrap: anywhere; margin: 0; }
  .badge { display: inline-block; border-radius: 10px; padding: 1px 8px; border: 1px solid var(--line); font-size: 11px; }
  .badge.in-progress { border-color: var(--accent); color: var(--accent); }
  .badge.done { border-color: var(--ok); color: var(--ok); }
  .badge.blocked { border-color: var(--bad); color: var(--bad); }
  .edge { fill: none; stroke: var(--muted); stroke-width: 1.5; }
  .pn { cursor: pointer; }
  .pn rect { fill: var(--bg); stroke: var(--line); stroke-width: 1.5; }
  .pn text { fill: var(--fg); font: 13px system-ui, sans-serif; }
  .pn .s, .pn .c { fill: var(--muted); font-size: 11px; }
  .pn.in-progress rect { stroke: var(--accent); stroke-width: 2.5; }
  .pn.done rect { stroke: var(--ok); fill: color-mix(in srgb, var(--ok) 14%, var(--bg)); }
  .pn.done .s { fill: var(--ok); }
  .pn.blocked rect { stroke: var(--bad); fill: color-mix(in srgb, var(--bad) 12%, var(--bg)); }
  .pn.blocked .s { fill: var(--bad); }
  .pn.in-progress .s { fill: var(--accent); }
  .pn.ready rect { stroke-dasharray: 5 3; stroke: var(--accent); }
  .pn.sel rect { stroke: var(--accent); stroke-width: 3; }
  .pn:focus-visible rect { stroke: var(--accent); stroke-width: 3; }
  .pn .pill-title { text-anchor: middle; font-weight: 600; }
  @media (prefers-reduced-motion: no-preference) {
    .pn.in-progress rect { animation: plan-pulse 2.2s ease-in-out infinite; }
    @keyframes plan-pulse { 0%, 100% { stroke-opacity: 1; } 50% { stroke-opacity: .4; } }
  }
  @media (max-width: 720px) {
    header { gap: 6px 8px; padding: 6px 8px; }
    header a { display: inline-flex; align-items: center; min-height: 36px; box-sizing: border-box; }
    main { padding: 12px; }
    #plan-body { flex-direction: column; align-items: stretch; }
    #plan-canvas { width: 100%; box-sizing: border-box; overscroll-behavior: contain; touch-action: pan-x pan-y; }
    #plan-canvas svg { width: calc(100% * var(--zoom, 1)); height: auto; }
    #plan-zoom { display: flex; gap: 6px; }
    #plan-zoom button { min-width: 44px; min-height: 36px; font: 700 16px system-ui, sans-serif; color: inherit; background: var(--panel); border: 1px solid var(--line); border-radius: 8px; cursor: pointer; touch-action: manipulation; }
    #plan-inspector { display: none; position: fixed; z-index: 2; left: 8px; right: 8px; bottom: 8px; width: auto; max-height: 55vh; overflow: auto; box-sizing: border-box; box-shadow: 0 6px 24px #0008; }
    #plan-inspector.open { display: block; }
    #plan-inspector > .empty { display: none; }
    #plan-body:has(#plan-inspector.open) { padding-bottom: 55vh; }
  }
"#;

const ARROW_DEFS: &str = r#"<defs><marker id="plan-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="8" markerHeight="8" orient="auto"><path d="M0 0 L10 5 L0 10 z" fill="context-stroke"/></marker></defs>"#;

fn status_class(status: PlanStatus) -> &'static str {
    match status {
        PlanStatus::Proposed => "proposed",
        PlanStatus::InProgress => "in-progress",
        PlanStatus::Done => "done",
        PlanStatus::Blocked => "blocked",
    }
}

fn status_label(status: PlanStatus) -> &'static str {
    match status {
        PlanStatus::Proposed => "proposed",
        PlanStatus::InProgress => "in progress",
        PlanStatus::Done => "done \u{2713}",
        PlanStatus::Blocked => "blocked",
    }
}

fn kind_class(kind: PlanNodeKind) -> &'static str {
    match kind {
        PlanNodeKind::Start => "start",
        PlanNodeKind::Task => "task",
        PlanNodeKind::Complete => "complete",
    }
}

fn clip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{kept}\u{2026}")
}

fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// The diagram page with the layer on and the node drilled into.
fn layer_link_href(link: &LayerLink) -> String {
    format!("{NODE_ROUTE}{}?{LAYER_PARAM}={}", percent_encode(link.node.as_str()), percent_encode(&link.layer))
}

fn progress_bar(done: usize, total: usize) -> String {
    let percent = (done * 100).checked_div(total).unwrap_or(0);
    format!(
        r#"<div class="bar" role="progressbar" aria-valuemin="0" aria-valuemax="{total}" aria-valuenow="{done}"><span style="width:{percent}%"></span></div>"#
    )
}

fn nav(current_is_list: bool) -> String {
    let current = |here: bool| if here { r#" aria-current="page""# } else { "" };
    format!(r#"<header><a href="/">Diagram</a><a href="{PLANS_ROUTE}"{}>Plans</a></header>"#, current(current_is_list))
}

fn shell(title: &str, body_attrs: &str, content: &str, current_is_list: bool) -> String {
    format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>{title}</title>
<script type="module" src="/datastar.js"></script>
<style>{STYLE}</style></head>
<body{body_attrs}>
{nav}
<main>{content}</main>
</body></html>"#,
        title = esc(title),
        nav = nav(current_is_list),
    )
}

pub(crate) fn plans_index_page(plans: &[PlanSummary]) -> String {
    let content = if plans.is_empty() {
        r#"<h1>Plans</h1><p class="empty">No plans yet. An agent creates one to lay out the steps of an effort.</p>"#
            .to_owned()
    } else {
        let cards: String = plans
            .iter()
            .map(|p| {
                format!(
                    r#"<li><a href="{PLANS_ROUTE}/{name}"><strong>{title}</strong><span class="muted">{name}</span>{bar}<span class="muted">{done} of {total} done</span></a></li>"#,
                    name = esc(&percent_encode(&p.name)),
                    title = esc(&p.title),
                    bar = progress_bar(p.done, p.total),
                    done = p.done,
                    total = p.total,
                )
            })
            .collect();
        format!(r#"<h1>Plans</h1><ul class="plan-cards">{cards}</ul>"#)
    };
    shell("cel plans", "", &content, true)
}

/// The page of one plan, which opens a stream that keeps `#plan-root` current.
pub(crate) fn plan_page(plan: &Plan) -> String {
    let attrs = format!(
        r#" data-signals="{signals}" data-init="{init}""#,
        signals = esc(&format!("{{\"{SELECTED_SIGNAL}\": \"\", \"{ZOOM_SIGNAL}\": {ZOOM_FIT}}}")),
        init = esc(&format!(
            "@get('{PLANS_ROUTE}/{}/stream', {{retry: 'always', retryMaxCount: {STREAM_RETRY_MAX_COUNT}}})",
            percent_encode(&plan.name)
        )),
    );
    shell(&format!("{} - cel plan", plan.title), &attrs, &plan_fragment(plan), false)
}

/// What a stream sends when the plan it follows is gone.
pub(crate) fn deleted_fragment() -> String {
    format!(
        r#"<div id="{PLAN_ROOT_ID}"><h1>Plan deleted</h1><p class="empty">This plan no longer exists. <a href="{PLANS_ROUTE}">Back to plans</a></p></div>"#
    )
}

pub(crate) fn plan_fragment(plan: &Plan) -> String {
    let (done, total) = plan.progress();
    let placed = layout(plan);
    format!(
        r#"<div id="{PLAN_ROOT_ID}"><h1>{title}</h1><div class="muted">{name}</div><p class="description">{description}</p><div class="progress">{bar}<span>{done} of {total} done</span></div><div id="plan-body">{zoom}<div id="plan-canvas" data-attr:style="{zoom_style}">{canvas}</div><aside id="plan-inspector" aria-live="polite" data-class="{open_class}">{close}{panels}</aside></div></div>"#,
        title = esc(&plan.title),
        name = esc(&plan.name),
        description = esc(&plan.description),
        bar = progress_bar(done, total),
        canvas = canvas(plan, &placed),
        open_class = esc(&format!("{{open: ${SELECTED_SIGNAL} !== ''}}")),
        zoom = zoom_controls(),
        zoom_style = esc(&format!("'--zoom:' + (${ZOOM_SIGNAL} / {ZOOM_FIT})")),
        close = close_button(),
        panels = inspector(plan),
    )
}

fn zoom_controls() -> String {
    let (signal, step) = (ZOOM_SIGNAL, ZOOM_STEP);
    let attr = |expr: String| esc(&expr);
    format!(
        r#"<div id="plan-zoom"><button type="button" aria-label="Zoom out" data-on:click="{out}">&minus;</button><button type="button" aria-label="Zoom in" data-on:click="{inn}">+</button><button type="button" aria-label="Fit to width" data-on:click="{fit}">Fit</button></div>"#,
        out = attr(format!("${signal} = Math.max(${signal} - {step}, {ZOOM_FIT})")),
        inn = attr(format!("${signal} = Math.min(${signal} + {step}, {ZOOM_MAX})")),
        fit = attr(format!("${signal} = {ZOOM_FIT}")),
    )
}

fn close_button() -> String {
    format!(
        r#"<button id="plan-close" type="button" data-show="${SELECTED_SIGNAL} !== ''" style="display:none" data-on:click="${SELECTED_SIGNAL} = ''">Close</button>"#
    )
}

fn canvas(plan: &Plan, placed: &PlanLayout) -> String {
    let ready: Vec<&str> = plan.ready().iter().map(|n| n.id.as_str()).collect();
    let edges: String = placed.edges.iter().map(edge_path).collect();
    let nodes: String = placed
        .nodes
        .iter()
        .map(|at| node_group(&plan.nodes[at.index], at, ready.contains(&plan.nodes[at.index].id.as_str())))
        .collect();
    format!(
        r#"<svg width="{w}" height="{h}" viewBox="0 0 {w} {h}" role="group" aria-label="{label}">{ARROW_DEFS}{edges}{nodes}</svg>"#,
        w = placed.width,
        h = placed.height,
        label = esc(&format!("Plan {}", plan.title)),
    )
}

fn edge_path(edge: &PlacedEdge) -> String {
    let ((x1, y1), (x2, y2)) = (edge.start, edge.end);
    let bend = ((x2 - x1) / 2.0).max(20.0);
    format!(
        r#"<path class="edge" d="M{x1} {y1} C{} {y1}, {} {y2}, {x2} {y2}" marker-end="url(#plan-arrow)"/>"#,
        x1 + bend,
        x2 - bend
    )
}

fn node_group(node: &PlanNode, at: &PlacedNode, ready: bool) -> String {
    let id = esc(node.id.as_str());
    let signal = SELECTED_SIGNAL;
    let classes =
        format!("pn {} {}{}", kind_class(node.kind), status_class(node.status), if ready { " ready" } else { "" });
    let (x, y, w, h) = (at.x, at.y, at.width, at.height);
    let body = match node.kind {
        PlanNodeKind::Task => task_text(node, at),
        PlanNodeKind::Start | PlanNodeKind::Complete => format!(
            r#"<text class="pill-title" x="{}" y="{}">{}</text>"#,
            x + w / 2.0,
            y + h / 2.0 + 4.5,
            esc(&clip(&node.title, TITLE_CLIP_CHARS))
        ),
    };
    format!(
        r#"<g id="pn-{id}" class="{classes}" role="button" tabindex="0" aria-label="{label}" data-class="{dc}" data-on:click="{click}" data-on:keydown="{key}"><title>{full}</title><rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{rx}"/>{body}</g>"#,
        label = esc(&format!("{}, {}", node.title, status_label(node.status))),
        dc = esc(&format!("{{sel: ${signal} === '{id}'}}")),
        click = esc(&format!("${signal} = '{id}'")),
        key = esc(&format!("(evt.key === 'Enter' || evt.key === ' ') && (evt.preventDefault(), ${signal} = '{id}')")),
        full = esc(&node.title),
        rx = if node.kind == PlanNodeKind::Task { 10.0 } else { h / 2.0 },
    )
}

fn task_text(node: &PlanNode, at: &PlacedNode) -> String {
    let left = at.x + 14.0;
    let mut out = format!(
        r#"<text x="{left}" y="{}">{}</text><text class="s" x="{left}" y="{}">{}</text>"#,
        at.y + 28.0,
        esc(&clip(&node.title, TITLE_CLIP_CHARS)),
        at.y + 48.0,
        status_label(node.status),
    );
    if !node.refs.is_empty() {
        let _ = write!(
            out,
            r#"<text class="c" x="{}" y="{}" text-anchor="end">{} ref{}</text>"#,
            at.x + at.width - 14.0,
            at.y + 48.0,
            node.refs.len(),
            if node.refs.len() == 1 { "" } else { "s" }
        );
    }
    if let Some(link) = &node.layer_link {
        let chip = format!("\u{2197} {} \u{b7} {}", link.layer, link.node.as_str());
        let _ = write!(
            out,
            r#"<text class="c" x="{left}" y="{}">{}</text>"#,
            at.y + 66.0,
            esc(&clip(&chip, CHIP_CLIP_CHARS))
        );
    }
    out
}

fn inspector(plan: &Plan) -> String {
    let mut out = format!(
        r#"<p class="empty" data-show="${SELECTED_SIGNAL} === ''">Select a step to see its notes, files and link to the diagram.</p>"#
    );
    for node in &plan.nodes {
        out.push_str(&panel(node));
    }
    out
}

fn panel(node: &PlanNode) -> String {
    let notes = if node.notes.is_empty() {
        String::new()
    } else {
        format!(r#"<h3>Notes</h3><p class="notes">{}</p>"#, esc(&node.notes))
    };
    let refs = if node.refs.is_empty() {
        String::new()
    } else {
        format!("<h3>Files</h3><ul>{}</ul>", node.refs.iter().map(ref_item).collect::<String>())
    };
    let link = node.layer_link.as_ref().map_or_else(String::new, |link| {
        format!(
            r#"<h3>Diagram</h3><a href="{}">{} &middot; {}</a>"#,
            esc(&layer_link_href(link)),
            esc(&link.layer),
            esc(link.node.as_str())
        )
    });
    format!(
        r#"<section data-show="${SELECTED_SIGNAL} === '{id}'" style="display:none"><h2>{title}</h2><span class="badge {status}">{label}</span>{notes}{refs}{link}</section>"#,
        id = esc(node.id.as_str()),
        title = esc(&node.title),
        status = status_class(node.status),
        label = status_label(node.status),
    )
}

fn ref_item(reference: &PlanRef) -> String {
    let symbol = reference.symbol.as_deref().map_or_else(String::new, |s| format!(" <code>{}</code>", esc(s)));
    let note =
        reference.note.as_deref().map_or_else(String::new, |n| format!(r#" <span class="muted">{}</span>"#, esc(n)));
    format!("<li><code>{}</code>{symbol}{note}</li>", esc(&reference.path))
}

#[cfg(test)]
mod tests {
    use cel_core::{Id, PlanEdge, PlanNodeId};

    use super::*;

    const HOSTILE: &str = r#"<script>alert(1)</script> "q" 'a' & <img src=x onerror=1>"#;

    fn hostile_plan() -> Plan {
        let id = |s: &str| PlanNodeId::new(s).expect("id");
        let node = |i: &str, kind, status| PlanNode {
            id: id(i),
            kind,
            title: HOSTILE.to_owned(),
            status,
            notes: HOSTILE.to_owned(),
            refs: vec![PlanRef {
                path: HOSTILE.to_owned(),
                symbol: Some(HOSTILE.to_owned()),
                note: Some(HOSTILE.to_owned()),
            }],
            layer_link: Some(LayerLink { layer: HOSTILE.to_owned(), node: Id::new("api").expect("id") }),
            child_plan: None,
        };
        Plan {
            name: "p".to_owned(),
            title: HOSTILE.to_owned(),
            description: HOSTILE.to_owned(),
            nodes: vec![
                node("start", PlanNodeKind::Start, PlanStatus::Done),
                node("t", PlanNodeKind::Task, PlanStatus::Proposed),
                node("complete", PlanNodeKind::Complete, PlanStatus::Proposed),
            ],
            edges: vec![PlanEdge { from: id("start"), to: id("t") }, PlanEdge { from: id("t"), to: id("complete") }],
        }
    }

    #[test]
    fn test_plan_fragment_escapes_every_piece_of_plan_text() {
        let html = plan_fragment(&hostile_plan());
        for raw in ["<script", "<img", r#"onerror=1>"#, r#""q""#] {
            assert!(!html.contains(raw), "{raw} leaked: {html}");
        }
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    }

    #[test]
    fn test_plan_page_escapes_the_title_and_index_escapes_summaries() {
        assert!(!plan_page(&hostile_plan()).contains("<script>alert"));
        let summary = PlanSummary { name: "p".to_owned(), title: HOSTILE.to_owned(), done: 1, total: 2, parent: None };
        let index = plans_index_page(&[summary]);
        assert!(!index.contains("<script>alert") && !index.contains("<img"));
        assert!(index.contains("1 of 2 done") && index.contains("width:50%"));
    }

    #[test]
    fn test_layer_link_percent_encodes_layer_and_node() {
        let link = LayerLink { layer: "feat/x y".to_owned(), node: Id::new("api").expect("id") };
        assert_eq!(layer_link_href(&link), "/node/api?layer=feat%2Fx%20y");
    }

    #[test]
    fn test_plan_page_has_a_mobile_layout_with_sheet_zoom_and_close() {
        assert!(STYLE.contains(&format!("@media {} {{", crate::page::MOBILE_QUERY)));
        let html = plan_fragment(&hostile_plan());
        for part in ["id=\"plan-zoom\"", "id=\"plan-close\"", "Fit to width", "data-attr:style="] {
            assert!(html.contains(part), "{part} missing: {html}");
        }
        assert!(html.contains("{open: $_sel !== &#39;&#39;}") || html.contains("open: $_sel"), "{html}");
        assert!(plan_page(&hostile_plan()).contains("_zoom"));
    }

    #[test]
    fn test_clip_counts_characters_not_bytes() {
        assert_eq!(clip("abc", 3), "abc");
        assert_eq!(clip("\u{e9}\u{e9}\u{e9}\u{e9}", 3), "\u{e9}\u{e9}\u{2026}");
    }
}
