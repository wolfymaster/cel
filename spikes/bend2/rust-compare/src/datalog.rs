//! The rule pack as Datalog. Ids are interned to `u32` because crepe relations must be `Copy`.
//! crepe has no aggregates, so max-children is counted in Rust after the fixpoint.

use std::collections::BTreeMap;

use canvas_core::Model;
use crepe::crepe;

use crate::{
    AREA_STORAGE, EDGE_CALLS, EDGE_DEPENDS, EDGE_PUBLISHES, EDGE_WRITES, Hit, KIND_SERVICE, KIND_STORE, Rule,
    SVC_BUNDLED_MODULE, SVC_DB, SVC_NATS, area_of,
};

/// Interned symbols the rules name. Node ids, kinds and areas share one symbol table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Tag {
    Service,
    Store,
    Calls,
    Depends,
    Publishes,
    Writes,
    Storage,
    SvcDb,
    SvcNats,
    Bundled,
}

crepe! {
    @input
    struct NodeKind(u32, u32);
    @input
    struct Parent(u32, u32);
    @input
    struct NodeArea(u32, u32);
    @input
    struct EdgeRel(u32, u32, u32, u32);
    @input
    struct Is(Tag, u32);

    // Anc(a, x): a contains x, x included.
    struct Anc(u32, u32);
    Anc(x, x) <- NodeKind(x, _);
    Anc(a, x) <- Parent(x, p), Anc(a, p);

    struct ProperAnc(u32, u32);
    ProperAnc(p, x) <- Parent(x, p);
    ProperAnc(a, x) <- Parent(x, p), ProperAnc(a, p);

    struct SvcAbove(u32, u32);
    SvcAbove(a, x) <- Anc(a, x), NodeKind(a, k), Is(Tag::Service, k);
    struct NotTop(u32, u32);
    NotTop(a, x) <- SvcAbove(a, x), SvcAbove(b, x), (a != b), Anc(b, a);
    struct Owner(u32, u32);
    Owner(x, a) <- SvcAbove(a, x), !NotTop(a, x);
    struct InDb(u32);
    InDb(x) <- Owner(x, o), Is(Tag::SvcDb, o);
    struct HasArea(u32);
    HasArea(n) <- NodeArea(n, _);

    @output
    struct EdgeHit(Rule, u32);
    @output
    struct NodeHit(Rule, u32);

    EdgeHit(Rule::DbOnly, e) <-
        EdgeRel(e, _, s, d), NodeKind(d, k), Is(Tag::Store, k),
        NodeArea(d, ar), Is(Tag::Storage, ar), !InDb(s);

    EdgeHit(Rule::ModulesRequest, e) <-
        EdgeRel(e, k, s, _), Is(Tag::Publishes, k), Is(Tag::Bundled, b), Anc(b, s);
    EdgeHit(Rule::ModulesRequest, e) <-
        EdgeRel(e, _, s, d), Is(Tag::Bundled, b), Anc(b, s), Is(Tag::SvcNats, n), Anc(n, d);

    EdgeHit(Rule::BusCloudevents, e) <-
        EdgeRel(e, k, s, d), Is(Tag::Calls, k), Owner(s, a), Owner(d, b), (a != b), !Is(Tag::SvcDb, b);

    NodeHit(Rule::ServiceHasArea, n) <- NodeKind(n, k), Is(Tag::Service, k), !HasArea(n);

    // crepe needs a repeated variable spelled as a guard: Rel(x, y), (x == y), not Rel(x, x).
    // A writer without an owning service is a distinct writer too, as in the other two versions.
    struct Write(u32, u32, u32);
    Write(e, d, o) <- EdgeRel(e, k, s, d), Is(Tag::Writes, k), NodeKind(d, dk), Is(Tag::Store, dk), Owner(s, o);
    struct Owned(u32);
    Owned(x) <- Owner(x, _);
    Write(e, d, u32::MAX) <- EdgeRel(e, k, s, d), Is(Tag::Writes, k), NodeKind(d, dk), Is(Tag::Store, dk), !Owned(s);
    EdgeHit(Rule::SingleWriter, e) <- Write(e, d, a), Write(_, d, b), (a != b);

    NodeHit(Rule::ContainmentAcyclic, x) <- ProperAnc(x, y), (x == y);

    struct SvcDep(u32, u32);
    SvcDep(a, b) <- EdgeRel(_, k, s, d), Is(Tag::Depends, k), Owner(s, a), Owner(d, b), (a != b);
    struct Reach(u32, u32);
    Reach(a, b) <- SvcDep(a, b);
    Reach(a, c) <- SvcDep(a, b), Reach(b, c);
    NodeHit(Rule::ServiceDependsAcyclic, a) <- Reach(a, b), (a == b);
}

