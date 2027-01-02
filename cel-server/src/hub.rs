//! Hosts the projects of one server behind one address.
//!
//! Every project is served by its own router under `/p/<name>/`, MCP endpoint included. A server
//! with exactly one project also answers at the root, so URLs configured before projects existed
//! keep working. The set of projects either is fixed (a server started over one repository) or
//! follows the registry file `cel init` writes.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use axum::Form;
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::rejection::FormRejection;
use axum::extract::{Query, Request, State};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::middleware::{self, Next as Inner};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use cel_app::{
    CloneSettings, Error as AppError, ProjectEntry, ProjectRegistry, PushConfig, RepoConfig, SshKeys, StoreEnv,
    StoreSpec, StoreStanding, SystemClock, is_access_failure,
};
use cel_core::Clock;
use cel_mcp::LiveMcp;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::base::Base;
use crate::config::{HubConfig, ModelSource, StoreChoice, StreamConfig};
use crate::error::Error;
use crate::hub_mcp::{HUB_MCP_PATH, HubMcpService};
use crate::layout::LayoutConfig;
use crate::projects_page::{self, ProjectCard, ProjectState};
use crate::runtime::{McpService, McpSessions, load_project};
use crate::server::{CodebaseStates, ServerState, datastar_js, envelope, healthz, require_page_request, router};
use crate::ssh_keys_page::{self, Holds, Outcome, Pull, SSH_KEYS_ROUTE, SshRepository};
use crate::stream::{Next, follow};

/// One project that is up: its pages under both bases and what keeps it current.
pub(crate) struct Running {
    /// What the registry said of the project when it started.
    entry: ProjectEntry,
    state: ServerState,
    /// The project's pages under `/p/<name>`.
    routed: Router,
    /// The same pages at the root, answered only while the project is the server's only one.
    root: Router,
    /// Makes an MCP handler over the project, for sessions of the server's own endpoint.
    sessions: McpSessions,
    /// Tells this start of the project from an earlier one under the same name, so a handler kept
    /// over the old app is not used after a restart.
    generation: u64,
    /// Ends the project's refresh task; `None` for a server whose refresh task the caller owns.
    poller: Mutex<Option<JoinHandle<Result<(), Error>>>>,
}

enum Slot {
    Running(Arc<Running>),
    /// The project could not start. It is tried again when the registry changes, and every
    /// `HubConfig::retry_interval` otherwise.
    Failed {
        path: PathBuf,
        error: String,
        waited_ticks: u32,
    },
}

/// Why a session cannot be opened over a project.
pub(crate) enum SessionRefusal {
    Unknown,
    /// The project could not start; the text says why.
    Failed(String),
}

/// A hosted project as `list_projects` reports it.
pub(crate) struct ProjectStatus {
    pub name: String,
    /// Why the project is not running; `None` while it runs.
    pub error: Option<String>,
    pub codebases: CodebaseStates,
    /// How the model stands to its store's remote and to the code.
    pub standing: StoreStanding,
}

/// What starting a registered project needs besides its path.
#[derive(Clone)]
pub(crate) struct ProjectBuild {
    pub config: RepoConfig,
    pub env: StoreEnv,
    pub layout: LayoutConfig,
    pub stream: StreamConfig,
    /// Hosts the MCP endpoints answer to.
    pub mcp_hosts: Vec<String>,
    /// Where the server keeps the clones it made; `None` when it makes none.
    pub clones_dir: Option<PathBuf>,
    /// Where the codebases of each project are cloned; `None` when the server makes no clones.
    pub codebases_dir: Option<PathBuf>,
    pub clone_timeout: Duration,
}

impl ProjectBuild {
    /// Whether the server cloned this project itself, so nobody works in the checkout. Both signs
    /// must hold: a hand-written entry may name a `repo` for someone's own working copy.
    fn made_the_clone(&self, entry: &ProjectEntry) -> bool {
        entry.repo.is_some() && self.clones_dir.as_ref().is_some_and(|dir| entry.path.starts_with(dir))
    }
}

