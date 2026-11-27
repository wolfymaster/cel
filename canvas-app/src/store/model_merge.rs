//! The three-way merge of two versions of one model that grew apart from a common base.
//!
//! Elements (nodes, edges, statecharts) merge as layers: each side's changes against the base are
//! a layer, and `canvas_core::merge` composes them. An element both sides changed differently is
//! a conflict; the same change on both sides is not. The other files of a model (the manifest,
//! the guide, the rules) are whole documents, and merge per file: a side that left a file alone
//! yields to the side that changed it, and a file both changed differently is a conflict.
//!
//! On a conflict the merge keeps one side's value and reports the conflict, so nothing is lost
//! and nothing is silently overwritten: the other side's value stays in its own version.

use std::collections::BTreeSet;

use canvas_core::{ChangeKind, Conventions, Diff, GUIDE_PATH, Issue, Layer, MANIFEST_PATH, Model, RULES_PATH, Ref};
use canvas_core::{diff, merge, serialize};
use canvas_rules::{EngineRegistry, RuleSet, Violation, merge_checked};

use super::types::{CanvasFiles, ConflictChange, ElementConflict};
use crate::error::Error;
use crate::repo::{LoadedCanvas, load_canvas};

/// Which side's value survives where the two disagree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Keep {
    Ours,
    Theirs,
}

pub(super) struct Merge {
    pub files: CanvasFiles,
    /// Conflicts, each with the value of the side `Keep` named kept in `files`.
    pub conflicts: Vec<ElementConflict>,
    /// Broken invariants of the merged model, such as an edge into a node the other side removed.
    pub issues: Vec<Issue>,
    /// Rule violations the merged model has that the base did not.
    pub new_violations: Vec<Violation>,
}

/// Whether `path` is a document of its own rather than one element.
fn is_document(path: &str) -> bool {
    path == MANIFEST_PATH
        || path == GUIDE_PATH
        || path.strip_prefix(RULES_PATH).is_some_and(|rest| rest.starts_with('/'))
}

fn change_between(base: Option<&String>, side: Option<&String>) -> ConflictChange {
    match (base, side) {
        (_, None) => ConflictChange::Removed,
        (None, Some(_)) => ConflictChange::Added,
        (Some(_), Some(_)) => ConflictChange::Modified,
    }
}

fn change_of(kind: ChangeKind) -> ConflictChange {
    match kind {
        ChangeKind::Added => ConflictChange::Added,
        ChangeKind::Modified => ConflictChange::Modified,
        ChangeKind::Removed => ConflictChange::Removed,
    }
}

/// The three versions of a model, parsed. A base that is not there is the empty model.
struct Versions {
    base: Model,
    ours: LoadedCanvas,
    theirs: LoadedCanvas,
}

/// Merges `ours` and `theirs`, which both grew from `base` (`None`: no common version is known,
/// so everything either side has is an addition).
pub(super) fn merge_models(
    base: Option<&CanvasFiles>,
    ours: &CanvasFiles,
    theirs: &CanvasFiles,
    keep: Keep,
    engines: &EngineRegistry,
) -> Result<Merge, Error> {
    let empty = CanvasFiles::new();
    let base_files = base.unwrap_or(&empty);
    let versions = Versions {
        base: match base {
            Some(files) => load_canvas(files)?.model,
            None => Model::new(),
        },
        ours: load_canvas(ours)?,
        theirs: load_canvas(theirs)?,
    };
    let ours_diff = diff(&versions.base, &versions.ours.model);
    let theirs_diff = diff(&versions.base, &versions.theirs.model);
    let layer = |name: &str, changes: &Diff| Layer { name: name.to_owned(), changes: changes.clone() };
    // The last layer wins an element both touched.
    let layers = match keep {
        Keep::Ours => [layer("theirs", &theirs_diff), layer("ours", &ours_diff)],
        Keep::Theirs => [layer("ours", &ours_diff), layer("theirs", &theirs_diff)],
    };
    let conventions = versions.ours.manifest.as_ref().map(|m| m.conventions().clone()).unwrap_or_default();
    let (merged_model, flagged, issues, new_violations) = run_merge(&versions, &layers, &conventions, engines)?;

    let mut conflicts: Vec<ElementConflict> = flagged
        .into_iter()
        .filter_map(|reference| {
            let (mine, theirs) = (ours_diff.get(&reference)?, theirs_diff.get(&reference)?);
            (mine != theirs).then(|| ElementConflict {
                target: reference.to_string(),
                ours: change_of(mine.kind),
                theirs: change_of(theirs.kind),
            })
        })
        .collect();

    let mut files = serialize(&merged_model)?;
    let documents: BTreeSet<&String> =
        [base_files, ours, theirs].into_iter().flat_map(|files| files.keys()).filter(|p| is_document(p)).collect();
    for path in documents {
        let (b, o, t) = (base_files.get(path), ours.get(path), theirs.get(path));
        let value = if o == t || t == b {
            o
        } else if o == b {
            t
        } else {
            conflicts.push(ElementConflict {
                target: format!("file:{path}"),
                ours: change_between(b, o),
                theirs: change_between(b, t),
            });
            match keep {
                Keep::Ours => o,
                Keep::Theirs => t,
            }
        };
        if let Some(text) = value {
            files.insert(path.clone(), text.clone());
        }
    }
    conflicts.sort_by(|a, b| a.target.cmp(&b.target));
    Ok(Merge { files, conflicts, issues, new_violations })
}

