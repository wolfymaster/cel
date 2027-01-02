use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use cel_app::{
    AutoSync, BranchName, CommitAuthor, LayerStoreKind, NamedSource, ProjectRegistry, PushConfig, RepoConfig,
    SourceSpec, StoreEnv, StoreSpec, check_unique,
};
use clap::{ArgGroup, Parser};

use crate::error::Error;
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
#[derive(Clone, Debug, Parser)]
#[command(
    name = "cel-server",
    about = "Serves a cel model and its branch layers as a live diagram",
    group(ArgGroup::new("model").required(true).args(["base", "repo", "project", "registry"])),
)]
pub struct Cli {
    /// Model of main: a directory holding `.cel/`, or `<repo-dir>@<rev>` for `.cel/` at a git revision.
    /// Layers are fixed at startup. Exclusive with --repo.
    #[arg(long, value_name = "SOURCE")]
    pub base: Option<SourceSpec>,

    /// A branch layer, loaded from the same kinds of source as the base. Repeatable; only with --base.
    #[arg(long = "layer", value_name = "NAME=SOURCE", conflicts_with_all = ["repo", "project"])]
    pub layers: Vec<NamedSource>,

    /// Repo mode over the project's own `.cel/`: a directory inside a git work tree. The default
    /// branch is the base; every other branch whose `.cel/` differs from it and is not merged
    /// into it is a live read-only layer, found by polling. Whatever cel.toml or stores.toml
    /// choose is ignored. Exclusive with --base, --project and --store.
    #[arg(long, value_name = "PATH", conflicts_with = "store")]
    pub repo: Option<PathBuf>,

    /// Repo mode over the project at this directory, with the model kept where --store, else the
    /// project's cel.toml, else the user's stores.toml says, else in the project's own
    /// `.cel/`. Exclusive with --base and --repo.
    #[arg(long, value_name = "PATH")]
    pub project: Option<PathBuf>,

    /// Serve every project in the registry file `cel init` writes (default: `projects.toml` in the
    /// user's cel config directory) under `/p/<name>/`, picking up projects added or removed while
    /// running. Each project keeps its model where its own configuration says. Exclusive with
    /// --base, --repo, --project, --store and --branch; the polling and layer-store options apply to
    /// every project.
    #[arg(
        long,
        value_name = "FILE",
        num_args = 0..=1,
        default_missing_value = "",
        // The path parser refuses the empty value that stands for the user's own registry.
        value_parser = clap::builder::TypedValueParser::map(clap::builder::OsStringValueParser::new(), PathBuf::from),
        conflicts_with_all = ["base", "repo", "project", "store", "branch", "layers"],
    )]
    pub registry: Option<PathBuf>,

    /// Where the model is kept, as `<backend>:<location>` (in-repo, local-dir, hidden-refs,
    /// sidecar, object-store), instead of what the configuration files choose. Only with --project. A password in
    /// the location is refused.
    #[arg(long, value_name = "SPEC", conflicts_with = "base")]
    pub store: Option<String>,

    /// The store branch whose sync state the page header shows; the default branch when absent.
    /// Only with --project: --repo serves the project's own `.cel/`, which has no branches of its own.
    #[arg(long, value_name = "BRANCH", conflicts_with_all = ["base", "repo"])]
    pub branch: Option<String>,

    /// Name of the default branch, overriding the manifest and git's own hints. Only with --repo.
    #[arg(long, value_name = "BRANCH", conflicts_with = "base")]
    pub default_branch: Option<String>,

    /// Also offer remote-tracking branches (`origin/x`) as layers. Only with --repo.
    #[arg(long, conflicts_with = "base")]
    pub include_remote: bool,

    /// Also offer the uncommitted `.cel/` of the working tree as the layer `HEAD`. Only for the
    /// project's own `.cel/` (--repo, or --project with the in-repo store).
    #[arg(long, conflicts_with = "base")]
    pub include_working_tree: bool,

    /// Also read every linked worktree (`git worktree add`): a branch checked out in one is shown
    /// with its uncommitted `.cel/` edits, live within about a second of each write. Only with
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
    /// change, and without --sync never merges, records a conflict or pushes. Only with --repo or --project.
    #[arg(
        long,
        value_name = "SECS",
        conflicts_with = "base",
        value_parser = clap::value_parser!(u64).range(0..=MAX_FETCH_INTERVAL_SECS),
    )]
    pub fetch_interval: Option<u64>,

    /// Keep each stored model level with the store's remote (a bucket, a sidecar, hidden refs) in
    /// both directions: every fetch also merges what both sides changed, and what is changed here,
    /// plans and layers included, is sent within seconds and once more on shutdown. A conflict
    /// keeps the version here and holds that branch back until it is resolved. Fetches every 60
    /// seconds and keeps layer state in the store unless --fetch-interval and --layer-store say
    /// otherwise. A store without a remote, such as a project's own .cel/, has nothing to sync.
    #[arg(long, conflicts_with = "base")]
    pub sync: bool,

    /// Who the commits are by when a drafted layer is pushed to a new branch of the project's
    /// repository, for a model kept in the project's own `.cel/`. Without it layers are not pushed.
    /// Goes to `origin` when that has an ssh address. With --registry, only a project whose entry has a
    /// `push` address is pushed, and only there.
    #[arg(long, value_name = "NAME <EMAIL>", conflicts_with = "base")]
    pub push_author: Option<CommitAuthor>,

    /// Where layer state (lifecycle, specs, drafted changes) is kept: `memory`, lost on restart
    /// (default), or `store`, in the chosen model store's own place (refs of the project
    /// repository for the in-repo and hidden-refs stores, of the sidecar's clone, or a directory
    /// for local-dir) so it survives restarts; `git` is an alias of `store`. Only with --repo or
    /// --project.
    #[arg(long, value_name = "STORE", conflicts_with = "base")]
    pub layer_store: Option<LayerStoreKind>,

    #[arg(long, value_name = "ADDR", default_value = DEFAULT_BIND)]
    pub bind: SocketAddr,

    /// Extra `Host` header values the MCP endpoint and changes made on the page are accepted under,
    /// besides loopback and the bind address.
    /// Needed when a non-loopback server is reached under another name.
    #[arg(long = "allow-host", value_name = "HOST")]
    pub allowed_hosts: Vec<String>,

    /// Where the server keeps the clones and models of the projects registered over MCP; an
    /// absolute path. Without it `register_project` is refused. Only with --registry.
    #[arg(long, value_name = "DIR", requires = "registry")]
    pub data_dir: Option<PathBuf>,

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
    /// Every project the registry `file` lists, each served like `Repo` over its own store choice
    /// and followed while the file changes.
    Registry { file: PathBuf, config: RepoConfig, env: StoreEnv, hub: HubConfig, data_dir: Option<PathBuf> },
}

