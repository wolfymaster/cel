//! Which stored branches are layers: models that differ from the base while their code is not
//! merged yet.

use super::model_store::ModelStore;
use super::types::{BranchName, ContentId, ModelAt};
use crate::error::Error;
use crate::repo::{GitRepo, REMOTE_LAYER_NAME_PREFIX};

/// What a stored branch is, judged against the base.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayerVerdict {
    /// The branch's model differs from the base's and its code is not merged yet.
    Layer(ContentId),
    /// The branch's model is the base's.
    SameAsBase,
    /// The branch's code is merged into the base.
    Merged,
    /// The project has no code branch of this name.
    NoCode,
}

/// A stored branch and what it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayerBranch {
    pub branch: BranchName,
    pub verdict: LayerVerdict,
}

impl LayerBranch {
    /// The model's content id when the branch is a layer.
    pub fn layer_content(&self) -> Option<&ContentId> {
        match &self.verdict {
            LayerVerdict::Layer(content) => Some(content),
            _ => None,
        }
    }
}

/// Every branch of `store` other than `base` that holds a model, judged: a layer when its model
/// differs from `base`'s model, its code branch exists in `project` (as a local branch, or with
/// `include_remote` as `origin`'s), and either that branch is not merged into the project's `base`
/// branch (merged is project ancestry, whatever the store) or it points at the very commit `base`
/// does, which is a model written ahead of its code. Sorted by branch name. Fails with
/// `NoStoredModel` when `base` has no model and `BranchNotFound` when the project has no `base`
/// branch.
///
/// A branch merged by squash is not an ancestor of the base and stays a layer; the repository
/// watcher has the same limit.
pub fn layer_branches(
    store: &dyn ModelStore,
    project: &GitRepo,
    base: &BranchName,
    include_remote: bool,
) -> Result<Vec<LayerBranch>, Error> {
    let base_content =
        store.content_at(&ModelAt::Branch(base))?.ok_or_else(|| Error::NoStoredModel { branch: base.to_string() })?;
    let base_code =
        project.local_branch_commit(base.as_str())?.ok_or_else(|| Error::BranchNotFound(base.to_string()))?;
    let mut found = Vec::new();
    for branch in store.branches()?.into_iter().filter(|branch| branch != base) {
        let Some(content) = store.content_at(&ModelAt::Branch(&branch))? else {
            continue;
        };
        let mut code = project.local_branch_commit(branch.as_str())?;
        if code.is_none() && include_remote {
            code = project.branch_commit(&format!("{REMOTE_LAYER_NAME_PREFIX}origin/{branch}"))?;
        }
        let verdict = match code {
            None => LayerVerdict::NoCode,
            Some(_) if content == base_content => LayerVerdict::SameAsBase,
            Some(code) if code != base_code && project.is_ancestor(&code, &base_code)? => LayerVerdict::Merged,
            Some(_) => LayerVerdict::Layer(content),
        };
        found.push(LayerBranch { branch, verdict });
    }
    Ok(found)
}
