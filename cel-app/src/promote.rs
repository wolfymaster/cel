//! Folding a drafted layer into the base model. Merging the layer's code does not change the
//! model, so a draft never passes the `merge` guard of its lifecycle: promoting it is what ends it.

use std::sync::{Arc, PoisonError};

use cel_core::{
    Cel, Clock, Codebase, Entropy, Layer, LifecycleEvent, LifecycleState, Model, deserialize_cel, merge, serialize,
    serialize_cel,
};

use crate::app::App;
use crate::error::Error;
use crate::event::AppChange;
use crate::repo::GitRepo;
use crate::store::{
    BranchName, CelFiles, Describes, Expected, LayerOrigin, LayerRecord, ModelAt, ModelStore, ProjectIdentity,
    Services, StateMeta, StoredModel, WriteRequest, check_store_place, describes_after,
};
use crate::watcher::DefaultBranchCell;

/// A layer that may be folded into the model, as it was when that was checked.
#[derive(Debug)]
pub struct Promotion {
    record: LayerRecord,
}

impl Promotion {
    pub(crate) fn record(&self) -> &LayerRecord {
        &self.record
    }

    /// `model` with the layer's changes applied. Changes it already holds are no obstacle, so a
    /// promotion that stopped half way can run again. Fails with `LayerDoesNotFit` when the result
    /// would not be a valid model.
    pub fn fold(&self, model: &Model) -> Result<Model, Error> {
        let LayerRecord { name, changes, .. } = &self.record;
        let merged = merge(model, &[Layer { name: name.clone(), changes: changes.clone() }]);
        if !merged.issues.is_empty() {
            let issues: Vec<String> = merged.issues.iter().map(ToString::to_string).collect();
            return Err(Error::LayerDoesNotFit { layer: name.clone(), issues: issues.join("; ") });
        }
        Ok(merged.model)
    }
}

/// `files` holding the model `new` instead of `old`, and the paths that changed, sorted.
pub fn files_with_model(files: &CelFiles, old: &Model, new: &Model) -> Result<(CelFiles, Vec<String>), Error> {
    Ok(patched(files, &serialize(old)?, &serialize(new)?))
}

/// `files` with what differs between two serializations, and the paths that changed, sorted. The
/// other files stay byte for byte, however they are formatted.
fn patched(files: &CelFiles, before: &CelFiles, after: &CelFiles) -> (CelFiles, Vec<String>) {
    let mut files = files.clone();
    let mut touched = Vec::new();
    for (path, text) in after {
        if before.get(path) != Some(text) {
            files.insert(path.clone(), text.clone());
            touched.push(path.clone());
        }
    }
    for path in before.keys().filter(|path| !after.contains_key(*path)) {
        files.remove(path);
        touched.push(path.clone());
    }
    touched.sort();
    (files, touched)
}

/// The stored model behind an app's base, for a store that keeps models apart from the code: there
/// the server may change the model itself. Obtained from `RepoWatcher::stored_base`.
pub struct StoredBase {
    store: Arc<dyn ModelStore>,
    repo: GitRepo,
    services: Services,
    default_branch: DefaultBranchCell,
}

impl StoredBase {
    pub(crate) fn new(
        store: Arc<dyn ModelStore>,
        repo: GitRepo,
        services: Services,
        default_branch: DefaultBranchCell,
    ) -> Self {
        Self { store, repo, services, default_branch }
    }

    /// Applies `change` to the stored cel of the default branch and returns it as it is stored
    /// afterwards. Fails with `NoDefaultBranch` before the first refresh, `NoStoredModel`
    /// when there is nothing to change, and `StaleModel` when somebody else wrote meanwhile.
    pub(crate) fn update(&self, change: impl FnOnce(&Cel) -> Result<Cel, Error>) -> Result<Cel, Error> {
        self.update_branch(&self.default_branch()?, change)
    }

    /// Applies `change` to the stored cel of every branch but the default one.
    pub(crate) fn update_other_branches(&self, change: impl Fn(&Cel) -> Result<Cel, Error>) -> Result<(), Error> {
        let default = self.default_branch()?;
        for branch in self.store.branches()?.iter().filter(|branch| **branch != default) {
            self.update_branch(branch, &change)?;
        }
        Ok(())
    }

    /// Fails as `update` and `update_other_branches` would when `change` does not fit a model, or its
    /// result does not belong in this store. Writes nothing.
    pub(crate) fn check(&self, change: impl Fn(&Cel) -> Result<Cel, Error>) -> Result<(), Error> {
        let default = self.default_branch()?;
        let others = self.store.branches()?.into_iter().filter(|branch| *branch != default);
        for branch in others.chain([default.clone()]) {
            let changed = change(&deserialize_cel(&self.read(&branch)?.files)?.cel)?;
            if let Some(manifest) = &changed.manifest {
                check_store_place(&*self.store, manifest)?;
            }
        }
        Ok(())
    }

    /// The project's own repository as a codebase, called `name` or else as the project is; `None`
    /// when it has no remote.
    pub(crate) fn own_codebase(&self, name: Option<&str>) -> Result<Option<Codebase>, Error> {
        let Some(repo) = self.repo.origin_url()? else {
            return Ok(None);
        };
        let cel = deserialize_cel(&self.read(&self.default_branch()?)?.files)?.cel;
        let project = cel.manifest.as_ref().ok_or(cel_core::Error::MissingManifest)?.project();
        Ok(Some(Codebase {
            name: name.unwrap_or(&project.name).to_owned(),
            repo,
            default_branch: project.default_branch.clone(),
            folder: None,
            description: String::new(),
        }))
    }

