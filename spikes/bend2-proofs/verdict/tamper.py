"""Write wrong versions of a BendTT translation, to see the Lean kernel reject what bend2 never saw.

usage: python3 tamper.py <sound.bendtt> <out-dir>
Make the input with `bend sound.bend -o sound.bendtt`; run each output with the kernel binary.
"""

import sys
from pathlib import Path

PROOF_BODY = (
    "!-x4 = (rules_3a_flag.qvvvv_1 +U32.lit1 +x0 x2); (put__nil +(rules_3a_db__only.bad +x0 x1) +U32.lit1"
    " -(rules_3a_hop.id x1) -x4 -(AllOk +x0 x2) x3 λx5 => (db__only__sound +x0 x2 x5))"
)
TAMPERS = {
    # The statement says every hop is bad; the proof is unchanged.
    "wrong-statement": ("(T (Bool.not (rules_3a_db__only.bad +x0 x1)))", "(T (rules_3a_db__only.bad +x0 x1))"),
    # The step case answers a unit pair instead of a proof.
    "wrong-proof": (PROOF_BODY, "(.Unit, ())"),
    # The induction hypothesis is applied to the whole list instead of its tail.
    "wrong-recursion-arg": ("(db__only__sound +x0 x2 x5)", "(db__only__sound +x0 ((.Con, (x1, (x2, ())))) x5)"),
}


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    text = Path(sys.argv[1]).read_text()
    out = Path(sys.argv[2])
    for name, (old, new) in TAMPERS.items():
        if old not in text:
            print(f"tamper: {name}: pattern not found; was the translation made from sound.bend?", file=sys.stderr)
            return 1
        (out / f"{name}.bendtt").write_text(text.replace(old, new, 1))
    # A def that proves Empty by calling itself.
    (out / "wrong-loop.bendtt").write_text(text + "\nboom : Empty =\n  boom\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
