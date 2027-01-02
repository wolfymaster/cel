use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use cel_app::suggest_project_name;
use cel_app::{
    AppConfig, BackendId, CloneSettings, CodebaseCheckouts, ConfigOrigin, Error as AppError, GitRepo, LiveApp,
    ProjectEntry, RepoConfig, RepoWatcher, ResolvedStore, Services, SshKeys, StoreConfig, StoreSpec, StoreWiring,
    SystemClock, live_app, live_repo_app, load_store_choice,
};
use cel_mcp::{CelMcp, LiveMcp};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::codebases;
use crate::config::{ModelSource, ServerConfig, StoreChoice, StreamConfig};
use crate::error::Error;
use crate::hub::{Hub, ProjectBuild, RegistryWatch, hub_router};
use crate::hub_mcp::hub_mcp_service;
use crate::layout::LayoutConfig;
use crate::refresh::{self, apply_manifest};
use crate::register::{Registrar, clones_dir, codebases_dir, ssh_keys_dir};
use crate::server::ServerState;

pub const MCP_PATH: &str = "/mcp";

pub async fn bind(addr: std::net::SocketAddr) -> Result<TcpListener, Error> {
    TcpListener::bind(addr).await.map_err(|source| Error::Bind { addr: addr.to_string(), source })
}

/// Serves `router` until `stop` resolves, then cancels `shutdown` (which ends every SSE stream),
/// lets in-flight requests finish, and fails with `ShutdownTimeout` if that takes longer than
/// `timeout`.
pub async fn serve(
    listener: TcpListener,
    router: Router,
    shutdown: CancellationToken,
    stop: impl Future<Output = ()>,
    timeout: Duration,
) -> Result<(), Error> {
    let graceful = shutdown.clone().cancelled_owned();
    let mut server = tokio::spawn(async move { axum::serve(listener, router).with_graceful_shutdown(graceful).await });
    tokio::select! {
        done = &mut server => return done.map_err(Error::ServerTask)?.map_err(Error::Serve),
        () = stop => {}
    }
    shutdown.cancel();
    match tokio::time::timeout(timeout, &mut server).await {
        Ok(done) => done.map_err(Error::ServerTask)?.map_err(Error::Serve),
        Err(_) => {
            server.abort();
            Err(Error::ShutdownTimeout(timeout))
        }
    }
}

/// Loopback names MCP clients commonly use; rmcp's own default list.
const LOOPBACK_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

/// The MCP endpoint over HTTP, one `LiveMcp` handler per session.
pub type McpService = StreamableHttpService<LiveMcp, LocalSessionManager>;

/// Hosts the MCP endpoint answers to: loopback, the bind address when it names a specific
/// non-loopback interface (an unspecified address like 0.0.0.0 names none), and whatever the
/// operator allowed explicitly. rmcp rejects every other `Host` header to stop DNS rebinding.
pub fn mcp_allowed_hosts(config: &ServerConfig) -> Vec<String> {
    let mut hosts: Vec<String> = LOOPBACK_HOSTS.iter().map(|h| (*h).to_owned()).collect();
    let ip = config.bind.ip();
    if !ip.is_loopback() && !ip.is_unspecified() {
        hosts.push(ip.to_string());
    }
    hosts.extend(config.allowed_hosts.iter().cloned());
    hosts
}

/// Builds the MCP service over `app`. Its sessions end when `shutdown` is cancelled.
///
/// rmcp's default `legacy_session_mode` stays on. A client that negotiates the current protocol
/// (2026-07-28) is served statelessly whatever this says; for it `tools/list_changed` arrives on
/// the response stream of the call that changed the tools (an rmcp client receives it, see
/// `tests/mcp.rs`). A client that negotiates an older version gets a session (`mcp-session-id`).
/// Turning the mode off would remove those sessions, so it stays on.
pub fn mcp_service(app: Arc<LiveApp>, config: &ServerConfig, shutdown: &CancellationToken) -> McpService {
    mcp_service_over(app, None, mcp_allowed_hosts(config), shutdown)
}

/// `mcp_service` for an app whose code lives in `repo`, so its sessions can compare revisions.
pub fn mcp_service_in_repo(
    app: Arc<LiveApp>,
    repo: GitRepo,
    config: &ServerConfig,
    shutdown: &CancellationToken,
) -> McpService {
    mcp_service_over(app, Some(CodebaseCheckouts::new(repo, None)), mcp_allowed_hosts(config), shutdown)
}

/// Makes one MCP handler, with its own active layer, over a project's app.
pub(crate) type McpSessions = Arc<dyn Fn() -> LiveMcp + Send + Sync>;

