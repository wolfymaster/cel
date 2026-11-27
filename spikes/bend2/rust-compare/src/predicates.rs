//! The rule pack as plain functions over the canvas-core `Model`.

use std::collections::{BTreeMap, BTreeSet};

use canvas_core::Model;

use crate::{
    AREA_STORAGE, EDGE_CALLS, EDGE_DEPENDS, EDGE_PUBLISHES, EDGE_WRITES, Hit, KIND_SERVICE, KIND_STORE, Rule,
    SVC_BUNDLED_MODULE, SVC_DB, SVC_NATS, area_of,
};

struct Tree<'a> {
    model: &'a Model,
    parent: BTreeMap<&'a str, &'a str>,
}

impl<'a> Tree<'a> {
    fn new(model: &'a Model) -> Self {
        let parent =
            model.nodes.values().filter_map(|n| n.parent_id.as_ref().map(|p| (n.id.as_str(), p.as_str()))).collect();
        Self { model, parent }
    }

    /// `id` and its ancestors, nearest first. Stops at a repeat, so a cycle cannot loop it.
    fn chain(&self, id: &'a str) -> Vec<&'a str> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        let mut cur = Some(id);
        while let Some(c) = cur {
            if !seen.insert(c) {
                break;
            }
            out.push(c);
            cur = self.parent.get(c).copied();
        }
        out
    }

    fn kind(&self, id: &str) -> Option<&'a str> {
        self.model.nodes.values().find(|n| n.id.as_str() == id).map(|n| n.kind.as_str())
    }

    fn under(&self, id: &'a str, ancestor: &str) -> bool {
        self.chain(id).contains(&ancestor)
    }

    /// The topmost service containing `id`, `id` included.
    fn owner(&self, id: &'a str) -> Option<&'a str> {
        self.chain(id).into_iter().rfind(|c| self.kind(c) == Some(KIND_SERVICE))
    }
}

pub fn check(model: &Model, max_children: u32) -> Vec<Hit> {
    let tree = Tree::new(model);
    let mut hits = Vec::new();
    let edge = |rule, id: &str| Hit::Edge(rule, id.to_owned());

    for e in model.edges.values() {
        let (src, dst, kind) = (e.from.as_str(), e.to.as_str(), e.kind.as_str());
        let target = model.nodes.values().find(|n| n.id.as_str() == dst);
        let into_db = target.is_some_and(|t| t.kind.as_str() == KIND_STORE && area_of(t) == Some(AREA_STORAGE));
        if into_db && tree.owner(src) != Some(SVC_DB) {
            hits.push(edge(Rule::DbOnly, e.id.as_str()));
        }
        let from_module = tree.under(src, SVC_BUNDLED_MODULE);
        if from_module && (kind == EDGE_PUBLISHES || tree.under(dst, SVC_NATS)) {
            hits.push(edge(Rule::ModulesRequest, e.id.as_str()));
        }
        if kind == EDGE_CALLS
            && let (Some(a), Some(b)) = (tree.owner(src), tree.owner(dst))
            && a != b
            && b != SVC_DB
        {
            hits.push(edge(Rule::BusCloudevents, e.id.as_str()));
        }
    }

    let writes: Vec<_> = model
        .edges
        .values()
        .filter(|e| e.kind.as_str() == EDGE_WRITES && tree.kind(e.to.as_str()) == Some(KIND_STORE))
        .map(|e| (e.id.as_str(), e.to.as_str(), tree.owner(e.from.as_str())))
        .collect();
    for (id, store, owner) in &writes {
        if writes.iter().any(|(_, s, o)| s == store && o != owner) {
            hits.push(edge(Rule::SingleWriter, id));
        }
    }

    let mut children: BTreeMap<&str, u32> = BTreeMap::new();
    for parent in tree.parent.values() {
        *children.entry(parent).or_default() += 1;
    }
    for n in model.nodes.values() {
        let id = n.id.as_str();
        if n.kind.as_str() == KIND_SERVICE && area_of(n).is_none() {
            hits.push(Hit::Node(Rule::ServiceHasArea, id.to_owned()));
        }
        if children.get(id).copied().unwrap_or(0) > max_children {
            hits.push(Hit::Node(Rule::MaxChildren, id.to_owned()));
        }
        let climbs_back = tree.parent.get(id).is_some_and(|p| tree.chain(p).contains(&id));
        if climbs_back {
            hits.push(Hit::Node(Rule::ContainmentAcyclic, id.to_owned()));
        }
    }

    let mut deps: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for e in model.edges.values().filter(|e| e.kind.as_str() == EDGE_DEPENDS) {
        if let (Some(a), Some(b)) = (tree.owner(e.from.as_str()), tree.owner(e.to.as_str()))
            && a != b
        {
            deps.entry(a).or_default().insert(b);
        }
    }
    for &start in deps.keys() {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<&str> = deps[start].iter().copied().collect();
        while let Some(cur) = stack.pop() {
            if cur == start {
                hits.push(Hit::Node(Rule::ServiceDependsAcyclic, start.to_owned()));
                break;
            }
            if seen.insert(cur) {
                stack.extend(deps.get(cur).into_iter().flatten().copied());
            }
        }
    }
    hits
}
