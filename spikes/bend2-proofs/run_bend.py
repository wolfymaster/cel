"""Export a .canvas/ model, generate rules.bend from the spec, run it, print violations as JSON.

usage: python3 run_bend.py <rules.json> <path/to/.canvas> <work-dir> [--plant-bug]

BEND is the Bend command (default `bend`); on a CPU without AVX2 use
BEND="bun /path/to/bend2/main.ts". Exit code: 0 with no violations, 1 with
some, 2 on any failure. The output shape matches engine/src/main.rs.
"""

import json
import os
import shlex
import shutil
import subprocess
import sys
import time
from pathlib import Path

import export
import gen_bend

HERE = Path(__file__).resolve().parent
# A rule pack that loops must not hang a check.
BEND_TIMEOUT_S = 300


class RunError(Exception):
    pass


def run(spec_path: Path, canvas: Path, work: Path, plant: bool) -> tuple[list[dict], float]:
    rules = gen_bend.load_spec(spec_path)
    export.export(canvas, work)
    shutil.copyfile(HERE / "graph.bend", work / "graph.bend")
    (work / "rules.bend").write_text(gen_bend.generate(rules, plant))
    cmd = shlex.split(os.environ.get("BEND", "bend")) + ["rules.bend"]
    started = time.monotonic()
    try:
        done = subprocess.run(
            cmd, cwd=work, env=dict(os.environ, BEND_NO_TELEMETRY="1"), capture_output=True, text=True,
            timeout=BEND_TIMEOUT_S,
        )
    except (OSError, subprocess.TimeoutExpired) as err:
        raise RunError(f"bend did not run: {err}") from err
    elapsed = time.monotonic() - started
    if done.returncode != 0:
        raise RunError(f"bend exited {done.returncode}:\n{done.stdout}{done.stderr}")
    lines = done.stdout.splitlines()
    if "BEGIN" not in lines or "END" not in lines:
        raise RunError(f"bend output has no BEGIN/END frame:\n{done.stdout}")
    index = json.loads((work / "model.index.json").read_text())
    by_code = {r["code"]: r for r in rules}
    found = []
    for line in lines[lines.index("BEGIN") + 1 : lines.index("END")]:
        if not line.strip():
            continue
        code_text, elem_text = line.split()
        rule = by_code.get(int(code_text))
        elem = int(elem_text)
        if rule is None or elem >= len(index["edges"]):
            raise RunError(f"bend reported an unknown rule or edge: {line!r}")
        found.append({"rule": rule["name"], "invariant": rule["invariant"], "element": f"edge:{index['edges'][elem]}"})
    return sorted(found, key=lambda v: (v["rule"], v["invariant"], v["element"])), elapsed


def main() -> int:
    args = sys.argv[1:]
    plant = "--plant-bug" in args
    args = [a for a in args if a != "--plant-bug"]
    if len(args) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    try:
        violations, elapsed = run(Path(args[0]), Path(args[1]), Path(args[2]), plant)
    except (gen_bend.SpecError, export.ExportError, RunError, OSError, ValueError, KeyError) as err:
        print(f"run_bend: {err}", file=sys.stderr)
        return 2
    print(json.dumps(violations, indent=2))
    print(f"bend: {elapsed:.2f}s", file=sys.stderr)
    return 1 if violations else 0


if __name__ == "__main__":
    sys.exit(main())
