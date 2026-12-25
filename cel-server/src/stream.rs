//! Turns app events into the smallest Datastar patch sets.
//!
//! Every connection remembers the fragments it last sent, keyed by DOM id. On each event the
//! diagram is recomputed and `patches` diffs old against new: changed ids are morphed, new ids
//! appended to their group, gone ids removed. SVG content always carries the SVG namespace,
//! otherwise the browser would create HTML elements.

use cel_app::{AppChange, AppEvent, Error as AppError};
use datastar::consts::{ElementPatchMode, Namespace};
use datastar::prelude::{PatchElements, PatchSignals};
use serde_json::json;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;

use axum::response::sse::Event;

use crate::badge::StoreBadge;
use crate::error::Error;
use crate::impact::ImpactState;
use crate::plan_page;
use crate::release_page;
use crate::render::Fragments;
use crate::server::{AreaColours, CodebaseBranches, ServerState, View, WorktreeMarks};

fn svg(elements: String) -> PatchElements {
    PatchElements::new(elements).namespace(Namespace::Svg)
}

fn append(selector: &str, elements: String) -> PatchElements {
    svg(elements).selector(selector).mode(ElementPatchMode::Append)
}

/// Everything a client needs from nothing: the style block, the extent, the selection ring, every group,
/// wholesale. Morphing by id makes it safe to send over a view the client already holds.
pub fn snapshot(fragments: &Fragments) -> Vec<PatchElements> {
    let mut out = vec![svg(fragments.style.clone()), svg(fragments.extent.clone()), svg(fragments.selection.clone())];
    out.extend(fragments.group_elements().into_iter().map(svg));
    out.push(PatchElements::new(fragments.problems.clone()));
    out.push(PatchElements::new(fragments.sidebar.clone()));
    out.push(PatchElements::new(fragments.banner.clone()));
    out.push(PatchElements::new(fragments.impact.clone()));
    out
}

/// What turns a client holding `prev` into one holding `next`; empty when nothing changed.
pub fn patches(prev: &Fragments, next: &Fragments) -> Vec<PatchElements> {
    let mut out = Vec::new();
    for (before, after) in
        [(&prev.style, &next.style), (&prev.extent, &next.extent), (&prev.selection, &next.selection)]
    {
        if before != after {
            out.push(svg(after.clone()));
        }
    }
    for (before, after) in [
        (&prev.problems, &next.problems),
        (&prev.sidebar, &next.sidebar),
        (&prev.banner, &next.banner),
        (&prev.impact, &next.impact),
    ] {
        if before != after {
            out.push(PatchElements::new(after.clone()));
        }
    }
    let groups: Vec<_> =
        prev.groups().into_iter().zip(next.groups()).map(|((id, before), (_, after))| (id, before, after)).collect();
    for (id, before, after) in &groups {
        let added: String =
            after.iter().filter(|(dom, _)| !before.contains_key(*dom)).map(|(_, html)| html.as_str()).collect();
        if !added.is_empty() {
            out.push(append(&format!("#{id}"), added));
        }
    }
    let changed: String = groups
        .iter()
        .flat_map(|(_, before, after)| {
            after.iter().filter(move |(dom, html)| before.get(*dom).is_some_and(|old| old != *html))
        })
        .map(|(_, html)| html.as_str())
        .collect();
    if !changed.is_empty() {
        out.push(svg(changed));
    }
    for (_, before, after) in &groups {
        out.extend(
            before
                .keys()
                .filter(|dom| !after.contains_key(*dom))
                .map(|dom| PatchElements::new_remove(format!("#{dom}"))),
        );
    }
    out
}

