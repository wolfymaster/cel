# Spike: architecture rules in Bend 2

## Verdict

**Do not adopt Bend 2 as the rule engine for `canvas check`.** It works end to end on the
woofx3 model, and it can prove something no test can (that a rule is sound for every
graph). But it is about 2,000 times slower than plain Rust on the same rules (5 s against
3 ms). It is two months old. It needs AVX2 or a Bun checkout. It reports one error at a
time, as text only. And the proof it adds is about the rule code, not about the
architecture.

Write the rules as Rust predicates in canvas behind a small `RuleEngine` trait. Keep
Datalog (`crepe` or `ascent`) as the next variant to add if rules multiply or users start
authoring them. A good later role for Bend is offline: proving the rule library itself
sound. It should not be the checker that runs on every `canvas check`.

Recommendation: **adopt behind a trait later, if at all; do not adopt now.**

## What Bend 2 is (read from primary sources, 2026-11-27)

- Home: `github.com/bendlang/bend`. `HigherOrderCO/Bend2` is a one-commit stub, created
  2026-09-16, that says "Bend 2 moved to github.com/bendlang/bend".
- It is a new language. In its own words it is "a fast language that blocks AI mistakes
  via proof". The syntax is Python-shaped. It has dependent types (BendTT, an affine
  dependent type theory) and affine values, it annotates everything and infers nothing,
  and it has no tactics or proof search.
- It does not run on HVM. The README says "Bend 1 programs and HVM do not carry over". It
  compiles to C, CUDA, Metal or JavaScript (runtime paper: BendRT). The compiler is
  TypeScript running on Bun.
- Proofs: `law` declares a proposition as a type, and a `def` of the same name is its
  proof. `bend FILE.bend` prints `ALL PROOFS CHECK` or `SOME PROOFS FAIL`.
  `--verdict` rechecks the file with a small kernel that is formalised in Lean
  (`bend2/bendtt.lean`). The README is open about its trust model: "The compiler (not
  kernel) is 99% AI-written and not yet fully audited", and "The checker has no proof and
  may have bugs; `--verdict` uses a proven kernel".
- Releases: 2.0.0 on 2026-09-17. The latest is **v2.0.40, published 2026-11-06**. That is
  40 patch releases in 7 weeks. The last commit on `main` was 2026-11-24. The repository
  had 143 open issues and 96 open PRs (GitHub search API, 2026-11-27). It has about 26k
  stars because the repository is the renamed Bend 1 repository.
- License: Apache-2.0.
- Platforms: Linux and macOS, on x64 and arm64. Windows only through WSL. Native builds
  need clang 14+, and clang 19+ for GPU code.
- Install: `curl -fsSL https://bend-lang.com/install.sh | sh`. It downloads a 36 MB
  tarball (linux-x64) that unpacks to 92 MB under `~/.bend` (`BEND_HOME`). The binary is
  91 MB. Once a day it asks bend-lang.com for the latest version, sending its version, OS
  and CPU type; `BEND_NO_TELEMETRY=1` stops that.
- Command line: it runs non-interactively (`bend f.bend`, `--check-only`, `-o out.js`),
  exits 0 on success and 1 on a failed check, and prints the def name, a source excerpt
  with line numbers, and expected/observed terms. **There is no machine-readable output.**
  It stops at the **first** error, and the README itself says "Error messages are terse".

## What I ran (verified)

Environment: Linux x64 on an Intel Xeon E5-2680 (Sandy Bridge: AVX, **no AVX2**), Bun
1.3.14, rustc/cargo 1.99. The machine was shared with another agent's builds.

1. **The release binary does not start on this CPU.** `bend --version` dies with SIGILL
   (exit 132). It is a `bun build --compile` binary for Bun 1.3.14's default target, which
   needs AVX2. The workaround is the documented `bun bend2/main.ts` from a checkout. I
   took a sparse checkout of tag v2.0.40 (`bend2/`, `guide/`, `demos/`; 3.5 MB) and ran it
   with the local Bun. Every result below is from v2.0.40 run that way.
2. **Pipeline**: `export.py` turns `.canvas/` into `model.bend` (U32 indices) and
   `model.index.json`. `rules.bend` holds the rule pack. `run.py` invokes Bend, parses
   its framed stdout and prints
   `[{invariant_id, rule, severity, element_refs, message}]`.
