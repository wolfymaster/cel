#!/usr/bin/env bash
# Throwaway prototype for option D: the .canvas model lives under refs/canvas/*, never in a
# working tree. Builds model commits with plumbing only, pushes and fetches them through a bare
# "remote", reads them back with the existing `canvas diff`, and checks rebase, deleted branch,
# concurrent writers, a 3-way merge by element file, gc and pruning.
#
# Usage: hidden-ref-proto.sh <work-dir> [canvas-binary] [node-count]
# The work dir is wiped and recreated. Nothing outside it is touched.
set -euo pipefail

WORK=${1:?work dir}
CANVAS=${2:-}
NODES=${3:-300}

rm -rf "$WORK"
mkdir -p "$WORK"
cd "$WORK"
export GIT_AUTHOR_NAME=proto GIT_AUTHOR_EMAIL=proto@example.invalid
export GIT_COMMITTER_NAME=proto GIT_COMMITTER_EMAIL=proto@example.invalid
# Deterministic object ids across runs (B15 in spirit: no wall clock in the model commits).
export GIT_AUTHOR_DATE="2026-01-01T00:00:00Z" GIT_COMMITTER_DATE="2026-01-01T00:00:00Z"
ZERO=0000000000000000000000000000000000000000

step() { printf '\n== %s\n' "$*"; }
t0() { T0=$(date +%s%N); }
t1() { printf '   [%s: %d ms]\n' "$1" $(( ($(date +%s%N) - T0) / 1000000 )); }

# Writes a canonical-looking model of $2 nodes into directory $1 (as $1/.canvas/...).
gen_model() {
  local dir=$1 n=$2 i
  mkdir -p "$dir/.canvas/nodes"
  printf '{\n  "format_version": 1,\n  "project": {\n    "name": "demo"\n  }\n}\n' > "$dir/.canvas/canvas.json"
  printf '# Guide\n' > "$dir/.canvas/guide.md"
  for i in $(seq -f %04g 1 "$n"); do
    printf '{\n  "code_refs": [],\n  "contract": "",\n  "id": "n%s",\n  "kind": "module",\n  "name": "Node %s",\n  "parent_id": null,\n  "tags": []\n}\n' "$i" "$i" \
      > "$dir/.canvas/nodes/n$i.json"
  done
}

# canvas_commit <repo> <branch> <model-dir> <code-sha> <message>
# Writes the files under <model-dir>/.canvas as a commit on refs/canvas/heads/<branch>, parented on
# the ref's current value, with a compare-and-swap update so a concurrent writer is detected.
# No working tree or real index is touched: a throwaway index file is used.
canvas_commit() {
  local repo=$1 branch=$2 model=$3 code=$4 msg=$5
  local ref=refs/canvas/heads/$branch idx prev tree commit parent=()
  idx=$(mktemp "$WORK/idx.XXXXXX"); rm -f "$idx"
  prev=$(git -C "$repo" rev-parse --verify --quiet "$ref" || true)
  (cd "$model" && find .canvas -type f | LC_ALL=C sort) > "$WORK/paths"
  sed "s|^|$model/|" "$WORK/paths" | git -C "$repo" hash-object -w --stdin-paths > "$WORK/oids"
  paste -d'\t' <(sed 's/^/100644 /' "$WORK/oids") "$WORK/paths" \
    | GIT_INDEX_FILE=$idx git -C "$repo" update-index --add --index-info
  tree=$(GIT_INDEX_FILE=$idx git -C "$repo" write-tree)
  rm -f "$idx"
  [ -n "$prev" ] && parent=(-p "$prev")
  commit=$(printf '%s\n\nCanvas-Branch: %s\nCanvas-Describes: %s\n' "$msg" "$branch" "$code" \
    | git -C "$repo" commit-tree "$tree" "${parent[@]}")
  git -C "$repo" update-ref "$ref" "$commit" "${prev:-$ZERO}"
  echo "$commit"
}

describes() { git -C "$1" log -1 --format='%(trailers:key=Canvas-Describes,valueonly)' "$2" | head -1; }

step "setup: bare remote, two developer clones, a code history"
git init -q --bare -b main remote.git
git init -q -b main dev-a
mkdir -p dev-a/src && echo 'export const a = 1;' > dev-a/src/a.ts
git -C dev-a add src && git -C dev-a commit -qm "code: a"
git -C dev-a remote add origin "$WORK/remote.git"
git -C dev-a push -q origin main
git clone -q remote.git dev-b
for d in dev-a dev-b; do
  git -C "$d" config --add remote.origin.fetch '+refs/canvas/heads/*:refs/canvas/remotes/origin/*'
done
echo "   dev-b fetch refspecs:"; git -C dev-b config --get-all remote.origin.fetch | sed 's/^/     /'

