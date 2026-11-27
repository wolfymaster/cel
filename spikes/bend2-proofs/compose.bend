# Is the db-only invariant compositional under layer merge?
#
# Proved here, for every node list, every base edge list and every list of
# layers that change edges only: if every base edge passes db-only and every
# edge a layer adds or modifies passes db-only against the same nodes, the
# merged edges all pass db-only. See ../README.md for why "every Put passes"
# is the same as "the layer applied alone to the base passes".
import Base
import ./graph.bend as G
import ./rules.bend as R
import ./layers.bend as L

def T(b: Bool) -> Data:
  match b:
    case True{}:
      Unit
    case False{}:
      Empty

def ok(+ns: List<&2, G.Node>, e: G.Edge) -> Bool:
  Bool.not(R.db_only.bad(ns, R.hop(ns, e)))

# Every edge passes db-only.
def All(+ns: List<&2, G.Node>, xs: List<&2, G.Edge>) -> Type:
  match xs:
    case Nil{}:
      Unit
    case +h <> t:
      T(ok(ns, h)) & All(ns, t)

# Every edge a layer puts passes db-only; removals always pass.
def ChOk(+ns: List<&2, G.Node>, c: L.Ch) -> Type:
  match c:
    case L.Put{e}:
      T(ok(ns, e))
    case L.Del{i}:
      Unit

def LayerOk(+ns: List<&2, G.Node>, cs: List<&2, L.Ch>) -> Type:
  match cs:
    case Nil{}:
      Unit
    case +h <> t:
      ChOk(ns, h) & LayerOk(ns, t)

def LayersOk(+ns: List<&2, G.Node>, ls: List<&2, List<&2, L.Ch>>) -> Type:
  match ls:
    case Nil{}:
      Unit
    case +h <> t:
      LayerOk(ns, h) & LayersOk(ns, t)

def drop_put_ok(
  +same: Bool, -ns: List<&2, G.Node>, -h: G.Edge, -r: List<&2, G.Edge>,
  ph: T(ok(ns, h)), pr: All(ns, r)
) -> All(ns, L.drop.put(h, r, same)):
  match same:
    case True{}:
      pr
    case False{}:
      (ph, pr)

law drop_ok:
  for +i: U32
  for +ns: List<&2, G.Node>
  for xs: List<&2, G.Edge>
  for p: All(ns, xs)
  All(ns, L.drop(i, xs))

def drop_ok(i, ns, xs, p):
  match xs:
    case Nil{}:
      Unit{}
    case +h <> +t:
      (ph, pt) = p
      drop_put_ok(U32.is_eq(L.eid(h), i), ns, h, L.drop(i, t), ph, drop_ok(i, ns, t, pt))

law apply1_ok:
  for +ns: List<&2, G.Node>
  for c: L.Ch
  for +xs: List<&2, G.Edge>
  for pc: ChOk(ns, c)
  for p: All(ns, xs)
  All(ns, L.apply1(c, xs))

def apply1_ok(ns, c, xs, pc, p):
  match c:
    case L.Put{+e}:
      (pc, drop_ok(L.eid(e), ns, xs, p))
    case L.Del{+i}:
      drop_ok(i, ns, xs, p)

law apply_ok:
  for +ns: List<&2, G.Node>
  for cs: List<&2, L.Ch>
  for +xs: List<&2, G.Edge>
  for pcs: LayerOk(ns, cs)
  for p: All(ns, xs)
  All(ns, L.apply(cs, xs))

def apply_ok(ns, cs, xs, pcs, p):
  match cs:
    case Nil{}:
      p
    case +c <> +t:
      (pc, pt) = pcs
      apply_ok(ns, t, L.apply1(c, xs), pt, apply1_ok(ns, c, xs, pc, p))

law merge_keeps_db_only:
  for +ns: List<&2, G.Node>
  for ls: List<&2, List<&2, L.Ch>>
  for +base: List<&2, G.Edge>
  for pls: LayersOk(ns, ls)
  for p: All(ns, base)
  All(ns, L.merge(ls, base))

def merge_keeps_db_only(ns, ls, base, pls, p):
  match ls:
    case Nil{}:
      p
    case +l <> +t:
      (pl, pt) = pls
      merge_keeps_db_only(ns, t, L.apply(l, base), pt, apply_ok(ns, l, base, pl, p))
