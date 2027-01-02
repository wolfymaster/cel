//! The changes sidebar: for every active layer, the nodes and edges it changed, the rule
//! violations it introduces and the elements another active layer also touches, each one a button
//! that takes the diagram to the element.
//!
//! Pure: `sidebar_view` works out what to show from the inputs the server gathered, and
//! `sidebar_html` writes it. The server patches the whole `#sidebar-body` and nothing inside it, so
//! the page keeps no state that the markup has to carry, except what the signals hold (the layer
//! that is open, the row limit, the selection) and what `data-preserve-attr` keeps (a collapsed
//! group).
//!
//! Rows are the nodes and edges of a layer's diff. Machines (statecharts) are left out: they are
//! not drawn, so there is nowhere to navigate to, and their changes show up as the node that owns
//! them only when that node changes too. Counts cover the same elements as the rows.
//!
//! Each section also lists the layer's annotations (see `AnnotationEntry`). The open/resolved
//! filter is client-side: every row carries its own `data-show` over the page's
//! `$annotationFilter` signal, so changing the filter costs the server nothing. That one signal drives
//! every layer's block. Open annotations are listed first and capped apart from the closed ones.
//!
//! Rows, annotation rows, violation entries, the element links of one violation and conflict entries are each capped
//! per layer at the view's row limit, which starts at `SIDEBAR_ROW_CAP` and grows by that much each
//! time the "Show more" button is pressed, up to `SIDEBAR_ROW_HARD_MAX`. A layer with a few
//! thousand changes would otherwise resend about a megabyte of markup on every stream re-open, for
//! rows nobody scrolls to. What a cap cuts is announced as a plain "+N more" line. The limit is
//! the page's one `$sidebarLimit` signal, so pressing "Show more" in one layer's section raises it
//! for all of them.

use std::collections::BTreeSet;

use cel_app::{
    Anchor, Annotation, AnnotationSeverity, AnnotationStatus, AnnotationView, LayerInfo, LinkedBranch, NarrationView,
    PushedLayer, WorktreeMark, area_of,
};
use cel_core::{Change, ChangeKind, Composed, Element, Layer, LifecycleState, Model, Ref, RuleSeverity, compose};
use cel_rules::Violation;
use xxhash_rust::xxh3::xxh3_64;

use crate::page::{js_literal, utc_time_of_day, worktree_badges};
use crate::plan_page::percent_encode;
use crate::render::{SIDEBAR_ID, esc, first_line};
use crate::scene::{NavResolver, NavTarget, Unreachable, World, base_element};

/// Rows each layer shows until the user asks for more, and how many more each request adds. About
/// 300 bytes of markup per row.
pub const SIDEBAR_ROW_CAP: usize = 400;
/// The most rows a layer shows however far the user asks: bounds the work and the markup of one
/// stream re-open when the limit comes from the client.
pub const SIDEBAR_ROW_HARD_MAX: usize = 20_000;

/// Group heading of the elements that sit at the top level.
const TOP_LEVEL_HEADING: &str = "Top level";
/// Separator of a group's breadcrumb.
const BREADCRUMB_SEPARATOR: &str = " / ";
/// Prefix of a group's DOM id, which stays the same while the group's path does.
const GROUP_ID_PREFIX: &str = "grp-";
/// Prefix of the DOM id of a layer's body, which its heading's `aria-controls` names.
const BODY_ID_PREFIX: &str = "lyr-";
/// Prefix of the DOM id of an annotation's row, so a morph pairs rows by annotation and not by position.
const ANNOTATION_ID_PREFIX: &str = "ann-";
/// Prefix of the DOM id of an unreachable element's reason, which `aria-describedby` names.
const REASON_ID_PREFIX: &str = "why-";
/// Separator between the parts a DOM id is hashed from; no part can contain it as text.
const ID_KEY_SEPARATOR: char = '\u{1f}';
/// What an orphaned annotation row says on hover and to assistive technology.
const ORPHANED_REASON: &str = "its element is in neither the model nor this layer";
/// The values of the page's `$annotationFilter` signal and the label of the button that sets each.
/// `data-show` of what belongs to open annotations: shown under the Open and All filters.
const OPEN_ROWS_SHOW: &str = "$annotationFilter !== 'resolved'";
/// `data-show` of what belongs to resolved and dismissed annotations: shown under the Resolved and All filters.
const CLOSED_ROWS_SHOW: &str = "$annotationFilter !== 'open'";
const NO_OPEN_ANNOTATIONS_TEXT: &str = "No open annotations.";
const NO_CLOSED_ANNOTATIONS_TEXT: &str = "No resolved annotations.";
const ANNOTATION_FILTERS: [(&str, &str); 3] = [("open", "Open"), ("resolved", "Resolved"), ("all", "All")];
/// Client-only event that asks the page to centre on the selection ring again; see `PAN_ZOOM`.
pub const REVEAL_EVENT: &str = "cel:reveal";

const NO_LAYER_TEXT: &str = "No layer is on. Turn a layer on above to see its changes.";
const RULES_OFF_TEXT: &str = "rules off";
const NO_RULES_TEXT: &str = "no rules loaded";

/// `limit` as the view uses it: at least one page of rows, at most the hard maximum.
pub fn clamp_row_limit(requested: usize) -> usize {
    requested.clamp(SIDEBAR_ROW_CAP, SIDEBAR_ROW_HARD_MAX)
}

/// Whether a layer's rule violations were looked for, which decides what the sidebar may say
/// about their number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RulesState {
    /// The Rules toggle is off.
    Off,
    /// The base has no rule files, so a count of zero would mean nothing.
    NoneLoaded,
    Loaded,
}

/// One active layer as the server gathered it.
#[derive(Clone, Debug)]
pub struct LayerInput {
    pub info: LayerInfo,
    /// The layer's name and diff against the base.
    pub layer: Layer,
    /// The base with this layer alone composed over it, removed elements included, which is where
    /// the layer's own moves are honoured.
    pub world: World,
    pub rules: RulesState,
    /// The violations this layer introduces over the base; empty unless `rules` is `Loaded`.
    pub violations: Vec<Violation>,
    /// Set when the layer is read from a linked worktree.
    pub mark: Option<WorktreeMark>,
    /// What agents wrote about the layer.
    pub narration: NarrationView,
    /// Branches the layer might be written on, as codebase and name, for a person to confirm.
    pub suggested: Vec<(String, String)>,
}

/// Everything `sidebar_view` reads.
pub struct SidebarInputs<'a> {
    pub base: &'a Model,
    /// The composition of all active layers, which is what the diagram draws and so what a row
    /// has to navigate in.
    pub view_world: &'a World,
    /// Active layers in toggle order.
    pub layers: Vec<LayerInput>,
    pub max_depth: usize,
    /// Rows per layer; see `clamp_row_limit`.
    pub row_limit: usize,
    /// Where a branch is linked to a layer and taken off it.
    pub branches_route: String,
    /// Where a drafted layer is folded into the model.
    pub promote_route: String,
    /// Where a drafted layer is pushed to the project's repository.
    pub push_route: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub added: usize,
    pub modified: usize,
    pub removed: usize,
}

/// An element named in the sidebar and where the diagram shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub reference: Ref,
    pub label: String,
    pub nav: Result<NavTarget, Unreachable>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub link: Link,
    pub status: ChangeKind,
    pub kind: String,
    /// What changed, for a modified element.
    pub fields: Vec<&'static str>,
    pub violated: bool,
    /// Another active layer touches the element too.
    pub conflicted: bool,
}

