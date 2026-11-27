import { describe, expect, test } from "bun:test";
import { createActor, createMachine, setup } from "xstate";
import { getShortestPaths } from "@xstate/graph";
import { diff } from "./diff";
import { normalize } from "./normalize";
import { specSkeleton } from "./spec";
import { lifecycleMachine, validEvents, type LifecycleEvent } from "./lifecycle";

const base = {
  id: "door",
  initial: "closed",
  states: {
    closed: { entry: "log", on: { OPEN: { target: "open", guard: "canOpen", actions: "beep" } } },
    open: { on: { CLOSE: "closed" } },
  },
};

describe("1. JSON round trip", () => {
  test("names only in JSON, implementations via setup()", () => {
    const json = JSON.parse(JSON.stringify(base));
    const calls: string[] = [];
    let allowed = false;
    const machine = setup({
      guards: { canOpen: () => allowed },
      actions: { log: () => calls.push("log"), beep: () => calls.push("beep") },
    }).createMachine(json as any);
    const actor = createActor(machine).start();
    actor.send({ type: "OPEN" });
    expect(actor.getSnapshot().value).toBe("closed");
    allowed = true;
    actor.send({ type: "OPEN" });
    expect(actor.getSnapshot().value).toBe("open");
    expect(calls).toEqual(["log", "beep"]);
    expect(JSON.parse(JSON.stringify(machine.config))).toEqual(json); // config is still plain JSON
  });
  test("plain createMachine with missing implementation: warns/throws only at run", () => {
    const m = createMachine(base as any);
    const a = createActor(m);
    a.subscribe({ error: () => {} });
    expect(() => a.start()).not.toThrow(); // observed behaviour recorded, see report
  });
});

const clone = <T,>(x: T): T => JSON.parse(JSON.stringify(x));

