//! The plan pages: a list of plans and the canvas of one, as server-rendered HTML and SVG.
//!
//! Plan text is written by agents and so is untrusted: every piece of it goes through `esc`
//! before it reaches markup, and ids only ever appear inside escaped attributes.
//!
//! The picked node is the page-local signal `_sel`; every node's inspector panel is in the page and
//! shown by that signal, so picking needs no round trip. `#plan-root` is the one element a live
//! update morphs. The graph pans and zooms with the diagram page's script; a morph keeps the view
//! because that script puts its transform back.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use cel_app::{PlanParent, PlanSummary};
use cel_core::{DecisionOption, Id, Plan, PlanEdge, PlanNode, PlanNodeKind, PlanRef, PlanStatus};
use serde::Deserialize;

use crate::adr_page::{ADRS_ROUTE, adr_href};
use crate::base::Base;
use crate::chat_panel::{self, ChatView, STYLE as CHAT_STYLE, open_href, plain, write_about_button};
use crate::page::pan_zoom_script;
use crate::plan_layout::{PlacedEdge, PlacedNode, PlanLayout, layout};
use crate::render::esc;
use crate::rules_page::RULES_ROUTE;
use crate::ssh_keys_page::SSH_KEYS_ROUTE;

pub(crate) const PLANS_ROUTE: &str = "/plans";
/// The page of every project; global, so it carries no project base.
pub(crate) const PROJECTS_ROUTE: &str = "/projects";
pub(crate) const RELEASES_ROUTE: &str = "/releases";
pub(crate) const PLAN_ROOT_ID: &str = "plan-root";
pub(crate) const PLANS_ROOT_ID: &str = "plans-root";
/// The picked node's id, or empty for none. Underscore-prefixed signals stay in the browser.
pub(crate) const SELECTED_SIGNAL: &str = "_sel";
pub(crate) const SVG_ID: &str = "plan-svg";
pub(crate) const VIEWPORT_ID: &str = "plan-viewport";
pub(crate) const EXTENT_ID: &str = "plan-extent";
pub(crate) const ZOOM_CONTROLS_ID: &str = "zoom-controls";
/// Reconnects Datastar makes to a plan's stream before it gives up; see `page::STREAM_RETRY_MAX_COUNT`.
pub(crate) const STREAM_RETRY_MAX_COUNT: u32 = 1000;
const TITLE_CLIP_CHARS: usize = 26;
const CHIP_CLIP_CHARS: usize = 30;
/// What fits across the middle of a diamond.
const DECISION_CLIP_CHARS: usize = 20;
const OPTION_LABEL_CLIP_CHARS: usize = 18;
/// Matches `cel_app::MAX_PLAN_TREE_DEPTH`, so the list shows as many levels as the tree command.
const INDEX_MAX_DEPTH: usize = 8;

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
  .plan-cards ul { list-style: none; margin: 8px 0 0 16px; padding: 0 0 0 12px; border-left: 2px solid var(--line); display: grid; gap: 8px; }
  .plan-cards .nested-in { display: block; }
  .crumb { margin: 0 0 8px; }
  .project-name { margin: 0 4px; }
  .project-cards { list-style: none; margin: 0; padding: 0; display: grid; gap: 12px; grid-template-columns: repeat(auto-fill, minmax(min(20rem, 100%), 1fr)); }
  .project-cards > li { padding: 12px; border: 1px solid var(--line); border-radius: 8px; background: var(--panel); }
  .project-cards strong, .project-cards .muted { display: block; overflow-wrap: anywhere; }
  .project-releases, .project-codebases { list-style: none; margin: 8px 0; padding: 0; display: grid; gap: 6px; }
  .project-releases .bar { margin: 4px 0; }
  .project-links { display: flex; gap: 8px; margin: 8px 0 0; }
  .project-links a { color: inherit; text-decoration: none; border: 1px solid var(--line); border-radius: 6px; padding: 2px 10px; }
  .filters { display: flex; gap: 8px; margin: 0 0 12px; }
  .filters a { color: inherit; text-decoration: none; border: 1px solid var(--line); background: var(--panel); border-radius: 6px; padding: 4px 10px; }
  .filters a[aria-current="true"] { border-color: var(--accent); }
  #blockers { margin: 0 0 16px; padding: 12px; border: 2px solid var(--bad); border-radius: 8px; background: color-mix(in srgb, var(--bad) 8%, var(--bg)); }
  #blockers h2 { margin: 0 0 8px; font-size: 15px; color: var(--bad); }
  #blockers ul { list-style: none; margin: 0; padding: 0; display: grid; gap: 8px; }
  #blockers a { color: inherit; }
  #notify-enable { font: inherit; color: inherit; background: var(--bg); border: 1px solid var(--line); border-radius: 6px; padding: 4px 10px; cursor: pointer; }
  #zoom-controls { display: none; }
  #plan-body { display: flex; gap: 16px; align-items: flex-start; }
  #plan-canvas { position: relative; flex: 1 1 auto; min-width: 0; border: 1px solid var(--line); border-radius: 8px; background: var(--panel); }
  #plan-svg { display: block; width: 100%; height: 70vh; touch-action: none; }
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
  .badge.ready { border-color: var(--ok); color: var(--ok); font-weight: 600; }
  .release-cards { list-style: none; margin: 0 0 16px; padding: 0; display: grid; gap: 12px; }
  .release-card { padding: 12px; border: 1px solid var(--line); border-radius: 8px; background: var(--panel); }
  .sides { display: grid; gap: 12px; grid-template-columns: repeat(auto-fit, minmax(min(20rem, 100%), 1fr)); }
  .sides h3 { margin: 8px 0 4px; }
  .sides pre { white-space: pre-wrap; overflow-wrap: anywhere; margin: 0; padding: 8px; max-height: 24rem; overflow: auto; border: 1px solid var(--line); border-radius: 6px; background: var(--bg); }
  .adr-search { display: flex; flex-wrap: wrap; gap: 8px; margin: 12px 0; }
  .adr-search input { flex: 0 1 28rem; min-width: 0; font: inherit; color: inherit; background: var(--bg); border: 1px solid var(--line); border-radius: 6px; padding: 6px 10px; }
  .adr-search button { font: inherit; color: inherit; background: var(--panel); border: 1px solid var(--line); border-radius: 6px; padding: 6px 12px; cursor: pointer; }
  .adr-table { width: 100%; border-collapse: collapse; }
  .adr-table th { text-align: left; font-size: 11px; text-transform: uppercase; color: var(--muted); }
  .adr-table th, .adr-table td { padding: 8px 16px 8px 0; border-bottom: 1px solid var(--line); vertical-align: top; }
  .adr-table td { overflow-wrap: anywhere; }
  .adr-table .fixed { white-space: nowrap; overflow-wrap: normal; }
  .adr-table a { font-weight: 600; }
  .adr-table .retired a { font-weight: 400; color: var(--muted); }
  .adr-record { max-width: 56rem; }
  .bad { color: var(--bad); }
  .rule-form label { display: block; margin: 10px 0; }
  .rule-form input:not([type="hidden"]), .rule-form select, .rule-form textarea { display: block; box-sizing: border-box; width: 100%; margin-top: 4px; font: inherit; color: inherit; background: var(--bg); border: 1px solid var(--line); border-radius: 6px; padding: 6px 10px; }
  .rule-form fieldset { border: 1px solid var(--line); border-radius: 6px; margin: 12px 0; min-width: 0; }
  .rule-form .clause { display: grid; grid-template-columns: repeat(auto-fill, minmax(11rem, 1fr)); gap: 0 12px; }
  .rule-form button { font: inherit; color: inherit; background: var(--panel); border: 1px solid var(--line); border-radius: 6px; padding: 6px 12px; cursor: pointer; }
  .ssh-key-form { max-width: 40rem; margin-top: 20px; }
  .adr-record h2 { margin: 20px 0 4px; font-size: 15px; }
  .release-head { display: grid; gap: 4px; color: inherit; text-decoration: none; margin-bottom: 8px; }
  .release-head:hover strong, .release-head:focus-visible strong { text-decoration: underline; }
  .strip { list-style: none; margin: 0; padding: 0; display: flex; flex-wrap: wrap; gap: 8px; align-items: stretch; }
  .strip .seg { flex: 1 1 9rem; max-width: 16rem; position: relative; }
  .strip .seg + .seg::before { content: "\203A"; position: absolute; left: -7px; top: 8px; color: var(--muted); }
  .strip .seg a { display: grid; gap: 4px; height: 100%; box-sizing: border-box; padding: 8px; border: 1px solid var(--line); border-radius: 6px; background: var(--bg); color: inherit; text-decoration: none; }
  .strip .seg.done a { border-color: var(--ok); }
  .strip .seg.blocked a { border-color: var(--bad); }
  .seg-title { overflow-wrap: anywhere; font-weight: 600; }
  #unassigned { margin-top: 20px; }
  #unassigned h2, #release-root h2 { font-size: 15px; margin: 16px 0 8px; }
  .edge { fill: none; stroke: var(--muted); stroke-width: 1.5; }
  .pn { cursor: pointer; }
  .pn rect, .pn polygon { fill: var(--bg); stroke: var(--line); stroke-width: 1.5; }
  .pn text { fill: var(--fg); font: 13px system-ui, sans-serif; }
  .pn .s, .pn .c { fill: var(--muted); font-size: 11px; }
  .pn.in-progress rect, .pn.in-progress polygon { stroke: var(--accent); stroke-width: 2.5; }
  .pn.done rect, .pn.done polygon { stroke: var(--ok); fill: color-mix(in srgb, var(--ok) 14%, var(--bg)); }
  .pn.done .s { fill: var(--ok); }
  .pn.blocked rect, .pn.blocked polygon { stroke: var(--bad); fill: color-mix(in srgb, var(--bad) 12%, var(--bg)); }
  .pn.blocked .s { fill: var(--bad); }
  .pn.in-progress .s { fill: var(--accent); }
  .pn.ready rect, .pn.ready polygon { stroke-dasharray: 5 3; stroke: var(--accent); }
  .pn.sel rect, .pn.sel polygon { stroke: var(--accent); stroke-width: 3; }
  .pn:focus-visible rect, .pn:focus-visible polygon { stroke: var(--accent); stroke-width: 3; }
  .pn.decision.open rect, .pn.decision.open polygon { stroke: var(--accent); stroke-width: 2.5; }
  .pn .dt { text-anchor: middle; font-weight: 600; }
  .pn .ds { text-anchor: middle; }
  .pn.skipped { opacity: .45; }
  .pn.skipped rect, .pn.skipped polygon { stroke-dasharray: 4 4; fill: none; }
  .edge.chosen { stroke: var(--accent); stroke-width: 2.5; }
  .edge.dim { stroke-dasharray: 4 4; opacity: .35; }
  .edge-label { fill: var(--muted); font: 11px system-ui, sans-serif; }
  .edge-label.chosen { fill: var(--accent); font-weight: 600; }
  .edge-label.dim { opacity: .5; }
  .badge.skipped { border-style: dashed; color: var(--muted); }
  .options { list-style: none; margin: 0; padding: 0; display: grid; gap: 8px; }
  .options li { overflow-wrap: anywhere; }
  .options .opt { font: inherit; color: inherit; background: var(--bg); border: 1px solid var(--accent); border-radius: 6px; padding: 4px 10px; cursor: pointer; }
  .options .picked { font-weight: 600; color: var(--accent); }
  .pn .pill-title { text-anchor: middle; font-weight: 600; }
  @media (prefers-reduced-motion: no-preference) {
    .pn.in-progress rect, .pn.in-progress polygon { animation: plan-pulse 2.2s ease-in-out infinite; }
    @keyframes plan-pulse { 0%, 100% { stroke-opacity: 1; } 50% { stroke-opacity: .4; } }
  }
  @media (max-width: 720px) {
    header { gap: 6px 8px; padding: 6px 8px; }
    header a { display: inline-flex; align-items: center; min-height: 36px; box-sizing: border-box; }
    main { padding: 12px; }
    .adr-table .governs { display: none; }
    #plan-body { flex-direction: column; align-items: stretch; }
    #plan-canvas { width: 100%; box-sizing: border-box; }
    #plan-svg { height: 55vh; }
    #zoom-controls { display: flex; flex-direction: column; gap: 6px; position: absolute; z-index: 1; left: 8px; bottom: 8px; }
    #zoom-controls button { min-width: 44px; min-height: 36px; font: 700 16px system-ui, sans-serif; color: inherit; background: var(--panel); border: 1px solid var(--line); border-radius: 8px; cursor: pointer; touch-action: manipulation; }
    #plan-inspector { display: none; position: fixed; z-index: 2; left: 8px; right: 8px; bottom: 8px; width: auto; max-height: 55vh; overflow: auto; box-sizing: border-box; box-shadow: 0 6px 24px #0008; }
    #plan-inspector.open { display: block; }
    #plan-inspector > .empty { display: none; }
    #plan-body:has(#plan-inspector.open) { padding-bottom: 55vh; }
  }
