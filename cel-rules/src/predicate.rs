//! The built-in engine: every rule spec kind as a plain function over the model.

use std::collections::{BTreeMap, BTreeSet};

use cel_core::{Clause, Conventions, EngineId, Id, Model, Node, Ref, RuleDef, RuleSpec};

use crate::engine::{Hit, RuleEngine};
use crate::error::Error;

/// The id rule files use to select this engine.
pub const PREDICATE_ENGINE: &str = "predicate";

// The vocabulary the fixed-meaning rule kinds are defined over.
pub(crate) const KIND_SERVICE: &str = "service";
const KIND_STORE: &str = "store";
const EDGE_WRITES: &str = "writes";
const EDGE_DEPENDS: &str = "depends";
const AREA_TAG_PREFIX: &str = "area:";

pub struct PredicateEngine {
    id: EngineId,
}

impl PredicateEngine {
    pub fn new() -> Result<Self, Error> {
        Ok(Self { id: EngineId::new(PREDICATE_ENGINE).map_err(Error::InvalidBuiltinName)? })
    }
}

impl RuleEngine for PredicateEngine {
    fn id(&self) -> &EngineId {
        &self.id
    }

    fn run(&self, model: &Model, conventions: &Conventions, rules: &[&RuleDef]) -> Result<Vec<Hit>, Error> {
        let tree = Tree { model };
        let mut hits = Vec::new();
        for rule in rules {
            let mut flag = |element: Ref| hits.push(Hit::on_element(rule.name().clone(), element));
            match rule.spec() {
                RuleSpec::EdgeFilter { when, unless } => edge_filter(&tree, when, unless, &mut flag),
                RuleSpec::ServiceHasArea {} => service_has_area(model, &mut flag),
                RuleSpec::SingleWriter {} => single_writer(&tree, &mut flag),
                RuleSpec::MaxChildren {} => max_children(model, conventions.max_children, &mut flag),
                RuleSpec::ContainmentAcyclic {} => containment_acyclic(&tree, &mut flag),
                RuleSpec::ServiceDependsAcyclic {} => service_depends_acyclic(&tree, &mut flag),
                RuleSpec::ForbidImports { .. }
                | RuleSpec::ForbidCrossImports { .. }
                | RuleSpec::ForbidStringLiterals { .. } => {
                    return Err(Error::UnsupportedSpec { engine: self.id.clone(), rule: rule.name().clone() });
                }
            }
        }
        Ok(hits)
    }
}

fn area_of(node: &Node) -> Option<&str> {
    node.tags.iter().find_map(|tag| tag.strip_prefix(AREA_TAG_PREFIX))
}

/// Containment queries over a model that may hold a parent cycle or a dangling parent, as a merge
/// result can: every walk stops at a repeat or a missing node.
struct Tree<'a> {
    model: &'a Model,
}

impl<'a> Tree<'a> {
    /// `id` and its ancestors, nearest first.
    fn chain(&self, id: &'a Id) -> Vec<&'a Id> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        let mut current = Some(id);
        while let Some(at) = current {
            if !seen.insert(at) {
                break;
            }
            out.push(at);
            current = self.model.nodes.get(at).and_then(|node| node.parent_id.as_ref());
        }
        out
    }

    fn under(&self, id: &'a Id, ancestor: &Id) -> bool {
        self.chain(id).contains(&ancestor)
    }

