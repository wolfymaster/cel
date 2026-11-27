# Architecture rules over the canvas graph exported by export.py.
# Each rule returns the violations it finds as G.V{code, element}; rules.json
# maps a code to its invariant, severity, subject kind (node or edge) and message.
import Base
import ./graph.bend as G
import ./model.bend as M

# ---- small helpers

def ne(a: U32, b: U32) -> Bool:
  Bool.not(U32.is_eq(a, b))

# `a || rest()` that skips rest when a already holds.
def or.lazy(hit: Bool, rest: Unit -> Bool) -> Bool:
  match hit:
    case False{}:
      rest(Unit{})
    case True{}:
      True{}

def has(xs: List<&2, U32>, +x: U32) -> Bool:
  match xs:
    case Nil{}:
      False{}
    case +h <> t:
      or.lazy(U32.is_eq(h, x), u => has(t, x))

def node.id(n: G.Node) -> U32:
  match n:
    case G.N{id, k, p, a}:
      id

def node.kind(n: G.Node) -> U32:
  match n:
    case G.N{id, k, p, a}:
      k

def node.parent(n: G.Node) -> U32:
  match n:
    case G.N{id, k, p, a}:
      p

def node.area(n: G.Node) -> U32:
  match n:
    case G.N{id, k, p, a}:
      a

def node.get.if(h: G.Node, rest: Unit -> G.Node, hit: Bool) -> G.Node:
  match hit:
    case False{}:
      rest(Unit{})
    case True{}:
      h

# Linear lookup; a missing index answers a node whose every field is M.none.
def node.get(ns: List<&2, G.Node>, +i: U32) -> G.Node:
  match ns:
    case Nil{}:
      G.N{M.none(), M.none(), M.none(), M.none()}
    case +h <> t:
      node.get.if(h, u => node.get(t, i), U32.is_eq(node.id(h), i))

# The topmost node of kind service that contains i (i included), or acc.
def owner(fuel: Nat, +ns: List<&2, G.Node>, +i: U32, +acc: U32) -> U32:
  match fuel:
    case 0n:
      acc
    case 1n+f:
      +n = node.get(ns, i)
      +next = Bool.pick(U32, U32.is_eq(node.kind(n), M.kind.service()), i, acc)
      owner(f, ns, node.parent(n), next)

# Whether anc contains i (i included).
def under(fuel: Nat, +ns: List<&2, G.Node>, +i: U32, +anc: U32) -> Bool:
  match fuel:
    case 0n:
      False{}
    case 1n+f:
      or.lazy(U32.is_eq(i, anc), u => under(f, ns, node.parent(node.get(ns, i)), anc))

def hop(+ns: List<&2, G.Node>, e: G.Edge) -> G.Hop:
  match e:
    case G.E{id, k, +s, +d}:
      +dn = node.get(ns, d)
      os = owner(M.depth(), ns, s, M.none())
      od = owner(M.depth(), ns, d, M.none())
      G.H{id, k, s, d, os, od, node.kind(dn), node.area(dn)}

def hops(+ns: List<&2, G.Node>, es: List<&2, G.Edge>) -> List<&2, G.Hop>:
  match es:
    case Nil{}:
      Nil{}
    case h <> t:
      hop(ns, h) <> hops(ns, t)

def hop.id(h: G.Hop) -> U32:
  match h:
    case G.H{id, k, s, d, os, od, dk, da}:
      id

def flag.put(+code: U32, id: U32, r: List<&2, G.Viol>, hit: Bool) -> List<&2, G.Viol>:
  match hit:
    case False{}:
      r
    case True{}:
      G.V{code, id} <> r

# Flags every element x with f(ctx, x); id names the flagged element.
def flag(
  ~C: Data, ~A: Data, ~f: @+c: C -> A -> Bool, ~id: A -> U32, +code: U32, +ctx: C, xs: List<&2, A>
) -> List<&2, G.Viol>:
  match xs:
    case Nil{}:
      Nil{}
    case +h <> t:
      flag.put(code, id(h), flag(~C, ~A, ~f, ~id, code, ctx, t), f(ctx, h))

