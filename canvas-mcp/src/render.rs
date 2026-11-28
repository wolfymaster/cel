//! Maps app results to the JSON the tools return. The wire shape is decided here, once, and named
//! after what an agent reads; only the rule types, which exist for the wire, serialize themselves.

use canvas_app::{
    Anchor, Annotation, ChangeStatus, DescriptionView, Diagram, DiagramEdge, DiagramNode, LayerInfo, NarrationView,
    RuleReport, SearchField, SearchHit,
};
use canvas_core::{Change, ChangeKind, Diff, Element};
use serde_json::{Value, json};

use crate::wire::{AnchorWire, AnnotationReply, DescribeReply, DescriptionReply, ListReply};

fn status_name(status: ChangeStatus) -> &'static str {
    match status {
        ChangeStatus::Unchanged => "unchanged",
        ChangeStatus::Added => "added",
        ChangeStatus::Modified => "modified",
        ChangeStatus::Removed => "removed",
    }
}

fn kind_name(kind: ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Added => "added",
        ChangeKind::Modified => "modified",
        ChangeKind::Removed => "removed",
    }
}

fn field_name(field: SearchField) -> &'static str {
    match field {
        SearchField::Id => "id",
        SearchField::Name => "name",
        SearchField::Kind => "kind",
        SearchField::Tag => "tag",
    }
}

fn element_json(element: &Element) -> Value {
    match element {
        Element::Node(node) => json!(node),
        Element::Edge(edge) => json!(edge),
        Element::Machine(chart) => json!(chart),
    }
}

/// A layer's summary; `highest_open_severity` is null without open annotations and
/// `description_stale` is null without a description.
pub fn layer_json(info: &LayerInfo) -> Value {
    json!({
        "name": info.name,
        "state": info.state.as_str(),
        "has_spec": info.has_spec,
        "change_count": info.change_count,
        "open_annotations": info.open_annotations,
        "highest_open_severity": info.highest_open_severity.map(|severity| severity.to_string()),
        "description_stale": info.description_stale,
        "created_at": info.created_at,
        "updated_at": info.updated_at,
        "version": info.version,
    })
}

impl From<&Anchor> for AnchorWire {
    fn from(anchor: &Anchor) -> Self {
        match anchor {
            Anchor::Layer => Self::Layer,
            Anchor::Node(id) => Self::Node { id: id.to_string() },
            Anchor::Edge(id) => Self::Edge { id: id.to_string() },
        }
    }
}

fn annotation_reply(annotation: &Annotation, orphaned: Option<bool>) -> AnnotationReply {
    AnnotationReply {
        id: annotation.id.clone(),
        anchor: (&annotation.anchor).into(),
        kind: annotation.kind.into(),
        severity: annotation.severity.into(),
        status: annotation.status.into(),
        status_by: annotation.status_by.clone(),
        text: annotation.text.clone(),
        author: annotation.author.clone(),
        created_at: annotation.created_at,
        updated_at: annotation.updated_at,
        orphaned,
    }
}

fn description_reply(shown: &DescriptionView) -> DescriptionReply {
    DescriptionReply {
        text: shown.description.text.clone(),
        author: shown.description.author.clone(),
        updated_at: shown.description.updated_at,
        stale: shown.stale,
    }
}

/// An annotation as the tools show it, without `orphaned`, which only a listing knows.
pub fn annotation_json(annotation: &Annotation) -> Value {
    json!(annotation_reply(annotation, None))
}

/// What `set_layer_description` returns.
pub fn describe_json(layer: &str, view: &NarrationView) -> Value {
    json!(DescribeReply { layer: layer.to_owned(), description: view.description.as_ref().map(description_reply) })
}

/// What `list_annotations` returns: `{layer, description: {text, author, updated_at, stale} | null,
/// annotations: [...]}`.
pub fn narration_json(layer: &str, view: &NarrationView) -> Value {
    json!(ListReply {
        layer: layer.to_owned(),
        description: view.description.as_ref().map(description_reply),
        annotations: view
            .annotations
            .iter()
            .map(|entry| annotation_reply(&entry.annotation, Some(entry.orphaned)))
            .collect(),
    })
}

fn change_json(reference: &canvas_core::Ref, change: &Change) -> Value {
    json!({
        "ref": reference.to_string(),
        "kind": kind_name(change.kind),
        "after": change.after.as_ref().map(element_json),
    })
}

pub fn diff_json(layer: &LayerInfo, diff: &Diff) -> Value {
    let changes: Vec<Value> = diff.iter().map(|(reference, change)| change_json(reference, change)).collect();
    json!({ "layer": layer_json(layer), "changes": changes })
}

fn diagram_node_json(entry: &DiagramNode) -> Value {
    json!({
        "node": entry.node,
        "status": status_name(entry.status),
        "layers": entry.layers,
        "area": entry.area,
        "child_count": entry.child_count,
        "changed_below": entry.changed_below,
        "conflicted": entry.conflicted,
        "violations": entry.violations,
        "violation_below": entry.violation_below,
    })
}

fn diagram_edge_json(entry: &DiagramEdge) -> Value {
    json!({
        "edge": entry.edge,
        "from": entry.from,
        "to": entry.to,
        "status": status_name(entry.status),
        "layers": entry.layers,
        "conflicted": entry.conflicted,
        "violations": entry.violations,
    })
}

pub fn diagram_json(diagram: &Diagram) -> Value {
    json!({
        "focus": diagram.focus,
        "nodes": diagram.nodes.iter().map(diagram_node_json).collect::<Vec<_>>(),
        "edges": diagram.edges.iter().map(diagram_edge_json).collect::<Vec<_>>(),
        "conflicts": diagram.conflicts.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "issues": diagram.issues.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "rule_problems": diagram.rule_problems,
    })
}

pub fn hits_json(hits: &[SearchHit]) -> Value {
    let hits: Vec<Value> = hits
        .iter()
        .map(|hit| {
            json!({
                "id": hit.id,
                "name": hit.name,
                "kind": hit.kind,
                "parent_id": hit.parent_id,
                "matched": field_name(hit.matched),
            })
        })
        .collect();
    json!({ "hits": hits })
}

/// `new_violations` is present only for a view with layers: against the base alone nothing is new.
pub fn rule_report_json(report: &RuleReport) -> Value {
    json!(report)
}
