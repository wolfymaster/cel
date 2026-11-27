#!/usr/bin/env bash
# Builds the Rust engine, makes the model copies, runs the differential test three ways
# (no bug, a planted Rust bug, a planted Bend generator bug) and checks the proofs.
#
# usage: WORK=/scratch/dir BEND="bun /path/to/bend2/main.ts" BENDTT=/path/to/bendtt ./run_all.sh <path/to/.canvas>
# WORK must be outside the source model; everything this writes goes under it.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
MODEL="${1:?usage: run_all.sh <path/to/.canvas>}"
: "${WORK:?set WORK to a scratch directory}"
: "${BEND:?set BEND to the Bend command}"
export BEND BEND_NO_TELEMETRY=1
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$WORK/target}"

echo "== build and test the Rust engine"
(cd "$HERE/engine" && cargo test --release --offline -q 2>&1 | grep -E "^test result|FAILED|panicked" || true)
(cd "$HERE/engine" && cargo build --release --offline -q)
export RULE_SPEC="$CARGO_TARGET_DIR/release/rule-spec"

echo "== model copies under $WORK"
rm -rf "$WORK/clean" "$WORK/injected"
cp -r "$MODEL" "$WORK/clean"
# The clean copy drops every edge the engine flags on the real model.
"$RULE_SPEC" "$HERE/rules.json" "$MODEL" 2>/dev/null \
  | python3 -c 'import json,sys; [print(v["element"].removeprefix("edge:")) for v in json.load(sys.stdin)]' \
  | while read -r id; do rm "$WORK/clean/edges/$id.json"; done || true
python3 "$HERE/inject.py" "$MODEL" "$WORK/injected"

cd "$HERE"
models=("$MODEL" "$WORK/clean" "$WORK/injected")
status=0
echo "== differential, no planted bug (must agree)"
python3 differential.py rules.json "$WORK/diff" "${models[@]}" || status=1
echo "== differential, planted Rust bug (must disagree)"
if python3 differential.py rules.json "$WORK/diff" "${models[@]}" --plant-rust; then
  echo "FAIL: the planted Rust bug went unnoticed"; status=1
fi
echo "== differential, planted Bend generator bug (must disagree)"
if python3 differential.py rules.json "$WORK/diff" "${models[@]}" --plant-bend; then
  echo "FAIL: the planted Bend bug went unnoticed"; status=1
fi

echo "== proofs"
P="$WORK/proof"
rm -rf "$P"
# Fresh rules, never the differential's work dirs: the last run there had a planted bug.
python3 export.py "$MODEL" "$P"
python3 gen_bend.py rules.json "$P/rules.bend"
cp graph.bend compose.bend layers.bend refute.bend "$P/"
# refute.bend's laws evaluate the whole model; the Lean kernel runs out of its fixed fuel on
# them (see README), so they get bend2's own check only.
(cd "$P" && $BEND compose.bend --verdict && $BEND refute.bend) || status=1
exit $status
