//! What one focus shows, worked out from a composed model.
//!
//! A focus shows its children; a child with children of its own is drawn as a container that
//! holds them, down to `max_depth` levels below the focus, and anything deeper stays collapsed
//! inside its nearest drawn ancestor. Below the top level the focus itself is drawn as a frame
//! around everything, with its context outside: the nodes beyond the focus that its descendants
//! have edges to, each at the granularity of a sibling of the focus or of one of its ancestors.
//!
//! An edge is drawn on the lowest level that holds both of its ends, between the two members of
//! that level that contain them. Edges between nodes in different containers therefore meet the
//! container borders, one aggregated edge per pair of members, instead of being routed to the
//! inner nodes: with a component's dozens of cross edges, inner-to-inner routes through other
//! containers make the hairball this view exists to avoid. The drawn edge's tooltip and count
//! keep what was folded into it. Context edges end on the frame the same way.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use cel_core::{Composed, Edge, Element, Id, Layer, Model, Node, Ref, adrs, compose, materialize};

use crate::layout::{LabelSize, LayoutConfig, LayoutTree, NodeKey, kind_label, measure_label};
use crate::render::{EDGE_ID_PREFIX, NODE_ID_PREFIX};

/// Everything drawable in one composition: the composed model plus the base value of every
/// element a layer removed, which is drawn as removed. Must match how `cel_app` builds the
/// diagrams the statuses come from.
#[derive(Clone, Debug, Default)]
pub struct World {
    pub nodes: BTreeMap<Id, Node>,
    pub edges: BTreeMap<Id, Edge>,
}

impl World {
    pub fn compose(base: &Model, layers: &[Layer]) -> World {
        let composed: Composed = compose(layers);
        let model = materialize(base, &composed);
        let mut world = World { nodes: model.nodes, edges: model.edges };
        for (reference, touched) in &composed.touched {
            if touched.value.is_some() {
                continue;
            }
            match (reference, base_element(base, reference)) {
                (Ref::Node(id), Some(Element::Node(node))) => {
                    world.nodes.insert(id.clone(), node);
                }
                (Ref::Edge(id), Some(Element::Edge(edge))) => {
                    world.edges.insert(id.clone(), edge);
                }
                _ => {}
            }
        }
        world
    }

    /// The nodes enclosing `id`, innermost first.
    pub fn ancestors(&self, id: &Id) -> Vec<Id> {
        self.chain(id).into_iter().skip(1).collect()
    }

    /// `id`, its parent, its parent's parent, ... Stops at a missing node, and after as many
    /// steps as there are nodes, so a containment cycle ends the walk.
    fn chain(&self, id: &Id) -> Vec<Id> {
        let mut chain = Vec::new();
        let mut cursor = Some(id);
        while let Some(current) = cursor.filter(|_| chain.len() <= self.nodes.len()) {
            let Some(node) = self.nodes.get(current) else {
                break;
            };
            chain.push(current.clone());
            cursor = node.parent_id.as_ref();
        }
        chain
    }
}

pub(crate) fn base_element(base: &Model, reference: &Ref) -> Option<Element> {
    match reference {
        Ref::Node(id) => base.nodes.get(id).cloned().map(Element::Node),
        Ref::Edge(id) => base.edges.get(id).cloned().map(Element::Edge),
        Ref::Machine(_) => None,
    }
}

/// How a member is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// A node with nothing drawn inside it.
    Leaf,
    /// A node drawn with its children inside.
    Container,
    /// The focus, drawn around everything it holds.
    Frame,
    /// A node outside the focus that the focus's descendants connect to.
    Context,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    pub role: Role,
    pub name: String,
    pub kind: String,
    pub child_count: usize,
    pub area: Option<String>,
    /// A superseded or rejected decision record: history, drawn faded.
    pub retired: bool,
    /// The level it is drawn on.
    pub level: Option<NodeKey>,
}