"#;

/// Tells the person, in the tab title and (where the browser allows it) a desktop notification,
/// when a blocker they have not seen appears. The blockers present on load are not new. Desktop
/// notifications need a secure context (https or localhost); the tab title works anywhere.
pub(crate) const NOTIFY_SCRIPT: &str = r#"(function () {
  var seen = null;
  var base = document.title;
  function blockers() {
    return Array.prototype.map.call(document.querySelectorAll('[data-blocker]'), function (el) {
      return { key: el.getAttribute('data-blocker') + '|' + el.getAttribute('data-question'), text: el.getAttribute('data-question') };
    });
  }
  function canNotify() { return 'Notification' in window && window.isSecureContext; }
  function scan() {
    var now = blockers();
    document.title = now.length ? '(' + now.length + ' waiting) ' + base : base;
    if (seen !== null && canNotify() && Notification.permission === 'granted') {
      now.filter(function (b) { return seen.indexOf(b.key) < 0; }).forEach(function (b) {
        new Notification('cel is waiting on you', { body: b.text, tag: b.key });
      });
    }
    seen = now.map(function (b) { return b.key; });
    var button = document.getElementById('notify-enable');
    if (button && canNotify() && Notification.permission === 'default') {
      button.style.display = '';
      button.onclick = function () { Notification.requestPermission().then(scan); };
    } else if (button) {
      button.style.display = 'none';
    }
  }
  new MutationObserver(scan).observe(document.body, { childList: true, subtree: true });
  scan();
})();"#;

const ARROW_DEFS: &str = r#"<defs><marker id="plan-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="8" markerHeight="8" orient="auto"><path d="M0 0 L10 5 L0 10 z" fill="context-stroke"/></marker></defs>"#;

pub(crate) fn status_class(status: PlanStatus) -> &'static str {
    match status {
        PlanStatus::Proposed => "proposed",
        PlanStatus::InProgress => "in-progress",
        PlanStatus::Done => "done",
        PlanStatus::Blocked => "blocked",
        PlanStatus::Skipped => "skipped",
    }
}

