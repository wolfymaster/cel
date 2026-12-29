//! Keeps the code of a project's codebases current. Each repository has a task of its own, so one
//! that is slow, or cannot be reached, holds up neither the others nor the project.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use cel_app::{CodebaseCheckouts, CodebaseState};
use cel_core::Codebase;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::server::ServerState;

/// Longest time between two looks at a repository: how soon a failed clone is tried again, and
/// how late a commit shows that someone else fetched.
const LOOK_INTERVAL: Duration = Duration::from_secs(60);
/// Repositories of one project cloned or fetched at the same time.
const MAX_AT_ONCE: usize = 4;

/// Clones the codebases the base manifest lists, fetches them every `fetch_interval` (`None`:
/// never) and whenever `ServerState::look_now` asks, and keeps how they stand in `state`, until
/// `shutdown`. Starts over when the list changes.
pub(crate) async fn follow(
    checkouts: CodebaseCheckouts,
    state: ServerState,
    fetch_interval: Option<Duration>,
    shutdown: CancellationToken,
) {
    let mut listed = state.codebases();
    loop {
        let codebases = listed.borrow_and_update().clone();
        state.update_codebase_states(|states| {
            *states = codebases.iter().map(|codebase| (codebase.name.clone(), CodebaseState::Pending)).collect();
        });
        let mut repositories: BTreeMap<String, Vec<Codebase>> = BTreeMap::new();
        for codebase in codebases {
            repositories.entry(codebase.repo.clone()).or_default().push(codebase);
        }
        let checkouts = checkouts.restarted();
        let round = shutdown.child_token();
        let at_once = Arc::new(Semaphore::new(MAX_AT_ONCE));
        let mut tasks = JoinSet::new();
        for (url, codebases) in repositories {
            tasks.spawn(follow_repository(
                checkouts.clone(),
                url,
                codebases.into(),
                state.clone(),
                fetch_interval,
                Arc::clone(&at_once),
                round.clone(),
            ));
        }
        tokio::select! {
            () = shutdown.cancelled() => {}
            // It cannot close: `state` holds the sender.
            Ok(()) = listed.changed() => {}
        }
        round.cancel();
        checkouts.cancel();
        while tasks.join_next().await.is_some() {}
        if shutdown.is_cancelled() {
            return;
        }
    }
}

async fn follow_repository(
    checkouts: CodebaseCheckouts,
    url: String,
    codebases: Arc<[Codebase]>,
    state: ServerState,
    fetch_interval: Option<Duration>,
    at_once: Arc<Semaphore>,
    round: CancellationToken,
) {
    let mut fetched_at: Option<Instant> = None;
    let mut describes = state.describes();
    let mut looks = state.looks();
    let mut asked = false;
    loop {
        let fetch = asked
            || fetch_interval.is_some_and(|interval| fetched_at.is_none_or(|fetched| fetched.elapsed() >= interval));
        let looked = {
            let _turn = tokio::select! {
                () = round.cancelled() => return,
                turn = at_once.acquire() => turn,
            };
            let (checkouts, url, codebases) = (checkouts.clone(), url.clone(), Arc::clone(&codebases));
            let describes = describes.borrow_and_update().clone();
            tokio::task::spawn_blocking(move || checkouts.look(&url, &codebases, &describes, fetch)).await
        };
        if round.is_cancelled() {
            return;
        }
        asked = false;
        if fetch {
            fetched_at = Some(Instant::now());
        }
        let states = looked.unwrap_or_else(|e| {
            vec![CodebaseState::Unavailable { problem: format!("reading it failed: {e}") }; codebases.len()]
        });
        for (codebase, now) in codebases.iter().zip(states) {
            let problem = now.problem().map(str::to_owned);
            let changed = state.update_codebase_states(|states| {
                states.insert(codebase.name.clone(), now);
            });
            if let (true, Some(problem)) = (changed, problem) {
                tracing::warn!(codebase = %codebase.name, %problem, "codebase not current");
            }
        }
        let (checkouts, codebases, state) = (checkouts.clone(), Arc::clone(&codebases), state.clone());
        let followed = tokio::task::spawn_blocking(move || {
            for codebase in codebases.iter() {
                if let Err(error) = follow_branches(&checkouts, &codebases, &codebase.name, &state) {
                    tracing::warn!(codebase = %codebase.name, %error, "branches not current");
                }
            }
        });
        if let Err(error) = followed.await {
            tracing::error!(%error, "looking at the branches failed");
        }
        tokio::select! {
            () = round.cancelled() => return,
            // It cannot close: `state` holds the sender. A save shows at once.
            Ok(()) = describes.changed() => {}
            Ok(()) = looks.changed() => asked = true,
            () = tokio::time::sleep(fetch_interval.map_or(LOOK_INTERVAL, |interval| interval.min(LOOK_INTERVAL))) => {}
        }
    }
}

/// Lists the branches of `codebase`, one of the `listed`, and looks again at those layers are linked
/// to. A codebase that cannot be read is left for `look` to report.
fn follow_branches(
    checkouts: &CodebaseCheckouts,
    listed: &[Codebase],
    codebase: &str,
    state: &ServerState,
) -> Result<(), cel_app::Error> {
    let Ok(code) = checkouts.code_of(listed, Some(codebase)) else {
        return Ok(());
    };
    state.set_codebase_branches(codebase, code.branch_names()?);
    for (branch, error) in state.app().refresh_branches(&code)? {
        tracing::warn!(codebase, branch = %branch.branch, %error, "linked branch not current");
    }
    Ok(())
}