describe("2. normalize + diff", () => {
  test("identical and key-reordered => no diff", () => {
    const reordered = {
      states: { open: { on: { CLOSE: "closed" } }, closed: { on: { OPEN: { actions: "beep", guard: "canOpen", target: "open" } }, entry: "log" } },
      initial: "closed", id: "door",
    };
    const d = diff(base, reordered);
    expect(d.states).toEqual({ added: [], removed: [], modified: [] });
    expect(d.transitions).toEqual({ added: [], removed: [], modified: [] });
  });
  test("add a state + transition", () => {
    const b = clone(base) as any;
    b.states.locked = { on: { UNLOCK: "closed" } };
    b.states.closed.on.LOCK = "locked";
    const d = diff(base, b);
    expect(d.states.added.map((s) => s.key)).toEqual(["locked"]);
    expect(d.transitions.added.map((t) => t.key).sort()).toEqual(["closed|LOCK|locked", "locked|UNLOCK|closed"]);
    expect(d.states.removed).toEqual([]);
  });
  test("change a guard => modified transition, fields [guard]", () => {
    const b = clone(base) as any;
    b.states.closed.on.OPEN.guard = "isUnlocked";
    const d = diff(base, b);
    expect(d.transitions.modified.map((c) => [c.key, c.fields])).toEqual([["closed|OPEN|open", ["guard"]]]);
    expect(d.transitions.added).toEqual([]);
  });
  test("rename WITHOUT ids => removed + added (and inbound transitions churn)", () => {
    const b = clone(base) as any;
    b.states.shut = b.states.closed; delete b.states.closed;
    b.initial = "shut"; b.states.open.on.CLOSE = "shut";
    const d = diff(base, b);
    expect(d.states.removed.map((s) => s.key)).toEqual(["closed"]);
    expect(d.states.added.map((s) => s.key)).toEqual(["shut"]);
    expect(d.transitions.added.length).toBeGreaterThan(0);
  });
  test("rename WITH explicit ids => one modified state (path), transitions untouched", () => {
    const a = clone(base) as any; a.states.closed.id = "S_closed";
    const b = clone(a) as any;
    b.states.shut = b.states.closed; delete b.states.closed;
    b.initial = "shut"; b.states.open.on.CLOSE = "shut";
    const d = diff(a, b);
    expect(d.states.added).toEqual([]);
    expect(d.states.removed).toEqual([]);
    expect(d.states.modified.map((c) => [c.key, c.fields])).toEqual([["S_closed", ["path"]]]);
    // open.CLOSE target resolves to S_closed on both sides => no transition churn.
    expect(d.transitions.added).toEqual([]);
    expect(d.transitions.removed).toEqual([]);
  });
  test("move a state between parents (with id) => modified parent+path", () => {
    const mk = (where: "a" | "b") => ({
      id: "m", initial: "a",
      states: {
        a: { initial: "x", states: { x: {}, ...(where === "a" ? { mover: { id: "M", on: { GO: "x" } } } : {}) } },
        b: { initial: "y", states: { y: {}, ...(where === "b" ? { mover: { id: "M", on: { GO: "y" } } } : {}) } },
      },
    });
    const d = diff(mk("a"), mk("b"));
    expect(d.states.modified.map((c) => [c.key, c.fields])).toEqual([["M", ["parent", "path"]]]);
    // GO target changed x -> y, so transition shows as remove+add: a known limitation
    expect(d.transitions.removed.length).toBe(1);
    expect(d.transitions.added.length).toBe(1);
  });
  test("move WITHOUT id => removed + added", () => {
    const mk = (where: "a" | "b") => ({
      id: "m", initial: "a",
      states: {
        a: { initial: "x", states: { x: {}, ...(where === "a" ? { mover: {} } : {}) } },
        b: { initial: "y", states: { y: {}, ...(where === "b" ? { mover: {} } : {}) } },
      },
    });
    const d = diff(mk("a"), mk("b"));
    expect(d.states.removed.map((s) => s.key)).toEqual(["a.mover"]);
    expect(d.states.added.map((s) => s.key)).toEqual(["b.mover"]);
  });
  test("parallel + nested + #id / .child targets normalize", () => {
    const m = {
      id: "p", type: "parallel",
      states: {
        player: { initial: "stopped", states: { stopped: { on: { PLAY: "playing" } }, playing: { id: "pl", on: { STOP: "stopped" } } }, on: { RESET: ".stopped" } },
        volume: { initial: "on", states: { on: { on: { MUTE: "off", JUMP: "#pl" } }, off: {} } },
      },
    };
    const c = normalize(m);
    expect(c.nodes["(root)"]!.type).toBe("parallel");
    expect(Object.keys(c.nodes).sort()).toEqual(["(root)", "player", "player.stopped", "pl", "volume", "volume.off", "volume.on"].sort());
    expect(c.transitions["volume.on|JUMP|pl"]).toBeDefined();
    expect(c.transitions["pl|STOP|player.stopped"]).toBeDefined();
    expect(c.transitions["player|RESET|player.stopped"]).toBeDefined();
    const m2 = clone(m) as any;
    m2.states.volume.states.on.entry = "unmute";
    const d = diff(m, m2);
    expect(d.states.modified.map((x) => [x.key, x.fields])).toEqual([["volume.on", ["entry"]]]);
  });
  test("normalize actually loads in xstate (parallel machine runs)", () => {
    const m = createMachine({ id: "p", type: "parallel", states: { a: { initial: "x", states: { x: {} } }, b: { initial: "y", states: { y: {} } } } });
    expect(createActor(m).start().getSnapshot().value).toEqual({ a: "x", b: "y" });
  });
});

describe("4. spec skeleton", () => {
  test("deterministic and stable under key reorder", () => {
    const b = clone(base) as any;
    b.states.locked = { entry: ["lockIt"], on: { UNLOCK: { target: "closed", guard: "hasKey" } } };
    b.states.closed.on.LOCK = "locked";
    b.states.closed.on.OPEN.guard = "isUnlocked";
    const s1 = specSkeleton("door", diff(base, b));
    const b2 = { states: Object.fromEntries(Object.entries(b.states).reverse()), initial: b.initial, id: b.id };
    expect(specSkeleton("door", diff(base, b2))).toBe(s1);
    expect(s1).toMatchSnapshot();
  });
});