/// Follows the plan `name`: sends its canvas and chat, then both again whenever the plan changes.
/// The page morphs each part by id, so a repeat is harmless and a lagged receiver just resends.
/// Ends when the client leaves, the server shuts down, or the plan is deleted (after saying so).
pub(crate) async fn run_plan(
    state: ServerState,
    name: String,
    mut events: broadcast::Receiver<AppEvent>,
    first: String,
    tx: mpsc::Sender<Event>,
) {
    let mut html = first;
    loop {
        if send_all(&state, &tx, to_events(vec![PatchElements::new(html)])).await.is_some() {
            return;
        }
        loop {
            let relevant = tokio::select! {
                () = state.shutdown().cancelled() => return,
                received = events.recv() => match received {
                    // Any plan: a child's progress shows on this plan's canvas, and a re-render is idempotent.
                    Ok(event) => matches!(&event.change, AppChange::PlanChanged { .. }),
                    Err(RecvError::Lagged(_)) => true,
                    Err(RecvError::Closed) => return,
                },
            };
            if relevant {
                break;
            }
        }
        html = match state.plan_view(name.clone()).await {
            Ok(view) => plan_page::plan_live(state.base(), &view),
            Err(Error::App(AppError::UnknownPlan(_))) => {
                // The stream ends either way, so a client that left needs no further handling.
                let _ = send_all(
                    &state,
                    &tx,
                    to_events(vec![
                        PatchElements::new(plan_page::deleted_fragment(state.base())),
                        PatchElements::new_remove("#plan-tabs"),
                        PatchElements::new_remove("#plan-chat"),
                    ]),
                )
                .await;
                return;
            }
            Err(error) => {
                tracing::error!(%error, plan = name, "could not re-read a plan; ending its stream");
                return;
            }
        };
    }
}

/// What a following stream sends next.
pub(crate) enum Next {
    Show(String),
    /// The last thing to say: the thing followed is gone, so the stream ends after it.
    Last(String),
}

/// Sends `first`, then whatever `render` makes of `context` each time `relevant` says an event
/// changed what is shown, until the client leaves, `shutdown` is cancelled or `render` says it is
/// done. Pages morph by id, so a repeat is harmless and a lagged receiver just resends.
pub(crate) async fn follow<C, E, F, Fut>(
    context: C,
    shutdown: CancellationToken,
    mut events: broadcast::Receiver<E>,
    first: String,
    tx: mpsc::Sender<Event>,
    relevant: fn(&E) -> bool,
    render: F,
) where
    C: Clone,
    E: Clone,
    F: Fn(C) -> Fut,
    Fut: std::future::Future<Output = Result<Next, Error>>,
{
    let mut html = first;
    loop {
        if send_until(&shutdown, &tx, to_events(vec![PatchElements::new(html)])).await.is_some() {
            return;
        }
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                received = events.recv() => match received {
                    Ok(event) if relevant(&event) => break,
                    Ok(_) => {}
                    Err(RecvError::Lagged(_)) => break,
                    Err(RecvError::Closed) => return,
                },
            }
        }
        html = match render(context.clone()).await {
            Ok(Next::Show(html)) => html,
            Ok(Next::Last(html)) => {
                // The stream ends either way, so a client that left needs no further handling.
                let _ = send_until(&shutdown, &tx, to_events(vec![PatchElements::new(html)])).await;
                return;
            }
            Err(error) => {
                tracing::error!(%error, "could not re-read what a page follows; ending its stream");
                return;
            }
        };
    }
}

fn plan_or_release_changed(event: &AppEvent) -> bool {
    matches!(event.change, AppChange::PlanChanged { .. } | AppChange::ReleaseChanged { .. })
}

/// The follow-up of the plans list: sends the list again each time any plan changes.
pub(crate) async fn run_plans_index(
    state: ServerState,
    filter: plan_page::PlanFilter,
    events: broadcast::Receiver<AppEvent>,
    first: String,
    tx: mpsc::Sender<Event>,
) {
    let relevant = |event: &AppEvent| matches!(event.change, AppChange::PlanChanged { .. });
    follow(state.clone(), state.shutdown().clone(), events, first, tx, relevant, move |state| async move {
        Ok(Next::Show(plan_page::plans_index_fragment(state.base(), &state.plan_summaries().await?, filter)))
    })
    .await;
}