pub(crate) fn mcp_sessions(app: Arc<LiveApp>, code: Option<CodebaseCheckouts>) -> McpSessions {
    Arc::new(move || match &code {
        Some(code) => CelMcp::with_code(app.clone(), code.clone()),
        None => CelMcp::new(app.clone()),
    })
}

fn mcp_service_over(
    app: Arc<LiveApp>,
    code: Option<CodebaseCheckouts>,
    hosts: Vec<String>,
    shutdown: &CancellationToken,
) -> McpService {
    mcp_service_from(&mcp_sessions(app, code), hosts, shutdown)
}

fn mcp_service_from(sessions: &McpSessions, hosts: Vec<String>, shutdown: &CancellationToken) -> McpService {
    let http =
        StreamableHttpServerConfig::default().with_allowed_hosts(hosts).with_cancellation_token(shutdown.child_token());
    let sessions = Arc::clone(sessions);
    StreamableHttpService::new(move || Ok(sessions()), Arc::new(LocalSessionManager::default()), http)
}

/// Mounts the MCP service at `/mcp` on `router`.
pub fn with_mcp(router: Router, service: McpService) -> Router {
    router.nest_service(MCP_PATH, service)
}

/// Opens the repository at `path` over the model store `choice` names, and loads it.
fn repo_app(
    path: &Path,
    config: RepoConfig,
    choice: StoreChoice,
) -> Result<(LiveApp, RepoWatcher<SystemClock>, GitRepo), Error> {
    let app = |e: AppError| Error::StartApp(Box::new(e));
    let app_config = AppConfig::default();
    let project = GitRepo::new(path, &app_config, &config).map_err(app)?;
    let StoreChoice { spec, in_repo, branch, env } = choice;
    let resolved = if in_repo {
        ResolvedStore {
            spec: StoreSpec::new(BackendId::IN_REPO.as_str(), "").map_err(app)?,
            origin: ConfigOrigin::Flag,
            working_copy: None,
        }
    } else {
        load_store_choice(spec.as_ref(), &project, &env).map_err(app)?
    };
    if resolved.spec.backend() != BackendId::IN_REPO.as_str() {
        let flag = match (config.include_working_tree, config.include_worktrees) {
            (true, _) => Some("--include-working-tree"),
            (false, true) => Some("--include-worktrees"),
            (false, false) => None,
        };
        if let Some(flag) = flag {
            return Err(Error::FlagNeedsInRepo { flag, store: resolved.spec.to_string() });
        }
    }
    let wiring = StoreWiring {
        resolved,
        env,
        config: StoreConfig::default(),
        services: Services::system().map_err(app)?,
        branch,
    };
    let live = live_repo_app(project.clone(), wiring, config, app_config).map_err(app)?;
    for left in &live.plans_left {
        tracing::warn!("{left} in the git directory was not copied to the store, which has a different one");
    }
    Ok((live.app, live.watcher, project))
}

/// A project's refresh task, started when the server starts serving. `period` is the watcher's
/// `tick_interval`.
struct Polling {
    app: Arc<LiveApp>,
    watcher: RepoWatcher<SystemClock>,
    state: ServerState,
    period: Duration,
    /// For shortening paths the store indicator shows.
    home: Option<PathBuf>,
    checkouts: CodebaseCheckouts,
    fetch_interval: Option<Duration>,
}

impl Polling {
    /// Keeps the project and its codebases current until `shutdown` is cancelled. Fails when a
    /// refresh of the project panics; a codebase never fails it.
    async fn run(self, shutdown: CancellationToken) -> Result<(), Error> {
        let following = shutdown.child_token();
        let codebases = codebases::follow(self.checkouts, self.state.clone(), self.fetch_interval, following.clone());
        let polling = async {
            let ended = refresh::poll(self.app, self.watcher, self.state, self.period, self.home, shutdown).await;
            following.cancel();
            ended
        };
        tokio::join!(codebases, polling).1
    }
}

/// What loading one project yields: its pages' state, its MCP endpoint and, in repo mode, the task
/// that keeps it current with the repository.
pub(crate) struct ProjectParts {
    pub(crate) state: ServerState,
    pub(crate) mcp: McpService,
    /// Handlers over the same app, for a session that reaches the project through the server's own
    /// MCP endpoint.
    pub(crate) sessions: McpSessions,
    polling: Option<Polling>,
}