pub(crate) struct Hub {
    slots: RwLock<BTreeMap<String, Slot>>,
    /// One message per change of the set of projects or of anything the Projects page shows.
    changed: broadcast::Sender<()>,
    registry_error: Mutex<Option<String>>,
    generations: AtomicU64,
    ssh_keys: Option<Arc<SshKeys>>,
    /// Try the projects that could not start at the next look at the registry.
    retry_failed: AtomicBool,
    shutdown: CancellationToken,
    stream: StreamConfig,
}

const CHANGED_CAPACITY: usize = 64;

impl Hub {
    pub(crate) fn new(shutdown: CancellationToken, stream: StreamConfig, ssh_keys: Option<Arc<SshKeys>>) -> Arc<Self> {
        Arc::new(Self {
            slots: RwLock::new(BTreeMap::new()),
            changed: broadcast::channel(CHANGED_CAPACITY).0,
            registry_error: Mutex::new(None),
            generations: AtomicU64::new(0),
            ssh_keys,
            retry_failed: AtomicBool::new(false),
            shutdown,
            stream,
        })
    }

    fn slots(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<String, Slot>> {
        self.slots.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn slots_mut(&self) -> std::sync::RwLockWriteGuard<'_, BTreeMap<String, Slot>> {
        self.slots.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn notify(&self) {
        // Sending fails only when no page follows the list, which is a normal state.
        let _ = self.changed.send(());
    }

    /// Adds the project `name`, whose pages `state` serves, with its MCP endpoint `mcp`. Replaces
    /// whatever held the name. `poller` is the project's refresh task when the hub owns it.
    pub(crate) fn add(
        self: &Arc<Self>,
        entry: ProjectEntry,
        state: ServerState,
        mcp: &McpService,
        sessions: McpSessions,
        poller: Option<JoinHandle<Result<(), Error>>>,
    ) {
        let root = crate::runtime::with_mcp(router(state.clone()), mcp.clone());
        let routed = crate::runtime::with_mcp(router(state.with_base(Base::project(&entry.name))), mcp.clone());
        let name = entry.name.clone();
        let running = Arc::new(Running {
            entry,
            state,
            routed,
            root,
            sessions,
            generation: self.generations.fetch_add(1, Ordering::Relaxed),
            poller: Mutex::new(poller),
        });
        self.forward_changes(&running);
        self.slots_mut().insert(name, Slot::Running(running));
        self.notify();
    }

    /// Tells the Projects page whenever something it shows changes in `running`, until the project
    /// stops.
    fn forward_changes(self: &Arc<Self>, running: &Arc<Running>) {
        let mut events = running.state.app().subscribe();
        let mut codebases = running.state.codebase_states();
        let mut origins = running.state.origins();
        let mut stores = running.state.store_badges();
        let ended = running.state.shutdown_token();
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = ended.cancelled() => return,
                    // None of these can close: `running` holds the senders for as long as the project runs.
                    Ok(()) = codebases.changed() => hub.notify(),
                    Ok(()) = origins.changed() => hub.notify(),
                    Ok(()) = stores.changed() => hub.notify(),
                    received = events.recv() => match received {
                        Ok(event) if projects_page::shows(&event.change) => hub.notify(),
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => hub.notify(),
                        Err(broadcast::error::RecvError::Closed) => return,
                    },
                }
            }
        });
    }

    /// Stops the project in `slot`: its streams and MCP sessions end and its refresh task is
    /// cancelled and awaited.
    async fn stop(slot: Slot) {
        let Slot::Running(running) = slot else {
            return;
        };
        running.state.shutdown_token().cancel();
        let poller = running.poller.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(poller) = poller {
            // The refresh task has been told to stop; an error from it now has nobody to read it.
            let _ = poller.await;
        }
    }

    fn only_running(&self) -> Option<Arc<Running>> {
        let slots = self.slots();
        match (slots.len(), slots.values().next()) {
            (1, Some(Slot::Running(running))) => Some(Arc::clone(running)),
            _ => None,
        }
    }

    /// What the Projects page shows, read on blocking threads.
    pub(crate) async fn cards(&self) -> Result<Vec<ProjectCard>, Error> {
        let snapshot: Vec<(String, PathBuf, Result<ServerState, String>)> = self
            .slots()
            .iter()
            .map(|(name, slot)| match slot {
                Slot::Running(running) => (name.clone(), running.entry.path.clone(), Ok(running.state.clone())),
                Slot::Failed { path, error, .. } => (name.clone(), path.clone(), Err(error.clone())),
            })
            .collect();
        let mut cards = Vec::with_capacity(snapshot.len());
        for (name, path, state) in snapshot {
            let card = match state {
                Ok(state) => {
                    let (views, plans) = state.release_board().await?;
                    let codebases = state.codebase_states().borrow().clone();
                    let ssh = state.ssh_repositories();
                    ProjectCard { codebases, ssh, ..ProjectCard::running(name, path, &views, &plans) }
                }
                Err(error) => ProjectCard { name, path, state: ProjectState::Failed(error), ..ProjectCard::default() },
            };
            cards.push(card);
        }
        Ok(cards)
    }

    /// The repositories with an SSH address, by project. A project that could not start for want of
    /// access is listed with its error.
    fn ssh_repositories(&self) -> Vec<(String, Vec<SshRepository>)> {
        let of = |slot: &Slot| match slot {
            Slot::Running(running) => running.state.ssh_repositories(),
            Slot::Failed { error, .. } if is_access_failure(error) => {
                vec![SshRepository { holds: Holds::Project, address: String::new(), pull: Pull::Failed(error.clone()) }]
            }
            Slot::Failed { .. } => Vec::new(),
        };
        self.slots().iter().map(|(name, slot)| (name.clone(), of(slot))).collect()
    }

    /// Pulls the repositories with an SSH address that failed again, now. `false` when none did.
    fn pull_failed_again(&self) -> bool {
        let mut any = false;
        for slot in self.slots().values() {
            match slot {
                Slot::Running(running) => {
                    if running.state.ssh_repositories().iter().any(|r| matches!(r.pull, Pull::Failed(_))) {
                        running.state.look_now();
                        any = true;
                    }
                }
                Slot::Failed { error, .. } if is_access_failure(error) => {
                    self.retry_failed.store(true, Ordering::Relaxed);
                    any = true;
                }
                Slot::Failed { .. } => {}
            }
        }
        any
    }

    /// The running project `name`'s current generation.
    pub(crate) fn project_generation(&self, name: &str) -> Result<u64, SessionRefusal> {
        match self.slots().get(name) {
            Some(Slot::Running(running)) => Ok(running.generation),
            Some(Slot::Failed { error, .. }) => Err(SessionRefusal::Failed(error.clone())),
            None => Err(SessionRefusal::Unknown),
        }
    }

    /// A new MCP handler over the running project `name`, with the generation it belongs to.
    pub(crate) fn project_session(&self, name: &str) -> Result<(u64, LiveMcp), SessionRefusal> {
        match self.slots().get(name) {
            Some(Slot::Running(running)) => Ok((running.generation, (running.sessions)())),
            Some(Slot::Failed { error, .. }) => Err(SessionRefusal::Failed(error.clone())),
            None => Err(SessionRefusal::Unknown),
        }
    }

    pub(crate) fn project_state(&self, name: &str) -> Result<ServerState, SessionRefusal> {
        match self.slots().get(name) {
            Some(Slot::Running(running)) => Ok(running.state.clone()),
            Some(Slot::Failed { error, .. }) => Err(SessionRefusal::Failed(error.clone())),
            None => Err(SessionRefusal::Unknown),
        }
    }

    pub(crate) fn listing(&self) -> Vec<ProjectStatus> {
        self.slots()
            .iter()
            .map(|(name, slot)| {
                let name = name.clone();
                match slot {
                    Slot::Running(running) => ProjectStatus {
                        name,
                        error: None,
                        codebases: running.state.codebase_states().borrow().clone(),
                        standing: running.state.store_badge().map(|b| b.standing().clone()).unwrap_or_default(),
                    },
                    Slot::Failed { error, .. } => ProjectStatus {
                        name,
                        error: Some(error.clone()),
                        codebases: CodebaseStates::new(),
                        standing: StoreStanding::default(),
                    },
                }
            })
            .collect()
    }

    fn registry_error(&self) -> Option<String> {
        self.registry_error.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn set_registry_error(&self, error: Option<String>) {
        let mut current = self.registry_error.lock().unwrap_or_else(PoisonError::into_inner);
        if *current != error {
            *current = error;
            self.notify();
        }
    }

    /// Stops every project; the server is going away.
    pub(crate) async fn stop_all(&self) {
        let slots = std::mem::take(&mut *self.slots_mut());
        for (_, slot) in slots {
            Self::stop(slot).await;
        }
    }

    // ---- following the registry ----

    /// Brings the running projects in line with `registry`. `retry_all` retries the failed ones
    /// now rather than when their wait is up.
    async fn reconcile(
        self: &Arc<Self>,
        registry: &ProjectRegistry,
        build: &ProjectBuild,
        retry_ticks: u32,
        retry_all: bool,
    ) {
        let stale: Vec<String> = self
            .slots()
            .iter()
            .filter(|(name, slot)| match registry.get(name) {
                None => true,
                Some(entry) => match slot {
                    Slot::Running(running) => {
                        running.entry.path != entry.path
                            || running.entry.push != entry.push
                            || running.refresh_stopped()
                    }
                    Slot::Failed { path, .. } => *path != entry.path,
                },
            })
            .map(|(name, _)| name.clone())
            .collect();
        let mut changed = !stale.is_empty();
        for name in stale {
            let slot = self.slots_mut().remove(&name);
            if let Some(slot) = slot {
                tracing::info!(project = %name, "project stopped");
                Self::stop(slot).await;
            }
        }
        for entry in registry.entries() {
            let attempt = match self.slots_mut().get_mut(&entry.name) {
                None => true,
                Some(Slot::Running(_)) => false,
                Some(Slot::Failed { waited_ticks, .. }) => {
                    *waited_ticks += 1;
                    retry_all || *waited_ticks >= retry_ticks
                }
            };
            if !attempt {
                continue;
            }
            changed = true;
            match self.start(entry, build).await {
                Ok(()) => tracing::info!(project = %entry.name, path = %entry.path.display(), "project started"),
                Err(error) => {
                    tracing::error!(project = %entry.name, %error, "project failed to start");
                    self.slots_mut().insert(
                        entry.name.clone(),
                        Slot::Failed { path: entry.path.clone(), error: error.to_string(), waited_ticks: 0 },
                    );
                }
            }
        }
        if changed {
            self.notify();
        }
    }

    /// Loads the project of `entry` and adds it. Nothing is added when it fails.
    async fn start(self: &Arc<Self>, entry: &ProjectEntry, build: &ProjectBuild) -> Result<(), Error> {
        let path = &entry.path;
        // A registry that parsed has valid store specs; one that was edited since fails here, and the
        // project shows as failed with the reason.
        let spec = entry
            .store
            .as_deref()
            .map(str::parse::<StoreSpec>)
            .transpose()
            .map_err(|e| Error::StartApp(Box::new(e)))?;
        // Callers choose the repository of a project they register, so its `origin` is never pushed to:
        // only the person who keeps the registry file can name an address.
        let push = build
            .config
            .push
            .clone()
            .zip(entry.push.clone())
            .map(|(push, address)| PushConfig { address: Some(address), ..push });
        let source = ModelSource::Repo {
            path: path.clone(),
            config: RepoConfig { follow_origin: build.made_the_clone(entry), push, ..build.config.clone() },
            store: Box::new(StoreChoice { spec, in_repo: false, branch: None, env: build.env.clone() }),
        };
        let clones = build
            .codebases_dir
            .as_ref()
            .map(|dir| CloneSettings { dir: dir.join(&entry.name), timeout: build.clone_timeout });
        let mut parts =
            load_project(source, clones, &build.layout, &build.stream, &build.mcp_hosts, Some(&self.shutdown)).await?;
        let poller = parts.spawn_poller();
        self.add(entry.clone(), parts.state, &parts.mcp, parts.sessions, poller);
        Ok(())
    }
}