/// The follow-up of the release board: sends it again each time a plan or a release changes.
pub(crate) async fn run_board(
    state: ServerState,
    filter: release_page::ReleaseFilter,
    events: broadcast::Receiver<AppEvent>,
    first: String,
    tx: mpsc::Sender<Event>,
) {
    follow(
        state.clone(),
        state.shutdown().clone(),
        events,
        first,
        tx,
        plan_or_release_changed,
        move |state| async move {
            let (views, plans) = state.release_board().await?;
            Ok(Next::Show(release_page::board_fragment(state.base(), &views, &plans, filter)))
        },
    )
    .await;
}

/// The follow-up of one release page; ends, after saying so, when the release is deleted.
pub(crate) async fn run_release(
    state: ServerState,
    name: String,
    events: broadcast::Receiver<AppEvent>,
    first: String,
    tx: mpsc::Sender<Event>,
) {
    follow(state.clone(), state.shutdown().clone(), events, first, tx, plan_or_release_changed, move |state| {
        let name = name.clone();
        async move {
            match state.release_view(name).await {
                Ok((view, started)) => Ok(Next::Show(release_page::release_fragment(state.base(), &view, &started))),
                Err(Error::App(AppError::UnknownRelease(_))) => {
                    Ok(Next::Last(release_page::deleted_fragment(state.base())))
                }
                Err(error) => Err(error),
            }
        }
    })
    .await;
}

/// Why the stream task ended; only used for the log line.
#[derive(Debug, PartialEq, Eq)]
enum Stop {
    ClientGone,
    Shutdown,
    AppClosed,
    ViewFailed,
}

/// The signal patch that moves the page to a view that renders: no focus, no selection, and only
/// the requested layers that exist, each once. It always differs from the request that failed, so the page's
/// stream effect re-runs instead of retrying the same bad request.
pub(crate) fn view_reset_event(state: &ServerState, requested_layers: &[String]) -> Result<Event, AppError> {
    let kept = state.known_layers(requested_layers)?;
    Ok(PatchSignals::new(json!({"focus": "", "layers": kept, "selected": ""}).to_string()).write_as_axum_sse_event())
}

/// Sends `events` in order. Returns why it stopped early: the client left or the server is shutting down.
async fn send_all(state: &ServerState, tx: &mpsc::Sender<Event>, events: Vec<Event>) -> Option<Stop> {
    send_until(state.shutdown(), tx, events).await
}

/// `send_all` for a stream that is not tied to one project's state.
async fn send_until(shutdown: &CancellationToken, tx: &mpsc::Sender<Event>, events: Vec<Event>) -> Option<Stop> {
    for event in events {
        tokio::select! {
            sent = tx.send(event) => if sent.is_err() { return Some(Stop::ClientGone); },
            () = shutdown.cancelled() => return Some(Stop::Shutdown),
        }
    }
    None
}

fn to_events(patches: Vec<PatchElements>) -> Vec<Event> {
    patches.iter().map(PatchElements::write_as_axum_sse_event).collect()
}

/// What a burst of app events amounted to.
#[derive(Debug, PartialEq, Eq)]
struct Drained {
    /// Events were lost to lag along the way.
    lagged: bool,
    /// Any event was queued.
    any: bool,
}

/// Consumes every event already queued so a burst costs one render.
fn drain_pending(events: &mut broadcast::Receiver<AppEvent>) -> Result<Drained, Stop> {
    let mut drained = Drained { lagged: false, any: false };
    loop {
        match events.try_recv() {
            Ok(_) => drained.any = true,
            Err(TryRecvError::Empty) => return Ok(drained),
            Err(TryRecvError::Lagged(missed)) => {
                tracing::warn!(missed, "stream lagged; resending everything");
                drained.lagged = true;
            }
            Err(TryRecvError::Closed) => return Err(Stop::AppClosed),
        }
    }
}

/// What woke a stream up.
enum Change {
    /// Only the store indicator moved: the diagram needs no render.
    BadgeOnly,
    /// The diagram may have changed. `resend` means events were lost and the client needs a snapshot.
    View { resend: bool },
}

