"""Run the Rust engine and the generated Bend rules on each model; fail on any disagreement.

usage: python3 differential.py <rules.json> <work-dir> <canvas-dir>... [--plant-rust] [--plant-bend]

RULE_SPEC is the built Rust binary (engine/, `cargo build --release`). Exit 0
when both engines agree on every model, 1 on a disagreement, 2 on a failure.
"""

import json
import os
import subprocess
import sys
import time
from pathlib import Path

import run_bend


def rust(spec: Path, canvas: Path, plant: bool) -> tuple[list[dict], float]:
    binary = os.environ.get("RULE_SPEC")
    if not binary:
        raise RuntimeError("set RULE_SPEC to the built rule-spec binary")
    cmd = [binary, str(spec), str(canvas)] + (["--plant-bug"] if plant else [])
    started = time.monotonic()
    done = subprocess.run(cmd, capture_output=True, text=True, timeout=60)
    elapsed = time.monotonic() - started
    if done.returncode not in (0, 1):
        raise RuntimeError(f"rule-spec exited {done.returncode}: {done.stderr}")
    return json.loads(done.stdout), elapsed


def key(v: dict) -> tuple[str, str, str]:
    return (v["rule"], v["invariant"], v["element"])


def main() -> int:
    args = sys.argv[1:]
    plant_rust, plant_bend = "--plant-rust" in args, "--plant-bend" in args
    args = [a for a in args if a not in ("--plant-rust", "--plant-bend")]
    if len(args) < 3:
        print(__doc__, file=sys.stderr)
        return 2
    spec, work, canvases = Path(args[0]), Path(args[1]), [Path(a) for a in args[2:]]
    disagreed = False
    for i, canvas in enumerate(canvases):
        try:
            r, rt = rust(spec, canvas, plant_rust)
            b, bt = run_bend.run(spec, canvas, work / f"m{i}", plant_bend)
        except (RuntimeError, run_bend.RunError, OSError, ValueError, KeyError) as err:
            print(f"differential: {canvas}: {err}", file=sys.stderr)
            return 2
        only_r = sorted(set(map(key, r)) - set(map(key, b)))
        only_b = sorted(set(map(key, b)) - set(map(key, r)))
        verdict = "AGREE" if not (only_r or only_b) else "DISAGREE"
        print(f"{verdict} {canvas}: rust {len(r)} in {rt * 1000:.0f} ms wall, bend {len(b)} in {bt:.2f} s")
        for k in only_r:
            print(f"  only rust: {' '.join(k)}")
        for k in only_b:
            print(f"  only bend: {' '.join(k)}")
        disagreed |= verdict == "DISAGREE"
    return 1 if disagreed else 0


if __name__ == "__main__":
    sys.exit(main())
