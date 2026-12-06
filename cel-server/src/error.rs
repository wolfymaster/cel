use std::io;
use std::path::PathBuf;
use std::time::Duration;

use cel_app::{Error as AppError, LayerStoreKind};
use cel_core::{Error as CoreError, Id};
use thiserror::Error;
use tokio::task::JoinError;
use tracing_subscriber::filter::ParseError;

use crate::layout::NodeKey;
use crate::logging::LOG_ENV;

/// Every way the server can fail: bad flags, bad layout config, a layout or render that cannot be
/// drawn, logging setup and the run itself. One enum for the crate, so callers match in one place.
#[derive(Debug, Error)]
pub enum Error {
    #[error("--layer: {0}")]
    Layers(#[source] Box<AppError>),
    #[error("exactly one of --base, --repo and --project is required")]
    ModelSource,
    #[error("--registry needs a user config directory: set XDG_CONFIG_HOME or HOME, or name the file")]
    NoRegistryPath,
    #[error("--data-dir {0:?} must be an absolute path")]
    DataDirNotAbsolute(PathBuf),
    #[error("project registry: {0}")]
    Registry(#[source] Box<AppError>),
    #[error("{flag} {path:?} is not a directory")]
    RepoPath { flag: &'static str, path: PathBuf },
    #[error("--layer-store {0} needs --repo or --project: only a repository can hold layer state")]
    LayerStoreNeedsRepo(LayerStoreKind),
    #[error("--store needs --project: --repo always serves the project's own .cel/ and --base reads fixed sources")]
    StoreNeedsProject,
    #[error("--branch needs --project: --repo serves the project's own .cel/ and --base has no store")]
    BranchNeedsProject,
    #[error(
        "{flag} needs the in-repo store, but the model is kept in {store}: the uncommitted .cel/ of a checkout is not part of that store"
    )]
    FlagNeedsInRepo { flag: &'static str, store: String },
    #[error("--store: {0}")]
    Store(#[source] Box<AppError>),
    #[error("--branch: {0}")]
    Branch(#[source] Box<AppError>),
    #[error("repo options: {0}")]
    Repo(#[source] Box<AppError>),
    #[error("--allow-host {0:?} must be a bare host name or address, without scheme, path or spaces")]
    AllowedHost(String),

    #[error("layout config {0} must be finite and positive")]
    LayoutNotPositive(&'static str),
    #[error("layout config {0} must be finite and not negative")]
    LayoutNegative(&'static str),
    #[error("layout config max_node_width must hold min_node_width and one character between the paddings")]
    LayoutWidthRange,
    #[error("layout config {0} must be at least 1")]
    LayoutZero(&'static str),
    #[error("edge endpoint {0} is not a member of the level it is drawn on")]
    UnknownEndpoint(NodeKey),
    #[error("container {0} has no level of its own")]
    MissingLevel(NodeKey),
    #[error("containers nest deeper than the configured depth below {0:?}")]
    TooDeep(Option<NodeKey>),
    #[error("the layout tree has inner levels but no outermost one")]
    NoOutermostLevel,
    #[error("layout engine returned {got} {what} for {expected}")]
    EngineShape { what: &'static str, expected: usize, got: usize },
    #[error("layout engine produced a non-finite coordinate")]
    NonFinite,
    #[error("layered layout failed: {0}")]
    Layered(#[from] graphlay::LayoutError),

    #[error("no layout position for node {0}")]
    MissingPosition(NodeKey),
    #[error("no route for the edge from {0} to {1}")]
    MissingRoute(NodeKey, NodeKey),
    #[error("no diagram lists node {0}")]
    MissingNodeStatus(Id),
    #[error("no diagram lists edge {0}")]
    MissingEdgeStatus(Id),

    #[error("signals are not valid: {0}")]
    BadSignals(String),
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error(transparent)]
    App(#[from] AppError),
    #[error("render task failed: {0}")]
    RenderTask(#[source] JoinError),
    #[error("impact task failed: {0}")]
    ImpactTask(#[source] JoinError),
    #[error("this server has no git repository to compare revisions in")]
    NoRepository,

    #[error("invalid {LOG_ENV}: {0}")]
    InvalidLogFilter(#[source] ParseError),
    #[error("invalid {LOG_ENV}: not valid unicode")]
    LogEnvNotUnicode,
    #[error("logging is already initialised: {0}")]
    LoggingAlreadyInitialised(#[source] Box<dyn std::error::Error + Send + Sync>),

    #[error("invalid stream config: {0}")]
    StreamConfig(&'static str),
    #[error("starting the app: {0}")]
    StartApp(#[source] Box<AppError>),
    #[error("cannot listen on {addr}: {source}")]
    Bind { addr: String, source: io::Error },
    #[error("server failed: {0}")]
    Serve(#[source] io::Error),
    #[error("server task failed: {0}")]
    ServerTask(#[source] JoinError),
    #[error("repository refresh task failed, so the served model would have gone stale: {0}")]
    RefreshTask(#[source] JoinError),
    #[error("a repository refresh was still running {0:?} after shutdown began")]
    RefreshStuck(Duration),
    #[error("connections still open {0:?} after the shutdown signal; forced exit")]
    ShutdownTimeout(Duration),
}