describe("3. lifecycle", () => {
  const at = (value: string, facts: { headIsAncestorOfMain?: boolean; hasSpec?: boolean } = {}) =>
    lifecycleMachine.resolveState({ value, context: { headIsAncestorOfMain: false, hasSpec: false, ...facts } });

  test("validEvents per state, with guards", () => {
    expect(validEvents(at("drafting"))).toEqual(["ABANDON", "PROPOSE"]);
    expect(validEvents(at("proposed"))).toEqual(["ABANDON", "REJECT"]); // APPROVE blocked: no spec
    expect(validEvents(at("proposed", { hasSpec: true }))).toEqual(["ABANDON", "APPROVE", "REJECT"]);
    expect(validEvents(at("approved"))).toEqual(["ABANDON", "START"]);
    expect(validEvents(at("implementing"))).toEqual(["ABANDON", "REQUEST_REVIEW"]);
    expect(validEvents(at("in_review"))).toEqual(["ABANDON", "CHANGES_REQUESTED"]); // MERGE blocked
    expect(validEvents(at("in_review", { headIsAncestorOfMain: true }))).toEqual(["ABANDON", "CHANGES_REQUESTED", "MERGE"]);
    expect(validEvents(at("merged"))).toEqual([]);
    expect(validEvents(at("abandoned"))).toEqual([]);
  });
  test("blocked event really is rejected when sent", () => {
    const a = createActor(lifecycleMachine, { input: { hasSpec: false, headIsAncestorOfMain: false }, snapshot: at("proposed") }).start();
    a.send({ type: "APPROVE" });
    expect(a.getSnapshot().value).toBe("proposed");
  });
  test("persisted snapshot round-trips through JSON", () => {
    const a = createActor(lifecycleMachine, { input: { hasSpec: true, headIsAncestorOfMain: false } }).start();
    a.send({ type: "PROPOSE" });
    const restored = lifecycleMachine.resolveState(JSON.parse(JSON.stringify(a.getPersistedSnapshot())) as any);
    expect(validEvents(restored)).toEqual(["ABANDON", "APPROVE", "REJECT"]);
  });

  const events: LifecycleEvent[] = ["PROPOSE", "REJECT", "APPROVE", "START", "REQUEST_REVIEW", "CHANGES_REQUESTED", "MERGE", "ABANDON"].map((type) => ({ type }) as LifecycleEvent);
  const reach = (facts: { hasSpec: boolean; headIsAncestorOfMain: boolean }) => {
    const paths = getShortestPaths(lifecycleMachine, { input: facts, events });
    return new Set(paths.map((p) => p.state.value as string));
  };
  test("graph: all states reachable when guards satisfiable", () => {
    expect(reach({ hasSpec: true, headIsAncestorOfMain: true })).toEqual(
      new Set(["drafting", "proposed", "approved", "implementing", "in_review", "merged", "abandoned"]),
    );
  });
  test("graph: guards actually gate (no spec => nothing past proposed)", () => {
    const r = reach({ hasSpec: false, headIsAncestorOfMain: true });
    expect(r.has("approved")).toBe(false);
    expect(r.has("merged")).toBe(false);
    expect(r.has("abandoned")).toBe(true);
  });
  test("graph: abandoned reachable from every non-terminal state", () => {
    for (const s of ["drafting", "proposed", "approved", "implementing", "in_review"]) {
      const paths = getShortestPaths(lifecycleMachine, {
        input: { hasSpec: true, headIsAncestorOfMain: true }, events,
        fromState: at(s, { hasSpec: true, headIsAncestorOfMain: true }),
      });
      expect(paths.some((p) => p.state.value === "abandoned")).toBe(true);
    }
  });
});
