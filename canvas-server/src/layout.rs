//! Node geometry for one diagram focus.
//!
//! The input is a `LayoutTree`: the levels a focus shows (the focus frame or the top level,
//! and every expanded container inside it), each with its members and the member pairs edges
//! connect. Levels are laid out bottom-up: a container's members first, by a `LayoutEngine` per
//! connected component, packed into a sheet of a target aspect ratio; the container is then
//! sized to hold them below its title bar and takes part in the level above as one box.
//! Everything comes out in absolute SVG user units, so the renderer needs no `transform`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use canvas_core::Id;
use thiserror::Error;

/// Average advance of one character of a node name; 13px system-ui averages about 7.2px.
const DEFAULT_NAME_CHAR_WIDTH: f64 = 7.4;
/// Average advance of one character of the 11px kind line.
const DEFAULT_KIND_CHAR_WIDTH: f64 = 6.4;
const DEFAULT_NAME_LINE_HEIGHT: f64 = 16.0;
const DEFAULT_KIND_LINE_HEIGHT: f64 = 14.0;
const DEFAULT_MAX_NAME_LINES: usize = 2;
const DEFAULT_PADDING_X: f64 = 14.0;
const DEFAULT_PADDING_Y: f64 = 8.0;
const DEFAULT_MIN_NODE_WIDTH: f64 = 110.0;
const DEFAULT_MAX_NODE_WIDTH: f64 = 200.0;
const DEFAULT_NODE_GAP: f64 = 26.0;
const DEFAULT_LAYER_GAP: f64 = 64.0;
const DEFAULT_COMPONENT_GAP: f64 = 36.0;
const DEFAULT_CONTAINER_PADDING: f64 = 18.0;
const DEFAULT_MARGIN: f64 = 40.0;
/// Width over height of a typical desktop canvas, which sits below a header.
const DEFAULT_PACK_ASPECT: f64 = 1.6;
/// A container drawn left to right wider than this many times its height is tried top to
/// bottom too.
const DEFAULT_TURN_ASPECT: f64 = 2.4;
/// Levels below the focus that are drawn: its children, and theirs inside them.
const DEFAULT_MAX_DEPTH: usize = 2;
/// Container levels above the focus's own `max_depth - 1`: the frame drawn around the focus.
/// A tree nested deeper than both is inconsistent and fails.
const FRAME_LEVELS: usize = 1;

/// Marks a name cut short because it needed more than `max_name_lines`.
const ELLIPSIS: char = '\u{2026}';