/// Rows that share a breadcrumb of container names, outermost first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub path: Vec<String>,
    pub rows: Vec<Row>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvariantRef {
    pub id: String,
    /// The invariant node's name, when the diagram has such a node.
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViolationEntry {
    pub severity: RuleSeverity,
    pub rule: String,
    pub invariant: Option<InvariantRef>,
    pub message: String,
    pub elements: Vec<Link>,
    /// Flagged elements beyond the limit that are not listed.
    pub hidden_elements: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictEntry {
    pub element: Link,
    /// Every active layer that touches it, in toggle order.
    pub layers: Vec<String>,
}

/// Where an annotation's row leads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnnotationTarget {
    /// About the layer as a whole: nowhere to navigate to.
    Layer,
    /// About a node or an edge, which the diagram may or may not draw (`Link::nav`).
    Element(Link),
    /// Its element is gone from the model.
    Orphaned,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnnotationEntry {
    pub annotation: Annotation,
    pub target: AnnotationTarget,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    pub state: LifecycleState,
    pub counts: Counts,
    pub rules: RulesState,
    pub violations: Vec<ViolationEntry>,
    /// Violation entries beyond the limit that are not listed.
    pub hidden_violations: usize,
    pub conflicts: Vec<ConflictEntry>,
    /// Conflict entries beyond the limit that are not listed.
    pub hidden_conflicts: usize,
    pub groups: Vec<Group>,
    /// Open annotations (most severe first, then oldest first) followed by the resolved and dismissed
    /// ones in the same order. The two groups are capped separately so that closed annotations never
    /// push an open one out of the list.
    pub annotations: Vec<AnnotationEntry>,
    /// Open annotations beyond the limit that are not listed.
    pub hidden_open_annotations: usize,
    /// Resolved and dismissed annotations beyond the limit that are not listed.
    pub hidden_closed_annotations: usize,
    /// Open annotations the layer has, listed or not.
    pub open_annotation_total: usize,
    /// Resolved and dismissed annotations the layer has, listed or not.
    pub closed_annotation_total: usize,
    /// Rows beyond the limit that are not shown.
    pub hidden: usize,
    /// The row limit this section was cut at.
    pub limit: usize,
    /// Set when the layer is read from a linked worktree.
    pub mark: Option<WorktreeMark>,
    /// Where the layer's code is written.
    pub branches: Vec<LinkedBranch>,
    pub suggested: Vec<(String, String)>,
    /// Whether the layer takes no more changes, its branches included.
    pub terminal: bool,
    /// Whether the layer can be folded into the model from here.
    pub promotable: bool,
    /// Whether the layer can be pushed to the project's repository from here.
    pub pushable: bool,
    /// The branch it was last pushed as.
    pub pushed: Option<PushedLayer>,
    /// Whether the repository moved on from what was pushed, so that merging only closes the layer.
    pub superseded: bool,
}

impl Section {
    fn violation_total(&self) -> usize {
        self.violations.len() + self.hidden_violations
    }

    fn conflict_total(&self) -> usize {
        self.conflicts.len() + self.hidden_conflicts
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SidebarView {
    /// See `SidebarInputs::branches_route`.
    pub branches_route: String,
    /// See `SidebarInputs::promote_route`.
    pub promote_route: String,
    /// See `SidebarInputs::push_route`.
    pub push_route: String,
    pub sections: Vec<Section>,
}

/// What a node or edge is called, kind and place, from the world that holds it.
struct Described {
    kind: String,
    label: String,
    /// Names of the containers around the node, or around the edge's source, outermost first.
    path: Vec<String>,
}

fn describe(world: &World, reference: &Ref) -> Option<Described> {
    let path_of =
        |id| world.ancestors(id).iter().rev().filter_map(|a| world.nodes.get(a)).map(|n| n.name.clone()).collect();
    match reference {
        Ref::Node(id) => {
            let node = world.nodes.get(id)?;
            Some(Described { kind: node.kind.as_str().to_owned(), label: node.name.clone(), path: path_of(id) })
        }
        Ref::Edge(id) => {
            let edge = world.edges.get(id)?;
            let name = |end: &cel_core::Id| world.nodes.get(end).map_or_else(|| end.to_string(), |n| n.name.clone());
            let label = format!("{} -> {} ({})", name(&edge.from), name(&edge.to), edge.kind.as_str());
            Some(Described { kind: edge.kind.as_str().to_owned(), label, path: path_of(&edge.from) })
        }
        Ref::Machine(_) => None,
    }
}

/// Which of `checks` differ, by name.
fn differing(checks: &[(&'static str, bool)]) -> Vec<&'static str> {
    checks.iter().filter(|(_, differs)| *differs).map(|(name, _)| *name).collect()
}

/// The fields of a node or edge that `after` changes, by the names the sidebar shows. `area` is
/// listed beside `tags` because the area comes from a tag and is what the diagram colours by.
fn changed_fields(before: &Element, after: &Element) -> Vec<&'static str> {
    match (before, after) {
        (Element::Node(a), Element::Node(b)) => differing(&[
            ("name", a.name != b.name),
            ("parent", a.parent_id != b.parent_id),
            ("kind", a.kind != b.kind),
            ("area", area_of(a) != area_of(b)),
            ("tags", a.tags != b.tags),
            ("contract", a.contract != b.contract),
            ("code refs", a.code_refs != b.code_refs),
            ("notes", a.notes != b.notes),
            ("props", a.props != b.props),
        ]),
        (Element::Edge(a), Element::Edge(b)) => differing(&[
            ("from", a.from != b.from),
            ("to", a.to != b.to),
            ("kind", a.kind != b.kind),
            ("label", a.label != b.label),
        ]),
        _ => Vec::new(),
    }
}

fn fields_of(base: &Model, reference: &Ref, change: &Change) -> Vec<&'static str> {
    match (change.kind, base_element(base, reference), &change.after) {
        (ChangeKind::Modified, Some(before), Some(after)) => changed_fields(&before, after),
        _ => Vec::new(),
    }
}

/// A row before it has been cut to the limit and given somewhere to navigate to.
struct Draft {
    reference: Ref,
    described: Described,
    status: ChangeKind,
    fields: Vec<&'static str>,
    violated: bool,
    conflicted: bool,
}

fn link(resolver: &mut NavResolver, world: &World, reference: Ref) -> Link {
    let label = describe(world, &reference).map_or_else(|| reference.to_string(), |d| d.label);
    let nav = resolver.resolve(&reference);
    Link { reference, label, nav }
}

/// Sort key of the annotation list: most severe first, then oldest, with the id as a tie-break so
/// the order is the same on every render.
fn annotation_order(annotation: &Annotation) -> (std::cmp::Reverse<AnnotationSeverity>, u64, &str) {
    (std::cmp::Reverse(annotation.severity), annotation.created_at, annotation.id.as_str())
}

fn annotation_entry(resolver: &mut NavResolver, world: &World, view: &AnnotationView) -> AnnotationEntry {
    let annotation = view.annotation.clone();
    let target = match (&annotation.anchor, view.orphaned) {
        (_, true) => AnnotationTarget::Orphaned,
        (Anchor::Layer, false) => AnnotationTarget::Layer,
        (Anchor::Node(id), false) => AnnotationTarget::Element(link(resolver, world, Ref::Node(id.clone()))),
        (Anchor::Edge(id), false) => AnnotationTarget::Element(link(resolver, world, Ref::Edge(id.clone()))),
    };
    AnnotationEntry { annotation, target }
}

fn violation_entry(
    resolver: &mut NavResolver,
    input: &LayerInput,
    view_world: &World,
    v: &Violation,
    limit: usize,
) -> ViolationEntry {
    let invariant = v
        .invariant_id
        .as_ref()
        .or(v.adr_id.as_ref())
        .map(|id| InvariantRef { id: id.to_string(), name: view_world.nodes.get(id).map(|n| n.name.clone()) });
    let elements = v.element_refs.iter().take(limit).map(|r| link(resolver, &input.world, r.clone())).collect();
    ViolationEntry {
        severity: v.severity,
        rule: v.rule.to_string(),
        invariant,
        message: v.message.clone(),
        elements,
        hidden_elements: v.element_refs.len().saturating_sub(limit),
    }
}

fn section(inputs: &SidebarInputs, input: &LayerInput, composed: &Composed, resolver: &mut NavResolver) -> Section {
    let name = input.layer.name.clone();
    // `conflicts` is sorted, see `compose`.
    let conflicted_here = |reference: &Ref| composed.conflicts.binary_search(reference).is_ok();
    let flagged: BTreeSet<&Ref> = input.violations.iter().flat_map(|v| &v.element_refs).collect();

    let mut counts = Counts::default();
    let mut drafts: Vec<Draft> = Vec::new();
    for (reference, change) in &input.layer.changes {
        // The layer's world is built from this diff, so only a machine has no description: it is not drawn.
        let Some(described) = describe(&input.world, reference) else {
            continue;
        };
        match change.kind {
            ChangeKind::Added => counts.added += 1,
            ChangeKind::Modified => counts.modified += 1,
            ChangeKind::Removed => counts.removed += 1,
        }
        drafts.push(Draft {
            reference: reference.clone(),
            described,
            status: change.kind,
            fields: fields_of(inputs.base, reference, change),
            violated: flagged.contains(reference),
            conflicted: conflicted_here(reference),
        });
    }
    drafts.sort_by(|a, b| {
        (&a.described.path, &a.described.label, &a.reference).cmp(&(
            &b.described.path,
            &b.described.label,
            &b.reference,
        ))
    });
    let hidden = drafts.len().saturating_sub(inputs.row_limit);
    drafts.truncate(inputs.row_limit);

    let mut groups: Vec<Group> = Vec::new();
    for draft in drafts {
        let Described { kind, label, path } = draft.described;
        let nav = resolver.resolve(&draft.reference);
        let row = Row {
            link: Link { reference: draft.reference, label, nav },
            status: draft.status,
            kind,
            fields: draft.fields,
            violated: draft.violated,
            conflicted: draft.conflicted,
        };
        match groups.last_mut() {
            Some(group) if group.path == path => group.rows.push(row),
            _ => groups.push(Group { path, rows: vec![row] }),
        }
    }

    let limit = inputs.row_limit;
    let violations = input
        .violations
        .iter()
        .take(limit)
        .map(|v| violation_entry(resolver, input, inputs.view_world, v, limit))
        .collect();
    let in_conflict: Vec<&Ref> = composed
        .conflicts
        .iter()
        .filter(|reference| !matches!(reference, Ref::Machine(_)) && input.layer.changes.contains_key(*reference))
        .collect();
    let conflicts = in_conflict
        .iter()
        .take(limit)
        .filter_map(|reference| {
            let Some(touched) = composed.touched.get(*reference) else {
                debug_assert!(false, "every conflicting element is touched by some layer: {reference}");
                return None;
            };
            Some(ConflictEntry {
                element: link(resolver, inputs.view_world, (*reference).clone()),
                layers: touched.touches.iter().map(|touch| touch.layer.clone()).collect(),
            })
        })
        .collect();

    let mut ordered: Vec<&AnnotationView> = input.narration.annotations.iter().collect();
    ordered.sort_by(|a, b| annotation_order(&a.annotation).cmp(&annotation_order(&b.annotation)));
    let (open, closed): (Vec<&AnnotationView>, Vec<&AnnotationView>) =
        ordered.into_iter().partition(|view| view.annotation.status == AnnotationStatus::Open);
    let annotations = open
        .iter()
        .take(limit)
        .chain(closed.iter().take(limit))
        .map(|view| annotation_entry(resolver, &input.world, view))
        .collect();

    Section {
        name,
        state: input.info.state,
        counts,
        rules: input.rules,
        violations,
        hidden_violations: input.violations.len().saturating_sub(limit),
        conflicts,
        hidden_conflicts: in_conflict.len().saturating_sub(limit),
        annotations,
        hidden_open_annotations: open.len().saturating_sub(limit),
        hidden_closed_annotations: closed.len().saturating_sub(limit),
        open_annotation_total: open.len(),
        closed_annotation_total: closed.len(),
        groups,
        hidden,
        limit,
        mark: input.mark.clone(),
        branches: input.info.branches.clone(),
        suggested: input.suggested.clone(),
        terminal: input.info.terminal,
        promotable: input.info.promotable,
        pushable: input.info.pushable,
        pushed: input.info.pushed.clone(),
        superseded: input.info.superseded,
    }
}

/// What the sidebar shows for `inputs`: one section per active layer, in toggle order.
pub fn sidebar_view(inputs: &SidebarInputs) -> SidebarView {
    let layers: Vec<Layer> = inputs.layers.iter().map(|l| l.layer.clone()).collect();
    let composed = compose(&layers);
    let mut resolver = NavResolver::new(inputs.view_world, inputs.max_depth);
    let sections = inputs.layers.iter().map(|input| section(inputs, input, &composed, &mut resolver)).collect();
    SidebarView {
        branches_route: inputs.branches_route.clone(),
        promote_route: inputs.promote_route.clone(),
        push_route: inputs.push_route.clone(),
        sections,
    }
}

fn status_word(status: ChangeKind) -> &'static str {
    match status {
        ChangeKind::Added => "added",
        ChangeKind::Modified => "modified",
        ChangeKind::Removed => "removed",
    }
}

/// The click handler of an element: drill to the focus that draws it, leaving a trail to go back
/// along, select it, and tell the page the element was asked for, so that a click on the element
/// that is already selected (which changes no signal and so opens no stream) still centres it. The
/// event carries the ring's `data-select` value so the page can tell a ring that is already this
/// element's from one that is still to arrive. Every literal arrives escaped for an attribute.
pub(crate) fn nav_handler(target: &NavTarget, reference: &Ref) -> String {
    let focus_text = target.focus.as_ref().map_or("", |f| f.as_str());
    let focus = js_literal(focus_text);
    let selected = js_literal(&reference.to_string());
    let ring = js_literal(&format!("{focus_text}|{}", target.dom_id));
    format!(
        "if ($focus !== {focus}) {{ $_trail = [...$_trail, $focus]; $focus = {focus} }} $selected = {selected}; \
         document.dispatchEvent(new CustomEvent('{REVEAL_EVENT}', {{ detail: {ring} }}))"
    )
}

/// Whether a layer is the open one: the chosen layer if it is still active, else the first.
///
/// `.at(0)`, never `[0]`: Datastar's signal proxy creates any key it is asked for, so reading
/// `$layers[0]` while the last layer is being turned off writes `""` into `$layers`. The page then
/// asks for the layer `""`, the server resets it to no layers, the read runs again, and the
/// stream never settles, leaving the old diagram on screen.
fn open_expr(literal: &str) -> String {
    format!("(($layers.includes($_sidebarLayer) ? $_sidebarLayer : $layers.at(0)) === {literal})")
}

/// A DOM id made of `prefix` and a hash of `parts`, so it is the same for the same place on every
/// render and holds nothing that needs escaping, whatever the names in `parts` are.
fn hashed_id(prefix: &str, parts: &[&str]) -> String {
    let key = parts.join(&ID_KEY_SEPARATOR.to_string());
    format!("{prefix}{:016x}", xxh3_64(key.as_bytes()))
}

fn group_id(layer: &str, path: &[String]) -> String {
    let parts: Vec<&str> = std::iter::once(layer).chain(path.iter().map(String::as_str)).collect();
    hashed_id(GROUP_ID_PREFIX, &parts)
}

/// A button for an element. One that cannot be navigated to stays focusable and says why through
/// `aria-describedby`, but has no handler. `scope` says where in the sidebar the button sits, so
/// that the same element listed twice gets two reason ids.
fn row_button(class: &str, link: &Link, inner: &str, scope: &[&str]) -> String {
    match &link.nav {
        Ok(target) => format!(
            r#"<button type="button" class="{class}" data-on:click="{}">{inner}</button>"#,
            nav_handler(target, &link.reference),
        ),
        Err(reason) => {
            let reference = link.reference.to_string();
            let parts: Vec<&str> = scope.iter().copied().chain(std::iter::once(reference.as_str())).collect();
            let id = hashed_id(REASON_ID_PREFIX, &parts);
            format!(
                r#"<button type="button" class="{class} unreachable" aria-disabled="true" aria-describedby="{id}">{inner}<span class="reason" id="{id}">{reason}</span></button>"#,
                reason = esc(&reason.to_string()),
            )
        }
    }
}

fn row_html(layer: &str, row: &Row) -> String {
    let status = status_word(row.status);
    let mut class = format!("row status-{status}");
    if row.violated {
        class.push_str(" violated");
    }
    if row.conflicted {
        class.push_str(" conflicted");
    }
    let fields = if row.fields.is_empty() {
        String::new()
    } else {
        format!(r#"<span class="fields">{}</span>"#, esc(&row.fields.join(", ")))
    };
    let cues = format!(
        "{}{}",
        if row.violated { r#"<span class="cue">breaks a rule</span>"# } else { "" },
        if row.conflicted { r#"<span class="cue">conflict</span>"# } else { "" },
    );
    let inner = format!(
        r#"<i class="swatch {status}"></i><span class="status-label">{status}</span><span class="kind">{}</span><span class="name">{}</span>{fields}{cues}"#,
        esc(&row.kind),
        esc(&row.link.label),
    );
    row_button(&class, &row.link, &inner, &[layer, "row"])
}

fn element_button(link: &Link, scope: &[&str]) -> String {
    let inner = format!(r#"<span class="name">{}</span>"#, esc(&link.label));
    row_button("ref", link, &inner, scope)
}

/// A plain line saying how many entries a cap cut, or nothing when none was.
fn more_html(hidden: usize) -> String {
    if hidden == 0 { String::new() } else { format!(r#"<p class="more">+{hidden} more</p>"#) }
}

fn violations_html(layer: &str, section: &Section) -> String {
    if section.violations.is_empty() {
        return String::new();
    }
    let mut out = String::from(r#"<div class="violations"><h4>Violations</h4><ul>"#);
    for (at, entry) in section.violations.iter().enumerate() {
        let invariant = match &entry.invariant {
            Some(InvariantRef { id, name: Some(name) }) => {
                format!(r#"<span class="invariant">{} ({})</span>"#, esc(id), esc(name))
            }
            Some(InvariantRef { id, name: None }) => format!(r#"<span class="invariant">{}</span>"#, esc(id)),
            None => String::new(),
        };
        let at = at.to_string();
        let elements: String = entry
            .elements
            .iter()
            .enumerate()
            .map(|(pos, link)| element_button(link, &[layer, "violation", &at, &pos.to_string()]))
            .collect();
        out.push_str(&format!(
            r#"<li class="violation violation-{severity}"><span class="severity">{severity}</span><span class="rule">{rule}</span>{invariant}<span class="message">{message}</span><span class="elements">{elements}{more}</span></li>"#,
            severity = entry.severity,
            rule = esc(&entry.rule),
            message = esc(&entry.message),
            more = more_html(entry.hidden_elements),
        ));
    }
    out.push_str("</ul>");
    out.push_str(&more_html(section.hidden_violations));
    out.push_str("</div>");
    out
}

fn conflicts_html(layer: &str, section: &Section) -> String {
    if section.conflicts.is_empty() {
        return String::new();
    }
    let mut out = String::from(r#"<div class="conflicts"><h4>Conflicts</h4><ul>"#);
    for entry in &section.conflicts {
        out.push_str(&format!(
            r#"<li class="conflict">{}<span class="also">changed by {}</span></li>"#,
            element_button(&entry.element, &[layer, "conflict"]),
            esc(&entry.layers.join(", ")),
        ));
    }
    out.push_str("</ul>");
    out.push_str(&more_html(section.hidden_conflicts));
    out.push_str("</div>");
    out
}

fn annotation_status_text(annotation: &Annotation) -> String {
    match (&annotation.status_by, annotation.status) {
        (Some(by), status) if status != AnnotationStatus::Open => format!("{status} by {by}"),
        (_, status) => status.to_string(),
    }
}

/// The `data-show` of an annotation's row: open ones follow the Open filter, the others the
/// Resolved filter, and All shows every row.
fn annotation_show_expr(status: AnnotationStatus) -> &'static str {
    match status {
        AnnotationStatus::Open => OPEN_ROWS_SHOW,
        AnnotationStatus::Resolved | AnnotationStatus::Dismissed => CLOSED_ROWS_SHOW,
    }
}

fn annotation_row_html(layer: &str, entry: &AnnotationEntry) -> String {
    let annotation = &entry.annotation;
    let anchor = match &entry.target {
        AnnotationTarget::Element(link) => link.label.clone(),
        AnnotationTarget::Layer | AnnotationTarget::Orphaned => annotation.anchor.to_string(),
    };
    let inner = format!(
        concat!(
            r#"<i class="swatch sev-{severity}"></i><span class="sev-label">{severity}</span>"#,
            r#"<span class="kind">{kind}</span><span class="status-label">{status}</span>"#,
            r#"<span class="name" title="{full}">{first}</span>"#,
            r#"<span class="fields">{anchor} by {author}</span>"#,
        ),
        severity = annotation.severity,
        kind = annotation.kind,
        status = esc(&annotation_status_text(annotation)),
        full = esc(&annotation.text),
        first = esc(&first_line(&annotation.text)),
        anchor = esc(&anchor),
        author = esc(&annotation.author),
    );
    let class = format!("row annotation ann-{}", annotation.status);
    let button = match &entry.target {
        AnnotationTarget::Element(link) => {
            row_button(&class, link, &inner, &[layer, "annotation", annotation.id.as_str()])
        }
        AnnotationTarget::Layer => format!(r#"<div class="{class}">{inner}</div>"#),
        AnnotationTarget::Orphaned => {
            let id = hashed_id(REASON_ID_PREFIX, &[layer, "annotation", annotation.id.as_str()]);
            format!(
                r#"<button type="button" class="{class} unreachable" aria-disabled="true" aria-describedby="{id}">{inner}<span class="cue">orphaned</span><span class="reason" id="{id}">{ORPHANED_REASON}</span></button>"#
            )
        }
    };
    let li_id = hashed_id(ANNOTATION_ID_PREFIX, &[layer, "annotation", annotation.id.as_str()]);
    format!(
        r#"<li class="ann" id="{li_id}" data-status="{status}" data-preserve-attr="style" data-show="{show}">{button}</li>"#,
        status = annotation.status,
        show = annotation_show_expr(annotation.status),
    )
}

/// A line under the annotation list that only the filters named by `show` display: the "+N more" of
/// a capped group, or the empty state of a group with nothing in it.
fn annotation_note_html(class: &str, text: &str, show: &str) -> String {
    format!(r#"<p class="{class}" data-preserve-attr="style" data-show="{show}">{text}</p>"#)
}

/// One global `$annotationFilter` drives the block of every layer: choosing a filter in one layer's
/// section changes it for all of them.
fn annotations_html(layer: &str, section: &Section) -> String {
    if section.annotations.is_empty() {
        return String::new();
    }
    let filters: String = ANNOTATION_FILTERS
        .iter()
        .map(|(value, label)| {
            format!(
                r#"<button type="button" class="filter-btn" data-preserve-attr="class aria-pressed" data-class="{{active: $annotationFilter === '{value}'}}" data-attr="{{'aria-pressed': $annotationFilter === '{value}' ? 'true' : 'false'}}" data-on:click="$annotationFilter = '{value}'">{label}</button>"#
            )
        })
        .collect();
    let rows = |status: AnnotationStatus| -> String {
        let is_open = status == AnnotationStatus::Open;
        section
            .annotations
            .iter()
            .filter(|entry| (entry.annotation.status == AnnotationStatus::Open) == is_open)
            .map(|entry| annotation_row_html(layer, entry))
            .collect()
    };
    let mut notes = String::new();
    if section.open_annotation_total == 0 {
        notes.push_str(&annotation_note_html("empty", NO_OPEN_ANNOTATIONS_TEXT, "$annotationFilter === 'open'"));
    }
    if section.closed_annotation_total == 0 {
        notes.push_str(&annotation_note_html("empty", NO_CLOSED_ANNOTATIONS_TEXT, "$annotationFilter === 'resolved'"));
    }
    let more = |hidden: usize, show: &str| {
        if hidden == 0 { String::new() } else { annotation_note_html("more", &format!("+{hidden} more"), show) }
    };
    format!(
        r#"<div class="annotations"><h4>Annotations</h4><div class="filter" role="group" aria-label="Show annotations">{filters}</div>{notes}<ul>{open}</ul>{more_open}<ul>{closed}</ul>{more_closed}</div>"#,
        open = rows(AnnotationStatus::Open),
        closed = rows(AnnotationStatus::Resolved),
        more_open = more(section.hidden_open_annotations, OPEN_ROWS_SHOW),
        more_closed = more(section.hidden_closed_annotations, CLOSED_ROWS_SHOW),
    )
}

fn rules_text(section: &Section) -> String {
    match section.rules {
        RulesState::Off => RULES_OFF_TEXT.to_owned(),
        RulesState::NoneLoaded => NO_RULES_TEXT.to_owned(),
        RulesState::Loaded => match section.violation_total() {
            1 => "1 violation".to_owned(),
            n => format!("{n} violations"),
        },
    }
}

/// The button that raises the shared row limit, or at the hard maximum a line saying that the
/// rest is not shown, since no further request would be honoured.
fn show_more_html(section: &Section) -> String {
    if section.hidden == 0 {
        return String::new();
    }
    if section.limit >= SIDEBAR_ROW_HARD_MAX {
        return format!(r#"<p class="more">{} more not shown</p>"#, section.hidden);
    }
    let next = (section.limit + SIDEBAR_ROW_CAP).min(SIDEBAR_ROW_HARD_MAX);
    format!(
        r#"<button type="button" class="show-more" data-on:click="$sidebarLimit = {next}">Show {} more</button>"#,
        section.hidden.min(next - section.limit),
    )
}

/// Where a worktree layer is read from and when its files last changed, then its badges.
fn worktree_html(mark: Option<&WorktreeMark>) -> String {
    let Some(found) = mark else {
        return String::new();
    };
    let modified = found.modified_ms.map(|ms| format!(", modified {}", utc_time_of_day(ms))).unwrap_or_default();
    format!(r#"<span class="worktree-place">{}{modified}</span>{}"#, esc(&found.place), worktree_badges(mark))
}

/// The branches the layer's code is on, and those that may be: a shared name is only a hint, so a
/// person links them.
fn branches_html(section: &Section, route: &str) -> String {
    if section.branches.is_empty() && section.suggested.is_empty() {
        return String::new();
    }
    let button = |action: &str, text: &str, codebase: &str, branch: &str| {
        let [layer, codebase, branch] = [&section.name, codebase, branch].map(percent_encode);
        let click = esc(&format!("@{action}('{route}?layer={layer}&codebase={codebase}&branch={branch}')"));
        format!(r#"<button type="button" class="filter-btn" data-on:click="{click}">{text}</button>"#)
    };
    let linked = section.branches.iter().map(|LinkedBranch { codebase, branch, merged, .. }| {
        let (class, state) = if *merged { ("merged", "merged") } else { ("open", "not merged") };
        let unlink = if section.terminal { String::new() } else { button("delete", "Unlink", codebase, branch) };
        format!(
            r#"<li><b>{}</b> <code>{}</code> <span class="branch-{class}">{state}</span>{unlink}</li>"#,
            esc(codebase),
            esc(branch),
        )
    });
    let suggested = section.suggested.iter().map(|(codebase, branch)| {
        format!(
            r#"<li><b>{}</b> <code>{}</code> <span class="branch-hint">same name, not linked</span>{}</li>"#,
            esc(codebase),
            esc(branch),
            button("post", "Link", codebase, branch),
        )
    });
    format!(
        r#"<div class="branches"><h4>Code branches</h4><ul>{}</ul></div>"#,
        linked.chain(suggested).collect::<String>()
    )
}

/// Folding a layer in changes the model everybody sees, so it is confirmed, and says so when the
/// layer breaks rules.
fn promote_html(section: &Section, route: &str) -> String {
    if !section.promotable {
        return String::new();
    }
    let broken = match section.violation_total() {
        0 => String::new(),
        1 => "It breaks 1 rule. ".to_owned(),
        n => format!("It breaks {n} rules. "),
    };
    let (question, label) = if section.superseded {
        let question = format!(
            "Close {}? The repository has newer versions of what it changes. Close it when its branch was merged or is \
             no longer needed: what is only in this layer will not reach the diagram.",
            section.name
        );
        (question, "Close this layer")
    } else {
        let question = format!(
            "Merge {} into the diagram? {broken}Everyone sees the change, and it cannot be undone here.",
            section.name
        );
        (question, "Merge into the diagram")
    };
    let question = js_literal(&question);
    let post = esc(&format!(" && @post('{route}?layer={}')", percent_encode(&section.name)));
    format!(
        r#"<p><button type="button" class="filter-btn" data-on:click="confirm({question}){post}">{label}</button></p>"#
    )
}

/// A push is confirmed because others see the branch, and it leads to the page that opens the pull request
/// once it is there. The button waits for the host, so it cannot be clicked twice.
fn push_html(section: &Section, route: &str) -> String {
    if !section.pushable {
        return String::new();
    }
    let question = js_literal(&format!(
        "Push {} to the project's repository as a new branch? The diagram changes once that branch is merged there.",
        section.name
    ));
    let post = esc(&format!(" && @post('{route}?layer={}')", percent_encode(&section.name)));
    let pushed = section.pushed.as_ref().map_or_else(String::new, |PushedLayer { branch, link, .. }| {
        let next = match link {
            Some(link) => format!(
                r#"<a href="{}" target="_blank" rel="noopener noreferrer">Open the pull request</a>"#,
                esc(link)
            ),
            None => "Open the pull request where the repository is hosted.".to_owned(),
        };
        format!(r#"<p>Pushed as <code>{}</code>. {next}</p>"#, esc(branch))
    });
    format!(
        r#"<p><button type="button" class="filter-btn" data-indicator:_pushing data-attr:disabled="$_pushing" data-on:click="confirm({question}){post}">Push as a new branch</button></p>{pushed}"#
    )
}

fn section_html(section: &Section, view: &SidebarView) -> String {
    let (name, literal) = (esc(&section.name), js_literal(&section.name));
    let open = open_expr(&literal);
    let body_id = hashed_id(BODY_ID_PREFIX, &[&section.name]);
    let Counts { added, modified, removed } = section.counts;
    let violated = if section.violations.is_empty() { "" } else { " has-violations" };
    let conflicts = match section.conflict_total() {
        0 => String::new(),
        n => format!(r#"<span class="conflict-count">{n} conflict{}</span>"#, if n == 1 { "" } else { "s" }),
    };
    let mut out = format!(
        concat!(
            r#"<section class="layer-section" data-layer="{name}">"#,
            r#"<button class="layer-head" type="button" data-on:click="$_sidebarLayer = {literal}" "#,
            r#"aria-controls="{body_id}" data-preserve-attr="aria-expanded" "#,
            r#"data-attr="{{'aria-expanded': {open} ? 'true' : 'false'}}">"#,
            r#"<span class="layer-name">{name}</span><span class="layer-state">{state}</span>"#,
            r#"<span class="counts"><span class="count added">{added} added</span>"#,
            r#"<span class="count modified">{modified} modified</span>"#,
            r#"<span class="count removed">{removed} removed</span></span>"#,
            r#"<span class="rules-state{violated}">{rules}</span>{conflicts}{worktree}</button>"#,
            r#"<div class="layer-body" id="{body_id}" data-preserve-attr="style" data-show="{open}">"#,
        ),
        name = name,
        literal = literal,
        body_id = body_id,
        open = open,
        state = esc(&section.state.to_string()),
        added = added,
        modified = modified,
        removed = removed,
        violated = violated,
        rules = esc(&rules_text(section)),
        conflicts = conflicts,
        worktree = worktree_html(section.mark.as_ref()),
    );
    out.push_str(&violations_html(&section.name, section));
    out.push_str(&conflicts_html(&section.name, section));
    out.push_str(&branches_html(section, &view.branches_route));
    out.push_str(&promote_html(section, &view.promote_route));
    out.push_str(&push_html(section, &view.push_route));
    out.push_str(&annotations_html(&section.name, section));
    if section.groups.is_empty() {
        out.push_str(r#"<p class="empty">No changes in this layer.</p>"#);
    }
    for group in &section.groups {
        let heading =
            if group.path.is_empty() { TOP_LEVEL_HEADING.to_owned() } else { group.path.join(BREADCRUMB_SEPARATOR) };
        out.push_str(&format!(
            r#"<details open data-preserve-attr="open" class="group" id="{}"><summary>{}</summary>{}</details>"#,
            group_id(&section.name, &group.path),
            esc(&heading),
            group.rows.iter().map(|row| row_html(&section.name, row)).collect::<String>(),
        ));
    }
    out.push_str(&show_more_html(section));
    out.push_str("</div></section>");
    out
}

/// The whole `#sidebar-body`.
pub fn sidebar_html(view: &SidebarView) -> String {
    if view.sections.is_empty() {
        return format!(r#"<div id="{SIDEBAR_ID}"><p class="empty">{NO_LAYER_TEXT}</p></div>"#);
    }
    format!(
        r#"<div id="{SIDEBAR_ID}">{}</div>"#,
        view.sections.iter().map(|section| section_html(section, view)).collect::<String>()
    )
}

#[cfg(test)]
mod tests {
    use cel_core::{Edge, Kind, LifecycleState, Node, RuleName, diff};

    use super::*;
    use crate::testing::{id, node};

    const DEPTH: usize = 2;

    fn child(raw: &str, parent: Option<&str>, name: &str) -> Node {
        Node { parent_id: parent.map(id), name: name.to_owned(), ..node(raw) }
    }

    fn edge(raw: &str, from: &str, to: &str) -> Edge {
        Edge { id: id(raw), from: id(from), to: id(to), kind: Kind::new("calls").expect("kind"), label: String::new() }
    }

    /// Sys holds Billing, which holds Mod; Ext sits at the top; Mod calls nothing yet.
    fn base() -> Model {
        let mut model = Model::new();
        for n in [
            child("sys", None, "Sys"),
            child("svc", Some("sys"), "Billing"),
            child("m", Some("svc"), "Mod"),
            child("ext", None, "Ext"),
        ] {
            model.nodes.insert(n.id.clone(), n);
        }
        model
    }

    fn layer_of(name: &str, base: &Model, edit: impl FnOnce(&mut Model)) -> Layer {
        let mut branch = base.clone();
        edit(&mut branch);
        Layer { name: name.to_owned(), changes: diff(base, &branch) }
    }

    fn add_node(model: &mut Model, n: Node) {
        model.nodes.insert(n.id.clone(), n);
    }

    fn input(base: &Model, layer: Layer, rules: RulesState, violations: Vec<Violation>) -> LayerInput {
        let info = LayerInfo {
            name: layer.name.clone(),
            state: LifecycleState::Drafting,
            has_spec: false,
            editable: true,
            terminal: false,
            change_count: layer.changes.len(),
            open_annotations: 0,
            highest_open_severity: None,
            description_stale: None,
            branches: Vec::new(),
            promotable: false,
            pushable: false,
            pushed: None,
            superseded: false,
            created_at: 0,
            updated_at: 0,
            version: 0,
        };
        let world = World::compose(base, std::slice::from_ref(&layer));
        LayerInput {
            info,
            layer,
            world,
            rules,
            violations,
            mark: None,
            narration: NarrationView { description: None, annotations: Vec::new() },
            suggested: Vec::new(),
        }
    }

    fn plain(base: &Model, layer: Layer) -> LayerInput {
        input(base, layer, RulesState::Loaded, Vec::new())
    }

    fn view_of(base: &Model, layers: Vec<LayerInput>, row_limit: usize) -> SidebarView {
        let all: Vec<Layer> = layers.iter().map(|l| l.layer.clone()).collect();
        let view_world = World::compose(base, &all);
        sidebar_view(&SidebarInputs {
            base,
            view_world: &view_world,
            layers,
            max_depth: DEPTH,
            row_limit,
            branches_route: "/branches".to_owned(),
            promote_route: "/promote".to_owned(),
            push_route: "/push".to_owned(),
        })
    }

    fn html_of(base: &Model, layers: Vec<LayerInput>) -> String {
        sidebar_html(&view_of(base, layers, SIDEBAR_ROW_CAP))
    }

    fn labels(view: &SidebarView) -> Vec<(Vec<String>, Vec<String>)> {
        view.sections[0]
            .groups
            .iter()
            .map(|g| (g.path.clone(), g.rows.iter().map(|r| r.link.label.clone()).collect()))
            .collect()
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    fn violation(
        rule: &str,
        severity: RuleSeverity,
        refs: Vec<Ref>,
        invariant: Option<&str>,
        message: &str,
    ) -> Violation {
        Violation {
            invariant_id: invariant.map(id),
            adr_id: None,
            rule: RuleName::new(rule).expect("rule name"),
            severity,
            element_refs: refs,
            message: message.to_owned(),
        }
    }

    #[test]
    fn test_sidebar_view_groups_rows_by_container_path_in_order() {
        let base = base();
        let layer = layer_of("rel", &base, |m| {
            add_node(m, child("x", Some("svc"), "Zed"));
            add_node(m, child("y", Some("svc"), "Alpha"));
            add_node(m, child("t", None, "Top"));
            add_node(m, child("w", Some("sys"), "Wee"));
        });
        let view = view_of(&base, vec![plain(&base, layer)], SIDEBAR_ROW_CAP);
        assert_eq!(
            labels(&view),
            vec![
                (strings(&[]), strings(&["Top"])),
                (strings(&["Sys"]), strings(&["Wee"])),
                (strings(&["Sys", "Billing"]), strings(&["Alpha", "Zed"])),
            ]
        );
    }

    #[test]
    fn test_sidebar_html_marks_status_swatch_and_counts() {
        let base = base();
        let layer = layer_of("rel", &base, |m| {
            add_node(m, child("n", None, "New"));
            m.nodes.get_mut(&id("m")).expect("m").name = "Mod2".to_owned();
            m.nodes.remove(&id("ext"));
        });
        let view = view_of(&base, vec![plain(&base, layer)], SIDEBAR_ROW_CAP);
        assert_eq!(view.sections[0].counts, Counts { added: 1, modified: 1, removed: 1 });
        let html = sidebar_html(&view);
        for status in ["added", "modified", "removed"] {
            assert!(html.contains(&format!(r#"class="row status-{status}"#)), "{status}: {html}");
            assert!(
                html.contains(&format!(r#"<i class="swatch {status}"></i><span class="status-label">{status}</span>"#))
            );
        }
        assert!(html.contains(r#"<span class="count added">1 added</span>"#), "{html}");
        assert!(!html.contains("aria-label"), "the button's own text is its name: {html}");
        assert!(html.contains(r#"<span class="status-label">added</span><span class="kind">service</span>"#), "{html}");
    }

    #[test]
    fn test_changed_fields_names_what_differs() {
        let base = base();
        type Case<'a> = (&'a str, Box<dyn Fn(&mut Node)>, Vec<&'a str>);
        let node_cases: Vec<Case> = vec![
            ("name", Box::new(|n| n.name = "Other".to_owned()), vec!["name"]),
            ("parent", Box::new(|n| n.parent_id = Some(id("sys"))), vec!["parent"]),
            ("kind", Box::new(|n| n.kind = Kind::new("store").expect("kind")), vec!["kind"]),
            ("area comes from a tag", Box::new(|n| n.tags = vec!["area:core".to_owned()]), vec!["area", "tags"]),
            ("plain tag", Box::new(|n| n.tags = vec!["x".to_owned()]), vec!["tags"]),
            ("contract", Box::new(|n| n.contract = "c".to_owned()), vec!["contract"]),
            ("notes", Box::new(|n| n.notes = "n".to_owned()), vec!["notes"]),
            ("props", Box::new(|n| _ = n.props.insert("k".to_owned(), "v".to_owned())), vec!["props"]),
            (
                "code refs",
                Box::new(|n| {
                    n.code_refs =
                        vec![cel_core::CodeRef { codebase: None, path: "p".to_owned(), symbol: "s".to_owned() }]
                }),
                vec!["code refs"],
            ),
            (
                "several",
                Box::new(|n| {
                    n.name = "O".to_owned();
                    n.contract = "c".to_owned();
                }),
                vec!["name", "contract"],
            ),
        ];
        let before = Element::Node(base.nodes[&id("m")].clone());
        for (name, edit, expected) in node_cases {
            let mut changed = base.nodes[&id("m")].clone();
            edit(&mut changed);
            assert_eq!(changed_fields(&before, &Element::Node(changed)), expected, "{name}");
        }
        let e = edge("e", "m", "ext");
        let edge_cases: Vec<(&str, Edge, Vec<&str>)> = vec![
            ("from", Edge { from: id("svc"), ..e.clone() }, vec!["from"]),
            ("to", Edge { to: id("svc"), ..e.clone() }, vec!["to"]),
            ("kind", Edge { kind: Kind::new("reads").expect("kind"), ..e.clone() }, vec!["kind"]),
            ("label", Edge { label: "l".to_owned(), ..e.clone() }, vec!["label"]),
        ];
        for (name, changed, expected) in edge_cases {
            assert_eq!(changed_fields(&Element::Edge(e.clone()), &Element::Edge(changed)), expected, "{name}");
        }
        assert!(changed_fields(&before, &Element::Edge(e)).is_empty());
    }

    #[test]
    fn test_sidebar_html_lists_changed_fields_of_a_modified_row() {
        let base = base();
        let layer = layer_of("rel", &base, |m| {
            let n = m.nodes.get_mut(&id("m")).expect("m");
            n.name = "Mod2".to_owned();
            n.parent_id = Some(id("sys"));
        });
        let html = html_of(&base, vec![plain(&base, layer)]);
        assert!(html.contains(r#"<span class="fields">name, parent</span>"#), "{html}");
    }

    #[test]
    fn test_sidebar_view_lists_an_edge_under_its_sources_container() {
        let mut base = base();
        base.edges.insert(id("e0"), edge("e0", "ext", "m"));
        let layer = layer_of("rel", &base, |m| {
            m.edges.insert(id("e1"), edge("e1", "m", "ext"));
            m.edges.get_mut(&id("e0")).expect("e0").label = "relabelled".to_owned();
        });
        let view = view_of(&base, vec![plain(&base, layer)], SIDEBAR_ROW_CAP);
        assert_eq!(
            labels(&view),
            vec![
                (strings(&[]), strings(&["Ext -> Mod (calls)"])),
                (strings(&["Sys", "Billing"]), strings(&["Mod -> Ext (calls)"])),
            ]
        );
        let row = &view.sections[0].groups[1].rows[0];
        assert_eq!((row.status, row.kind.as_str()), (ChangeKind::Added, "calls"));
        assert_eq!(row.link.nav.as_ref().map(|t| t.dom_id.as_str()), Ok("e-e1"));
    }

    #[test]
    fn test_sidebar_html_never_subscripts_a_signal() {
        let base = base();
        let layer = layer_of("rel", &base, |m| add_node(m, child("n", None, "New")));
        let html = html_of(&base, vec![plain(&base, layer)]);
        assert!(html.contains("$layers.at(0)"), "{html}");
        assert_eq!(crate::testing::signal_subscripts(&html), Vec::<String>::new(), "{html}");
    }

    #[test]
    fn test_sidebar_view_navigates_to_a_removed_element_in_its_base_container() {
        let base = base();
        let layer = layer_of("rel", &base, |m| {
            m.nodes.remove(&id("m"));
        });
        let view = view_of(&base, vec![plain(&base, layer)], SIDEBAR_ROW_CAP);
        let row = &view.sections[0].groups[0].rows[0];
        assert_eq!(row.status, ChangeKind::Removed);
        assert_eq!(row.link.nav, Ok(NavTarget { focus: Some(id("svc")), dom_id: "n-m".to_owned() }));
        let html = sidebar_html(&view);
        assert!(
            html.contains("$focus !== &quot;svc&quot;") && html.contains("$selected = &quot;node:m&quot;"),
            "{html}"
        );
    }

    #[test]
    fn test_sidebar_html_nav_handler_and_header_contract() {
        let base = base();
        let layer = layer_of("rel", &base, |m| add_node(m, child("n", None, "New")));
        let html = html_of(&base, vec![plain(&base, layer)]);
        let open = "(($layers.includes($_sidebarLayer) ? $_sidebarLayer : $layers.at(0)) === &quot;rel&quot;)";
        for expected in [
            r#"<div id="sidebar-body">"#,
            r#"<section class="layer-section" data-layer="rel">"#,
            r#"<button class="layer-head" type="button" data-on:click="$_sidebarLayer = &quot;rel&quot;""#,
            &format!(r#"data-attr="{{'aria-expanded': {open} ? 'true' : 'false'}}""#),
            &format!(
                r#"<div class="layer-body" id="{}" data-preserve-attr="style" data-show="{open}">"#,
                hashed_id(BODY_ID_PREFIX, &["rel"])
            ),
            &format!(r#"aria-controls="{}" data-preserve-attr="aria-expanded""#, hashed_id(BODY_ID_PREFIX, &["rel"])),
            "document.dispatchEvent(new CustomEvent('cel:reveal', { detail: &quot;|n-n&quot; }))",
            r#"<details open data-preserve-attr="open" class="group""#,
            r#"<summary>Top level</summary>"#,
            "if ($focus !== &quot;&quot;) { $_trail = [...$_trail, $focus]; $focus = &quot;&quot; } $selected = &quot;node:n&quot;",
        ] {
            assert!(html.contains(expected), "{expected}\n{html}");
        }
    }

    /// The reason id of the one unreachable button in `html`, checked to be the target of its
    /// `aria-describedby`.
    fn described_reason_id(html: &str) -> String {
        let id = html.split(r#"aria-describedby=""#).nth(1).expect("describedby").split('"').next().expect("id");
        assert!(html.contains(&format!(r#"<span class="reason" id="{id}">"#)), "{html}");
        id.to_owned()
    }

    #[test]
    fn test_sidebar_html_escapes_hostile_text_into_markup_and_script() {
        let hostile = r#"<script>"'&"#;
        let base = base();
        let layer_a = layer_of(hostile, &base, |m| {
            add_node(m, child("n", Some("svc"), hostile));
            m.nodes.get_mut(&id("m")).expect("m").name = hostile.to_owned();
        });
        let other = format!("{hostile}2");
        let layer_b = layer_of(&other, &base, |m| m.nodes.get_mut(&id("m")).expect("m").name = other.clone());
        let flagged = vec![violation("r", RuleSeverity::Must, vec![Ref::Node(id("n"))], None, hostile)];
        let mut view = view_of(
            &base,
            vec![input(&base, layer_a, RulesState::Loaded, flagged), plain(&base, layer_b)],
            SIDEBAR_ROW_CAP,
        );
        view.sections[0].violations[0].invariant =
            Some(InvariantRef { id: hostile.to_owned(), name: Some(hostile.to_owned()) });
        let html = sidebar_html(&view);
        assert!(!html.contains("<script>") && !html.contains(r#""'&"#), "{html}");
        assert!(html.contains("&lt;script&gt;&quot;&#39;&amp;"), "{html}");
        assert!(
            html.contains(
                r#"<span class="invariant">&lt;script&gt;&quot;&#39;&amp; (&lt;script&gt;&quot;&#39;&amp;)</span>"#
            ),
            "{html}"
        );
        assert!(html.contains(r#"<span class="also">changed by &lt;script&gt;&quot;&#39;&amp;, "#), "{html}");
        let literal = js_literal(hostile);
        assert!(html.contains(&format!("$_sidebarLayer = {literal}")), "{html}");
        assert!(literal.contains(r"\&quot;") && !literal.contains('"'), "{literal}");
    }

    #[test]
    fn test_sidebar_html_keeps_hostile_names_out_of_dom_ids() {
        let hostile = r#"<script>"'&"#;
        let base = base();
        let layer = layer_of(hostile, &base, |m| add_node(m, child("n", None, hostile)));
        let input = plain(&base, layer);
        let view_world = World::compose(&base, &[]);
        let html = sidebar_html(&sidebar_view(&SidebarInputs {
            base: &base,
            view_world: &view_world,
            layers: vec![input],
            max_depth: DEPTH,
            row_limit: SIDEBAR_ROW_CAP,
            branches_route: "/branches".to_owned(),
            promote_route: "/promote".to_owned(),
            push_route: "/push".to_owned(),
        }));
        let reason = described_reason_id(&html);
        let digits = reason.strip_prefix(REASON_ID_PREFIX).expect("prefix");
        assert!(digits.len() == 16 && digits.chars().all(|c| c.is_ascii_hexdigit()), "{reason}");
        assert!(html.contains(&format!(r#"aria-controls="{}""#, hashed_id(BODY_ID_PREFIX, &[hostile]))), "{html}");
    }

    #[test]
    fn test_promote_html_confirms_with_the_broken_rules_and_escapes_the_name() {
        let base = base();
        let layer = Layer { name: "a'b\"<c>".to_owned(), changes: Default::default() };
        let mut section = view_of(&base, vec![plain(&base, layer)], SIDEBAR_ROW_CAP).sections.remove(0);
        assert!(promote_html(&section, "/promote").is_empty(), "not offered when it cannot be done");
        section.promotable = true;
        section.hidden_violations = 2;
        let html = promote_html(&section, "/p/api/promote");
        assert!(html.contains("It breaks 2 rules."), "{html}");
        assert!(html.contains("@post(&#39;/p/api/promote?layer=a%27b%22%3Cc%3E&#39;)"), "{html}");
        assert!(!html.contains("<c>") && !html.contains("&amp;quot;"), "escaped once: {html}");
    }

    #[test]
    fn test_promote_html_only_closes_a_superseded_layer() {
        let base = base();
        let layer = Layer { name: "idea".to_owned(), changes: Default::default() };
        let mut section = view_of(&base, vec![plain(&base, layer)], SIDEBAR_ROW_CAP).sections.remove(0);
        (section.promotable, section.superseded) = (true, true);
        let html = promote_html(&section, "/promote");
        assert!(html.contains(">Close this layer</button>") && html.contains("newer versions"), "{html}");
        assert!(!html.contains("Merge"), "{html}");
    }

    #[test]
    fn test_push_html_shows_the_branch_and_escapes_what_the_host_said() {
        let base = base();
        let layer = Layer { name: "a'b\"<c>".to_owned(), changes: Default::default() };
        let mut section = view_of(&base, vec![plain(&base, layer)], SIDEBAR_ROW_CAP).sections.remove(0);
        assert!(push_html(&section, "/push").is_empty(), "not offered when it cannot be done");
        section.pushable = true;
        let html = push_html(&section, "/p/api/push");
        assert!(html.contains("@post(&#39;/p/api/push?layer=a%27b%22%3Cc%3E&#39;)"), "{html}");
        assert!(!html.contains("Pushed as"), "{html}");
        let link = Some("https://h.test/new?x=\"><script>".to_owned());
        let pushed = |branch: &str, link| {
            Some(PushedLayer {
                branch: branch.to_owned(),
                link,
                sent: Default::default(),
                replaced: Default::default(),
            })
        };
        section.pushed = pushed("cel/<c>-1", link);
        let html = push_html(&section, "/p/api/push");
        assert!(html.contains("Pushed as <code>cel/&lt;c&gt;-1</code>"), "{html}");
        assert!(html.contains(r#"<a href="https://h.test/new?x=&quot;&gt;&lt;script&gt;""#), "{html}");
        section.pushed = pushed("cel/c-1", None);
        assert!(!push_html(&section, "/push").contains("<a "));
    }

    #[test]
    fn test_sidebar_html_disables_a_row_it_cannot_navigate_to() {
        let base = base();
        let layer = layer_of("rel", &base, |m| add_node(m, child("n", None, "New")));
        let input = plain(&base, layer);
        // A view in which a later layer took the node away again.
        let view_world = World::compose(&base, &[]);
        let view = sidebar_view(&SidebarInputs {
            base: &base,
            view_world: &view_world,
            layers: vec![input],
            max_depth: DEPTH,
            row_limit: SIDEBAR_ROW_CAP,
            branches_route: "/branches".to_owned(),
            promote_route: "/promote".to_owned(),
            push_route: "/push".to_owned(),
        });
        let html = sidebar_html(&view);
        let reason = esc(&Unreachable::NotInView.to_string());
        assert!(html.contains(r#"class="row status-added unreachable" aria-disabled="true""#), "{html}");
        assert!(!html.contains(" disabled") && !html.contains("title="), "stays focusable: {html}");
        let why = described_reason_id(&html);
        assert!(html.contains(&format!(r#"<span class="reason" id="{why}">{reason}</span>"#)), "{html}");
        assert!(!html.contains("$selected = &quot;node:n&quot;"), "{html}");
    }

    #[test]
    fn test_sidebar_html_says_when_rules_are_off_or_missing() {
        let base = base();
        let cases = [
            (RulesState::Off, "rules off"),
            (RulesState::NoneLoaded, "no rules loaded"),
            (RulesState::Loaded, "0 violations"),
        ];
        for (rules, expected) in cases {
            let layer = layer_of("rel", &base, |m| add_node(m, child("n", None, "New")));
            let html = html_of(&base, vec![input(&base, layer, rules, Vec::new())]);
            assert!(html.contains(&format!(r#"<span class="rules-state">{expected}</span>"#)), "{expected}: {html}");
            if rules != RulesState::Loaded {
                assert!(!html.contains("violations"), "{html}");
            }
        }
    }

    #[test]
    fn test_sidebar_html_lists_violations_with_invariant_names_and_navigable_elements() {
        let mut base = base();
        let mut rule_node = child("inv-1", None, "No cycles");
        rule_node.kind = Kind::new("invariant").expect("kind");
        base.nodes.insert(id("inv-1"), rule_node);
        let layer = layer_of("rel", &base, |m| add_node(m, child("n", Some("svc"), "New")));
        let flagged = vec![
            violation("no-cycles", RuleSeverity::Must, vec![Ref::Node(id("n"))], Some("inv-1"), "cycle"),
            violation("tidy", RuleSeverity::Should, vec![Ref::Node(id("gone"))], Some("inv-9"), "untidy"),
        ];
        let html = html_of(&base, vec![input(&base, layer, RulesState::Loaded, flagged)]);
        assert!(html.contains(r#"<div class="violations"><h4>Violations</h4><ul>"#), "{html}");
        assert!(html.contains(r#"<li class="violation violation-must"><span class="severity">must</span><span class="rule">no-cycles</span><span class="invariant">inv-1 (No cycles)</span>"#), "{html}");
        assert!(html.contains(r#"<li class="violation violation-should"><span class="severity">should</span><span class="rule">tidy</span><span class="invariant">inv-9</span>"#), "{html}");
        assert!(html.contains(r#"class="ref" data-on:click="if ($focus !== &quot;svc&quot;)"#), "{html}");
        assert!(
            html.contains(r#"class="ref unreachable" aria-disabled="true""#),
            "an element no layer view holds is disabled: {html}"
        );
        assert!(html.contains("2 violations"), "{html}");
    }

    #[test]
    fn test_sidebar_view_lists_conflicts_with_every_layer_involved() {
        let base = base();
        let one = layer_of("one", &base, |m| m.nodes.get_mut(&id("m")).expect("m").name = "A".to_owned());
        let two = layer_of("two", &base, |m| m.nodes.get_mut(&id("m")).expect("m").name = "B".to_owned());
        let three = layer_of("three", &base, |m| add_node(m, child("n", None, "New")));
        let layers = vec![plain(&base, one), plain(&base, two), plain(&base, three)];
        let view = view_of(&base, layers, SIDEBAR_ROW_CAP);
        let conflicts: Vec<(usize, Vec<String>)> = view
            .sections
            .iter()
            .map(|s| (s.conflicts.len(), s.conflicts.iter().flat_map(|c| c.layers.clone()).collect()))
            .collect();
        assert_eq!(conflicts, vec![(1, strings(&["one", "two"])), (1, strings(&["one", "two"])), (0, strings(&[]))]);
        let html = sidebar_html(&view);
        assert_eq!(html.matches(r#"<li class="conflict">"#).count(), 2, "{html}");
        assert!(html.contains(r#"<span class="also">changed by one, two</span>"#), "{html}");
        assert!(html.contains(r#"class="row status-modified conflicted""#), "{html}");
        assert!(html.contains(r#"<span class="cue">conflict</span>"#), "{html}");
        assert!(html.contains(r#"<span class="conflict-count">1 conflict</span>"#), "{html}");
    }

    #[test]
    fn test_sidebar_view_cuts_rows_at_the_limit_and_offers_more() {
        let base = base();
        let layer = layer_of("rel", &base, |m| {
            for i in 0..5 {
                add_node(m, child(&format!("n{i}"), None, &format!("N{i}")));
            }
        });
        let view = view_of(&base, vec![plain(&base, layer)], 2);
        let section = &view.sections[0];
        assert_eq!((section.groups.iter().map(|g| g.rows.len()).sum::<usize>(), section.hidden), (2, 3));
        assert_eq!(section.counts.added, 5, "counts cover every row, not the shown ones");
        let html = sidebar_html(&view);
        assert!(
            html.contains(&format!(
                r#"<button type="button" class="show-more" data-on:click="$sidebarLimit = {}">Show 3 more</button>"#,
                2 + SIDEBAR_ROW_CAP
            )),
            "{html}"
        );
        let whole = html_of(&base, vec![plain(&base, layer_of("rel", &base, |_| {}))]);
        assert!(!whole.contains("show-more") && whole.contains("No changes in this layer."), "{whole}");
    }

    #[test]
    fn test_sidebar_html_heads_a_worktree_layer_with_its_place_time_and_badges() {
        let base = base();
        let layer = layer_of("feat/x", &base, |m| add_node(m, child("n", None, "N")));
        let mark = WorktreeMark {
            place: "wt/<i>feat-x".to_owned(),
            uncommitted: true,
            modified_ms: Some(1_764_252_202_000),
            active: true,
            invalid: Some("nodes/<b>.json: bad".to_owned()),
        };
        let input = LayerInput { mark: Some(mark), ..plain(&base, layer.clone()) };
        let html = html_of(&base, vec![input]);
        let head = html.split(r#"class="layer-head""#).nth(1).expect("head").split("</button>").next().expect("end");
        assert!(
            head.contains(r#"<span class="worktree-place">wt/&lt;i&gt;feat-x, modified 14:03:22 UTC</span>"#),
            "{head}"
        );
        assert!(head.contains("uncommitted") && head.contains("model invalid: nodes/&lt;b&gt;.json: bad"), "{head}");

        let html = html_of(&base, vec![plain(&base, layer)]);
        assert!(!html.contains("worktree-place") && !html.contains("uncommitted"), "a git layer: {html}");
    }

    #[test]
    fn test_sidebar_html_without_layers_says_to_turn_one_on() {
        let html = html_of(&base(), Vec::new());
        assert_eq!(
            html,
            r#"<div id="sidebar-body"><p class="empty">No layer is on. Turn a layer on above to see its changes.</p></div>"#
        );
    }

    #[test]
    fn test_clamp_row_limit_stays_between_one_page_and_the_maximum() {
        let cases = [
            (0, SIDEBAR_ROW_CAP),
            (SIDEBAR_ROW_CAP, SIDEBAR_ROW_CAP),
            (SIDEBAR_ROW_CAP + 1, SIDEBAR_ROW_CAP + 1),
            (usize::MAX, SIDEBAR_ROW_HARD_MAX),
        ];
        for (requested, expected) in cases {
            assert_eq!(clamp_row_limit(requested), expected, "{requested}");
        }
    }

    #[test]
    fn test_sidebar_view_caps_violations_element_links_and_conflicts_at_the_limit() {
        let base = base();
        let shared = |name: &str| {
            layer_of(name, &base, |m| {
                for i in 0..5 {
                    add_node(m, child(&format!("n{i}"), None, &format!("N{i}")));
                }
            })
        };
        // Both layers add the same five nodes, so each holds five conflicts.
        let flagged: Vec<Violation> = (0..4)
            .map(|i| {
                let refs = (0..5).map(|n| Ref::Node(id(&format!("n{n}")))).collect();
                violation(&format!("r{i}"), RuleSeverity::Should, refs, None, "m")
            })
            .collect();
        let layers = vec![input(&base, shared("one"), RulesState::Loaded, flagged), plain(&base, shared("two"))];
        let view = view_of(&base, layers, 2);
        let section = &view.sections[0];
        assert_eq!((section.violations.len(), section.hidden_violations), (2, 2));
        assert!(section.violations.iter().all(|v| v.elements.len() == 2 && v.hidden_elements == 3));
        assert_eq!((section.conflicts.len(), section.hidden_conflicts), (2, 3));
        let html = sidebar_html(&view);
        assert!(html.contains("4 violations") && html.contains("5 conflicts"), "totals stay whole: {html}");
        // Two cut element lists in the first layer and one cut conflict list in each layer.
        assert_eq!(html.matches(r#"<p class="more">+3 more</p>"#).count(), 4, "{html}");
        assert_eq!(html.matches(r#"<p class="more">+2 more</p>"#).count(), 1, "{html}");
        let uncut = html_of(&base, vec![plain(&base, layer_of("one", &base, |_| {}))]);
        assert!(!uncut.contains(r#"class="more""#), "{uncut}");
    }

    #[test]
    fn test_sidebar_html_offers_show_more_up_to_the_hard_maximum() {
        let base = base();
        let layer = layer_of("rel", &base, |m| add_node(m, child("n", None, "New")));
        let mut view = view_of(&base, vec![plain(&base, layer)], SIDEBAR_ROW_CAP);
        view.sections[0].hidden = 500;
        view.sections[0].limit = SIDEBAR_ROW_HARD_MAX - 100;
        let html = sidebar_html(&view);
        assert!(
            html.contains(&format!(r#"data-on:click="$sidebarLimit = {SIDEBAR_ROW_HARD_MAX}">Show 100 more</button>"#)),
            "the last step stops at the maximum: {html}"
        );
        view.sections[0].limit = SIDEBAR_ROW_HARD_MAX;
        let html = sidebar_html(&view);
        assert!(!html.contains("show-more"), "no button that could not be honoured: {html}");
        assert!(html.contains(r#"<p class="more">500 more not shown</p>"#), "{html}");
    }

    #[test]
    fn test_sidebar_view_a_row_group_path_follows_the_layers_own_move() {
        let base = base();
        let layer = layer_of("mv", &base, |m| m.nodes.get_mut(&id("m")).expect("m").parent_id = Some(id("ext")));
        let view = view_of(&base, vec![plain(&base, layer)], SIDEBAR_ROW_CAP);
        assert_eq!(labels(&view), vec![(strings(&["Ext"]), strings(&["Mod"]))]);
    }

    #[test]
    fn test_sidebar_html_a_layer_of_thousands_of_changes_stays_fast_and_small() {
        const CHANGES: usize = 3000;
        const GROUPS: usize = 10;
        const TIME_BOUND: std::time::Duration = std::time::Duration::from_secs(2);
        const BYTE_BOUND: usize = 500_000;
        let base = base();
        let layer = layer_of("big", &base, |m| {
            for g in 0..GROUPS {
                add_node(m, child(&format!("g{g}"), Some("m"), &format!("Group{g}")));
                for i in 0..CHANGES / GROUPS {
                    let parent = format!("g{g}");
                    add_node(m, child(&format!("n{g}-{i}"), Some(&parent), &format!("Node{g}-{i}")));
                }
            }
        });
        let flagged: Vec<Violation> = (0..CHANGES / GROUPS)
            .map(|i| violation("r", RuleSeverity::Should, vec![Ref::Node(id(&format!("n0-{i}")))], None, "m"))
            .collect();
        let started = std::time::Instant::now();
        let html = html_of(&base, vec![input(&base, layer, RulesState::Loaded, flagged)]);
        let took = started.elapsed();
        assert!(took < TIME_BOUND, "{took:?}");
        assert!(html.len() < BYTE_BOUND, "{} bytes", html.len());
        assert!(html.contains("show-more"), "the row cap row is present");
        assert!(html.contains(&format!("{} added", CHANGES + GROUPS)), "counts cover every change");
    }

    #[test]
    fn test_group_id_is_stable_and_distinguishes_layer_and_path() {
        let path = strings(&["Sys", "Billing"]);
        assert_eq!(group_id("rel", &path), group_id("rel", &path));
        assert_ne!(group_id("rel", &path), group_id("other", &path));
        assert_ne!(group_id("rel", &path), group_id("rel", &strings(&["Sys"])));
        assert_ne!(group_id("rel", &strings(&["a b"])), group_id("rel", &strings(&["a", "b"])));
    }

    mod annotations {
        use cel_app::AnnotationSeverity;

        use super::*;
        use crate::narration::fixtures::{HOSTILE, annotation, narration, viewed};

        fn with_annotations(base: &Model, views: Vec<AnnotationView>) -> LayerInput {
            let layer = layer_of("rel", base, |m| add_node(m, child("x", None, "X")));
            let mut input = plain(base, layer);
            input.narration = narration(None, views);
            input
        }

        fn mine(raw: &str, anchor: Anchor, text: &str) -> AnnotationView {
            viewed(annotation(raw, anchor, AnnotationSeverity::Should, text))
        }

        #[test]
        fn test_sidebar_html_annotation_rows_by_anchor_and_status() {
            let base = base();
            let mut resolved = annotation("r", Anchor::Node(id("m")), AnnotationSeverity::Info, "was a problem");
            resolved.status = AnnotationStatus::Resolved;
            resolved.status_by = Some("bob".to_owned());
            let mut orphan = mine("o", Anchor::Node(id("ghost")), "lost");
            orphan.orphaned = true;
            let views = vec![
                mine("n", Anchor::Node(id("m")), "first line\nmore detail"),
                mine("l", Anchor::Layer, "about the layer"),
                orphan,
                viewed(resolved),
            ];
            let html = html_of(&base, vec![with_annotations(&base, views)]);

            assert!(html.contains(r#"<div class="annotations"><h4>Annotations</h4>"#), "{html}");
            let rows: Vec<&str> = html.split(r#"<li class="ann""#).skip(1).collect();
            assert_eq!(rows.len(), 4, "{html}");
            let (layer, node, orphaned, resolved) = (rows[0], rows[1], rows[2], rows[3]);

            assert!(node.contains(r#"data-status="open""#), "{node}");
            assert!(node.contains("data-show=\"$annotationFilter !== 'resolved'\""), "{node}");
            assert!(node.contains("data-on:click=") && node.contains("node:m"), "navigates like a change row: {node}");
            assert!(
                node.contains("title=\"first line\nmore detail\">first line</span>"),
                "full text in the title: {node}"
            );
            assert!(
                node.contains(r#"<i class="swatch sev-should"></i>"#)
                    && node.contains(r#"<span class="kind">risk</span>"#),
                "{node}"
            );

            assert!(
                layer.contains(r#"<div class="row annotation ann-open">"#) && !layer.contains("data-on:click=\"if"),
                "{layer}"
            );
            assert!(layer.contains("layer by agent-1"), "{layer}");

            assert!(
                orphaned.contains(r#"aria-disabled="true""#) && orphaned.contains(">orphaned</span>"),
                "{orphaned}"
            );
            let reason =
                orphaned.split(r#"aria-describedby=""#).nth(1).expect("describedby").split('"').next().expect("id");
            assert!(orphaned.contains(&format!(r#"<span class="reason" id="{reason}">"#)), "{orphaned}");
            assert!(!orphaned.contains("data-on:click=\"if"), "{orphaned}");

            assert!(resolved.contains(r#"data-status="resolved""#), "{resolved}");
            assert!(resolved.contains("data-show=\"$annotationFilter !== 'open'\""), "{resolved}");
            assert!(resolved.contains("resolved by bob"), "{resolved}");
        }

        #[test]
        fn test_sidebar_html_annotation_filter_buttons_set_the_signal() {
            let base = base();
            let html = html_of(&base, vec![with_annotations(&base, vec![mine("l", Anchor::Layer, "x")])]);
            for value in ["open", "resolved", "all"] {
                assert!(html.contains(&format!("data-on:click=\"$annotationFilter = '{value}'\"")), "{value}: {html}");
            }
            assert_eq!(html.matches(r#"data-preserve-attr="class aria-pressed""#).count(), 3, "{html}");
        }

        #[test]
        fn test_sidebar_html_without_annotations_has_no_block() {
            let base = base();
            let html = html_of(&base, vec![with_annotations(&base, Vec::new())]);
            assert!(!html.contains("Annotations") && !html.contains("annotationFilter"), "{html}");
        }

        #[test]
        fn test_sidebar_view_caps_annotation_rows_at_the_row_limit() {
            let base = base();
            let views: Vec<AnnotationView> = (0..5).map(|n| mine(&format!("a{n}"), Anchor::Layer, "x")).collect();
            let view = view_of(&base, vec![with_annotations(&base, views)], 2);
            assert_eq!(view.sections[0].annotations.len(), 2);
            assert_eq!(view.sections[0].hidden_open_annotations, 3);
            let html = sidebar_html(&view);
            assert_eq!(html.matches(r#"<li class="ann""#).count(), 2, "{html}");
            assert!(html.contains(r#"data-show="$annotationFilter !== 'resolved'">+3 more</p>"#), "{html}");
        }

        fn closed(raw: &str, status: AnnotationStatus) -> AnnotationView {
            let mut view = mine(raw, Anchor::Layer, "done");
            view.annotation.status = status;
            view
        }

        #[test]
        fn test_sidebar_view_open_annotations_are_listed_before_closed_ones_at_the_cap() {
            let base = base();
            let mut open = mine("c-open", Anchor::Layer, "still a problem");
            open.annotation.created_at = 30;
            let views = vec![
                closed("a-closed", AnnotationStatus::Resolved),
                closed("b-closed", AnnotationStatus::Resolved),
                open,
            ];
            let view = view_of(&base, vec![with_annotations(&base, views)], 2);
            let section = &view.sections[0];
            let ids: Vec<&str> = section.annotations.iter().map(|e| e.annotation.id.as_str()).collect();
            assert_eq!(ids, ["c-open", "a-closed", "b-closed"], "open first, closed capped on their own");
            assert_eq!((section.hidden_open_annotations, section.hidden_closed_annotations), (0, 0));
        }

        #[test]
        fn test_sidebar_view_caps_open_and_closed_annotations_separately() {
            let base = base();
            let mut views: Vec<AnnotationView> = (0..3).map(|n| mine(&format!("o{n}"), Anchor::Layer, "x")).collect();
            views.extend((0..4).map(|n| closed(&format!("c{n}"), AnnotationStatus::Dismissed)));
            let view = view_of(&base, vec![with_annotations(&base, views)], 2);
            let section = &view.sections[0];
            assert_eq!(section.annotations.len(), 4);
            assert_eq!((section.hidden_open_annotations, section.hidden_closed_annotations), (1, 2));
            let html = sidebar_html(&view);
            assert!(html.contains(r#"data-show="$annotationFilter !== 'resolved'">+1 more</p>"#), "{html}");
            assert!(html.contains(r#"data-show="$annotationFilter !== 'open'">+2 more</p>"#), "{html}");
        }

        #[test]
        fn test_sidebar_view_annotations_sort_by_severity_then_age_then_id() {
            let base = base();
            let mut older = mine("z", Anchor::Layer, "x");
            older.annotation.created_at = 1;
            let mut must = viewed(annotation("m", Anchor::Layer, AnnotationSeverity::Must, "x"));
            must.annotation.created_at = 9;
            let mut tie = mine("a", Anchor::Layer, "x");
            tie.annotation.created_at = 5;
            let mut tie_later = mine("b", Anchor::Layer, "x");
            tie_later.annotation.created_at = 5;
            let view = view_of(&base, vec![with_annotations(&base, vec![tie_later, tie, must, older])], 10);
            let ids: Vec<&str> = view.sections[0].annotations.iter().map(|e| e.annotation.id.as_str()).collect();
            assert_eq!(ids, ["m", "z", "a", "b"]);
        }

        #[test]
        fn test_sidebar_html_annotation_empty_states_per_filter() {
            let base = base();
            let only_open = html_of(&base, vec![with_annotations(&base, vec![mine("l", Anchor::Layer, "x")])]);
            assert!(
                only_open.contains("data-show=\"$annotationFilter === 'resolved'\">No resolved annotations."),
                "{only_open}"
            );
            assert!(!only_open.contains("No open annotations."), "{only_open}");
            let only_closed =
                html_of(&base, vec![with_annotations(&base, vec![closed("c", AnnotationStatus::Resolved)])]);
            assert!(
                only_closed.contains("data-show=\"$annotationFilter === 'open'\">No open annotations."),
                "{only_closed}"
            );
            assert!(!only_closed.contains("No resolved annotations."), "{only_closed}");
        }

        #[test]
        fn test_sidebar_html_annotation_rows_have_stable_ids() {
            let base = base();
            let html = html_of(&base, vec![with_annotations(&base, vec![mine("l", Anchor::Layer, "x")])]);
            let again = html_of(&base, vec![with_annotations(&base, vec![mine("l", Anchor::Layer, "x")])]);
            assert!(html.contains(r#"<li class="ann" id="ann-"#), "{html}");
            assert_eq!(html, again);
        }

        #[test]
        fn test_sidebar_html_escapes_hostile_annotation_text() {
            let base = base();
            let mut hostile = mine("h", Anchor::Layer, HOSTILE);
            hostile.annotation.author = HOSTILE.to_owned();
            let html = html_of(&base, vec![with_annotations(&base, vec![hostile])]);
            assert!(!html.contains("<script>"), "{html}");
            assert!(
                html.contains("&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;&lt;/title&gt;&#39;&amp;"),
                "{html}"
            );
            assert!(!html.contains(HOSTILE), "{html}");
        }
    }
}
