# Two kinds of law about rules.bend.
#
# 1. A law about the rule itself, for every graph: when db_only reports no
#    violation, every hop satisfies the predicate. This is what a test cannot
#    give: it holds for all inputs, not the ones a test picked.
# 2. A law about this model: db_only finds nothing in the exported graph.
#    Its proof is `{==}`, the checker evaluating the rule, so it says no more
#    than running the rule does; a broken model makes the check fail instead.
import Base
import ./graph.bend as G
import ./model.bend as M
import ./rules.bend as R

# T(b) is the truth of b as a type, so a computed check becomes a proof by conversion.
def T(b: Bool) -> Data:
  match b:
    case True{}:
      Unit
    case False{}:
      Empty

def disc(xs: List<&2, G.Viol>) -> Type:
  match xs:
    case Nil{}:
      Empty
    case h <> t:
      Unit

def refute(-c: U32, -i: U32, -r: List<&2, G.Viol>, p: {G.V{c, i} <> r == Nil{} : List<&2, G.Viol>}) -> Empty:
  %p : disc(_)
  Unit{}

# flag.put answering Nil means the element was not flagged and the rest is Nil
# too; k turns the second fact into whatever the caller proves about the rest.
def put_nil(
  +b: Bool, +code: U32, -id: U32, -r: List<&2, G.Viol>, -P: Type,
  p: {R.flag.put(code, id, r, b) == Nil{} : List<&2, G.Viol>},
  k: {r == Nil{} : List<&2, G.Viol>} -> P
) -> T(Bool.not(b)) & P:
  match b:
    case False{}:
      (Unit{}, k(p))
    case True{}:
      Empty.absurd(T(Bool.not(True{})) & P, refute(code, id, r, p))

# Every hop passes the db-only predicate.
def AllOk(+ns: List<&2, G.Node>, hs: List<&2, G.Hop>) -> Type:
  match hs:
    case Nil{}:
      Unit
    case +h <> t:
      T(Bool.not(R.db_only.bad(ns, h))) & AllOk(ns, t)

law db_only_sound:
  for +ns: List<&2, G.Node>
  for hs: List<&2, G.Hop>
  for p: {R.db_only(ns, hs) == Nil{} : List<&2, G.Viol>}
  AllOk(ns, hs)

def db_only_sound(ns, hs, p):
  match hs:
    case Nil{}:
      Unit{}
    case +h <> +t:
      -rest = R.flag(~List<&2, G.Node>, ~G.Hop, ~R.db_only.bad, ~R.hop.id, 1, ns, t)
      put_nil(R.db_only.bad(ns, h), 1, R.hop.id(h), rest, AllOk(ns, t), p, q => db_only_sound(ns, t, q))

law model_db_only:
  {R.db_only(M.nodes(), R.hops(M.nodes(), M.edges())) == Nil{} : List<&2, G.Viol>}

def model_db_only():
  {==}
