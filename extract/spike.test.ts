import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { rmSync } from "node:fs";
import { join } from "node:path";
import { anchor, drift, type CodeRef, type DriftStatus } from "./drift";
import { extract } from "./extract";
import { commit, makeRepo, steps } from "./fixture";
import { emptyModel, gitRenames, reconcile, type Model, type ReconcileEvent } from "./reconcile";

const ROOT = join(import.meta.dir, ".tmp");
type Snap = { model: Model; events: ReconcileEvent[]; sha: string; ms: number; drift: DriftStatus[]; renames: number };
const snaps: Snap[] = [];
let refs: CodeRef[] = [];
const refSpecs = [
  { path: "src/auth/login.ts" }, // A
  { path: "src/util/format.ts", symbol: "formatMoney" }, // B
  { path: "src/util/mathx.ts", symbol: "lerp" }, // C
  { glob: "src/util/*.ts" }, // D
  { path: "src/util/bigutil.ts", symbol: "b2" }, // E
  { path: "src/util/tiny2.ts", symbol: "t2a" }, // F
  { path: "src/util/tiny2.ts" }, // G
  { path: "src/util/tiny1.ts" }, // H
];

beforeAll(() => {
  const dir = makeRepo(ROOT);
  let prevSha = "";
  let prev = emptyModel();
  steps.forEach((step, i) => {
    step.apply(dir);
    const sha = commit(dir, step.name);
    const t = performance.now();
    const renames = i === 0 ? [] : gitRenames(dir, prevSha, sha);
    const { model, events } = reconcile(prev, extract(dir), renames);
    const ms = performance.now() - t;
    if (i === 0) {
      refs = refSpecs.map((s) => anchor(model, s));
    }
    snaps.push({ model, events, sha, ms, renames: renames.length, drift: refs.map((r) => drift(model, r, events).status) });
    prev = model;
    prevSha = sha;
  });
});
afterAll(() => rmSync(ROOT, { recursive: true, force: true }));

// prev key -> expected new key (null = gone). Anything unlisted must keep its key.
const truth: Record<number, Record<string, string | null | (string | null)[]>> = {
  1: { "src/util/format.ts": "src/util/formatting.ts", "src/util/format.ts#formatDate": "src/util/formatting.ts#formatDate", "src/util/format.ts#formatMoney": "src/util/formatting.ts#formatMoney" },
  2: Object.fromEntries(["", "#login", "#logout", "#Session"].map((s) => [`src/auth/login.ts${s}`, `src/core/auth/login.ts${s}`])),
  3: { "src/util/formatting.ts#formatMoney": "src/util/formatting.ts#formatCurrency" },
  4: { "src/util/mathx.ts#lerp": null },
  5: Object.fromEntries(["b1", "b2", "b3"].map((s) => [`src/util/bigutil.ts#${s}`, `src/util/bigutil_b.ts#${s}`])),
  6: {
    // merge: git picks which source "becomes" tiny.ts; either survivor is right as long as exactly one does
    "src/util/tiny1.ts": ["src/util/tiny.ts", null],
    "src/util/tiny2.ts": ["src/util/tiny.ts", null],
    ...Object.fromEntries(["t1a", "t1b", "t2a", "t2b"].flatMap((s) => [[`src/util/${s.startsWith("t1") ? "tiny1" : "tiny2"}.ts#${s}`, `src/util/tiny.ts#${s}`]])),
  },
  7: {},
  8: { "src/util/strx.ts#slugify": "src/util/strx.ts#toSlug" }, // human truth; heuristic expected to miss
};
const knownMisses = new Set(["8:src/util/strx.ts#slugify"]);

type Score = { correct: number; lost: number; wrong: number; misses: string[] };
const tally: Score = { correct: 0, lost: 0, wrong: 0, misses: [] };
function score(i: number): Score {
  const prev = snaps[i - 1].model;
  const next = snaps[i].model;
  const s: Score = { correct: 0, lost: 0, wrong: 0, misses: [] };
  for (const [k, id] of Object.entries(prev.idMap)) {
    const want = k in truth[i] ? truth[i][k] : k;
    const got = next.nodes[id] ? (next.nodes[id].kind === "module" ? next.nodes[id].path : `${next.nodes[id].path}#${next.nodes[id].name}`) : null;
    if (Array.isArray(want) ? want.includes(got) : got === want) {
      s.correct++;
    } else if (got === null) {
      s.lost++;
      s.misses.push(`${i}:${k} lost`);
    } else {
      s.wrong++;
      s.misses.push(`${i}:${k} -> ${got} (want ${want})`);
    }
  }
  return s;
}