impl ProjectParts {
    /// Starts the refresh task, if the project has one. It ends when the project's shutdown token
    /// is cancelled, and fails when a refresh panics.
    pub(crate) fn spawn_poller(&mut self) -> Option<JoinHandle<Result<(), Error>>> {
        let p = self.polling.take()?;
        let token = self.state.shutdown_token();
        Some(tokio::spawn(p.run(token)))
    }
}

/// Loads the project `source` describes. The project's shutdown token is a child of `parent`, so
/// cancelling `parent` ends its streams and MCP sessions. Its codebases are cloned as `clones` says. A
/// registry names projects and is not one.
pub(crate) async fn load_project(
    source: ModelSource,
    clones: Option<CloneSettings>,
    layout: &LayoutConfig,
    stream: &StreamConfig,
    mcp_hosts: &[String],
    parent: Option<&CancellationToken>,
) -> Result<ProjectParts, Error> {
    // Loading shells out to git, so it stays off the async threads.
    let fetch_interval = match &source {
        ModelSource::Repo { config, .. } => config.fetch_interval,
        ModelSource::Fixed { .. } | ModelSource::Registry { .. } => None,
    };
    let (app, watcher, repo, home) = tokio::task::spawn_blocking(move || match source {
        ModelSource::Fixed { base, layers } => live_app(&base, &layers, AppConfig::default())
            .map(|app| (app, None, None, None))
            .map_err(|e| Error::StartApp(Box::new(e))),
        ModelSource::Repo { path, config, store } => {
            let home = store.env.home.clone();
            repo_app(&path, config, *store).map(|(app, watcher, repo)| (app, Some(watcher), Some(repo), home))
        }
        ModelSource::Registry { .. } => Err(Error::ModelSource),
    })
    .await
    .map_err(Error::ServerTask)??;
    let app = Arc::new(app);
    let mut state = ServerState::new(app.clone(), layout.clone(), stream.clone())?;
    let code = repo.map(|repo| CodebaseCheckouts::new(repo, clones));
    if let Some(code) = &code {
        state = state.with_code(code.clone());
    }
    if let Some(desk) = watcher.as_ref().and_then(RepoWatcher::conflicts) {
        state = state.with_conflicts(desk);
    }
    if let Some(parent) = parent {
        state = state.under(parent);
    }
    let shutdown = state.shutdown_token();
    let polling = watcher.zip(code.clone()).map(|(watcher, code)| {
        if let Some(report) = watcher.last_report() {
            refresh::log_report(report);
        }
        apply_manifest(&state, watcher.manifest());
        state.set_describes(watcher.describes());
        refresh::publish_store_badge(&state, &watcher, home.as_deref());
        state.set_worktree_marks(watcher.worktree_marks());
        state.set_origin(watcher.origin());
        let period = watcher.tick_interval();
        let checkouts = code.restarted();
        Polling { app: app.clone(), watcher, state: state.clone(), period, home, checkouts, fetch_interval }
    });
    let sessions = mcp_sessions(app, code);
    let mcp = mcp_service_from(&sessions, mcp_hosts.to_vec(), &shutdown);
    Ok(ProjectParts { state, mcp, sessions, polling })
}

/// A server with its models loaded and its port bound, not yet serving. Splitting this from
/// `serve` lets a caller learn the bound address (for port 0) before it starts.
pub struct PreparedServer {
    listener: TcpListener,
    router: Router,
    shutdown: CancellationToken,
    timeout: Duration,
    /// The one project's refresh task of a server started over a single repository.
    polling: Option<Polling>,
    /// The registry follower of a server hosting the registry's projects.
    registry: Option<(RegistryWatch, Arc<Hub>)>,
}

/// The name a server over one source files its project under: the repository's directory name.
fn single_project(source: &ModelSource) -> (String, PathBuf) {
    match source {
        ModelSource::Repo { path, .. } => (suggest_project_name(path, None), path.clone()),
        ModelSource::Fixed { .. } | ModelSource::Registry { .. } => ("default".to_owned(), PathBuf::new()),
    }
}