/// The wake-ups that come from outside the app: the base manifest's area colours, the marks of
/// worktree layers, the store indicator and the code-change overlay.
pub(crate) struct Decorations {
    pub colours: watch::Receiver<AreaColours>,
    pub marks: watch::Receiver<WorktreeMarks>,
    pub badge: watch::Receiver<Option<StoreBadge>>,
    pub impact: watch::Receiver<ImpactState>,
    pub branches: watch::Receiver<CodebaseBranches>,
}

/// Waits for the next change of the app, the area colours, the worktree marks or the store
/// indicator, then coalesces whatever else is queued.
async fn wait_for_change(
    state: &ServerState,
    tx: &mpsc::Sender<Event>,
    events: &mut broadcast::Receiver<AppEvent>,
    decorations: &mut Decorations,
) -> Result<Change, Stop> {
    let (lagged, badge_woke) = tokio::select! {
        received = events.recv() => match received {
            Ok(_) => (false, false),
            Err(RecvError::Lagged(missed)) => {
                tracing::warn!(missed, "stream lagged; resending everything");
                (true, false)
            }
            Err(RecvError::Closed) => return Err(Stop::AppClosed),
        },
        // Colours change outside the app (the base manifest), so they get their own wake-up.
        changed = decorations.colours.changed() => match changed {
            Ok(()) => (false, false),
            Err(_) => return Err(Stop::AppClosed),
        },
        // So do the worktree marks (an activity pulse ends on its own).
        changed = decorations.marks.changed() => match changed {
            Ok(()) => (false, false),
            Err(_) => return Err(Stop::AppClosed),
        },
        // So does the code-change overlay, which follows what a viewer asked for.
        changed = decorations.impact.changed() => match changed {
            Ok(()) => (false, false),
            Err(_) => return Err(Stop::AppClosed),
        },
        // So do the branches of the codebases, which a layer may be linked to.
        changed = decorations.branches.changed() => match changed {
            Ok(()) => (false, false),
            Err(_) => return Err(Stop::AppClosed),
        },
        // So does the store indicator, which follows the store's remote, not the model.
        changed = decorations.badge.changed() => match changed {
            Ok(()) => (false, true),
            Err(_) => return Err(Stop::AppClosed),
        },
        () = tx.closed() => return Err(Stop::ClientGone),
        () = state.shutdown().cancelled() => return Err(Stop::Shutdown),
    };
    let drained = drain_pending(events)?;
    let resend = drained.lagged || lagged;
    // A closed channel is reported by the next wait; here it only means "do not skip the render".
    let decorated = decorations.colours.has_changed().unwrap_or(true)
        || decorations.marks.has_changed().unwrap_or(true)
        || decorations.impact.has_changed().unwrap_or(true)
        || decorations.branches.has_changed().unwrap_or(true);
    if badge_woke && !drained.any && !resend && !decorated {
        return Ok(Change::BadgeOnly);
    }
    Ok(Change::View { resend })
}

/// One connection's life: snapshot, then a patch set per burst of app events, until the client
/// leaves, the server shuts down, or the app's event channel closes. Lagging behind the channel
/// resends a snapshot, since events were lost and the diff base can no longer be trusted to be
/// the client's.
pub(crate) async fn run(
    state: ServerState,
    view: View,
    mut events: broadcast::Receiver<AppEvent>,
    mut decorations: Decorations,
    first: Fragments,
    tx: mpsc::Sender<Event>,
) {
    match drive(&state, &view, &mut events, &mut decorations, first, &tx).await {
        Stop::ClientGone | Stop::Shutdown => tracing::debug!("stream closed"),
        Stop::AppClosed => tracing::warn!("app event channel closed; ending stream"),
        Stop::ViewFailed => tracing::warn!("view no longer renders; ending stream"),
    }
}

