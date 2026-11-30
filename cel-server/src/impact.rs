//! The code-change overlay: which nodes of the diagram a change between two git revisions
//! touches, held for every viewer, drawn on the diagram and listed in the sidebar.

use std::collections::BTreeMap;
use std::sync::Arc;

use cel_app::{FileChange, ImpactReport};
use cel_core::{Id, Node, Ref};
use serde::Deserialize;

use crate::render::esc;
use crate::scene::{NavResolver, World};
use crate::sidebar::nav_handler;

/// The id of the element the sidebar's code-change results live in.
pub const IMPACT_RESULTS_ID: &str = "impact-results";

/// The node id prefix of the report's `node` strings.
const NODE_REF_PREFIX: &str = "node:";

/// What the viewers see of the last code-change request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ImpactState {
    /// Nothing was asked for, or it was cleared.
    #[default]
    Idle,
    Ready(Arc<ImpactReport>),
    /// The request was refused; the text says why, for the person who asked.
    Failed(String),
}

/// The signals `POST /impact` reads. The page sends all of its signals; the rest are ignored.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ImpactSignals {
    /// The layers composed over the base, whose nodes the change is mapped to.
    pub layers: Vec<String>,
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

/// The touched nodes and, as `Below`, every ancestor of one, so a change inside a collapsed
/// container still shows on the container.
pub fn touches(state: &ImpactState, nodes: &BTreeMap<Id, Node>) -> BTreeMap<Id, Touch> {
    let ImpactState::Ready(report) = state else {
        return BTreeMap::new();
    };
    let mut marks = BTreeMap::new();
    for impacted in &report.nodes {
        // The report's ids come from the model, so one that does not parse names no node here.
        let Some(id) = impacted.node.strip_prefix(NODE_REF_PREFIX).and_then(|raw| Id::new(raw).ok()) else {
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

/// The whole `<div id="impact-results">`.
pub fn results_html(state: &ImpactState, world: &World, max_depth: usize) -> String {
    let body = match state {
        ImpactState::Idle => String::new(),
        ImpactState::Failed(message) => format!(r#"<p class="impact-error">{}</p>"#, esc(message)),
        ImpactState::Ready(report) => ready_html(report, world, max_depth),
    };
    format!(r#"<div id="{IMPACT_RESULTS_ID}">{body}</div>"#)
}

fn ready_html(report: &ImpactReport, world: &World, max_depth: usize) -> String {
    let mut resolver = NavResolver::new(world, max_depth);
    let mut html = format!(
        r#"<p class="impact-summary">{}..{}: {} nodes touched, {} unmapped files</p>"#,
        esc(&report.base),
        esc(&report.head),
        report.nodes.len(),
        report.unmapped.len(),
    );
    for impacted in &report.nodes {
        let name = esc(&impacted.name);
        let target = impacted
            .node
            .strip_prefix(NODE_REF_PREFIX)
            .and_then(|raw| Id::new(raw).ok())
            .and_then(|id| resolver.resolve(&Ref::Node(id.clone())).ok().map(|target| (id, target)));
        let title = match target {
            Some((id, target)) => format!(
                r#"<button type="button" class="impact-node-name" data-on:click="{}">{name}</button>"#,
                nav_handler(&target, &Ref::Node(id))
            ),
            None => format!(r#"<span class="impact-node-name">{name}</span>"#),
        };
        html.push_str(&format!(r#"<div class="impact-node">{title}{}</div>"#, files_html(&impacted.files)));
    }
    if !report.unmapped.is_empty() {
        html.push_str(&format!(
            r#"<div class="impact-node"><span class="impact-node-name">Unmapped: no node has a place for these</span>{}</div>"#,
            files_html(&report.unmapped)
        ));
    }
    html
}

fn files_html(files: &[FileChange]) -> String {
    files
        .iter()
        .map(|file| {
            let details: String = file
                .detail_lines()
                .iter()
                .map(|line| format!(r#"<div class="impact-detail">{}</div>"#, esc(line)))
                .collect();
            format!(r#"<div class="impact-file"><div class="impact-path">{}</div>{details}</div>"#, esc(&file.label()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use cel_app::{FileStatus, NodeImpact};

    use super::*;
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

    fn report(nodes: &[(&str, &[&str])], unmapped: &[&str]) -> ImpactState {
        ImpactState::Ready(Arc::new(ImpactReport {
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
        }))
    }

    /// Sys holds Billing, which holds Mod; Ext sits at the top.
    fn world() -> World {
        let child = |raw: &str, parent: Option<&str>| Node { parent_id: parent.map(id), ..node(raw) };
        let nodes = [child("sys", None), child("svc", Some("sys")), child("m", Some("svc")), child("ext", None)];
        World { nodes: nodes.into_iter().map(|n| (n.id.clone(), n)).collect(), edges: BTreeMap::new() }
    }

    #[test]
    fn test_touches_marks_the_node_and_every_ancestor() {
        let marks = touches(&report(&[("m", &["a.ts", "b.ts"])], &[]), &world().nodes);
        let want = BTreeMap::from([
            (id("m"), Touch::Direct { files: 2 }),
            (id("svc"), Touch::Below),
            (id("sys"), Touch::Below),
        ]);
        assert_eq!(marks, want);
    }

    #[test]
    fn test_touches_a_direct_mark_beats_an_ancestor_mark_in_any_order() {
        for order in [[("svc", 1usize), ("m", 1)], [("m", 1), ("svc", 1)]] {
            let nodes: Vec<(&str, &[&str])> = order.iter().map(|(raw, _)| (*raw, &["a.ts"][..])).collect();
            let marks = touches(&report(&nodes, &[]), &world().nodes);
            assert_eq!(marks.get(&id("svc")), Some(&Touch::Direct { files: 1 }), "{order:?}");
            assert_eq!(marks.get(&id("sys")), Some(&Touch::Below), "{order:?}");
        }
    }

    #[test]
    fn test_touches_skips_nodes_the_view_lacks_and_states_without_a_report() {
        assert!(touches(&report(&[("gone", &["a.ts"])], &[]), &world().nodes).is_empty());
        assert!(touches(&ImpactState::Idle, &world().nodes).is_empty());
        assert!(touches(&ImpactState::Failed("no".to_owned()), &world().nodes).is_empty());
    }

    #[test]
    fn test_results_html_lists_nodes_files_and_the_unmapped() {
        let html = results_html(&report(&[("m", &["src/m.ts"])], &["src/loose.ts"]), &world(), 3);
        for needle in [
            r#"<div id="impact-results">"#,
            "main..feat: 1 nodes touched, 1 unmapped files",
            "m name",
            "M src/m.ts",
            "Unmapped: no node has a place for these",
            "M src/loose.ts",
        ] {
            assert!(html.contains(needle), "missing {needle:?} in {html}");
        }
        assert!(html.contains("$selected = &quot;node:m&quot;"), "a node the view draws is a link: {html}");
        assert!(!html.contains("&amp;quot;"), "the handler is escaped once, for the attribute: {html}");
    }

    #[test]
    fn test_results_html_escapes_what_comes_from_the_repository() {
        let evil = r#"<img src=x onerror=alert(1)>"#;
        let html = results_html(&report(&[], &[evil]), &world(), 3);
        assert!(!html.contains("<img"), "{html}");
        assert!(html.contains("&lt;img"), "{html}");
        let failed = results_html(&ImpactState::Failed(evil.to_owned()), &world(), 3);
        assert!(!failed.contains("<img") && failed.contains(r#"class="impact-error""#), "{failed}");
    }

    #[test]
    fn test_results_html_idle_is_an_empty_element() {
        assert_eq!(results_html(&ImpactState::Idle, &world(), 3), r#"<div id="impact-results"></div>"#);
    }
}