/// How labels are measured and how far apart things are drawn, all in SVG user units.
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutConfig {
    /// Estimated width of one character of a node name. Labels are measured by character count;
    /// the page font must stay close to this or names overflow their boxes.
    pub name_char_width: f64,
    /// Estimated width of one character of the kind line.
    pub kind_char_width: f64,
    pub name_line_height: f64,
    pub kind_line_height: f64,
    /// Lines a long name wraps onto before it is cut with an ellipsis.
    pub max_name_lines: usize,
    /// Space between a node's border and its text, left and right.
    pub padding_x: f64,
    /// Space between a node's border and its text, top and bottom; also around a title.
    pub padding_y: f64,
    pub min_node_width: f64,
    /// Names wider than this wrap.
    pub max_node_width: f64,
    /// Between neighbouring nodes in one layer.
    pub node_gap: f64,
    /// Between layer columns.
    pub layer_gap: f64,
    /// Between packed components of one level.
    pub component_gap: f64,
    /// Between a container's border and its members, below the title bar.
    pub container_padding: f64,
    /// Distance from the origin to the drawing's top-left corner.
    pub margin: f64,
    /// Width over height the packed components of a level aim for.
    pub pack_aspect: f64,
    /// Inside a container, a component drawn left to right that comes out wider than this
    /// many times its height is also drawn top to bottom, and the drawing closer to
    /// `pack_aspect` is kept. The outermost level always flows left to right, so context stays
    /// on the left and right of the focus.
    pub turn_aspect: f64,
    /// Levels below the focus that are drawn. Children of the focus are level 1; a level-1 node
    /// with children is drawn as a container holding level 2, and so on. Nodes on the last level
    /// stay collapsed.
    pub max_depth: usize,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            name_char_width: DEFAULT_NAME_CHAR_WIDTH,
            kind_char_width: DEFAULT_KIND_CHAR_WIDTH,
            name_line_height: DEFAULT_NAME_LINE_HEIGHT,
            kind_line_height: DEFAULT_KIND_LINE_HEIGHT,
            max_name_lines: DEFAULT_MAX_NAME_LINES,
            padding_x: DEFAULT_PADDING_X,
            padding_y: DEFAULT_PADDING_Y,
            min_node_width: DEFAULT_MIN_NODE_WIDTH,
            max_node_width: DEFAULT_MAX_NODE_WIDTH,
            node_gap: DEFAULT_NODE_GAP,
            layer_gap: DEFAULT_LAYER_GAP,
            component_gap: DEFAULT_COMPONENT_GAP,
            container_padding: DEFAULT_CONTAINER_PADDING,
            margin: DEFAULT_MARGIN,
            pack_aspect: DEFAULT_PACK_ASPECT,
            turn_aspect: DEFAULT_TURN_ASPECT,
            max_depth: DEFAULT_MAX_DEPTH,
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LayoutError {
    #[error("layout config {0} must be finite and positive")]
    NotPositive(&'static str),
    #[error("layout config {0} must be finite and not negative")]
    Negative(&'static str),
    #[error("layout config max_node_width must hold min_node_width and one character between the paddings")]
    WidthRange,
    #[error("layout config {0} must be at least 1")]
    Zero(&'static str),
    #[error("edge endpoint {0} is not a member of the level it is drawn on")]
    UnknownEndpoint(NodeKey),
    #[error("container {0} has no level of its own")]
    MissingLevel(NodeKey),
    #[error("containers nest deeper than the configured depth below {0:?}")]
    TooDeep(Option<NodeKey>),
    #[error("the layout tree has inner levels but no outermost one")]
    NoOutermostLevel,
    #[error("layout engine returned {got} {what} for {expected}")]
    EngineShape { what: &'static str, expected: usize, got: usize },
    #[error("layout engine produced a non-finite coordinate")]
    NonFinite,
    #[error("layered layout failed: {0}")]
    Layered(#[from] graphlay::LayoutError),
}

impl LayoutConfig {
    pub fn validate(&self) -> Result<(), LayoutError> {
        let positive = [
            ("name_char_width", self.name_char_width),
            ("kind_char_width", self.kind_char_width),
            ("name_line_height", self.name_line_height),
            ("kind_line_height", self.kind_line_height),
            ("min_node_width", self.min_node_width),
            ("max_node_width", self.max_node_width),
            ("pack_aspect", self.pack_aspect),
            ("turn_aspect", self.turn_aspect),
        ];
        if let Some((name, _)) = positive.iter().find(|(_, v)| !v.is_finite() || *v <= 0.0) {
            return Err(LayoutError::NotPositive(name));
        }
        let non_negative = [
            ("padding_x", self.padding_x),
            ("padding_y", self.padding_y),
            ("node_gap", self.node_gap),
            ("layer_gap", self.layer_gap),
            ("component_gap", self.component_gap),
            ("container_padding", self.container_padding),
            ("margin", self.margin),
        ];
        if let Some((name, _)) = non_negative.iter().find(|(_, v)| !v.is_finite() || *v < 0.0) {
            return Err(LayoutError::Negative(name));
        }
        if self.max_node_width < self.min_node_width.max(2.0 * self.padding_x + self.name_char_width) {
            return Err(LayoutError::WidthRange);
        }
        if self.max_name_lines == 0 {
            return Err(LayoutError::Zero("max_name_lines"));
        }
        if self.max_depth == 0 {
            return Err(LayoutError::Zero("max_depth"));
        }
        Ok(())
    }

    /// Characters of a name that fit on one line of the widest node; validation keeps it at
    /// least 1.
    fn name_line_capacity(&self) -> usize {
        (((self.max_node_width - 2.0 * self.padding_x) / self.name_char_width).floor() as usize).max(1)
    }
}

/// A point in SVG user units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

/// A drawn node: a node id under the parent it has in the composition that shows it. A node a
/// layer moves to another parent has one key under each, so each place is reserved.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct NodeKey {
    pub parent: Option<Id>,
    pub id: Id,
}

impl fmt::Display for NodeKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.parent {
            Some(parent) => write!(f, "{parent}/{}", self.id),
            None => write!(f, "/{}", self.id),
        }
    }
}

/// The second line a node shows under its name: the kind, and the child count of a node that
/// has children. Measured here and drawn by the renderer, so both use this one text.
pub fn kind_label(kind: &str, child_count: usize) -> String {
    if child_count > 0 { format!("{kind} ({child_count})") } else { kind.to_owned() }
}

/// Splits after spaces and the punctuation ids and names use as word separators.
fn words(name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for c in name.chars() {
        current.push(c);
        if matches!(c, ' ' | '-' | '_' | '/' | '.' | ':') {
            out.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// `name` broken into at most `max_name_lines` lines that fit the widest node, at word
/// separators where possible. A name that still does not fit ends in an ellipsis.
pub fn name_lines(name: &str, config: &LayoutConfig) -> Vec<String> {
    let capacity = config.name_line_capacity();
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in words(name) {
        let mut word = word.as_str();
        while !word.is_empty() {
            let used = current.chars().count();
            if used + word.chars().count() <= capacity {
                current.push_str(word);
                break;
            }
            if used > 0 {
                lines.push(std::mem::take(&mut current).trim_end().to_owned());
                continue;
            }
            let split = word.char_indices().nth(capacity).map_or(word.len(), |(at, _)| at);
            lines.push(word[..split].to_owned());
            word = &word[split..];
        }
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current.trim_end().to_owned());
    }
    if lines.len() > config.max_name_lines {
        let rest = lines[config.max_name_lines - 1..].join(" ");
        lines.truncate(config.max_name_lines - 1);
        let mut last: String = rest.chars().take(capacity.saturating_sub(1)).collect();
        last.push(ELLIPSIS);
        lines.push(last);
    }
    lines
}

/// Width and height of the box, or of a container's title bar, that holds `name` above `kind`.
pub fn measure(name: &str, kind: &str, config: &LayoutConfig) -> (f64, f64) {
    let lines = name_lines(name, config);
    let widest_name = lines.iter().map(|l| l.chars().count()).max().unwrap_or(0) as f64 * config.name_char_width;
    let kind_width = kind.chars().count() as f64 * config.kind_char_width;
    let width =
        (widest_name.max(kind_width) + 2.0 * config.padding_x).clamp(config.min_node_width, config.max_node_width);
    let height = 2.0 * config.padding_y + lines.len() as f64 * config.name_line_height + config.kind_line_height;
    (width, height)
}

/// Room an edge's label or count badge needs beside its route, in user units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LabelSize {
    pub width: f64,
    pub height: f64,
}

/// An edge label cut to the widest node, with an ellipsis when it was longer.
pub fn label_text(label: &str, config: &LayoutConfig) -> String {
    let capacity = ((config.max_node_width / config.kind_char_width).floor() as usize).max(1);
    if label.chars().count() <= capacity {
        return label.to_owned();
    }
    let mut cut: String = label.chars().take(capacity - 1).collect();
    cut.push(ELLIPSIS);
    cut
}

/// The room a label of `text` needs.
pub fn measure_label(text: &str, config: &LayoutConfig) -> LabelSize {
    LabelSize {
        width: label_text(text, config).chars().count() as f64 * config.kind_char_width,
        height: config.kind_line_height,
    }
}

/// What the layout needs to know about one member of a level.
#[derive(Clone, Debug, PartialEq)]
pub struct MemberSpec {
    /// The box of a leaf; the title bar of a container, which grows to hold its level.
    pub width: f64,
    pub height: f64,
    /// Members sharing an area are kept together where that costs no crossings.
    pub area: Option<String>,
    /// Draws its own level inside.
    pub container: bool,
}

/// One level: its members and the member pairs an edge connects, direction kept, each with
/// the room its label needs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LevelSpec {
    pub members: BTreeMap<NodeKey, MemberSpec>,
    pub pairs: BTreeMap<(NodeKey, NodeKey), Option<LabelSize>>,
}

/// Every level of one focus. `None` is the outermost level; a container's level is keyed by
/// the container.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LayoutTree {
    pub levels: BTreeMap<Option<NodeKey>, LevelSpec>,
}

impl LayoutTree {
    /// Adds `key` to `level`, or widens it so it fits this label too. A member is a container as
    /// soon as one source draws it as one, and its first area sticks.
    pub fn add_member(
        &mut self,
        level: Option<&NodeKey>,
        key: &NodeKey,
        label: (&str, &str),
        area: Option<&str>,
        container: bool,
        config: &LayoutConfig,
    ) {
        let (width, height) = measure(label.0, label.1, config);
        let members = &mut self.levels.entry(level.cloned()).or_default().members;
        let spec = members.entry(key.clone()).or_insert_with(|| MemberSpec { width, height, area: None, container });
        spec.width = spec.width.max(width);
        spec.height = spec.height.max(height);
        spec.container |= container;
        if spec.area.is_none() {
            spec.area = area.map(str::to_owned);
        }
        if container {
            self.levels.entry(Some(key.clone())).or_default();
        }
    }

    /// Adds a pair, or widens the room its label has so this label fits too.
    pub fn add_pair(&mut self, level: Option<&NodeKey>, from: &NodeKey, to: &NodeKey, label: Option<LabelSize>) {
        let pairs = &mut self.levels.entry(level.cloned()).or_default().pairs;
        let room = pairs.entry((from.clone(), to.clone())).or_insert(None);
        *room = match (*room, label) {
            (Some(a), Some(b)) => Some(LabelSize { width: a.width.max(b.width), height: a.height.max(b.height) }),
            (a, b) => a.or(b),
        };
    }
}

/// A drawn box. `header` is the height of a container's title bar, 0 for a leaf.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NodeBox {
    pub centre: Point,
    pub width: f64,
    pub height: f64,
    pub header: f64,
}

impl NodeBox {
    pub fn left(&self) -> f64 {
        self.centre.x - self.width / 2.0
    }

    pub fn top(&self) -> f64 {
        self.centre.y - self.height / 2.0
    }

    pub fn right(&self) -> f64 {
        self.centre.x + self.width / 2.0
    }

    pub fn bottom(&self) -> f64 {
        self.centre.y + self.height / 2.0
    }

    fn moved(self, dx: f64, dy: f64) -> NodeBox {
        NodeBox { centre: Point { x: self.centre.x + dx, y: self.centre.y + dy }, ..self }
    }
}

/// An axis-aligned rectangle; all zero for an empty drawing.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Bounds {
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

impl Bounds {
    pub fn width(&self) -> f64 {
        self.max_x - self.min_x
    }

    pub fn height(&self) -> f64 {
        self.max_y - self.min_y
    }

    pub(crate) fn of_points(points: impl IntoIterator<Item = Point>) -> Option<Bounds> {
        points.into_iter().fold(None, |acc: Option<Bounds>, p| {
            Some(match acc {
                None => Bounds { min_x: p.x, min_y: p.y, max_x: p.x, max_y: p.y },
                Some(b) => Bounds {
                    min_x: b.min_x.min(p.x),
                    min_y: b.min_y.min(p.y),
                    max_x: b.max_x.max(p.x),
                    max_y: b.max_y.max(p.y),
                },
            })
        })
    }
}

/// A polyline from the source's border to the target's, and the centre of the room reserved
/// for its label, when it has one.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Route {
    pub points: Vec<Point>,
    pub label: Option<Point>,
}

