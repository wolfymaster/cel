# Where compositionality fails: two disjoint layers over the woofx3 model,
# each clean against db-only on its own, whose merge breaks db-only.
#
#   layer A (edges): adds db-models writes db-store-system. db-models
#                    sits inside svc-db, so this is allowed.
#   layer B (nodes): moves db-models under svc-api. db-models has no
#                    edge into a store in the base, so this is allowed too.
#
# Merged, the new edge starts in svc-api and db-only flags it. The two layers
# touch different elements, so canvas-core's merge reports no conflict, and
# Model::validate finds nothing wrong either. Each law is a concrete fact
# proved by `{==}`, that is, by the checker evaluating the rule.
import Base
import ./graph.bend as G
import ./model.bend as M
import ./rules.bend as R
import ./layers.bend as L

# An edge index past every edge of the export.
def new_edge() -> U32:
  100000

def layer_a() -> List<&2, List<&2, L.Ch>>:
  [[L.Put{G.E{new_edge(), M.kind.writes(), M.id.db_models(), M.id.db_store_system()}}]]

def move.one(n: G.Node, +i: U32, +p: U32) -> G.Node:
  match n:
    case G.N{+id, k, q, a}:
      G.N{id, k, Bool.pick(U32, U32.is_eq(id, i), p, q), a}

# Layer B as its result: the base nodes with node i under parent p.
def move(ns: List<&2, G.Node>, +i: U32, +p: U32) -> List<&2, G.Node>:
  match ns:
    case Nil{}:
      Nil{}
    case h <> t:
      move.one(h, i, p) <> move(t, i, p)

def nodes_b() -> List<&2, G.Node>:
  move(M.nodes(), M.id.db_models(), M.id.svc_api())

law base_clean:
  {R.db_only(M.nodes(), R.hops(M.nodes(), M.edges())) == Nil{} : List<&2, G.Viol>}

def base_clean():
  {==}

law a_alone_clean:
  {R.db_only(M.nodes(), R.hops(M.nodes(), L.merge(layer_a(), M.edges()))) == Nil{} : List<&2, G.Viol>}

def a_alone_clean():
  {==}

law b_alone_clean:
  {R.db_only(nodes_b(), R.hops(nodes_b(), M.edges())) == Nil{} : List<&2, G.Viol>}

def b_alone_clean():
  {==}

law merged_breaks:
  {R.db_only(nodes_b(), R.hops(nodes_b(), L.merge(layer_a(), M.edges()))) == [G.V{1, new_edge()}] : List<&2, G.Viol>}

def merged_breaks():
  {==}
