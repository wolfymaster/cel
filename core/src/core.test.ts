import { describe, expect, test } from "bun:test";
import fc from "fast-check";
import { mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import {
  applyOps, canonical, compose, deserialize, diff, emptyModel, materialize, serialize, validate,
  type Model, type Op, type Layer, type OpErrorCode,
} from "./index";

const RUNS = { numRuns: 300 };
const nid = fc.constantFrom("a", "b", "c", "d", "e");
const parent = fc.oneof({ weight: 2, arbitrary: fc.constant(null) }, { weight: 1, arbitrary: nid });
const eid = fc.constantFrom("x", "y", "z");
const node = fc.record({
  id: nid,
  kind: fc.constantFrom("system", "service"),
  name: fc.constantFrom("", "N1", "N2"),
  parent_id: parent,
  tags: fc.subarray(["t1", "t2"]),
  contract: fc.constantFrom("", "c1"),
  code_refs: fc.array(fc.record({ path: fc.constantFrom("a.ts", "b.ts"), symbol: fc.constantFrom("f", "g") }), { maxLength: 2 }),
});
const edge = fc.record({ id: eid, from: nid, to: nid, kind: fc.constantFrom("calls", "reads"), label: fc.constantFrom("", "l") });
const op: fc.Arbitrary<Op> = fc.oneof(
  node.map((n): Op => ({ op: "add_node", node: n })),
  fc.record({ op: fc.constant("update_node" as const), id: nid, patch: fc.record({ name: fc.constantFrom("", "N3") }, { requiredKeys: [] }).chain((p) => parent.map((parent_id) => ({ ...p, parent_id }))) }),
  nid.map((id): Op => ({ op: "remove_node", id })),
  edge.map((e): Op => ({ op: "add_edge", edge: e })),
  eid.map((id): Op => ({ op: "remove_edge", id })),
);
const ops = fc.array(op, { maxLength: 24 });

// Keeps only ops that succeed one by one, so the result is always a valid model.
function evolve(base: Model, list: Op[]): Model {
  let m = base;
  for (const o of list) { const r = applyOps(m, [o]); if (r.ok) { m = r.model; } }
  return m;
}
const model = ops.map((l) => evolve(emptyModel(), l));
const text = (m: Model) => [...serialize(m)];

describe("applyOps", () => {
  test("P1 one-at-a-time equals one batch (incl. failure index), input untouched", () => {
    fc.assert(fc.property(model, ops, (base, list) => {
      const before = text(base);
      const batch = applyOps(base, list);
      let cur = base;
      let stepFail: { index: number; code: string } | null = null;
      for (const [i, o] of list.entries()) {
        const r = applyOps(cur, [o]);
        if (!r.ok) { stepFail = { index: i, code: r.code }; break; }
        cur = r.model;
      }
      expect(text(base)).toEqual(before);
      if (batch.ok) { expect(stepFail).toBeNull(); expect(text(cur)).toEqual(text(batch.model)); }
      else { expect(stepFail).toEqual({ index: batch.index, code: batch.code }); }
    }), RUNS);
  });

  test("results are always valid models; both outcomes occur", () => {
    let ok = 0, bad = 0;
    fc.assert(fc.property(model, ops, (base, list) => {
      const r = applyOps(base, list);
      if (r.ok) { ok++; expect(validate(r.model)).toEqual([]); } else { bad++; }
    }), RUNS);
    expect(ok).toBeGreaterThan(20);
    expect(bad).toBeGreaterThan(20);
  });

  test("rejections table", () => {
    const n = (id: string, parent_id: string | null = null) => ({ id, kind: "k", name: "", parent_id, tags: [], contract: "", code_refs: [] });
    const e = { id: "e1", from: "a", to: "b", kind: "k", label: "" };
    const base = evolve(emptyModel(), [{ op: "add_node", node: n("a") }, { op: "add_node", node: n("b", "a") }, { op: "add_edge", edge: e }]);
    const cases: [string, unknown[], OpErrorCode][] = [
      ["unknown update", [{ op: "update_node", id: "q", patch: {} }], "unknown_id"],
      ["dup node", [{ op: "add_node", node: n("a") }], "duplicate_id"],
      ["dup edge", [{ op: "add_edge", edge: e }], "duplicate_id"],
      ["cycle", [{ op: "update_node", id: "a", patch: { parent_id: "b" } }], "cycle"],
      ["self parent", [{ op: "update_node", id: "a", patch: { parent_id: "a" } }], "cycle"],
      ["dangling", [{ op: "add_edge", edge: { ...e, id: "e2", to: "q" } }], "dangling_edge"],
      ["remove w/ children", [{ op: "remove_node", id: "a" }], "has_children"],
      ["remove w/ edges", [{ op: "remove_node", id: "b" }], "has_edges"],
      ["bad shape", [{ op: "add_node", node: { id: "../x" } }], "invalid_op"],
      ["second op fails, first rolled back", [{ op: "add_node", node: n("c") }, { op: "remove_edge", id: "nope" }], "unknown_id"],
    ];
    for (const [name, list, code] of cases) {
      const r = applyOps(base, list);
      expect(r.ok, name).toBe(false);
      if (!r.ok) { expect(r.code, name).toBe(code); }
      expect(text(base).length).toBe(3);
    }
  });
});

describe("diff / compose", () => {
  test("P3 diff round-trips: patch(base, diff) == branch; diff only names touched elements", () => {
    fc.assert(fc.property(model, ops, (base, list) => {
      const branch = evolve(base, list);
      const d = diff(base, branch);
      expect(text(materialize(base, compose([{ name: "L", changes: d }])))).toEqual(text(branch));
      expect(diff(base, base).size).toBe(0);
      const r = applyOps(base, list);
      if (r.ok) { expect(text(r.model)).toEqual(text(materialize(base, compose([{ name: "L", changes: diff(base, r.model) }])))); }
    }), RUNS);
  });

  test("P2 compose(base,[layer]) reproduces the branch, no conflicts", () => {
    fc.assert(fc.property(model, ops, (base, list) => {
      const branch = evolve(base, list);
      const c = compose([{ name: "L", changes: diff(base, branch) }]);
      expect(text(materialize(base, c))).toEqual(text(branch));
      expect(c.conflicts).toEqual([]);
    }), RUNS);
  });

  test("P4 disjoint layers commute; overlapping report exactly the shared refs", () => {
    let disjoint = 0, overlap = 0, semanticallyBroken = 0;
    fc.assert(fc.property(model, ops, ops, (base, oa, ob) => {
      const A: Layer = { name: "A", changes: diff(base, evolve(base, oa)) };
      const B: Layer = { name: "B", changes: diff(base, evolve(base, ob)) };
      const shared = [...A.changes.keys()].filter((r) => B.changes.has(r)).sort();
      const ab = compose([A, B]);
      const ba = compose([B, A]);
      expect(ab.conflicts).toEqual(shared);
      expect(ba.conflicts).toEqual(shared);
      if (shared.length === 0) {
        disjoint++;
        const m = materialize(base, ab);
        expect(text(m)).toEqual(text(materialize(base, ba)));
        if (validate(m).length) { semanticallyBroken++; }
      } else { overlap++; }
    }), { numRuns: 1000 });
    expect(disjoint).toBeGreaterThan(20);
    expect(overlap).toBeGreaterThan(20);
    console.log(`P4 stats: disjoint=${disjoint} overlap=${overlap} disjoint-but-invalid=${semanticallyBroken}`);
  });
});

describe("serialization", () => {
  test("P5 deterministic (insertion order irrelevant), sorted keys, roundtrips", () => {
    fc.assert(fc.property(model, fc.infiniteStream(fc.nat()), (m, _s) => {
      const files = serialize(m);
      const rev: Model = { nodes: new Map([...m.nodes].reverse()), edges: new Map([...m.edges].reverse()) };
      expect([...serialize(rev)]).toEqual([...files]);
      for (const t of files.values()) {
        const keys = Object.keys(JSON.parse(t));
        expect(keys).toEqual([...keys].sort());
        expect(t.endsWith("}\n")).toBe(true);
      }
      const back = deserialize(files);
      expect(back.ok).toBe(true);
      if (back.ok) { expect([...serialize(back.model)]).toEqual([...files]); }
    }), RUNS);
  });

  test("deserialize rejects bad input", () => {
    const bad = (p: string, t: string) => deserialize(new Map([[p, t]])).ok;
    expect(bad(".canvas/nodes/a.json", "{")).toBe(false);
    expect(bad(".canvas/nodes/a.json", canonical({ id: "b" }))).toBe(false);
    expect(bad("other/x.json", "{}")).toBe(false);
    expect(bad(".canvas/edges/x.json", canonical({ id: "x", from: "a", to: "b", kind: "k", label: "" }))).toBe(false); // dangling
  });

  test("disk roundtrip", () => {
    const dir = mkdtempSync(join(import.meta.dir, "..", ".tmp-"));
    try {
      const m = evolve(emptyModel(), fc.sample(ops, { numRuns: 1, seed: 7 })[0]!.concat(
        [{ op: "add_node", node: { id: "a", kind: "k", name: "A", parent_id: null, tags: ["x"], contract: "c", code_refs: [{ path: "p", symbol: "s" }] } }]));
      for (const [p, t] of serialize(m)) { mkdirSync(join(dir, p, ".."), { recursive: true }); writeFileSync(join(dir, p), t); }
      const read = new Map<string, string>();
      for (const sub of ["nodes", "edges"]) {
        const d = join(dir, ".canvas", sub);
        for (const f of (() => { try { return readdirSync(d); } catch { return []; } })()) { read.set(`.canvas/${sub}/${f}`, readFileSync(join(d, f), "utf8")); }
      }
      const back = deserialize(read);
      expect(back.ok).toBe(true);
      if (back.ok) { expect(text(back.model)).toEqual(text(m)); }
    } finally { rmSync(dir, { recursive: true, force: true }); }
  });
});