impl Member {
    pub fn is_container(&self) -> bool {
        matches!(self.role, Role::Container | Role::Frame)
    }
}

/// One focus as drawn from one composition.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scene {
    pub members: BTreeMap<NodeKey, Member>,
    /// Drawn member pairs, source first, with the ids of the edges folded into each.
    pub links: BTreeMap<(NodeKey, NodeKey), Vec<Id>>,
    /// The member of each node id. A node has one parent in a world, so it has one key.
    nodes: BTreeMap<Id, NodeKey>,
    /// The drawn pair each edge is folded into.
    edge_links: BTreeMap<Id, (NodeKey, NodeKey)>,
}

impl Scene {
    /// What a drawn edge shows beside its route: the label of a lone edge, or the count of
    /// several.
    pub fn link_label(&self, world: &World, ids: &[Id]) -> Option<String> {
        match ids {
            [one] => world.edges.get(one).map(|e| e.label.clone()).filter(|l| !l.is_empty()),
            [] => None,
            many => Some(many.len().to_string()),
        }
    }

    /// How `reference` is drawn in this scene, whether as a member, as outside context or folded
    /// into a link. Machines are never drawn.
    pub fn drawn(&self, reference: &Ref) -> Option<Drawn> {
        match reference {
            Ref::Node(id) => self.nodes.get(id).map(|key| Drawn::Node(key.clone())),
            Ref::Edge(id) => self.edge_links.get(id).map(|(a, b)| Drawn::Link(a.clone(), b.clone())),
            Ref::Machine(_) => None,
        }
    }

    /// The DOM id of the element that draws `drawn`: a node's own, or for a link the one the
    /// renderer gives it, which is the smallest id of the edges folded into it.
    pub fn dom_id(&self, drawn: &Drawn) -> Option<String> {
        match drawn {
            Drawn::Node(key) => Some(format!("{NODE_ID_PREFIX}{}", key.id)),
            Drawn::Link(from, to) => {
                let smallest = self.links.get(&(from.clone(), to.clone()))?.iter().min()?;
                Some(format!("{EDGE_ID_PREFIX}{smallest}"))
            }
        }
    }

    /// Adds this scene's members and pairs to `tree`, widening members already there.
    pub fn extend_tree(&self, world: &World, tree: &mut LayoutTree, config: &LayoutConfig) {
        for (key, member) in &self.members {
            let kind = kind_label(&member.kind, member.child_count);
            let label = (member.name.as_str(), kind.as_str());
            tree.add_member(member.level.as_ref(), key, label, member.area.as_deref(), member.is_container(), config);
        }
        for ((from, to), ids) in &self.links {
            if let Some(member) = self.members.get(from) {
                let label: Option<LabelSize> = self.link_label(world, ids).map(|l| measure_label(&l, config));
                tree.add_pair(member.level.as_ref(), from, to, label);
            }
        }
    }
}

/// What stands for an element in a scene.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Drawn {
    Node(NodeKey),
    /// A drawn edge between two members, source first.
    Link(NodeKey, NodeKey),
}

/// The ids of the nodes of a world under each parent, `None` for the top level.
pub type ChildIndex<'w> = BTreeMap<Option<&'w Id>, Vec<&'w Id>>;

fn child_index(world: &World) -> ChildIndex<'_> {
    let mut children: ChildIndex = BTreeMap::new();
    for node in world.nodes.values() {
        children.entry(node.parent_id.as_ref()).or_default().push(&node.id);
    }
    children
}

struct Builder<'w, 'i> {
    world: &'w World,
    children: &'i ChildIndex<'w>,
    max_depth: usize,
    retired: BTreeSet<Id>,
    scene: Scene,
}

