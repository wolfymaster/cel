"""Export a .canvas/ model, run rules.bend with Bend, print violations as JSON.

usage: python3 run.py <path/to/.canvas> <work-dir> [rule,rule,...]

The optional list keeps only those rules (by name) in the report.

The Bend command defaults to `bend` on PATH; set BEND="bun /path/to/bend2/main.ts"
on a CPU without AVX2, where the release binary dies with SIGILL.
Exit code: 0 when there are no violations, 1 when there are, 2 on any failure.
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

HERE = Path(__file__).resolve().parent
# A rule pack that loops must not hang `canvas check`.
BEND_TIMEOUT_S = 120


class RunError(Exception):
    pass


def run_bend(work: Path) -> tuple[str, float]:
    cmd = shlex.split(os.environ.get("BEND", "bend")) + ["rules.bend"]
    env = dict(os.environ, BEND_NO_TELEMETRY="1")
    started = time.monotonic()
    try:
        done = subprocess.run(cmd, cwd=work, env=env, capture_output=True, text=True, timeout=BEND_TIMEOUT_S)
    except (OSError, subprocess.TimeoutExpired) as err:
        raise RunError(f"bend did not run: {err}") from err
    elapsed = time.monotonic() - started
    if done.returncode != 0:
        # Bend prints one error at a time, as text: the def name and a source excerpt.
        raise RunError(f"bend exited {done.returncode}:\n{done.stdout}{done.stderr}")
    return done.stdout, elapsed


def parse(stdout: str, index: dict, rules: dict[int, dict]) -> list[dict]:
    lines = stdout.splitlines()
    if "BEGIN" not in lines or "END" not in lines:
        raise RunError(f"bend output has no BEGIN/END frame:\n{stdout}")
    body = lines[lines.index("BEGIN") + 1 : lines.index("END")]
    found = []
    for line in body:
        if not line.strip():
            continue
        code_text, elem_text = line.split()
        rule = rules.get(int(code_text))
        if rule is None:
            raise RunError(f"bend reported unknown rule code {code_text}")
        table = index["nodes"] if rule["subject"] == "node" else index["edges"]
        elem = int(elem_text)
        if elem >= len(table):
            raise RunError(f"rule {rule['rule']} flagged {rule['subject']} {elem}, which does not exist")
        inv = rule["invariant_id"]
        severity = rule.get("severity") or (index["invariants"].get(inv) or {}).get("severity")
        if severity is None:
            raise RunError(f"rule {rule['rule']} has no severity and invariant {inv} has none either")
        found.append(
            {
                "invariant_id": inv if inv is not None else f"rule:{rule['rule']}",
                "rule": rule["rule"],
                "severity": severity,
                "element_refs": [f"{rule['subject']}:{table[elem]}"],
                "message": rule["message"],
            }
        )
    return sorted(found, key=lambda v: (v["invariant_id"], v["element_refs"]))


def main() -> int:
    if len(sys.argv) not in (3, 4):
        print(__doc__, file=sys.stderr)
        return 2
    canvas, work = Path(sys.argv[1]), Path(sys.argv[2])
    only = set(sys.argv[3].split(",")) if len(sys.argv) == 4 else None
    try:
        export.export(canvas, work)
        for name in ("graph.bend", "rules.bend"):
            shutil.copyfile(HERE / name, work / name)
        rules = {r["code"]: r for r in json.loads((HERE / "rules.json").read_text())}
        unknown = (only or set()) - {r["rule"] for r in rules.values()}
        if unknown:
            raise RunError(f"unknown rules: {sorted(unknown)}")
        index = json.loads((work / "model.index.json").read_text())
        stdout, elapsed = run_bend(work)
        violations = [v for v in parse(stdout, index, rules) if only is None or v["rule"] in only]
    except (export.ExportError, RunError, OSError, ValueError) as err:
        print(f"run: {err}", file=sys.stderr)
        return 2
    print(json.dumps(violations, indent=2))
    print(f"bend: {elapsed:.2f}s, {len(index['nodes'])} nodes, {len(index['edges'])} edges", file=sys.stderr)
    return 1 if violations else 0


if __name__ == "__main__":
    sys.exit(main())
