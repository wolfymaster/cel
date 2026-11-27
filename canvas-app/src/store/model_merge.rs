//! The three-way merge of two versions of one model that grew apart from a common base.
//!
//! Elements (nodes, edges, statecharts) merge as layers: each side's changes against the base are
//! a layer, and `canvas_core::merge` composes them. An element both sides changed differently is
//! a conflict; the same change on both sides is not. The other files of a model (the manifest,
//! the guide, the rules) are whole documents, and merge per file: a side that left a file alone
//! yields to the side that changed it, and a file both changed differently is a conflict.
//!
//! On a conflict the merge keeps one side's value and reports the conflict, so nothing is lost
//! and nothing is silently overwritten: the other side's value stays in its own version. The merged
//! model is always loadable: an element one side removed and the other still depends on stays.

use std::collections::BTreeSet;

use canvas_core::{ChangeKind, Diff, GUIDE_PATH, Id, Issue, Layer, MANIFEST_PATH, Model, RULES_PATH, Ref};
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

fn remove_element(model: &mut Model, reference: &Ref) {
    match reference {
        Ref::Node(id) => {
            model.nodes.remove(id);
        }
        Ref::Edge(id) => {
            model.edges.remove(id);
        }
        Ref::Machine(id) => {
            model.machines.remove(id);
        }
    }
}

/// Without a base nothing says whether an element only one side has was added there or removed
/// on the other, so each is a conflict. `ours` is what the elements of the first side look like
/// to the second, and the reverse: an element only one side has is `Added` there and `Removed`
/// on the other.
fn unbased_conflicts(ours: &Model, theirs: &Model) -> Vec<(Ref, ElementConflict)> {
    let (mine, other): (BTreeSet<Ref>, BTreeSet<Ref>) =
        (ours.elements().map(|(r, _)| r).collect(), theirs.elements().map(|(r, _)| r).collect());
    let only_ours = mine.difference(&other).map(|r| (r, ConflictChange::Added, ConflictChange::Removed));
    let only_theirs = other.difference(&mine).map(|r| (r, ConflictChange::Removed, ConflictChange::Added));
    only_ours
        .chain(only_theirs)
        .map(|(reference, ours, theirs)| {
            (reference.clone(), ElementConflict { target: reference.to_string(), ours, theirs })
        })
        .collect()
}

/// Puts back, from whichever of `sides` kept it, every node the merge dropped that something else
/// in `model` still points at (an edge end, a parent, a statechart), until nothing dangles, and
/// returns those nodes. Removing an element and depending on it are changes to different
/// elements, so composing the layers cannot tell they cannot both stand.
fn restore_referenced(model: &mut Model, sides: [&Model; 2]) -> Vec<Id> {
    let mut restored = Vec::new();
    loop {
        let missing: BTreeSet<Id> = model
            .validate()
            .into_iter()
            .filter_map(|issue| match issue {
                Issue::DanglingEdge { node, .. } | Issue::MachineWithoutNode(node) => Some(node),
                Issue::UnknownParent { parent, .. } => Some(parent),
                _ => None,
            })
            .filter(|id| !model.nodes.contains_key(id))
            .collect();
        let mut progressed = false;
        for id in missing {
            if let Some(node) = sides.iter().find_map(|side| side.nodes.get(&id)) {
                model.nodes.insert(id.clone(), node.clone());
                restored.push(id);
                progressed = true;
            }
        }
        if !progressed {
            return restored;
        }
    }
}

/// The conflict of a node that one side removed and the other kept because it still depends on
/// it.
fn restored_conflict(id: &Id, kept_by_ours: bool) -> ElementConflict {
    let (ours, theirs) = if kept_by_ours {
        (ConflictChange::Modified, ConflictChange::Removed)
    } else {
        (ConflictChange::Removed, ConflictChange::Modified)
    };
    ElementConflict { target: Ref::Node(id.clone()).to_string(), ours, theirs }
}