impl Route {
    fn moved(self, dx: f64, dy: f64) -> Route {
        let shift = |p: Point| Point { x: p.x + dx, y: p.y + dy };
        Route { points: self.points.into_iter().map(shift).collect(), label: self.label.map(shift) }
    }
}

/// Where everything of one focus is drawn.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Drawing {
    pub nodes: BTreeMap<NodeKey, NodeBox>,
    /// One route per connected member pair.
    pub routes: BTreeMap<(NodeKey, NodeKey), Route>,
    /// Every box and route point.
    pub bounds: Bounds,
}

/// One node handed to a `LayoutEngine`.
#[derive(Clone, Debug, PartialEq)]
pub struct EngineNode {
    /// Stable identity, for tie-breaking independent of input order.
    pub key: String,
    pub width: f64,
    pub height: f64,
    /// Nodes sharing a group should sit together where that costs no crossings.
    pub group: Option<u32>,
}

/// One edge handed to a `LayoutEngine`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EngineEdge {
    /// Index into the input's nodes; equal for a self-edge.
    pub from: usize,
    pub to: usize,
    /// Room to keep free beside the route for a label.
    pub label: Option<LabelSize>,
}

/// Which way the layers of a drawing advance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    LeftRight,
    TopBottom,
}

/// One connected component, nodes in key order.
#[derive(Clone, Debug, PartialEq)]
pub struct EngineInput {
    pub flow: Flow,
    pub nodes: Vec<EngineNode>,
    pub edges: Vec<EngineEdge>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EngineOutput {
    /// One centre per input node, in input order.
    pub centres: Vec<Point>,
    /// One route per input edge, in input order, from the source's border to the target's, with
    /// a label centre for each edge that asked for room.
    pub routes: Vec<Route>,
}

/// Lays out one connected component. Coordinates may be in any frame; the caller moves the
/// result into place. Must be deterministic: the same input gives the same output.
pub trait LayoutEngine: Send + Sync {
    fn place(&self, input: &EngineInput) -> Result<EngineOutput, LayoutError>;
}

/// Groups node indices into weakly connected components, each sorted, ordered by smallest index.
fn components(count: usize, edges: &[(usize, usize)]) -> Vec<Vec<usize>> {
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    let mut parent: Vec<usize> = (0..count).collect();
    for &(a, b) in edges {
        let (ra, rb) = (root(&mut parent, a), root(&mut parent, b));
        if ra != rb {
            parent[ra.max(rb)] = ra.min(rb);
        }
    }
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..count {
        let r = root(&mut parent, i);
        groups.entry(r).or_default().push(i);
    }
    groups.into_values().collect()
}

/// Where packed boxes go: each box's top-left corner, and the size of the whole.
#[derive(Debug, Default, PartialEq)]
struct Packing {
    corners: Vec<Point>,
    width: f64,
    height: f64,
}

/// Shelf-packs boxes of `sizes` in the given order into rows no wider than `limit`.
fn shelf(sizes: &[(f64, f64)], gap: f64, limit: f64) -> Packing {
    let (mut x, mut y, mut row_height, mut width) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    let mut corners = Vec::with_capacity(sizes.len());
    for &(w, h) in sizes {
        if x > 0.0 && x + w > limit {
            x = 0.0;
            y += row_height + gap;
            row_height = 0.0;
        }
        corners.push(Point { x, y });
        width = width.max(x + w);
        row_height = row_height.max(h);
        x += w + gap;
    }
    Packing { corners, width, height: y + row_height }
}

/// Packs boxes into rows, choosing the row width whose result is closest to `aspect` (width
/// over height), and the smaller area on a tie. The candidates are the widths of a row holding
/// the first one, two, ... boxes, which covers every packing a shelf in this order can make.
fn pack(sizes: &[(f64, f64)], gap: f64, aspect: f64) -> Packing {
    let mut best: Option<(f64, f64, Packing)> = None;
    let mut limit = 0.0;
    for (i, &(w, _)) in sizes.iter().enumerate() {
        limit += if i == 0 { w } else { gap + w };
        let packed = shelf(sizes, gap, limit);
        let score = ((packed.width / packed.height) / aspect).ln().abs();
        let area = packed.width * packed.height;
        let better = match &best {
            None => true,
            Some((s, a, _)) => score < *s - f64::EPSILON || ((score - *s).abs() <= f64::EPSILON && area < *a),
        };
        if better {
            best = Some((score, area, packed));
        }
    }
    best.map_or_else(Packing::default, |(_, _, packed)| packed)
}

/// One level laid out with its top-left corner at the origin.
#[derive(Default)]
struct LevelDrawing {
    boxes: BTreeMap<NodeKey, NodeBox>,
    routes: BTreeMap<(NodeKey, NodeKey), Route>,
    width: f64,
    height: f64,
}

fn finite(p: Point) -> bool {
    p.x.is_finite() && p.y.is_finite()
}

/// A laid-out component, moved so its top-left corner is the origin.
struct Placed {
    boxes: Vec<(usize, NodeBox)>,
    routes: Vec<((usize, usize), Route)>,
    width: f64,
    height: f64,
}

/// One level's members by index: their keys, (width, height, header) boxes and area groups,
/// and the member pairs to connect with the room their labels need.
struct LevelInput<'a> {
    keys: Vec<&'a NodeKey>,
    boxes: Vec<(f64, f64, f64)>,
    groups: Vec<Option<u32>>,
    edges: Vec<(usize, usize, Option<LabelSize>)>,
}