/// Tunables of a server hosting several projects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HubConfig {
    /// How often the registry file is read for changes.
    pub registry_poll: Duration,
    /// How long a project that failed to start waits before the next attempt, when the registry has
    /// not changed in the meantime.
    pub retry_interval: Duration,
    /// How long a clone for a registration may take before it is given up on.
    pub clone_timeout: Duration,
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            registry_poll: DEFAULT_REGISTRY_POLL,
            retry_interval: DEFAULT_PROJECT_RETRY,
            clone_timeout: DEFAULT_CLONE_TIMEOUT,
        }
    }
}

/// How often `--sync` fetches when `--fetch-interval` does not say.
const DEFAULT_SYNC_FETCH_INTERVAL: Duration = Duration::from_secs(60);
const DEFAULT_REGISTRY_POLL: Duration = Duration::from_secs(2);
const DEFAULT_PROJECT_RETRY: Duration = Duration::from_secs(30);
/// A large repository over a home network; longer than this is more likely stuck than slow.
const DEFAULT_CLONE_TIMEOUT: Duration = Duration::from_secs(300);

/// Which model store a repo-mode server reads.
#[derive(Clone, Debug, PartialEq)]
pub struct StoreChoice {
    /// What `--store` named; `None` leaves the choice to cel.toml and stores.toml.
    pub spec: Option<StoreSpec>,
    /// `--repo`: the project's own `.cel/`, whatever the configuration files say.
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

impl ServerConfig {
    /// Checks what spans the arguments of `cli`. `env` is the process environment the model store
    /// is resolved in (home directory, credentials for remotes), read once by the caller.
    pub fn from_cli(cli: Cli, env: StoreEnv) -> Result<Self, Error> {
        if let Some(file) = &cli.registry {
            return Self::registry_from_cli(&cli, file, env);
        }
        // Checked first: it reads fields the arms below move out of `cli`. --base conflicts with
        // every option it reads, so it sees only defaults then.
        let repo_options = repo_config(&cli)?;
        let (repo, in_repo) = match (cli.repo, cli.project) {
            (Some(path), None) => (Some(path), true),
            (None, project) => (project, false),
            // Clap's group prevents this for parsed arguments; a hand-built `Cli` can still get here.
            (Some(_), Some(_)) => return Err(Error::ModelSource),
        };
        let source = match (cli.base, repo) {
            (Some(base), None) => {
                if cli.store.is_some() {
                    return Err(Error::StoreNeedsProject);
                }
                if cli.branch.is_some() {
                    return Err(Error::BranchNeedsProject);
                }
                if let Some(kind @ LayerStoreKind::Store) = cli.layer_store {
                    return Err(Error::LayerStoreNeedsRepo(kind));
                }
                check_unique(&cli.layers).map_err(|e| Error::Layers(Box::new(e)))?;
                ModelSource::Fixed { base, layers: cli.layers }
            }
            (None, Some(path)) => {
                if !path.is_dir() {
                    let flag = if in_repo { "--repo" } else { "--project" };
                    return Err(Error::RepoPath { flag, path });
                }
                if in_repo && cli.store.is_some() {
                    return Err(Error::StoreNeedsProject);
                }
                if in_repo && cli.branch.is_some() {
                    return Err(Error::BranchNeedsProject);
                }
                let spec = cli.store.as_deref().map(str::parse).transpose().map_err(|e| Error::Store(Box::new(e)))?;
                let branch =
                    cli.branch.as_deref().map(str::parse).transpose().map_err(|e| Error::Branch(Box::new(e)))?;
                let store = Box::new(StoreChoice { spec, in_repo, branch, env });
                ModelSource::Repo { path, config: repo_options, store }
            }
            // Clap's group prevents this for parsed arguments; a hand-built `Cli` can still get here.
            _ => return Err(Error::ModelSource),
        };
        Self::finish(cli.allowed_hosts, cli.bind, cli.shutdown_timeout, source)
    }