#[derive(Default)]
struct Symbols {
    ids: BTreeMap<String, u32>,
    names: Vec<String>,
}

impl Symbols {
    fn of(&mut self, name: &str) -> u32 {
        if let Some(&ix) = self.ids.get(name) {
            return ix;
        }
        // check() asserts the model fits, so the cast cannot truncate.
        let ix = self.names.len() as u32;
        self.ids.insert(name.to_owned(), ix);
        self.names.push(name.to_owned());
        ix
    }

    fn name(&self, ix: u32) -> &str {
        &self.names[ix as usize]
    }
}

pub fn check(model: &Model, max_children: u32) -> Vec<Hit> {
    assert!(model.nodes.len() + model.edges.len() < (u32::MAX / 4) as usize, "model too large to intern");
    // Node ids and kinds can collide as text ("store" could be both), so they get prefixes.
    let mut sym = Symbols::default();
    let mut rt = Crepe::new();
    let node = |s: &mut Symbols, id: &str| s.of(&format!("n:{id}"));
    let kind = |s: &mut Symbols, k: &str| s.of(&format!("k:{k}"));
    for n in model.nodes.values() {
        let id = node(&mut sym, n.id.as_str());
        let k = kind(&mut sym, n.kind.as_str());
        rt.extend([NodeKind(id, k)]);
        if let Some(p) = &n.parent_id {
            let p = node(&mut sym, p.as_str());
            rt.extend([Parent(id, p)]);
        }
        if let Some(a) = area_of(n) {
            let a = sym.of(&format!("a:{a}"));
            rt.extend([NodeArea(id, a)]);
        }
    }
    for e in model.edges.values() {
        let row = EdgeRel(
            sym.of(&format!("e:{}", e.id)),
            kind(&mut sym, e.kind.as_str()),
            node(&mut sym, e.from.as_str()),
            node(&mut sym, e.to.as_str()),
        );
        rt.extend([row]);
    }
    let tags = [
        (Tag::Service, format!("k:{KIND_SERVICE}")),
        (Tag::Store, format!("k:{KIND_STORE}")),
        (Tag::Calls, format!("k:{EDGE_CALLS}")),
        (Tag::Depends, format!("k:{EDGE_DEPENDS}")),
        (Tag::Publishes, format!("k:{EDGE_PUBLISHES}")),
        (Tag::Writes, format!("k:{EDGE_WRITES}")),
        (Tag::Storage, format!("a:{AREA_STORAGE}")),
        (Tag::SvcDb, format!("n:{SVC_DB}")),
        (Tag::SvcNats, format!("n:{SVC_NATS}")),
        (Tag::Bundled, format!("n:{SVC_BUNDLED_MODULE}")),
    ];
    for (tag, name) in tags {
        rt.extend([Is(tag, sym.of(&name))]);
    }

    let (edge_hits, node_hits) = rt.run();
    let strip = |text: &str, prefix: &str| text.strip_prefix(prefix).unwrap_or(text).to_owned();
    let mut hits: Vec<Hit> =
        edge_hits.into_iter().map(|EdgeHit(r, e)| Hit::Edge(r, strip(sym.name(e), "e:"))).collect();
    hits.extend(node_hits.into_iter().map(|NodeHit(r, n)| Hit::Node(r, strip(sym.name(n), "n:"))));

    let mut children: BTreeMap<&str, u32> = BTreeMap::new();
    for p in model.nodes.values().filter_map(|n| n.parent_id.as_ref()) {
        *children.entry(p.as_str()).or_default() += 1;
    }
    hits.extend(
        children
            .into_iter()
            .filter(|&(_, c)| c > max_children)
            .map(|(id, _)| Hit::Node(Rule::MaxChildren, id.to_owned())),
    );
    hits
}