describe("id carry per commit", () => {
  for (let i = 1; i < steps.length; i++) {
    test(steps[i].name, () => {
      const s = score(i);
      for (const k of Object.keys(truth[i] ?? {})) {
        expect(k).toBeTruthy();
      }
      const unexpected = s.misses.filter((m) => !knownMisses.has(m.split(" ")[0]));
      tally.correct += s.correct;
      tally.lost += s.lost;
      tally.wrong += s.wrong;
      tally.misses.push(...s.misses);
      expect(unexpected).toEqual([]);
    });
  }
});

describe("events", () => {
  test("merge: exactly one of the two merged modules keeps its id", () => {
    const survivors = ["src/util/tiny1.ts", "src/util/tiny2.ts"].filter((k) => snaps[6].model.nodes[snaps[5].model.idMap[k]]);
    expect(survivors.length).toBe(1);
  });
  const kinds = (i: number) => snaps[i].events.map((e) => e.kind);
  const table: [number, string, string][] = [
    [1, "file-moved", "src/util/format.ts"],
    [2, "file-moved", "src/auth/login.ts"],
    [3, "symbol-renamed", "src/util/formatting.ts#formatMoney"],
    [4, "symbol-removed", "src/util/mathx.ts#lerp"],
    [5, "module-split", "src/util/bigutil.ts"],
    [5, "symbol-moved", "src/util/bigutil.ts#b1"],
    [6, "module-merged", ""],
    [7, "module-added", ""],
  ];
  for (const [i, kind, from] of table) {
    test(`${steps[i].name}: ${kind}`, () => {
      expect(snaps[i].events.some((e) => e.kind === kind && (from === "" || e.from === from))).toBe(true);
    });
  }
  test("symbol rename is reported as probable, not remove+add", () => {
    expect(kinds(3)).not.toContain("symbol-removed");
    expect(snaps[3].events.find((e) => e.kind === "symbol-renamed")!.probable).toBe(true);
  });
  test("rename with body edit degrades to remove+add (known weakness)", () => {
    expect(kinds(8)).toContain("symbol-removed");
    expect(kinds(8)).toContain("symbol-added");
  });
});

describe("drift per commit", () => {
  // columns: A login, B formatMoney, C lerp, D util glob, E b2, F t2a, G tiny2 module, H tiny1 module (G/H: exactly one survives a merge)
  const o = "ok", m = "moved", d = "drifted", a = "ambiguous";
  const table: DriftStatus[][] = [
    [o, o, o, o, o, o, o, o], // c1
    [o, m, o, o, o, o, o, o], // c2 rename in same dir keeps glob ok
    [m, m, o, o, o, o, o, o], // c3
    [m, m, o, o, o, o, o, o], // c4 symbol renamed, id kept
    [m, m, d, o, o, o, o, o], // c5
    [m, m, d, a, m, o, o, o], // c6
    [m, m, d, a, m, m, d, d], // c7
    [m, m, d, a, m, m, d, d], // c8
    [m, m, d, a, m, m, d, d], // c9
  ] as DriftStatus[][];
  steps.forEach((s, i) => {
    test(s.name, () => {
      const got = [...snaps[i].drift];
      const want = [...table[i]];
      if (i >= 6) {
        // merge: exactly one of G/H is "moved" (the survivor), the other "drifted"
        expect([got[6], got[7]].sort()).toEqual(["drifted", "moved"]);
        got.splice(6);
        want.splice(6);
      }
      expect(got).toEqual(want);
    });
  });
});

test("ids are stable and unique", () => {
  for (const s of snaps) {
    expect(new Set(Object.values(s.model.idMap)).size).toBe(Object.keys(s.model.idMap).length);
  }
  expect(snaps[0].model.idMap["src/app.ts"]).toBe(snaps[8].model.idMap["src/app.ts"]);
});

test("import edges follow carried ids", () => {
  const e = snaps[2].model.edges;
  const login = snaps[2].model.idMap["src/core/auth/login.ts"];
  const app = snaps[2].model.idMap["src/app.ts"];
  expect(e).toContainEqual({ from: app, to: login });
});

test("summary", () => {
  console.log(`carry totals: correct=${tally.correct} lost=${tally.lost} wrong=${tally.wrong}`);
  console.log(tally.misses.join("\n"));
  console.log(`reconcile ms per commit: ${snaps.map((s) => s.ms.toFixed(0)).join(", ")}`);
  console.log(`git renames per commit: ${snaps.map((s) => s.renames).join(", ")}`);
  for (const i of [5, 6]) console.log(steps[i].name, JSON.stringify(snaps[i].events.filter((e) => /module|ambig/.test(e.kind))));
  expect(tally.wrong).toBe(0);
});
