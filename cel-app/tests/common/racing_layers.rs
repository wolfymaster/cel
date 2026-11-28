//! A layer store whose first writes lose a race: a rival write lands first, as the watcher's
//! refresh would, and the caller's write is refused as stale.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cel_app::{Error, LayerListing, LayerRecord, LayerStore, Pruned};

type Rival = Box<dyn Fn(&mut LayerRecord) + Send + Sync>;

pub struct RacingLayers {
    inner: Arc<dyn LayerStore>,
    conflicts_left: AtomicUsize,
    puts_seen: AtomicUsize,
    rival: Rival,
}

impl RacingLayers {
    /// The first `conflicts` puts to an existing layer are preceded by `rival` editing and storing the record they
    /// were based on, then refused with `StaleVersion`.
    pub fn new(
        inner: Arc<dyn LayerStore>,
        conflicts: usize,
        rival: impl Fn(&mut LayerRecord) + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner,
            conflicts_left: AtomicUsize::new(conflicts),
            puts_seen: AtomicUsize::new(0),
            rival: Box::new(rival),
        }
    }

    /// Makes the next `conflicts` puts lose their race, whatever came before.
    pub fn arm(&self, conflicts: usize) {
        self.conflicts_left.store(conflicts, Ordering::SeqCst);
    }

    pub fn puts_seen(&self) -> usize {
        self.puts_seen.load(Ordering::SeqCst)
    }
}

impl LayerStore for RacingLayers {
    fn get(&self, name: &str) -> Result<Option<LayerRecord>, Error> {
        self.inner.get(name)
    }

    fn list(&self) -> Result<LayerListing, Error> {
        self.inner.list()
    }

    fn put(&self, record: LayerRecord) -> Result<LayerRecord, Error> {
        if record.version == 0 {
            return self.inner.put(record);
        }
        self.puts_seen.fetch_add(1, Ordering::SeqCst);
        let lost =
            self.conflicts_left.try_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1)).is_ok();
        if !lost {
            return self.inner.put(record);
        }
        let mut current = self.inner.get(&record.name)?.expect("a put to race against an existing layer");
        (self.rival)(&mut current);
        let moved = self.inner.put(current)?;
        Err(Error::StaleVersion { name: record.name, expected: record.version, actual: moved.version })
    }

    fn remove(&self, name: &str) -> Result<LayerRecord, Error> {
        self.inner.remove(name)
    }

    fn remove_seen(&self, seen: &LayerRecord) -> Result<LayerRecord, Error> {
        self.inner.remove_seen(seen)
    }

    fn remove_branch(&self, name: &str) -> Result<LayerRecord, Error> {
        self.inner.remove_branch(name)
    }

    fn branch_layers(&self) -> Result<BTreeSet<String>, Error> {
        self.inner.branch_layers()
    }

    fn prune_orphans(&self, keep: &BTreeSet<String>) -> Result<Pruned, Error> {
        self.inner.prune_orphans(keep)
    }

    fn seed_from_remote(&self, source: &str) -> Result<Option<LayerRecord>, Error> {
        self.inner.seed_from_remote(source)
    }
}
