use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use crate::error::Error;

const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_EVENT_CAPACITY: usize = 256;
/// Each queued event is held until the slowest subscriber reads it, so the capacity bounds memory.
pub const MAX_EVENT_CAPACITY: usize = 65_536;
const DEFAULT_SEARCH_LIMIT: usize = 50;
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);
const DEFAULT_READ_CACHE_ENTRIES: usize = 64;
/// Writing a model takes milliseconds; five minutes only matters to free a lock a crash left.
const DEFAULT_LOCK_TTL: Duration = Duration::from_secs(300);
/// Rebased code usually moves by a handful of commits; scanning more than this costs more than a
/// stale-model warning is worth.
const DEFAULT_MAX_REBASE_SCAN: usize = 500;
/// A fetch over a slow link may take a while, but one that takes this long is stuck.
const DEFAULT_FETCH_TIMEOUT: Duration = Duration::from_secs(60);

/// Tunables of the app layer. `Default` holds the production values; `App::new` rejects a config
/// that fails `validate`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppConfig {
    /// Deadline for each git subprocess; the process is killed when it passes.
    pub git_timeout: Duration,
    /// Events a slow subscriber may lag behind before it starts losing the oldest; at most
    /// `MAX_EVENT_CAPACITY`.
    pub event_capacity: usize,
    /// Most hits `App::search` returns.
    pub search_limit: usize,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            git_timeout: DEFAULT_GIT_TIMEOUT,
            event_capacity: DEFAULT_EVENT_CAPACITY,
            search_limit: DEFAULT_SEARCH_LIMIT,
        }
    }
}

impl AppConfig {
    /// Fails when a value would make the app misbehave: a zero timeout kills every git call, a
    /// zero event capacity is refused by the channel, an enormous one is unbounded memory, a zero
    /// search limit hides every hit.
    pub fn validate(&self) -> Result<(), Error> {
        if self.git_timeout.is_zero() {
            return Err(Error::InvalidConfig("git_timeout must be greater than zero"));
        }
        if self.event_capacity == 0 {
            return Err(Error::InvalidConfig("event_capacity must be greater than zero"));
        }
        if self.event_capacity > MAX_EVENT_CAPACITY {
            return Err(Error::InvalidConfig("event_capacity must not exceed MAX_EVENT_CAPACITY"));
        }
        if self.search_limit == 0 {
            return Err(Error::InvalidConfig("search_limit must be greater than zero"));
        }
        Ok(())
    }
}

/// Where repo mode keeps the layers' lifecycle state, specs and drafted changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LayerStoreKind {
    /// In process memory: gone when the process exits.
    #[default]
    Memory,
    /// Hidden refs in the repository itself (`GitLayerStore`): survives restarts.
    Git,
}

impl FromStr for LayerStoreKind {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Error> {
        match input {
            "memory" => Ok(Self::Memory),
            "git" => Ok(Self::Git),
            other => Err(Error::UnknownLayerStore(other.to_owned())),
        }
    }
}

impl fmt::Display for LayerStoreKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Memory => "memory",
            Self::Git => "git",
        })
    }
}

/// Tunables of the model stores. `Default` holds the production values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreConfig {
    /// How long a writer's lock on a branch holds before another writer may take it over, which
    /// is what frees a branch after a writer died holding the lock.
    pub lock_ttl: Duration,
    /// Most project commits `freshness` compares by patch id when it looks for a rebased copy of
    /// the commit a model describes; a copy further back than this is not found.
    pub max_rebase_scan: usize,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self { lock_ttl: DEFAULT_LOCK_TTL, max_rebase_scan: DEFAULT_MAX_REBASE_SCAN }
    }
}

impl StoreConfig {
    /// Fails when a zero TTL would make every lock expire at once.
    pub fn validate(&self) -> Result<(), Error> {
        if self.lock_ttl.is_zero() {
            return Err(Error::InvalidConfig("lock_ttl must be greater than zero"));
        }
        if self.max_rebase_scan == 0 {
            return Err(Error::InvalidConfig("max_rebase_scan must be greater than zero"));
        }
        Ok(())
    }
}

/// Tunables of repo mode: how often the repository is polled and what counts as a layer. Git
/// deadlines come from `AppConfig::git_timeout`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoConfig {
    /// Minimum time between two refreshes, as `RepoWatcher::due` measures it.
    pub poll_interval: Duration,
    /// Also consider remote-tracking branches (`origin/x`) as layers.
    pub include_remote: bool,
    /// Also expose the uncommitted `.canvas/` of the working tree as a layer.
    pub include_working_tree: bool,
    /// Names the default branch, overriding the manifest and git's own hints.
    pub default_branch: Option<String>,
    /// Most `.canvas/` trees kept in memory, each keyed by its tree hash; the oldest is evicted.
    pub read_cache_entries: usize,
    /// Minimum time between two fetches of `origin`, as `RepoWatcher::refresh` measures it on its
    /// injected clock; `None` never fetches. Fetching is the only network access and it never
    /// pushes. Each fetch prunes remote-tracking branches that vanished upstream.
    pub fetch_interval: Option<Duration>,
    /// Deadline for one fetch; the process is killed when it passes.
    pub fetch_timeout: Duration,
    /// Where layer records live. `Git` writes under `refs/canvas/` in the repository.
    pub layer_store: LayerStoreKind,
}

impl Default for RepoConfig {
    fn default() -> Self {
        Self {
            poll_interval: DEFAULT_POLL_INTERVAL,
            include_remote: false,
            include_working_tree: false,
            default_branch: None,
            read_cache_entries: DEFAULT_READ_CACHE_ENTRIES,
            fetch_interval: None,
            fetch_timeout: DEFAULT_FETCH_TIMEOUT,
            layer_store: LayerStoreKind::default(),
        }
    }
}

impl RepoConfig {
    /// Fails when a zero interval would poll or fetch in a busy loop, a zero cache could never hold
    /// the tree it just read, a zero fetch timeout kills every fetch, or the default branch
    /// override is blank or looks like a git option.
    pub fn validate(&self) -> Result<(), Error> {
        if self.poll_interval.is_zero() {
            return Err(Error::InvalidConfig("poll_interval must be greater than zero"));
        }
        if self.fetch_interval.is_some_and(|interval| interval.is_zero()) {
            return Err(Error::InvalidConfig("fetch_interval must be greater than zero, or None to never fetch"));
        }
        if self.fetch_timeout.is_zero() {
            return Err(Error::InvalidConfig("fetch_timeout must be greater than zero"));
        }
        if self.read_cache_entries == 0 {
            return Err(Error::InvalidConfig("read_cache_entries must be greater than zero"));
        }
        if let Some(name) = &self.default_branch
            && (name.trim().is_empty() || name.starts_with('-'))
        {
            return Err(Error::InvalidConfig("default_branch must not be blank or start with '-'"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_store_config_defaults_validate_and_zero_ttl_fails() {
        assert!(StoreConfig::default().validate().is_ok());
        let zero = StoreConfig { lock_ttl: Duration::ZERO, ..StoreConfig::default() };
        assert!(matches!(zero.validate(), Err(Error::InvalidConfig(_))));
        let no_scan = StoreConfig { max_rebase_scan: 0, ..StoreConfig::default() };
        assert!(matches!(no_scan.validate(), Err(Error::InvalidConfig(_))));
    }
}