/// Loads the models `config.source` describes and binds `config.bind`. Fails when a model cannot
/// be loaded (repo mode: the repository, or its default branch, is unusable), the registry cannot
/// be read, or the address is taken. A project of a registry that fails to start does not fail
/// the server: the Projects page shows why.
pub async fn prepare(config: &ServerConfig) -> Result<PreparedServer, Error> {
    let hosts = mcp_allowed_hosts(config);
    let shutdown = CancellationToken::new();
    let ssh_keys = match &config.source {
        ModelSource::Registry { data_dir: Some(dir), .. } => Some(Arc::new(SshKeys::new(ssh_keys_dir(dir)))),
        _ => None,
    };
    let hub = Hub::new(shutdown.clone(), config.stream.clone(), ssh_keys.clone());
    let (polling, registry, hub_mcp) = match &config.source {
        ModelSource::Registry { file, config: repo, env, hub: tunables, data_dir } => {
            let build = ProjectBuild {
                config: RepoConfig { ssh_keys: ssh_keys.clone(), ..repo.clone() },
                env: env.clone(),
                layout: config.layout.clone(),
                stream: config.stream.clone(),
                mcp_hosts: hosts.clone(),
                clones_dir: data_dir.as_deref().map(clones_dir),
                codebases_dir: data_dir.as_deref().map(codebases_dir),
                clone_timeout: tunables.clone_timeout,
            };
            let registrar = Registrar::new(file.clone(), data_dir.clone(), ssh_keys, tunables.clone_timeout);
            let hub_mcp = hub_mcp_service(hub.clone(), registrar, hosts.clone(), &shutdown);
            let mut watch = RegistryWatch::new(file.clone(), build, tunables.clone());
            watch.tick(&hub).await?;
            (None, Some((watch, hub.clone())), Some(hub_mcp))
        }
        source => {
            let (name, path) = single_project(source);
            let mut parts =
                load_project(source.clone(), None, &config.layout, &config.stream, &hosts, Some(&shutdown)).await?;
            let polling = parts.polling.take();
            let layers = parts.state.app().layers().map_err(|e| Error::StartApp(Box::new(e)))?.len();
            tracing::info!(project = %name, layers, "project loaded");
            let entry = ProjectEntry { name, path, repo: None, store: None, push: None };
            hub.add(entry, parts.state, &parts.mcp, parts.sessions, None);
            (polling, None, None)
        }
    };
    let listener = bind(config.bind).await?;
    tracing::info!(addr = %listener.local_addr().map_err(Error::Serve)?, "serving");
    Ok(PreparedServer {
        listener,
        router: hub_router(hub, hub_mcp, hosts),
        shutdown,
        timeout: config.shutdown_timeout,
        polling,
        registry,
    })
}

impl PreparedServer {
    pub fn local_addr(&self) -> Result<SocketAddr, Error> {
        self.listener.local_addr().map_err(Error::Serve)
    }

    /// Cancelling it stops the server like `stop` does.
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// Serves until `stop` resolves or the shutdown token is cancelled, then shuts down: streams
    /// end, in-flight requests finish and the polling tasks stop, together within one shutdown
    /// timeout counted from the moment shutdown begins.
    ///
    /// Fails with the polling task's error when it dies, which also shuts the server down so the
    /// process cannot go on serving a model that no longer follows the repository. (A server
    /// hosting a registry's projects keeps serving the others and shows the failure on the
    /// Projects page.) Dropping the returned future cancels the token, so no task outlives it.
    pub async fn serve(self, stop: impl Future<Output = ()>) -> Result<(), Error> {
        let Self { listener, router, shutdown, timeout, polling, registry } = self;
        let _cancel_on_drop = shutdown.clone().drop_guard();
        let poller = polling.map(|p| {
            let token = shutdown.clone();
            tokio::spawn(async move {
                let ended = p.run(token.clone()).await;
                token.cancel();
                ended
            })
        });
        let following = registry.map(|(watch, hub)| tokio::spawn(watch.run(hub, shutdown.clone())));
        let drain = async {
            let served = serve(listener, router, shutdown.clone(), stop, timeout).await;
            shutdown.cancel();
            served
        };
        let stop_poller = async {
            let Some(poller) = poller else {
                return Ok(());
            };
            shutdown.cancelled().await;
            match tokio::time::timeout(timeout, poller).await {
                Ok(joined) => joined.map_err(Error::ServerTask)?,
                Err(_) => Err(Error::RefreshStuck(timeout)),
            }
        };
        let stop_following = async {
            let Some(following) = following else {
                return Ok(());
            };
            shutdown.cancelled().await;
            match tokio::time::timeout(timeout, following).await {
                Ok(joined) => joined.map_err(Error::ServerTask),
                Err(_) => Err(Error::RefreshStuck(timeout)),
            }
        };
        let (served, polled, followed) = tokio::join!(drain, stop_poller, stop_following);
        served.and(polled).and(followed)
    }
}

/// The whole server: `prepare`, then serve until `stop` resolves.
pub async fn run(config: ServerConfig, stop: impl Future<Output = ()>) -> Result<(), Error> {
    prepare(&config).await?.serve(stop).await
}