impl<'w> Builder<'w, '_> {
    fn add(&mut self, id: &Id, parent: Option<&Id>, role: Role, level: Option<NodeKey>) -> NodeKey {
        let key = NodeKey { parent: parent.cloned(), id: id.clone() };
        if let Some(node) = self.world.nodes.get(id) {
            let child_count = self.children.get(&Some(id)).map_or(0, Vec::len);
            let member = Member {
                role,
                name: node.name.clone(),
                kind: node.kind.as_str().to_owned(),
                child_count,
                area: cel_app::area_of(node),
                retired: self.retired.contains(id),
                level,
            };
            self.scene.members.insert(key.clone(), member);
            self.scene.nodes.insert(id.clone(), key.clone());
        }
        key
    }

    /// Draws the children of `parent` on the level `level`, expanding those above `max_depth`.
    fn expand(&mut self, parent: Option<&'w Id>, level: Option<NodeKey>, depth: usize) {
        let index = self.children;
        for child in index.get(&parent).into_iter().flatten().copied() {
            let has_children = self.children.contains_key(&Some(child));
            let role = if has_children && depth < self.max_depth { Role::Container } else { Role::Leaf };
            let key = self.add(child, parent, role, level.clone());
            if role == Role::Container {
                self.expand(Some(child), Some(key), depth + 1);
            }
        }
    }
}

/// The drawn node standing for `id` and the levels above it, when `id` is inside `focus`: the
/// keys of its chain below the focus, outermost first, cut at `max_depth`.
fn inner_path(world: &World, id: &Id, focus: Option<&Id>, max_depth: usize) -> Option<Vec<NodeKey>> {
    let chain = world.chain(id);
    let below: Vec<&Id> = match focus {
        Some(focus) => {
            let at = chain.iter().position(|c| c == focus)?;
            chain[..at].iter().collect()
        }
        None => {
            let last = chain.last()?;
            if world.nodes.get(last).is_some_and(|n| n.parent_id.is_some()) {
                return None;
            }
            chain.iter().collect()
        }
    };
    let mut path: Vec<NodeKey> = Vec::new();
    for (depth, id) in below.iter().rev().enumerate() {
        if depth >= max_depth {
            break;
        }
        let parent = world.nodes.get(*id).and_then(|n| n.parent_id.clone());
        path.push(NodeKey { parent, id: (*id).clone() });
    }
    Some(path)
}

/// The context node standing for `id`, which is outside `focus`: the ancestor of `id` (or `id`)
/// whose parent is an ancestor of the focus. `None` when `id` encloses the focus.
fn context_of(world: &World, id: &Id, ancestors: &BTreeSet<Option<&Id>>, enclosing: &BTreeSet<&Id>) -> Option<Id> {
    let chain = world.chain(id);
    let found = chain.iter().find(|c| {
        let parent = world.nodes.get(*c).and_then(|n| n.parent_id.as_ref());
        ancestors.contains(&parent)
    })?;
    if enclosing.contains(found) { None } else { Some(found.clone()) }
}

/// What `focus` shows in `world`, at most `max_depth` levels deep. A focus missing from `world`
/// shows nothing.
pub fn scene(world: &World, focus: Option<&Id>, max_depth: usize) -> Scene {
    scene_with(world, &child_index(world), focus, max_depth)
}

