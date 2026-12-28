//! The HTML shell. Datastar signals hold the view state (see the `server` module docs); the
//! only script of our own is client-side pan and zoom on `#viewport`, which the server never
//! patches so its transform survives every morph.

use std::collections::BTreeMap;

use cel_app::{LayerInfo, WorktreeMark};
use cel_core::Codebase;

use crate::adr_page::ADRS_ROUTE;
use crate::badge::StoreBadge;
use crate::base::Base;
use crate::layout::Bounds;
use crate::plan_page::{PLANS_ROUTE, PROJECTS_ROUTE};
use crate::render::{AREA_STYLE_ID, EXTENT_ID, Fragments, NODE_ID_PREFIX, SELECTION_ID, esc};
use crate::rules_page::RULES_ROUTE;
use crate::sidebar::SIDEBAR_ROW_CAP;

const STYLE: &str = r#"
  :root { color-scheme: dark; --sidebar-width: 22rem; --pulse-duration: 1.2s; }
  html, body { height: 100%; }
  body { margin: 0; overflow: hidden; display: flex; flex-direction: column; background: #0d1117; color: #c9d1d9; font: 13px system-ui, sans-serif; }
  header { flex: none; display: flex; flex-wrap: wrap; gap: 16px; align-items: center; padding: 8px 12px; border-bottom: 1px solid #30363d; }
  #layers { display: flex; gap: 6px; align-items: center; }
  #store { color: #8b949e; }
  #store b { color: #f85149; }
  #store small { display: inline-block; max-width: 24em; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; vertical-align: bottom; }
  .layer, #crumbs button { background: #161b22; color: inherit; border: 1px solid #30363d; border-radius: 6px; padding: 4px 10px; cursor: pointer; }
  .layer.active { border-color: #58a6ff; background: #1f2d3d; }
  .layer .order { color: #58a6ff; font-weight: 700; margin-right: 4px; }
  .layer small { color: #8b949e; }
  #plans-link { color: inherit; text-decoration: none; background: #161b22; border: 1px solid #30363d; border-radius: 6px; padding: 4px 10px; }
  #crumbs { display: flex; gap: 8px; align-items: center; }
  #crumbs button:disabled { opacity: .4; cursor: default; }
  .legend { display: flex; gap: 12px; margin-left: auto; align-items: center; }
  .swatch { display: inline-block; width: 18px; height: 10px; border: 2px solid #6e7681; border-radius: 3px; margin-right: 4px; vertical-align: middle; }
  .swatch.added { border-color: #3fb950; }
  .swatch.modified { border-color: #d29922; border-style: dashed; }
  .swatch.removed { border-color: #f85149; border-style: dotted; opacity: .55; }
  .swatch.conflict { border-color: #ff4fd8; border-width: 3px; }
  .swatch.violation-must { border-color: #ff4fd8; border-width: 3px; border-radius: 6px; }
  .swatch.violation-should { border-color: #e3b341; border-width: 3px; border-style: dashed; border-radius: 6px; }
  .swatch.violation-glow { border-color: #6e7681; border-radius: 6px; box-shadow: 0 0 5px #ff4fd8; }
  .swatch.impacted { border-color: #39d0d8; border-width: 3px; box-shadow: 0 0 5px #39d0d8; }
  .rule-problems { color: #ff4fd8; border: 1px solid #ff4fd8; border-radius: 6px; padding: 2px 8px; }
  #rules-toggle { background: #161b22; color: inherit; border: 1px solid #30363d; border-radius: 6px; padding: 4px 10px; cursor: pointer; }
  #rules-toggle.active { border-color: #58a6ff; background: #1f2d3d; }
  main#workspace { flex: 1 1 auto; min-height: 0; display: flex; }
  svg#canvas { display: block; flex: 1 1 auto; min-width: 0; min-height: 0; touch-action: none; }
  #sidebar { flex: none; width: var(--sidebar-width); min-height: 0; display: flex; flex-direction: column; border-left: 1px solid #30363d; }
  #sidebar.collapsed { width: auto; }
  #sidebar.collapsed #sidebar-scroll { display: none; }
  #sidebar-toggle { flex: none; display: flex; gap: 6px; align-items: center; background: #161b22; color: inherit; border: 0; border-bottom: 1px solid #30363d; padding: 8px 12px; font: inherit; font-weight: 700; cursor: pointer; }
  #sidebar-scroll { flex: 1 1 auto; min-height: 0; overflow-y: auto; padding: 8px; }
  #sidebar :is(button, summary):focus-visible { outline: 2px solid #58a6ff; outline-offset: 1px; }
  #sidebar ul { list-style: none; margin: 0; padding: 0; }
  #sidebar h4 { margin: 10px 0 4px; font-size: 11px; text-transform: uppercase; color: #8b949e; }
  #sidebar .empty { color: #8b949e; }
  .layer-section { margin-bottom: 12px; }
  .layer-head { display: flex; flex-wrap: wrap; gap: 4px 10px; align-items: baseline; width: 100%; text-align: left; background: #161b22; color: inherit; border: 1px solid #30363d; border-radius: 6px; padding: 6px 10px; font: inherit; cursor: pointer; }
  .layer-head[aria-expanded="true"] { border-color: #58a6ff; }
  .layer-name { font-weight: 700; }
  .layer-state { color: #8b949e; }
  .counts { display: flex; gap: 8px; }
  .count.added { color: #3fb950; }
  .count.modified { color: #d29922; }
  .count.removed { color: #f85149; }
  .rules-state { color: #8b949e; }
  .rules-state.has-violations, .conflict-count { color: #ff4fd8; }
  li.violation { margin-bottom: 6px; padding: 4px 8px; background: #161b22; border-left: 3px solid; border-radius: 0 6px 6px 0; }
  li.violation-must { border-color: #ff4fd8; }
  li.violation-should { border-color: #e3b341; border-left-style: dashed; }
  .violation .severity { font-weight: 700; margin-right: 6px; }
  .violation-must .severity { color: #ff4fd8; }
  .violation-should .severity { color: #e3b341; }
  .violation .invariant, .violation .rule { color: #8b949e; margin-right: 6px; }
  .violation .elements { display: flex; flex-wrap: wrap; gap: 4px; margin-top: 4px; }
  li.conflict { margin-bottom: 4px; color: #8b949e; }
  .ref { background: #21262d; color: #c9d1d9; border: 1px solid #30363d; border-radius: 4px; padding: 1px 6px; font: inherit; cursor: pointer; }
  .group > summary { cursor: pointer; color: #8b949e; padding: 4px 0; }
  .row { display: flex; flex-wrap: wrap; gap: 2px 8px; align-items: baseline; width: 100%; text-align: left; background: none; color: inherit; border: 0; border-left: 3px solid transparent; border-radius: 0 4px 4px 0; padding: 4px 6px; font: inherit; cursor: pointer; }
  .row:hover { background: #161b22; }
  .row .status-label { font-size: 11px; text-transform: uppercase; color: #8b949e; }
  .row .kind, .row .fields { color: #8b949e; }
  .row .name { font-weight: 600; }
  .row.violated { border-left-color: #ff4fd8; }
  .row .cue { order: 2; margin-left: auto; color: #ff4fd8; font-size: 11px; }
  .row.conflicted { background: #2a1426; box-shadow: inset 0 0 0 1px #ff4fd8; }
  .row[aria-disabled="true"] { cursor: not-allowed; }
  .row[aria-disabled="true"] :is(.swatch, .kind, .name, .status-label) { opacity: .55; }
  .ref[aria-disabled="true"] { cursor: not-allowed; opacity: .55; }
  .more { margin: 4px 0; color: #8b949e; }
  .row .reason { flex-basis: 100%; color: #8b949e; font-size: 11px; font-style: italic; }
  .show-more { width: 100%; margin-top: 6px; background: #161b22; color: inherit; border: 1px dashed #30363d; border-radius: 6px; padding: 4px; font: inherit; cursor: pointer; }
  .node .body { fill: #21262d; stroke: #6e7681; stroke-width: 1.5; }
  .node .rim { fill: none; stroke: #6e7681; stroke-width: 1.5; }
  .node text { fill: #e6edf3; font-family: system-ui, sans-serif; font-size: 13px; text-anchor: middle; dominant-baseline: middle; pointer-events: none; }
  .node text.kind { fill: #8b949e; font-size: 11px; }
  .node.drill { cursor: pointer; }
  .node.kind-actor .body { stroke-dasharray: 6 4; }
  .node.kind-service .body, .node.kind-system .body { stroke-width: 2.6; }
  .node.kind-protocol .body { stroke-width: 2; }
  .node.kind-adr { cursor: pointer; }
  .node.kind-adr .body { stroke-dasharray: 2 3; stroke-width: 2; }
  .node.retired { opacity: .45; }
  .node.container .body { fill-opacity: .1; pointer-events: none; }
  .node.container .title-bar { fill: #30363d; }
  .node.frame .body { fill: none; stroke-dasharray: 10 6; pointer-events: none; }
  .node.frame .title-bar { fill: #21262d; }
  .node.context { opacity: .6; }
  .node.context text.name { font-size: 12px; }
  .node.status-added .body { stroke: #3fb950; stroke-width: 3; }
  .node.status-modified .body { stroke: #d29922; stroke-width: 3; stroke-dasharray: 8 4; }
  .node.status-removed { opacity: .55; }
  .node.status-removed .body { stroke: #f85149; stroke-width: 2; stroke-dasharray: 2 4; }
  .node.status-removed text.name { text-decoration: line-through; }
  .node.changed-below .body { filter: drop-shadow(0 0 5px #d29922); }
  .node.impacted .body { stroke: #39d0d8; stroke-width: 3.5; filter: drop-shadow(0 0 6px #39d0d8); }
  .node.impacted-below .body { filter: drop-shadow(0 0 6px #39d0d8); }
  .node.changed-below.impacted .body, .node.changed-below.impacted-below .body { filter: drop-shadow(0 0 5px #d29922) drop-shadow(0 0 6px #39d0d8); }
  .node.conflict .body { stroke: #ff4fd8; stroke-width: 4; }
  .rule-ring { fill: none; pointer-events: none; }
  .node .rule-ring { stroke-width: 3; }
  .node .rule-ring.violation-must, .edge .rule-ring.violation-must { stroke: #ff4fd8; }
  .node .rule-ring.violation-should, .edge .rule-ring.violation-should { stroke: #e3b341; stroke-dasharray: 8 4; }
  .node.violation-below .body { filter: drop-shadow(0 0 5px #ff4fd8); }
  .node.changed-below.violation-below .body { filter: drop-shadow(0 0 5px #d29922) drop-shadow(0 0 5px #ff4fd8); }
  .edge .route { fill: none; stroke: #6e7681; stroke-width: 1.6; }
  .edge text.label { fill: #8b949e; font-family: system-ui, sans-serif; font-size: 11px; text-anchor: middle; dominant-baseline: middle; }
  .edge .count circle { fill: #30363d; stroke: #8b949e; stroke-width: 1; }
  .edge .count text { fill: #e6edf3; font-family: system-ui, sans-serif; font-size: 10px; text-anchor: middle; dominant-baseline: middle; }
  .edge.context .route { stroke-dasharray: 4 3; }
  .edge.status-added .route { stroke: #3fb950; stroke-width: 2.5; }
  .edge.status-modified .route { stroke: #d29922; stroke-width: 2.5; stroke-dasharray: 8 4; }
  .edge.status-removed { opacity: .55; }
  .edge.status-removed .route { stroke: #f85149; stroke-dasharray: 2 4; }
  .edge.conflict .route { stroke: #ff4fd8; stroke-width: 3.5; }
  .edge .rule-ring { stroke-width: 8; stroke-opacity: .45; }
  #extent { fill: none; stroke: none; pointer-events: none; }
  #selection.selection-ring { fill: none; stroke: #58a6ff; stroke-width: 3; pointer-events: none; }
  #selection.pulse { animation: pulse var(--pulse-duration) ease-out 1; }
  @keyframes pulse { from { stroke-width: 14; stroke-opacity: .25; } to { stroke-width: 3; stroke-opacity: 1; } }
  @media (prefers-reduced-motion: reduce) { #selection.pulse { animation: none; } }
  #banner-slot { flex: none; display: flex; flex-direction: column; background: #11161d; }
  #banner-slot:has(#narration-banner:empty) .banner-toggle { display: none; }
  .banner { display: flex; flex-direction: column; align-items: flex-start; gap: 4px; padding: 6px 12px; border-bottom: 1px solid #30363d; background: #11161d; }
  .banner-toggle { align-self: flex-start; background: none; color: #8b949e; border: 0; padding: 6px 12px 0; font: inherit; cursor: pointer; text-decoration: underline; }
  #banner-body { max-height: 30vh; overflow-y: auto; align-self: stretch; }
  .banner-layer { margin-bottom: 8px; }
  .banner-name { margin: 0; font-size: 13px; }
  .banner-text { margin: 2px 0; white-space: pre-wrap; overflow-wrap: anywhere; }
  .banner-meta { margin: 0; color: #8b949e; font-size: 11px; }
  .stale { color: #d29922; border: 1px solid #d29922; border-radius: 4px; padding: 0 4px; cursor: help; }
  .banner-notes { list-style: none; margin: 4px 0 0; padding: 0; }
  .note { padding: 2px 8px; border-left: 3px solid #6e7681; }
  .note-must { border-color: #ff4fd8; }
  .note-should { border-color: #e3b341; border-left-style: dashed; }
  .note .severity, .note .kind { margin-right: 6px; font-size: 11px; text-transform: uppercase; color: #8b949e; }
  .note-must .severity { color: #ff4fd8; }
  .note-should .severity { color: #e3b341; }
  .note .note-text { white-space: pre-wrap; overflow-wrap: anywhere; }
  .note .note-author { margin-left: 6px; color: #8b949e; font-size: 11px; }
  .badge circle { stroke: #0d1117; stroke-width: 1.5; }
  .badge text { fill: #0d1117; font-family: system-ui, sans-serif; font-size: 10px; font-weight: 700; text-anchor: middle; dominant-baseline: middle; pointer-events: none; }
  .badge-must circle { fill: #ff4fd8; }
  .badge-should circle { fill: #e3b341; }
  .badge-info circle { fill: #8b949e; }
  .swatch.sev-must { border-color: #ff4fd8; border-width: 3px; border-radius: 6px; }
  .swatch.sev-should { border-color: #e3b341; border-width: 3px; border-style: dashed; border-radius: 6px; }
  .swatch.sev-info { border-color: #8b949e; border-radius: 6px; }
  .filter { display: flex; gap: 4px; margin-bottom: 4px; }
  .filter-btn { background: #161b22; color: inherit; border: 1px solid #30363d; border-radius: 6px; padding: 1px 8px; font: inherit; cursor: pointer; }
  .filter-btn.active { border-color: #58a6ff; background: #1f2d3d; }
  .row.annotation .sev-label { font-size: 11px; text-transform: uppercase; color: #8b949e; }
  .row.ann-resolved, .row.ann-dismissed { opacity: .6; }
  div.row.annotation { cursor: default; }
  #sidebar-tabs { flex: none; display: flex; border-bottom: 1px solid #30363d; }
  #sidebar.collapsed #sidebar-tabs { display: none; }
  .sidebar-tab { flex: 1; background: none; color: #8b949e; border: 0; border-bottom: 2px solid transparent; padding: 6px 10px; font: inherit; font-weight: 600; cursor: pointer; }
  .sidebar-tab.active { color: #c9d1d9; border-bottom-color: #58a6ff; }
  #impact-form { display: flex; flex-direction: column; gap: 4px; padding-bottom: 8px; border-bottom: 1px solid #30363d; }
  #impact-form input, #impact-form select { background: #0d1117; color: inherit; border: 1px solid #30363d; border-radius: 6px; padding: 3px 6px; font: inherit; }
  .impact-buttons { display: flex; gap: 4px; }
  .impact-summary { color: #8b949e; font-size: 12px; margin: 6px 0; }
  .impact-error { color: #f85149; overflow-wrap: anywhere; }
  #sidebar .code-tree, #sidebar .code-tree ul { list-style: none; margin: 0; padding: 0; }
  #sidebar .code-tree ul { padding-left: 12px; border-left: 1px solid #21262d; margin-left: 5px; }
  .code-dir summary { cursor: pointer; font-family: ui-monospace, monospace; font-size: 12px; padding: 2px 0; color: #c9d1d9; }
  .code-dir summary small { color: #8b949e; }
  .code-file { padding: 2px 0; }
  .code-file-link { display: inline-flex; gap: 6px; align-items: baseline; background: none; border: 0; border-radius: 4px; color: #58a6ff; font: 12px ui-monospace, monospace; padding: 1px 4px; cursor: pointer; text-align: left; overflow-wrap: anywhere; }
  .code-file-link:hover { background: #161b22; }
  .code-file-link.active { background: #1f2d3d; }
  .code-file-link.unmapped { color: #8b949e; cursor: default; }
  .code-status { font-weight: 700; width: 1ch; flex: none; }
  .code-file-link.status-a .code-status { color: #3fb950; }
  .code-file-link.status-m .code-status, .code-file-link.status-t .code-status { color: #d29922; }
  .code-file-link.status-d .code-status { color: #f85149; }
  .code-file-link.status-r .code-status, .code-file-link.status-c .code-status { color: #39d0d8; }
  .code-owners { display: flex; flex-wrap: wrap; gap: 2px 8px; margin-left: 22px; font-size: 11px; }
  .code-owner { background: none; border: 0; padding: 0; color: #8b949e; font: inherit; cursor: pointer; }
  button.code-owner:hover { color: #58a6ff; text-decoration: underline; }
  span.code-owner { cursor: default; }
  .code-owner.none { font-style: italic; }
  .code-near { color: #d29922; }
  .code-note { pointer-events: none; }
  .code-tag { pointer-events: auto; cursor: pointer; }
  .code-tag:hover rect { fill: #134447; }
  .code-tag rect { fill: #0b2a2c; stroke: #39d0d8; stroke-width: 1; }
  .code-tag text { fill: #39d0d8; font: 10px ui-monospace, monospace; text-anchor: middle; dominant-baseline: middle; }
  .code-callout rect { fill: #0b1a1c; fill-opacity: .96; stroke: #39d0d8; stroke-width: 1.5; }
  .code-callout line { stroke: #39d0d8; stroke-width: 1.5; stroke-dasharray: 3 3; }
  .code-callout text { fill: #c9d1d9; font-family: ui-monospace, monospace; dominant-baseline: middle; }
  .code-callout text.head { fill: #39d0d8; font-weight: 700; }
  .code-callout text.summary { fill: #e6edf3; font-family: system-ui, sans-serif; }
  .code-callout text.file { fill: #8b949e; }
  .code-callout text.hint, .code-callout text.more { fill: #8b949e; font-style: italic; }
  #sidebar .branches ul { list-style: none; margin: 0; padding: 0; }
  #sidebar .branches li { display: flex; flex-wrap: wrap; align-items: baseline; gap: 2px 8px; padding: 2px 0; }
  .branches code { overflow-wrap: anywhere; }
  .branches .filter-btn { margin-left: auto; }
  .branch-merged { color: #3fb950; }
  .branch-open { color: #d29922; }
  .branch-hint { color: #8b949e; }
  .worktree-mark { color: #d29922; }
  .model-invalid { color: #f85149; }
  .worktree-place { color: #8b949e; }
  .layer.activity { animation: activity 1s ease-in-out infinite alternate; }
  @keyframes activity { from { box-shadow: 0 0 0 0 #3fb95000; } to { box-shadow: 0 0 0 4px #3fb95099; } }
  @media (prefers-reduced-motion: reduce) { .layer.activity { animation: none; box-shadow: 0 0 0 2px #3fb950; } }
  #legend-toggle, #zoom-controls { display: none; }
  main#workspace { position: relative; }
  @media (max-width: 720px) {
    header { gap: 6px 8px; padding: 6px 8px; }
    #crumbs { order: 1; flex: 1 1 auto; min-width: 0; }
    #crumbs button { flex: none; min-height: 36px; padding: 6px 14px; font: inherit; font-weight: 700; }
    #crumbs span { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
    #rules-toggle, #legend-toggle, #rule-problems { order: 2; }
    #rules-toggle, #legend-toggle { min-height: 36px; font: inherit; }
    #legend-toggle { display: inline-block; background: #161b22; color: inherit; border: 1px solid #30363d; border-radius: 6px; padding: 4px 10px; cursor: pointer; }
    header.legend-open #legend-toggle { border-color: #58a6ff; background: #1f2d3d; }
    #layers { order: 3; flex: 1 1 100%; min-width: 0; overflow-x: auto; overscroll-behavior-x: contain; scroll-snap-type: x proximity; scrollbar-width: none; padding-bottom: 2px; }
    #layers::-webkit-scrollbar { display: none; }
    #layers strong { flex: none; }
    .layer { flex: none; white-space: nowrap; min-height: 36px; scroll-snap-align: start; font: inherit; }
    #store { order: 4; flex: 1 1 100%; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-size: 11px; }
    .legend { display: none; order: 5; flex: 1 1 100%; flex-wrap: wrap; gap: 6px 12px; margin-left: 0; }
    header.legend-open .legend { display: flex; }
    #banner-body { max-height: 22vh; }
    #sidebar { position: absolute; z-index: 2; left: 8px; right: 8px; bottom: 8px; width: auto; max-height: 65%; background: #0d1117; border: 1px solid #30363d; border-radius: 10px; overflow: hidden; box-shadow: 0 6px 24px #000a; }
    #sidebar.collapsed { left: auto; }
    #sidebar.collapsed #sidebar-toggle { border-bottom: 0; }
    #sidebar-toggle { min-height: 40px; }
    #sidebar :is(.row, .ref, .layer-head, .filter-btn, .show-more) { min-height: 32px; }
    #impact-form input, #impact-form select { font-size: 16px; }
    #zoom-controls { display: flex; flex-direction: column; gap: 6px; position: absolute; z-index: 1; left: 8px; bottom: 8px; }
    button { touch-action: manipulation; }
    #zoom-controls button { width: 40px; height: 40px; background: #161b22e6; color: inherit; border: 1px solid #30363d; border-radius: 8px; font: 700 18px system-ui, sans-serif; cursor: pointer; }
  }
"#;

/// Below this width the page is laid out for a phone: the layers become a scrolling bar, the legend
/// folds behind a toggle, the sidebar floats over the canvas and folds away when the canvas is used,
/// and zoom buttons appear. `STYLE` repeats it in its `@media` rule.
const CANVAS_ID: &str = "canvas";
const VIEWPORT_ID: &str = "viewport";
const ZOOM_CONTROLS_ID: &str = "zoom-controls";

pub(crate) const MOBILE_QUERY: &str = "(max-width: 720px)";
/// A JavaScript test of whether the mobile layout is in force.
fn mobile_test() -> String {
    format!("matchMedia('{MOBILE_QUERY}').matches")
}

const SECONDS_PER_DAY: u64 = 86_400;

/// The sidebar's code-change form and the element its results are patched into. The inputs are
/// bound to the `impactBase` and `impactHead` signals; submitting posts every signal, and the
/// answer arrives through the open stream, which re-renders the results.
/// A project of several codebases asks which one the revisions are of.
fn impact_form(base: &Base, codebases: &[Codebase]) -> String {
    let choices = codebases.iter().map(|c| format!("<option>{}</option>", esc(&c.name))).collect::<String>();
    let codebase = match codebases {
        [] | [_] => String::new(),
        _ => format!(r#"<select data-bind="impactCodebase" aria-label="codebase">{choices}</select>"#),
    };
    format!(
        r#"<form id="impact-form" data-on:submit__prevent="@post('{impact}')">{codebase}<input type="text" data-bind="impactBase" placeholder="base revision (default branch)" aria-label="base revision" autocomplete="off"><input type="text" data-bind="impactHead" placeholder="head revision (HEAD)" aria-label="head revision" autocomplete="off"><div class="impact-buttons"><button type="submit">Show</button><button type="button" data-on:click="@delete('{impact}')">Clear</button></div></form><div id="impact-results"></div>"#,
        impact = base.url(IMPACT_ROUTE),
    )
}

/// The tab the sidebar shows: `layers`, the changes of every active layer, or `code`, the files a
/// code change edits.
const TAB_LAYERS: &str = "layers";
const TAB_CODE: &str = "code";

/// The tab bar and the two tab panels. Only the panel shown is visible; both stay in the page, so
/// the stream keeps patching the hidden one and switching back shows it current.
fn sidebar_tabs(base: &Base, codebases: &[Codebase]) -> String {
    let tab = |name: &str, label: &str| {
        let literal = js_literal(name);
        format!(
            r#"<button type="button" role="tab" id="tab-{name}" class="sidebar-tab" aria-controls="panel-{name}" data-class="{{active: $_sidebarTab === {literal}}}" data-attr="{{'aria-selected': $_sidebarTab === {literal} ? 'true' : 'false'}}" data-on:click="$_sidebarTab = {literal}">{label}</button>"#
        )
    };
    let show = |name: &str| esc(&format!("$_sidebarTab === {}", serde_json::Value::String(name.to_owned())));
    format!(
        concat!(
            r#"<div id="sidebar-tabs" role="tablist">{layers_tab}{code_tab}</div>"#,
            r#"<div id="sidebar-scroll" data-on:click="{nav}"><div id="panel-{layers}" role="tabpanel" aria-labelledby="tab-{layers}" data-show="{show_layers}"><div id="sidebar-body"></div></div>"#,
            r#"<div id="panel-{code}" role="tabpanel" aria-labelledby="tab-{code}" data-show="{show_code}" style="display: none">{form}</div></div>"#,
        ),
        layers_tab = tab(TAB_LAYERS, "Layers"),
        code_tab = tab(TAB_CODE, "Code"),
        layers = TAB_LAYERS,
        code = TAB_CODE,
        show_layers = show(TAB_LAYERS),
        show_code = show(TAB_CODE),
        form = impact_form(base, codebases),
        nav = esc(&sidebar_nav_handler()),
    )
}

/// `ms` since the Unix epoch as a UTC time of day, `14:03:22 UTC`. The server's clock and the
/// viewer's may be in different zones, so the zone is named rather than guessed.
pub(crate) fn utc_time_of_day(ms: u64) -> String {
    let seconds = (ms / 1000) % SECONDS_PER_DAY;
    format!("{:02}:{:02}:{:02} UTC", seconds / 3600, seconds / 60 % 60, seconds % 60)
}

/// The badges a worktree layer carries wherever it is named: `uncommitted` and why its newest
/// model did not load. Empty for a layer read from git.
pub(crate) fn worktree_badges(mark: Option<&WorktreeMark>) -> String {
    let Some(mark) = mark else {
        return String::new();
    };
    let mut out = String::new();
    if mark.uncommitted {
        out.push_str(r#" <small class="worktree-mark">uncommitted</small>"#);
    }
    if let Some(reason) = &mark.invalid {
        out.push_str(&format!(r#" <small class="model-invalid">model invalid: {}</small>"#, esc(reason)));
    }
    out
}

/// Fires on any click inside the diagram: opens the record of a decision, drills into the nearest node that has children, selects
/// the box whose code-change tag was clicked (which opens its note), and clears the selection when
/// the click lands on neither a box, a line nor a tag. The click that ends a pan
/// never gets here: `PAN_ZOOM` swallows it. On a phone, where the sidebar floats over the canvas,
/// using the canvas also folds the sidebar away.
fn drill_handler(base: &Base) -> String {
    format!(
        "const d = evt.target.closest('.kind-adr'); if (d) {{ window.location.href = '{adrs}#' + d.id.slice({prefix}) }} const t = evt.target.closest('[data-focus]'); if (t) {{ {push} $_trail = [...$_trail, $focus]; $focus = t.dataset.focus }} const c = evt.target.closest('.code-tag[data-select]'); if (c) {{ $selected = c.dataset.select }} else if (!evt.target.closest('.node, .edge')) {{ $selected = '' }} if ({mobile}) {{ $_sidebarCollapsed = true }}",
        adrs = base.url(ADRS_ROUTE),
        prefix = NODE_ID_PREFIX.len(),
        mobile = mobile_test(),
        push = PUSH_HISTORY,
    )
}
/// On a phone, a sidebar entry that takes you to an element folds the sidebar away so the element
/// can be seen; the entry's own handler has already run by the time the click bubbles here.
fn sidebar_nav_handler() -> String {
    format!(
        "if ({mobile} && evt.target.closest('button.row:not([aria-disabled]), button.ref:not([aria-disabled]), button.code-file-link, button.code-owner')) {{ $_sidebarCollapsed = true }}",
        mobile = mobile_test(),
    )
}
/// Where the sidebar's collapsed state is remembered in the browser.
const SIDEBAR_STORAGE_KEY: &str = "cel.sidebarCollapsed";
/// Storage can be missing or throw (private mode, blocked site data); the sidebar then simply starts
/// open on every visit, so the failure is deliberately ignored. On a phone the sidebar always
/// starts folded, leaving the canvas the whole screen. "Phone" means the narrow layout, so a
/// desktop window under the breakpoint behaves the same way: the floating sidebar is in force there.
fn sidebar_restore_handler() -> String {
    format!(
        "if ({mobile}) {{ $_sidebarCollapsed = true }} else {{ try {{ $_sidebarCollapsed = localStorage.getItem('{SIDEBAR_STORAGE_KEY}') === 'true' }} catch (_) {{ }} }}",
        mobile = mobile_test(),
    )
}
/// Toggles the sidebar and remembers the choice. Saving here rather than in an effect keeps the
/// default value from overwriting the stored one before it is restored. A toggle on a phone is not
/// saved: there the sidebar folds away on its own, which says nothing about the desktop preference.
fn sidebar_toggle_handler() -> String {
    format!(
        "$_sidebarCollapsed = !$_sidebarCollapsed; if (!{mobile}) {{ try {{ localStorage.setItem('{SIDEBAR_STORAGE_KEY}', String($_sidebarCollapsed)) }} catch (_) {{ }} }}",
        mobile = mobile_test(),
    )
}
const LEGEND_HANDLER: &str = "$_legendOpen = !$_legendOpen";
/// DOM id of the part of the banner the toggle hides, which the toggle's `aria-controls` names.
pub(crate) const BANNER_BODY_ID: &str = "banner-body";
/// Where the banner's hidden state is remembered in the browser.
const BANNER_STORAGE_KEY: &str = "cel.bannerHidden";
/// Same failure policy as the sidebar's: without storage the banner starts shown on every visit.
fn banner_restore_handler() -> String {
    format!("try {{ $_bannerHidden = localStorage.getItem('{BANNER_STORAGE_KEY}') === 'true' }} catch (_) {{ }}")
}
/// Toggles the banner and remembers the choice. Saving here rather than in an effect keeps the
/// default value from overwriting the stored one before it is restored.
fn banner_toggle_handler() -> String {
    format!(
        "$_bannerHidden = !$_bannerHidden; try {{ localStorage.setItem('{BANNER_STORAGE_KEY}', String($_bannerHidden)) }} catch (_) {{ }}"
    )
}
const RULES_HANDLER: &str = "$rules = !$rules";
/// Back goes up a level, a navigation of its own: the browser's back button returns from it.
fn back_handler() -> String {
    format!("{PUSH_HISTORY} $focus = $_trail.at(-1) ?? ''; $_trail = $_trail.slice(0, -1)")
}

/// The path of the diagram of one node; the top level is `/`. Ids are path-safe by construction.
pub const NODE_ROUTE: &str = "/node/";
/// Where the sidebar's code-change form posts.
pub const IMPACT_ROUTE: &str = "/impact";
/// The live stream of the diagram page.
pub const STREAM_ROUTE: &str = "/stream";
/// The query parameter naming one active layer, repeated in composition order.
pub const LAYER_PARAM: &str = "layer";
/// The query parameter naming the diagram element to pick out.
pub const SELECT_PARAM: &str = "select";

/// Run by every navigation (a drill, Back, a layer toggle) before it changes the view: it opens a
/// new history entry, a copy of the current one, which `URL_SYNC` then rewrites to the new view.
/// Pushing a copy rather than the new URL keeps a single place that spells URLs, and lets anything
/// else that changes the view (a reset from the server, the browser's own back and forward) only
/// rewrite the entry it is on, so a view the server corrects never leaves an entry to go back to.
const PUSH_HISTORY: &str = "history.pushState(history.state, '', location.href);";

/// Keeps the address bar naming the view: `/node/<focus>` (or `/` at the top level) with one
/// `layer` parameter per active layer, in toggle order. The breadcrumb trail rides along in the
/// entry's state so the browser's back and forward restore it; it is copied out of the signal
/// because history state must be cloneable.
fn url_sync_effect(base: &Base) -> String {
    format!(
        "const q = new URLSearchParams(); $layers.forEach(l => q.append('{LAYER_PARAM}', l)); const s = q.toString(); history.replaceState({{trail: [...$_trail]}}, '', ($focus ? '{base}{NODE_ROUTE}' + encodeURIComponent($focus) : '{base}/') + (s ? '?' + s : ''))",
        base = base.as_str(),
    )
}

/// The browser's back and forward: reads the view back out of the URL it landed on, and the trail
/// out of the entry's state (an entry without one, such as a link opened by hand, has none). The
/// signals change, which re-opens the stream; the server resets a view that no longer exists.
fn popstate_handler(base: &Base) -> String {
    format!(
        "const p = location.pathname; $_trail = (evt.state && Array.isArray(evt.state.trail)) ? evt.state.trail : []; $layers = new URLSearchParams(location.search).getAll('{LAYER_PARAM}'); $focus = p.startsWith('{base}{NODE_ROUTE}') ? decodeURIComponent(p.slice({len})) : ''",
        base = base.as_str(),
        len = base.as_str().len() + NODE_ROUTE.len(),
    )
}
/// Reconnect attempts Datastar makes before it gives up on `/stream`. Its counter is not reset
/// by a stream that connects and later drops, so the default of 10 would end a long session
/// that merely rides out a few server restarts.
const STREAM_RETRY_MAX_COUNT: u32 = 1000;

/// Re-runs, and so re-opens the stream, whenever the active layers, the focus, the Rules toggle, the
/// selected element or the sidebar's row limit change. Views
/// the server cannot render are answered with a signal reset rather than an error, so retrying
/// stays reserved for dropped connections.
fn stream_effect(base: &Base) -> String {
    format!(
        "$layers; $focus; $rules; $selected; $sidebarLimit; @get('{stream}', {{retry: 'always', retryMaxCount: {STREAM_RETRY_MAX_COUNT}}})",
        stream = base.url(STREAM_ROUTE),
    )
}

/// Pan and zoom on the viewport group, a fit of the drawing's extent into view each time the
/// server sends the extent of another focus, and a centring on the selection ring (`#selection`)
/// each time its `data-select` changes. An extent that is empty, zero-sized or not a number resets
/// to the identity instead of producing a NaN transform; a bad ring leaves the view alone. The
/// script reads only those two elements' attributes and never recomputes layout. A resize of the
/// diagram (the sidebar toggling) keeps the point at the view's centre where it was.
///
/// A sidebar click on the element that is already selected changes no signal, so no patch brings a
/// new ring; the sidebar's `cel:reveal` event stands in for it and carries the `data-select` it
/// wants centred. It acts only when the ring already holds that value: otherwise the click changed
/// the selection, and the patch that follows reveals it.
///
/// A drag that pans ends in a click on the diagram, which would clear the selection; once the
/// pointer has travelled more than `PAN_CLICK_SLOP` pixels that click is swallowed in the capture
/// phase, before the Datastar handler on the svg sees it. The pointer is captured only once the drag
/// has become a pan, so a press on a box that does not move stays a click on that box (capturing at
/// once would retarget the click to the svg), and a pan may start anywhere, boxes included.
///
/// Two fingers pinch: the zoom follows the change in their distance and the drawing point between
/// them stays under their midpoint, so moving both pans too. Lifting one finger carries on as a
/// one-finger pan from where it is, without a jump, and the click that ends a pinch is swallowed
/// like a pan's. The buttons of the zoom controls (shown on phones) zoom about the centre and refit.
///
/// The ids it works on are filled in by `pan_zoom_script`, so the diagram and the plan page run
/// this one implementation. A morph that rewrites the viewport group drops its `transform`; the
/// observer puts the view back, so a live patch never resets it.
const PAN_ZOOM: &str = r#"
const svg = document.getElementById(__SVG__), vp = document.getElementById(__VIEWPORT__);
const EXTENT_ID = __EXTENT__, CONTROLS_ID = __CONTROLS__;
const FIT_FILL = 0.94, FIT_MAX_ZOOM = 1.5;
// The ring fills 1/SELECT_MARGIN of the view so its neighbours stay visible; a tiny box is not
// blown up past SELECT_MAX_ZOOM, where its text would be larger than anywhere else.
const SELECT_MARGIN = 1.6, SELECT_MAX_ZOOM = 1.25;
// Pointer travel, in pixels, below which a press-and-release is a click with a shaky hand and above
// which it is a pan. A finger drifts further than a mouse during a tap.
const PAN_CLICK_SLOP = 4, PAN_TAP_SLOP = 12;
let k = 1, tx = 0, ty = 0, pan = null, panned = false, fitted = null, selected = "", lastW = svg.clientWidth, lastH = svg.clientHeight;
const transformValue = () => `translate(${tx} ${ty}) scale(${k})`;
const apply = () => vp.setAttribute("transform", transformValue());
const fit = () => {
  const e = document.getElementById(EXTENT_ID), view = e && e.getAttribute("data-view");
  if (view === null || view === fitted) { return; }
  fitted = view;
  const [x, y, w, h] = ["x", "y", "width", "height"].map((a) => parseFloat(e.getAttribute(a)));
  const W = svg.clientWidth, H = svg.clientHeight;
  if (![x, y, w, h, W, H].every(Number.isFinite) || w <= 0 || h <= 0 || W <= 0 || H <= 0) { k = 1; tx = 0; ty = 0; apply(); return; }
  k = Math.min(FIT_MAX_ZOOM, FIT_FILL * Math.min(W / w, H / h));
  tx = (W - w * k) / 2 - x * k; ty = (H - h * k) / 2 - y * k; apply();
};
const reveal = () => {
  const r = document.getElementById("selection"), value = (r && r.getAttribute("data-select")) || "";
  if (value === selected) { return; }
  selected = value;
  if (!value) { return; }
  const [x, y, w, h] = ["x", "y", "width", "height"].map((a) => parseFloat(r.getAttribute(a)));
  const W = svg.clientWidth, H = svg.clientHeight;
  if (![x, y, w, h, W, H].every(Number.isFinite) || w <= 0 || h <= 0 || W <= 0 || H <= 0) { return; }
  k = Math.min(SELECT_MAX_ZOOM, W / (w * SELECT_MARGIN), H / (h * SELECT_MARGIN));
  tx = W / 2 - (x + w / 2) * k; ty = H / 2 - (y + h / 2) * k; apply();
  r.classList.remove("pulse"); void r.getBoundingClientRect(); r.classList.add("pulse");
  r.addEventListener("animationend", () => r.classList.remove("pulse"), { once: true });
};
document.addEventListener("cel:reveal", (e) => {
  const r = document.getElementById("selection");
  if (r && r.getAttribute("data-select") === e.detail) { selected = ""; reveal(); }
});
new MutationObserver(() => {
  fit(); reveal();
  if (vp.getAttribute("transform") !== transformValue()) { apply(); }
}).observe(svg, { subtree: true, childList: true, attributes: true, attributeFilter: ["data-view", "data-select", "transform"] });
fit(); reveal();
new ResizeObserver(() => {
  const W = svg.clientWidth, H = svg.clientHeight;
  if (lastW > 0 && lastH > 0 && W > 0 && H > 0) { tx += (W - lastW) / 2; ty += (H - lastH) / 2; apply(); }
  lastW = W; lastH = H;
}).observe(svg);
// The wheel, the fingers and the buttons never zoom past these. A fit of a huge drawing may already
// sit below ZOOM_MIN; zooming out then stays put rather than jumping in to the bound.
const ZOOM_MIN = 0.02, ZOOM_MAX = 20, ZOOM_STEP = 1.25;
const clampZoom = (nk, from = k) => Math.min(Math.max(ZOOM_MAX, from), Math.max(Math.min(ZOOM_MIN, from), nk));
const zoomAt = (px, py, f) => {
  const nk = clampZoom(k * f);
  if (!Number.isFinite(nk) || nk <= 0) { return; }
  f = nk / k; tx = px - (px - tx) * f; ty = py - (py - ty) * f; k = nk; apply();
};
svg.addEventListener("wheel", (e) => { e.preventDefault(); const r = svg.getBoundingClientRect(); zoomAt(e.clientX - r.left, e.clientY - r.top, e.deltaY < 0 ? 1.1 : 1 / 1.1); }, { passive: false });
const pointers = new Map();
let pinch = null;
const local = (p) => { const r = svg.getBoundingClientRect(); return { x: p.x - r.left, y: p.y - r.top }; };
const startPan = (p) => { pan = { sx: p.x - tx, sy: p.y - ty, x0: p.x, y0: p.y, id: p.id, captured: false }; };
const startPinch = () => {
  const [a, b] = [...pointers.values()], m = local({ x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 });
  pinch = { d: Math.hypot(a.x - b.x, a.y - b.y) || 1, k, wx: (m.x - tx) / k, wy: (m.y - ty) / k };
  pan = null; panned = true;
  for (const p of [a, b]) { try { svg.setPointerCapture(p.id); } catch (_) { } }
};
svg.addEventListener("pointerdown", (e) => {
  // A primary pointer going down means no other was down, whatever the map still holds: an up that
  // landed outside the svg, or on a box a patch had already replaced, never reached us.
  if (e.isPrimary) { pointers.clear(); pinch = null; }
  pointers.set(e.pointerId, { x: e.clientX, y: e.clientY, id: e.pointerId });
  if (pointers.size === 1) { panned = false; startPan(pointers.get(e.pointerId)); }
  else if (pointers.size === 2) { startPinch(); }
});
svg.addEventListener("pointermove", (e) => {
  const p = pointers.get(e.pointerId);
  if (!p) { return; }
  // A mouse let go outside the svg before the drag became a pan (and so was captured) is not a drag.
  if (e.pointerType === "mouse" && e.buttons === 0) { release(e); return; }
  p.x = e.clientX; p.y = e.clientY;
  if (pinch && pointers.size >= 2) {
    const [a, b] = [...pointers.values()], m = local({ x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 });
    k = clampZoom(pinch.k * Math.hypot(a.x - b.x, a.y - b.y) / pinch.d, pinch.k);
    tx = m.x - pinch.wx * k; ty = m.y - pinch.wy * k; apply();
    return;
  }
  if (!pan || pan.id !== e.pointerId) { return; }
  const slop = e.pointerType === "mouse" ? PAN_CLICK_SLOP : PAN_TAP_SLOP;
  if (!panned && Math.hypot(e.clientX - pan.x0, e.clientY - pan.y0) > slop) { panned = true; }
  if (!panned) { return; }
  if (!pan.captured) { pan.captured = true; try { svg.setPointerCapture(e.pointerId); } catch (_) { } }
  tx = e.clientX - pan.sx; ty = e.clientY - pan.sy; apply();
});
const release = (e) => {
  if (!pointers.delete(e.pointerId)) { return; }
  if (pointers.size >= 2) { startPinch(); return; }
  pinch = null;
  if (pointers.size === 1) { const p = [...pointers.values()][0]; startPan(p); pan.captured = true; } else { pan = null; }
};
svg.addEventListener("pointerup", release);
svg.addEventListener("pointercancel", release);
svg.addEventListener("click", (e) => { if (panned) { panned = false; e.stopPropagation(); e.preventDefault(); } }, true);
const zoomCentre = (f) => zoomAt(svg.clientWidth / 2, svg.clientHeight / 2, f);
const controls = CONTROLS_ID && document.getElementById(CONTROLS_ID);
if (controls) {
  controls.querySelector("[id='zoom-in']").addEventListener("click", () => zoomCentre(ZOOM_STEP));
  controls.querySelector("[id='zoom-out']").addEventListener("click", () => zoomCentre(1 / ZOOM_STEP));
  controls.querySelector("[id='zoom-fit']").addEventListener("click", () => { fitted = null; fit(); });
}
"#;

/// The pan-and-zoom script for the svg `svg_id`, moving the group `viewport_id` and fitting the
/// rect `extent_id`; `controls_id` names a container holding the `zoom-in`, `zoom-out` and
/// `zoom-fit` buttons, or is `None` for a page without them. The ids come from constants, never
/// from user text.
pub(crate) fn pan_zoom_script(svg_id: &str, viewport_id: &str, extent_id: &str, controls_id: Option<&str>) -> String {
    let literal = |text: &str| serde_json::Value::String(text.to_owned()).to_string();
    PAN_ZOOM
        .replace("__SVG__", &literal(svg_id))
        .replace("__VIEWPORT__", &literal(viewport_id))
        .replace("__EXTENT__", &literal(extent_id))
        .replace("__CONTROLS__", &controls_id.map_or_else(|| "null".to_owned(), literal))
}

/// The arrow every edge ends in.
const DEFS: &str = r#"<defs><marker id="arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="8" markerHeight="8" orient="auto-start-reverse"><path d="M0 0 L10 5 L0 10 z" fill="context-stroke"/></marker></defs>"#;
/// Room around the drawing in a standalone document.
const DOCUMENT_PADDING: f64 = 20.0;
/// Colour of the page body, repeated as a standalone document's background.
const BACKGROUND: &str = "#0d1117";

/// The pan-and-zoom group with the extent, the selection ring and the member groups, empty or filled.
fn viewport(extent: &str, selection: &str, groups: &[String]) -> String {
    format!(r#"<g id="{VIEWPORT_ID}">{extent}{selection}{}</g>"#, groups.concat())
}

/// A standalone SVG document of `fragments` with the page stylesheet, sized to `bounds`, for
/// looking at a drawing without a browser.
pub fn svg_document(fragments: &Fragments, bounds: &Bounds) -> String {
    let (x, y) = (bounds.min_x - DOCUMENT_PADDING, bounds.min_y - DOCUMENT_PADDING);
    let w = bounds.width().max(1.0) + 2.0 * DOCUMENT_PADDING;
    let h = bounds.height().max(1.0) + 2.0 * DOCUMENT_PADDING;
    format!(
        concat!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="{x:.1} {y:.1} {w:.1} {h:.1}" width="{w:.0}" height="{h:.0}">"#,
            r#"<style>{style}</style>{defs}{areas}<rect x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{h:.1}" fill="{bg}"/>{viewport}</svg>"#,
        ),
        x = x,
        y = y,
        w = w,
        h = h,
        style = STYLE,
        defs = DEFS,
        areas = fragments.style,
        bg = BACKGROUND,
        viewport = viewport(&fragments.extent, &fragments.selection, &fragments.group_elements()),
    )
}

/// A JavaScript string literal for `text`, escaped for an HTML attribute. The JSON encoding makes
/// it a valid literal whatever the text holds, so nothing here depends on the app's name rules.
pub(crate) fn js_literal(text: &str) -> String {
    esc(&serde_json::Value::String(text.to_owned()).to_string())
}

/// The layer toggles. A layer read from a linked worktree carries its badges, and the class
/// `activity` while its model changed recently; the server sends the class, so it survives every
/// morph and ends when the server says so.
pub fn layers_panel(layers: &[LayerInfo], marks: &BTreeMap<String, WorktreeMark>) -> String {
    let mut out = String::from(r#"<div id="layers"><strong>Layers</strong>"#);
    if layers.is_empty() {
        out.push_str(r#"<span class="empty">none loaded</span>"#);
    }
    for layer in layers {
        let (name, literal) = (esc(&layer.name), js_literal(&layer.name));
        let mark = marks.get(&layer.name);
        let class = if mark.is_some_and(|m| m.active) { "layer activity" } else { "layer" };
        out.push_str(&format!(
            concat!(
                r#"<button class="{class}" data-class="{{active: $layers.includes({literal})}}" "#,
                r#"data-on:click="{push} $layers = $layers.includes({literal}) ? $layers.filter(l => l !== {literal}) : [...$layers, {literal}]">"#,
                r#"<span class="order" data-text="$layers.indexOf({literal}) + 1 || ''"></span>{name} <small>{state}, {changes} changes</small>{badges}</button>"#,
            ),
            class = class,
            badges = worktree_badges(mark),
            name = name,
            literal = literal,
            state = layer.state,
            changes = layer.change_count,
            push = esc(PUSH_HISTORY),
        ));
    }
    out.push_str("</div>");
    out
}

/// The view a page opens on: what its URL names, already checked against the loaded model. The
/// default is the top level with no layers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Initial {
    /// The drilled-into node; empty for the top level.
    pub focus: String,
    /// The active layers, in composition order.
    pub layers: Vec<String>,
    /// The element to pick out, as its `Ref` prints; empty for none.
    pub selected: String,
    /// The levels above `focus`, top first, as the Back button walks them (`""` is the top).
    pub trail: Vec<String>,
}

/// Where the project sits in a multi-project server: a link back to the list and its name.
fn project_crumb(base: &Base) -> String {
    base.name().map_or_else(String::new, |name| {
        format!(
            r#"<a id="projects-link" href="{PROJECTS_ROUTE}">Projects</a><strong class="project-name">{}</strong>"#,
            esc(name)
        )
    })
}

/// The whole page, opening on `initial`.
pub fn page(
    base: &Base,
    layers: &[LayerInfo],
    marks: &BTreeMap<String, WorktreeMark>,
    store: Option<&StoreBadge>,
    codebases: &[Codebase],
    initial: &Initial,
) -> String {
    let signals = serde_json::json!({
        "layers": initial.layers,
        "focus": initial.focus,
        "rules": true,
        "selected": initial.selected,
        "sidebarLimit": SIDEBAR_ROW_CAP,
        "_trail": initial.trail,
        "_sidebarLayer": "",
        "_sidebarCollapsed": false,
        "_sidebarTab": TAB_LAYERS,
        "_bannerHidden": false,
        "_legendOpen": false,
        "annotationFilter": "open",
        "impactCodebase": codebases.first().filter(|_| codebases.len() > 1).map_or("", |c| c.name.as_str()),
        "impactBase": "",
        "impactHead": "",
    });
    format!(
        r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>cel</title>
<script type="module" src="/datastar.js"></script>
<style>{STYLE}</style></head>
<body data-signals="{signals}" data-effect="{effect}">
<header data-class="{{'legend-open': $_legendOpen}}" data-effect="{url_sync}" data-on:popstate__window="{popstate}">
{panel}
{store}
{project}<a id="plans-link" href="{plans}">Plans</a> <a id="adrs-link" href="{adrs}">Decisions</a> <a id="rules-link" href="{rules_page}">Architecture rules</a>
<button id="rules-toggle" data-class="{{active: $rules}}" data-on:click="{rules_toggle}">Rules</button><span id="rule-problems"></span>
<button id="legend-toggle" type="button" aria-controls="legend" data-attr="{{'aria-expanded': $_legendOpen ? 'true' : 'false'}}" data-on:click="{legend_toggle}">Key</button>
<nav id="crumbs"><button data-attr="{{disabled: $focus === ''}}" data-on:click="{back}">Back</button>
<span data-text="'/ ' + [...$_trail, $focus].filter(x => x).join(' / ')"></span></nav>
<div class="legend" id="legend"><span><i class="swatch added"></i>added</span><span><i class="swatch modified"></i>modified</span><span><i class="swatch removed"></i>removed</span><span><i class="swatch conflict"></i>conflict</span><span data-show="$rules"><i class="swatch violation-must"></i>must</span><span data-show="$rules"><i class="swatch violation-should"></i>should</span><span data-show="$rules"><i class="swatch violation-glow"></i>glow: violation inside</span><span>glow: changes inside</span><span><i class="swatch impacted"></i>code change</span></div>
</header>
<div id="banner-slot" data-init="{banner_restore}"><button type="button" class="banner-toggle" aria-controls="{banner_body}" data-attr="{{'aria-expanded': $_bannerHidden ? 'false' : 'true'}}" data-on:click="{banner_toggle}" data-text="$_bannerHidden ? 'Show description' : 'Hide description'">Hide description</button><div id="narration-banner"></div></div>
<main id="workspace">
<svg id="{CANVAS_ID}" data-on:click="{drill}">
{defs}
<style id="{style_id}"></style>
{viewport}
</svg>
<div id="{ZOOM_CONTROLS_ID}"><button id="zoom-in" type="button" aria-label="Zoom in">+</button><button id="zoom-out" type="button" aria-label="Zoom out">&minus;</button><button id="zoom-fit" type="button" aria-label="Fit to screen">&#x2922;</button></div>
<aside id="sidebar" data-class="{{collapsed: $_sidebarCollapsed}}" data-init="{sidebar_restore}">
<button id="sidebar-toggle" type="button" aria-expanded="true" aria-controls="sidebar-scroll" data-attr="{{'aria-expanded': $_sidebarCollapsed ? 'false' : 'true'}}" data-on:click="{sidebar_toggle}"><span aria-hidden="true" data-text="$_sidebarCollapsed ? '\u25c0' : '\u25b6'">&#9654;</span>Changes</button>
{tabs}
</aside>
</main>
<script>{pan_zoom}</script>
</body></html>"##,
        signals = esc(&signals.to_string()),
        effect = esc(&stream_effect(base)),
        panel = layers_panel(layers, marks),
        store = store.map(|store| store.html(base)).unwrap_or_default(),
        back = esc(&back_handler()),
        url_sync = esc(&url_sync_effect(base)),
        popstate = esc(&popstate_handler(base)),
        rules_toggle = esc(RULES_HANDLER),
        drill = esc(&drill_handler(base)),
        legend_toggle = esc(LEGEND_HANDLER),
        banner_restore = esc(&banner_restore_handler()),
        banner_toggle = esc(&banner_toggle_handler()),
        banner_body = BANNER_BODY_ID,
        sidebar_restore = esc(&sidebar_restore_handler()),
        sidebar_toggle = esc(&sidebar_toggle_handler()),
        tabs = sidebar_tabs(base, codebases),
        plans = base.url(PLANS_ROUTE),
        adrs = base.url(ADRS_ROUTE),
        rules_page = base.url(RULES_ROUTE),
        project = project_crumb(base),
        style_id = AREA_STYLE_ID,
        defs = DEFS,
        pan_zoom = pan_zoom_script(CANVAS_ID, VIEWPORT_ID, EXTENT_ID, Some(ZOOM_CONTROLS_ID)),
        viewport = viewport(
            &format!(r#"<rect id="{EXTENT_ID}"/>"#),
            &format!(r#"<rect id="{SELECTION_ID}"/>"#),
            &Fragments::default().group_elements()
        ),
    )
}

#[cfg(test)]
mod tests {
    use cel_app::AppConfig;

    use super::*;

    fn layers(names: &[&str]) -> Vec<LayerInfo> {
        let app = crate::testing::app(AppConfig::default());
        for name in names {
            app.create_layer(name).expect("layer");
        }
        app.layers().expect("layers")
    }

    #[test]
    fn test_the_code_form_asks_for_a_codebase_only_when_there_are_several() {
        let codebase = |name: &str| Codebase {
            name: name.to_owned(),
            repo: format!("https://h/{name}"),
            default_branch: None,
            folder: None,
            description: String::new(),
        };
        let html =
            |codebases: &[Codebase]| page(&Base::root(), &[], &BTreeMap::new(), None, codebases, &Initial::default());
        let several = html(&[codebase("api"), codebase("web")]);
        assert!(several.contains(r#"data-bind="impactCodebase""#), "{several}");
        assert!(several.contains("<option>api</option><option>web</option>"), "{several}");
        assert!(several.contains("&quot;impactCodebase&quot;:&quot;api&quot;"), "{several}");
        assert!(!html(&[codebase("api")]).contains(r#"data-bind="impactCodebase""#));
    }

    #[test]
    fn test_page_lists_one_toggle_per_layer() {
        let html = page(&Base::root(), &layers(&["rel/1.0", "exp"]), &BTreeMap::new(), None, &[], &Initial::default());
        assert_eq!(html.matches(r#"class="layer""#).count(), 2);
        assert!(html.contains("$layers.includes(&quot;rel/1.0&quot;)"));
        assert!(html.contains("0 changes"));
        for group in [
            r#"id="viewport""#,
            r#"id="extent""#,
            r#"id="selection""#,
            r#"id="containers""#,
            r#"id="edges""#,
            r#"id="nodes""#,
        ] {
            assert!(html.contains(group), "{group}");
        }
    }

    #[test]
    fn test_page_never_subscripts_a_signal() {
        let html = page(&Base::root(), &layers(&["rel/1.0", "exp"]), &BTreeMap::new(), None, &[], &Initial::default());
        assert_eq!(crate::testing::signal_subscripts(&html), Vec::<String>::new());
    }

    #[test]
    fn test_page_header_shows_the_store_escaped_and_with_a_short_location() {
        use cel_app::StoreStanding;

        let hostile = r#"</header><script>alert(1)</script>"#;
        let home = std::path::Path::new("/home/wolfy");
        let badge = StoreBadge::new(hostile, "/home/wolfy/code/team/models", StoreStanding::default(), Some(home));
        let html = page(&Base::root(), &[], &BTreeMap::new(), Some(&badge), &[], &Initial::default());
        assert!(!html.contains("<script>alert(1)"), "{html}");
        assert!(html.contains("&lt;/header&gt;&lt;script&gt;"), "{html}");
        assert!(html.contains("team/models") && !html.contains("/home/wolfy"), "last two segments only: {html}");
        let header = &html[html.find("<header").expect("header")..html.find("</header>").expect("end")];
        assert!(header.contains(r#"id="store""#), "{header}");
        assert!(
            !page(&Base::root(), &[], &BTreeMap::new(), None, &[], &Initial::default()).contains(r#"id="store""#),
            "no store, no indicator"
        );
    }

    #[test]
    fn test_page_starts_at_the_top_with_no_layers_by_default() {
        let html = page(&Base::root(), &layers(&["b", "a"]), &BTreeMap::new(), None, &[], &Initial::default());
        for signal in ["&quot;layers&quot;:[]", "&quot;focus&quot;:&quot;&quot;", "&quot;_trail&quot;:[]"] {
            assert!(html.contains(signal), "{signal}: {html}");
        }
    }

    #[test]
    fn test_page_opens_on_the_view_its_url_names() {
        let initial = Initial {
            focus: "b".to_owned(),
            layers: vec!["b".to_owned(), "a".to_owned()],
            selected: String::new(),
            trail: vec![String::new()],
        };
        let html = page(&Base::root(), &layers(&["b", "a"]), &BTreeMap::new(), None, &[], &initial);
        for signal in [
            "&quot;layers&quot;:[&quot;b&quot;,&quot;a&quot;]",
            "&quot;focus&quot;:&quot;b&quot;",
            "&quot;_trail&quot;:[&quot;&quot;]",
        ] {
            assert!(html.contains(signal), "{signal}: {html}");
        }
    }

    #[test]
    fn test_page_keeps_the_url_naming_the_view_and_follows_the_browser_history() {
        let html = page(&Base::root(), &layers(&["a"]), &BTreeMap::new(), None, &[], &Initial::default());
        let header = &html[html.find("<header").expect("header")..html.find("</header>").expect("end")];
        assert!(header.contains(&format!(r#"data-effect="{}""#, esc(&url_sync_effect(&Base::root())))), "{header}");
        assert!(
            header.contains(&format!(r#"data-on:popstate__window="{}""#, esc(&popstate_handler(&Base::root())))),
            "{header}"
        );
        let sync = url_sync_effect(&Base::root());
        assert!(sync.contains("history.replaceState({trail: [...$_trail]}") && sync.contains("'/node/'"), "{sync}");
        assert!(sync.contains("q.append('layer', l)") && popstate_handler(&Base::root()).contains(".getAll('layer')"));
        let pushes = html.matches("history.pushState(history.state").count();
        assert_eq!(pushes, 3, "the drill, Back and each layer toggle open a history entry: {html}");
    }

    #[test]
    fn test_layers_panel_escapes_hostile_names_into_the_literal() {
        let literal = js_literal(r#"a"</script>'\"#);
        assert!(!literal.contains('"') && !literal.contains('<') && !literal.contains('\''));
        assert!(literal.starts_with("&quot;a\\&quot;"), "{literal}");
    }

    #[test]
    fn test_page_has_a_rules_toggle_on_by_default_that_reopens_the_stream() {
        let html = page(&Base::root(), &[], &BTreeMap::new(), None, &[], &Initial::default());
        assert!(html.contains(r#"id="rules-toggle""#) && html.contains("$rules = !$rules"));
        assert!(html.contains("&quot;rules&quot;:true"), "{html}");
        assert!(html.contains("$layers; $focus; $rules; $selected; $sidebarLimit; @get"), "{html}");
        assert!(html.contains(r#"id="rule-problems""#));
        for swatch in ["swatch violation-must", "swatch violation-should", "swatch violation-glow"] {
            assert!(html.contains(swatch), "{swatch}");
        }
        assert!(html.contains(r#"data-show="$rules""#));
    }

    #[test]
    fn test_page_starts_with_no_selection_and_the_first_page_of_sidebar_rows() {
        let html = page(&Base::root(), &[], &BTreeMap::new(), None, &[], &Initial::default());
        for signal in [
            "&quot;selected&quot;:&quot;&quot;",
            "&quot;sidebarLimit&quot;:400",
            "&quot;_sidebarLayer&quot;:&quot;&quot;",
            "&quot;_sidebarCollapsed&quot;:false",
        ] {
            assert!(html.contains(signal), "{signal}: {html}");
        }
    }

    #[test]
    fn test_page_has_a_code_change_form_bound_to_two_signals() {
        let html = page(&Base::root(), &[], &BTreeMap::new(), None, &[], &Initial::default());
        for needle in [
            r#"data-on:submit__prevent="@post('/impact')""#,
            r#"data-bind="impactBase""#,
            r#"data-bind="impactHead""#,
            r#"data-on:click="@delete('/impact')""#,
            r#"<div id="impact-results"></div>"#,
            "&quot;impactBase&quot;:&quot;&quot;",
            "&quot;impactHead&quot;:&quot;&quot;",
            "swatch impacted",
        ] {
            assert!(html.contains(needle), "{needle}: {html}");
        }
        // Neither revision signal re-opens the stream: typing must not reload the diagram.
        assert!(!stream_effect(&Base::root()).contains("impact"), "{}", stream_effect(&Base::root()));
    }

    #[test]
    fn test_page_sidebar_has_a_layers_tab_and_a_code_tab() {
        let html = page(&Base::root(), &[], &BTreeMap::new(), None, &[], &Initial::default());
        for needle in [
            "&quot;_sidebarTab&quot;:&quot;layers&quot;",
            r#"data-on:click="$_sidebarTab = &quot;layers&quot;">Layers</button>"#,
            r#"data-on:click="$_sidebarTab = &quot;code&quot;">Code</button>"#,
            r#"data-show="$_sidebarTab === &quot;layers&quot;"><div id="sidebar-body"></div></div>"#,
        ] {
            assert!(html.contains(needle), "{needle}: {html}");
        }
        let code = html.split(r#"<div id="panel-code""#).nth(1).expect("code panel");
        assert!(code.contains(r#"id="impact-form""#) && code.contains(r#"<div id="impact-results"></div>"#), "{code}");
        assert!(!code.contains("sidebar-body"), "the layer changes stay in their own tab: {code}");
        // The tab is the viewer's own and never reaches the server.
        assert!(!stream_effect(&Base::root()).contains("_sidebarTab"), "{}", stream_effect(&Base::root()));
    }

    #[test]
    fn test_page_has_a_collapsible_sidebar_with_one_scroller() {
        let html = page(&Base::root(), &[], &BTreeMap::new(), None, &[], &Initial::default());
        let toggle =
            html.split(r#"<button id="sidebar-toggle""#).nth(1).expect("toggle").split("</button>").next().unwrap();
        assert!(toggle.contains(r#"aria-controls="sidebar-scroll""#) && toggle.contains("aria-expanded"), "{toggle}");
        assert!(toggle.contains("$_sidebarCollapsed = !$_sidebarCollapsed"), "{toggle}");
        assert!(html.contains(&sidebar_tabs(&Base::root(), &[])), "{html}");
        let scroll = format!(
            r#"<div id="sidebar-scroll" data-on:click="{}"><div id="panel-layers""#,
            esc(&sidebar_nav_handler())
        );
        assert!(html.contains(&scroll), "{html}");
        assert!(html.contains(r#"data-class="{collapsed: $_sidebarCollapsed}""#), "{html}");
        assert!(html.contains("overflow-y: auto") && html.contains("body { margin: 0; overflow: hidden;"));
        assert!(html.contains("prefers-reduced-motion: reduce"));
    }

    #[test]
    fn test_page_guards_every_local_storage_access_with_try() {
        let html = page(&Base::root(), &[], &BTreeMap::new(), None, &[], &Initial::default());
        assert_eq!(html.matches("localStorage").count(), 4, "{html}");
        let handlers =
            [sidebar_restore_handler(), sidebar_toggle_handler(), banner_restore_handler(), banner_toggle_handler()];
        for handler in handlers {
            assert!(
                handler.starts_with("$_") || handler.starts_with("try {") || handler.starts_with("if ("),
                "{handler}"
            );
            let at = handler.find("localStorage").expect("storage use");
            assert!(handler[..at].contains("try {") && handler[at..].contains("catch"), "{handler}");
        }
        assert!(html.contains(SIDEBAR_STORAGE_KEY) && html.contains(BANNER_STORAGE_KEY));
        assert_ne!(SIDEBAR_STORAGE_KEY, BANNER_STORAGE_KEY);
    }

    #[test]
    fn test_page_banner_toggle_is_static_and_hides_with_an_empty_banner() {
        let html = page(&Base::root(), &[], &BTreeMap::new(), None, &[], &Initial::default());
        let slot = html.split(r#"<div id="banner-slot""#).nth(1).expect("slot").split("</div>").next().unwrap();
        assert!(
            slot.contains(r#"class="banner-toggle""#) && slot.contains("$_bannerHidden = !$_bannerHidden"),
            "{slot}"
        );
        assert!(slot.contains(r#"aria-controls="banner-body""#), "{slot}");
        assert!(html.contains("#banner-slot:has(#narration-banner:empty) .banner-toggle { display: none; }"), "{html}");
    }

    #[test]
    fn test_page_clears_the_selection_on_clicks_outside_boxes_and_lines() {
        let drill = drill_handler(&Base::root());
        assert!(drill.contains("closest('.node, .edge')") && drill.contains("$selected = ''"));
    }

    #[test]
    fn test_page_swallows_the_click_that_ends_a_pan_and_listens_for_reveal_requests() {
        let html = page(&Base::root(), &[], &BTreeMap::new(), None, &[], &Initial::default());
        assert!(html.contains("const PAN_CLICK_SLOP"), "{html}");
        assert!(
            html.contains(r#"svg.addEventListener("click""#)
                && html.contains("e.stopPropagation(); e.preventDefault();")
        );
        assert!(html.contains(&format!(r#"document.addEventListener("{}""#, crate::sidebar::REVEAL_EVENT)), "{html}");
        assert!(!drill_handler(&Base::root()).contains("Known limit"));
    }

    #[test]
    fn test_page_has_a_mobile_layout_that_keeps_the_canvas_first() {
        let html = page(&Base::root(), &layers(&["feat/x"]), &BTreeMap::new(), None, &[], &Initial::default());
        assert!(html.contains(r#"<meta name="viewport" content="width=device-width, initial-scale=1">"#), "{html}");
        assert!(
            STYLE.contains(&format!("@media {MOBILE_QUERY} {{")),
            "the CSS and the scripts agree on the breakpoint"
        );
        for needle in [
            r#"id="zoom-in""#,
            r#"id="zoom-out""#,
            r#"id="zoom-fit""#,
            r#"id="legend-toggle""#,
            r#"class="legend" id="legend""#,
            "&quot;_legendOpen&quot;:false",
            r#"<header data-class="{'legend-open': $_legendOpen}" "#,
        ] {
            assert!(html.contains(needle), "{needle}: {html}");
        }
        // Every script that branches on the layout tests the same query, and each folds the sidebar.
        for handler in [drill_handler(&Base::root()), sidebar_nav_handler(), sidebar_restore_handler()] {
            assert!(handler.contains(&mobile_test()) && handler.contains("$_sidebarCollapsed = true"), "{handler}");
        }
        // The fold on a phone is not saved over the desktop preference.
        let toggle = sidebar_toggle_handler();
        let guard = toggle.find(&format!("if (!{})", mobile_test())).expect("guard");
        assert!(guard < toggle.find("localStorage").expect("storage"), "{toggle}");
        // Only entries that navigate fold the sidebar, never ones that cannot.
        assert!(sidebar_nav_handler().contains("button.row:not([aria-disabled])"));
    }

    #[test]
    fn test_page_pans_from_anywhere_and_pinches_with_two_fingers() {
        assert!(!PAN_ZOOM.contains(r#"closest(".drill")"#), "a drag that starts on a box pans");
        for needle in ["pointercancel", "startPinch", "setPointerCapture", "ZOOM_MIN", "ZOOM_MAX"] {
            assert!(PAN_ZOOM.contains(needle), "{needle}");
        }
    }

    #[test]
    fn test_pan_zoom_script_fills_in_the_ids_and_the_optional_controls() {
        let with = pan_zoom_script("c", "v", "e", Some("z"));
        for needle in [r#"getElementById("c")"#, r#"getElementById("v")"#, r#"EXTENT_ID = "e""#, r#"CONTROLS_ID = "z""#]
        {
            assert!(with.contains(needle), "{needle}");
        }
        let without = pan_zoom_script("c", "v", "e", None);
        assert!(without.contains("CONTROLS_ID = null") && !without.contains("__"), "{without}");
    }

    #[test]
    fn test_page_emits_the_shared_pan_zoom_script_for_its_own_ids() {
        let html = page(&Base::root(), &[], &BTreeMap::new(), None, &[], &Initial::default());
        assert!(html.contains(&pan_zoom_script("canvas", "viewport", "extent", Some("zoom-controls"))));
    }

    #[test]
    fn test_page_stream_effect_raises_the_retry_limit() {
        assert!(
            page(&Base::root(), &[], &BTreeMap::new(), None, &[], &Initial::default()).contains("retryMaxCount: 1000")
        );
    }

    fn mark(active: bool, uncommitted: bool, invalid: Option<&str>) -> WorktreeMark {
        WorktreeMark {
            place: "wt/<b>\"x&'".to_owned(),
            uncommitted,
            modified_ms: Some(0),
            active,
            invalid: invalid.map(str::to_owned),
        }
    }

    #[test]
    fn test_layers_panel_shows_worktree_badges_and_activity_escaped() {
        let infos = layers(&["feat/x", "plain"]);
        let hostile = r#"<script>alert("x")</script>"#;
        let marks = BTreeMap::from([("feat/x".to_owned(), mark(true, true, Some(hostile)))]);
        let html = layers_panel(&infos, &marks);
        assert_eq!(html.matches(r#"<button class="layer activity""#).count(), 1, "{html}");
        assert_eq!(html.matches(r#"<button class="layer""#).count(), 1, "the git layer is plain: {html}");
        assert!(html.contains(r#"<small class="worktree-mark">uncommitted</small>"#), "{html}");
        assert!(html.contains("model invalid: &lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;"), "{html}");
        assert!(!html.contains("<script>"), "{html}");

        let calm = BTreeMap::from([("feat/x".to_owned(), mark(false, false, None))]);
        let html = layers_panel(&infos, &calm);
        assert!(!html.contains("activity") && !html.contains("uncommitted") && !html.contains("invalid"), "{html}");
    }

    #[test]
    fn test_utc_time_of_day_cases() {
        for (ms, text) in [(0, "00:00:00 UTC"), (86_399_999, "23:59:59 UTC"), (1_764_252_202_000, "14:03:22 UTC")] {
            assert_eq!(utc_time_of_day(ms), text, "{ms}");
        }
    }

    #[test]
    fn test_page_activity_pulse_respects_reduced_motion() {
        let html = page(&Base::root(), &[], &BTreeMap::new(), None, &[], &Initial::default());
        assert!(html.contains(".layer.activity { animation: activity"), "{html}");
        assert!(html.contains("@media (prefers-reduced-motion: reduce) { .layer.activity { animation: none;"));
    }

    #[test]
    fn test_layers_panel_without_layers_says_so() {
        assert!(layers_panel(&[], &BTreeMap::new()).contains("none loaded"));
    }
}