step "1. dev-a writes the base model ($NODES nodes) to refs/canvas/heads/main, no checkout"
gen_model "$WORK/m-main" "$NODES"
MAIN_CODE=$(git -C dev-a rev-parse main)
t0; C_MAIN=$(canvas_commit dev-a main "$WORK/m-main" "$MAIN_CODE" "canvas: base model"); t1 "build model commit"
git -C dev-a status --porcelain | sed 's/^/   worktree: /'; echo "   worktree clean: $( [ -z "$(git -C dev-a status --porcelain)" ] && echo yes || echo no)"
echo "   ls-tree:"; git -C dev-a ls-tree refs/canvas/heads/main | sed 's/^/     /'
echo "   cat-file n0001:"; git -C dev-a cat-file -p refs/canvas/heads/main:.canvas/nodes/n0001.json | head -3 | sed 's/^/     /'

step "2. a feature branch with code and a model layer"
git -C dev-a switch -qc feat/x
echo 'export const b = 2;' > dev-a/src/b.ts && git -C dev-a add src && git -C dev-a commit -qm "code: b"
cp -r "$WORK/m-main" "$WORK/m-feat"
sed -i 's/"Node 0002"/"Node 0002 renamed"/' "$WORK/m-feat/.canvas/nodes/n0002.json"
rm "$WORK/m-feat/.canvas/nodes/n0003.json"
printf '{\n  "code_refs": [],\n  "contract": "",\n  "id": "nnew",\n  "kind": "module",\n  "name": "New",\n  "parent_id": null,\n  "tags": []\n}\n' > "$WORK/m-feat/.canvas/nodes/nnew.json"
t0; C_FEAT=$(canvas_commit dev-a feat/x "$WORK/m-feat" "$(git -C dev-a rev-parse HEAD)" "canvas: feat/x layer"); t1 "build layer commit"

step "3. push code and models; what a plain clone/fetch gets"
t0; git -C dev-a push -q origin feat/x 'refs/canvas/heads/*:refs/canvas/heads/*'; t1 "push"
echo "   remote refs:"; git -C remote.git for-each-ref --format='     %(refname)'
git clone -q remote.git plain-clone
echo "   plain clone (default refspec) canvas refs: [$(git -C plain-clone for-each-ref refs/canvas | wc -l)]"
t0; git -C dev-b fetch -q origin; t1 "fetch into dev-b"
echo "   dev-b canvas refs:"; git -C dev-b for-each-ref --format='     %(refname)' refs/canvas

step "4. list every remote branch's model without fetching"
t0; git -C plain-clone ls-remote origin 'refs/canvas/heads/*' | sed 's/^/   /'; t1 "ls-remote"

step "5. read back with the existing CLI (GitRefSource/diff, unchanged code)"
if [ -n "$CANVAS" ]; then
  t0; "$CANVAS" diff --repo dev-b refs/canvas/remotes/origin/main refs/canvas/remotes/origin/feat/x | sed 's/^/   /'; t1 "canvas diff over hidden refs"
else
  echo "   (no canvas binary given; skipped)"
fi
echo "   plain git diff of the two model trees:"
git -C dev-b diff --stat refs/canvas/remotes/origin/main refs/canvas/remotes/origin/feat/x | sed 's/^/     /'

step "6. rebase: main moves, dev-a rebases feat/x and force-pushes code"
git -C dev-a switch -q main
echo 'export const c = 3;' > dev-a/src/c.ts && git -C dev-a add src && git -C dev-a commit -qm "code: c"
git -C dev-a push -q origin main
git -C dev-a switch -q feat/x
OLD_HEAD=$(git -C dev-a rev-parse HEAD)
git -C dev-a rebase -q main
git -C dev-a push -qf origin feat/x
NEW_HEAD=$(git -C dev-a rev-parse HEAD)
D=$(describes dev-a refs/canvas/heads/feat/x)
echo "   model still there: $(git -C dev-a rev-parse --short refs/canvas/heads/feat/x)"
echo "   describes $D (old head $OLD_HEAD)"
if git -C dev-a merge-base --is-ancestor "$D" "$NEW_HEAD" 2>/dev/null; then echo "   anchor: ancestor of head"; else echo "   anchor: NOT an ancestor of the rebased head -> model is stale until re-anchored"; fi
echo "   patch-id old vs new head (re-anchoring by patch-id is possible):"
echo "     $(git -C dev-a show "$OLD_HEAD" | git patch-id --stable | cut -c1-12) vs $(git -C dev-a show "$NEW_HEAD" | git patch-id --stable | cut -c1-12)"
t0; C_FEAT2=$(canvas_commit dev-a feat/x "$WORK/m-feat" "$NEW_HEAD" "canvas: re-anchor after rebase"); t1 "re-anchor commit"
echo "   re-anchor reused the tree: $( [ "$(git -C dev-a rev-parse "$C_FEAT^{tree}")" = "$(git -C dev-a rev-parse "$C_FEAT2^{tree}")" ] && echo yes || echo no)"
git -C dev-a push -q origin 'refs/canvas/heads/*:refs/canvas/heads/*'
echo "   gc on the remote, then read the old head through the model? old code commit reachable from canvas refs:"
git -C remote.git gc -q --prune=now
git -C remote.git cat-file -e "$OLD_HEAD" 2>/dev/null && echo "     old code commit kept (pinned)" || echo "     old code commit gone (trailer is not a reference: rewritten history is not pinned)"

