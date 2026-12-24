//! `cel impact`: loads the models committed at the two revisions and hands them to the shared
//! impact computation in cel-app.

use cel_app::{ImpactReport, ImpactRequest, impact, scopes_in};
use cel_core::{CodeScope, Codebase, Model, deserialize_cel};

use crate::error::Error;
use crate::filter::PathFilter;
use crate::repo::Repo;
use crate::report::Reporter;

/// The model committed at a revision, with what its manifest says about scope and the base.
struct Loaded {
    model: Model,
    scope: PathFilter,
    default_branch: Option<String>,
    codebases: Vec<Codebase>,
}

/// The model committed at `rev`; `None` when the revision has none.
fn model_at(repo: &Repo, rev: &str) -> Result<Option<Loaded>, Error> {
    let Some(files) = repo.cel_at(rev)? else {
        return Ok(None);
    };
    let cel = deserialize_cel(&files)?.cel;
    let codebases = cel.manifest.as_ref().map(|m| m.codebases().to_vec()).unwrap_or_default();
    let (scope, default_branch) = match &cel.manifest {
        Some(m) => (PathFilter::new(&m.extract().include, &m.extract().exclude)?, m.project().default_branch.clone()),
        None => (PathFilter::allow_all(), None),
    };
    Ok(Some(Loaded { model: cel.model, scope, default_branch, codebases }))
}

/// The one codebase of this repository to compare: the one named, or the only one.
fn code_here(repo: &Repo, listed: &[Codebase], name: Option<&str>) -> Result<CodeScope, Error> {
    let names = |of: &[CodeScope]| of.iter().filter_map(|s| s.codebase().map(str::to_owned)).collect();
    let mut here = scopes_in(repo.cel_repo(), listed)?;
    if here.is_empty() {
        return Err(Error::NoCodebaseHere(listed.iter().map(|c| c.name.clone()).collect()));
    }
    let known = names(&here);
    if let Some(name) = name {
        here.retain(|scope| scope.codebase() == Some(name));
    }
    match here.pop() {
        Some(only) if here.is_empty() => Ok(only),
        _ => Err(Error::WhichCodebase(known)),
    }
}

/// What the code change from `base` to `head` touches in the model at `head`. A deleted file, or
/// the old path of a renamed one that no node covers any more, is looked up in the model at
/// `base`. With no `base`, the default branch is the base.
pub fn impact_revisions(
    repo: &Repo,
    base: Option<&str>,
    head: &str,
    codebase: Option<&str>,
    reporter: &Reporter,
) -> Result<ImpactReport, Error> {
    let Loaded { model: head_model, scope, default_branch, codebases } =
        model_at(repo, head)?.ok_or_else(|| Error::NoCel(format!("revision {head}")))?;
    let base_name = match base {
        Some(name) => name.to_string(),
        None => repo.cel_repo().default_branch(default_branch.as_deref(), None)?,
    };
    let base_model = model_at(repo, &base_name)?.map_or_else(Model::new, |loaded| loaded.model);
    let code = code_here(repo, &codebases, codebase)?;
    let in_scope = |path: &str| scope.allows(path);
    let request = ImpactRequest {
        base: &base_name,
        head,
        base_model: &base_model,
        head_model: &head_model,
        in_scope: Some(&in_scope),
        code: &code,
    };
    let outcome = impact(repo.cel_repo(), &request)?;
    for warning in &outcome.warnings {
        reporter.warn(warning);
    }
    Ok(outcome.report)
}
