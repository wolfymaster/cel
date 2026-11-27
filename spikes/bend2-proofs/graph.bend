# The canvas graph as Bend data. Every field is an index assigned by export.py;
# 4294967295 (M.none) stands for "no parent" or "no area".
import Base

type Node is Data:
  N{id: U32, kind: U32, parent: U32, area: U32}

type Edge is Data:
  E{id: U32, kind: U32, src: U32, dst: U32}

# An edge with its endpoints resolved once: owner is the topmost service that
# contains the endpoint, dkind and darea describe the target node.
type Hop is Data:
  H{id: U32, kind: U32, src: U32, dst: U32, osrc: U32, odst: U32, dkind: U32, darea: U32}

# A rule code (see rules.json) and the index of the node or edge it flags.
type Viol is Data:
  V{rule: U32, elem: U32}
