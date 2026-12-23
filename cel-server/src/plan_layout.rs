//! Left-to-right layered layout of a plan: a pure function from a plan to boxes and edge endpoints.
//!
//! A node sits in the column of its longest path from the start. Within a column, nodes are ordered
//! by the mean height of their predecessors (insertion order breaks ties and orders the first
//! column), which keeps edges short and the result deterministic.
//!
//! shortcut: an edge that spans several columns is one curve and may cross a node in between;
//! upgrade to routed dummy nodes if plans grow dense enough for that to hurt.

use std::collections::{BTreeMap, VecDeque};

use cel_core::{Plan, PlanNodeKind};

pub(crate) const TASK_WIDTH: f64 = 220.0;
pub(crate) const TASK_HEIGHT: f64 = 76.0;
pub(crate) const PILL_WIDTH: f64 = 120.0;
pub(crate) const PILL_HEIGHT: f64 = 44.0;
const COLUMN_GAP: f64 = 80.0;
const ROW_GAP: f64 = 28.0;
const MARGIN: f64 = 24.0;

/// A node's box; `index` is its position in `Plan::nodes`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PlacedNode {
    pub index: usize,
    pub column: usize,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl PlacedNode {
    fn centre_y(&self) -> f64 {
        self.y + self.height / 2.0
    }
}

/// An edge from the right-middle of one box to the left-middle of another.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PlacedEdge {
    /// Position in `Plan::edges`, so a renderer can read the edge's option.
    pub plan_edge: usize,
    pub from: usize,
    pub to: usize,
    pub start: (f64, f64),
    pub end: (f64, f64),
}

#[derive(Debug, PartialEq)]
pub(crate) struct PlanLayout {
    /// In the order of `Plan::nodes`.
    pub nodes: Vec<PlacedNode>,
    /// In the order of `Plan::edges`; edges naming an unknown node are skipped (so an entry's
    /// position can differ from its `plan_edge`).
    pub edges: Vec<PlacedEdge>,
    pub width: f64,
    pub height: f64,
}

fn size_of(kind: PlanNodeKind) -> (f64, f64) {
    match kind {
        PlanNodeKind::Task | PlanNodeKind::Decision => (TASK_WIDTH, TASK_HEIGHT),
        PlanNodeKind::Start | PlanNodeKind::Complete => (PILL_WIDTH, PILL_HEIGHT),
    }
}

/// The column of each node: the length of the longest path reaching it. A node on a cycle (a plan
/// is validated acyclic, so none should be) stays where the walk left it.
fn columns(count: usize, edges: &[(usize, usize)]) -> Vec<usize> {
    let mut column = vec![0; count];
    let mut incoming = vec![0usize; count];
    for &(_, to) in edges {
        incoming[to] += 1;
    }
    let mut ready: VecDeque<usize> = (0..count).filter(|&n| incoming[n] == 0).collect();
    while let Some(n) = ready.pop_front() {
        for &(_, to) in edges.iter().filter(|(from, _)| *from == n) {
            column[to] = column[to].max(column[n] + 1);
            incoming[to] -= 1;
            if incoming[to] == 0 {
                ready.push_back(to);
            }
        }
    }
    column
}