3. **Real woofx3 model** (300 nodes, 381 edges, branch `canvas/base`; only read):
   12 violations, all `inv-bus-cloudevents` (must): direct `calls` edges between services,
   such as `svc-api` to `svc-barkloader` and `svc-workflow` to `svc-connectors`. These
   are real findings: the model records HTTP/RPC calls that the literal invariant ("inter-service
   communication is done via events on the message bus") forbids. Either the invariant
   needs an allow list, or these calls are drift worth a look. Output:
   `results/woofx3-real.json`.
4. **Clean run**: the same model with every rule except `bus-cloudevents` reports `[]`
   with exit code 0.
5. **Injected violations**, on a copy in the scratchpad (`inject.py`): 20 violations, the 12
   above plus every injected one:
   - `edge:spike-inject-1` (scn-application writes db-store-system): `inv-db-only`, plus
     `single-writer` on that edge and on svc-db's three writes into the same store
   - `edge:spike-inject-2` (mdl-fn-counter publishes svc-nats): `inv-modules-request`
   - `edge:spike-inject-3` (svc-scenemanager depends on svc-workflow): a service-level
     depends cycle, which flags `node:svc-scenemanager` and `node:svc-workflow`

   Output: `results/woofx3-injected.json`.
6. **Cross-check**: `rust-compare` implements the same eight rules as plain Rust
   predicates and as Datalog (crepe), loading the model through `canvas-core`. All three
   implementations report identical violation sets on both models (12 and 20). The crate
   has 6 unit tests on a hand-built fixture, and they pass. `cargo clippy` is clean.
7. **Proofs** (`proofs.bend`, both check):
   - `db_only_sound`: **for every node list and every edge list**, if `db_only` reports
     nothing, then every edge satisfies the db-only predicate. This is a real induction
     proof (about 40 lines with its helpers). A negative control, the same lemma with the
     predicate flipped, is rejected with an expected/observed type mismatch.
   - `model_db_only`: "db_only finds nothing in this model", proved by `{==}` (the
     checker evaluates the rule). On the injected copy it fails with
     `expected : [G.V{1, 349}]`, which is a raw index and not an id.
   - `--verdict` did not run. It needs Lean v4.34.0 through elan, which I did not install
     (it is over 1 GB and the disk is tight). Even with telemetry off, trying it created
     `~/.bend/bendtt/`, so `BEND_HOME` does not keep everything out of the home directory.

### Timing (full woofx3 model, quiet machine)

| What | Time |
| --- | --- |
| Bend `--check-only` of rules.bend + model.bend | 0.4 s |
| Bend run of the rule pack (JS backend, via Bun) | 4.9 to 5.4 s (one run took 50.7 s at load average 8) |
| Bend check of `db_only_sound` alone | 0.6 s |
| Bend check of proofs.bend including `model_db_only` | 19.7 s, 166 MB RSS (38.9 s when it fails on the injected copy) |
| Rust predicates, rule evaluation only | 2.2 ms (18 ms wall, process included) |
| Rust + crepe Datalog, rule evaluation only | 3.4 ms (14 ms wall) |

No native Bend build was tried: there is no clang on this machine, and the JS backend is
what `bend file.bend` uses.

## The rules

Three are real invariants from the woofx3 model; five are the generic checks the brief
asked for.

| Code | Rule | Source | Encoded as |
| --- | --- | --- | --- |
| 1 | db-only | `inv-db-only` (must) | an edge into a `store` in area `storage` must start inside svc-db |
| 2 | modules-request | `inv-modules-request` (must) | nothing inside svc-bundled-module publishes or targets svc-nats |
| 3 | bus-cloudevents | `inv-bus-cloudevents` (must) | no `calls` edge between two different top-level services, except into svc-db |
| 4 | service-has-area | brief (b) | every `service` node carries an `area:` tag |
| 5 | single-writer | brief (c), rule A2 | every `writes` edge into a store starts in the same service |
| 6 | max-children | brief (d) | no node has more than `conventions.max_children` children |
| 7 | containment-acyclic | brief (e) | no node is its own ancestor |
| 8 | service-depends-acyclic | brief (e) | `depends` lifted to services has no cycle |

Brief (a), "kind X in area A must not depend on area B", has the same shape as rule 1
(an edge filter over the endpoints' kind and area). In the model the edge kind is spelled
`depends`, not `depends_on`.

"Owner" means the topmost node of kind `service` that contains an element. Rule 7 cannot
fire on a model that loads, because `canvas-core` already rejects containment cycles.

## Comparison

| | Bend 2 | Rust predicates | Datalog (crepe) |
| --- | --- | --- | --- |
| Expressiveness for these rules | All 8, but every loop is hand-written recursion. No `if`, no computed `match`, no mutual recursion, termination needs fuel arguments. | All 8, direct | 7 of 8 declaratively. max-children needs counting, and crepe has no aggregates, so it is counted in Rust. Transitive closure (cycles, containment) is the best fit of the three. |
| Size | rules.bend about 280 lines, plus the exporter and runner | about 130 lines | about 60 lines of rules, plus interning |
| Locating violations | indices out, mapped back through an index file; a failed law shows raw indices | ids directly | interned u32s, mapped back |
| Error messages for rule authors | first error only, text, with a def name and line excerpt; often precise (quantities, "consumed more than once") | rustc | proc-macro errors, sometimes indirect (`cannot find value x` for a repeated variable) |
| Install and build cost | 92 MB install, or Bun plus a checkout; SIGILL without AVX2; telemetry on by default | none, already in the workspace | one small crate; the spike's target dir was 108 MB |
| Runtime on woofx3 | about 5 s | about 2 ms | about 3 ms |
| Maturity risk | high: 2 months old, 40 releases, a 99% AI-written compiler, an unproven checker, 143 open issues | none | low: crepe is small and stable but not very active; ascent is the alternative |
| LLM authoring | hard. In this spike the rules failed the check 4 times and the proof 2 times before passing, every time on quantities, erased or reusable parameters, or module qualification, never on the architecture. `bend guide` helps. | easy | fairly easy; the syntax is small, but negation and repeated-variable quirks bite |
| What proofs add | real but narrow: a law can show a rule is sound or complete for all graphs, which a test cannot | none, tests only | none |

What a Bend proof buys here, bluntly: the facts about the model are checked the same way
by all three versions. The concrete law (`model_db_only`) is just the rule evaluated
inside the type checker, four times slower than running it. The general law
(`db_only_sound`) proves a property of the *rule function*. For a filter that is a few
lines long, that guarantee is small next to a table-driven test. It would matter more for
an intricate checker, such as an incremental or optimised one that must agree with a
simple specification, or for proving that a set of rules cannot contradict each other.

## Integration sketch (design only; no crate was edited)

- **Where rules live.** `.canvas/rules/<name>.<engine>`. The first engine would be
  `builtin`: the rule is named only, and Rust implements it. A later one might be `.dl`
  for Datalog. The loader treats `rules/` as a known directory, next to `nodes/`, `edges/`
  and `machines/`.
- **Linking an invariant to a rule.** Today an invariant's `check` prop is free text
  (`docs/canvas-format.md`: "manual, or a short description ... not checked"). Extend it
  with one machine form, `rule:<name>` (for example `rule:db-only`), parsed with `FromStr`
  at the edge into `Check::Manual | Check::Described(String) | Check::Rule(RuleName)`.
  `canvas check` reports `invariant-unknown-rule` when the name has no implementation.
  Severity comes from the invariant node; rules without an invariant node (such as
  single-writer) carry their own.
- **Scope from the model.** A rule reads its scope from the invariant's `constrains`
  edges where it can, instead of hard-coding `svc-db`. For db-only, the governed services
  are the `constrains` targets, and the one allowed owner could be a prop
  (`props.owner = svc-db`). That keeps the rule generic and the model the single source.
- **Engine seam.** In `canvas-core` (or a new `canvas-rules` crate):
  `trait RuleEngine { fn id(&self) -> EngineId; fn run(&self, m: &Model, c: &Conventions, rules: &[RuleRef]) -> Result<Vec<Finding>, RuleError>; }`,
  with a registry keyed by `EngineId`. Results reuse the existing `Finding`
  (`rule`, `severity`, `subject: Option<Ref>`, `message`), so a violation serialises as
  `node:<id>` or `edge:<id>` exactly as `canvas check` findings do now. Add
  `invariant: Option<Id>` and allow several subjects, because a cycle or a
  single-writer clash names more than one element.
- **CLI.** `canvas check --rules` runs the rule pack after the structural checks.
  `--rules=db-only,single-writer` selects rules. `--json` prints the findings array. Exit
  codes follow `canvas check` (findings with severity `must` fail).
- **UI overlay.** Treat a rule run like a layer that touches nothing, only marks. The
  server computes findings for the composed model it already draws and attaches
  `violations: Vec<RuleMark>` (rule, severity) to `DiagramNode` and `DiagramEdge` in
  `canvas-app/src/diagram.rs`, next to `conflicted`. Then `render.rs` adds classes the way
  it adds `conflict`:
  - `.node.violation-must .body { stroke: #ff4fd8; stroke-width: 4; }`, reusing the
    `.conflict` magenta for `must`. Conflict and violation both mean "needs a human".
  - `.violation-should`: the same colour, dashed, like `status-modified`.
  - `.edge.violation-must .route` mirrors `.edge.conflict .route`.
  - `violation-below` on a collapsed container, analogous to `changed-below`, with a
    magenta drop-shadow, because most violations sit on edges deep inside services.
  - When an edge route aggregates several edges (the `count` badge), the route is
    marked if any member is flagged, exactly as `conflict` works now.
  - A "Rules" toggle in the layers panel (`layers_panel`) and a legend swatch beside
    `conflict`. The node tooltip lists the rule messages and the invariant name.

## Reproduce

```sh
# Bend v2.0.40 into a scratch dir (no sudo; BEND_HOME keeps it out of ~/.bend)
export BEND_HOME=/path/to/scratch/bendhome BEND_NO_TELEMETRY=1
curl -fsSL https://bend-lang.com/install.sh -o install.sh   # read it, then:
sh install.sh
# On a CPU without AVX2 the binary dies with SIGILL; run from source instead:
git clone --depth 1 --filter=blob:none --sparse https://github.com/bendlang/bend.git bendsrc
git -C bendsrc sparse-checkout set bend2 guide
git -C bendsrc fetch --depth 1 --filter=blob:none origin tag v2.0.40 && git -C bendsrc checkout v2.0.40
export BEND="bun $PWD/bendsrc/bend2/main.ts"   # or BEND=bend when the binary works

cd spikes/bend2
M=/home/wolfy/code/wt/canvas-base/woofx3/.canvas
python3 run.py $M /tmp/work/real                     # 12 bus-cloudevents findings, exit 1
python3 run.py $M /tmp/work/clean db-only,modules-request,service-has-area,single-writer,max-children,containment-acyclic,service-depends-acyclic   # [] exit 0
python3 inject.py $M /tmp/work/injected-canvas       # copy plus 3 bad edges
python3 run.py /tmp/work/injected-canvas /tmp/work/inj   # 20 findings, exit 1

# proofs (run.py leaves model.bend, graph.bend and rules.bend in the work dir)
cp proofs.bend /tmp/work/real/ && (cd /tmp/work/real && $BEND proofs.bend)   # ALL PROOFS CHECK

# Rust and Datalog versions, built outside the shared target dir
cd rust-compare && CARGO_TARGET_DIR=/tmp/rc-target cargo test --release
CARGO_TARGET_DIR=/tmp/rc-target cargo run --release -- predicates $M
CARGO_TARGET_DIR=/tmp/rc-target cargo run --release -- datalog $M
```

## Files

- `export.py`: `.canvas/` to `model.bend` + `model.index.json`
- `graph.bend`: the Bend types (Node, Edge, Hop, Viol)
- `rules.bend`: the eight rules and a `main` that prints `BEGIN`, `code index` lines, `END`
- `rules.json`: rule code to name, invariant, subject kind and message
- `run.py`: export, run, parse, JSON out
- `inject.py`: copy a model and add three violating edges
- `proofs.bend`: the soundness law and the per-model law
- `rust-compare/`: the same rules as Rust predicates and as crepe Datalog, with tests
- `results/`: the JSON from the real and injected runs

## Not verified

- `--verdict` (the Lean-checked kernel): Lean was not installed.
- A native (clang) Bend build, and GPU execution: no clang or GPU here.
- The release binary on an AVX2 machine: I only saw it crash with SIGILL here.
- Whether Bend's JS output could be made much faster with an indexed node table
  (`Array`) instead of linear list lookups. I expect a large gain, but it is still
  orders of magnitude slower than Rust.
- Claims in the README about checker speed against Lean, Agda and others: read, not
  measured.