impl Running {
    /// Whether the project's refresh task ended on its own, which leaves the model frozen.
    fn refresh_stopped(&self) -> bool {
        self.poller.lock().unwrap_or_else(PoisonError::into_inner).as_ref().is_some_and(JoinHandle::is_finished)
    }
}

/// Follows the registry file: reads it every `registry_poll` and reconciles the hub with it.
pub(crate) struct RegistryWatch {
    pub file: PathBuf,
    pub build: ProjectBuild,
    pub config: HubConfig,
    last: Option<ProjectRegistry>,
}

impl RegistryWatch {
    pub(crate) fn new(file: PathBuf, build: ProjectBuild, config: HubConfig) -> Self {
        Self { file, build, config, last: None }
    }

    fn retry_ticks(&self) -> u32 {
        let polls = self.config.retry_interval.as_millis().div_ceil(self.config.registry_poll.as_millis().max(1));
        u32::try_from(polls).unwrap_or(u32::MAX).max(1)
    }

    /// One look at the registry. A file that cannot be read keeps what runs and is shown on the
    /// Projects page.
    pub(crate) async fn tick(&mut self, hub: &Arc<Hub>) -> Result<(), Error> {
        let file = self.file.clone();
        let loaded =
            tokio::task::spawn_blocking(move || ProjectRegistry::load(&file)).await.map_err(Error::ServerTask)?;
        let registry = match loaded {
            Ok(registry) => {
                hub.set_registry_error(None);
                registry
            }
            Err(error) => {
                hub.set_registry_error(Some(error.to_string()));
                return Err(Error::Registry(Box::new(error)));
            }
        };
        let retry_all = hub.retry_failed.swap(false, Ordering::Relaxed) || self.last.as_ref() != Some(&registry);
        hub.reconcile(&registry, &self.build, self.retry_ticks(), retry_all).await;
        self.last = Some(registry);
        Ok(())
    }