    fn default_branch(&self) -> Result<BranchName, Error> {
        let default = self.default_branch.read().unwrap_or_else(PoisonError::into_inner).clone();
        BranchName::new(&default.ok_or(Error::NoDefaultBranch)?)
    }

    fn read(&self, branch: &BranchName) -> Result<StoredModel, Error> {
        self.store
            .read(&ModelAt::Working { branch })?
            .ok_or_else(|| Error::NoStoredModel { branch: branch.to_string() })
    }

    fn update_branch(
        &self,
        branch: &BranchName,
        change: impl FnOnce(&Cel) -> Result<Cel, Error>,
    ) -> Result<Cel, Error> {
        let stored = self.read(branch)?;
        let cel = deserialize_cel(&stored.files)?.cel;
        let changed = change(&cel)?;
        let (files, touched) = patched(&stored.files, &serialize_cel(&cel)?, &serialize_cel(&changed)?);
        if !touched.is_empty() {
            let meta = match &stored.meta {
                Some(previous) if self.store.keeps_meta() => Some(StateMeta {
                    lineage: previous.lineage.clone(),
                    serial: previous.serial.next()?,
                    describes: describes_after(&files, &previous.describes, self.code_of(branch.as_str())?)?,
                }),
                _ => None,
            };
            self.store.write(&WriteRequest {
                branch,
                files: &files,
                meta: meta.as_ref(),
                expected: &Expected::At(stored.revision),
                merged_from: None,
                when_ms: self.services.now_millis(),
            })?;
        }
        Ok(changed)
    }

    /// The commit the branch's code is at, which is what the model describes once it is changed.
    fn code_of(&self, branch: &str) -> Result<Option<Describes>, Error> {
        let Some(commit) = self.repo.local_branch_commit(branch)? else {
            return Ok(None);
        };
        let project = ProjectIdentity::of_project(self.repo.origin_url()?.as_deref(), self.repo.toplevel())?;
        Ok(Some(Describes::new(project, &commit)?))
    }
}

/// Whether nothing about the layer itself stands in the way of folding it in.
pub(crate) fn is_promotable(record: &LayerRecord) -> bool {
    record.origin == LayerOrigin::Draft
        && !record.state.is_terminal()
        && record.branches.iter().all(|branch| branch.merged)
}

impl<C: Clock + Clone, E: Entropy> App<C, E> {
    /// Whether `promote` would be tried for the layer, for offering it.
    pub(crate) fn offers_promotion(&self, record: &LayerRecord) -> bool {
        is_promotable(record) && (self.stored_base.is_some() || self.base_holds(record) || self.is_superseded(record))
    }

    /// The layer, ready to be folded into the model; `None` when it already was. Fails with
    /// `UnknownLayer`, with `LayerTerminal` for an abandoned layer, with `BranchLayerNotEditable` for
    /// one read from a branch, whose model arrives with the branch, and with `CodeNotMerged` while a
    /// branch linked to it is not merged.
    pub fn promotion(&self, name: &str) -> Result<Option<Promotion>, Error> {
        let record = self.record(name)?;
        if record.state == LifecycleState::Merged {
            return Ok(None);
        }
        if record.state.is_terminal() {
            return Err(Error::LayerTerminal { layer: record.name, state: record.state });
        }
        if record.origin == LayerOrigin::Branch {
            return Err(Error::BranchLayerNotEditable { layer: record.name });
        }
        let waiting: Vec<String> =
            record.branches.iter().filter(|b| !b.merged).map(|b| format!("{} {}", b.codebase, b.branch)).collect();
        if !waiting.is_empty() {
            return Err(Error::CodeNotMerged { layer: record.name, branches: waiting.join(", ") });
        }
        Ok(Some(Promotion { record }))
    }

    /// Marks the layer of `promotion` merged, once the model holds its changes. Fails with
    /// `StaleVersion` when the layer changed since it was checked; it stays open then, and can be
    /// promoted again.
    pub fn finish_promotion(&self, promotion: Promotion) -> Result<LayerRecord, Error> {
        let (from, event, to) = (promotion.record.state, LifecycleEvent::Merge, LifecycleState::Merged);
        let merged = LayerRecord { state: to, updated_at: self.now_millis(), ..promotion.record };
        self.write_record(merged, AppChange::Transitioned { from, event, to })
    }

    /// Folds a drafted layer into the stored model and marks it merged; `false` when it already was.
    /// Every view shows the new base at once. A model that is not this app's to change must hold the
    /// layer's changes already, or newer versions than were pushed of it; then only the layer is marked,
    /// and `ModelNotOwned` is the failure when it does not. Fails like `promotion` and `Promotion::fold` too, and with `StaleModel` when somebody
    /// else wrote the model meanwhile; nothing is changed in any of these cases.
    pub fn promote(&self, name: &str) -> Result<bool, Error> {
        let Some(promotion) = self.promotion(name)? else {
            return Ok(false);
        };
        let Some(base) = &self.stored_base else {
            if !self.base_holds(&promotion.record) && !self.is_superseded(&promotion.record) {
                return Err(Error::ModelNotOwned);
            }
            self.finish_promotion(promotion)?;
            return Ok(true);
        };
        let cel = base.update(|cel| Ok(Cel { model: promotion.fold(&cel.model)?, ..cel.clone() }))?;
        self.finish_promotion(promotion)?;
        self.show_stored(cel)?;
        Ok(true)
    }
}