/// `scene` with the world's child index already built, for drawing many foci of one world.
fn scene_with(world: &World, children: &ChildIndex<'_>, focus: Option<&Id>, max_depth: usize) -> Scene {
    let retired = adrs(&world.nodes, &world.edges)
        .into_values()
        .filter(|adr| adr.status.is_retired())
        .map(|adr| adr.id)
        .collect();
    let mut builder = Builder { world, children, max_depth, retired, scene: Scene::default() };
    let frame = match focus {
        Some(focus) => {
            let Some(node) = world.nodes.get(focus) else {
                return Scene::default();
            };
            Some(builder.add(focus, node.parent_id.as_ref(), Role::Frame, None))
        }
        None => None,
    };
    builder.expand(focus, frame.clone(), 1);

    let enclosing: Vec<Id> = focus.map(|f| world.chain(f)).unwrap_or_default();
    let enclosing_set: BTreeSet<&Id> = enclosing.iter().collect();
    let mut ancestors: BTreeSet<Option<&Id>> = enclosing.iter().skip(1).map(Some).collect();
    ancestors.insert(None);

    let mut links: BTreeMap<(NodeKey, NodeKey), Vec<Id>> = BTreeMap::new();
    let mut contexts: BTreeSet<Id> = BTreeSet::new();
    for edge in world.edges.values() {
        let from = inner_path(world, &edge.from, focus, max_depth);
        let to = inner_path(world, &edge.to, focus, max_depth);
        let pair = match (from, to, &frame) {
            (Some(a), Some(b), _) => {
                let shared = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
                match (a.get(shared), b.get(shared)) {
                    (Some(x), Some(y)) => (x.clone(), y.clone()),
                    _ => continue,
                }
            }
            (Some(_), None, Some(frame)) => {
                let Some(other) = context_of(world, &edge.to, &ancestors, &enclosing_set) else { continue };
                contexts.insert(other.clone());
                (frame.clone(), context_key(world, &other))
            }
            (None, Some(_), Some(frame)) => {
                let Some(other) = context_of(world, &edge.from, &ancestors, &enclosing_set) else { continue };
                contexts.insert(other.clone());
                (context_key(world, &other), frame.clone())
            }
            _ => continue,
        };
        links.entry(pair).or_default().push(edge.id.clone());
    }
    for id in &contexts {
        let parent = world.nodes.get(id).and_then(|n| n.parent_id.clone());
        builder.add(id, parent.as_ref(), Role::Context, None);
    }
    let mut scene = builder.scene;
    for (pair, ids) in &links {
        for id in ids {
            scene.edge_links.insert(id.clone(), pair.clone());
        }
    }
    scene.links = links;
    scene
}

/// Why an element has no view that shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unreachable {
    /// Absent from the composed view: a layer added it and a later active layer removed it again.
    NotInView,
    /// Its chain of containers leaves the world, or loops.
    ContainerMissing,
    /// No focus draws it: an edge into its own container or from a node to itself, or a machine.
    NotDrawn,
}

impl fmt::Display for Unreachable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Unreachable::NotInView => "not in the current view: a later layer removes it",
            Unreachable::ContainerMissing => "its container is missing from the model",
            Unreachable::NotDrawn => "the diagram does not draw it",
        })
    }
}

/// A focus that draws an element, and the DOM id it has there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NavTarget {
    pub focus: Option<Id>,
    pub dom_id: String,
}

/// Finds the lowest focus that draws each element asked for. Scenes are kept per focus, so
/// resolving thousands of elements builds each focus's scene once.
pub struct NavResolver<'w> {
    world: &'w World,
    max_depth: usize,
    children: ChildIndex<'w>,
    cache: BTreeMap<Option<Id>, Scene>,
}

impl<'w> NavResolver<'w> {
    pub fn new(world: &'w World, max_depth: usize) -> Self {
        Self { world, max_depth, children: child_index(world), cache: BTreeMap::new() }
    }

    /// The foci that might draw `reference`, lowest first, ending with the top level.
    fn candidates(&self, reference: &Ref) -> Result<Vec<Option<Id>>, Unreachable> {
        let (below, enclosing): (Vec<Id>, Vec<Id>) = match reference {
            Ref::Node(id) => {
                if !self.world.nodes.contains_key(id) {
                    return Err(Unreachable::NotInView);
                }
                (self.world.ancestors(id), vec![id.clone()])
            }
            Ref::Edge(id) => {
                let edge = self.world.edges.get(id).ok_or(Unreachable::NotInView)?;
                let (from, to) = (self.world.ancestors(&edge.from), self.world.ancestors(&edge.to));
                let shared: Vec<Id> = from.into_iter().filter(|a| to.contains(a)).collect();
                (shared, vec![edge.from.clone(), edge.to.clone()])
            }
            Ref::Machine(_) => return Err(Unreachable::NotDrawn),
        };
        for id in &enclosing {
            let chain = self.world.chain(id);
            let top = chain.last().and_then(|last| self.world.nodes.get(last));
            if chain.is_empty() || top.is_none_or(|node| node.parent_id.is_some()) {
                return Err(Unreachable::ContainerMissing);
            }
        }
        Ok(below.into_iter().map(Some).chain(std::iter::once(None)).collect())
    }

