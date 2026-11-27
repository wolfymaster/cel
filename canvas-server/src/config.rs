use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use canvas_app::{
    BranchName, Error as AppError, LayerStoreKind, NamedSource, RepoConfig, SourceSpec, StoreEnv, StoreSpec,
    check_unique,
};
use clap::{ArgGroup, Parser};
use thiserror::Error;

use crate::layout::LayoutConfig;

pub const DEFAULT_BIND: &str = "127.0.0.1:7878";
/// How long open connections get to finish after a shutdown signal before the server gives up on them.
pub const DEFAULT_SHUTDOWN_TIMEOUT_SECS: u64 = 10;
/// Longest shutdown wait accepted; a typo like 100000 should not turn a stuck exit into a hang.
pub const MAX_SHUTDOWN_TIMEOUT_SECS: u64 = 300;

/// Longest repo poll interval accepted; a typo like 100000 would make branches look frozen for a day.
pub const MAX_POLL_INTERVAL_SECS: u64 = 3600;

/// Longest fetch interval accepted: a day. Larger values are almost certainly a typo for seconds.
pub const MAX_FETCH_INTERVAL_SECS: u64 = 86_400;

const DEFAULT_SSE_KEEP_ALIVE: Duration = Duration::from_secs(15);
const DEFAULT_STREAM_QUEUE: usize = 64;

/// Raw command line. Sources and layer names are parsed by clap through their `FromStr`;
/// `ServerConfig::from_cli` checks what spans arguments.
#[derive(Debug, Parser)]
#[command(
    name = "canvas-server",
    about = "Serves a canvas model and its branch layers as a live diagram",
    group(ArgGroup::new("model").required(true).args(["base", "repo", "project"])),
)]
pub struct Cli {
    /// Model of main: a directory holding `.canvas/`, or `<repo-dir>@<rev>` for `.canvas/` at a git revision.
    /// Layers are fixed at startup. Exclusive with --repo.
    #[arg(long, value_name = "SOURCE")]
    pub base: Option<SourceSpec>,

    /// A branch layer, loaded from the same kinds of source as the base. Repeatable; only with --base.
    #[arg(long = "layer", value_name = "NAME=SOURCE", conflicts_with_all = ["repo", "project"])]
    pub layers: Vec<NamedSource>,

    /// Repo mode over the project's own `.canvas/`: a directory inside a git work tree. The default
    /// branch is the base; every other branch whose `.canvas/` differs from it and is not merged
    /// into it is a live read-only layer, found by polling. Whatever canvas.toml or stores.toml
    /// choose is ignored. Exclusive with --base, --project and --store.
    #[arg(long, value_name = "PATH", conflicts_with = "store")]
    pub repo: Option<PathBuf>,

    /// Repo mode over the project at this directory, with the model kept where --store, else the
    /// project's canvas.toml, else the user's stores.toml says, else in the project's own
    /// `.canvas/`. Exclusive with --base and --repo.
    #[arg(long, value_name = "PATH")]
    pub project: Option<PathBuf>,

    /// Where the model is kept, as `<backend>:<location>` (in-repo, local-dir, hidden-refs,
    /// sidecar), instead of what the configuration files choose. Only with --project. A password in
    /// the location is refused.
    #[arg(long, value_name = "SPEC", conflicts_with = "base")]
    pub store: Option<String>,

    /// The store branch whose sync state the page header shows; the default branch when absent.
    /// Only with --project: --repo serves the project's own `.canvas/`, which has no branches of its own.
    #[arg(long, value_name = "BRANCH", conflicts_with_all = ["base", "repo"])]
    pub branch: Option<String>,

    /// Name of the default branch, overriding the manifest and git's own hints. Only with --repo.
    #[arg(long, value_name = "BRANCH", conflicts_with = "base")]
    pub default_branch: Option<String>,

    /// Also offer remote-tracking branches (`origin/x`) as layers. Only with --repo.
    #[arg(long, conflicts_with = "base")]
    pub include_remote: bool,

    /// Also offer the uncommitted `.canvas/` of the working tree as the layer `HEAD`. Only for the
    /// project's own `.canvas/` (--repo, or --project with the in-repo store).
    #[arg(long, conflicts_with = "base")]
    pub include_working_tree: bool,