    /// Ticks until `shutdown`, then stops every project.
    pub(crate) async fn run(mut self, hub: Arc<Hub>, shutdown: CancellationToken) {
        let mut ticker = tokio::time::interval(self.config.registry_poll);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                _ = ticker.tick() => {}
            }
            if let Err(error) = self.tick(&hub).await {
                tracing::error!(%error, file = %self.file.display(), "could not read the project registry; keeping the projects as they are");
            }
        }
        hub.stop_all().await;
    }
}

// ---- routes ----

/// Every route of a server that hosts projects. `Router::new` over the hub: the server-wide pages
/// and probes first, then `/p/<name>/...` into the project, then the root, which belongs to the
/// only project when there is exactly one. Requests that change something are answered only under
/// one of `hosts`.
pub(crate) fn hub_router(hub: Arc<Hub>, hub_mcp: Option<HubMcpService>, hosts: Vec<String>) -> Router {
    let router = match hub_mcp {
        Some(service) => Router::new().nest_service(HUB_MCP_PATH, service),
        None => Router::new(),
    };
    router
        .route("/projects", get(projects_index))
        .route("/projects/stream", get(projects_stream))
        .route(SSH_KEYS_ROUTE, get(ssh_keys_index).post(add_ssh_key))
        .route("/ssh-keys/remove", post(remove_ssh_key))
        .route("/ssh-keys/stream", get(ssh_keys_stream))
        .route("/datastar.js", get(datastar_js))
        .route("/healthz", get(healthz))
        .route("/ready", get(ready))
        .fallback(root_dispatch)
        .with_state(hub)
        .layer(middleware::from_fn_with_state(Arc::new(hosts), require_known_host))
}