/// `place_component` left to right, and also top to bottom when `may_turn` and the first comes
/// out too wide; whichever is closer to the packing aspect wins, left to right on a tie.
fn place_turning(
    engine: &dyn LayoutEngine,
    level: &LevelInput,
    members: &[usize],
    may_turn: bool,
    config: &LayoutConfig,
) -> Result<Placed, LayoutError> {
    let wide = place_component(engine, Flow::LeftRight, level, members)?;
    if !may_turn || wide.height <= 0.0 || wide.width / wide.height <= config.turn_aspect {
        return Ok(wide);
    }
    let tall = place_component(engine, Flow::TopBottom, level, members)?;
    let off = |p: &Placed| {
        if p.height > 0.0 { ((p.width / p.height) / config.pack_aspect).ln().abs() } else { f64::INFINITY }
    };
    Ok(if off(&tall) < off(&wide) { tall } else { wide })
}

fn place_component(
    engine: &dyn LayoutEngine,
    flow: Flow,
    level: &LevelInput,
    members: &[usize],
) -> Result<Placed, LayoutError> {
    let LevelInput { keys, boxes, groups, edges } = level;
    let local: BTreeMap<usize, usize> = members.iter().enumerate().map(|(l, g)| (*g, l)).collect();
    let nodes = members
        .iter()
        .map(|&g| EngineNode { key: keys[g].to_string(), width: boxes[g].0, height: boxes[g].1, group: groups[g] })
        .collect();
    let mine: Vec<(usize, usize, Option<LabelSize>)> =
        edges.iter().copied().filter(|(a, _, _)| local.contains_key(a)).collect();
    let input = EngineInput {
        flow,
        nodes,
        edges: mine.iter().map(|&(a, b, label)| EngineEdge { from: local[&a], to: local[&b], label }).collect(),
    };
    let output = engine.place(&input)?;
    if output.centres.len() != members.len() {
        return Err(LayoutError::EngineShape { what: "centres", expected: members.len(), got: output.centres.len() });
    }
    if output.routes.len() != mine.len() {
        return Err(LayoutError::EngineShape { what: "routes", expected: mine.len(), got: output.routes.len() });
    }
    let placed: Vec<NodeBox> = members
        .iter()
        .zip(&output.centres)
        .map(|(&g, &centre)| NodeBox { centre, width: boxes[g].0, height: boxes[g].1, header: boxes[g].2 })
        .collect();
    let corners =
        placed.iter().flat_map(|b| [Point { x: b.left(), y: b.top() }, Point { x: b.right(), y: b.bottom() }]);
    let route_points = output.routes.iter().flat_map(|r| r.points.iter().copied().chain(r.label));
    let points: Vec<Point> = corners.chain(route_points).collect();
    if !points.iter().all(|p| finite(*p)) {
        return Err(LayoutError::NonFinite);
    }
    let Some(bounds) = Bounds::of_points(points) else {
        return Ok(Placed { boxes: Vec::new(), routes: Vec::new(), width: 0.0, height: 0.0 });
    };
    let (dx, dy) = (-bounds.min_x, -bounds.min_y);
    Ok(Placed {
        boxes: members.iter().zip(placed).map(|(&g, b)| (g, b.moved(dx, dy))).collect(),
        routes: mine.into_iter().zip(output.routes).map(|((a, b, _), r)| ((a, b), r.moved(dx, dy))).collect(),
        width: bounds.width(),
        height: bounds.height(),
    })
}

