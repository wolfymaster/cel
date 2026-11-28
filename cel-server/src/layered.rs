//! `LayoutEngine` over the `graphlay` crate: a Sugiyama layout (cycle breaking,
//! network-simplex layering, routing waypoints for long edges, barycentre/median crossing
//! sweeps, Brandes-Kopf coordinates with compaction) with orthogonal edge routes.

use graphlay::{Direction, Edge, GraphBuilder, GroupId, LayoutOptions, Node, Size};

use crate::layout::{EngineInput, EngineOutput, Flow, LayoutConfig, LayoutEngine, LayoutError, Point, Route};

pub struct LayeredEngine {
    options: LayoutOptions,
}

impl LayeredEngine {
    /// Gaps come from `config`; everything else is graphlay's layered preset, whose soft group
    /// lanes keep an area together only where that adds no crossing.
    pub fn new(config: &LayoutConfig) -> Self {
        let mut options = LayoutOptions::layered_default();
        options.spacing.node_gap = config.node_gap;
        options.spacing.layer_gap = config.layer_gap;
        Self { options }
    }
}

impl LayoutEngine for LayeredEngine {
    fn place(&self, input: &EngineInput) -> Result<EngineOutput, LayoutError> {
        let mut builder = GraphBuilder::new();
        let ids: Vec<_> = input
            .nodes
            .iter()
            .map(|n| {
                builder.add_node(Node {
                    size: Size::new(n.width, n.height),
                    group: n.group.map(GroupId),
                    key: Some(n.key.clone()),
                    ..Node::default()
                })
            })
            .collect();
        for edge in &input.edges {
            let (Some(&from), Some(&to)) = (ids.get(edge.from), ids.get(edge.to)) else {
                return Err(LayoutError::EngineShape {
                    what: "nodes",
                    expected: edge.from.max(edge.to) + 1,
                    got: ids.len(),
                });
            };
            let label_size = edge.label.map(|l| Size::new(l.width, l.height));
            builder.add_edge(Edge { label_size, ..Edge::new(from, to) });
        }
        let mut options = self.options;
        options.direction = match input.flow {
            Flow::LeftRight => Direction::LeftRight,
            Flow::TopBottom => Direction::TopBottom,
        };
        let drawn = graphlay::layout(&builder.build(), &options)?;
        Ok(EngineOutput {
            centres: drawn.nodes.iter().map(|p| Point { x: p.center.x, y: p.center.y }).collect(),
            routes: drawn
                .edges
                .iter()
                .map(|r| Route {
                    points: r.points.iter().map(|p| Point { x: p.x, y: p.y }).collect(),
                    label: r.label_anchor.map(|p| Point { x: p.x, y: p.y }),
                })
                .collect(),
        })
    }
}