pub(crate) fn layout(plan: &Plan) -> PlanLayout {
    let index_of: BTreeMap<&str, usize> = plan.nodes.iter().enumerate().map(|(i, n)| (n.id.as_str(), i)).collect();
    let known: Vec<(usize, (usize, usize))> = plan
        .edges
        .iter()
        .enumerate()
        .filter_map(|(i, e)| Some((i, (*index_of.get(e.from.as_str())?, *index_of.get(e.to.as_str())?))))
        .collect();
    let pairs: Vec<(usize, usize)> = known.iter().map(|&(_, pair)| pair).collect();
    let column_of = columns(plan.nodes.len(), &pairs);
    let column_count = column_of.iter().max().map_or(0, |m| m + 1);
    let mut members: Vec<Vec<usize>> = vec![Vec::new(); column_count];
    for (index, &column) in column_of.iter().enumerate() {
        members[column].push(index);
    }
    let tallest = members
        .iter()
        .map(|m| m.iter().map(|&i| size_of(plan.nodes[i].kind).1 + ROW_GAP).sum::<f64>() - ROW_GAP)
        .fold(0.0, f64::max);

    let mut placed: Vec<Option<PlacedNode>> = vec![None; plan.nodes.len()];
    let mut x = MARGIN;
    for (column, nodes) in members.iter_mut().enumerate() {
        let key = |n: usize| {
            let above: Vec<f64> = pairs
                .iter()
                .filter(|&&(_, to)| to == n)
                .filter_map(|&(from, _)| placed[from].as_ref().map(PlacedNode::centre_y))
                .collect();
            if above.is_empty() { 0.0 } else { above.iter().sum::<f64>() / above.len() as f64 }
        };
        let mut keyed: Vec<(f64, usize)> = nodes.iter().map(|&n| (key(n), n)).collect();
        keyed.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        let stack: f64 = keyed.iter().map(|&(_, n)| size_of(plan.nodes[n].kind).1 + ROW_GAP).sum::<f64>() - ROW_GAP;
        let column_width = keyed.iter().map(|&(_, n)| size_of(plan.nodes[n].kind).0).fold(0.0, f64::max);
        let mut y = MARGIN + (tallest - stack) / 2.0;
        for (_, index) in keyed {
            let (width, height) = size_of(plan.nodes[index].kind);
            placed[index] = Some(PlacedNode { index, column, x: x + (column_width - width) / 2.0, y, width, height });
            y += height + ROW_GAP;
        }
        x += column_width + COLUMN_GAP;
    }
    let nodes: Vec<PlacedNode> = placed.into_iter().flatten().collect();
    let edges = known
        .iter()
        .map(|&(plan_edge, (from, to))| {
            let (a, b) = (&nodes[from], &nodes[to]);
            PlacedEdge { plan_edge, from, to, start: (a.x + a.width, a.centre_y()), end: (b.x, b.centre_y()) }
        })
        .collect();
    let width = if column_count == 0 { 2.0 * MARGIN } else { x - COLUMN_GAP + MARGIN };
    PlanLayout { nodes, edges, width, height: tallest.max(0.0) + 2.0 * MARGIN }
}

#[cfg(test)]
mod tests {
    use cel_core::{PlanEdge, PlanNode, PlanNodeId, PlanStatus};

    use super::*;

    fn plan(tasks: &[&str], edges: &[(&str, &str)]) -> Plan {
        let node = |id: &str, kind| PlanNode {
            id: PlanNodeId::new(id).expect("id"),
            kind,
            title: id.to_owned(),
            status: PlanStatus::Proposed,
            notes: String::new(),
            refs: Vec::new(),
            layer_link: None,
            adrs: Vec::new(),
            child_plan: None,
            blocker: None,
            options: Vec::new(),
            decision: None,
        };
        let mut nodes = vec![node("start", PlanNodeKind::Start)];
        nodes.extend(tasks.iter().map(|t| node(t, PlanNodeKind::Task)));
        nodes.push(node("complete", PlanNodeKind::Complete));
        let id = |s: &str| PlanNodeId::new(s).expect("id");
        Plan {
            name: "p".to_owned(),
            title: "P".to_owned(),
            description: String::new(),
            nodes,
            edges: edges.iter().map(|(a, b)| PlanEdge { from: id(a), to: id(b), option: None }).collect(),
            messages: Vec::new(),
            agent_read: 0,
            release: None,
        }
    }

    fn column(layout: &PlanLayout, plan: &Plan, id: &str) -> usize {
        layout.nodes[plan.nodes.iter().position(|n| n.id.as_str() == id).expect("node")].column
    }