    /// The topmost service containing `id`, `id` included. Services nest, and the outermost one is
    /// the unit that owns the code.
    fn owner(&self, id: &'a Id) -> Option<&'a Id> {
        self.chain(id)
            .into_iter()
            .rfind(|at| self.model.nodes.get(*at).is_some_and(|n| n.kind.as_str() == KIND_SERVICE))
    }
}

fn clause_holds(tree: &Tree<'_>, clause: &Clause, edge: &cel_core::Edge) -> bool {
    let (src, dst) = (&edge.from, &edge.to);
    let target = tree.model.nodes.get(dst);
    let is = |want: &Option<String>, got: Option<&str>| want.as_deref().is_none_or(|w| got == Some(w));
    let owned_by = |want: &Option<Id>, endpoint: &Id| want.as_ref().is_none_or(|w| tree.owner(endpoint) == Some(w));
    let inside = |want: &Option<Id>, endpoint: &Id| want.as_ref().is_none_or(|w| tree.under(endpoint, w));
    is(&clause.edge_kind, Some(edge.kind.as_str()))
        && owned_by(&clause.src_owner, src)
        && owned_by(&clause.dst_owner, dst)
        && is(&clause.dst_kind, target.map(|t| t.kind.as_str()))
        && is(&clause.dst_area, target.and_then(area_of))
        && inside(&clause.src_under, src)
        && inside(&clause.dst_under, dst)
        && clause.cross_service.is_none_or(|want| {
            let crosses = matches!((tree.owner(src), tree.owner(dst)), (Some(a), Some(b)) if a != b);
            crosses == want
        })
}

fn edge_filter(tree: &Tree<'_>, when: &[Clause], unless: &[Clause], flag: &mut impl FnMut(Ref)) {
    for edge in tree.model.edges.values() {
        if when.iter().any(|c| clause_holds(tree, c, edge)) && !unless.iter().any(|c| clause_holds(tree, c, edge)) {
            flag(Ref::Edge(edge.id.clone()));
        }
    }
}

fn service_has_area(model: &Model, flag: &mut impl FnMut(Ref)) {
    for node in model.nodes.values().filter(|n| n.kind.as_str() == KIND_SERVICE && area_of(n).is_none()) {
        flag(Ref::Node(node.id.clone()));
    }
}

fn single_writer(tree: &Tree<'_>, flag: &mut impl FnMut(Ref)) {
    let writes: Vec<_> = tree
        .model
        .edges
        .values()
        .filter(|e| {
            e.kind.as_str() == EDGE_WRITES
                && tree.model.nodes.get(&e.to).is_some_and(|store| store.kind.as_str() == KIND_STORE)
        })
        .map(|e| (&e.id, &e.to, tree.owner(&e.from)))
        .collect();
    for (id, store, owner) in &writes {
        if writes.iter().any(|(_, other_store, other_owner)| other_store == store && other_owner != owner) {
            flag(Ref::Edge((*id).clone()));
        }
    }
}

fn max_children(model: &Model, max: u32, flag: &mut impl FnMut(Ref)) {
    let mut children: BTreeMap<&Id, u32> = BTreeMap::new();
    for parent in model.nodes.values().filter_map(|n| n.parent_id.as_ref()) {
        *children.entry(parent).or_default() += 1;
    }
    for (parent, count) in children {
        if count > max && model.nodes.contains_key(parent) {
            flag(Ref::Node(parent.clone()));
        }
    }
}

fn containment_acyclic(tree: &Tree<'_>, flag: &mut impl FnMut(Ref)) {
    for node in tree.model.nodes.values() {
        let climbs_back = node.parent_id.as_ref().is_some_and(|parent| tree.chain(parent).contains(&&node.id));
        if climbs_back {
            flag(Ref::Node(node.id.clone()));
        }
    }
}

fn service_depends_acyclic(tree: &Tree<'_>, flag: &mut impl FnMut(Ref)) {
    let mut deps: BTreeMap<&Id, BTreeSet<&Id>> = BTreeMap::new();
    for edge in tree.model.edges.values().filter(|e| e.kind.as_str() == EDGE_DEPENDS) {
        if let (Some(from), Some(to)) = (tree.owner(&edge.from), tree.owner(&edge.to))
            && from != to
        {
            deps.entry(from).or_default().insert(to);
        }
    }
    for (&start, direct) in &deps {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<&Id> = direct.iter().copied().collect();
        while let Some(current) = stack.pop() {
            if current == start {
                flag(Ref::Node(start.clone()));
                break;
            }
            if seen.insert(current) {
                stack.extend(deps.get(current).into_iter().flatten().copied());
            }
        }
    }
}
