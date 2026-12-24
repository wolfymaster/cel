//! The release pages: a board of releases, each with a roadmap strip of its plans, and the page
//! of one release with its plans drawn as a dependency graph.
//!
//! Release and plan text is written by agents and so is untrusted: every piece of it goes through
//! `esc`, and ids only appear inside escaped attributes. The graph of a release is a synthesized
//! plan (one task per top-level plan of the release) drawn by the plan canvas, so it pans, zooms
//! and opens an inspector the same way.

use std::collections::{BTreeMap, BTreeSet};

use cel_app::{PlanSummary, ReleaseView};
use cel_core::{COMPLETE_ID, Plan, PlanEdge, PlanNode, PlanNodeId, PlanNodeKind, PlanStatus, ReleaseStatus, START_ID};
use serde::Deserialize;

use crate::base::Base;
use crate::page::pan_zoom_script;
use crate::plan_layout::layout;
use crate::plan_page::{
    EXTENT_ID, NOTIFY_SCRIPT, Nesting, PlanFilter, RELEASES_ROUTE, SELECTED_SIGNAL, STREAM_RETRY_MAX_COUNT, SVG_ID,
    Section, VIEWPORT_ID, ZOOM_CONTROLS_ID, blockers_section, canvas, cards, close_button, inspector, percent_encode,
    plan_href, progress_bar, shell, zoom_controls,
};
use crate::render::esc;

pub(crate) const RELEASES_ROOT_ID: &str = "releases-root";
pub(crate) const RELEASE_ROOT_ID: &str = "release-root";
/// The longest slug a synthesized graph node id may have: a plan node id holds 64 characters, and
/// the `p-` prefix and a numeric tie-breaker take the rest.
const NODE_SLUG_MAX: usize = 48;

/// Fills in `<time data-at="unix ms">` in the viewer's own locale and time zone.
const TIME_SCRIPT: &str = r#"(function () {
  function fill() {
    document.querySelectorAll('time[data-at]:empty').forEach(function (t) {
      t.textContent = new Date(Number(t.getAttribute('data-at'))).toLocaleString();
    });
  }
  new MutationObserver(fill).observe(document.body, { childList: true, subtree: true });
  fill();
})();"#;

/// Which releases the board lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ReleaseFilter {
    /// Releases that have not shipped.
    #[default]
    Active,
    Shipped,
    All,
}

impl ReleaseFilter {
    pub(crate) fn param(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Shipped => "shipped",
            Self::All => "all",
        }
    }

    fn keeps(self, view: &ReleaseView) -> bool {
        match self {
            Self::Active => view.status != ReleaseStatus::Shipped,
            Self::Shipped => view.status == ReleaseStatus::Shipped,
            Self::All => true,
        }
    }
}

fn release_href(base: &Base, name: &str) -> String {
    base.url(&format!("{RELEASES_ROUTE}/{}", percent_encode(name)))
}

