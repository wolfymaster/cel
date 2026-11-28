use cel_extract::{Extraction, Registry, Snapshot, normalize_source};

use crate::error::Error;
use crate::repo::GitRepo;

/// The code of one commit, read into facts. `warnings` are things the reader skipped that a
/// caller should tell its user about: files that are not UTF-8 and manifests it could not use.
#[derive(Clone, Debug)]
pub struct CodeAt {
    pub extraction: Extraction,
    pub warnings: Vec<String>,
}

/// Extracts the source files of every language `registry` knows from the tree of `commit`.
/// Nothing is read from the working tree, so the result depends only on the commit.
pub fn extract_at(repo: &GitRepo, commit: &str, registry: &Registry) -> Result<CodeAt, Error> {
    let mut warnings = Vec::new();
    let listing = repo.list_tree(commit, &[])?;
    if !listing.unreadable.is_empty() {
        warnings.push(format!("skipping {} path(s) at {commit} that are not valid UTF-8", listing.unreadable.len()));
    }
    let specs = registry.specs();
    let wanted: Vec<String> = listing
        .entries
        .into_iter()
        .filter(|e| e.is_regular_file() && specs.iter().any(|s| s.reads_source(&e.path) || s.is_manifest(&e.path)))
        .map(|e| e.path)
        .collect();
    let snapshot: Snapshot = repo
        .read_blobs(commit, &wanted)?
        .into_iter()
        .filter_map(|(path, bytes)| Some((path, normalize_source(&String::from_utf8(bytes?).ok()?))))
        .collect();
    let extracted = registry.extract(&snapshot)?;
    for warning in &extracted.warnings {
        warnings.push(format!("ignoring {} at {commit} for import resolution: {}", warning.manifest, warning.reason));
    }
    Ok(CodeAt { extraction: extracted.extraction, warnings })
}
