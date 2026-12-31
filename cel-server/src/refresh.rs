//! Repo mode's polling: one task keeps the app, and the area colours of the base manifest, in
//! step with the repository until shutdown.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cel_app::{LiveApp, RefreshReport, RepoWatcher, SystemClock};
use cel_core::Manifest;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::badge::StoreBadge;
use crate::error::Error;
use crate::render::area_slug;
use crate::server::ServerState;

/// The manifest's declared area colours by area slug; empty without a manifest (a legacy v0
/// base, or a default branch with no `.cel/`). When two areas share a slug the first
/// declaration wins; `shadowed_areas` names the others.
pub fn area_colours(manifest: Option<&Manifest>) -> BTreeMap<String, String> {
    let mut colours = BTreeMap::new();
    for area in manifest.iter().flat_map(|m| &m.vocabulary().areas) {
        colours.entry(area_slug(&area.name)).or_insert_with(|| area.color.clone());
    }
    colours
}

/// Declared areas whose slug an earlier area already took, so their colour is ignored.
fn shadowed_areas(manifest: Option<&Manifest>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let areas = manifest.iter().flat_map(|m| &m.vocabulary().areas);
    areas.filter(|a| !seen.insert(area_slug(&a.name))).map(|a| a.name.clone()).collect()
}

/// Installs the manifest's codebases and area colours in `state`, warning when two declared areas share a
/// slug. The warning repeats only when the colours change, not on every poll.
pub fn apply_manifest(state: &ServerState, manifest: Option<&Manifest>) {
    state.set_codebases(manifest.map_or(&[], Manifest::codebases));
    if state.set_area_colours(area_colours(manifest)) {
        for name in shadowed_areas(manifest) {
            tracing::warn!(area = %name, "area name collides with an earlier area after slugging; its colour is ignored");
        }
    }
}

/// Shows the watcher's store and how it stands in the page header.
pub fn publish_store_badge(state: &ServerState, watcher: &RepoWatcher<SystemClock>, home: Option<&Path>) {
    let store = watcher.store();
    let badge = StoreBadge::new(&store.backend().to_string(), store.location(), watcher.sync_status().clone(), home);
    state.set_store_badge(Some(badge));
}

/// Logs what a refresh did: changes at info, anything unusable at warn. Quiet when nothing happened.
pub fn log_report(report: &RefreshReport) {
    if report.base_changed || !report.added.is_empty() || !report.updated.is_empty() || !report.retired.is_empty() {
        tracing::info!(
            base_changed = report.base_changed,
            added = ?report.added,
            updated = ?report.updated,
            retired = ?report.retired,
            "repository refreshed"
        );
    }
    if !report.fast_forwarded.is_empty() {
        tracing::info!(fast_forwarded = ?report.fast_forwarded, "models brought in from the store's remote");
    }
    if !report.merged.is_empty() {
        tracing::info!(merged = ?report.merged, "models merged with the store's remote");
    }
    if !report.pushed.is_empty() {
        tracing::info!(pushed = ?report.pushed, "sent to the store's remote");
    }
    if !report.records_arrived.is_empty() {
        tracing::info!(layers = ?report.records_arrived, "layer records brought in from the store's remote");
    }
    if !report.pruned.is_empty() {
        tracing::info!(pruned = ?report.pruned, "layer records of deleted branches removed");
    }
    for (name, reason) in &report.skipped {
        tracing::warn!(layer = %name, %reason, "branch skipped");
    }
    for (name, reason) in &report.stale {
        tracing::warn!(layer = %name, %reason, "layer still diffed against the previous base");
    }
    for warning in &report.warnings {
        tracing::warn!(%warning, "repository warning");
    }
}

