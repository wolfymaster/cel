# Spike: Bend 2 proofs about canvas's own operations

Follow-up to `../bend2/`. Bend v2.0.40 from a source checkout on Bun 1.3.14, Lean 4.34.0,
woofx3 model on branch `canvas/base` (read only). Date: 2026-11-27.

## Verdict

**Bend can prove things about canvas's operations that tests cannot, and the Lean recheck
works for those proofs. But it is not ready to run as a proof layer next to the Rust rule
engine.**

- Proved, for every node list, base and list of layers: **layers that change only edges
  keep db-only**. If the base passes, and every edge a layer adds or modifies passes, the
  merged edges pass. Both bend2 and the Lean-proven kernel accept it.
- Refuted: **db-only does not survive merging once a layer touches nodes.** Two layers
  that touch different elements can each be clean on their own and still merge into a
  violation. canvas-core's `merge` reports no conflict and no issue in that case. This is
  shown on the woofx3 model in Bend, and on a fixture through the real `canvas_core::merge`.
  So `merge` needs one more step: run the rules on the merged model.
- Rust and Bend agree on the real, clean and injected woofx3 models. The differential test
  caught a planted bug in each engine.
- Where the Lean kernel failed: the kernel has a fixed fuel budget, compiled into it. It
  **cannot recheck a law that evaluates the 300-node model** (`out of fuel`), even though
  bend2 accepts that law in 83 s. Bend prints that this is "a mismatch between the
  TypeScript implementation, and the formalized BendTT kernel". So the per-model facts
  stay unverified by Lean.

## What was run and what was only read

Run (every result below comes from a command I ran):
- Lean 4.34.0 install, the kernel build, and `--verdict` on the old and new proofs.
- Four hand-tampered kernel inputs, all rejected (Part 1).
- The release binary's SIGILL, again, and the timings for the source run (Part 2).
- `compose.bend` and `refute.bend` in bend2, and `compose.bend` under `--verdict` (Part 3).
- 11 Rust tests, including two proptest properties over the real `canvas_core::merge`.
- `run_all.sh` end to end: 3 models times 3 differential modes (Part 4).

Read only:
- `bendtt.lean`'s claim that it proves consistency. I checked that `lean -c` accepted
  the file with no errors and that it contains no `sorry` or `axiom`. I did not read the
  proof.
- The current Bun docs on CPU targets, and the Bend 2.0.40 release notes.
- That the `.bendtt` translation is faithful. Bend's own guide says the translation "has no
  proof, so read it to confirm a law". I read the lines for `AllOk` and `db_only_sound`
  and nothing else.

## Part 1: trusting the checker

Install: I downloaded `lean-4.34.0-linux.tar.zst` (580 MB) from the leanprover/lean4
GitHub release and streamed it through `zstd | tar` into the scratchpad, with no elan and
no archive left on disk. I excluded `src/`, Lake and `.ilean` files, and it still unpacked
to **2.7 GB** in 104 s. I built the kernel by hand, with the same commands Bend's
`kernel_bin` runs: `lean -c bendtt.c bendtt.lean` (60 s, 1.1 GB RSS), then
`leanc -O3 -DNDEBUG` (30 s). The result is a 5.5 MB `bendtt` binary. Passing
`BENDTT=<that binary>` makes `--verdict` use it and skip the `~/.bend/bendtt/` cache, so
nothing landed in `~`. After the build **I deleted Lean (2.7 GB)**. Only the 5.5 MB kernel
is kept, in the scratchpad.

Results:

| Input | bend2 | `--verdict` / kernel |
| --- | --- | --- |
| `verdict/sound.bend` (`db_only_sound` from the previous spike) | ALL PROOFS CHECK, 0.89 s | ALL PROOFS CHECK, 0.91 s total; kernel alone 0.16 s |
| `verdict/wrong.bend` (claim flipped: every hop is bad) | rejected | rejected, but by bend2 before the kernel runs |
| `wrong-statement.bendtt` (statement flipped in the translation) | never saw it | rejected: expected/observed mismatch |
| `wrong-proof.bendtt` (step case replaced by `(.Unit, ())`) | never saw it | rejected |
| `wrong-recursion-arg.bendtt` (hypothesis applied to the whole list) | never saw it | rejected |
| `wrong-loop.bendtt` (`boom : Empty = boom`) | rejects the same in source | rejected: "affine live code, calls that descend" |
| `compose.bend` (Part 3) | ALL PROOFS CHECK, 0.77 s | ALL PROOFS CHECK, 0.95 s |
| `refute.bend` (Part 3, concrete laws over 300 nodes) | ALL PROOFS CHECK, 83 s, 188 MB | **SOME PROOFS FAIL: `out of fuel`** in `base_clean` |

