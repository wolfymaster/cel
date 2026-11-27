use std::collections::BTreeMap;

use crate::schema::{Element, Issue, Model, Ref};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Removed,
}

/// `after` carries the full element so a layer is self-contained and needs no op replay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub kind: ChangeKind,
    pub after: Option<Element>,
}

pub type Diff = BTreeMap<Ref, Change>;

/// Structural diff matched by element id: what `branch` added, modified or removed against `base`.
pub fn diff(base: &Model, branch: &Model) -> Diff {
    let before: BTreeMap<Ref, Element> = base.elements().collect();
    let after: BTreeMap<Ref, Element> = branch.elements().collect();
    let mut out = Diff::new();
    for (reference, element) in &after {
        match before.get(reference) {
            None => {
                out.insert(reference.clone(), Change { kind: ChangeKind::Added, after: Some(element.clone()) });
            }
            Some(old) if old != element => {
                out.insert(reference.clone(), Change { kind: ChangeKind::Modified, after: Some(element.clone()) });
            }
            Some(_) => {}
        }
    }
    for reference in before.keys().filter(|r| !after.contains_key(*r)) {
        out.insert(reference.clone(), Change { kind: ChangeKind::Removed, after: None });
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layer {
    pub name: String,
    pub changes: Diff,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Touch {
    pub layer: String,
    pub kind: ChangeKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Touched {
    pub touches: Vec<Touch>,
    /// The element after the last layer that touched it; `None` means removed.
    pub value: Option<Element>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Composed {
    /// Only touched elements; everything else is the base's.
    pub touched: BTreeMap<Ref, Touched>,
    /// Elements touched by more than one layer, sorted. Two layers making the identical change
    /// still count: the flag means "look at this", not "the values differ".
    pub conflicts: Vec<Ref>,
}

/// Layers apply in slice order, and the caller chooses that order (the app passes them in the order
/// the user toggled them on). On a conflict the last layer in the slice wins the value, so the
/// value depends on the order; the set of conflicts does not, because it only records which
/// elements more than one layer touched.
pub fn compose(layers: &[Layer]) -> Composed {
    let mut touched: BTreeMap<Ref, Touched> = BTreeMap::new();
    for layer in layers {
        for (reference, change) in &layer.changes {
            let entry =
                touched.entry(reference.clone()).or_insert_with(|| Touched { touches: Vec::new(), value: None });
            entry.touches.push(Touch { layer: layer.name.clone(), kind: change.kind });
            entry.value = change.after.clone();
        }
    }
    let conflicts = touched.iter().filter(|(_, t)| t.touches.len() > 1).map(|(r, _)| r.clone()).collect();
    Composed { touched, conflicts }
}

/// Applies a composition over `base`. The result may be internally inconsistent when layers that
/// touch different elements still depend on each other; see `merge`.
pub fn materialize(base: &Model, composed: &Composed) -> Model {
    let mut model = base.clone();
    for (reference, touched) in &composed.touched {
        match (reference, &touched.value) {
            (Ref::Node(id), Some(Element::Node(node))) => {
                model.nodes.insert(id.clone(), node.clone());
            }
            (Ref::Edge(id), Some(Element::Edge(edge))) => {
                model.edges.insert(id.clone(), edge.clone());
            }
            (Ref::Machine(id), Some(Element::Machine(chart))) => {
                model.machines.insert(id.clone(), chart.clone());
            }
            (Ref::Node(id), _) => {
                model.nodes.remove(id);
            }
            (Ref::Edge(id), _) => {
                model.edges.remove(id);
            }
            (Ref::Machine(id), _) => {
                model.machines.remove(id);
            }
        }
    }
    model
}

/// A composition together with its verdicts: element-level conflicts and semantic issues.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Merged {
    pub model: Model,
    pub conflicts: Vec<Ref>,
    /// Broken invariants in the merged model, such as an edge into a node another layer removed.
    /// Layers can be disjoint element-wise and still produce these.
    pub issues: Vec<Issue>,
}

/// Composes `layers` in slice order (see `compose`) and reports the resulting model, the
/// order-independent conflict set, and the semantic issues of the model that order produced. It
/// does not evaluate architecture rules; `canvas_rules::merge_checked` does.
pub fn merge(base: &Model, layers: &[Layer]) -> Merged {
    let composed = compose(layers);
    let model = materialize(base, &composed);
    let issues = model.validate();
    Merged { model, conflicts: composed.conflicts, issues }
}