    #[test]
    fn test_layout_chain_takes_one_column_per_step() {
        let p = plan(&["a", "b"], &[("start", "a"), ("a", "b"), ("b", "complete")]);
        let l = layout(&p);
        let columns: Vec<usize> = ["start", "a", "b", "complete"].iter().map(|n| column(&l, &p, n)).collect();
        assert_eq!(columns, [0, 1, 2, 3]);
        assert!(l.nodes.windows(2).all(|w| w[0].x < w[1].x));
    }

    #[test]
    fn test_layout_diamond_uses_the_longest_path() {
        let p = plan(
            &["a", "b", "c"],
            &[("start", "a"), ("a", "b"), ("a", "c"), ("b", "complete"), ("c", "complete"), ("start", "c")],
        );
        let l = layout(&p);
        assert_eq!(column(&l, &p, "b"), 2);
        assert_eq!(column(&l, &p, "c"), 2, "start->c is shorter than start->a->c");
        assert_eq!(column(&l, &p, "complete"), 3);
        let (b, c) = (&l.nodes[2], &l.nodes[3]);
        assert!(b.y < c.y, "insertion order breaks the tie");
    }

    #[test]
    fn test_layout_wide_fan_out_stacks_without_overlap() {
        let tasks: Vec<String> = (0..12).map(|i| format!("t{i}")).collect();
        let names: Vec<&str> = tasks.iter().map(String::as_str).collect();
        let edges: Vec<(&str, &str)> = names.iter().flat_map(|t| [("start", *t), (*t, "complete")]).collect();
        let l = layout(&plan(&names, &edges));
        let mut middle: Vec<&PlacedNode> = l.nodes.iter().filter(|n| n.column == 1).collect();
        assert_eq!(middle.len(), 12);
        middle.sort_by(|a, b| a.y.total_cmp(&b.y));
        assert!(middle.windows(2).all(|w| w[0].y + w[0].height <= w[1].y));
        assert!(middle.iter().all(|n| n.y >= 0.0 && n.y + n.height <= l.height));
        let start = &l.nodes[0];
        assert!((start.y + start.height / 2.0 - l.height / 2.0).abs() < 1e-9, "the lone start is centred");
    }

    #[test]
    fn test_layout_is_deterministic_and_edges_join_box_sides() {
        let p = plan(&["a", "b"], &[("start", "a"), ("start", "b"), ("a", "complete"), ("b", "complete")]);
        let (first, second) = (layout(&p), layout(&p));
        assert_eq!(first, second);
        let edge = first.edges[0];
        let (from, to) = (&first.nodes[edge.from], &first.nodes[edge.to]);
        assert_eq!(edge.start.0, from.x + from.width);
        assert_eq!(edge.end.0, to.x);
    }

    #[test]
    fn test_layout_fork_places_both_branches_in_one_column_without_overlap() {
        let mut p =
            plan(&["d", "x", "y"], &[("start", "d"), ("d", "x"), ("d", "y"), ("x", "complete"), ("y", "complete")]);
        p.nodes[1].kind = PlanNodeKind::Decision;
        let l = layout(&p);
        assert_eq!(column(&l, &p, "x"), column(&l, &p, "y"));
        let (x, y) = (&l.nodes[2], &l.nodes[3]);
        assert!(x.y + x.height <= y.y || y.y + y.height <= x.y, "the branches do not overlap");
        assert_eq!((l.nodes[1].width, l.nodes[1].height), (TASK_WIDTH, TASK_HEIGHT));
        assert_eq!(l.edges.iter().map(|e| e.plan_edge).collect::<Vec<_>>(), [0, 1, 2, 3, 4]);
    }

    #[test]
    fn test_layout_orders_a_column_by_where_its_predecessors_sit() {
        let p = plan(&["a", "b", "c", "d"], &[("start", "a"), ("start", "b"), ("b", "c"), ("a", "d")]);
        let l = layout(&p);
        let (c, d) = (&l.nodes[3], &l.nodes[4]);
        let (a, b) = (&l.nodes[1], &l.nodes[2]);
        assert!(a.y < b.y);
        assert!(d.y < c.y, "d follows the upper a, c the lower b, despite insertion order");
    }
}