Agreement: on every proof both could handle, the two checkers agree in both directions.
`--verdict` runs bend2 first, so a wrong source proof never reaches the kernel. To test the
kernel on its own I tampered the emitted translation (`verdict/tamper.py`). The
disagreement is a gap in what the kernel can do, not a soundness bug. `FUEL` is a constant
of 400,000,000 in `bendtt.lean`, so `{==}` over the whole model is out of its reach. The
fix would be to rebuild the kernel with more fuel, and that changes the trusted artefact.

## Part 2: the CPU problem

- This CPU (Xeon E5-2680, Sandy Bridge) has `sse4_2` and `avx` but no `avx2`.
  `bend-2.0.40-linux-x64` dies with SIGILL (exit 132). I re-checked this today. The
  binary embeds the Bun runtime: the strings `bun-linux-x64` appear 14 times and
  `bun-linux-x64-baseline` 3 times, so it is the default x64 target, not the baseline one.
- The mise-installed Bun 1.3.14 here *is* the baseline build, and it runs Bend from source
  (`bun bendsrc/bend2/main.ts`). This is the supported route: it is `bend2/main.ts`, the
  same entry point the release compiles.
- Cost of the source route: about 0.1 s of startup (TS transpiled at load). `--check-only`
  of the rules plus the model takes 0.45 s. A rules run is 0.8 to 0.9 s, the same order
  as the previous spike measured.
- Primary sources:
  - The current Bun docs (bun.com/docs/installation, "CPU Requirements") say Bun now ships
    a single x64 binary that targets Nehalem (SSE4.2) and picks AVX2 at runtime.
    `-baseline` is kept only as an alias.
  - Bend 2.0.40 was built with Bun 1.3.14, which still had separate baseline and modern
    builds.
  - The Bend issue tracker has no hits for "SIGILL" or "illegal instruction". The one
    "AVX2" hit is PR #1461, about `CFLAGS=-march=native`.
  - Bend's release workflow is not public (`.github/workflows` holds only `repo-gate.yml`).
- Conclusion: this is **general, not this box only**, but it affects only x64 CPUs or VMs
  without AVX2: pre-Haswell Intel, some Atom, Celeron and Pentium parts, and QEMU or other
  VMs with a generic CPU model. A Bend release built with
  `--target=bun-linux-x64-baseline`, or with a Bun that has the unified binary, would fix
  it. I did not verify which Bun version introduced the unified binary. Worth an upstream
  issue; I filed nothing.

## Part 3: one proof that matters

### The encoding (`layers.bend`, `compose.bend`)

- A model's edges are a `List<&2, G.Edge>` over U32 ids, one entry per id: the
  `BTreeMap<Id, Edge>`.
- A layer is a `List<&2, Ch>` with `Ch = Put{e} | Del{id}`. Put covers ChangeKind Added
  and Modified, with `after` = the new edge. Del is Removed.
- `merge(layers, base)` applies the layers in order. Each change removes the entry with
  its id and, for Put, conses the new edge. So the last layer to touch an id wins, as
  `compose` followed by `materialize` does.
- The rule is the generated `R.db_only.bad(ns, R.hop(ns, e))` (Part 4), checked against
  one node list `ns`.

Law `merge_keeps_db_only`: for every `ns`, every list of layers `ls` and every `base`, if
`LayersOk(ns, ls)` (every Put in every layer passes db-only against `ns`) and
`All(ns, base)`, then `All(ns, merge(ls, base))`. It is proved by induction, through
`drop_ok`, `apply1_ok` and `apply_ok`. A negative control, dropping the Put hypothesis, is
rejected at `apply1_ok`.