/// Another site's page can have its own name resolve to this server, and then post here as if it were
/// the server's page. The browser still sends that name as the host.
async fn require_known_host(State(hosts): State<Arc<Vec<String>>>, request: Request, next: Inner) -> Response {
    if matches!(*request.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        return next.run(request).await;
    }
    let named = request.headers().get(header::HOST).and_then(|host| host.to_str().ok());
    let host = named.or_else(|| request.uri().authority().map(Authority::as_str)).unwrap_or_default();
    if is_known_host(host, &hosts) {
        return next.run(request).await;
    }
    tracing::warn!(host, "refused a change asked for under an unknown host");
    envelope(
        StatusCode::FORBIDDEN,
        "host_not_allowed",
        "this server takes changes only under its own names: start it with --allow-host to add one",
    )
}

/// Whether `host` is one of `hosts`. One listed without a port stands for every port.
fn is_known_host(host: &str, hosts: &[String]) -> bool {
    let Ok(asked) = host.parse::<Authority>() else {
        return false;
    };
    let bare = |name: &str| name.trim_matches(['[', ']']).to_ascii_lowercase();
    hosts.iter().any(|known| known.eq_ignore_ascii_case(host) || bare(known) == bare(asked.host()))
}

async fn ready(State(hub): State<Arc<Hub>>) -> Response {
    if hub.shutdown.is_cancelled() {
        return envelope(StatusCode::SERVICE_UNAVAILABLE, "shutting_down", "the server is shutting down");
    }
    Json(json!({"status": "ready"})).into_response()
}