/// Lays out one level whose members have the given (width, height, header) boxes.
fn draw_level(
    level: &LevelSpec,
    may_turn: bool,
    boxes: &BTreeMap<NodeKey, (f64, f64, f64)>,
    groups: &BTreeMap<&str, u32>,
    config: &LayoutConfig,
    engine: &dyn LayoutEngine,
) -> Result<LevelDrawing, LayoutError> {
    let keys: Vec<&NodeKey> = level.members.keys().collect();
    let index: BTreeMap<&NodeKey, usize> = keys.iter().enumerate().map(|(i, k)| (*k, i)).collect();
    let mut edges = Vec::with_capacity(level.pairs.len());
    for ((from, to), label) in &level.pairs {
        let endpoint = |k: &NodeKey| index.get(k).copied().ok_or_else(|| LayoutError::UnknownEndpoint(k.clone()));
        edges.push((endpoint(from)?, endpoint(to)?, *label));
    }
    let sizes: Vec<(f64, f64, f64)> = keys
        .iter()
        .map(|k| boxes.get(*k).copied().ok_or_else(|| LayoutError::MissingLevel((*k).clone())))
        .collect::<Result<_, _>>()?;
    let member_groups: Vec<Option<u32>> =
        level.members.values().map(|m| m.area.as_deref().and_then(|a| groups.get(a).copied())).collect();

    let links: Vec<(usize, usize)> = edges.iter().map(|&(a, b, _)| (a, b)).collect();
    let input = LevelInput { keys, boxes: sizes, groups: member_groups, edges };
    let mut placed = components(input.keys.len(), &links)
        .iter()
        .map(|members| place_turning(engine, &input, members, may_turn, config))
        .collect::<Result<Vec<_>, _>>()?;
    // Tallest first keeps shelves even; the smallest member index breaks ties deterministically.
    let first = |p: &Placed| p.boxes.first().map(|(i, _)| *i);
    placed
        .sort_by(|a, b| b.height.total_cmp(&a.height).then(b.width.total_cmp(&a.width)).then(first(a).cmp(&first(b))));
    let footprints: Vec<(f64, f64)> = placed.iter().map(|p| (p.width, p.height)).collect();
    let packing = pack(&footprints, config.component_gap, config.pack_aspect);

    let keys = &input.keys;
    let mut out = LevelDrawing { width: packing.width, height: packing.height, ..LevelDrawing::default() };
    for (component, corner) in placed.into_iter().zip(packing.corners) {
        for (i, b) in component.boxes {
            out.boxes.insert(keys[i].clone(), b.moved(corner.x, corner.y));
        }
        for ((a, b), route) in component.routes {
            out.routes.insert((keys[a].clone(), keys[b].clone()), route.moved(corner.x, corner.y));
        }
    }
    Ok(out)
}

