"""Copy a .canvas/ directory and add three edges that break the rule pack.

usage: python3 inject.py <path/to/.canvas> <copy-dir>

The source is only read. The copy gets:
  spike-inject-1  scn-application writes db-store-system   (db-only, single-writer)
  spike-inject-2  mdl-fn-counter publishes svc-nats        (modules-request)
  spike-inject-3  svc-scenemanager depends svc-workflow    (service-depends-acyclic,
                  because svc-workflow already depends on svc-scenemanager)
"""

import json
import shutil
import sys
from pathlib import Path

INJECTED = [
    ("spike-inject-1", "scn-application", "db-store-system", "writes"),
    ("spike-inject-2", "mdl-fn-counter", "svc-nats", "publishes"),
    ("spike-inject-3", "svc-scenemanager", "svc-workflow", "depends"),
]


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    src, dst = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
    if dst == src or src in dst.parents:
        print("inject: the copy must live outside the source", file=sys.stderr)
        return 2
    if dst.exists():
        shutil.rmtree(dst)
    shutil.copytree(src, dst)
    for edge_id, frm, to, kind in INJECTED:
        for end in (frm, to):
            if not (dst / "nodes" / f"{end}.json").is_file():
                print(f"inject: node {end} is missing from the model", file=sys.stderr)
                return 2
        edge = {"from": frm, "id": edge_id, "kind": kind, "label": "", "to": to}
        (dst / "edges" / f"{edge_id}.json").write_text(json.dumps(edge, indent=2) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