/// Ticks the watcher every `period`, and at once when `ServerState::look_now` asks, until `shutdown`
/// is cancelled (see `RepoWatcher::tick`), and after each tick hands the worktree marks to `state`, so an activity pulse ends on time. A
/// failed refresh leaves the app as it was and is retried on the next tick. Each tick shells out
/// to git or stats the file system, so it runs on a blocking thread; the watcher moves there and
/// back. Cancelling `shutdown` while a refresh is in flight trips the watcher's cancel handle,
/// which kills the git command it is running (a fetch stuck on a slow remote, say) and stops it
/// starting more, so the refresh ends within moments instead of at its fetch deadline.
/// A watcher that syncs its store by itself is given `RepoWatcher::final_push_timeout` first, to
/// finish that refresh and send what waits; past it the refresh is abandoned.
///
/// Fails when a refresh panics: the watcher is lost with it, and a server that kept serving a
/// frozen model would look healthy.
pub async fn poll(
    app: Arc<LiveApp>,
    mut watcher: RepoWatcher<SystemClock>,
    state: ServerState,
    period: Duration,
    home: Option<PathBuf>,
    shutdown: CancellationToken,
) -> Result<(), Error> {
    let cancel = watcher.cancel_handle();
    // The first refresh already ran at startup, so the first tick is one period away.
    let mut ticker = tokio::time::interval_at(Instant::now() + period, period);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let grace = watcher.final_push_timeout();
    let mut deadline = None;
    let mut looks = state.looks();
    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => {
                if let Some(grace) = grace {
                    push_before_exit(watcher, deadline.unwrap_or_else(|| Instant::now() + grace)).await;
                }
                return Ok(());
            }
            // It cannot close: `state` holds the sender.
            Ok(()) = looks.changed() => watcher.look_now(),
            _ = ticker.tick() => {}
        }
        let refreshed = {
            let app = app.clone();
            let mut refreshing = tokio::task::spawn_blocking(move || {
                let result = watcher.tick(&app);
                (watcher, result)
            });
            tokio::select! {
                done = &mut refreshing => done,
                () = shutdown.cancelled() => match grace {
                    Some(grace) => {
                        let until = *deadline.insert(Instant::now() + grace);
                        match tokio::time::timeout_at(until, refreshing).await {
                            Ok(done) => done,
                            Err(_) => {
                                cancel.cancel();
                                warn_unsent();
                                return Ok(());
                            }
                        }
                    }
                    None => {
                        cancel.cancel();
                        refreshing.await
                    }
                }
            }
        };
        let result = match refreshed {
            Ok((returned, result)) => {
                watcher = returned;
                result
            }
            Err(error) => return Err(Error::RefreshTask(error)),
        };
        match result {
            Ok(Some(report)) => {
                apply_manifest(&state, watcher.manifest());
                state.set_describes(watcher.describes());
                publish_store_badge(&state, &watcher, home.as_deref());
                log_report(&report);
            }
            Ok(None) => {}
            Err(error) => tracing::error!(%error, "repository refresh failed; keeping the previous state"),
        }
        state.set_worktree_marks(watcher.worktree_marks());
        state.set_origin(watcher.origin());
    }
}

/// Sends what the watcher still has to send, until `deadline`. What is not sent stays in the local
/// store, where the next start finds it.
async fn push_before_exit(mut watcher: RepoWatcher<SystemClock>, deadline: Instant) {
    match tokio::time::timeout_at(deadline, tokio::task::spawn_blocking(move || watcher.push_unsent())).await {
        Ok(Ok(Some(report))) => log_report(&report),
        Ok(Ok(None)) => {}
        Ok(Err(error)) => {
            tracing::error!(%error, "sending the last changes failed; they are sent after the next start")
        }
        Err(_) => warn_unsent(),
    }
}

fn warn_unsent() {
    tracing::warn!("the last changes were not sent in time; they are sent after the next start");
}

#[cfg(test)]
mod tests {
    use cel_core::{AreaDef, Conventions, ExtractSettings, Project, Vocabulary};

    use super::*;

    #[test]
    fn test_area_colours_cases() {
        let manifest = |areas: &[(&str, &str)]| {
            let vocabulary = Vocabulary {
                areas: areas
                    .iter()
                    .map(|(name, color)| AreaDef {
                        name: (*name).to_owned(),
                        color: (*color).to_owned(),
                        description: String::new(),
                    })
                    .collect(),
                ..Vocabulary::default()
            };
            let project = Project { name: "p".to_owned(), description: String::new(), default_branch: None };
            Manifest::new(project, vocabulary, Conventions::default(), ExtractSettings::default()).expect("manifest")
        };
        assert!(area_colours(None).is_empty(), "no manifest");
        let colliding = manifest(&[("a-b", "#111111"), ("a--b", "#222222")]);
        assert_eq!(area_colours(Some(&colliding)), BTreeMap::from([("a-b".to_owned(), "#111111".to_owned())]));
        assert_eq!(shadowed_areas(Some(&colliding)), ["a--b"]);
        assert!(shadowed_areas(None).is_empty());
        let cases: [(&str, &[(&str, &str)]); 2] =
            [("no areas", &[]), ("areas", &[("core", "#112233"), ("edge", "#aabbcc")])];
        for (name, areas) in cases {
            let expected: BTreeMap<String, String> =
                areas.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
            assert_eq!(area_colours(Some(&manifest(areas))), expected, "{name}");
        }
    }
}
