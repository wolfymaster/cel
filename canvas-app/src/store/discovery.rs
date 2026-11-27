//! Which stored branches are layers: models that differ from the base while their code is not
//! merged yet.

use super::model_store::ModelStore;
use super::types::{BranchName, ContentId, ModelAt};
use crate::error::Error;
use crate::repo::GitRepo;

/// A branch whose stored model differs from the base model while its code branch is unmerged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayerBranch {
    pub branch: BranchName,
    pub content: ContentId,
}

/// The branches of `store` other than `base` that are layers: their model differs from `base`'s
/// model, their code branch exists in `project`, and that branch is not merged into the project's
/// `base` branch (merged is project ancestry, whatever the store). Sorted by branch name. Fails
/// with `NoStoredModel` when `base` has no model and `BranchNotFound` when the project has no
/// `base` branch.
pub fn layer_branches(store: &dyn ModelStore, project: &GitRepo, base: &BranchName) -> Result<Vec<LayerBranch>, Error> {
    let base_content =
        store.content_at(&ModelAt::Branch(base))?.ok_or_else(|| Error::NoStoredModel { branch: base.to_string() })?;
    let base_code =
        project.local_branch_commit(base.as_str())?.ok_or_else(|| Error::BranchNotFound(base.to_string()))?;
    let mut layers = Vec::new();
    for branch in store.branches()?.into_iter().filter(|branch| branch != base) {
        let Some(content) = store.content_at(&ModelAt::Branch(&branch))? else {
            continue;
        };
        let Some(code) = project.local_branch_commit(branch.as_str())? else {
            continue;
        };
        if content != base_content && !project.is_ancestor(&code, &base_code)? {
            layers.push(LayerBranch { branch, content });
        }
    }
    Ok(layers)
}