Simplifications, all of them:
1. **Layers touch edges only.** The node list is the same before and after. This is the
   fragment where the law holds; see the refutation below.
2. **Machines are left out.** They do not take part in db-only.
3. **Edges are abstract.** An edge is `{id, kind, src, dst}` as U32 indices. Labels are
   dropped (db-only does not read them), and a modified edge is just a Put.
4. **"Each layer alone is clean" is not used directly.** The hypothesis is "every edge the
   layer puts is clean". The two are equivalent when the base is clean and ids are unique
   within a layer (a `Diff` is a map): every Put survives in the layer-alone result, and
   every other edge comes from the clean base. **I argued this on paper and did not prove
   it in Bend.** A proof needs list membership and `U32.is_eq` reasoning, and I stopped
   there because of the time box. The proptest `test_edge_only_layers_keep_db_only` samples
   the stated form ("each layer alone clean" through the real `canvas_core::merge`).
5. **The edge-list merge is faithful to canvas-core.** This is not proved. It is
   property-tested: `test_bend_merge_matches_canvas_merge` compares a line-for-line Rust
   port of `layers.bend` with `canvas_core::merge` on random bases and layers (256 cases),
   including node equality.
6. **The proof is about the rule as generated, with one fixed vocabulary.** It uses the
   kind, area and id indices of the woofx3 export (`M.kind.store`, `M.id.svc_db`), so it
   holds for every graph over that vocabulary. The proof never looks inside `db_only.bad`,
   so it carries over unchanged to any rule that reads only the edge and a fixed node list.
7. **Ownership walks are bounded by `M.depth()`.** That is the deepest chain in the
   exported model, so a node list with deeper chains than the export is outside what the
   rule's Bend version computes faithfully.

### Where it fails (`refute.bend`, Rust tests)

- **Edge layer plus node layer.** Layer A adds `db-models writes db-store-system`;
  db-models is inside svc-db, so this is clean. Layer B moves db-models under svc-api;
  db-models has no edge into a store, so this is clean too. Merged, the new edge starts in
  svc-api and db-only flags it. Bend proves all four facts by `{==}` on the woofx3 model
  (base clean, A alone clean, B alone clean, merged = `[V{1, new}]`). The Rust test
  `test_merge_edge_and_node_layers_break_db_only` shows the same on a fixture through
  `canvas_core::merge`, with `conflicts == []` and `issues == []`.
- **Two node-only layers.** Layer B moves db-repo under db-pool, still inside svc-db.
  Layer C lifts db-pool to the top level. The violation lands on a *base* edge that
  neither layer touched (`test_merge_two_node_layers_break_untouched_edge`).

So db-only, which reads containment, is compositional **only for edge-only layers**.
Dangling edges are a separate case: `Model::validate` already catches them in `merge`
(edge added in one layer, node removed in another). The general boundary: a rule's verdict
on edge `e` reads a *read set*: `e`, its target node and both endpoints' ancestor chains
in the merged model. The merged verdict equals some layer's solo verdict whenever every
element in that read set was touched by at most one layer. Two cheap checks could fill
the gap:
- (a) Run the rules on the merged model and report new violations as `issues`. This is
  about 13 ms on woofx3, and it is what I recommend.
- (b) Mark as a "semantic conflict" any edge whose read set was touched by two or more
  layers. This is sound by the argument above and it names the layers to blame.

Neither (a) nor (b) was proved in Bend or built in canvas-core.

### Cost of LLM-authored proofs

- `compose.bend`: 5 lemmas, accepted by bend2 on the **first** attempt, and `--verdict`
  passed first time. The previous spike's lessons about quantities and the
  match-a-parameter rule carried over.
- `gen_bend.py`: one rejection, `spared = False{}` "cannot infer", fixed with
  `{False{} : Bool}`.
- `refute.bend`: compiled first time, but it was wrong first time, and **two mistakes
  covered for each other**:
  - The node I first moved (db-repository) already had an edge into the store, so
    "B alone clean" was false.
  - `run_all.sh` copied the proof's `rules.bend` from a differential work directory that
    the planted-bug run had last written. With the planted bug, db-only never fires, so
    `b_alone_clean` was "proved" by `{==}` against a broken rule.

  That is the key caution: **a concrete `{==}` law is only as true as the generated code
  it evaluates, and the checker cannot tell.** I found it only because `merged_breaks`
  failed.