    /// The first focus, from the lowest up, whose scene draws `reference`.
    pub fn resolve(&mut self, reference: &Ref) -> Result<NavTarget, Unreachable> {
        for focus in self.candidates(reference)? {
            let (world, children, max_depth) = (self.world, &self.children, self.max_depth);
            let scene = self
                .cache
                .entry(focus.clone())
                .or_insert_with(|| scene_with(world, children, focus.as_ref(), max_depth));
            if let Some(dom_id) = scene.drawn(reference).and_then(|drawn| scene.dom_id(&drawn)) {
                return Ok(NavTarget { focus, dom_id });
            }
        }
        Err(Unreachable::NotDrawn)
    }
}

#[cfg(test)]
fn nav_target(world: &World, reference: &Ref, max_depth: usize) -> Result<NavTarget, Unreachable> {
    NavResolver::new(world, max_depth).resolve(reference)
}

fn context_key(world: &World, id: &Id) -> NodeKey {
    NodeKey { parent: world.nodes.get(id).and_then(|n| n.parent_id.clone()), id: id.clone() }
}

#[cfg(test)]
mod tests {
    use cel_core::Kind;

    use super::*;

    fn id(raw: &str) -> Id {
        Id::new(raw).expect("valid id")
    }

    fn key(parent: Option<&str>, raw: &str) -> NodeKey {
        NodeKey { parent: parent.map(id), id: id(raw) }
    }

    /// sys holds svc-a (m1, m2) and svc-b (m3, which holds deep); actor sits at the top.
    fn world(edges: &[(&str, &str, &str)]) -> World {
        let mut world = World::default();
        let nodes = [
            ("sys", None),
            ("svc-a", Some("sys")),
            ("svc-b", Some("sys")),
            ("m1", Some("svc-a")),
            ("m2", Some("svc-a")),
            ("m3", Some("svc-b")),
            ("deep", Some("m3")),
            ("actor", None),
        ];
        for (raw, parent) in nodes {
            let node = Node {
                id: id(raw),
                kind: Kind::new("module").expect("kind"),
                name: raw.to_owned(),
                parent_id: parent.map(id),
                tags: Vec::new(),
                contract: String::new(),
                code_refs: Vec::new(),
                notes: String::new(),
                props: std::collections::BTreeMap::new(),
            };
            world.nodes.insert(node.id.clone(), node);
        }
        for (raw, from, to) in edges {
            let edge = Edge {
                id: id(raw),
                from: id(from),
                to: id(to),
                kind: Kind::new("calls").expect("kind"),
                label: String::new(),
            };
            world.edges.insert(edge.id.clone(), edge);
        }
        world
    }

    fn roles(scene: &Scene) -> Vec<(String, Role)> {
        scene.members.iter().map(|(k, m)| (k.to_string(), m.role)).collect()
    }

