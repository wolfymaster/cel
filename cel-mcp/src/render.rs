//! Maps app results to the JSON the tools return. The wire shape is decided here, once, and named
//! after what an agent reads; only the rule types, which exist for the wire, and the impact report,
//! which `cel impact --json` prints in the same shape, serialize themselves.

use cel_app::{
    Anchor, Annotation, ChangeStatus, DescriptionView, Diagram, DiagramEdge, DiagramNode, ImpactOutcome, InboxMessage,
    LayerInfo, NarrationView, PlanParent, PlanSummary, PlanTreeChild, ReleaseView, RuleReport, SearchField, SearchHit,
};
use cel_core::{Adr, Change, ChangeKind, Diff, Element, Plan};
use cel_rules::Violation;
use serde_json::{Value, json};

use crate::error::ToolError;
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
        "branches": info.branches.iter().map(|b| json!({
            "codebase": b.codebase, "branch": b.branch, "commit": b.commit, "merged": b.merged,
        })).collect::<Vec<_>>(),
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

fn change_json(reference: &cel_core::Ref, change: &Change) -> Value {
    json!({
        "ref": reference.to_string(),
        "kind": kind_name(change.kind),
        "after": change.after.as_ref().map(element_json),
    })
}

/// The impact report as the CLI prints it with `--json`, plus what reading the code skipped.
/// What the agent is asked to do with an impact that touched nodes.
const DESCRIBE_NEXT_STEP: &str = "Draft a one- or two-sentence plain-language description of what this change does to \
     each node in `nodes` (behaviour, not line numbers; read the diff where the symbols are not enough) and send them \
     with `describe_code_change`, passing `base_commit` and `head_commit`. Viewers of the live diagram see them.";

pub fn impact_json(outcome: &ImpactOutcome) -> Result<Value, ToolError> {
    let mut report = serde_json::to_value(&outcome.report).map_err(|error| {
        tracing::error!(%error, "could not encode the impact report");
        ToolError::internal()
    })?;
    if !outcome.warnings.is_empty() {
        report["warnings"] = json!(outcome.warnings);
    }
    report["base_commit"] = json!(outcome.commits.0);
    report["head_commit"] = json!(outcome.commits.1);
    if !outcome.report.nodes.is_empty() {
        report["next_step"] = json!(DESCRIBE_NEXT_STEP);
    }
    Ok(report)
}

/// `new_violations` are the violations the layer introduces over the base, as in `check_rules`.
pub fn diff_json(layer: &LayerInfo, diff: &Diff, new_violations: &[Violation]) -> Value {
    let changes: Vec<Value> = diff.iter().map(|(reference, change)| change_json(reference, change)).collect();
    json!({ "layer": layer_json(layer), "changes": changes, "new_violations": new_violations })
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

/// `{plans: [{name, title, done, total, parent, complete, blocked, unread, release}]}`, `parent`
/// being `{plan, node}` or `null`, `blocked` the `{node, title, question}` entries waiting on the
/// person, `unread` the number of their chat messages the agent has not read and `release` the
/// release the plan ships with, or `null`.
/// A record as a list shows it: enough to follow the decision, without the reasoning behind it.
pub fn adr_summary_json(adr: &Adr) -> Value {
    json!({
        "id": adr.id,
        "title": adr.title,
        "status": adr.status,
        "decided": adr.decided,
        "severity": adr.severity,
        "decision": adr.decision,
        "check": adr.check,
        "governs": adr.governs,
        "superseded_by": adr.superseded_by,
    })
}

pub fn plan_summary_json(plans: &[PlanSummary]) -> Value {
    json!({ "plans": plans.iter().map(plan_summary_item).collect::<Vec<_>>() })
}

fn plan_summary_item(plan: &PlanSummary) -> Value {
    json!({
        "name": plan.name,
        "title": plan.title,
        "done": plan.done,
        "total": plan.total,
        "parent": plan.parent.as_ref().map(parent_json),
        "complete": plan.complete,
        "blocked": plan.blocked.iter().map(|b| json!({"node": b.node, "title": b.title, "question": b.question})).collect::<Vec<_>>(),
        "unread": plan.unread,
        "release": plan.release,
    })
}

/// `{releases: [{name, title, status, done, total, plans, shipped_at}]}`: `plans` counts every plan
/// of the release, nested ones included; `done` and `total` count task nodes across them.
pub fn release_summary_json(releases: &[ReleaseView]) -> Value {
    let releases: Vec<Value> = releases
        .iter()
        .map(|view| {
            json!({
                "name": view.release.name,
                "title": view.release.title,
                "status": view.status,
                "done": view.done,
                "total": view.total,
                "plans": view.plans.len(),
                "shipped_at": view.release.shipped_at,
            })
        })
        .collect();
    json!({ "releases": releases })
}

/// `{release, status, progress: {done, total}, plans, hints}`: the release record (title, `needs`
/// ordering its plans, `layer`), where it stands, its plans as `list_plans` shows them, and
/// suggested next steps.
pub fn release_view_json(view: &ReleaseView, hints: &[String]) -> Value {
    json!({
        "release": view.release,
        "status": view.status,
        "progress": { "done": view.done, "total": view.total },
        "plans": view.plans.iter().map(plan_summary_item).collect::<Vec<_>>(),
        "hints": hints,
    })
}

fn parent_json(parent: &PlanParent) -> Value {
    json!({ "plan": parent.plan, "node": parent.node })
}

/// `{plan, ready: [node id], progress: {done, total}, children, parent, inbox, hints: [text]}`: the
/// plan (without its chat; `inbox` holds what the person wrote that the agent has not read),
/// what an agent may start next, the plans nested under its nodes (`{node, name, title, done, total,
/// complete}` each, one level), the node it hangs from (`{plan, node}` or `null`), and suggested
/// next steps.
pub fn plan_view_json(
    plan: &Plan,
    inbox: &[InboxMessage],
    children: &[PlanTreeChild],
    parent: Option<&PlanParent>,
    hints: &[String],
) -> Value {
    let (done, total) = plan.progress();
    let ready: Vec<&str> = plan.ready().iter().map(|node| node.id.as_str()).collect();
    let children: Vec<Value> = children
        .iter()
        .map(|child| {
            json!({
                "node": child.node_id,
                "name": child.plan.name,
                "title": child.plan.title,
                "done": child.plan.done,
                "total": child.plan.total,
                "complete": child.plan.complete,
            })
        })
        .collect();
    let mut plan_json = json!(plan);
    if let Some(fields) = plan_json.as_object_mut() {
        fields.remove("messages");
        fields.remove("agent_read");
    }
    json!({
        "plan": plan_json,
        "inbox": inbox,
        "ready": ready,
        "progress": { "done": done, "total": total },
        "children": children,
        "parent": parent.map(parent_json),
        "hints": hints,
    })
}