- Time: about 25 minutes for Part 3, most of it on the refutation and the harness, not the
  induction.

## Part 4: Rust and Bend agree

- `rules.json` is the shared spec. A rule flags an edge when some `when` clause holds and
  no `unless` clause does. A clause sets any of `edge_kind`, `src_owner`, `dst_owner`,
  `dst_kind`, `dst_area`, `src_under`, `dst_under` and `cross_service`, and must set at
  least one. It covers db-only, modules-request and bus-cloudevents from the previous
  spike.
- `engine/` (crate `rule-spec`, canvas-core as a path dependency, its own `[workspace]`)
  is the Rust predicate runner. It validates the spec (format, duplicate names and codes,
  empty clauses, unknown fields) and loads the model through
  `canvas_core::deserialize_canvas`.
- `gen_bend.py` generates `rules.bend` from the same spec, with the same validation.
  `run_bend.py` exports the model, generates, runs and parses.
- `differential.py` runs both on each model and exits 1 on any disagreement.
  `run_all.sh` builds and tests the engine, then makes the clean copy (the real model
  without the 12 edges it flags) and the injected copy (`inject.py`, plus 3 bad edges).
  Both copies live in the scratchpad. It then runs the differential three ways and checks
  the proofs.

| Mode | real (300 nodes, 381 edges) | clean (369 edges) | injected (384 edges) |
| --- | --- | --- | --- |
| no planted bug | AGREE, 12 / 12 | AGREE, 0 / 0 | AGREE, 14 / 14 |
| Rust bug: `owner` = nearest service, not topmost | DISAGREE: only rust `db-e-kvlife` | DISAGREE: same | DISAGREE: same |
| Bend generator bug: `dst_area` reads the kind field | AGREE | AGREE | DISAGREE: only rust `spike-inject-1` |

The Bend bug shows the cost of thin fixtures: only the injected model exercises a
db-only hit, so two of three models miss it. The Rust bug surfaces on real data because
woofx3 nests services (`db-module-storage-svc` inside svc-db).

Timings on woofx3:

| Step | Time |
| --- | --- |
| Rust rule evaluation (in process) | 12.5 to 13.5 ms |
| Rust process wall time | 23 to 27 ms |
| Bend rules run (source on Bun) | 0.79 to 0.98 s |
| Bend check of `compose.bend` | 0.77 s |
| Bend `--verdict` of `compose.bend` | 0.95 s |
| Bend check of `refute.bend` (4 concrete laws) | 83 s, 188 MB RSS |
| Kernel on `sound.bendtt` | 0.16 s |
| `run_all.sh` end to end, including the failed kernel attempt on `refute.bend` | 8 min 20 s |
| `cargo test --release`, cold | 38 s |

## Costs

| What | Size | Where | Kept? |
| --- | --- | --- | --- |
| Lean 4.34.0, unpacked without src and Lake | 2.7 GB (580 MB download, streamed) | scratchpad `lean/` | deleted after the kernel build |
| BendTT kernel binary | 5.5 MB | scratchpad `bendtt/bendtt` | kept |
| Bend v2.0.40 sparse checkout | 3.6 MB | scratchpad `bendsrc/` (from the previous spike) | kept |
| Bend release tarball, re-test of the SIGILL | 126 MB | scratchpad | deleted |
| Rust target dir | 156 MB | scratchpad `target-proofs/` | deleted at the end |

Nothing was written to `~/.elan` or the shared `target/`. One write to `~` did happen:
`~/.bend/check.json` (47 bytes, the daily version-check cache) appeared at 14:01, so at
least one Bend run sent its once-a-day version check (version, OS and arch only). Every
run I can find set `BEND_NO_TELEMETRY=1`, which skips both the request and the file, so I
could not tell which run did it. `main.ts` builds that path from `os.homedir()`, not
`BEND_HOME`. I deleted the file. The root disk did
not grow from this work: other processes moved it from 91% to 92%.

## Reproduce