    #[test]
    fn test_scene_expands_to_max_depth() {
        let w = world(&[]);
        type Case<'a> = (Option<&'a str>, usize, Vec<(&'a str, Role)>);
        let cases: Vec<Case> = vec![
            (None, 1, vec![("/actor", Role::Leaf), ("/sys", Role::Leaf)]),
            (
                None,
                2,
                vec![
                    ("/actor", Role::Leaf),
                    ("/sys", Role::Container),
                    ("sys/svc-a", Role::Leaf),
                    ("sys/svc-b", Role::Leaf),
                ],
            ),
            (
                Some("sys"),
                2,
                vec![
                    ("/sys", Role::Frame),
                    ("svc-a/m1", Role::Leaf),
                    ("svc-a/m2", Role::Leaf),
                    ("svc-b/m3", Role::Leaf),
                    ("sys/svc-a", Role::Container),
                    ("sys/svc-b", Role::Container),
                ],
            ),
            (Some("gone"), 2, vec![]),
        ];
        for (focus, depth, expected) in cases {
            let focus = focus.map(id);
            let got = roles(&scene(&w, focus.as_ref(), depth));
            let expected: Vec<(String, Role)> = expected.into_iter().map(|(k, r)| (k.to_owned(), r)).collect();
            assert_eq!(got, expected, "{focus:?} at depth {depth}");
        }
    }

    #[test]
    fn test_scene_lifts_and_aggregates_edges() {
        let w = world(&[
            ("e1", "m1", "deep"),
            ("e2", "m2", "m3"),
            ("e3", "m1", "m2"),
            ("e4", "svc-a", "m1"),
            ("e5", "m1", "m1"),
        ]);
        let s = scene(&w, Some(&id("sys")), 2);
        let links: Vec<(String, String, Vec<Id>)> =
            s.links.iter().map(|((a, b), ids)| (a.to_string(), b.to_string(), ids.clone())).collect();
        assert_eq!(
            links,
            vec![
                ("svc-a/m1".to_owned(), "svc-a/m2".to_owned(), vec![id("e3")]),
                ("sys/svc-a".to_owned(), "sys/svc-b".to_owned(), vec![id("e1"), id("e2")]),
            ],
            "cross-container edges meet at the containers; edges into an ancestor or to itself are dropped"
        );
        assert_eq!(s.link_label(&w, &[id("e1"), id("e2")]), Some("2".to_owned()));
    }

    #[test]
    fn test_scene_shows_context_on_both_sides() {
        let w = world(&[("in", "actor", "m1"), ("out", "m2", "m3"), ("up", "m1", "sys")]);
        let s = scene(&w, Some(&id("svc-a")), 2);
        let frame = key(Some("sys"), "svc-a");
        assert_eq!(s.members[&key(None, "actor")].role, Role::Context);
        assert_eq!(s.members[&key(Some("sys"), "svc-b")].role, Role::Context);
        let pairs: Vec<&(NodeKey, NodeKey)> = s.links.keys().collect();
        assert_eq!(pairs, vec![&(key(None, "actor"), frame.clone()), &(frame, key(Some("sys"), "svc-b"))]);
        assert!(scene(&w, None, 2).members.values().all(|m| m.role != Role::Context), "no context at the top");
    }

    #[test]
    fn test_world_keeps_removed_elements() {
        let mut base = Model::new();
        let w = world(&[("e1", "m1", "m2")]);
        base.nodes = w.nodes.clone();
        base.edges = w.edges.clone();
        let mut branch = base.clone();
        branch.edges.clear();
        branch.nodes.remove(&id("actor"));
        let layer = Layer { name: "rel".to_owned(), changes: cel_core::diff(&base, &branch) };
        let composed = World::compose(&base, &[layer]);
        assert!(composed.nodes.contains_key(&id("actor")) && composed.edges.contains_key(&id("e1")));
    }

    fn target(focus: Option<&str>, dom: &str) -> Result<NavTarget, Unreachable> {
        Ok(NavTarget { focus: focus.map(id), dom_id: dom.to_owned() })
    }

    fn model_of(world: &World) -> Model {
        let mut model = Model::new();
        model.nodes = world.nodes.clone();
        model.edges = world.edges.clone();
        model
    }

    #[test]
    fn test_nav_target_cases() {
        let w = world(&[
            ("e1", "m1", "deep"),
            ("e3", "m1", "m2"),
            ("e4", "svc-a", "m1"),
            ("e5", "m1", "m1"),
            ("e6", "actor", "sys"),
        ]);
        let mut orphaned = w.clone();
        orphaned.nodes.get_mut(&id("m2")).expect("m2").parent_id = Some(id("gone"));
        let moved = {
            let base = model_of(&w);
            let mut branch = base.clone();
            branch.nodes.get_mut(&id("m1")).expect("m1").parent_id = Some(id("svc-b"));
            let layer = Layer { name: "mv".to_owned(), changes: cel_core::diff(&base, &branch) };
            World::compose(&base, &[layer])
        };
        let removed = {
            let base = model_of(&w);
            let mut branch = base.clone();
            branch.nodes.remove(&id("m1"));
            let layer = Layer { name: "rm".to_owned(), changes: cel_core::diff(&base, &branch) };
            World::compose(&base, &[layer])
        };
        let node = |raw: &str| Ref::Node(id(raw));
        let edge = |raw: &str| Ref::Edge(id(raw));
        type Case<'a> = (&'a str, &'a World, Ref, usize, Result<NavTarget, Unreachable>);
        let cases: Vec<Case> = vec![
            ("top-level node", &w, node("actor"), 2, target(None, "n-actor")),
            ("nested node", &w, node("m1"), 2, target(Some("svc-a"), "n-m1")),
            ("deeper than the depth limit", &w, node("deep"), 1, target(Some("m3"), "n-deep")),
            ("removed node keeps its base parent", &removed, node("m1"), 2, target(Some("svc-a"), "n-m1")),
            ("moved node uses its new parent", &moved, node("m1"), 2, target(Some("svc-b"), "n-m1")),
            ("edge between siblings", &w, edge("e3"), 2, target(Some("svc-a"), "e-e3")),
            ("edge across containers", &w, edge("e1"), 2, target(Some("sys"), "e-e1")),
            ("edge between a top-level node and a container", &w, edge("e6"), 2, target(None, "e-e6")),
            ("edge into its own container", &w, edge("e4"), 2, Err(Unreachable::NotDrawn)),
            ("self edge", &w, edge("e5"), 2, Err(Unreachable::NotDrawn)),
            ("node absent from the view", &w, node("ghost"), 2, Err(Unreachable::NotInView)),
            ("edge absent from the view", &w, edge("ghost"), 2, Err(Unreachable::NotInView)),
            ("node under a missing container", &orphaned, node("m2"), 2, Err(Unreachable::ContainerMissing)),
            ("machine", &w, Ref::Machine(id("m1")), 2, Err(Unreachable::NotDrawn)),
        ];
        for (name, world, reference, depth, expected) in cases {
            assert_eq!(nav_target(world, &reference, depth), expected, "{name}");
        }
    }

    #[test]
    fn test_nav_resolver_builds_each_focus_once() {
        let w = world(&[]);
        let mut resolver = NavResolver::new(&w, 2);
        for raw in ["m1", "m2", "deep", "m3"] {
            resolver.resolve(&Ref::Node(id(raw))).expect("resolves");
        }
        let foci: Vec<Option<Id>> = resolver.cache.keys().cloned().collect();
        assert_eq!(foci, vec![Some(id("m3")), Some(id("svc-a")), Some(id("svc-b"))]);
    }

    #[test]
    fn test_scene_drawn_finds_members_context_and_links() {
        let w = world(&[("in", "actor", "m1")]);
        let s = scene(&w, Some(&id("svc-a")), 2);
        assert_eq!(s.drawn(&Ref::Node(id("actor"))), Some(Drawn::Node(key(None, "actor"))));
        assert_eq!(s.drawn(&Ref::Node(id("m1"))), Some(Drawn::Node(key(Some("svc-a"), "m1"))));
        assert_eq!(s.drawn(&Ref::Node(id("m3"))), None);
        let link = s.drawn(&Ref::Edge(id("in"))).expect("drawn");
        assert_eq!(s.dom_id(&link), Some("e-in".to_owned()));
    }
}