async fn drive(
    state: &ServerState,
    view: &View,
    events: &mut broadcast::Receiver<AppEvent>,
    decorations: &mut Decorations,
    first: Fragments,
    tx: &mpsc::Sender<Event>,
) -> Stop {
    let mut panel = match state.layers_panel() {
        Ok(panel) => panel,
        Err(error) => {
            tracing::error!(%error, "could not list layers");
            return Stop::ViewFailed;
        }
    };
    let mut shown = decorations.badge.borrow_and_update().clone();
    let mut initial = to_events(snapshot(&first));
    initial.push(PatchElements::new(panel.clone()).write_as_axum_sse_event());
    initial.extend(shown.iter().map(|shown| PatchElements::new(shown.html(state.base())).write_as_axum_sse_event()));
    if let Some(stop) = send_all(state, tx, initial).await {
        return stop;
    }
    let mut prev = first;
    loop {
        let resend = match wait_for_change(state, tx, events, decorations).await {
            Ok(Change::View { resend }) => resend,
            Ok(Change::BadgeOnly) => {
                let fresh = decorations.badge.borrow_and_update().clone();
                if fresh != shown {
                    let patch: Vec<Event> = fresh
                        .iter()
                        .map(|fresh| PatchElements::new(fresh.html(state.base())).write_as_axum_sse_event())
                        .collect();
                    if let Some(stop) = send_all(state, tx, patch).await {
                        return stop;
                    }
                    shown = fresh;
                }
                continue;
            }
            Err(stop) => return stop,
        };
        let next = match state.render_view_blocking(view).await {
            Ok(next) => next,
            Err(error) => {
                if error.is_bad_view() {
                    // The page must leave the vanished view; the reset re-opens the stream at one that renders.
                    match view_reset_event(state, &view.layers) {
                        // Best effort: if the client is already gone there is nobody to tell.
                        Ok(reset) => {
                            // The stream ends either way, so a client that left needs no further handling.
                            let _ = send_all(state, tx, vec![reset]).await;
                        }
                        Err(reset_error) => tracing::error!(error = %reset_error, "could not build a view reset"),
                    }
                } else {
                    tracing::error!(%error, "could not render view");
                }
                return Stop::ViewFailed;
            }
        };
        let mut out = to_events(if resend { snapshot(&next) } else { patches(&prev, &next) });
        match state.layers_panel() {
            Ok(fresh) if fresh != panel => {
                out.push(PatchElements::new(fresh.clone()).write_as_axum_sse_event());
                panel = fresh;
            }
            Ok(_) => {}
            Err(error) => {
                tracing::error!(%error, "could not list layers");
                return Stop::ViewFailed;
            }
        }
        let fresh = decorations.badge.borrow_and_update().clone();
        if fresh != shown {
            out.extend(
                fresh.iter().map(|fresh| PatchElements::new(fresh.html(state.base())).write_as_axum_sse_event()),
            );
            shown = fresh;
        }
        prev = next;
        if let Some(stop) = send_all(state, tx, out).await {
            return stop;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn frags(style: &str, edges: &[(&str, &str)], nodes: &[(&str, &str)]) -> Fragments {
        let map = |items: &[(&str, &str)]| {
            items.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect::<BTreeMap<_, _>>()
        };
        Fragments {
            style: style.to_owned(),
            extent: "x".to_owned(),
            selection: String::new(),
            sidebar: String::new(),
            banner: String::new(),
            impact: String::new(),
            problems: String::new(),
            containers: BTreeMap::new(),
            edges: map(edges),
            nodes: map(nodes),
            notes: BTreeMap::new(),
        }
    }

    fn describe(patches: &[PatchElements]) -> Vec<String> {
        patches
            .iter()
            .map(|p| {
                format!("{:?} {} {}", p.mode, p.selector.as_deref().unwrap_or("-"), p.elements.as_deref().unwrap_or(""))
            })
            .collect()
    }

    #[test]
    fn test_patches_cases() {
        let base = frags(
            "s",
            &[("e-1", "<g id=\"e-1\">a</g>")],
            &[("n-a", "<g id=\"n-a\">1</g>"), ("n-b", "<g id=\"n-b\">1</g>")],
        );
        let cases: Vec<(&str, Fragments, Vec<&str>)> = vec![
            ("unchanged", base.clone(), vec![]),
            (
                "node added",
                frags(
                    "s",
                    &[("e-1", "<g id=\"e-1\">a</g>")],
                    &[("n-a", "<g id=\"n-a\">1</g>"), ("n-b", "<g id=\"n-b\">1</g>"), ("n-c", "<g id=\"n-c\">1</g>")],
                ),
                vec![r##"Append #nodes <g id="n-c">1</g>"##],
            ),
            (
                "edge added",
                frags(
                    "s",
                    &[("e-1", "<g id=\"e-1\">a</g>"), ("e-2", "<g id=\"e-2\">b</g>")],
                    &[("n-a", "<g id=\"n-a\">1</g>"), ("n-b", "<g id=\"n-b\">1</g>")],
                ),
                vec![r##"Append #edges <g id="e-2">b</g>"##],
            ),
            (
                "node modified",
                frags(
                    "s",
                    &[("e-1", "<g id=\"e-1\">a</g>")],
                    &[("n-a", "<g id=\"n-a\">2</g>"), ("n-b", "<g id=\"n-b\">1</g>")],
                ),
                vec![r#"Outer - <g id="n-a">2</g>"#],
            ),
            (
                "node and edge removed",
                frags("s", &[], &[("n-a", "<g id=\"n-a\">1</g>")]),
                vec!["Remove #e-1 ", "Remove #n-b "],
            ),
            ("selection changed", Fragments { selection: "sel".to_owned(), ..base.clone() }, vec!["Outer - sel"]),
            ("sidebar changed", Fragments { sidebar: "side".to_owned(), ..base.clone() }, vec!["Outer - side"]),
            ("banner changed", Fragments { banner: "words".to_owned(), ..base.clone() }, vec!["Outer - words"]),
            (
                "style changed",
                frags(
                    "t",
                    &[("e-1", "<g id=\"e-1\">a</g>")],
                    &[("n-a", "<g id=\"n-a\">1</g>"), ("n-b", "<g id=\"n-b\">1</g>")],
                ),
                vec!["Outer - t"],
            ),
        ];
        for (name, next, expected) in cases {
            let out = patches(&base, &next);
            assert_eq!(describe(&out), expected, "{name}");
        }
    }

    #[test]
    fn test_patches_banner_change_is_one_html_patch() {
        let prev = frags("s", &[], &[("n-a", "<g id=\"n-a\">1</g>")]);
        let next = Fragments { banner: "<div id=\"narration-banner\">hi</div>".to_owned(), ..prev.clone() };
        let out = patches(&prev, &next);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].namespace, Namespace::Html);
        assert_eq!(out[0].mode, ElementPatchMode::Outer);
        assert!(patches(&next, &next).is_empty());
    }

    #[test]
    fn test_patches_badge_change_morphs_only_the_touched_node() {
        let plain = r#"<g id="n-a">1</g>"#;
        let badged = r#"<g id="n-a">1<g class="badge badge-must"></g></g>"#;
        let other = r#"<g id="n-b">1</g>"#;
        let prev = frags("s", &[], &[("n-a", plain), ("n-b", other)]);
        let next = frags("s", &[], &[("n-a", badged), ("n-b", other)]);
        assert_eq!(describe(&patches(&prev, &next)), vec![format!("Outer - {badged}")]);
        assert_eq!(patches(&prev, &next)[0].namespace, Namespace::Svg);
    }

    #[test]
    fn test_patches_every_non_remove_patch_is_svg() {
        let prev = frags("s", &[("e-1", "x")], &[("n-a", "1"), ("n-b", "1")]);
        let next = frags("t", &[("e-2", "y")], &[("n-a", "2"), ("n-c", "1")]);
        let all: Vec<PatchElements> = patches(&prev, &next).into_iter().chain(snapshot(&next)).collect();
        assert!(all.len() > 4);
        for patch in all {
            // The rule-problems badge and the sidebar live outside the drawing, which is HTML.
            if patch.mode == ElementPatchMode::Remove || patch.namespace == Namespace::Html {
                continue;
            }
            assert_eq!(patch.namespace, Namespace::Svg, "{patch:?}");
        }
    }

    #[test]
    fn test_snapshot_sends_style_extent_selection_groups_and_sidebar_wholesale() {
        let next =
            frags("<style id=\"area-style\"></style>", &[("e-1", "<g id=\"e-1\"/>")], &[("n-a", "<g id=\"n-a\"/>")]);
        let out = describe(&snapshot(&next));
        assert_eq!(
            out.len(),
            11,
            "style, extent, selection, four groups, the header badge, the sidebar, the banner and the code changes"
        );
        assert!(out[3].ends_with(r#"<g id="containers"></g>"#), "{}", out[3]);
        assert!(out[4].ends_with(r#"<g id="edges"><g id="e-1"/></g>"#), "{}", out[4]);
        assert!(out[5].ends_with(r#"<g id="nodes"><g id="n-a"/></g>"#), "{}", out[5]);
    }

    use std::time::Duration;

    use cel_app::{AppChange, AppConfig};
    use cel_core::Op;

    use crate::config::StreamConfig;
    use crate::layout::LayoutConfig;
    use crate::testing::{app, id, node, wire_text};

    const WAIT: Duration = Duration::from_secs(5);

    fn state(app: std::sync::Arc<cel_app::LiveApp>) -> ServerState {
        ServerState::new(app, LayoutConfig::default(), StreamConfig::default()).expect("state")
    }

    fn base_set() -> AppEvent {
        AppEvent { layer: None, version: None, change: AppChange::BaseSet }
    }

    async fn texts_until(out: &mut mpsc::Receiver<Event>, done: impl Fn(&[String]) -> bool) -> Vec<String> {
        let mut seen = Vec::new();
        while !done(&seen) {
            let event = tokio::time::timeout(WAIT, out.recv()).await.expect("event in time").expect("stream open");
            seen.push(wire_text(vec![event]).await);
        }
        seen
    }

    fn count(seen: &[String], needle: &str) -> usize {
        seen.iter().filter(|text| text.contains(needle)).count()
    }

    #[tokio::test]
    async fn test_run_resends_snapshot_after_lag() {
        let state = state(app(AppConfig::default()));
        let view = View::new(None, vec![], true);
        let first = state.render_view_blocking(&view).await.expect("render");
        let (sender, events) = broadcast::channel(2);
        for _ in 0..5 {
            sender.send(base_set()).expect("receiver exists");
        }
        let (tx, mut out) = mpsc::channel(64);
        let task = tokio::spawn(run(state.clone(), view, events, state.decorations(), first, tx));
        let seen = texts_until(&mut out, |seen| count(seen, r#"<g id="nodes">"#) >= 2).await;
        assert_eq!(count(&seen, r#"<g id="edges">"#), 2, "the second snapshot is complete");
        state.shutdown_token().cancel();
        tokio::time::timeout(WAIT, task).await.expect("stops").expect("join");
    }

    #[tokio::test]
    async fn test_run_ends_when_the_event_channel_closes() {
        let state = state(app(AppConfig::default()));
        let view = View::new(None, vec![], true);
        let first = state.render_view_blocking(&view).await.expect("render");
        let (sender, events) = broadcast::channel::<AppEvent>(2);
        drop(sender);
        let (tx, mut out) = mpsc::channel(64);
        let task = tokio::spawn(run(state.clone(), view, events, state.decorations(), first, tx));
        tokio::time::timeout(WAIT, task).await.expect("stops without a shutdown").expect("join");
        let mut frames = 0;
        while out.recv().await.is_some() {
            frames += 1;
        }
        assert_eq!(frames, 12, "snapshot (11) and layers panel, then the stream closes");
    }

    #[tokio::test]
    async fn test_run_patches_the_store_indicator_when_it_changes() {
        use cel_app::{StoreStanding, SyncState};

        let state = state(app(AppConfig::default()));
        let badge =
            |sync| StoreBadge::new("sidecar", "", StoreStanding { sync: Some(sync), ..StoreStanding::default() }, None);
        state.set_store_badge(Some(badge(SyncState::InSync)));
        let view = View::new(None, vec![], true);
        let first = state.render_view_blocking(&view).await.expect("render");
        let (tx, mut out) = mpsc::channel(64);
        let task = tokio::spawn(run(state.clone(), view, state.app().subscribe(), state.decorations(), first, tx));
        let seen = texts_until(&mut out, |seen| count(seen, r#"id="store""#) >= 1).await;
        assert!(seen.last().expect("badge").contains("in sync"), "the first frames carry the indicator: {seen:?}");

        assert!(state.set_store_badge(Some(badge(SyncState::Behind))));
        let seen = texts_until(&mut out, |seen| count(seen, r#"id="store""#) >= 1).await;
        assert!(seen.last().expect("badge").contains("behind"), "{seen:?}");
        state.shutdown_token().cancel();
        tokio::time::timeout(WAIT, task).await.expect("stops").expect("join");
    }

    #[tokio::test]
    async fn test_run_resets_the_view_when_the_focus_vanishes() {
        let app = app(AppConfig::default());
        app.create_layer("rel").expect("layer");
        app.apply_ops("rel", &[Op::AddNode { node: node("x") }]).expect("add");
        let state = state(app.clone());
        let view = View::new(Some(id("x")), vec!["rel".to_owned(), "gone".to_owned()], true);
        let events = app.subscribe();
        let first =
            state.render_view_blocking(&View { layers: vec!["rel".to_owned()], ..view.clone() }).await.expect("render");
        let (tx, mut out) = mpsc::channel(64);
        let task = tokio::spawn(run(
            state.clone(),
            View { layers: vec!["rel".to_owned()], ..view },
            events,
            state.decorations(),
            first,
            tx,
        ));
        texts_until(&mut out, |seen| count(seen, r#"id="layers""#) >= 1).await;
        app.apply_ops("rel", &[Op::RemoveNode { id: id("x") }]).expect("remove");
        let seen = texts_until(&mut out, |seen| count(seen, "datastar-patch-signals") >= 1).await;
        let reset = seen.last().expect("reset");
        assert!(reset.contains(r#"signals {"focus":"","layers":["rel"],"selected":""}"#), "{reset}");
        tokio::time::timeout(WAIT, task).await.expect("stops").expect("join");
    }

    #[tokio::test]
    async fn test_view_reset_event_keeps_only_known_distinct_layers() {
        let app = app(AppConfig::default());
        app.create_layer("rel").expect("layer");
        let state = state(app);
        let requested = ["gone".to_owned(), "rel".to_owned(), "rel".to_owned()];
        let text = wire_text(vec![view_reset_event(&state, &requested).expect("event")]).await;
        assert!(text.contains(r#"signals {"focus":"","layers":["rel"],"selected":""}"#), "{text}");
    }

    #[test]
    fn test_drain_pending_consumes_the_burst() {
        let (sender, mut events) = broadcast::channel(8);
        for _ in 0..3 {
            sender.send(base_set()).expect("receiver exists");
        }
        assert_eq!(drain_pending(&mut events), Ok(Drained { lagged: false, any: true }));
        assert!(events.is_empty());
    }

    #[test]
    fn test_drain_pending_reports_lag_and_close() {
        let (sender, mut events) = broadcast::channel(2);
        for _ in 0..5 {
            sender.send(base_set()).expect("receiver exists");
        }
        assert_eq!(drain_pending(&mut events), Ok(Drained { lagged: true, any: true }));
        drop(sender);
        assert_eq!(drain_pending(&mut events), Err(Stop::AppClosed));
    }
}
