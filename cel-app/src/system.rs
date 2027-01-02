use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cel_core::{Clock, Entropy};

use crate::app::App;
use crate::config::{AppConfig, LayerStoreKind, RepoConfig, StoreConfig};
use crate::error::Error;
use crate::facts::NeverMerged;
use crate::plans::PlanStore;
use crate::repo::GitRepo;
use crate::source::{NamedSource, SourceSpec, check_unique};
use crate::store::{BranchName, InMemoryLayerStore, LayerStore, ResolvedStore, Services, StoreEnv, StoreRegistry};
use crate::watcher::{RepoWatcher, SyncSettings};

/// Who the locks of a background pull are taken as when the environment names nobody.
const SERVER_LOCK_OWNER: &str = "cel-server";

/// The app as the server and MCP binaries run it.
pub type LiveApp = App<SystemClock, OsEntropy>;

/// The startup wiring the server binaries share: an in-memory store, the system clock and OS
/// randomness, the base loaded from `base`, and one layer per entry of `layers` loaded in order.
///
/// Fails with `DuplicateLayer` when two layers share a name (checked before anything is read),
/// with the clock, entropy or config errors of their constructors, with `BaseSource` when the base
/// cannot be loaded, and with `LayerSource` naming the layer whose source or name was rejected.
/// Both wrap the underlying error as `source`.
pub fn live_app(base: &SourceSpec, layers: &[NamedSource], config: AppConfig) -> Result<LiveApp, Error> {
    check_unique(layers)?;
    let app = App::new(
        Arc::new(InMemoryLayerStore::new()),
        Arc::new(NeverMerged),
        SystemClock::new()?,
        OsEntropy::new()?,
        config.clone(),
    )?;
    let base_source = base.clone().into_source(&config)?;
    app.load_base(&*base_source).map_err(|e| Error::BaseSource(Box::new(e)))?;
    for layer in layers {
        let wrap = |e| Error::LayerSource { layer: layer.name.clone(), source: Box::new(e) };
        let source = layer.spec.clone().into_source(&config).map_err(wrap)?;
        app.load_layer(&layer.name, &*source).map_err(wrap)?;
    }
    Ok(app)
}

/// The model store a repo-mode server runs over, resolved: which one, where its settings and
/// working copy come from, and the clock and randomness it shares with the rest of the process.
pub struct StoreWiring {
    pub resolved: ResolvedStore,
    pub env: StoreEnv,
    pub config: StoreConfig,
    pub services: Services,
    /// The store branch whose standing the server reports; the default branch when `None`.
    pub branch: Option<BranchName>,
}

/// What `live_repo_app` starts.
pub struct LiveRepo {
    pub app: LiveApp,
    pub watcher: RepoWatcher<SystemClock>,
    /// Plans and releases of the git directory that were not copied to the store, which already has
    /// different ones under those names.
    pub plans_left: Vec<String>,
}

/// The startup wiring of repo mode: the model store `wiring` names, the layer store
/// `repo_config.layer_store` names (in memory, or that store's own records, in which case the
/// layers of an earlier run are picked up again, and nothing is written to the project repository
/// unless that is where the store keeps them), plans kept where the store keeps
/// them or else in the git directory, the system clock and OS randomness, git facts for
/// `project`, and the first refresh already applied, so the base and the current branch layers are
/// loaded when this returns. The caller keeps the watcher and calls `refresh` whenever `due`.
///
/// Fails with the config and clock errors of the constructors, those of opening the store,
/// `InvalidConfig` when the working-tree layer is asked of a store that does not hold the
/// checked-out model, and whatever the first `refresh` fails with (no default branch, no `.cel/`
/// on it, an invalid base). Warnings of the first refresh are not returned; a legacy v0 base is
/// visible through `RepoWatcher::manifest` being `None`.
pub fn live_repo_app(
    project: GitRepo,
    wiring: StoreWiring,
    repo_config: RepoConfig,
    config: AppConfig,
) -> Result<LiveRepo, Error> {
    let StoreWiring { resolved, env, config: store_config, services, branch } = wiring;
    let models = StoreRegistry::builtin().open(
        &resolved.spec,
        project.clone(),
        resolved.working_copy,
        store_config.clone(),
        services.clone(),
    )?;
    let (plans, plans_left) = PlanStore::open(&*models, &project.common_git_dir()?)?;
    let store: Arc<dyn LayerStore> = match repo_config.layer_store {
        LayerStoreKind::Memory => Arc::new(InMemoryLayerStore::new()),
        LayerStoreKind::Store => models.layer_store()?,
    };
    let owner = env.user.unwrap_or_else(|| SERVER_LOCK_OWNER.to_owned());
    let base_services = services.clone();
    let mut watcher = RepoWatcher::new(project, models, repo_config, SystemClock::new()?)?.with_sync(SyncSettings {
        services,
        config: store_config,
        narration: config.narration,
        owner,
        branch,
    })?;
    let app = App::new(store, Arc::new(watcher.facts()), SystemClock::new()?, OsEntropy::new()?, config)?
        .with_plans(plans)
        .with_stored_base(watcher.stored_base(base_services.clone()))
        .with_pusher(watcher.layer_pusher(base_services)?);
    watcher.refresh(&app)?;
    Ok(LiveRepo { app, watcher, plans_left })
}

