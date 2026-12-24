//! The code-change overlay: a change between two git revisions, read once and held for every
//! viewer, then mapped onto each viewer's own diagram, the base with the layers that viewer has
//! toggled on. Only nodes that diagram has are touched, so the overlay follows the layers. It is
//! drawn on the diagram (marks on the nodes and a note of the files they changed) and listed as a
//! tree of files in the sidebar's Code tab.

use std::collections::BTreeMap;
use std::sync::Arc;

use cel_app::{CodeChange, CommitPair, FileChange, ImpactReport};
use cel_core::{Id, Node, Ref};
use serde::Deserialize;

use crate::layout::NodeBox;
use crate::page::js_literal;
use crate::render::esc;
use crate::scene::{NavResolver, World};
use crate::sidebar::nav_handler;

/// The id of the element the sidebar's code-change results live in.
pub const IMPACT_RESULTS_ID: &str = "impact-results";

/// The DOM id prefix of a node's code-change note on the diagram.
pub const NOTE_ID_PREFIX: &str = "cn-";

/// The node id prefix of the report's `node` strings.
const NODE_REF_PREFIX: &str = "node:";

/// What the viewers see of the last code-change request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ImpactState {
    /// Nothing was asked for, or it was cleared.
    #[default]
    Idle,
    /// The change, and the layers of the request, which `GET /impact` reports against. Every
    /// view maps the change onto its own layers.
    Ready { change: Arc<CodeChange>, layers: Vec<String> },
    /// The request was refused; the text says why, for the person who asked.
    Failed(String),
}

impl ImpactState {
    /// What the change touches among `nodes`, the nodes of one diagram; `None` unless one is ready.
    pub fn report_for(&self, nodes: &BTreeMap<Id, Node>) -> Option<ImpactReport> {
        match self {
            ImpactState::Ready { change, .. } => Some(change.report(nodes, nodes)),
            ImpactState::Idle | ImpactState::Failed(_) => None,
        }
    }

    /// The commits of the ready change, under which agents' summaries of it are kept.
    pub fn commits(&self) -> Option<&CommitPair> {
        match self {
            ImpactState::Ready { change, .. } => Some(change.commits()),
            ImpactState::Idle | ImpactState::Failed(_) => None,
        }
    }
}

/// The signals `POST /impact` reads. The page sends all of its signals; the rest are ignored.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ImpactSignals {
    /// The layers composed over the base when the change was asked for.
    pub layers: Vec<String>,
    /// The codebase the revisions are of; empty unless the project lists several.
    pub impact_codebase: String,
    /// Revision to compare from; empty for the repository's default branch.
    pub impact_base: String,
    /// Revision to compare to; empty for `HEAD`.
    pub impact_head: String,
}

/// How a change reaches a node of the diagram.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Touch {
    /// The node owns, or is nearest to, this many changed files.
    Direct { files: usize },
    /// Only nodes inside it are touched.
    Below,
}

/// The node id a report's `node` string names, when it names one.
fn node_id(raw: &str) -> Option<Id> {
    raw.strip_prefix(NODE_REF_PREFIX).and_then(|raw| Id::new(raw).ok())
}

/// The touched nodes and, as `Below`, every ancestor of one, so a change inside a collapsed
/// container still shows on the container.
pub fn touches(report: Option<&ImpactReport>, nodes: &BTreeMap<Id, Node>) -> BTreeMap<Id, Touch> {
    let Some(report) = report else {
        return BTreeMap::new();
    };
    let mut marks = BTreeMap::new();
    for impacted in &report.nodes {
        // The report's ids come from the model, so one that does not parse names no node here.
        let Some(id) = node_id(&impacted.node) else {
            continue;
        };
        if !nodes.contains_key(&id) {
            continue;
        }
        let mut parent = nodes.get(&id).and_then(|node| node.parent_id.as_ref());
        // The hierarchy has no cycles; the bound only keeps a corrupt one from looping.
        for _ in 0..nodes.len() {
            let Some(ancestor) = parent else {
                break;
            };
            marks.entry(ancestor.clone()).or_insert(Touch::Below);
            parent = nodes.get(ancestor).and_then(|node| node.parent_id.as_ref());
        }
        marks.insert(id, Touch::Direct { files: impacted.files.len() });
    }
    marks
}