/// Records `conflict`, replacing an earlier one about the same target.
fn put_conflict(conflicts: &mut Vec<ElementConflict>, conflict: ElementConflict) {
    conflicts.retain(|existing| existing.target != conflict.target);
    conflicts.push(conflict);
}

/// Merges `ours` and `theirs`, which both grew from `base`. `None`: no common version is known,
/// so an element only one side has is a conflict rather than an addition.
///
/// The merged files always load: where removing an element on one side and depending on it on
/// the other would leave a dangling reference, the element stays (from the side that kept it) and
/// is a conflict.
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
    let composed = merge(&versions.base, &layers);
    let mut model = composed.model;

    let mut conflicts: Vec<ElementConflict> = composed
        .conflicts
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
    if base.is_none() {
        for (reference, conflict) in unbased_conflicts(&versions.ours.model, &versions.theirs.model) {
            let loser_is_theirs = keep == Keep::Ours;
            if (conflict.ours == ConflictChange::Removed) == loser_is_theirs {
                remove_element(&mut model, &reference);
            }
            put_conflict(&mut conflicts, conflict);
        }
    }
    for id in restore_referenced(&mut model, [&versions.ours.model, &versions.theirs.model]) {
        put_conflict(&mut conflicts, restored_conflict(&id, versions.ours.model.nodes.contains_key(&id)));
    }

    let mut files = serialize(&model)?;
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
    let new_violations = new_violations(&versions.base, &model, &files, engines)?;
    Ok(Merge { files, conflicts, new_violations })
}

/// The rule violations `merged` has that `base` did not, under the rules the merged files carry
/// (both sides' rule files, merged like any document). The merged files must load.
fn new_violations(
    base: &Model,
    merged: &Model,
    files: &CanvasFiles,
    engines: &EngineRegistry,
) -> Result<Vec<Violation>, Error> {
    let loaded = load_canvas(files)?;
    if loaded.rules.is_empty() {
        return Ok(Vec::new());
    }
    let conventions = loaded.manifest.as_ref().map(|m| m.conventions().clone()).unwrap_or_default();
    let rules = RuleSet::new(&loaded.rules, &conventions, engines);
    let whole = Layer { name: "merged".to_owned(), changes: diff(base, merged) };
    Ok(merge_checked(base, &[whole], &rules)?.new_violations)
}

/// What `take_theirs` made of `ours`.
pub(super) struct Taken {
    pub files: CanvasFiles,
    /// The conflicts whose element could not take the other side's value, because something that
    /// stays still depends on it; each is the value of `ours` still.
    pub unresolved: Vec<ElementConflict>,
}

/// `ours` with the values of `theirs` at each of `targets` (as `merge_models` named them): the
/// way a conflict is resolved in favour of the other side.
pub(super) fn take_theirs(
    ours: &CanvasFiles,
    theirs: &CanvasFiles,
    targets: &[ElementConflict],
) -> Result<Taken, Error> {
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
        return Ok(Taken { files, unresolved: Vec::new() });
    }
    let (mine, other) = (load_canvas(ours)?.model, load_canvas(theirs)?.model);
    let changes: Diff = diff(&mine, &other).into_iter().filter(|(reference, _)| elements.contains(reference)).collect();
    let mut model = merge(&mine, &[Layer { name: "theirs".to_owned(), changes }]).model;
    let kept: BTreeSet<String> =
        restore_referenced(&mut model, [&mine, &other]).into_iter().map(|id| Ref::Node(id).to_string()).collect();
    let unresolved = targets.iter().filter(|conflict| kept.contains(&conflict.target)).cloned().collect();
    files.retain(|path, _| is_document(path));
    files.extend(serialize(&model)?);
    Ok(Taken { files, unresolved })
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
        let taken = take_theirs(&ours, &theirs, &[conflict(&format!("file:{GUIDE_PATH}"))]).expect("take").files;
        assert_eq!(taken[GUIDE_PATH], "theirs");
        assert_eq!(taken[MANIFEST_PATH], "m-ours");

        let gone = take_theirs(&ours, &files(&[]), &[conflict(&format!("file:{GUIDE_PATH}"))]).expect("take").files;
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