type Merged = (Model, Vec<Ref>, Vec<Issue>, Vec<Violation>);

/// Composes the layers, checking the architecture rules of `ours` over the result when it has any.
fn run_merge(
    versions: &Versions,
    layers: &[Layer; 2],
    conventions: &Conventions,
    engines: &EngineRegistry,
) -> Result<Merged, Error> {
    if versions.ours.rules.is_empty() {
        let merged = merge(&versions.base, layers);
        return Ok((merged.model, merged.conflicts, merged.issues, Vec::new()));
    }
    let rules = RuleSet::new(&versions.ours.rules, conventions, engines);
    let checked = merge_checked(&versions.base, layers, &rules)?;
    let merged = checked.merged;
    Ok((merged.model, merged.conflicts, merged.issues, checked.new_violations))
}

/// `ours` with the values of `theirs` at each of `targets` (as `merge_models` named them): the
/// way a conflict is resolved in favour of the other side.
pub(super) fn take_theirs(
    ours: &CanvasFiles,
    theirs: &CanvasFiles,
    targets: &[ElementConflict],
) -> Result<CanvasFiles, Error> {
    let mut files = ours.clone();
    let mut elements = BTreeSet::new();
    for conflict in targets {
        match conflict.target.strip_prefix("file:") {
            Some(path) => match theirs.get(path) {
                Some(text) => {
                    files.insert(path.to_owned(), text.clone());
                }
                None => {
                    files.remove(path);
                }
            },
            None => {
                elements.insert(conflict.target.parse::<Ref>()?);
            }
        }
    }
    if elements.is_empty() {
        return Ok(files);
    }
    let (mine, other) = (load_canvas(ours)?.model, load_canvas(theirs)?.model);
    let changes: Diff = diff(&mine, &other).into_iter().filter(|(reference, _)| elements.contains(reference)).collect();
    let merged = merge(&mine, &[Layer { name: "theirs".to_owned(), changes }]);
    files.retain(|path, _| is_document(path));
    files.extend(serialize(&merged.model)?);
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_document_names_the_files_that_are_not_elements() {
        let table = [
            (".canvas/canvas.json", true),
            (".canvas/guide.md", true),
            (".canvas/rules/layering.json", true),
            (".canvas/rules", false),
            (".canvas/rulesets/x.json", false),
            (".canvas/nodes/api.json", false),
            (".canvas/edges/e1.json", false),
        ];
        for (path, expected) in table {
            assert_eq!(is_document(path), expected, "{path}");
        }
    }

    #[test]
    fn test_take_theirs_replaces_only_the_named_files() {
        let files = |entries: &[(&str, &str)]| -> CanvasFiles {
            entries.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
        };
        let ours = files(&[(GUIDE_PATH, "ours"), (MANIFEST_PATH, "m-ours")]);
        let theirs = files(&[(GUIDE_PATH, "theirs"), (MANIFEST_PATH, "m-theirs")]);
        let conflict = |target: &str| ElementConflict {
            target: target.to_owned(),
            ours: ConflictChange::Modified,
            theirs: ConflictChange::Modified,
        };
        let taken = take_theirs(&ours, &theirs, &[conflict(&format!("file:{GUIDE_PATH}"))]).expect("take");
        assert_eq!(taken[GUIDE_PATH], "theirs");
        assert_eq!(taken[MANIFEST_PATH], "m-ours");

        let gone = take_theirs(&ours, &files(&[]), &[conflict(&format!("file:{GUIDE_PATH}"))]).expect("take");
        assert!(!gone.contains_key(GUIDE_PATH));
        assert!(matches!(take_theirs(&ours, &theirs, &[conflict("what:x")]), Err(Error::Core(_))));
    }

    #[test]
    fn test_change_between_names_what_a_side_did() {
        let (a, b) = (String::from("a"), String::from("b"));
        assert_eq!(change_between(Some(&a), None), ConflictChange::Removed);
        assert_eq!(change_between(None, Some(&b)), ConflictChange::Added);
        assert_eq!(change_between(Some(&a), Some(&b)), ConflictChange::Modified);
    }
}
