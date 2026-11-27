//! `canvas scan`: the repository's facts, read from the working tree.

use std::fs;

use crate::error::Error;
use crate::facts::{MODEL_DIR, RepoFacts, language_of};
use crate::filter::PathFilter;
use crate::repo::Repo;
use crate::report::Reporter;

/// Every working-tree file that is repository content: the git listing minus the model directory.
/// Names git lists that are not UTF-8 are reported.
pub fn repo_files(repo: &Repo, reporter: &Reporter) -> Result<Vec<String>, Error> {
    let listing = repo.list_files()?;
    for name in &listing.skipped {
        reporter.warn(&format!("skipping {name:?}: the path is not valid UTF-8"));
    }
    let model_prefix = format!("{MODEL_DIR}/");
    Ok(listing.files.into_iter().filter(|f| !f.starts_with(&model_prefix)).collect())
}

/// The files `filter` keeps. Exclude globs apply to every file; include globs select source files
/// only, so build manifests and schemas stay visible whatever languages are configured.
pub fn filter_files(files: &[String], filter: &PathFilter) -> Vec<String> {
    files.iter().filter(|f| !filter.excludes(f) && (language_of(f).is_none() || filter.includes(f))).cloned().collect()
}

/// `repo_files` filtered by `filter`.
pub fn content_files(repo: &Repo, filter: &PathFilter, reporter: &Reporter) -> Result<Vec<String>, Error> {
    Ok(filter_files(&repo_files(repo, reporter)?, filter))
}

/// A reader of working-tree files for facts that need content. Unreadable or non-UTF-8 files
/// read as absent, which only means they contribute no facts.
pub fn working_reader(repo: &Repo) -> impl Fn(&str) -> Option<String> + '_ {
    move |path| fs::read_to_string(repo.toplevel().join(path)).ok()
}

/// Facts about every file of the working tree, unfiltered by the manifest so they describe the
/// repository and not the model's view of it.
pub fn scan(repo: &Repo, reporter: &Reporter) -> Result<RepoFacts, Error> {
    let files = content_files(repo, &PathFilter::allow_all(), reporter)?;
    let name =
        repo.toplevel().file_name().map_or_else(|| "repository".to_string(), |n| n.to_string_lossy().into_owned());
    RepoFacts::from_files(&name, &files, &working_reader(repo), reporter)
}