/// The changed files of every touched node, by node.
pub fn files_by_node(report: Option<&ImpactReport>) -> BTreeMap<Id, Vec<FileChange>> {
    report
        .into_iter()
        .flat_map(|report| &report.nodes)
        .filter_map(|impacted| Some((node_id(&impacted.node)?, impacted.files.clone())))
        .collect()
}

// ---------------------------------------------------------------------------------------------
// The sidebar's Code tab: a tree of the changed files.

/// The whole `<div id="impact-results">`. `report` is the change mapped onto `world`, the
/// viewer's diagram.
/// `summaries` are what an agent wrote about the change, by node. With a `focus`, the node the
/// viewer drilled into, the tree holds only the files of that node and the nodes inside it, so it
/// narrows as the viewer drills down; files no node owns are only listed at the top level.
pub fn results_html(
    state: &ImpactState,
    report: Option<&ImpactReport>,
    summaries: &BTreeMap<Id, String>,
    world: &World,
    focus: Option<&Id>,
    max_depth: usize,
) -> String {
    let body = match (state, report) {
        (ImpactState::Failed(message), _) => format!(r#"<p class="impact-error">{}</p>"#, esc(message)),
        (_, Some(report)) => tree_html(report, summaries, world, focus, max_depth),
        (_, None) => String::new(),
    };
    format!(r#"<div id="{IMPACT_RESULTS_ID}">{body}</div>"#)
}

/// A changed file and the drawable nodes it belongs to, first one first.
struct Entry<'a> {
    file: &'a FileChange,
    /// The owners of the file.
    owners: Vec<Owner<'a>>,
}

/// A node a changed file belongs to.
struct Owner<'a> {
    id: Id,
    name: &'a str,
    /// The click handler that shows the node; `None` for one this view cannot draw.
    handler: Option<String>,
    /// What an agent wrote about the change to the node.
    summary: Option<&'a str>,
}

#[derive(Default)]
struct Dir<'a> {
    dirs: BTreeMap<&'a str, Dir<'a>>,
    files: BTreeMap<&'a str, Entry<'a>>,
}

impl<'a> Dir<'a> {
    fn insert(&mut self, path: &'a str, file: &'a FileChange) -> &mut Entry<'a> {
        let (dirs, name) = match path.rsplit_once('/') {
            Some((dirs, name)) => (Some(dirs), name),
            None => (None, path),
        };
        let mut here = self;
        for part in dirs.into_iter().flat_map(|dirs| dirs.split('/')).filter(|p| !p.is_empty()) {
            here = here.dirs.entry(part).or_default();
        }
        here.files.entry(name).or_insert_with(|| Entry { file, owners: Vec::new() })
    }

    fn file_count(&self) -> usize {
        self.files.len() + self.dirs.values().map(Dir::file_count).sum::<usize>()
    }
}

/// Whether `id` is `focus` or sits inside it in `nodes`.
fn within(id: &Id, focus: &Id, nodes: &BTreeMap<Id, Node>) -> bool {
    let mut at = Some(id);
    // The hierarchy has no cycles; the bound only keeps a corrupt one from looping.
    for _ in 0..=nodes.len() {
        match at {
            Some(node) if node == focus => return true,
            Some(node) => at = nodes.get(node).and_then(|n| n.parent_id.as_ref()),
            None => return false,
        }
    }
    false
}