step "7. concurrent writers on refs/canvas/heads/main"
git -C dev-b fetch -q origin
B_BASE=$(git -C dev-b rev-parse refs/canvas/remotes/origin/main)
git -C dev-b update-ref refs/canvas/heads/main "$B_BASE"
cp -r "$WORK/m-main" "$WORK/m-a"; sed -i 's/"Node 0010"/"Node 0010 by A"/' "$WORK/m-a/.canvas/nodes/n0010.json"
cp -r "$WORK/m-main" "$WORK/m-b"; sed -i 's/"Node 0020"/"Node 0020 by B"/' "$WORK/m-b/.canvas/nodes/n0020.json"
canvas_commit dev-a main "$WORK/m-a" "$(git -C dev-a rev-parse main)" "canvas: A edits n010" >/dev/null
canvas_commit dev-b main "$WORK/m-b" "$(git -C dev-b rev-parse origin/main)" "canvas: B edits n020" >/dev/null
git -C dev-a push -q origin refs/canvas/heads/main:refs/canvas/heads/main && echo "   A push: accepted"
git -C dev-b push -q origin refs/canvas/heads/main:refs/canvas/heads/main 2>&1 | sed 's/^/   B push: /' || true
git -C dev-b fetch -q origin
echo "   B merges by element file with merge-tree (no worktree):"
t0; MERGED_TREE=$(git -C dev-b merge-tree --write-tree refs/canvas/heads/main refs/canvas/remotes/origin/main | head -1); t1 "merge-tree"
grep -h '"name"' <(git -C dev-b cat-file -p "$MERGED_TREE:.canvas/nodes/n0010.json") <(git -C dev-b cat-file -p "$MERGED_TREE:.canvas/nodes/n0020.json") | sed 's/^/     /'
MC=$(printf 'canvas: merge\n\nCanvas-Branch: main\n' | git -C dev-b commit-tree "$MERGED_TREE" -p refs/canvas/heads/main -p refs/canvas/remotes/origin/main)
git -C dev-b update-ref refs/canvas/heads/main "$MC"
git -C dev-b push -q origin refs/canvas/heads/main:refs/canvas/heads/main && echo "   B push after merge: accepted"
echo "   same element, both sides:"
cp -r "$WORK/m-main" "$WORK/m-c"; sed -i 's/"Node 0030"/"Node 0030 by A"/' "$WORK/m-c/.canvas/nodes/n0030.json"
git -C dev-a fetch -q origin; git -C dev-a update-ref refs/canvas/heads/main refs/canvas/remotes/origin/main
X=$(canvas_commit dev-a main "$WORK/m-c" x "A edits n030")
sed -i 's/"Node 0030 by A"/"Node 0030 by B"/' "$WORK/m-c/.canvas/nodes/n0030.json"
git -C dev-a update-ref refs/canvas/heads/side refs/canvas/remotes/origin/main
Y=$(canvas_commit dev-a side "$WORK/m-c" x "B edits n030")
git -C dev-a merge-tree --write-tree --name-only "$X" "$Y" | sed 's/^/     /' || echo "     -> conflict reported on that element file (exit $?)"

step "8. deleted branch: code branch deleted on the remote"
git -C dev-a push -q origin --delete feat/x
echo "   remote heads: $(git -C remote.git for-each-ref --format='%(refname:short)' refs/heads | tr '\n' ' ')"
echo "   remote canvas: $(git -C remote.git for-each-ref --format='%(refname)' refs/canvas | tr '\n' ' ')"
echo "   orphans (canvas ref with no branch):"
comm -23 <(git -C remote.git for-each-ref --format='%(refname)' refs/canvas/heads | sed 's|refs/canvas/heads/||' | sort) \
         <(git -C remote.git for-each-ref --format='%(refname)' refs/heads | sed 's|refs/heads/||' | sort) | sed 's/^/     /'
git -C dev-a push -q origin --delete refs/canvas/heads/feat/x && echo "   pruned with: git push origin --delete refs/canvas/heads/feat/x"
git -C dev-b fetch -q --prune origin
echo "   dev-b after fetch --prune: $(git -C dev-b for-each-ref --format='%(refname)' refs/canvas/remotes | tr '\n' ' ')"

step "9. sizes"
echo "   remote objects: $(git -C remote.git count-objects -vH | grep -E 'size-pack|count' | tr '\n' ' ')"
echo "done"