/// The wall clock, in milliseconds since the Unix epoch.
#[derive(Clone, Copy, Debug)]
pub struct SystemClock;

impl SystemClock {
    /// Reads the clock once and fails with `ClockBeforeEpoch` when it is set before 1970, so a
    /// misconfigured host stops at startup instead of stamping records with nonsense.
    pub fn new() -> Result<Self, Error> {
        SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| Error::ClockBeforeEpoch)?;
        Ok(Self)
    }
}

impl Clock for SystemClock {
    /// Milliseconds since the epoch. If the clock later jumps back before 1970 this returns 0
    /// rather than panicking; ids stay strictly increasing regardless (the id generator
    /// tolerates a backwards clock), and only record timestamps are wrong until the clock is
    /// fixed. A reading beyond `u64` saturates, which the id generator reports as
    /// `ClockOutOfRange`.
    fn now_millis(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
    }
}

/// Randomness from the operating system.
#[derive(Clone, Copy, Debug)]
pub struct OsEntropy;

impl OsEntropy {
    /// Draws once and fails with `EntropyUnavailable` when the OS cannot supply randomness, so a
    /// host without it stops at startup.
    pub fn new() -> Result<Self, Error> {
        Self.fill(&mut [0u8; 1])?;
        Ok(Self)
    }
}

impl Entropy for OsEntropy {
    /// Fills `buf` from the OS. A failure after a successful `new` means the OS randomness source
    /// vanished mid-run; it is returned, never papered over with zeros or stale bytes, which would
    /// hand out duplicate or guessable ids.
    fn fill(&mut self, buf: &mut [u8]) -> Result<(), cel_core::Error> {
        getrandom::fill(buf).map_err(|e| cel_core::Error::EntropyUnavailable(format!("operating system: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_system_clock_reads_a_plausible_time() {
        let clock = SystemClock::new().expect("clock");
        // 2020-01-01 in milliseconds; any working host is later.
        assert!(clock.now_millis() > 1_577_836_800_000);
    }

    #[test]
    fn test_os_entropy_fills_and_varies() {
        let mut entropy = OsEntropy::new().expect("entropy");
        let (mut a, mut b) = ([0u8; 16], [0u8; 16]);
        entropy.fill(&mut a).expect("fill");
        entropy.fill(&mut b).expect("fill");
        assert_ne!(a, b);
    }

    #[test]
    fn test_live_app_builds_with_system_sources() {
        use std::sync::Arc;

        use crate::{AppConfig, InMemoryLayerStore, NeverMerged};

        let app: LiveApp = App::new(
            Arc::new(InMemoryLayerStore::new()),
            Arc::new(NeverMerged),
            SystemClock::new().expect("clock"),
            OsEntropy::new().expect("entropy"),
            AppConfig::default(),
        )
        .expect("app");
        assert!(app.next_id().expect("first") < app.next_id().expect("second"));
    }
}