/// Lays out `level` and every container level inside it, deepest first. Returns the level's
/// drawing with its nested levels merged in, all relative to the level's top-left corner.
fn draw_nested(
    tree: &LayoutTree,
    level_key: Option<&NodeKey>,
    groups: &BTreeMap<&str, u32>,
    config: &LayoutConfig,
    engine: &dyn LayoutEngine,
    budget: usize,
) -> Result<LevelDrawing, LayoutError> {
    let level = tree.levels.get(&level_key.cloned()).ok_or_else(|| match level_key {
        Some(key) => LayoutError::MissingLevel(key.clone()),
        None => LayoutError::NoOutermostLevel,
    })?;
    let mut inner: BTreeMap<NodeKey, LevelDrawing> = BTreeMap::new();
    let mut boxes: BTreeMap<NodeKey, (f64, f64, f64)> = BTreeMap::new();
    for (key, spec) in &level.members {
        if !spec.container {
            boxes.insert(key.clone(), (spec.width, spec.height, 0.0));
            continue;
        }
        if budget == 0 {
            return Err(LayoutError::TooDeep(level_key.cloned()));
        }
        let drawn = draw_nested(tree, Some(key), groups, config, engine, budget - 1)?;
        let width = spec.width.max(drawn.width + 2.0 * config.container_padding);
        let height = spec.height + drawn.height + 2.0 * config.container_padding;
        boxes.insert(key.clone(), (width, height, spec.height));
        inner.insert(key.clone(), drawn);
    }
    let mut out = draw_level(level, level_key.is_some(), &boxes, groups, config, engine)?;
    for (key, drawn) in inner {
        let Some(container) = out.boxes.get(&key).copied() else {
            return Err(LayoutError::MissingLevel(key));
        };
        let dx = container.left() + (container.width - drawn.width) / 2.0;
        let dy = container.top() + container.header + config.container_padding;
        for (k, b) in drawn.boxes {
            out.boxes.insert(k, b.moved(dx, dy));
        }
        for (pair, route) in drawn.routes {
            out.routes.insert(pair, route.moved(dx, dy));
        }
    }
    Ok(out)
}

/// Lays out `tree`: a pure function of it, the config and the engine.
pub fn draw(tree: &LayoutTree, config: &LayoutConfig, engine: &dyn LayoutEngine) -> Result<Drawing, LayoutError> {
    if tree.levels.is_empty() {
        return Ok(Drawing::default());
    }
    let areas: BTreeSet<&str> =
        tree.levels.values().flat_map(|l| l.members.values()).filter_map(|m| m.area.as_deref()).collect();
    let groups: BTreeMap<&str, u32> = areas.into_iter().zip(0..).collect();
    let drawn = draw_nested(tree, None, &groups, config, engine, config.max_depth + FRAME_LEVELS)?;
    let (dx, dy) = (config.margin, config.margin);
    let nodes: BTreeMap<NodeKey, NodeBox> = drawn.boxes.into_iter().map(|(k, b)| (k, b.moved(dx, dy))).collect();
    let routes: BTreeMap<(NodeKey, NodeKey), Route> =
        drawn.routes.into_iter().map(|(pair, route)| (pair, route.moved(dx, dy))).collect();
    let bounds = if nodes.is_empty() {
        Bounds::default()
    } else {
        Bounds { min_x: dx, min_y: dy, max_x: dx + drawn.width, max_y: dy + drawn.height }
    };
    Ok(Drawing { nodes, routes, bounds })
}

/// The layout of a focus and the tree it was computed from.
struct Cached {
    tree: LayoutTree,
    drawing: Arc<Drawing>,
}

/// One drawing per focus, recomputed only when that focus's layout tree changes. Connections
/// share it, so every view of a focus draws a node in the same place. Entries of foci that no
/// longer exist stay until the server restarts; there is at most one per node.
pub struct Layout {
    config: LayoutConfig,
    engine: Arc<dyn LayoutEngine>,
    cache: BTreeMap<Option<Id>, Cached>,
}

impl Layout {
    pub fn new(config: LayoutConfig, engine: Arc<dyn LayoutEngine>) -> Result<Self, LayoutError> {
        config.validate()?;
        Ok(Self { config, engine, cache: BTreeMap::new() })
    }