```sh
S=/path/to/scratch
# Lean (once), then the kernel, then Lean can go
mkdir -p $S/lean && curl -fsSL https://github.com/leanprover/lean4/releases/download/v4.34.0/lean-4.34.0-linux.tar.zst \
  | zstd -dc | tar x -C $S/lean --exclude='*/src/lean/*' --exclude='*/lib/lean/Lake*' --exclude='*.ilean'
L=$S/lean/lean-4.34.0-linux/bin; mkdir -p $S/bendtt && cp bendsrc/bend2/bendtt.lean $S/bendtt/ && cd $S/bendtt
$L/lean -c bendtt.c bendtt.lean && $L/leanc -O3 -DNDEBUG bendtt.c -o bendtt && rm -rf $S/lean bendtt.c

# everything else
cd spikes/bend2-proofs
WORK=$S/work BEND="bun $S/bendsrc/bend2/main.ts" BENDTT=$S/bendtt/bendtt CARGO_TARGET_DIR=$S/target \
  ./run_all.sh /home/wolfy/code/wt/canvas-base/woofx3/.canvas

# Part 1 by hand: verdict/ needs graph.bend, rules.bend and model.bend from ../bend2 beside it
bend verdict/sound.bend --verdict; bend verdict/sound.bend -o sound.bendtt
python3 verdict/tamper.py sound.bendtt . && for f in wrong-*.bendtt; do $BENDTT $f; done
```

## Files

- `layers.bend`: edge-layer merge as Bend data
- `compose.bend`: the compositionality law and its lemmas
- `refute.bend`: the counterexample laws on woofx3
- `rules.json`: the shared rule spec
- `gen_bend.py`: generates the Bend rules from the spec
- `export.py`, `graph.bend`, `inject.py`: copied from `../bend2`
- `engine/`: Rust spec runner and tests (merge faithfulness, the counterexamples, the
  sampled law)
- `run_bend.py`, `differential.py`, `run_all.sh`: the pipeline
- `verdict/`: the Part 1 inputs and the tamper script

## Not verified

- That the `.bendtt` translation is faithful, beyond the two definitions I read.
- The Lean recheck of any law that evaluates the full model (fuel), so `refute.bend`
  rests on bend2's unproven checker. The Rust test shows the same counterexample on a
  fixture.
- The bridge in simplification 4 (it is sampled by proptest, not proved).
- That the edge-list merge equals canvas-core's merge beyond 256 random cases.
- The read-set conflict check (b): an argument only.
- The release binary on an AVX2 machine, and which Bun version introduced the unified x64
  binary.
- `cargo clippy` is clean and `cargo fmt` was applied, but nothing here was reviewed by
  anyone else.

## Decision

**(a) A Bend proof layer behind a `RuleEngine` trait: not worth adding now.**
- The one result that matters (edge-only layers keep db-only; node layers do not) is now
  known. It turns into a plain Rust change: run the rules on the merged model in `merge`,
  or add the read-set conflict.
- Running Bend on every check adds 0.8 s, Bun or an AVX2 requirement, and text-only
  first-error output, and it finds nothing the 13 ms Rust engine does not.
- Keep Bend offline, as a place to prove properties of canvas-core operations when one
  is in doubt. Keep the differential test as the guard that the two encodings agree.

**(b) Bend as the primary engine later: no, until all of these change.**
- Speed: it is about 70x slower than Rust per run, and checking a concrete law costs
  minutes.
- AVX2: a baseline build has to ship upstream.
- Lean agreement on concrete laws: the kernel fuel has to grow, or a better evaluator is
  needed. Today `--verdict` cannot back a per-model fact.
- Output: Bend needs machine-readable output and more than the first error.
- A way to tie a proof to the exact generated code. A stale or buggy `rules.bend` was
  "proved" clean here without any warning.

**(c) Next smallest experiment:**
- Add check (a) to a copy of `canvas_core::merge`: rules on the merged model, with new
  violations reported as issues. Turn the two counterexample tests into its regression
  tests.
- Optionally, prove the read-set lemma for db-only in Bend, starting with the bridge from
  simplification 4. It needs list membership and `U32.is_eq` lemmas, roughly the next
  hour of proof work.