async fn projects_index(State(hub): State<Arc<Hub>>) -> Result<Html<String>, Error> {
    let cards = hub.cards().await?;
    Ok(Html(projects_page::page(&cards, hub.registry_error().as_deref())))
}

async fn projects_stream(State(hub): State<Arc<Hub>>) -> Result<Response, Error> {
    // Subscribe before the first render so no change between the two is missed.
    let changes = hub.changed.subscribe();
    let first = projects_page::fragment(&hub.cards().await?, hub.registry_error().as_deref());
    let (tx, rx) = mpsc::channel::<Event>(hub.stream.queue);
    let keep_alive = KeepAlive::new().interval(hub.stream.keep_alive);
    let shutdown = hub.shutdown.clone();
    tokio::spawn(follow(
        hub,
        shutdown,
        changes,
        first,
        tx,
        |()| true,
        |hub: Arc<Hub>| async move {
            let html = projects_page::fragment(&hub.cards().await?, hub.registry_error().as_deref());
            Ok::<_, Error>(Next::Show(html))
        },
    ));
    Ok(Sse::new(ReceiverStream::new(rx).map(Ok::<_, std::convert::Infallible>)).keep_alive(keep_alive).into_response())
}

/// Runs `work` on the stored keys, off the async threads; `None` on a server that keeps none.
async fn with_ssh_keys<T: Send + 'static>(
    hub: &Hub,
    work: impl FnOnce(&SshKeys) -> Result<T, AppError> + Send + 'static,
) -> Result<Option<T>, Error> {
    let Some(keys) = hub.ssh_keys.clone() else {
        return Ok(None);
    };
    Ok(Some(tokio::task::spawn_blocking(move || work(&keys)).await.map_err(Error::RenderTask)??))
}