    /// Also read every linked worktree (`git worktree add`): a branch checked out in one is shown
    /// with its uncommitted `.canvas/` edits, live within about a second of each write. Only with
    /// --repo.
    #[arg(long, conflicts_with = "base")]
    pub include_worktrees: bool,

    /// Seconds between two polls of the repository; 1 to 3600, default 2. Only with --repo.
    #[arg(
        long,
        value_name = "SECS",
        conflicts_with = "base",
        value_parser = clap::value_parser!(u64).range(1..=MAX_POLL_INTERVAL_SECS),
    )]
    pub poll_interval: Option<u64>,

    /// Seconds between two fetches of `origin`, so branches pushed by others show up as layers;
    /// 0 to 86400, default 0, which never fetches. For a store with a remote each fetch also
    /// fast-forwards the stored models: it adopts what the remote changed on a branch you did not
    /// change, and never merges, records a conflict or pushes. Only with --repo or --project.
    #[arg(
        long,
        value_name = "SECS",
        conflicts_with = "base",
        value_parser = clap::value_parser!(u64).range(0..=MAX_FETCH_INTERVAL_SECS),
    )]
    pub fetch_interval: Option<u64>,

    /// Where layer state (lifecycle, specs, drafted changes) is kept: `memory`, lost on restart
    /// (default), or `store`, in the chosen model store's own place (refs of the project
    /// repository for the in-repo and hidden-refs stores, of the sidecar's clone, or a directory
    /// for local-dir) so it survives restarts; `git` is an alias of `store`. Only with --repo or
    /// --project.
    #[arg(long, value_name = "STORE", conflicts_with = "base")]
    pub layer_store: Option<LayerStoreKind>,

    #[arg(long, value_name = "ADDR", default_value = DEFAULT_BIND)]
    pub bind: SocketAddr,

    /// Extra `Host` header values the MCP endpoint accepts besides loopback and the bind address.
    /// Needed when a non-loopback server is reached under another name.
    #[arg(long = "allow-host", value_name = "HOST")]
    pub allowed_hosts: Vec<String>,

    /// Seconds to wait for open connections after SIGINT or SIGTERM.
    #[arg(
        long,
        value_name = "SECS",
        default_value_t = DEFAULT_SHUTDOWN_TIMEOUT_SECS,
        value_parser = clap::value_parser!(u64).range(1..=MAX_SHUTDOWN_TIMEOUT_SECS),
    )]
    pub shutdown_timeout: u64,
}

/// Tunables of one SSE stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamConfig {
    /// Interval of the comment lines that keep idle connections open through proxies.
    pub keep_alive: Duration,
    /// Events queued for a slow client before its stream task waits for it.
    pub queue: usize,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self { keep_alive: DEFAULT_SSE_KEEP_ALIVE, queue: DEFAULT_STREAM_QUEUE }
    }
}

impl StreamConfig {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.keep_alive.is_zero() {
            return Err("stream keep_alive must be greater than zero");
        }
        if self.queue == 0 {
            return Err("stream queue must be greater than zero");
        }
        Ok(())
    }
}

/// Where the served model comes from.
#[derive(Clone, Debug, PartialEq)]
pub enum ModelSource {
    /// A base and branch layers fixed at startup.
    Fixed { base: SourceSpec, layers: Vec<NamedSource> },
    /// The default branch of a git repository as the base, other branches as layers kept current by
    /// polling, the models read from `store`.
    Repo { path: PathBuf, config: RepoConfig, store: Box<StoreChoice> },
}

