use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use canvas_app::{
    AppConfig, BackendId, ConfigOrigin, Error as AppError, GitRepo, LiveApp, RepoConfig, RepoWatcher, ResolvedStore,
    Services, StoreConfig, StoreSpec, StoreWiring, SystemClock, live_app, live_repo_app, load_store_choice,
};
use canvas_mcp::{CanvasMcp, LiveMcp};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use thiserror::Error;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::config::{ConfigError, ModelSource, ServerConfig, StoreChoice};
use crate::layout::LayoutError;
use crate::refresh::{self, apply_manifest};
use crate::server::{ServerState, router};

pub const MCP_PATH: &str = "/mcp";

#[derive(Debug, Error)]
pub enum ServerError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Layout(#[from] LayoutError),
    #[error("invalid stream config: {0}")]
    StreamConfig(&'static str),
    #[error("starting the app: {0}")]
    App(#[source] Box<AppError>),
    #[error("cannot listen on {addr}: {source}")]
    Bind { addr: String, source: io::Error },
    #[error("server failed: {0}")]
    Serve(#[source] io::Error),
    #[error("server task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
    #[error("repository refresh task failed, so the served model would have gone stale: {0}")]
    RefreshTask(#[source] tokio::task::JoinError),
    #[error("a repository refresh was still running {0:?} after shutdown began")]
    RefreshStuck(Duration),
    #[error("connections still open {0:?} after the shutdown signal; forced exit")]
    ShutdownTimeout(Duration),
}

pub async fn bind(addr: std::net::SocketAddr) -> Result<TcpListener, ServerError> {
    TcpListener::bind(addr).await.map_err(|source| ServerError::Bind { addr: addr.to_string(), source })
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
) -> Result<(), ServerError> {
    let graceful = shutdown.clone().cancelled_owned();
    let mut server = tokio::spawn(async move { axum::serve(listener, router).with_graceful_shutdown(graceful).await });
    tokio::select! {
        done = &mut server => return done?.map_err(ServerError::Serve),
        () = stop => {}
    }
    shutdown.cancel();
    match tokio::time::timeout(timeout, &mut server).await {
        Ok(done) => done?.map_err(ServerError::Serve),
        Err(_) => {
            server.abort();
            Err(ServerError::ShutdownTimeout(timeout))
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
    let http = StreamableHttpServerConfig::default()
        .with_allowed_hosts(mcp_allowed_hosts(config))
        .with_cancellation_token(shutdown.child_token());
    StreamableHttpService::new(move || Ok(CanvasMcp::new(app.clone())), Arc::new(LocalSessionManager::default()), http)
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
) -> Result<(LiveApp, RepoWatcher<SystemClock>), ServerError> {
    let app = |e: AppError| ServerError::App(Box::new(e));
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
            return Err(ConfigError::FlagNeedsInRepo { flag, store: resolved.spec.to_string() }.into());
        }
    }
    let wiring = StoreWiring {
        resolved,
        env,
        config: StoreConfig::default(),
        services: Services::system().map_err(app)?,
        branch,
    };
    live_repo_app(project, wiring, config, app_config).map_err(app)
}

/// Repo mode's polling, started when the server starts serving. `period` is the watcher's
/// `tick_interval`.
struct Polling {
    app: Arc<LiveApp>,
    watcher: RepoWatcher<SystemClock>,
    state: ServerState,
    period: Duration,
    /// For shortening paths the store indicator shows.
    home: Option<PathBuf>,
}

/// A server with its model loaded and its port bound, not yet serving. Splitting this from
/// `serve` lets a caller learn the bound address (for port 0) before it starts.
pub struct PreparedServer {
    listener: TcpListener,
    router: Router,
    shutdown: CancellationToken,
    timeout: Duration,
    polling: Option<Polling>,
}

/// Loads the model described by `config.source` and binds `config.bind`. Fails when the model
/// cannot be loaded (repo mode: the repository, or its default branch, is unusable) or the
/// address is taken.
pub async fn prepare(config: &ServerConfig) -> Result<PreparedServer, ServerError> {
    let source = config.source.clone();
    // Loading shells out to git, so it stays off the async threads.
    let (app, watcher) = tokio::task::spawn_blocking(move || match source {
        ModelSource::Fixed { base, layers } => live_app(&base, &layers, AppConfig::default())
            .map(|app| (app, None))
            .map_err(|e| ServerError::App(Box::new(e))),
        ModelSource::Repo { path, config, store } => {
            repo_app(&path, config, *store).map(|(app, watcher)| (app, Some(watcher)))
        }
    })
    .await??;
    let app = Arc::new(app);
    let state = ServerState::new(app.clone(), config.layout.clone(), config.stream.clone())?;
    let shutdown = state.shutdown_token();
    let listener = bind(config.bind).await?;
    let polling = match (watcher, &config.source) {
        (Some(watcher), ModelSource::Repo { store, .. }) => {
            if let Some(report) = watcher.last_report() {
                refresh::log_report(report);
            }
            apply_manifest(&state, watcher.manifest());
            let home = store.env.home.clone();
            refresh::publish_store_badge(&state, &watcher, home.as_deref());
            state.set_worktree_marks(watcher.worktree_marks());
            let period = watcher.tick_interval();
            Some(Polling { app: app.clone(), watcher, state: state.clone(), period, home })
        }
        _ => None,
    };
    let layers = app.layers().map_err(|e| ServerError::App(Box::new(e)))?.len();
    tracing::info!(addr = %listener.local_addr().map_err(ServerError::Serve)?, layers, "serving");
    let mcp = mcp_service(app, config, &shutdown);
    Ok(PreparedServer {
        listener,
        router: with_mcp(router(state), mcp),
        shutdown,
        timeout: config.shutdown_timeout,
        polling,
    })
}

impl PreparedServer {
    pub fn local_addr(&self) -> Result<SocketAddr, ServerError> {
        self.listener.local_addr().map_err(ServerError::Serve)
    }

    /// Cancelling it stops the server like `stop` does.
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// Serves until `stop` resolves or the shutdown token is cancelled, then shuts down: streams
    /// end, in-flight requests finish and the polling task stops, together within one shutdown
    /// timeout counted from the moment shutdown begins.
    ///
    /// Fails with the polling task's error when it dies, which also shuts the server down so the
    /// process cannot go on serving a model that no longer follows the repository. Dropping the
    /// returned future cancels the token, so the polling task never outlives it.
    pub async fn serve(self, stop: impl Future<Output = ()>) -> Result<(), ServerError> {
        let Self { listener, router, shutdown, timeout, polling } = self;
        let _cancel_on_drop = shutdown.clone().drop_guard();
        let poller = polling.map(|p| {
            let token = shutdown.clone();
            tokio::spawn(async move {
                let ended = refresh::poll(p.app, p.watcher, p.state, p.period, p.home, token.clone()).await;
                token.cancel();
                ended
            })
        });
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
                Ok(joined) => joined?,
                Err(_) => Err(ServerError::RefreshStuck(timeout)),
            }
        };
        let (served, polled) = tokio::join!(drain, stop_poller);
        served.and(polled)
    }
}

/// The whole server: `prepare`, then serve until `stop` resolves.
pub async fn run(config: ServerConfig, stop: impl Future<Output = ()>) -> Result<(), ServerError> {
    prepare(&config).await?.serve(stop).await
}