async fn ssh_keys_index(State(hub): State<Arc<Hub>>) -> Result<Html<String>, Error> {
    let keys = with_ssh_keys(&hub, SshKeys::list).await?;
    Ok(Html(ssh_keys_page::page(keys.as_deref(), &hub.ssh_repositories())))
}

async fn ssh_keys_stream(State(hub): State<Arc<Hub>>) -> Response {
    // Subscribe before the first render so no change between the two is missed.
    let changes = hub.changed.subscribe();
    let first = ssh_keys_page::repositories_fragment(&hub.ssh_repositories());
    let (tx, rx) = mpsc::channel::<Event>(hub.stream.queue);
    let keep_alive = KeepAlive::new().interval(hub.stream.keep_alive);
    let shutdown = hub.shutdown.clone();
    tokio::spawn(follow(
        hub,
        shutdown,
        changes,
        first,
        tx,
        |()| true,
        |hub: Arc<Hub>| async move {
            Ok::<_, Error>(Next::Show(ssh_keys_page::repositories_fragment(&hub.ssh_repositories())))
        },
    ));
    Sse::new(ReceiverStream::new(rx).map(Ok::<_, std::convert::Infallible>)).keep_alive(keep_alive).into_response()
}

/// A private key as the page's form sends it. It has no `Debug`, so it cannot end up in a log.
#[derive(Deserialize)]
struct SshKeyForm {
    name: String,
    key: String,
}

/// Answers with the stored keys and what came of the form, refusals included.
async fn add_ssh_key(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    form: Result<Form<SshKeyForm>, FormRejection>,
) -> Result<Html<String>, Error> {
    require_page_request(&headers)?;
    let Ok(Form(SshKeyForm { name, key })) = form else {
        let why = "The key was not stored: the form is incomplete or too large.".to_owned();
        return ssh_keys_after(&hub, Outcome::Refused(why)).await;
    };
    let added = with_ssh_keys(&hub, move |keys| keys.add(&name, &key, SystemClock::new()?.now_millis())).await;
    let outcome = match added {
        Ok(Some(key)) => {
            tracing::info!(fingerprint = %key.fingerprint, "ssh key stored");
            Outcome::Added { name: key.name, retrying: hub.pull_failed_again() }
        }
        Ok(None) => Outcome::Nothing,
        Err(error) => refused_change("The key was not stored", &error),
    };
    ssh_keys_after(&hub, outcome).await
}

#[derive(Deserialize)]
struct SshKeyParam {
    id: String,
}

/// Removing a key that is already gone succeeds.
async fn remove_ssh_key(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Query(SshKeyParam { id }): Query<SshKeyParam>,
) -> Result<Html<String>, Error> {
    require_page_request(&headers)?;
    let outcome = match with_ssh_keys(&hub, move |keys| keys.remove(&id)).await {
        Ok(_) => {
            tracing::info!("ssh key removed");
            Outcome::Removed
        }
        Err(error) => refused_change("The key was not removed", &error),
    };
    ssh_keys_after(&hub, outcome).await
}

fn refused_change(what: &str, error: &Error) -> Outcome {
    if error.status_and_code().0.is_server_error() {
        tracing::error!(%error, "changing the ssh keys failed");
    }
    Outcome::Refused(format!("{what}: {}.", error.for_viewers()))
}

async fn ssh_keys_after(hub: &Hub, outcome: Outcome) -> Result<Html<String>, Error> {
    let keys = with_ssh_keys(hub, SshKeys::list).await?;
    Ok(Html(ssh_keys_page::keys_fragment(keys.as_deref(), &outcome)))
}