fn tree_html(
    report: &ImpactReport,
    summaries: &BTreeMap<Id, String>,
    world: &World,
    focus: Option<&Id>,
    max_depth: usize,
) -> String {
    let mut resolver = NavResolver::new(world, max_depth);
    let mut root = Dir::default();
    let mut touched = 0;
    for impacted in &report.nodes {
        let Some(id) = node_id(&impacted.node) else {
            continue;
        };
        if focus.is_some_and(|focus| !within(&id, focus, &world.nodes)) {
            continue;
        }
        touched += 1;
        let handler =
            resolver.resolve(&Ref::Node(id.clone())).ok().map(|target| nav_handler(&target, &Ref::Node(id.clone())));
        let summary = summaries.get(&id).map(String::as_str);
        for file in &impacted.files {
            let entry = root.insert(&file.path, file);
            entry.owners.push(Owner {
                id: id.clone(),
                name: impacted.name.as_str(),
                handler: handler.clone(),
                summary,
            });
        }
    }
    let codebase = report.codebase.as_ref().map(|name| format!("{} ", esc(name))).unwrap_or_default();
    let range = format!("{codebase}{}..{}", esc(&report.base), esc(&report.head));
    let mut html = match focus {
        None => {
            for file in &report.unmapped {
                root.insert(&file.path, file);
            }
            format!(
                r#"<p class="impact-summary">{range}: {} files changed, {touched} nodes touched in the shown layers, {} unmapped</p>"#,
                root.file_count(),
                report.unmapped.len(),
            )
        }
        Some(focus) => {
            let name = world.nodes.get(focus).map_or(focus.as_str(), |n| n.name.as_str());
            format!(
                r#"<p class="impact-summary">{range} in {}: {} files changed, {touched} nodes touched in the shown layers</p>"#,
                esc(name),
                root.file_count(),
            )
        }
    };
    if root.file_count() == 0 {
        let empty = match focus {
            None => "No files changed.",
            Some(_) => "No changed files in this part of the diagram. Go back up to see the rest.",
        };
        html.push_str(&format!(r#"<p class="empty">{empty}</p>"#));
        return html;
    }
    html.push_str(r#"<ul class="code-tree">"#);
    dir_children_html(&root, &mut html);
    html.push_str("</ul>");
    html
}

fn dir_children_html(dir: &Dir<'_>, html: &mut String) {
    for (name, child) in &dir.dirs {
        // A directory that only holds one directory is shown on one line with it, `src/app/`.
        let mut label = (*name).to_owned();
        let mut child = child;
        while child.files.is_empty() && child.dirs.len() == 1 {
            let Some((next, grandchild)) = child.dirs.iter().next() else {
                break;
            };
            label.push('/');
            label.push_str(next);
            child = grandchild;
        }
        html.push_str(&format!(
            r#"<li class="code-dir"><details open><summary>{}/ <small>{}</small></summary><ul>"#,
            esc(&label),
            child.file_count(),
        ));
        dir_children_html(child, html);
        html.push_str("</ul></details></li>");
    }
    for (name, entry) in &dir.files {
        html.push_str(&file_html(name, entry));
    }
}

fn file_html(name: &str, entry: &Entry<'_>) -> String {
    let file = entry.file;
    let letter = file.label().chars().next().unwrap_or(' ');
    let status = format!("status-{}", letter.to_ascii_lowercase());
    let mut tooltip = vec![file.label()];
    tooltip.extend(file.detail_lines());
    let tooltip = esc(&tooltip.join("\n"));
    let first = entry.owners.iter().find_map(|owner| owner.handler.as_ref().map(|h| (&owner.id, h)));
    let name_html = format!(r#"<span class="code-status">{letter}</span>{}"#, esc(name));
    let link = match first {
        Some((id, handler)) => format!(
            r#"<button type="button" class="code-file-link {status}" title="{tooltip}" data-class="{{active: $selected === {selected}}}" data-on:click="{handler}">{name_html}</button>"#,
            selected = js_literal(&Ref::Node(id.clone()).to_string()),
        ),
        None => format!(r#"<span class="code-file-link {status} unmapped" title="{tooltip}">{name_html}</span>"#),
    };
    let owners = if entry.owners.is_empty() {
        r#"<span class="code-owner none">no node has a place for this</span>"#.to_owned()
    } else {
        entry
            .owners
            .iter()
            .map(|owner| {
                let title = owner.summary.map(|s| format!(r#" title="{}""#, esc(s))).unwrap_or_default();
                match &owner.handler {
                    Some(handler) => format!(
                        r#"<button type="button" class="code-owner"{title} data-on:click="{handler}">{}</button>"#,
                        esc(owner.name)
                    ),
                    None => format!(r#"<span class="code-owner"{title}>{}</span>"#, esc(owner.name)),
                }
            })
            .collect()
    };
    let near = if file.home {
        r#" <small class="code-near" title="no node names this file; these are the nodes nearest to it">nearby</small>"#
    } else {
        ""
    };
    format!(r#"<li class="code-file">{link}<div class="code-owners">{owners}{near}</div></li>"#)
}

// ---------------------------------------------------------------------------------------------
// The notes on the diagram.

/// Monospace text in a note: its size, line height and roughly the width of one character.
const NOTE_FONT_PX: f64 = 11.0;
const NOTE_LINE_PX: f64 = 15.0;
const NOTE_CHAR_PX: f64 = 6.7;
const NOTE_PAD_PX: f64 = 8.0;
/// How far right of its node a note sits.
const NOTE_GAP_PX: f64 = 18.0;
/// Characters a note line is cut to, and the lines a note shows before it says how many more.
const NOTE_MAX_CHARS: usize = 64;
const NOTE_MAX_LINES: usize = 22;
/// The tag on a node that is not selected.
const TAG_HEIGHT_PX: f64 = 16.0;

fn cut(text: &str) -> String {
    if text.chars().count() <= NOTE_MAX_CHARS {
        return text.to_owned();
    }
    let kept: String = text.chars().take(NOTE_MAX_CHARS - 1).collect();
    format!("{kept}\u{2026}")
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// `text` broken at spaces into lines of at most `NOTE_MAX_CHARS` characters; a word longer
/// than that is cut.
fn wrap(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let fits = line.chars().count() + 1 + word.chars().count() <= NOTE_MAX_CHARS;
        if !line.is_empty() && !fits {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// What the note says when no agent has described the change to the node.
pub const NO_SUMMARY_HINT: &str = "Not described yet: ask your agent to describe this change";

/// The code-change note of a node drawn at `b`. A selected node gets the full note beside it:
/// what an agent wrote about the change to it (`summary`), then the files it changed. The lines
/// and symbols that changed are left to the diff and the Code tab. Any other node gets a small tag
/// with the count, so the diagram shows where to look without covering its neighbours; clicking
/// the tag selects the node (`data-select`, read by the canvas's click handler), which opens its
/// note. The full note takes no clicks.
pub fn note_markup(id: &Id, b: &NodeBox, files: &[FileChange], summary: Option<&str>, expanded: bool) -> String {
    let dom = format!("{NOTE_ID_PREFIX}{}", esc(id.as_str()));
    let count = files.len();
    let file_list = files.iter().map(FileChange::label).collect::<Vec<_>>().join("\n");
    if !expanded {
        let tooltip = esc(&match summary {
            Some(summary) => format!("{summary}\n\n{file_list}"),
            None => file_list,
        });
        let text = format!("{count} file{}", plural(count));
        let w = text.chars().count() as f64 * NOTE_CHAR_PX + NOTE_PAD_PX;
        let (x, y) = (b.right() - w - 6.0, b.bottom() - TAG_HEIGHT_PX / 2.0);
        return format!(
            r#"<g id="{dom}" class="code-note code-tag" data-select="{select}" role="button" aria-label="show the code changes of this box"><title>{tooltip}</title><rect x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{TAG_HEIGHT_PX:.1}" rx="8"/><text x="{tx:.1}" y="{ty:.1}">{text}</text></g>"#,
            select = esc(&Ref::Node(id.clone()).to_string()),
            tx = x + w / 2.0,
            ty = y + TAG_HEIGHT_PX / 2.0,
        );
    }
    let tooltip = esc(&file_list);
    let mut lines: Vec<(&str, String)> = vec![("head", format!("Code changes: {count} file{}", plural(count)))];
    match summary {
        Some(summary) => lines.extend(wrap(summary).into_iter().map(|line| ("summary", line))),
        None => lines.push(("hint", NO_SUMMARY_HINT.to_owned())),
    }
    for file in files {
        lines.push(("file", file.label()));
    }
    if lines.len() > NOTE_MAX_LINES {
        let more = lines.len() - (NOTE_MAX_LINES - 1);
        lines.truncate(NOTE_MAX_LINES - 1);
        lines.push(("more", format!("+{more} more: see the Code tab")));
    }
    let lines: Vec<(&str, String)> = lines.into_iter().map(|(class, text)| (class, cut(&text))).collect();
    let widest = lines.iter().map(|(_, text)| text.chars().count()).max().unwrap_or(0);
    let w = widest as f64 * NOTE_CHAR_PX + 2.0 * NOTE_PAD_PX;
    let h = lines.len() as f64 * NOTE_LINE_PX + 2.0 * NOTE_PAD_PX;
    let (x, y) = (b.right() + NOTE_GAP_PX, b.top());
    let text: String = lines
        .iter()
        .enumerate()
        .map(|(i, (class, line))| {
            format!(
                r#"<text class="{class}" x="{tx:.1}" y="{ty:.1}" xml:space="preserve">{}</text>"#,
                esc(line),
                tx = x + NOTE_PAD_PX,
                ty = y + NOTE_PAD_PX + (i as f64 + 0.5) * NOTE_LINE_PX,
            )
        })
        .collect();
    format!(
        r#"<g id="{dom}" class="code-note code-callout" font-size="{NOTE_FONT_PX}"><title>{tooltip}</title><line x1="{lx:.1}" y1="{ly:.1}" x2="{x:.1}" y2="{ly:.1}"/><rect x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{h:.1}" rx="6"/>{text}</g>"#,
        lx = b.right(),
        ly = y + NOTE_PAD_PX + NOTE_LINE_PX / 2.0,
    )
}

#[cfg(test)]
mod tests {
    use cel_app::{FileStatus, NodeImpact};

    use super::*;
    use crate::layout::Point;
    use crate::testing::{id, node};

    fn file(path: &str) -> FileChange {
        FileChange {
            path: path.to_owned(),
            status: FileStatus::Modified,
            from: None,
            symbols: Vec::new(),
            hunks: Vec::new(),
            home: false,
        }
    }

    fn report(nodes: &[(&str, &[&str])], unmapped: &[&str]) -> ImpactReport {
        ImpactReport {
            codebase: None,
            base: "main".to_owned(),
            head: "feat".to_owned(),
            nodes: nodes
                .iter()
                .map(|(raw, files)| NodeImpact {
                    node: format!("node:{raw}"),
                    name: format!("{raw} name"),
                    files: files.iter().map(|f| file(f)).collect(),
                })
                .collect(),
            unmapped: unmapped.iter().map(|f| file(f)).collect(),
        }
    }

    /// Sys holds Billing, which holds Mod; Ext sits at the top.
    fn world() -> World {
        let child = |raw: &str, parent: Option<&str>| Node { parent_id: parent.map(id), ..node(raw) };
        let nodes = [child("sys", None), child("svc", Some("sys")), child("m", Some("svc")), child("ext", None)];
        World { nodes: nodes.into_iter().map(|n| (n.id.clone(), n)).collect(), edges: BTreeMap::new() }
    }

    #[test]
    fn test_touches_marks_the_node_and_every_ancestor() {
        let marks = touches(Some(&report(&[("m", &["a.ts", "b.ts"])], &[])), &world().nodes);
        let want = BTreeMap::from([
            (id("m"), Touch::Direct { files: 2 }),
            (id("svc"), Touch::Below),
            (id("sys"), Touch::Below),
        ]);
        assert_eq!(marks, want);
    }

    #[test]
    fn test_touches_a_direct_mark_beats_an_ancestor_mark_in_any_order() {
        for order in [["svc", "m"], ["m", "svc"]] {
            let nodes: Vec<(&str, &[&str])> = order.iter().map(|raw| (*raw, &["a.ts"][..])).collect();
            let marks = touches(Some(&report(&nodes, &[])), &world().nodes);
            assert_eq!(marks.get(&id("svc")), Some(&Touch::Direct { files: 1 }), "{order:?}");
            assert_eq!(marks.get(&id("sys")), Some(&Touch::Below), "{order:?}");
        }
    }

    #[test]
    fn test_touches_skips_nodes_the_view_lacks_and_no_report() {
        assert!(touches(Some(&report(&[("gone", &["a.ts"])], &[])), &world().nodes).is_empty());
        assert!(touches(None, &world().nodes).is_empty());
    }

    #[test]
    fn test_report_for_is_none_without_a_change() {
        assert!(ImpactState::Idle.report_for(&world().nodes).is_none());
        assert!(ImpactState::Failed("no".to_owned()).report_for(&world().nodes).is_none());
    }

    #[test]
    fn test_results_html_is_a_tree_of_files_linking_to_their_nodes() {
        let r = report(&[("m", &["src/app/m.ts", "src/app/n.ts"]), ("ext", &["src/app/m.ts"])], &["src/loose.ts"]);
        let html = results_html(&ImpactState::Idle, Some(&r), &BTreeMap::new(), &world(), None, 3);
        for needle in [
            r#"<div id="impact-results">"#,
            "main..feat: 3 files changed, 2 nodes touched in the shown layers, 1 unmapped",
            r#"<ul class="code-tree">"#,
            "<summary>src/ <small>3</small></summary>",
            "<summary>app/ <small>2</small></summary>",
            r#"<span class="code-status">M</span>m.ts"#,
            "m name",
            "ext name",
            "loose.ts",
            "no node has a place for this",
        ] {
            assert!(html.contains(needle), "missing {needle:?} in {html}");
        }
        assert_eq!(html.matches(">m.ts<").count(), 1, "a file owned twice is listed once: {html}");
        assert!(html.contains("$selected = &quot;node:m&quot;"), "a file links to its node: {html}");
        assert!(!html.contains("&amp;quot;"), "the handler is escaped once, for the attribute: {html}");
    }

    #[test]
    fn test_results_html_joins_directories_that_hold_only_one_directory() {
        let html = results_html(
            &ImpactState::Idle,
            Some(&report(&[("m", &["a/b/c/m.ts"])], &[])),
            &BTreeMap::new(),
            &world(),
            None,
            3,
        );
        assert!(html.contains("<summary>a/b/c/ <small>1</small></summary>"), "{html}");
    }

    #[test]
    fn test_results_html_escapes_what_comes_from_the_repository() {
        let evil = r#"<img src=x onerror=alert(1)>"#;
        let html = results_html(&ImpactState::Idle, Some(&report(&[], &[evil])), &BTreeMap::new(), &world(), None, 3);
        assert!(!html.contains("<img"), "{html}");
        assert!(html.contains("&lt;img"), "{html}");
        let failed = results_html(&ImpactState::Failed(evil.to_owned()), None, &BTreeMap::new(), &world(), None, 3);
        assert!(!failed.contains("<img") && failed.contains(r#"class="impact-error""#), "{failed}");
    }

    #[test]
    fn test_results_html_idle_is_an_empty_element() {
        assert_eq!(
            results_html(&ImpactState::Idle, None, &BTreeMap::new(), &world(), None, 3),
            r#"<div id="impact-results"></div>"#
        );
    }

    fn at() -> NodeBox {
        NodeBox { centre: Point { x: 100.0, y: 50.0 }, width: 120.0, height: 40.0, header: 0.0 }
    }

    #[test]
    fn test_note_markup_tags_a_node_and_expands_on_the_selected_one() {
        let files = [file("src/m.ts"), file("src/n.ts")];
        let tag = note_markup(&id("m"), &at(), &files, None, false);
        assert!(
            tag.starts_with(r#"<g id="cn-m" class="code-note code-tag" data-select="node:m" role="button""#),
            "{tag}"
        );
        assert!(tag.contains(">2 files</text>"), "{tag}");
        let note = note_markup(&id("m"), &at(), &files, None, true);
        assert!(note.starts_with(r#"<g id="cn-m" class="code-note code-callout""#), "{note}");
        for needle in ["Code changes: 2 files", r#"class="file""#, ">M src/m.ts</text>", ">M src/n.ts</text>"] {
            assert!(note.contains(needle), "missing {needle:?} in {note}");
        }
        assert!(note.contains(NO_SUMMARY_HINT), "says it is not described yet: {note}");
        assert!(note.contains(r#"<rect x="178.0" y="30.0""#), "beside the node: {note}");
    }

    #[test]
    fn test_note_markup_shows_the_summary_instead_of_the_changed_lines() {
        let changed = file("src/m.ts");
        let summary = "Invoices are now rounded to the cent before tax is added, so totals match the ledger. \
                       Callers that rounded themselves can stop.";
        let note = note_markup(&id("m"), &at(), std::slice::from_ref(&changed), Some(summary), true);
        assert!(!note.contains(r#"class="detail""#), "no line ranges or symbols: {note}");
        assert!(!note.contains(NO_SUMMARY_HINT), "{note}");
        let lines: Vec<&str> = note.split(r#"class="summary""#).skip(1).collect();
        assert!(lines.len() >= 2, "a long summary wraps: {note}");
        assert!(note.contains("Invoices are now rounded") && note.contains(">stop.</text>"), "{note}");
        let tag = note_markup(&id("m"), &at(), &[changed], Some(summary), false);
        assert!(tag.contains("<title>Invoices are now rounded"), "the tag's tooltip leads with the summary: {tag}");
    }

    #[test]
    fn test_wrap_breaks_at_spaces_within_the_note_width() {
        let text = "word ".repeat(40);
        let lines = wrap(&text);
        assert!(lines.len() > 1);
        assert!(lines.iter().all(|l| l.chars().count() <= NOTE_MAX_CHARS), "{lines:?}");
        assert_eq!(lines.join(" "), text.trim_end());
    }

    #[test]
    fn test_results_html_narrows_to_the_drilled_in_node() {
        let r = report(&[("m", &["src/m.ts"]), ("ext", &["src/ext.ts"])], &["src/loose.ts"]);
        let html = results_html(&ImpactState::Idle, Some(&r), &BTreeMap::new(), &world(), Some(&id("svc")), 3);
        assert!(html.contains("main..feat in svc: 1 files changed, 1 nodes touched"), "{html}");
        assert!(html.contains("m.ts") && !html.contains("ext.ts") && !html.contains("loose.ts"), "{html}");
        let elsewhere = report(&[("ext", &["src/ext.ts"])], &[]);
        let html = results_html(&ImpactState::Idle, Some(&elsewhere), &BTreeMap::new(), &world(), Some(&id("sys")), 3);
        assert!(html.contains("No changed files in this part of the diagram"), "{html}");
    }

    #[test]
    fn test_results_html_titles_an_owner_with_its_summary() {
        let r = report(&[("m", &["src/m.ts"])], &[]);
        let summaries = BTreeMap::from([(id("m"), "Adds <retry> on timeout".to_owned())]);
        let html = results_html(&ImpactState::Idle, Some(&r), &summaries, &world(), None, 3);
        assert!(html.contains(r#"class="code-owner" title="Adds &lt;retry&gt; on timeout""#), "{html}");
    }

    #[test]
    fn test_note_markup_cuts_long_notes_and_escapes() {
        let files: Vec<FileChange> = (0..40).map(|i| file(&format!("src/<b>{i}.ts"))).collect();
        let note = note_markup(&id("m"), &at(), &files, None, true);
        assert_eq!(note.matches("<text ").count(), NOTE_MAX_LINES, "{note}");
        assert!(note.contains("more: see the Code tab"), "{note}");
        assert!(!note.contains("<b>") && note.contains("&lt;b&gt;"), "{note}");
    }
}
