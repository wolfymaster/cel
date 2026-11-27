use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use canvas_core::{Clock, Entropy};

use crate::app::App;
use crate::config::{AppConfig, LayerStoreKind, RepoConfig, StoreConfig};
use crate::error::Error;
use crate::facts::NeverMerged;
use crate::repo::GitRepo;
use crate::source::{NamedSource, SourceSpec, check_unique};
use crate::store::{BackendId, InMemoryLayerStore, LayerStore, Services, StoreRegistry, StoreSpec};
use crate::watcher::RepoWatcher;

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

/// The startup wiring of repo mode: the layer store `repo_config.layer_store` names (in memory, or
/// the in-repo model store's own, in which case the layers of an earlier run are picked up
/// again), the system clock and OS randomness, git
/// facts for the repository at `repo`, and the first refresh already applied, so the base and the
/// current branch layers are loaded when this returns. The caller keeps the watcher and calls
/// `refresh` whenever `due`.
///
/// Fails with the config and clock errors of the constructors, `InvalidRepo` when `repo` is not
/// a git work tree, and whatever the first `refresh` fails with (no default branch, no `.canvas/`
/// on it, an invalid base). Warnings of the first refresh are not returned; a legacy v0 base is
/// visible through `RepoWatcher::manifest` being `None`.
pub fn live_repo_app(
    repo: &Path,
    repo_config: RepoConfig,
    config: AppConfig,
) -> Result<(LiveApp, RepoWatcher<SystemClock>), Error> {
    let repo = GitRepo::new(repo, &config, &repo_config)?;
    let store: Arc<dyn LayerStore> = match repo_config.layer_store {
        LayerStoreKind::Memory => Arc::new(InMemoryLayerStore::new()),
        LayerStoreKind::Store => {
            let spec = StoreSpec::new(BackendId::IN_REPO.as_str(), "")?;
            let models = StoreRegistry::builtin().open(
                &spec,
                repo.clone(),
                None,
                StoreConfig::default(),
                Services::new(SystemClock::new()?, OsEntropy::new()?),
            )?;
            models.layer_store()?
        }
    };
    let mut watcher = RepoWatcher::new(repo, repo_config, SystemClock::new()?)?;
    let app = App::new(store, Arc::new(watcher.facts()), SystemClock::new()?, OsEntropy::new()?, config)?;
    watcher.refresh(&app)?;
    Ok((app, watcher))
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
        let mut probe = [0u8; 1];
        getrandom::fill(&mut probe).map_err(|e| Error::EntropyUnavailable(e.to_string()))?;
        Ok(Self)
    }
}

impl Entropy for OsEntropy {
    /// Fills `buf` from the OS. `Entropy` cannot return an error, and the alternatives (zeros or
    /// stale bytes) would hand out duplicate or guessable ids, so a failure after a successful
    /// `new` panics: it means the OS randomness source vanished mid-run, and stopping is safer
    /// than continuing in that state.
    fn fill(&mut self, buf: &mut [u8]) {
        if let Err(e) = getrandom::fill(buf) {
            panic!("operating system randomness failed after startup probe: {e}");
        }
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
        entropy.fill(&mut a);
        entropy.fill(&mut b);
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