    fn registry_from_cli(cli: &Cli, file: &std::path::Path, env: StoreEnv) -> Result<Self, Error> {
        // `--registry` alone leaves the value empty: the user's own registry.
        let file = if file.as_os_str().is_empty() {
            ProjectRegistry::path(&env).ok_or(Error::NoRegistryPath)?
        } else {
            file.to_path_buf()
        };
        let config = repo_config(cli)?;
        let data_dir = match &cli.data_dir {
            Some(dir) if !dir.is_absolute() => return Err(Error::DataDirNotAbsolute(dir.clone())),
            other => other.clone(),
        };
        Self::finish(
            cli.allowed_hosts.clone(),
            cli.bind,
            cli.shutdown_timeout,
            ModelSource::Registry { file, config, env, hub: HubConfig::default(), data_dir },
        )
    }

    fn finish(
        allowed_hosts: Vec<String>,
        bind: SocketAddr,
        shutdown_timeout: u64,
        source: ModelSource,
    ) -> Result<Self, Error> {
        if let Some(bad) = allowed_hosts.iter().find(|h| h.is_empty() || h.contains(['/', ' ', '@'])) {
            return Err(Error::AllowedHost(bad.clone()));
        }
        Ok(Self {
            source,
            bind,
            allowed_hosts,
            shutdown_timeout: Duration::from_secs(shutdown_timeout),
            layout: LayoutConfig::default(),
            stream: StreamConfig::default(),
        })
    }
}

/// The polling, fetching and layer-store options of `cli`, checked.
fn repo_config(cli: &Cli) -> Result<RepoConfig, Error> {
    let defaults = RepoConfig::default();
    let config = RepoConfig {
        poll_interval: cli.poll_interval.map_or(defaults.poll_interval, Duration::from_secs),
        include_remote: cli.include_remote,
        include_working_tree: cli.include_working_tree,
        include_worktrees: cli.include_worktrees,
        default_branch: cli.default_branch.clone(),
        // 0 turns fetching off.
        fetch_interval: match cli.fetch_interval {
            None if cli.sync => Some(DEFAULT_SYNC_FETCH_INTERVAL),
            secs => secs.filter(|secs| *secs > 0).map(Duration::from_secs),
        },
        auto_sync: cli.sync.then(AutoSync::default),
        push: cli.push_author.clone().map(|author| PushConfig { author, address: None }),
        // Layers kept in memory would never be sent.
        layer_store: cli.layer_store.unwrap_or(if cli.sync { LayerStoreKind::Store } else { defaults.layer_store }),
        ..defaults
    };
    config.validate().map_err(|e| Error::Repo(Box::new(e)))?;
    Ok(config)
}
