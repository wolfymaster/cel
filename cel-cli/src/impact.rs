//! `cel impact`: loads the models committed at the two revisions and hands them to the shared
//! impact computation in cel-app.

use cel_app::{ImpactReport, ImpactRequest, impact};
use cel_core::{CodeScope, Model, deserialize_cel};

use crate::error::Error;
use crate::filter::PathFilter;
use crate::repo::Repo;
use crate::report::Reporter;

/// The model committed at a revision, with what its manifest says about scope and the base.
struct Loaded {
    model: Model,
    scope: PathFilter,
    default_branch: Option<String>,
}

/// The model committed at `rev`; `None` when the revision has none.
fn model_at(repo: &Repo, rev: &str) -> Result<Option<Loaded>, Error> {
    let Some(files) = repo.cel_at(rev)? else {
        return Ok(None);
    };
    let cel = deserialize_cel(&files)?.cel;
    let (scope, default_branch) = match &cel.manifest {
        Some(m) => (PathFilter::new(&m.extract().include, &m.extract().exclude)?, m.project().default_branch.clone()),
        None => (PathFilter::allow_all(), None),
    };
    Ok(Some(Loaded { model: cel.model, scope, default_branch }))
}

/// What the code change from `base` to `head` touches in the model at `head`. A deleted file, or
/// the old path of a renamed one that no node covers any more, is looked up in the model at
/// `base`. With no `base`, the default branch is the base.
pub fn impact_revisions(
    repo: &Repo,
    base: Option<&str>,
    head: &str,
    reporter: &Reporter,
) -> Result<ImpactReport, Error> {
    let Loaded { model: head_model, scope, default_branch } =
        model_at(repo, head)?.ok_or_else(|| Error::NoCel(format!("revision {head}")))?;
    let base_name = match base {
        Some(name) => name.to_string(),
        None => repo.cel_repo().default_branch(default_branch.as_deref(), None)?,
    };
    let base_model = model_at(repo, &base_name)?.map_or_else(Model::new, |loaded| loaded.model);
    let in_scope = |path: &str| scope.allows(path);
    let request = ImpactRequest {
        base: &base_name,
        head,
        base_model: &base_model,
        head_model: &head_model,
        in_scope: Some(&in_scope),
        code: &CodeScope::whole_project(),
    };
    let outcome = impact(repo.cel_repo(), &request)?;
    for warning in &outcome.warnings {
        reporter.warn(warning);
    }
    Ok(outcome.report)
}