fn status_badge(status: ReleaseStatus) -> String {
    let (class, label) = match status {
        ReleaseStatus::Planned => ("", "planned"),
        ReleaseStatus::InProgress => (" in-progress", "in progress"),
        ReleaseStatus::Ready => (" ready", "ready to ship"),
        ReleaseStatus::Shipped => (" done", "shipped"),
    };
    format!(r#"<span class="badge{class}">{label}</span>"#)
}

fn waiting_badge(plans: &[PlanSummary]) -> String {
    let waiting: usize = plans.iter().map(|p| p.blocked.len()).sum();
    if waiting == 0 { String::new() } else { format!(r#"<span class="badge blocked">{waiting} waiting on you</span>"#) }
}

/// The release's top-level plans, those that must finish first on the left: ordered by how long a
/// chain of `needs` leads to them, then by name.
fn roadmap_order(view: &ReleaseView) -> Vec<&PlanSummary> {
    let roots: Vec<&PlanSummary> = view.plans.iter().filter(|p| p.parent.is_none()).collect();
    let mut rank: BTreeMap<&str, usize> = roots.iter().map(|p| (p.name.as_str(), 0)).collect();
    // One pass per plan reaches every chain; the needs are acyclic, and a bad file still ends.
    for _ in 0..roots.len() {
        for need in &view.release.needs {
            if let Some(before) = rank.get(need.needs.as_str()).copied()
                && let Some(after) = rank.get_mut(need.plan.as_str())
            {
                *after = (*after).max(before + 1);
            }
        }
    }
    let mut ordered = roots;
    ordered.sort_by_key(|p| (rank.get(p.name.as_str()).copied().unwrap_or(0), p.name.clone()));
    ordered
}

fn strip(base: &Base, view: &ReleaseView) -> String {
    let roots = roadmap_order(view);
    if roots.is_empty() {
        return r#"<p class="muted">No plans yet.</p>"#.to_owned();
    }
    let segments: String = roots
        .iter()
        .map(|plan| {
            let needs: Vec<&str> = view.release.needed_by(&plan.name).collect();
            let after = if needs.is_empty() { String::new() } else { format!("after {}", needs.join(", ")) };
            let state = if plan.complete {
                " done"
            } else if plan.blocked.is_empty() {
                ""
            } else {
                " blocked"
            };
            format!(
                r#"<li class="seg{state}"><a href="{href}" title="{after}"><span class="seg-title">{title}</span>{bar}<span class="muted">{done}/{total}</span>{waiting}</a></li>"#,
                href = esc(&plan_href(base, &plan.name)),
                after = esc(&after),
                title = esc(&plan.title),
                bar = progress_bar(plan.done, plan.total),
                done = plan.done,
                total = plan.total,
                waiting = if plan.blocked.is_empty() {
                    String::new()
                } else {
                    format!(r#"<span class="badge blocked">{} waiting</span>"#, plan.blocked.len())
                },
            )
        })
        .collect();
    format!(r#"<ol class="strip">{segments}</ol>"#)
}

fn release_card(base: &Base, view: &ReleaseView) -> String {
    format!(
        r#"<li class="release-card"><a class="release-head" href="{href}"><strong>{title}</strong><span class="muted">{name}</span>{badge}{waiting}{bar}<span class="muted">{done} of {total} tasks done</span></a>{strip}</li>"#,
        href = esc(&release_href(base, &view.release.name)),
        title = esc(&view.release.title),
        name = esc(&view.release.name),
        badge = status_badge(view.status),
        waiting = waiting_badge(&view.plans),
        bar = progress_bar(view.done, view.total),
        done = view.done,
        total = view.total,
        strip = strip(base, view),
    )
}

fn filter_links(base: &Base, current: ReleaseFilter) -> String {
    let link = |filter: ReleaseFilter, label: &str| {
        format!(
            r#"<a href="{}?show={}" aria-current="{}">{label}</a>"#,
            base.url(RELEASES_ROUTE),
            filter.param(),
            current == filter
        )
    };
    format!(
        r#"<nav class="filters" aria-label="Which releases to show">{}{}{}</nav>"#,
        link(ReleaseFilter::Active, "In flight"),
        link(ReleaseFilter::Shipped, "Shipped"),
        link(ReleaseFilter::All, "All")
    )
}

/// The board page: releases side by side, their blockers on top, and the plans no release owns.
pub(crate) fn board_page(base: &Base, views: &[ReleaseView], plans: &[PlanSummary], filter: ReleaseFilter) -> String {
    let attrs = format!(
        r#" data-init="{}""#,
        esc(&format!(
            "@get('{}/stream?show={}', {{retry: 'always', retryMaxCount: {STREAM_RETRY_MAX_COUNT}}})",
            base.url(RELEASES_ROUTE),
            filter.param()
        ))
    );
    shell(base, "cel releases", &attrs, &board_fragment(base, views, plans, filter), NOTIFY_SCRIPT, Section::Releases)
}

/// The part of the board a live update morphs.
pub(crate) fn board_fragment(
    base: &Base,
    views: &[ReleaseView],
    plans: &[PlanSummary],
    filter: ReleaseFilter,
) -> String {
    let listed: String = views.iter().filter(|v| filter.keeps(v)).map(|v| release_card(base, v)).collect();
    let unassigned = unassigned_section(base, plans, filter);
    let body = if views.is_empty() && unassigned.is_empty() {
        r#"<p class="empty">No releases yet. Start one for a feature or a version, then build its plans inside it.</p>"#
            .to_owned()
    } else if listed.is_empty() {
        r#"<p class="empty">Nothing here. Try another filter.</p>"#.to_owned()
    } else {
        format!(r#"<ul class="release-cards">{listed}</ul>"#)
    };
    format!(
        r#"<div id="{RELEASES_ROOT_ID}"><h1>Releases</h1>{blockers}{filters}{body}{unassigned}</div>"#,
        blockers = blockers_section(base, plans),
        filters = filter_links(base, filter),
    )
}

/// Top-level plans that ship with no release; hidden when only shipped releases are asked for.
fn unassigned_section(base: &Base, plans: &[PlanSummary], filter: ReleaseFilter) -> String {
    if filter == ReleaseFilter::Shipped {
        return String::new();
    }
    let plan_filter = if filter == ReleaseFilter::All { PlanFilter::All } else { PlanFilter::Active };
    let roots: Vec<&PlanSummary> = plans.iter().filter(|p| p.parent.is_none() && p.release.is_none()).collect();
    let listed = cards(base, &roots, plans, plan_filter, 0);
    if listed.is_empty() {
        return String::new();
    }
    format!(r#"<section id="unassigned"><h2>Unassigned plans</h2><ul class="plan-cards">{listed}</ul></section>"#)
}

/// What a stream sends when the release it follows is gone.
pub(crate) fn deleted_fragment(base: &Base) -> String {
    format!(
        r#"<div id="{RELEASE_ROOT_ID}"><h1>Release deleted</h1><p class="empty">This release no longer exists. <a href="{}">Back to releases</a></p></div>"#,
        base.url(RELEASES_ROUTE)
    )
}

/// The page of one release, which opens a stream that keeps `#release-root` current. `started`
/// names the plans of the release with a task past `proposed`.
pub(crate) fn release_page(base: &Base, view: &ReleaseView, started: &BTreeSet<String>) -> String {
    let attrs = format!(
        r#" data-signals="{signals}" data-init="{init}""#,
        signals = esc(&format!("{{\"{SELECTED_SIGNAL}\": \"\"}}")),
        init = esc(&format!(
            "@get('{}/stream', {{retry: 'always', retryMaxCount: {STREAM_RETRY_MAX_COUNT}}})",
            release_href(base, &view.release.name)
        )),
    );
    let script = format!(
        "{}\n{NOTIFY_SCRIPT}\n{TIME_SCRIPT}",
        pan_zoom_script(SVG_ID, VIEWPORT_ID, EXTENT_ID, Some(ZOOM_CONTROLS_ID))
    );
    shell(
        base,
        &format!("{} - cel release", view.release.title),
        &attrs,
        &release_fragment(base, view, started),
        &script,
        Section::Other,
    )
}

pub(crate) fn release_fragment(base: &Base, view: &ReleaseView, started: &BTreeSet<String>) -> String {
    let release = &view.release;
    let (graph_plan, nesting) = graph(view, started);
    let graph_html = if view.plans.is_empty() || graph_plan.nodes.is_empty() {
        r#"<p class="empty">No plans yet. An agent creates them inside this release.</p>"#.to_owned()
    } else {
        format!(
            r#"<div id="plan-body"><div id="plan-canvas">{canvas}{zoom}</div><aside id="plan-inspector" aria-live="polite" data-class="{open_class}">{close}{panels}</aside></div>"#,
            canvas = canvas(&graph_plan, &layout(&graph_plan), &nesting),
            zoom = zoom_controls(),
            open_class = esc(&format!("{{open: ${SELECTED_SIGNAL} !== ''}}")),
            close = close_button(),
            panels = inspector(base, &graph_plan, &nesting),
        )
    };
    let roots: Vec<&PlanSummary> = view.plans.iter().filter(|p| p.parent.is_none()).collect();
    let plan_list = if roots.is_empty() {
        String::new()
    } else {
        format!(r#"<h2>Plans</h2><ul class="plan-cards">{}</ul>"#, cards(base, &roots, &view.plans, PlanFilter::All, 0))
    };
    format!(
        r#"<div id="{RELEASE_ROOT_ID}"><p class="crumb muted"><a href="{releases_href}">Releases</a></p><h1>{title}</h1><div class="muted">{name}</div><p>{badge} {waiting}</p>{layer}<p class="description">{description}</p><div class="progress">{bar}<span>{done} of {total} tasks done</span></div>{ship}{blockers}{graph_html}{plan_list}</div>"#,
        releases_href = base.url(RELEASES_ROUTE),
        title = esc(&release.title),
        name = esc(&release.name),
        badge = status_badge(view.status),
        waiting = waiting_badge(&view.plans),
        layer = layer_link(base, release.layer.as_deref()),
        description = esc(&release.description),
        bar = progress_bar(view.done, view.total),
        done = view.done,
        total = view.total,
        ship = ship_control(base, view),
        blockers = blockers_section(base, &view.plans),
    )
}

fn layer_link(base: &Base, layer: Option<&str>) -> String {
    layer.map_or_else(String::new, |layer| {
        format!(
            r#"<p>Diagram: <a href="{}/?{}={}">{}</a></p>"#,
            base.as_str(),
            crate::page::LAYER_PARAM,
            esc(&percent_encode(layer)),
            esc(layer)
        )
    })
}

/// The sign-off: a button once the release is ready, the reason it is not yet before that, and the
/// time it shipped afterwards.
fn ship_control(base: &Base, view: &ReleaseView) -> String {
    match view.status {
        ReleaseStatus::Ready => {
            let action = format!(
                "confirm('Ship this release? It can no longer change.') && @post('{}/ship')",
                release_href(base, &view.release.name)
            );
            format!(
                r#"<p><button id="ship-release" type="button" data-on:click="{}">Ship this release</button></p>"#,
                esc(&action)
            )
        }
        ReleaseStatus::Shipped => view
            .release
            .shipped_at
            .map_or_else(String::new, |at| format!(r#"<p class="muted">Shipped <time data-at="{at}"></time></p>"#)),
        ReleaseStatus::Planned | ReleaseStatus::InProgress => {
            r#"<p class="muted">Ships once every plan is complete and nothing is waiting on you.</p>"#.to_owned()
        }
    }
}

/// The top-level plan that holds `plan`, or `plan` itself.
fn root_of<'a>(plan: &'a PlanSummary, all: &'a [PlanSummary]) -> &'a PlanSummary {
    let mut at = plan;
    // Bounded like the plan tree: a hand-edited loop among the files must not spin the page.
    for _ in 0..all.len() {
        let Some(parent) = at.parent.as_ref().and_then(|p| all.iter().find(|s| s.name == p.plan)) else {
            break;
        };
        at = parent;
    }
    at
}

fn node_slug(name: &str, taken: &BTreeSet<String>) -> String {
    let slug: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .take(NODE_SLUG_MAX)
        .collect();
    let base = format!("p-{slug}");
    let mut candidate = base.clone();
    let mut n = 2;
    while taken.contains(&candidate) {
        candidate = format!("{base}-{n}");
        n += 1;
    }
    candidate
}

/// The release as a plan the canvas can draw: `start`, one task per top-level plan, `complete`,
/// and an edge from each plan to those that need it. Each task's child plan is the plan itself, so
/// the inspector links to it with its progress. Nothing here is stored or validated: it exists
/// only to be laid out and drawn.
fn graph(view: &ReleaseView, started: &BTreeSet<String>) -> (Plan, Nesting) {
    let roots = roadmap_order(view);
    let mut taken = BTreeSet::new();
    let mut ids: BTreeMap<&str, PlanNodeId> = BTreeMap::new();
    for plan in &roots {
        let slug = node_slug(&plan.name, &taken);
        // The slug is built from [a-z0-9-] within the length limit, so it is always a valid id.
        if let Ok(id) = PlanNodeId::new(slug.clone()) {
            taken.insert(slug);
            ids.insert(plan.name.as_str(), id);
        }
    }
    let node = |id: PlanNodeId, kind, title: &str, status, child_plan| PlanNode {
        id,
        kind,
        title: title.to_owned(),
        status,
        notes: String::new(),
        refs: Vec::new(),
        layer_link: None,
        adrs: Vec::new(),
        child_plan,
        blocker: None,
        options: Vec::new(),
        decision: None,
    };
    let (start, complete) = (PlanNodeId::new(START_ID), PlanNodeId::new(COMPLETE_ID));
    let (Ok(start), Ok(complete)) = (start, complete) else {
        return (empty_plan(view), Nesting::default());
    };
    let mut nodes = vec![node(start.clone(), PlanNodeKind::Start, "Start", PlanStatus::Done, None)];
    let mut children = BTreeMap::new();
    for plan in &roots {
        let Some(id) = ids.get(plan.name.as_str()) else {
            continue;
        };
        let family_blocked =
            view.plans.iter().any(|p| !p.blocked.is_empty() && root_of(p, &view.plans).name == plan.name);
        let family_started =
            view.plans.iter().any(|p| started.contains(&p.name) && root_of(p, &view.plans).name == plan.name);
        let status = if plan.complete {
            PlanStatus::Done
        } else if family_blocked {
            PlanStatus::Blocked
        } else if family_started {
            PlanStatus::InProgress
        } else {
            PlanStatus::Proposed
        };
        nodes.push(node(id.clone(), PlanNodeKind::Task, &plan.title, status, Some(plan.name.clone())));
        children.insert(id.as_str().to_owned(), (*plan).clone());
    }
    let shipped = if view.status == ReleaseStatus::Shipped { PlanStatus::Done } else { PlanStatus::Proposed };
    nodes.push(node(complete.clone(), PlanNodeKind::Complete, "Ship", shipped, None));

    let mut edges = Vec::new();
    for need in &view.release.needs {
        if let (Some(from), Some(to)) = (ids.get(need.needs.as_str()), ids.get(need.plan.as_str())) {
            edges.push(PlanEdge { from: from.clone(), to: to.clone(), option: None });
        }
    }
    for plan in &roots {
        let Some(id) = ids.get(plan.name.as_str()) else {
            continue;
        };
        if !edges.iter().any(|e| &e.to == id) {
            edges.push(PlanEdge { from: start.clone(), to: id.clone(), option: None });
        }
        if !edges.iter().any(|e| &e.from == id) {
            edges.push(PlanEdge { from: id.clone(), to: complete.clone(), option: None });
        }
    }
    if ids.is_empty() {
        edges.push(PlanEdge { from: start, to: complete, option: None });
    }
    let plan = Plan {
        name: view.release.name.clone(),
        title: view.release.title.clone(),
        description: String::new(),
        nodes,
        edges,
        release: None,
        messages: Vec::new(),
        agent_read: 0,
    };
    (plan, Nesting::with_children(children))
}

/// A graph with no plans, for the case a fixed id fails to build.
fn empty_plan(view: &ReleaseView) -> Plan {
    Plan {
        name: view.release.name.clone(),
        title: view.release.title.clone(),
        description: String::new(),
        nodes: Vec::new(),
        edges: Vec::new(),
        release: None,
        messages: Vec::new(),
        agent_read: 0,
    }
}

#[cfg(test)]
mod tests {
    use cel_app::{BlockedNode, PlanSummary};
    use cel_core::{Release, ReleaseOp};

    use super::*;

    const HOSTILE: &str = r#"<script>alert(1)</script> "q" 'a' & <img src=x onerror=1>"#;

    fn plan(name: &str, done: usize, total: usize) -> PlanSummary {
        PlanSummary {
            name: name.to_owned(),
            title: name.to_owned(),
            done,
            total,
            parent: None,
            complete: total > 0 && done == total,
            blocked: Vec::new(),
            unread: 0,
            release: Some("r".to_owned()),
        }
    }

    fn view(status: ReleaseStatus, plans: Vec<PlanSummary>, needs: &[(&str, &str)]) -> ReleaseView {
        let ops: Vec<ReleaseOp> = needs
            .iter()
            .map(|(plan, needs)| ReleaseOp::AddNeed { plan: (*plan).to_owned(), needs: (*needs).to_owned() })
            .collect();
        let release = Release::new("r", "Release r").and_then(|r| r.apply(&ops)).expect("release");
        let (done, total) = plans.iter().fold((0, 0), |(d, t), p| (d + p.done, t + p.total));
        ReleaseView { release, status, plans, done, total }
    }

    fn position(html: &str, needle: &str) -> usize {
        html.find(needle).unwrap_or_else(|| panic!("{needle} not in {html}"))
    }

    #[test]
    fn test_status_badges() {
        let cases = [
            (ReleaseStatus::Planned, r#"<span class="badge">planned</span>"#),
            (ReleaseStatus::InProgress, r#"<span class="badge in-progress">in progress</span>"#),
            (ReleaseStatus::Ready, r#"<span class="badge ready">ready to ship</span>"#),
            (ReleaseStatus::Shipped, r#"<span class="badge done">shipped</span>"#),
        ];
        for (status, want) in cases {
            assert_eq!(status_badge(status), want);
        }
    }

    #[test]
    fn test_strip_orders_plans_by_what_they_need() {
        let plans = vec![plan("a", 0, 1), plan("b", 0, 1), plan("c", 0, 1), plan("d", 0, 1)];
        let html = strip(&Base::root(), &view(ReleaseStatus::Planned, plans, &[("c", "b"), ("b", "a")]));
        let order: Vec<usize> =
            ["a", "d", "b", "c"].iter().map(|n| position(&html, &format!("/plans/{n}\""))).collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]), "a, d, b, c: {html}");
        assert!(html.contains(r#"title="after b""#) && html.contains(r#"title="after a""#));
    }

    #[test]
    fn test_strip_marks_blocked_and_complete_plans() {
        let mut waiting = plan("w", 0, 1);
        waiting.blocked =
            vec![BlockedNode { node: PlanNodeId::new("n").expect("id"), title: "N".into(), question: "q".into() }];
        let html = strip(&Base::root(), &view(ReleaseStatus::InProgress, vec![waiting, plan("d", 1, 1)], &[]));
        assert!(html.contains(r#"class="seg blocked""#) && html.contains("1 waiting"), "{html}");
        assert!(html.contains(r#"class="seg done""#));
        assert!(strip(&Base::root(), &view(ReleaseStatus::Planned, Vec::new(), &[])).contains("No plans yet"));
    }

    #[test]
    fn test_board_filters_and_shows_unassigned_plans() {
        let active = view(ReleaseStatus::InProgress, vec![plan("a", 0, 1)], &[]);
        let mut shipped = view(ReleaseStatus::Shipped, vec![plan("z", 1, 1)], &[]);
        shipped.release.title = "Gone out".to_owned();
        let mut loose = plan("loose", 0, 1);
        loose.release = None;
        let (views, plans) = ([active, shipped], [loose]);

        let default = board_fragment(&Base::root(), &views, &plans, ReleaseFilter::default());
        assert!(default.contains("Release r") && !default.contains("Gone out") && default.contains("Unassigned plans"));
        let only_shipped = board_fragment(&Base::root(), &views, &plans, ReleaseFilter::Shipped);
        assert!(only_shipped.contains("Gone out") && !only_shipped.contains("Release r"));
        assert!(!only_shipped.contains("Unassigned plans"));
        let all = board_fragment(&Base::root(), &views, &plans, ReleaseFilter::All);
        assert!(all.contains("Gone out") && all.contains("Release r"));
        assert!(board_fragment(&Base::root(), &[], &[], ReleaseFilter::All).contains("No releases yet"));
    }

    #[test]
    fn test_board_lists_blockers_across_releases_first() {
        let mut waiting = plan("w", 0, 1);
        waiting.blocked =
            vec![BlockedNode { node: PlanNodeId::new("n").expect("id"), title: "N".into(), question: HOSTILE.into() }];
        let html = board_fragment(
            &Base::root(),
            &[view(ReleaseStatus::InProgress, vec![waiting.clone()], &[])],
            &[waiting],
            ReleaseFilter::All,
        );
        assert!(position(&html, "Waiting on you") < position(&html, "release-cards"));
        assert!(!html.contains("<script>alert") && !html.contains("<img"));
        assert!(html.contains("1 waiting on you"));
    }

    #[test]
    fn test_release_page_escapes_every_piece_of_release_text() {
        let mut waiting = plan(HOSTILE, 0, 1);
        waiting.title = HOSTILE.to_owned();
        waiting.blocked = vec![BlockedNode {
            node: PlanNodeId::new("n").expect("id"),
            title: HOSTILE.into(),
            question: HOSTILE.into(),
        }];
        let mut hostile = view(ReleaseStatus::InProgress, vec![waiting], &[]);
        hostile.release.title = HOSTILE.to_owned();
        hostile.release.description = HOSTILE.to_owned();
        hostile.release.layer = Some(HOSTILE.to_owned());
        for html in [
            release_fragment(&Base::root(), &hostile, &BTreeSet::new()),
            board_fragment(&Base::root(), &[hostile], &[], ReleaseFilter::All),
        ] {
            assert!(!html.contains("<script>alert") && !html.contains("<img"), "{html}");
        }
    }

    #[test]
    fn test_ship_button_appears_only_when_ready() {
        let cases = [
            (ReleaseStatus::Planned, false),
            (ReleaseStatus::InProgress, false),
            (ReleaseStatus::Ready, true),
            (ReleaseStatus::Shipped, false),
        ];
        for (status, button) in cases {
            let html = release_fragment(&Base::root(), &view(status, vec![plan("a", 1, 1)], &[]), &BTreeSet::new());
            assert_eq!(html.contains(r#"id="ship-release""#), button, "{status}");
        }
        let ready =
            release_fragment(&Base::root(), &view(ReleaseStatus::Ready, vec![plan("a", 1, 1)], &[]), &BTreeSet::new());
        assert!(ready.contains("@post(&#39;/releases/r/ship&#39;)") && ready.contains("confirm("));
    }

    #[test]
    fn test_graph_wires_needs_between_start_and_complete_with_unique_node_ids() {
        let plans = vec![plan("a_b", 0, 1), plan("a-b", 1, 1), plan("start", 0, 1), plan("last", 0, 1)];
        let release = view(ReleaseStatus::InProgress, plans, &[("last", "a_b"), ("last", "a-b")]);
        let started = BTreeSet::from(["a_b".to_owned()]);
        let (graph, _) = graph(&release, &started);
        let ids: BTreeSet<&str> = graph.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids.len(), graph.nodes.len(), "every node id is unique: {ids:?}");
        assert!(ids.contains("p-start") && ids.contains("start") && ids.contains("complete"));
        let edge = |from: &str, to: &str| graph.edges.iter().any(|e| e.from.as_str() == from && e.to.as_str() == to);
        assert!(edge("start", "p-a-b") && edge("start", "p-a-b-2") && edge("start", "p-start"));
        assert!(edge("p-a-b", "p-last") && edge("p-a-b-2", "p-last"));
        assert!(edge("p-last", "complete") && edge("p-start", "complete") && !edge("start", "p-last"));
        let status = |id: &str| graph.nodes.iter().find(|n| n.id.as_str() == id).map(|n| n.status);
        assert_eq!(status("p-a-b-2"), Some(PlanStatus::InProgress), "a_b was started");
        assert_eq!(status("p-a-b"), Some(PlanStatus::Done), "a-b is complete");
        assert_eq!(status("p-last"), Some(PlanStatus::Proposed));
    }

    #[test]
    fn test_graph_without_plans_joins_start_to_complete() {
        let (graph, _) = graph(&view(ReleaseStatus::Planned, Vec::new(), &[]), &BTreeSet::new());
        assert_eq!(graph.nodes.len(), 2);
        assert_eq!(graph.edges.len(), 1);
    }

    /// Every absolute URL a page emits, whether in markup or in a Datastar action, starts with the
    /// project's base; only the server-wide routes are exempt.
    fn assert_urls_carry_base(html: &str, base: &Base) {
        const GLOBAL: [&str; 2] = ["/datastar.js", "/projects"];
        let markers = ["href=\"", "src=\"", "action=\"", "@get(&#39;", "@post(&#39;", "@delete(&#39;", "fetch(&#39;"];
        for marker in markers {
            for (at, _) in html.match_indices(marker) {
                let url = &html[at + marker.len()..];
                let global = GLOBAL.iter().any(|g| url.starts_with(g));
                if url.starts_with('/') && !url.starts_with(base.as_str()) && !global {
                    panic!("{marker}{} does not carry {}", &url[..url.len().min(60)], base.as_str());
                }
            }
        }
    }

    #[test]
    fn test_every_page_carries_the_project_base_in_every_absolute_url() {
        use cel_core::{LayerLink, Plan, PlanNodeId, PlanOp, PlanStatus};

        let base = Base::project("api");
        let id = |raw: &str| PlanNodeId::new(raw).expect("id");
        let ops = [
            PlanOp::AddNode { id: id("a"), title: "A".into(), notes: String::new() },
            PlanOp::RemoveEdge { from: id("start"), to: id("complete") },
            PlanOp::AddEdge { from: id("start"), to: id("a") },
            PlanOp::AddEdge { from: id("a"), to: id("complete") },
            PlanOp::AddNode { id: id("b"), title: "B".into(), notes: String::new() },
            PlanOp::AddDecision {
                id: id("d"),
                question: "Which?".into(),
                notes: String::new(),
                options: ["o1", "o2"]
                    .map(|o| cel_core::DecisionOption { id: id(o), label: o.into(), description: String::new() })
                    .to_vec(),
            },
            PlanOp::RemoveEdge { from: id("a"), to: id("complete") },
            PlanOp::AddEdge { from: id("a"), to: id("d") },
            PlanOp::AddBranch { decision: id("d"), option: id("o1"), to: id("b") },
            PlanOp::AddBranch { decision: id("d"), option: id("o2"), to: id("complete") },
            PlanOp::AddEdge { from: id("b"), to: id("complete") },
            PlanOp::Block { id: id("d"), question: "Which?".into() },
            PlanOp::LinkLayer {
                id: id("a"),
                link: Some(LayerLink { layer: "feat".into(), node: cel_core::Id::new("n").expect("node") }),
            },
            PlanOp::LinkPlan { id: id("a"), plan: Some("kid".into()) },
            PlanOp::SetStatus { id: id("a"), status: PlanStatus::InProgress },
            PlanOp::Block { id: id("a"), question: "which?".into() },
            PlanOp::SetRelease { release: Some("r".into()) },
        ];
        let plan_value = Plan::new("p", "P").and_then(|p| p.apply(&ops)).expect("plan");
        let mut kid = plan("kid", 1, 2);
        kid.parent = Some(cel_app::PlanParent { plan: "p".into(), node: id("a") });
        let mut waiting = plan("p", 0, 1);
        waiting.blocked = vec![BlockedNode { node: id("a"), title: "A".into(), question: "which?".into() }];
        let all = [waiting.clone(), kid.clone()];
        let nesting = Nesting::of("p", all.to_vec());
        let mut released = view(ReleaseStatus::Ready, all.to_vec(), &[]);
        released.release.layer = Some("feat".into());
        let shown = crate::plan_page::PlanView {
            plan: plan_value.clone(),
            nesting: Nesting::of("p", all.to_vec()),
            chat: crate::chat_panel::ChatView::default(),
        };
        let started = BTreeSet::new();
        let diagram = crate::page::page(&base, &[], &BTreeMap::new(), None, &[], &crate::page::Initial::default());
        let pages = [
            diagram.clone(),
            crate::plan_page::plan_page(&base, &shown, None),
            crate::plan_page::plan_live(&base, &shown),
            crate::plan_page::plan_fragment(&base, &plan_value, &nesting),
            crate::plan_page::deleted_fragment(&base),
            deleted_fragment(&base),
            crate::plan_page::plans_index_page(&base, &all, PlanFilter::All),
            board_page(&base, std::slice::from_ref(&released), &all, ReleaseFilter::All),
            release_page(&base, &released, &started),
            release_fragment(&base, &released, &started),
        ];
        for html in &pages {
            assert_urls_carry_base(html, &base);
        }
        assert!(pages[1].contains("@get(&#39;/p/api/plans/p/stream&#39;"), "{}", pages[1]);
        assert!(pages[8].contains("@post(&#39;/p/api/releases/r/ship&#39;"), "{}", pages[8]);
        assert!(pages[1].contains("@post(&#39;/p/api/plans/p/nodes/d/decide/o1&#39;"), "{}", pages[1]);
        assert!(diagram.contains("&#39;/p/api/node/&#39;") || diagram.contains("'/p/api/node/'"));
        let root = Base::root();
        let at_root = release_page(&root, &released, &started);
        assert_urls_carry_base(&at_root, &root);
        assert!(!at_root.contains("/p/"));
    }
}