pub(crate) fn status_label(status: PlanStatus) -> &'static str {
    match status {
        PlanStatus::Proposed => "proposed",
        PlanStatus::InProgress => "in progress",
        PlanStatus::Done => "done \u{2713}",
        PlanStatus::Blocked => "blocked",
        PlanStatus::Skipped => "skipped",
    }
}

fn kind_class(kind: PlanNodeKind) -> &'static str {
    match kind {
        PlanNodeKind::Start => "start",
        PlanNodeKind::Task => "task",
        PlanNodeKind::Decision => "decision",
        PlanNodeKind::Complete => "complete",
    }
}

pub(crate) fn clip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{kept}\u{2026}")
}

pub(crate) fn percent_encode(text: &str) -> String {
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

/// How far a plan is, in words: "3 of 5 done", with a badge once it is complete.
fn progress_text(done: usize, total: usize, complete: bool) -> String {
    let badge = if complete { r#" <span class="badge done">complete</span>"# } else { "" };
    format!("{done} of {total} done{badge}")
}

pub(crate) fn progress_bar(done: usize, total: usize) -> String {
    let percent = (done * 100).checked_div(total).unwrap_or(0);
    format!(
        r#"<div class="bar" role="progressbar" aria-valuemin="0" aria-valuemax="{total}" aria-valuenow="{done}"><span style="width:{percent}%"></span></div>"#
    )
}

/// Which header link a page lights up.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Section {
    /// The page of every project, which has no project to link into.
    Projects,
    /// The keys the server pulls with, which belong to no project either.
    SshKeys,
    Releases,
    Plans,
    Adrs,
    Rules,
    /// A single plan or release: the header lights nothing.
    Other,
}

fn nav(base: &Base, current: Section) -> String {
    let here = |section: Section| if current == section { r#" aria-current="page""# } else { "" };
    if matches!(current, Section::Projects | Section::SshKeys) {
        return format!(
            r#"<header><a href="{PROJECTS_ROUTE}"{}>Projects</a><a href="{SSH_KEYS_ROUTE}"{}>SSH keys</a></header>"#,
            here(Section::Projects),
            here(Section::SshKeys),
        );
    }
    let project = base.name().map_or_else(String::new, |name| {
        format!(r#"<a href="{PROJECTS_ROUTE}">Projects</a><strong class="project-name">{}</strong>"#, esc(name))
    });
    format!(
        r#"<header>{project}<a href="{diagram}">Diagram</a><a href="{releases}"{}>Releases</a><a href="{plans}"{}>Plans</a><a href="{adrs}"{}>Decisions</a><a href="{rules}"{}>Rules</a></header>"#,
        here(Section::Releases),
        here(Section::Plans),
        here(Section::Adrs),
        here(Section::Rules),
        diagram = base.url("/"),
        releases = base.url(RELEASES_ROUTE),
        plans = base.url(PLANS_ROUTE),
        adrs = base.url(ADRS_ROUTE),
        rules = base.url(RULES_ROUTE),
    )
}

pub(crate) fn shell(
    base: &Base,
    title: &str,
    body_attrs: &str,
    content: &str,
    script: &str,
    current: Section,
) -> String {
    format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>{title}</title>
<script type="module" src="/datastar.js"></script>
<style>{STYLE}{CHAT_STYLE}</style></head>
<body{body_attrs}>
{nav}
<main>{content}</main>{script_tag}
</body></html>"#,
        title = esc(title),
        nav = nav(base, current),
        script_tag = if script.is_empty() { String::new() } else { format!("<script>{script}</script>") },
    )
}

/// Which plans the index lists. A plan is finished once its `complete` node is done.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PlanFilter {
    /// Plans still running or not started.
    #[default]
    Active,
    All,
}

impl PlanFilter {
    pub(crate) fn param(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::All => "all",
        }
    }

    fn keeps(self, plan: &PlanSummary) -> bool {
        self == Self::All || !plan.complete
    }
}

pub(crate) fn plans_index_page(base: &Base, plans: &[PlanSummary], filter: PlanFilter) -> String {
    let attrs = format!(
        r#" data-init="{}""#,
        esc(&format!(
            "@get('{}/stream?show={}', {{retry: 'always', retryMaxCount: {STREAM_RETRY_MAX_COUNT}}})",
            base.url(PLANS_ROUTE),
            filter.param()
        ))
    );
    shell(base, "cel plans", &attrs, &plans_index_fragment(base, plans, filter), NOTIFY_SCRIPT, Section::Plans)
}