# ---- inv-db-only: only the db proxy touches data stores.
# An edge into a store of area storage must start inside svc-db.
def db_only.bad(+ns: List<&2, G.Node>, h: G.Hop) -> Bool:
  match h:
    case G.H{id, k, s, d, os, od, dk, da}:
      U32.is_eq(dk, M.kind.store()) && U32.is_eq(da, M.area.storage()) && ne(os, M.id.svc_db())

def db_only(+ns: List<&2, G.Node>, hs: List<&2, G.Hop>) -> List<&2, G.Viol>:
  flag(~List<&2, G.Node>, ~G.Hop, ~db_only.bad, ~hop.id, 1, ns, hs)

# ---- inv-modules-request: module code never drives the engine.
# Nothing inside svc-bundled-module publishes, or reaches into svc-nats.
def modules_request.bad(+ns: List<&2, G.Node>, h: G.Hop) -> Bool:
  match h:
    case G.H{id, +k, +s, +d, os, od, dk, da}:
      inside = under(M.depth(), ns, s, M.id.svc_bundled_module())
      reach = U32.is_eq(k, M.kind.publishes()) || under(M.depth(), ns, d, M.id.svc_nats())
      inside && reach

def modules_request(+ns: List<&2, G.Node>, hs: List<&2, G.Hop>) -> List<&2, G.Viol>:
  flag(~List<&2, G.Node>, ~G.Hop, ~modules_request.bad, ~hop.id, 2, ns, hs)

# ---- inv-bus-cloudevents: services talk over the bus.
# A calls edge between two different services is flagged unless it targets
# svc-db, whose generated gRPC clients inv-db-only sanctions.
def bus.bad(+ns: List<&2, G.Node>, h: G.Hop) -> Bool:
  match h:
    case G.H{id, +k, s, d, +os, +od, dk, da}:
      cross = ne(os, M.none()) && ne(od, M.none()) && ne(os, od)
      U32.is_eq(k, M.kind.calls()) && cross && ne(od, M.id.svc_db())

def bus(+ns: List<&2, G.Node>, hs: List<&2, G.Hop>) -> List<&2, G.Viol>:
  flag(~List<&2, G.Node>, ~G.Hop, ~bus.bad, ~hop.id, 3, ns, hs)

# ---- every service has an owning area.
def service_area.bad(+ns: List<&2, G.Node>, n: G.Node) -> Bool:
  match n:
    case G.N{id, k, p, a}:
      U32.is_eq(k, M.kind.service()) && U32.is_eq(a, M.none())

def service_area(+ns: List<&2, G.Node>) -> List<&2, G.Viol>:
  flag(~List<&2, G.Node>, ~G.Node, ~service_area.bad, ~node.id, 4, ns, ns)

# ---- rule A2: a store is written by one service only.
# A writes edge is flagged when another writes edge into the same store
# starts in a different service.
def writer.clash(all: List<&2, G.Hop>, +k: U32, +d: U32, +os: U32) -> Bool:
  match all:
    case Nil{}:
      False{}
    case G.H{id2, +k2, s2, +d2, +os2, od2, dk2, da2} <> t:
      hit = U32.is_eq(k2, M.kind.writes()) && U32.is_eq(d2, d) && ne(os2, os)
      or.lazy(hit, u => writer.clash(t, k, d, os))

def single_writer.bad(+all: List<&2, G.Hop>, h: G.Hop) -> Bool:
  match h:
    case G.H{id, +k, s, +d, +os, od, +dk, da}:
      is_write = U32.is_eq(k, M.kind.writes()) && U32.is_eq(dk, M.kind.store())
      is_write && writer.clash(all, k, d, os)

def single_writer(+hs: List<&2, G.Hop>) -> List<&2, G.Viol>:
  flag(~List<&2, G.Hop>, ~G.Hop, ~single_writer.bad, ~hop.id, 5, hs, hs)

# ---- conventions.max_children.
def children(ns: List<&2, G.Node>, +i: U32) -> U32:
  match ns:
    case Nil{}:
      0
    case +h <> t:
      (Bool.to_u32(U32.is_eq(node.parent(h), i)) + children(t, i) : U32)

def max_children.bad(+ns: List<&2, G.Node>, n: G.Node) -> Bool:
  (children(ns, node.id(n)) > M.max_children() : U32)