/// Which model store a repo-mode server reads.
#[derive(Clone, Debug, PartialEq)]
pub struct StoreChoice {
    /// What `--store` named; `None` leaves the choice to canvas.toml and stores.toml.
    pub spec: Option<StoreSpec>,
    /// `--repo`: the project's own `.canvas/`, whatever the configuration files say.
    pub in_repo: bool,
    /// `--branch`: the store branch whose sync state is shown.
    pub branch: Option<BranchName>,
    /// The process environment the choice is resolved in.
    pub env: StoreEnv,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ServerConfig {
    pub source: ModelSource,
    pub bind: SocketAddr,
    pub allowed_hosts: Vec<String>,
    pub shutdown_timeout: Duration,
    pub layout: LayoutConfig,
    pub stream: StreamConfig,
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("--layer: {0}")]
    Layers(#[source] Box<AppError>),
    #[error("exactly one of --base, --repo and --project is required")]
    ModelSource,
    #[error("{flag} {path:?} is not a directory")]
    RepoPath { flag: &'static str, path: PathBuf },
    #[error("--layer-store {0} needs --repo or --project: only a repository can hold layer state")]
    LayerStoreNeedsRepo(LayerStoreKind),
    #[error("--store needs --project: --repo always serves the project's own .canvas/ and --base reads fixed sources")]
    StoreNeedsProject,
    #[error("--branch needs --project: --repo serves the project's own .canvas/ and --base has no store")]
    BranchNeedsProject,
    #[error(
        "{flag} needs the in-repo store, but the model is kept in {store}: the uncommitted .canvas/ of a checkout is not part of that store"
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
}

impl ServerConfig {
    /// Checks what spans the arguments of `cli`. `env` is the process environment the model store
    /// is resolved in (home directory, credentials for remotes), read once by the caller.
    pub fn from_cli(cli: Cli, env: StoreEnv) -> Result<Self, ConfigError> {
        let (repo, in_repo) = match (cli.repo, cli.project) {
            (Some(path), None) => (Some(path), true),
            (None, project) => (project, false),
            // Clap's group prevents this for parsed arguments; a hand-built `Cli` can still get here.
            (Some(_), Some(_)) => return Err(ConfigError::ModelSource),
        };
        let source = match (cli.base, repo) {
            (Some(base), None) => {
                if cli.store.is_some() {
                    return Err(ConfigError::StoreNeedsProject);
                }
                if cli.branch.is_some() {
                    return Err(ConfigError::BranchNeedsProject);
                }
                if let Some(kind @ LayerStoreKind::Store) = cli.layer_store {
                    return Err(ConfigError::LayerStoreNeedsRepo(kind));
                }
                check_unique(&cli.layers).map_err(|e| ConfigError::Layers(Box::new(e)))?;
                ModelSource::Fixed { base, layers: cli.layers }
            }
            (None, Some(path)) => {
                if !path.is_dir() {
                    let flag = if in_repo { "--repo" } else { "--project" };
                    return Err(ConfigError::RepoPath { flag, path });
                }
                if in_repo && cli.store.is_some() {
                    return Err(ConfigError::StoreNeedsProject);
                }
                if in_repo && cli.branch.is_some() {
                    return Err(ConfigError::BranchNeedsProject);
                }
                let spec =
                    cli.store.as_deref().map(str::parse).transpose().map_err(|e| ConfigError::Store(Box::new(e)))?;
                let branch =
                    cli.branch.as_deref().map(str::parse).transpose().map_err(|e| ConfigError::Branch(Box::new(e)))?;
                let store = Box::new(StoreChoice { spec, in_repo, branch, env });
                let defaults = RepoConfig::default();
                let config = RepoConfig {
                    poll_interval: cli.poll_interval.map_or(defaults.poll_interval, Duration::from_secs),
                    include_remote: cli.include_remote,
                    include_working_tree: cli.include_working_tree,
                    include_worktrees: cli.include_worktrees,
                    default_branch: cli.default_branch,
                    // 0 turns fetching off.
                    fetch_interval: cli.fetch_interval.filter(|secs| *secs > 0).map(Duration::from_secs),
                    layer_store: cli.layer_store.unwrap_or(defaults.layer_store),
                    ..defaults
                };
                config.validate().map_err(|e| ConfigError::Repo(Box::new(e)))?;
                ModelSource::Repo { path, config, store }
            }
            // Clap's group prevents this for parsed arguments; a hand-built `Cli` can still get here.
            _ => return Err(ConfigError::ModelSource),
        };
        if let Some(bad) = cli.allowed_hosts.iter().find(|h| h.is_empty() || h.contains(['/', ' ', '@'])) {
            return Err(ConfigError::AllowedHost(bad.clone()));
        }
        Ok(Self {
            source,
            bind: cli.bind,
            allowed_hosts: cli.allowed_hosts,
            shutdown_timeout: Duration::from_secs(cli.shutdown_timeout),
            layout: LayoutConfig::default(),
            stream: StreamConfig::default(),
        })
    }
}