    /// The drawing of `tree` under `focus`, from the cache when the tree is the one last drawn
    /// there. A failed layout leaves the cache as it was.
    pub fn drawing(&mut self, focus: Option<&Id>, tree: LayoutTree) -> Result<Arc<Drawing>, LayoutError> {
        let key = focus.cloned();
        if let Some(cached) = self.cache.get(&key)
            && cached.tree == tree
        {
            return Ok(cached.drawing.clone());
        }
        let drawing = Arc::new(draw(&tree, &self.config, self.engine.as_ref())?);
        self.cache.insert(key, Cached { tree, drawing: drawing.clone() });
        Ok(drawing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layered::LayeredEngine;

    fn key(raw: &str) -> NodeKey {
        NodeKey { parent: None, id: Id::new(raw).expect("valid id") }
    }

    /// A flat tree of `nodes` (name, area) and `edges` on the outermost level.
    fn flat(nodes: &[(&str, Option<&str>)], edges: &[(&str, &str)]) -> LayoutTree {
        let config = LayoutConfig::default();
        let mut tree = LayoutTree::default();
        tree.levels.insert(None, LevelSpec::default());
        for (name, area) in nodes {
            tree.add_member(None, &key(name), (name, "module"), *area, false, &config);
        }
        for (from, to) in edges {
            tree.add_pair(None, &key(from), &key(to), None);
        }
        tree
    }

    fn draw_default(tree: &LayoutTree) -> Drawing {
        let config = LayoutConfig::default();
        draw(tree, &config, &LayeredEngine::new(&config)).expect("layout")
    }

    fn overlap(a: &NodeBox, b: &NodeBox) -> bool {
        a.left() < b.right() && b.left() < a.right() && a.top() < b.bottom() && b.top() < a.bottom()
    }

    fn on_border(p: Point, b: &NodeBox) -> bool {
        const TOLERANCE: f64 = 0.5;
        let inside_x = p.x >= b.left() - TOLERANCE && p.x <= b.right() + TOLERANCE;
        let inside_y = p.y >= b.top() - TOLERANCE && p.y <= b.bottom() + TOLERANCE;
        let at_x = (p.x - b.left()).abs() <= TOLERANCE || (p.x - b.right()).abs() <= TOLERANCE;
        let at_y = (p.y - b.top()).abs() <= TOLERANCE || (p.y - b.bottom()).abs() <= TOLERANCE;
        inside_x && inside_y && (at_x || at_y)
    }

    fn named(prefix: &str, count: usize) -> Vec<String> {
        (0..count).map(|i| format!("{prefix}{i:02}")).collect()
    }

    struct Case {
        name: &'static str,
        tree: LayoutTree,
        acyclic: bool,
    }

    fn cases() -> Vec<Case> {
        let isolated = named("inv", 16);
        let isolated: Vec<(&str, Option<&str>)> = isolated.iter().map(|n| (n.as_str(), None)).collect();
        let chain = [("a", None), ("b", None), ("c", None), ("d", None)];
        vec![
            Case { name: "empty", tree: flat(&[], &[]), acyclic: true },
            Case { name: "single", tree: flat(&[("solo", None)], &[]), acyclic: true },
            Case {
                name: "long edges",
                tree: flat(&chain, &[("a", "b"), ("b", "c"), ("c", "d"), ("a", "d"), ("a", "c")]),
                acyclic: true,
            },
            Case {
                name: "cycle",
                tree: flat(&chain, &[("a", "b"), ("b", "c"), ("c", "a"), ("c", "d")]),
                acyclic: false,
            },
            Case {
                name: "self edge",
                tree: flat(&[("a", None), ("b", None)], &[("a", "a"), ("a", "b")]),
                acyclic: false,
            },
            Case {
                name: "components",
                tree: flat(
                    &[("a", None), ("b", None), ("c", None), ("d", None), ("e", None)],
                    &[("a", "b"), ("c", "d")],
                ),
                acyclic: true,
            },
            Case { name: "edgeless", tree: flat(&isolated, &[]), acyclic: true },
            Case {
                name: "areas",
                tree: flat(
                    &[("a", Some("x")), ("b", Some("y")), ("c", Some("x")), ("d", Some("y")), ("r", None)],
                    &[("r", "a"), ("r", "b"), ("r", "c"), ("r", "d")],
                ),
                acyclic: true,
            },
        ]
    }

    #[test]
    fn test_draw_geometry_invariants() {
        for case in cases() {
            let drawing = draw_default(&case.tree);
            let boxes: Vec<(&NodeKey, &NodeBox)> = drawing.nodes.iter().collect();
            assert_eq!(boxes.len(), case.tree.levels[&None].members.len(), "{}", case.name);
            for (i, (ka, a)) in boxes.iter().enumerate() {
                for (kb, b) in &boxes[i + 1..] {
                    assert!(!overlap(a, b), "{}: {ka} overlaps {kb}", case.name);
                }
                let bounds = drawing.bounds;
                assert!(
                    a.left() >= bounds.min_x - 0.5
                        && a.right() <= bounds.max_x + 0.5
                        && a.top() >= bounds.min_y - 0.5
                        && a.bottom() <= bounds.max_y + 0.5,
                    "{}: {ka} outside {bounds:?}",
                    case.name
                );
            }
            for ((from, to), route) in &drawing.routes {
                let (first, last) = (route.points.first().expect("start"), route.points.last().expect("end"));
                assert!(on_border(*first, &drawing.nodes[from]), "{}: {from}->{to} starts off the border", case.name);
                assert!(on_border(*last, &drawing.nodes[to]), "{}: {from}->{to} ends off the border", case.name);
                if case.acyclic {
                    assert!(drawing.nodes[from].centre.x < drawing.nodes[to].centre.x, "{}: {from}->{to}", case.name);
                }
            }
            let finite = drawing.nodes.values().all(|b| b.centre.x.is_finite() && b.centre.y.is_finite());
            assert!(finite && drawing.bounds.width().is_finite(), "{}", case.name);
        }
    }

    #[test]
    fn test_draw_is_deterministic() {
        for case in cases() {
            assert_eq!(draw_default(&case.tree), draw_default(&case.tree), "{}", case.name);
        }
    }

    #[test]
    fn test_draw_empty_has_zero_bounds() {
        assert_eq!(draw_default(&flat(&[], &[])).bounds, Bounds::default());
        assert_eq!(draw_default(&LayoutTree::default()), Drawing::default());
    }

    #[test]
    fn test_draw_self_edge_loops_on_its_node() {
        let drawing = draw_default(&flat(&[("a", None)], &[("a", "a")]));
        let route = &drawing.routes[&(key("a"), key("a"))];
        assert!(route.points.len() >= 4, "{route:?}");
    }

    #[test]
    fn test_draw_packs_components_near_the_aspect() {
        let config = LayoutConfig::default();
        for count in [2, 5, 16, 40] {
            let names = named("n", count);
            let nodes: Vec<(&str, Option<&str>)> = names.iter().map(|n| (n.as_str(), None)).collect();
            let bounds = draw_default(&flat(&nodes, &[])).bounds;
            let aspect = bounds.width() / bounds.height();
            if count >= 5 {
                assert!(
                    aspect <= config.pack_aspect * 2.0 && aspect >= config.pack_aspect / 2.0,
                    "{count} nodes packed at {aspect}"
                );
            }
        }
    }

    #[test]
    fn test_draw_nests_containers_inside_their_box() {
        let config = LayoutConfig::default();
        let mut tree = flat(&[("outer", None), ("other", None)], &[("outer", "other")]);
        tree.add_member(None, &key("outer"), ("outer", "service"), None, true, &config);
        let inner = |raw: &str| NodeKey { parent: Some(Id::new("outer").expect("id")), id: Id::new(raw).expect("id") };
        for raw in ["x", "y", "z"] {
            tree.add_member(Some(&key("outer")), &inner(raw), (raw, "module"), None, false, &config);
        }
        tree.add_pair(Some(&key("outer")), &inner("x"), &inner("y"), None);
        let drawing = draw_default(&tree);
        let outer = drawing.nodes[&key("outer")];
        assert!(outer.header > 0.0);
        for raw in ["x", "y", "z"] {
            let b = drawing.nodes[&inner(raw)];
            assert!(b.left() >= outer.left() && b.right() <= outer.right(), "{raw}");
            assert!(b.top() >= outer.top() + outer.header && b.bottom() <= outer.bottom(), "{raw}");
        }
        assert!(!overlap(&outer, &drawing.nodes[&key("other")]));
    }

    #[test]
    fn test_layout_caches_until_the_tree_changes() {
        let config = LayoutConfig::default();
        let mut layout = Layout::new(config.clone(), Arc::new(LayeredEngine::new(&config))).expect("layout");
        let tree = flat(&[("a", None), ("b", None)], &[("a", "b")]);
        let first = layout.drawing(None, tree.clone()).expect("draw");
        assert!(Arc::ptr_eq(&first, &layout.drawing(None, tree).expect("draw")));
        let grown = flat(&[("a", None), ("b", None), ("c", None)], &[("a", "b")]);
        assert!(!Arc::ptr_eq(&first, &layout.drawing(None, grown).expect("draw")));
    }

    #[test]
    fn test_layout_new_rejects_bad_config() {
        let base = LayoutConfig::default();
        let cases = [
            (LayoutConfig { name_char_width: 0.0, ..base.clone() }, LayoutError::NotPositive("name_char_width")),
            (LayoutConfig { pack_aspect: f64::NAN, ..base.clone() }, LayoutError::NotPositive("pack_aspect")),
            (LayoutConfig { node_gap: -1.0, ..base.clone() }, LayoutError::Negative("node_gap")),
            (LayoutConfig { margin: f64::INFINITY, ..base.clone() }, LayoutError::Negative("margin")),
            (LayoutConfig { max_node_width: 50.0, ..base.clone() }, LayoutError::WidthRange),
            (LayoutConfig { max_name_lines: 0, ..base.clone() }, LayoutError::Zero("max_name_lines")),
            (LayoutConfig { max_depth: 0, ..base.clone() }, LayoutError::Zero("max_depth")),
        ];
        for (config, expected) in cases {
            let engine = Arc::new(LayeredEngine::new(&base));
            assert_eq!(Layout::new(config, engine).err(), Some(expected));
        }
    }

    #[test]
    fn test_name_lines_wrap_and_cut() {
        let config = LayoutConfig::default();
        let capacity = config.name_line_capacity();
        let long_word = "x".repeat(capacity + 3);
        let cases: Vec<(&str, String, Vec<String>)> = vec![
            ("short", "Twitch".into(), vec!["Twitch".into()]),
            ("empty", String::new(), vec![String::new()]),
            (
                "two words",
                "Chat and platform connectors host".into(),
                vec!["Chat and platform".into(), "connectors host".into()],
            ),
            ("hard split", long_word.clone(), vec!["x".repeat(capacity), "xxx".into()]),
        ];
        for (name, input, expected) in cases {
            assert_eq!(name_lines(&input, &config), expected, "{name}");
        }
        let cut = name_lines(&"word ".repeat(30), &config);
        assert_eq!(cut.len(), config.max_name_lines);
        assert!(cut.last().expect("line").ends_with(ELLIPSIS));
        assert!(cut.iter().all(|l| l.chars().count() <= capacity));
    }

    #[test]
    fn test_measure_clamps_width_and_grows_height() {
        let config = LayoutConfig::default();
        let wrapped = "Shared common libraries and things";
        let widest = name_lines(wrapped, &config).iter().map(|l| l.chars().count()).max().expect("line");
        let cases = [
            ("a", 1, config.min_node_width),
            (wrapped, 2, widest as f64 * config.name_char_width + 2.0 * config.padding_x),
        ];
        for (name, lines, width) in cases {
            let (w, h) = measure(name, "module", &config);
            assert_eq!(w, width, "{name}");
            assert!(w <= config.max_node_width, "{name}");
            let expected = 2.0 * config.padding_y + lines as f64 * config.name_line_height + config.kind_line_height;
            assert_eq!(h, expected, "{name}");
        }
    }

    #[test]
    fn test_pack_handles_empty_and_single() {
        assert_eq!(pack(&[], 10.0, 1.6), Packing::default());
        let single = Packing { corners: vec![Point { x: 0.0, y: 0.0 }], width: 30.0, height: 20.0 };
        assert_eq!(pack(&[(30.0, 20.0)], 10.0, 1.6), single);
    }
}
