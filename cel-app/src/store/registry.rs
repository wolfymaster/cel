//! Backends by stable id: a new store is a new factory here, not a branch at the call sites.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use super::bucket::BucketStore;
use super::hidden_refs;
use super::sidecar;

use super::in_repo::InRepoStore;
use super::local_dir::LocalDirStore;
use super::model_store::ModelStore;
use super::services::Services;
use super::types::{BackendId, StoreSpec, strip_userinfo};
use crate::config::StoreConfig;
use crate::error::Error;
use crate::repo::GitRepo;

/// What a factory may use to build its store.
pub struct StoreContext {
    pub project: GitRepo,
    /// The spec's location; its meaning belongs to the backend.
    pub location: String,
    /// Where a store that keeps a working copy of its own puts it (an absolute path).
    pub working_copy: Option<PathBuf>,
    pub config: StoreConfig,
    pub services: Services,
}

pub type StoreFactory = fn(&StoreContext) -> Result<Arc<dyn ModelStore>, Error>;

pub struct StoreRegistry {
    factories: BTreeMap<&'static str, StoreFactory>,
}

impl StoreRegistry {
    pub fn empty() -> Self {
        Self { factories: BTreeMap::new() }
    }

    /// Every backend this build ships.
    pub fn builtin() -> Self {
        let mut registry = Self::empty();
        for (id, factory) in [
            (BackendId::IN_REPO, in_repo_factory as StoreFactory),
            (BackendId::LOCAL_DIR, local_dir_factory as StoreFactory),
            (BackendId::HIDDEN_REFS, hidden_refs_factory as StoreFactory),
            (BackendId::SIDECAR, sidecar_factory as StoreFactory),
            (BackendId::OBJECT_STORE, object_store_factory as StoreFactory),
        ] {
            // The ids above are distinct constants, so registering cannot clash.
            registry.factories.insert(id.as_str(), factory);
        }
        registry
    }

    /// Fails with `DuplicateBackend` when `id` is taken.
    pub fn register(&mut self, id: &'static str, factory: StoreFactory) -> Result<(), Error> {
        if self.factories.contains_key(id) {
            return Err(Error::DuplicateBackend(id.to_owned()));
        }
        self.factories.insert(id, factory);
        Ok(())
    }

    /// Builds the store `spec` names. `working_copy` is where a backend with a working copy of its
    /// own keeps it; the others ignore it. Fails with `UnknownBackend`, which lists the known ids.
    pub fn open(
        &self,
        spec: &StoreSpec,
        project: GitRepo,
        working_copy: Option<PathBuf>,
        config: StoreConfig,
        services: Services,
    ) -> Result<Arc<dyn ModelStore>, Error> {
        config.validate()?;
        let factory = self.factories.get(spec.backend()).ok_or_else(|| Error::UnknownBackend {
            backend: spec.backend().to_owned(),
            known: self.factories.keys().copied().collect::<Vec<_>>().join(", "),
        })?;
        let project = project.with_model_limits(config.model_limits);
        factory(&StoreContext { project, location: spec.location().to_owned(), working_copy, config, services })
    }
}

fn in_repo_factory(ctx: &StoreContext) -> Result<Arc<dyn ModelStore>, Error> {
    if !ctx.location.is_empty() {
        return Err(Error::InvalidStoreSpec {
            input: format!("{}:{}", BackendId::IN_REPO, strip_userinfo(&ctx.location)),
            reason: "the in-repo store takes no location",
        });
    }
    Ok(Arc::new(InRepoStore::new(ctx.project.clone())))
}

fn local_dir_factory(ctx: &StoreContext) -> Result<Arc<dyn ModelStore>, Error> {
    Ok(Arc::new(LocalDirStore::new(&ctx.project, &ctx.location, ctx.config.clone(), ctx.services.clone())?))
}

fn hidden_refs_factory(ctx: &StoreContext) -> Result<Arc<dyn ModelStore>, Error> {
    Ok(Arc::new(hidden_refs::open(&ctx.project, &ctx.location)?))
}

fn sidecar_factory(ctx: &StoreContext) -> Result<Arc<dyn ModelStore>, Error> {
    let clone = ctx.working_copy.as_deref().ok_or_else(|| Error::InvalidStoreSpec {
        input: format!("{}:{}", BackendId::SIDECAR, strip_userinfo(&ctx.location)),
        reason: "needs a directory for its working copy",
    })?;
    Ok(Arc::new(sidecar::open(&ctx.project, &ctx.location, clone, ctx.services.clone())?))
}

fn object_store_factory(ctx: &StoreContext) -> Result<Arc<dyn ModelStore>, Error> {
    let working_copy = ctx.working_copy.as_deref().ok_or_else(|| Error::InvalidStoreSpec {
        input: format!("{}:{}", BackendId::OBJECT_STORE, strip_userinfo(&ctx.location)),
        reason: "needs a directory for its working copy",
    })?;
    Ok(Arc::new(BucketStore::open(
        &ctx.project,
        &ctx.location,
        working_copy,
        ctx.config.clone(),
        ctx.services.clone(),
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noop(ctx: &StoreContext) -> Result<Arc<dyn ModelStore>, Error> {
        in_repo_factory(ctx)
    }

    #[test]
    fn test_registry_rejects_duplicate_ids() {
        let mut registry = StoreRegistry::builtin();
        assert!(matches!(registry.register("in-repo", noop), Err(Error::DuplicateBackend(id)) if id == "in-repo"));
        registry.register("extra", noop).unwrap();
        assert!(matches!(registry.register("extra", noop), Err(Error::DuplicateBackend(_))));
    }

    #[test]
    fn test_registry_lists_known_ids_for_an_unknown_backend() {
        let repo = crate::store::testutil::scratch_repo();
        let spec: StoreSpec = "nope:/x".parse().unwrap();
        let err = StoreRegistry::builtin()
            .open(&spec, repo.1, None, StoreConfig::default(), Services::system().unwrap())
            .err()
            .unwrap();
        assert!(
            matches!(&err, Error::UnknownBackend { known, .. } if known == "hidden-refs, in-repo, local-dir, object-store, sidecar"),
            "{err}"
        );
    }

    #[test]
    fn test_registry_errors_never_echo_userinfo() {
        let repo = crate::store::testutil::scratch_repo();
        let spec: StoreSpec = "in-repo:https://someone@host/x".parse().unwrap();
        let err = StoreRegistry::builtin()
            .open(&spec, repo.1, None, StoreConfig::default(), Services::system().unwrap())
            .err()
            .unwrap();
        assert!(!err.to_string().contains("someone"), "{err}");
    }

    #[test]
    fn test_registry_in_repo_takes_no_location() {
        let repo = crate::store::testutil::scratch_repo();
        let spec: StoreSpec = "in-repo:/x".parse().unwrap();
        let err = StoreRegistry::builtin()
            .open(&spec, repo.1, None, StoreConfig::default(), Services::system().unwrap())
            .err()
            .unwrap();
        assert!(matches!(err, Error::InvalidStoreSpec { .. }));
    }
}