def max_children(+ns: List<&2, G.Node>) -> List<&2, G.Viol>:
  flag(~List<&2, G.Node>, ~G.Node, ~max_children.bad, ~node.id, 6, ns, ns)

# ---- containment is acyclic: walking up from a node never returns to it.
def climbs_to(fuel: Nat, +ns: List<&2, G.Node>, +start: U32, +cur: U32) -> Bool:
  match fuel:
    case 0n:
      False{}
    case 1n+f:
      +p = node.parent(node.get(ns, cur))
      stop = U32.is_eq(p, M.none())
      or.lazy(U32.is_eq(p, start), u => Bool.and(Bool.not(stop), climbs_to(f, ns, start, p)))

def contain_cycle.bad(+ns: List<&2, G.Node>, n: G.Node) -> Bool:
  +id = node.id(n)
  climbs_to(M.count(), ns, id, id)

def contain_cycle(+ns: List<&2, G.Node>) -> List<&2, G.Viol>:
  flag(~List<&2, G.Node>, ~G.Node, ~contain_cycle.bad, ~node.id, 7, ns, ns)

# ---- depends between services is acyclic.
# Service-level depends pairs, then a fixed number of frontier expansions.
def svc_dep(h: G.Hop) -> Bool:
  match h:
    case G.H{id, +k, s, d, +os, +od, dk, da}:
      U32.is_eq(k, M.kind.depends()) && ne(os, M.none()) && ne(od, M.none()) && ne(os, od)

def flag.pick(x: U32, r: List<&2, U32>, hit: Bool) -> List<&2, U32>:
  match hit:
    case False{}:
      r
    case True{}:
      x <> r

def step(pairs: List<&2, G.Hop>, +set: List<&2, U32>) -> List<&2, U32>:
  match pairs:
    case Nil{}:
      Nil{}
    case G.H{id, k, s, d, +os, +od, dk, da} <> t:
      flag.pick(od, step(t, set), has(set, os))

def closure(fuel: Nat, +pairs: List<&2, G.Hop>, +set: List<&2, U32>) -> List<&2, U32>:
  match fuel:
    case 0n:
      set
    case 1n+f:
      closure(f, pairs, List.append(&2, U32, set, step(pairs, set)))

# Service-level paths are at most svc_count long, so that many expansions reach every successor.
def dep_cycle.svc(+pairs: List<&2, G.Hop>, +id: U32, is_svc: Bool) -> Bool:
  match is_svc:
    case False{}:
      False{}
    case True{}:
      has(closure(M.svc_count(), pairs, step(pairs, [id])), id)

def dep_cycle.bad(+pairs: List<&2, G.Hop>, n: G.Node) -> Bool:
  match n:
    case G.N{+id, k, p, a}:
      dep_cycle.svc(pairs, id, U32.is_eq(k, M.kind.service()))

def dep_cycle(+ns: List<&2, G.Node>, hs: List<&2, G.Hop>) -> List<&2, G.Viol>:
  +pairs = List.filter(~G.Hop, ~svc_dep, hs)
  flag(~List<&2, G.Hop>, ~G.Node, ~dep_cycle.bad, ~node.id, 8, pairs, ns)

# ---- the whole pack

def violations(+ns: List<&2, G.Node>, +hs: List<&2, G.Hop>) -> List<&2, G.Viol>:
  a = List.append(&2, G.Viol, db_only(ns, hs), modules_request(ns, hs))
  b = List.append(&2, G.Viol, bus(ns, hs), service_area(ns))
  c = List.append(&2, G.Viol, single_writer(hs), max_children(ns))
  d = List.append(&2, G.Viol, contain_cycle(ns), dep_cycle(ns, hs))
  List.append(&2, G.Viol, List.append(&2, G.Viol, a, b), List.append(&2, G.Viol, c, d))

def show(vs: List<&2, G.Viol>) -> String:
  match vs:
    case Nil{}:
      ""
    case G.V{r, e} <> t:
      U32.show(r) ++ " " ++ U32.show(e) ++ "\n" ++ show(t)

def main() -> IO(Unit):
  do IO<Unit>:
    +ns : List<&2, G.Node> = M.nodes()
    hs : List<&2, G.Hop> = hops(ns, M.edges())
    IO.print("BEGIN\n" ++ show(violations(ns, hs)) ++ "END")