/// `/p/<name>/<rest>`: the request as the project's own router sees it, with the prefix cut off.
///
/// Reached from the fallback, not from a route with a `{*tail}` capture: axum keeps a matched
/// route's captures on the request, so the project's own routes with a parameter (`/plans/{name}`)
/// would see two path arguments and fail.
async fn project_dispatch(hub: Arc<Hub>, tail: &str, request: Request) -> Response {
    let (name, rest) = tail.split_once('/').map_or((tail, ""), |(name, rest)| (name, rest));
    let target = {
        let slots = hub.slots();
        match slots.get(name) {
            Some(Slot::Running(running)) => Ok(running.routed.clone()),
            Some(Slot::Failed { error, .. }) => Err(envelope(
                StatusCode::SERVICE_UNAVAILABLE,
                "project_unavailable",
                &format!("project {name} could not start: {error}"),
            )),
            None => Err(envelope(StatusCode::NOT_FOUND, "unknown_project", &format!("no project named {name}"))),
        }
    };
    match target {
        Ok(router) => forward(router, request, &format!("/{rest}")).await,
        Err(refusal) => refusal,
    }
}

/// Everything outside `/p/` and the server-wide routes: the only project's pages when there is
/// one and the Projects page at `/` otherwise.
async fn root_dispatch(State(hub): State<Arc<Hub>>, request: Request) -> Response {
    let project_tail = request.uri().path().strip_prefix("/p/").filter(|tail| !tail.is_empty()).map(str::to_owned);
    if let Some(tail) = project_tail {
        return project_dispatch(hub, &tail, request).await;
    }
    if let Some(only) = hub.only_running() {
        let path = request.uri().path().to_owned();
        return forward(only.root.clone(), request, &path).await;
    }
    let path = request.uri().path();
    if path == "/" {
        return match hub.cards().await {
            Ok(cards) => Html(projects_page::page(&cards, hub.registry_error().as_deref())).into_response(),
            Err(error) => error.into_response(),
        };
    }
    envelope(StatusCode::NOT_FOUND, "not_found", "no such route")
}

/// Calls `router` with `request` moved to `path` (its query string stays).
async fn forward(router: Router, request: Request, path: &str) -> Response {
    let (mut parts, body) = request.into_parts();
    let target = match parts.uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_owned(),
    };
    match target.parse::<Uri>() {
        Ok(uri) => parts.uri = uri,
        Err(_) => return envelope(StatusCode::BAD_REQUEST, "invalid_path", "the request path is not valid"),
    }
    match router.oneshot(Request::from_parts(parts, Body::new(body))).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_known_host_cases() {
        let hosts = ["localhost", "::1", "Cel.test", "other.test:8080"].map(str::to_owned);
        for (host, known) in [
            ("localhost:7878", true),
            ("LOCALHOST", true),
            ("[::1]:7878", true),
            ("cel.test", true),
            ("other.test:8080", true),
            ("other.test", false),
            ("other.test:80", false),
            ("evil.test", false),
            ("cel.test.evil.test", false),
            ("", false),
            ("a b", false),
        ] {
            assert_eq!(is_known_host(host, &hosts), known, "{host:?}");
        }
    }

    #[test]
    fn test_only_a_clone_the_server_made_follows_its_origin() {
        let build = |clones_dir: Option<&str>| ProjectBuild {
            config: RepoConfig::default(),
            env: StoreEnv::default(),
            layout: LayoutConfig::default(),
            stream: StreamConfig::default(),
            mcp_hosts: Vec::new(),
            clones_dir: clones_dir.map(PathBuf::from),
            codebases_dir: None,
            clone_timeout: Duration::from_secs(1),
        };
        let entry = |path: &str, repo: Option<&str>| ProjectEntry {
            name: "api".to_owned(),
            path: path.into(),
            repo: repo.map(str::to_owned),
            store: None,
            push: None,
        };
        let cloned = entry("/data/repos/api", Some("https://h/api"));
        assert!(build(Some("/data/repos")).made_the_clone(&cloned));
        assert!(!build(None).made_the_clone(&cloned));
        assert!(!build(Some("/data/repos")).made_the_clone(&entry("/home/me/api", Some("https://h/api"))));
        assert!(!build(Some("/data/repos")).made_the_clone(&entry("/data/repos/notes", None)));
    }
}
