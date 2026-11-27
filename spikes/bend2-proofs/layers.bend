# canvas-core's layer merge, restricted to edges, as Bend data.
#
# A model's edges are a list with one entry per edge id (the BTreeMap in
# canvas-core). A layer is a list of changes with one entry per id (its Diff);
# a change is Put (ChangeKind Added or Modified, `after` = the new edge) or
# Del (Removed). `merge` applies the layers in slice order, each change
# replacing or removing the entry with its id, so the last layer to touch an
# id wins, exactly like compose followed by materialize.
import Base
import ./graph.bend as G

type Ch is Data:
  Put{e: G.Edge}
  Del{id: U32}

def eid(e: G.Edge) -> U32:
  match e:
    case G.E{id, k, s, d}:
      id

def drop.put(h: G.Edge, r: List<&2, G.Edge>, same: Bool) -> List<&2, G.Edge>:
  match same:
    case True{}:
      r
    case False{}:
      h <> r

# The edges without the one whose id is i.
def drop(+i: U32, xs: List<&2, G.Edge>) -> List<&2, G.Edge>:
  match xs:
    case Nil{}:
      Nil{}
    case +h <> t:
      drop.put(h, drop(i, t), U32.is_eq(eid(h), i))

def apply1(c: Ch, xs: List<&2, G.Edge>) -> List<&2, G.Edge>:
  match c:
    case Put{+e}:
      e <> drop(eid(e), xs)
    case Del{i}:
      drop(i, xs)

def apply(cs: List<&2, Ch>, xs: List<&2, G.Edge>) -> List<&2, G.Edge>:
  match cs:
    case Nil{}:
      xs
    case c <> t:
      apply(t, apply1(c, xs))

def merge(ls: List<&2, List<&2, Ch>>, xs: List<&2, G.Edge>) -> List<&2, G.Edge>:
  match ls:
    case Nil{}:
      xs
    case l <> t:
      merge(t, apply(l, xs))