/// The part of the index a live update morphs.
pub(crate) fn plans_index_fragment(base: &Base, plans: &[PlanSummary], filter: PlanFilter) -> String {
    let roots: Vec<&PlanSummary> = plans.iter().filter(|p| p.parent.is_none()).collect();
    let listed = cards(base, &roots, plans, filter, 0);
    let body = if plans.is_empty() {
        r#"<p class="empty">No plans yet. An agent creates one to lay out the steps of an effort.</p>"#.to_owned()
    } else if listed.is_empty() {
        r#"<p class="empty">No running or unstarted plans. Show all plans to see the finished ones.</p>"#.to_owned()
    } else {
        format!(r#"<ul class="plan-cards">{listed}</ul>"#)
    };
    format!(
        r#"<div id="{PLANS_ROOT_ID}"><h1>Plans</h1>{blockers}{filters}{body}</div>"#,
        blockers = blockers_section(base, plans),
        filters = filter_links(base, filter),
    )
}

fn filter_links(base: &Base, current: PlanFilter) -> String {
    let link = |filter: PlanFilter, label: &str| {
        format!(
            r#"<a href="{}?show={}" aria-current="{}">{label}</a>"#,
            base.url(PLANS_ROUTE),
            filter.param(),
            current == filter
        )
    };
    format!(
        r#"<nav class="filters" aria-label="Which plans to show">{}{}</nav>"#,
        link(PlanFilter::Active, "Running and not started"),
        link(PlanFilter::All, "All plans")
    )
}

/// Everything waiting on the person, across all plans, above the list; empty when nothing is.
pub(crate) fn blockers_section(base: &Base, plans: &[PlanSummary]) -> String {
    let items: String = plans
        .iter()
        .flat_map(|plan| plan.blocked.iter().map(move |blocked| (plan, blocked)))
        .map(|(plan, blocked)| {
            format!(
                r#"<li data-blocker="{key}" data-question="{question}"><a href="{href}#plan-chat"><strong>{plan_title}</strong> &rsaquo; {node}</a><br>{question_text}</li>"#,
                key = esc(&format!("{}/{}", plan.name, blocked.node)),
                question = esc(&plain(&blocked.question)),
                href = esc(&plan_href(base, &plan.name)),
                plan_title = esc(&plan.title),
                node = esc(&blocked.title),
                question_text = esc(&plain(&blocked.question)),
            )
        })
        .collect();
    if items.is_empty() {
        return String::new();
    }
    format!(
        r#"<section id="blockers" aria-live="polite"><h2>Waiting on you</h2><ul>{items}</ul><button id="notify-enable" type="button" style="display:none">Notify me in the browser</button></section>"#
    )
}

/// One card per plan, each followed by the plans nested under its nodes.
pub(crate) fn cards(
    base: &Base,
    level: &[&PlanSummary],
    all: &[PlanSummary],
    filter: PlanFilter,
    depth: usize,
) -> String {
    level
        .iter()
        .filter(|p| shows(p, all, filter, depth))
        .map(|p| {
            let nested_in = p.parent.as_ref().map_or_else(String::new, |parent| {
                format!(
                    r#"<span class="muted nested-in">inside {} &rsaquo; {}</span>"#,
                    esc(&parent.plan),
                    esc(parent.node.as_str())
                )
            });
            let children: Vec<&PlanSummary> =
                all.iter().filter(|c| c.parent.as_ref().is_some_and(|parent| parent.plan == p.name)).collect();
            let nested = if children.is_empty() || depth >= INDEX_MAX_DEPTH {
                String::new()
            } else {
                format!("<ul>{}</ul>", cards(base, &children, all, filter, depth + 1))
            };
            format!(
                r#"<li><a href="{href}"><strong>{title}</strong><span class="muted">{name_text}</span>{nested_in}{release}{waiting}{bar}<span class="muted">{progress}</span></a>{nested}</li>"#,
                href = esc(&plan_href(base, &p.name)),
                name_text = esc(&p.name),
                release = match (&p.release, &p.parent) {
                    (Some(release), None) => format!(r#"<span class="muted">release {}</span>"#, esc(release)),
                    _ => String::new(),
                },
                title = esc(&p.title),
                waiting = if p.blocked.is_empty() { String::new() } else { format!(r#"<span class="badge blocked">{} waiting on you</span>"#, p.blocked.len()) },
                bar = progress_bar(p.done, p.total),
                progress = progress_text(p.done, p.total, p.complete),
            )
        })
        .collect()
}

/// Whether the card of `plan` is listed: it passes the filter, or a plan nested under it does.
fn shows(plan: &PlanSummary, all: &[PlanSummary], filter: PlanFilter, depth: usize) -> bool {
    filter.keeps(plan)
        || (depth < INDEX_MAX_DEPTH
            && all
                .iter()
                .filter(|c| c.parent.as_ref().is_some_and(|parent| parent.plan == plan.name))
                .any(|c| shows(c, all, filter, depth + 1)))
}

/// Where a plan sits among the others: the node it hangs from, and the plans hanging from its nodes.
#[derive(Default)]
pub(crate) struct Nesting {
    parent: Option<PlanParent>,
    /// The release the plan ships with, which for a nested plan is its top-level plan's.
    release: Option<String>,
    /// Keyed by the id of the node the child plan hangs from.
    children: BTreeMap<String, PlanSummary>,
    /// Titles of the decision records the steps follow, as far as the project has them.
    pub adr_titles: BTreeMap<Id, String>,
}

impl Nesting {
    /// Only child plans, keyed by node id: what a drawing needs of plans that hang from its nodes.
    pub(crate) fn with_children(children: BTreeMap<String, PlanSummary>) -> Self {
        Self { children, ..Self::default() }
    }

    pub(crate) fn of(plan: &str, summaries: Vec<PlanSummary>) -> Self {
        let mut nesting = Self::default();
        for summary in summaries {
            if summary.name == plan {
                nesting.parent.clone_from(&summary.parent);
                nesting.release.clone_from(&summary.release);
            } else if let Some(parent) = summary.parent.clone().filter(|parent| parent.plan == plan) {
                nesting.children.insert(parent.node.as_str().to_owned(), summary);
            }
        }
        nesting
    }
}

pub(crate) fn plan_href(base: &Base, name: &str) -> String {
    base.url(&format!("{PLANS_ROUTE}/{}", percent_encode(name)))
}

/// A plan with everything its page shows.
pub(crate) struct PlanView {
    pub plan: Plan,
    pub nesting: Nesting,
    pub chat: ChatView,
}

/// The page of one plan, which opens a stream that keeps it current. It opens on `step`, when the
/// plan has a step with that id.
pub(crate) fn plan_page(base: &Base, view: &PlanView, step: Option<&str>) -> String {
    let PlanView { plan, nesting, chat } = view;
    let mut signals = chat_panel::signals();
    signals[SELECTED_SIGNAL] =
        plan.nodes.iter().map(|n| n.id.as_str()).find(|id| Some(*id) == step).unwrap_or("").into();
    let attrs = format!(
        r#" data-signals="{signals}" data-init="{init}""#,
        signals = esc(&signals.to_string()),
        init = esc(&format!(
            "@get('{}/stream', {{retry: 'always', retryMaxCount: {STREAM_RETRY_MAX_COUNT}}})",
            plan_href(base, &plan.name)
        )),
    );
    let script = format!(
        "{}\n{NOTIFY_SCRIPT}\n{}",
        pan_zoom_script(SVG_ID, VIEWPORT_ID, EXTENT_ID, Some(ZOOM_CONTROLS_ID)),
        chat_panel::SCRIPT
    );
    let to_chat = esc("celChatLink() && ($_tab = 'chat', $_chatHidden = false)");
    let content = format!(
        r#"<div id="plan-page" data-class="{{'tab-chat': $_tab === 'chat', 'chat-hidden': $_chatHidden}}" data-init="{to_chat}" data-on:hashchange__window="{to_chat}" data-on-interval__duration.30s="$_now = Date.now()">{tabs}<div id="plan-columns">{root}{panel}</div></div>"#,
        tabs = chat_panel::tabs(plan),
        root = plan_fragment(base, plan, nesting),
        panel = chat_panel::panel(base, plan, chat),
    );
    shell(base, &format!("{} - cel plan", plan.title), &attrs, &content, &script, Section::Other)
}

/// Every part of the page a live update morphs, each found by its id.
pub(crate) fn plan_live(base: &Base, view: &PlanView) -> String {
    let PlanView { plan, nesting, chat } = view;
    format!("{}{}{}", chat_panel::tabs(plan), plan_fragment(base, plan, nesting), chat_panel::live(base, plan, chat))
}

/// What a stream sends when the plan it follows is gone.
pub(crate) fn deleted_fragment(base: &Base) -> String {
    format!(
        r#"<div id="{PLAN_ROOT_ID}"><h1>Plan deleted</h1><p class="empty">This plan no longer exists. <a href="{}">Back to plans</a></p></div>"#,
        base.url(PLANS_ROUTE)
    )
}

pub(crate) fn plan_fragment(base: &Base, plan: &Plan, nesting: &Nesting) -> String {
    let (done, total) = plan.progress();
    let placed = layout(plan);
    format!(
        r#"<div id="{PLAN_ROOT_ID}">{crumb}<h1>{title}</h1><div class="muted">{name}</div><p class="description">{description}</p><div class="progress">{bar}<span>{progress}</span></div><div id="plan-body"><div id="plan-canvas">{canvas}{zoom}</div><aside id="plan-inspector" aria-live="polite" data-class="{open_class}">{close}{panels}</aside></div></div>"#,
        crumb = crumb(base, nesting),
        title = esc(&plan.title),
        name = esc(&plan.name),
        description = esc(&plan.description),
        bar = progress_bar(done, total),
        progress = progress_text(done, total, plan.is_complete()),
        canvas = canvas(plan, &placed, nesting),
        open_class = esc(&format!("{{open: ${SELECTED_SIGNAL} !== ''}}")),
        zoom = zoom_controls(),
        close = close_button(),
        panels = inspector(base, plan, nesting),
    )
}

fn crumb(base: &Base, nesting: &Nesting) -> String {
    let release = nesting.release.as_ref().map_or_else(String::new, |release| {
        format!(
            r#"<p class="crumb muted">Release: <a href="{}">{}</a></p>"#,
            esc(&base.url(&format!("{RELEASES_ROUTE}/{}", percent_encode(release)))),
            esc(release)
        )
    });
    let parent = nesting.parent.as_ref().map_or_else(String::new, |parent| {
        format!(
            r#"<p class="crumb muted">Part of <a href="{}">{}</a> &rsaquo; {}</p>"#,
            esc(&plan_href(base, &parent.plan)),
            esc(&parent.plan),
            esc(parent.node.as_str())
        )
    });
    format!("{release}{parent}")
}

pub(crate) fn zoom_controls() -> String {
    format!(
        r#"<div id="{ZOOM_CONTROLS_ID}"><button id="zoom-in" type="button" aria-label="Zoom in">+</button><button id="zoom-out" type="button" aria-label="Zoom out">&minus;</button><button id="zoom-fit" type="button" aria-label="Fit to screen">&#x2922;</button></div>"#
    )
}

pub(crate) fn close_button() -> String {
    format!(
        r#"<button id="plan-close" type="button" data-show="${SELECTED_SIGNAL} !== ''" style="display:none" data-on:click="${SELECTED_SIGNAL} = ''">Close</button>"#
    )
}

pub(crate) fn canvas(plan: &Plan, placed: &PlanLayout, nesting: &Nesting) -> String {
    let ready: Vec<&str> = plan.ready().iter().map(|n| n.id.as_str()).collect();
    let edges: String = placed.edges.iter().map(|edge| edge_path(plan, edge)).collect();
    let nodes: String = placed
        .nodes
        .iter()
        .map(|at| {
            let node = &plan.nodes[at.index];
            node_group(node, at, ready.contains(&node.id.as_str()), nesting.children.get(node.id.as_str()))
        })
        .collect();
    format!(
        r#"<svg id="{SVG_ID}" role="group" aria-label="{label}">{ARROW_DEFS}<g id="{VIEWPORT_ID}"><rect id="{EXTENT_ID}" data-view="{view}" x="0" y="0" width="{w}" height="{h}" fill="none" stroke="none" pointer-events="none"/>{edges}{nodes}</g></svg>"#,
        w = placed.width,
        h = placed.height,
        view = esc(&plan.name),
        label = esc(&format!("Plan {}", plan.title)),
    )
}

/// How an edge reads once decisions are taken: one that leaves a decision by the option taken is
/// emphasised, one by an option not taken (or out of a skipped step) is dimmed.
fn edge_state(plan: &Plan, edge: &PlanEdge) -> &'static str {
    let Some(from) = plan.node(&edge.from) else {
        return "";
    };
    if from.status == PlanStatus::Skipped {
        return " dim";
    }
    match (&edge.option, &from.decision) {
        (Some(option), Some(taken)) if option == taken => " chosen",
        (Some(_), Some(_)) => " dim",
        _ => "",
    }
}

fn edge_path(plan: &Plan, edge: &PlacedEdge) -> String {
    let plan_edge = &plan.edges[edge.plan_edge];
    let state = edge_state(plan, plan_edge);
    let ((x1, y1), (x2, y2)) = (edge.start, edge.end);
    let bend = ((x2 - x1) / 2.0).max(20.0);
    let mut out = format!(
        r#"<path class="edge{state}" d="M{x1} {y1} C{} {y1}, {} {y2}, {x2} {y2}" marker-end="url(#plan-arrow)"/>"#,
        x1 + bend,
        x2 - bend
    );
    let label = plan_edge.option.as_ref().and_then(|option| {
        let from = plan.node(&plan_edge.from)?;
        from.options.iter().find(|o| &o.id == option)
    });
    if let Some(option) = label {
        let _ = write!(
            out,
            r#"<text class="edge-label{state}" x="{}" y="{}">{}</text>"#,
            x1 + 8.0,
            y1 + if y2 < y1 { -6.0 } else { 14.0 },
            esc(&clip(&option.label, OPTION_LABEL_CLIP_CHARS))
        );
    }
    out
}

fn node_group(node: &PlanNode, at: &PlacedNode, ready: bool, child: Option<&PlanSummary>) -> String {
    let id = esc(node.id.as_str());
    let signal = SELECTED_SIGNAL;
    let open = node.kind == PlanNodeKind::Decision && node.status != PlanStatus::Done;
    let classes = format!(
        "pn {} {}{}{}",
        kind_class(node.kind),
        status_class(node.status),
        if ready { " ready" } else { "" },
        if open { " open" } else { "" }
    );
    let (x, y, w, h) = (at.x, at.y, at.width, at.height);
    let body = match node.kind {
        PlanNodeKind::Task => task_text(node, at, child),
        PlanNodeKind::Decision => decision_text(node, at),
        PlanNodeKind::Start | PlanNodeKind::Complete => format!(
            r#"<text class="pill-title" x="{}" y="{}">{}</text>"#,
            x + w / 2.0,
            y + h / 2.0 + 4.5,
            esc(&clip(&node.title, TITLE_CLIP_CHARS))
        ),
    };
    format!(
        r#"<g id="pn-{id}" class="{classes}" role="button" tabindex="0" aria-label="{label}" data-class="{dc}" data-on:click="{click}" data-on:keydown="{key}"><title>{full}</title>{shape}{body}</g>"#,
        label = esc(&format!("{}, {}", node.title, status_label(node.status))),
        dc = esc(&format!("{{sel: ${signal} === '{id}'}}")),
        click = esc(&format!("${signal} = '{id}'")),
        key = esc(&format!("(evt.key === 'Enter' || evt.key === ' ') && (evt.preventDefault(), ${signal} = '{id}')")),
        full = esc(&node.title),
        shape = shape(node.kind, at),
    )
}

/// A task is a rounded box, start and complete are pills, a decision is a diamond.
fn shape(kind: PlanNodeKind, at: &PlacedNode) -> String {
    let (x, y, w, h) = (at.x, at.y, at.width, at.height);
    match kind {
        PlanNodeKind::Decision => format!(
            r#"<polygon points="{},{y} {},{} {},{} {x},{}"/>"#,
            x + w / 2.0,
            x + w,
            y + h / 2.0,
            x + w / 2.0,
            y + h,
            y + h / 2.0
        ),
        PlanNodeKind::Task => format!(r#"<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="10"/>"#),
        PlanNodeKind::Start | PlanNodeKind::Complete => {
            format!(r#"<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{}"/>"#, h / 2.0)
        }
    }
}

/// The question centred in the diamond, and under it either the status or the option taken.
fn decision_text(node: &PlanNode, at: &PlacedNode) -> String {
    let taken = node
        .decision
        .as_ref()
        .and_then(|id| node.options.iter().find(|o| &o.id == id))
        .map_or_else(|| status_label(node.status).to_owned(), |o| format!("\u{2192} {}", o.label));
    format!(
        r#"<text class="dt" x="{cx}" y="{}">{}</text><text class="s ds" x="{cx}" y="{}">{}</text>"#,
        at.y + at.height / 2.0 - 2.0,
        esc(&clip(&node.title, DECISION_CLIP_CHARS)),
        at.y + at.height / 2.0 + 16.0,
        esc(&clip(&taken, DECISION_CLIP_CHARS)),
        cx = at.x + at.width / 2.0,
    )
}

fn task_text(node: &PlanNode, at: &PlacedNode, child: Option<&PlanSummary>) -> String {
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
    if let Some(child) = child {
        let _ = write!(
            out,
            r#"<text class="c" x="{}" y="{}" text-anchor="end">&#x21b3; {}/{}</text>"#,
            at.x + at.width - 14.0,
            at.y + 66.0,
            child.done,
            child.total
        );
    }
    out
}

pub(crate) fn inspector(base: &Base, plan: &Plan, nesting: &Nesting) -> String {
    let mut out = format!(
        r#"<p class="empty" data-show="${SELECTED_SIGNAL} === ''">Select a step to see its notes, files and link to the diagram.</p>"#
    );
    for node in &plan.nodes {
        out.push_str(&panel(base, plan, node, nesting));
    }
    out
}

fn panel(base: &Base, plan: &Plan, node: &PlanNode, nesting: &Nesting) -> String {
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
            esc(&open_href(base, &link.node, Some(&link.layer))),
            esc(&link.layer),
            esc(link.node.as_str())
        )
    });
    let adrs = if node.adrs.is_empty() {
        String::new()
    } else {
        let items: String = node
            .adrs
            .iter()
            .map(|id| match nesting.adr_titles.get(id) {
                Some(title) => format!(r#"<li><a href="{}">{}</a></li>"#, esc(&adr_href(base, id)), esc(title)),
                None => format!(r#"<li>{} <span class="muted">(not recorded)</span></li>"#, esc(id.as_str())),
            })
            .collect();
        format!("<h3>Decisions</h3><ul>{items}</ul>")
    };
    let child = nesting.children.get(node.id.as_str()).map_or_else(String::new, |child| {
        format!(
            r#"<h3>Child plan</h3><a href="{}">{}</a>{}<span class="muted">{}</span>"#,
            esc(&plan_href(base, &child.name)),
            esc(&child.title),
            progress_bar(child.done, child.total),
            progress_text(child.done, child.total, child.complete)
        )
    });
    format!(
        r#"<section data-show="${SELECTED_SIGNAL} === '{id}'" style="display:none"><h2>{title}</h2><span class="badge {status}">{label}</span>{notes}{options}{refs}{link}{adrs}{child}{write}</section>"#,
        write = write_about_button(node),
        options = decision_panel(base, plan, node),
        id = esc(node.id.as_str()),
        title = esc(&node.title),
        status = status_class(node.status),
        label = status_label(node.status),
    )
}

/// Whether the person can still pick: the decision is not taken and not left out.
pub(crate) fn is_open_decision(node: &PlanNode) -> bool {
    node.kind == PlanNodeKind::Decision
        && matches!(node.status, PlanStatus::Proposed | PlanStatus::InProgress | PlanStatus::Blocked)
}

pub(crate) fn decide_href(base: &Base, plan: &Plan, node: &PlanNode, option: &DecisionOption) -> String {
    base.url(&format!(
        "{PLANS_ROUTE}/{}/nodes/{}/decide/{}",
        percent_encode(&plan.name),
        percent_encode(node.id.as_str()),
        percent_encode(option.id.as_str())
    ))
}

/// The steps below `node` that deciding left out, in plan order.
fn skipped_below<'a>(plan: &'a Plan, node: &PlanNode) -> Vec<&'a PlanNode> {
    let mut seen = BTreeSet::new();
    let mut frontier = vec![&node.id];
    while let Some(at) = frontier.pop() {
        for edge in plan.edges.iter().filter(|e| &e.from == at) {
            if seen.insert(&edge.to) {
                frontier.push(&edge.to);
            }
        }
    }
    plan.nodes.iter().filter(|n| n.status == PlanStatus::Skipped && seen.contains(&n.id)).collect()
}

/// The options of a decision with what each leads to, the buttons while it is open and the outcome
/// once it is taken. Empty for any other node.
fn decision_panel(base: &Base, plan: &Plan, node: &PlanNode) -> String {
    if node.kind != PlanNodeKind::Decision {
        return String::new();
    }
    let open = is_open_decision(node);
    let items: String = node
        .options
        .iter()
        .map(|option| {
            let steps =
                plan.edges.iter().filter(|e| e.from == node.id && e.option.as_ref() == Some(&option.id)).count();
            let name = if open {
                format!(
                    r#"<button type="button" class="opt" data-on:click="{}">{}</button>"#,
                    esc(&format!("@post('{}')", decide_href(base, plan, node, option))),
                    esc(&option.label)
                )
            } else if node.decision.as_ref() == Some(&option.id) {
                format!(r#"<span class="picked">{} &#x2713;</span>"#, esc(&option.label))
            } else {
                format!("<span>{}</span>", esc(&option.label))
            };
            let description = if option.description.is_empty() {
                String::new()
            } else {
                format!(r#"<br><span class="muted">{}</span>"#, esc(&option.description))
            };
            format!(
                r#"<li>{name}{description}<br><span class="muted">{steps} step{}</span></li>"#,
                if steps == 1 { "" } else { "s" }
            )
        })
        .collect();
    let outcome = node.decision.as_ref().and_then(|taken| node.options.iter().find(|o| &o.id == taken)).map_or_else(
        String::new,
        |taken| {
            let skipped = skipped_below(plan, node);
            let left_out = if skipped.is_empty() {
                String::new()
            } else {
                let names: Vec<String> = skipped.iter().map(|n| esc(&n.title)).collect();
                format!(r#"<p class="muted">Skipped: {}</p>"#, names.join(", "))
            };
            format!("<h3>Decided</h3><p><strong>{}</strong></p>{left_out}", esc(&taken.label))
        },
    );
    format!(r#"<h3>Options</h3><ul class="options">{items}</ul>{outcome}"#)
}

fn ref_item(reference: &PlanRef) -> String {
    let symbol = reference.symbol.as_deref().map_or_else(String::new, |s| format!(" <code>{}</code>", esc(s)));
    let note =
        reference.note.as_deref().map_or_else(String::new, |n| format!(r#" <span class="muted">{}</span>"#, esc(n)));
    let codebase = reference.codebase.as_deref().map_or_else(String::new, |name| format!("{}: ", esc(name)));
    format!("<li>{codebase}<code>{}</code>{symbol}{note}</li>", esc(&reference.path))
}

#[cfg(test)]
mod tests {
    use cel_core::{Author, DecisionOption, Id, LayerLink, NewMessage, PlanEdge, PlanNodeId, PlanOp, Topic};

    use super::*;

    fn view(plan: Plan) -> PlanView {
        PlanView { plan, nesting: Nesting::default(), chat: ChatView::default() }
    }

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
                codebase: None,
                path: HOSTILE.to_owned(),
                symbol: Some(HOSTILE.to_owned()),
                note: Some(HOSTILE.to_owned()),
            }],
            layer_link: Some(LayerLink { layer: HOSTILE.to_owned(), node: Id::new("api").expect("id") }),
            adrs: vec![Id::new("adr-one").expect("id")],
            child_plan: None,
            blocker: None,
            options: Vec::new(),
            decision: None,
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
            edges: vec![
                PlanEdge { from: id("start"), to: id("t"), option: None },
                PlanEdge { from: id("t"), to: id("complete"), option: None },
            ],
            messages: Vec::new(),
            agent_read: 0,
            release: None,
        }
    }

    #[test]
    fn test_plan_fragment_escapes_every_piece_of_plan_text() {
        let html = plan_fragment(&Base::root(), &hostile_plan(), &Nesting::default());
        for raw in ["<script", "<img", r#"onerror=1>"#, r#""q""#] {
            assert!(!html.contains(raw), "{raw} leaked: {html}");
        }
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    }

    #[test]
    fn test_plan_page_escapes_the_title_and_index_escapes_summaries() {
        assert!(!plan_page(&Base::root(), &view(hostile_plan()), None).contains("<script>alert"));
        let summary = summary("p", 1, 2, None, HOSTILE);
        let index = plans_index_page(&Base::root(), &[summary], PlanFilter::All);
        assert!(!index.contains("<script>alert") && !index.contains("<img"));
        assert!(index.contains("1 of 2 done") && index.contains("width:50%"));
    }

    #[test]
    fn test_layer_link_percent_encodes_layer_and_node() {
        let link = LayerLink { layer: "feat/x y".to_owned(), node: Id::new("api").expect("id") };
        assert_eq!(open_href(&Base::root(), &link.node, Some(&link.layer)), "/open/api?layer=feat%2Fx%20y");
    }

    #[test]
    fn test_plan_page_has_a_mobile_layout_with_sheet_zoom_and_close() {
        assert!(STYLE.contains(&format!("@media {} {{", crate::page::MOBILE_QUERY)));
        let html = plan_fragment(&Base::root(), &hostile_plan(), &Nesting::default());
        for part in ["id=\"zoom-controls\"", "id=\"plan-close\"", "Fit to screen"] {
            assert!(html.contains(part), "{part} missing: {html}");
        }
        assert!(html.contains("{open: $_sel !== &#39;&#39;}") || html.contains("open: $_sel"), "{html}");
    }

    #[test]
    fn test_plan_canvas_pans_and_zooms_with_the_shared_script_and_does_not_scroll() {
        let page = plan_page(&Base::root(), &view(hostile_plan()), None);
        assert!(page.contains(&pan_zoom_script(SVG_ID, VIEWPORT_ID, EXTENT_ID, Some(ZOOM_CONTROLS_ID))));
        for part in [r#"id="plan-svg""#, r#"id="plan-viewport""#, r#"id="plan-extent""#, "data-view=\"p\""] {
            assert!(page.contains(part), "{part} missing: {page}");
        }
        let canvas_rules: Vec<&str> =
            STYLE.lines().filter(|l| l.contains("#plan-canvas") || l.contains("#plan-svg")).collect();
        assert!(!canvas_rules.is_empty() && canvas_rules.iter().all(|l| !l.contains("overflow")), "{canvas_rules:?}");
        assert!(!page.contains("_zoom") && !page.contains("--zoom"));
    }

    #[test]
    fn test_plan_index_has_no_pan_zoom_script() {
        assert!(!plans_index_page(&Base::root(), &[], PlanFilter::All).contains("plan-viewport"));
    }

    #[test]
    fn test_plan_fragment_keeps_every_node_clickable_inside_the_viewport() {
        let html = plan_fragment(&Base::root(), &hostile_plan(), &Nesting::default());
        let start = html.find(r#"id="plan-viewport""#).expect("viewport");
        let end = html.find("</svg>").expect("svg end");
        assert_eq!(html[start..end].matches("data-on:click=").count(), 3, "{html}");
    }

    fn summary(name: &str, done: usize, total: usize, parent: Option<(&str, &str)>, title: &str) -> PlanSummary {
        PlanSummary {
            name: name.to_owned(),
            title: title.to_owned(),
            done,
            total,
            complete: total > 0 && done == total,
            blocked: Vec::new(),
            unread: 0,
            release: None,
            parent: parent
                .map(|(plan, node)| PlanParent { plan: plan.to_owned(), node: PlanNodeId::new(node).expect("id") }),
        }
    }

    #[test]
    fn test_plans_index_nests_children_under_their_parent() {
        let html = plans_index_page(
            &Base::root(),
            &[
                summary("launchpad", 0, 2, None, "launchpad"),
                summary("launchpad-core", 3, 18, Some(("launchpad", "phase-1-core")), "launchpad-core"),
            ],
            PlanFilter::All,
        );
        let child_at = html.find("launchpad-core").expect("child card");
        let parent_end = html.find("</a><ul>").expect("nested list after the parent card");
        assert!(html.find("launchpad").expect("parent card") < parent_end && parent_end < child_at);
        assert_eq!(html.matches(r#"href="/plans/launchpad-core""#).count(), 1);
        assert!(html.contains("inside launchpad &rsaquo; phase-1-core"));
    }

    #[test]
    fn test_plan_page_links_a_node_to_its_child_plan_and_back_to_the_parent() {
        let mut plan = hostile_plan();
        plan.nodes[1].child_plan = Some("kid".to_owned());
        let nesting = Nesting::of(
            "p",
            vec![summary("p", 0, 1, Some(("up", "n")), "p"), summary("kid", 3, 18, Some(("p", "t")), "kid")],
        );
        let html = plan_fragment(&Base::root(), &plan, &nesting);
        assert!(html.contains("&#x21b3; 3/18"));
        assert!(html.contains(r#"<h3>Child plan</h3><a href="/plans/kid">"#));
        assert!(html.contains(r#"Part of <a href="/plans/up">up</a> &rsaquo; n"#));
    }

    #[test]
    fn test_plan_page_without_nesting_has_no_child_or_parent_markup() {
        let html = plan_fragment(&Base::root(), &hostile_plan(), &Nesting::default());
        assert!(!html.contains("Child plan") && !html.contains("Part of") && !html.contains("&#x21b3;"));
    }

    fn blocked_summary(name: &str, question: &str) -> PlanSummary {
        PlanSummary {
            blocked: vec![cel_app::BlockedNode {
                node: PlanNodeId::new("a").expect("id"),
                title: "Pick a store".to_owned(),
                question: question.to_owned(),
            }],
            ..summary(name, 0, 1, None, name)
        }
    }

    #[test]
    fn test_index_lists_blockers_first_and_escapes_the_question() {
        let html = plans_index_fragment(
            &Base::root(),
            &[summary("calm", 0, 1, None, "calm"), blocked_summary("busy", HOSTILE)],
            PlanFilter::All,
        );
        assert!(html.find("Waiting on you").expect("section") < html.find("plan-cards").expect("cards"));
        assert!(html.contains(r#"data-blocker="busy/a""#) && html.contains("1 waiting on you"));
        assert!(!html.contains("<script>alert") && !html.contains("<img"));
        assert!(
            !plans_index_fragment(&Base::root(), &[summary("calm", 0, 1, None, "calm")], PlanFilter::All)
                .contains("Waiting on you")
        );
    }

    #[test]
    fn test_index_filter_hides_finished_plans_unless_a_nested_plan_is_active() {
        let plans = [
            summary("done-one", 2, 2, None, "done-one"),
            summary("done-parent", 2, 2, None, "done-parent"),
            summary("live-kid", 0, 3, Some(("done-parent", "a")), "live-kid"),
            summary("live", 1, 3, None, "live"),
        ];
        let active = plans_index_fragment(&Base::root(), &plans, PlanFilter::Active);
        assert!(!active.contains("done-one") && active.contains("done-parent") && active.contains("live-kid"));
        assert!(active.contains("live"));
        let all = plans_index_fragment(&Base::root(), &plans, PlanFilter::All);
        assert!(all.contains("done-one"));
        assert_eq!(PlanFilter::default(), PlanFilter::Active);
    }

    fn chat_of(html: &str) -> &str {
        html.split(r#"id="chat-live""#).nth(1).expect("the chat")
    }

    #[test]
    fn test_plan_page_shows_the_question_and_the_chat_with_read_marks() {
        let id = |s: &str| PlanNodeId::new(s).expect("id");
        let say = |plan: &Plan, author, topic| plan.post(&NewMessage::new(author, topic, HOSTILE), 2).expect("post");
        let mut plan = hostile_plan();
        plan.nodes[1].status = PlanStatus::Blocked;
        plan.nodes[1].blocker = Some(HOSTILE.to_owned());
        let unlogged = plan_live(&Base::root(), &view(plan.clone()));
        assert!(chat_of(&unlogged).contains(r#"id="ask-t""#), "a question without its message still shows");
        let plan = say(&plan.post_question(&id("t"), 1).expect("ask"), Author::User, Topic::General);
        let html = plan_page(&Base::root(), &view(plan.clone()), None);
        assert_eq!(html.matches(r#"data-blocker="p/t""#).count(), 1);
        assert!(html.contains(r#"class="msg agent asks open""#) && html.contains("sent, not read yet"));
        assert!(html.contains("$chatReply = 1, $chatNode"), "the box is aimed at the only question");
        assert!(!html.contains("<script>alert") && !html.contains("<img"));
        assert!(html.contains("@post('/plans/p/messages')"));
        assert!(
            html.contains("data-bind:chat-text"),
            "attribute names are lowercased by HTML, so the signal chatText must be bound in kebab case"
        );
        assert!(!plan_live(&Base::root(), &view(plan.clone())).contains("chat-form"), "a redraw leaves the box alone");

        let answered = say(&plan, Author::User, Topic::Message(1)).read_by_agent(99);
        let html = plan_live(&Base::root(), &view(answered));
        assert!(!html.contains("data-blocker") && html.contains(">seen<"), "{html}");
        assert!(html.contains(r##"<a href="#m-3">Answered below</a>"##), "{html}");
        assert!(html.contains(r##"class="quote" href="#m-1""##), "the answer names what it answers");
    }

    #[test]
    fn test_chat_text_never_reaches_an_expression() {
        let text = "$chatText @post('/x') `$_sel`";
        let plan = hostile_plan().post(&NewMessage::new(Author::Agent, Topic::General, text), 1).expect("post");
        let html = plan_live(&Base::root(), &view(plan));
        let chat = chat_of(&html);
        let inside = |tag: &str| tag.split(" data-").any(|a| !a.starts_with("quote=") && a.contains("/x"));
        assert!(
            chat.contains("/x") && !chat.split('<').any(|tag| inside(tag.split('>').next().unwrap_or(""))),
            "{chat}"
        );
    }

    #[test]
    fn test_references_become_links_and_dead_ones_do_not() {
        let app = crate::testing::app(cel_app::AppConfig::default());
        for name in ["one", "two"] {
            app.create_plan(name, &format!("Plan {name}"), "").expect("plan");
        }
        let text = "[[step:start]] [[step:two/complete]] [[plan:two]] `start` [[plan:gone]] https://x.dev/a.";
        app.post_plan_message("one", &NewMessage::new(Author::User, Topic::General, text)).expect("post");
        let mut shown = view(app.get_plan("one").expect("plan"));
        shown.chat.references = app.chat_references("one").expect("references");
        let html = plan_live(&Base::project("api"), &shown);
        for link in [
            r#"href="/p/api/plans/one?step=start""#,
            r#"href="/p/api/plans/two?step=complete""#,
            r#"href="/p/api/plans/two" title="Plan">Plan two</a>"#,
            r#"<code><a href="/p/api/plans/one?step=start""#,
            r#"<span class="gone" title="No longer exists">gone</span>"#,
            r#"<a href="https://x.dev/a" target="_blank" rel="noopener noreferrer">https://x.dev/a</a>."#,
        ] {
            assert!(html.contains(link), "{link} missing: {html}");
        }
        assert_eq!(plain("see [[step:two/build]] and `x`"), "see build and x");
    }

    #[test]
    fn test_plan_page_opens_on_the_step_its_url_names() {
        let open = |step| plan_page(&Base::root(), &view(hostile_plan()), Some(step));
        assert!(open("t").contains("&quot;_sel&quot;:&quot;t&quot;"));
        assert!(open("'; alert(1)").contains("&quot;_sel&quot;:&quot;&quot;"), "an unknown step selects nothing");
    }

    /// start -> d; d -a-> x; d -b-> y; x -> complete; y -> complete, every text hostile.
    fn decision_plan() -> Plan {
        let id = |s: &str| PlanNodeId::new(s).expect("id");
        let option =
            |o: &str| DecisionOption { id: id(o), label: format!("{o} {HOSTILE}"), description: HOSTILE.to_owned() };
        let task = |t: &str| PlanOp::AddNode { id: id(t), title: t.to_owned(), notes: String::new() };
        Plan::new("p", "P")
            .and_then(|p| {
                p.apply(&[
                    task("x"),
                    task("y"),
                    PlanOp::AddDecision {
                        id: id("d"),
                        question: HOSTILE.to_owned(),
                        notes: HOSTILE.to_owned(),
                        options: vec![option("a"), option("b")],
                    },
                    PlanOp::RemoveEdge { from: id("start"), to: id("complete") },
                    PlanOp::AddEdge { from: id("start"), to: id("d") },
                    PlanOp::AddBranch { decision: id("d"), option: id("a"), to: id("x") },
                    PlanOp::AddBranch { decision: id("d"), option: id("b"), to: id("y") },
                    PlanOp::AddEdge { from: id("x"), to: id("complete") },
                    PlanOp::AddEdge { from: id("y"), to: id("complete") },
                ])
            })
            .expect("plan")
    }

    fn button_count(html: &str) -> usize {
        html.matches(r#"class="opt""#).count()
    }

    #[test]
    fn test_an_open_decision_is_a_diamond_with_labelled_edges_and_one_button_per_option() {
        let html = plan_fragment(&Base::root(), &decision_plan(), &Nesting::default());
        assert!(!html.contains("<script>alert") && !html.contains("<img"), "{html}");
        assert!(html.contains("<polygon") && html.contains("pn decision proposed"), "{html}");
        assert_eq!(html.matches("edge-label").count(), 2, "one label per option edge");
        assert!(!html.contains("edge chosen") && !html.contains("edge dim"), "nothing is chosen yet");
        assert_eq!(button_count(&html), 2, "the inspector offers each option once");
        assert!(html.contains("@post(&#39;/plans/p/nodes/d/decide/a&#39;)"), "{html}");
    }

    #[test]
    fn test_a_taken_decision_shows_the_path_taken_and_nothing_to_click() {
        let id = |s: &str| PlanNodeId::new(s).expect("id");
        let decided = decision_plan().apply(&[PlanOp::Decide { id: id("d"), option: id("a") }]).expect("decide");
        let html = plan_fragment(&Base::root(), &decided, &Nesting::default());
        assert_eq!(button_count(&html), 0, "a taken decision cannot be taken again");
        assert_eq!(html.matches(r#"class="edge chosen""#).count(), 1, "{html}");
        assert_eq!(html.matches(r#"class="edge dim""#).count(), 2, "the other option and the edge out of y");
        assert!(html.contains("pn task skipped") && html.contains("badge skipped"), "{html}");
        assert!(html.contains("<h3>Decided</h3>") && html.contains("Skipped: y"), "{html}");
        assert!(html.contains("\u{2192} a "), "the diamond names the option taken");
        assert!(!html.contains("pn decision proposed") && !html.contains("decision done open"));
    }

    #[test]
    fn test_a_blocked_decision_offers_its_options_in_the_chat_until_one_is_picked() {
        let id = |s: &str| PlanNodeId::new(s).expect("id");
        let asked = decision_plan()
            .apply(&[PlanOp::Block { id: id("d"), question: HOSTILE.to_owned() }])
            .and_then(|p| p.post_question(&id("d"), 1))
            .expect("block");
        let html = plan_live(&Base::project("api"), &view(asked.clone()));
        let chat = chat_of(&html);
        assert_eq!(button_count(chat), 2, "{chat}");
        assert!(chat.contains("@post(&#39;/p/api/plans/p/nodes/d/decide/b&#39;)"), "{chat}");
        assert!(!chat.contains("<script>alert") && !chat.contains("<img"), "{chat}");
        assert_eq!(button_count(&html), 4, "the inspector keeps its own buttons");

        let picked = asked
            .apply(&[PlanOp::Decide { id: id("d"), option: id("a") }])
            .and_then(|p| p.post_pick(&id("d"), &id("a"), asked.message(1), 2))
            .expect("pick");
        let html = plan_live(&Base::root(), &view(picked));
        assert_eq!(button_count(&html), 0);
        assert!(html.contains("You chose a "), "{html}");
    }

    #[test]
    fn test_clip_counts_characters_not_bytes() {
        assert_eq!(clip("abc", 3), "abc");
        assert_eq!(clip("\u{e9}\u{e9}\u{e9}\u{e9}", 3), "\u{e9}\u{e9}\u{2026}");
    }
}
