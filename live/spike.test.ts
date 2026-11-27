import { afterAll, beforeAll, expect, test } from "bun:test";
import { Window } from "happy-dom";
import { createApp } from "./server";
import { Diagram } from "./diagram";

type Ev = { t: number; event: string; data: Record<string, string>; bytes: number };
const app = createApp({ port: 0 });
const base = `http://localhost:${app.server.port}`;
afterAll(() => app.stop());

function parse(block: string, t: number): Ev {
  const data: Record<string, string> = {};
  let event = "";
  for (const l of block.split("\n")) {
    if (l.startsWith("event: ")) event = l.slice(7);
    else if (l.startsWith("data: ")) { const [k, ...v] = l.slice(6).split(" "); data[k] = (data[k] ? data[k] + "\n" : "") + v.join(" "); }
  }
  return { t, event, data, bytes: block.length + 2 };
}
async function connect() {
  const ac = new AbortController();
  const res = await fetch(`${base}/stream`, { signal: ac.signal });
  const evs: Ev[] = [];
  (async () => {
    const dec = new TextDecoder(); let buf = "";
    try { for await (const c of res.body!) { buf += dec.decode(c); let i; while ((i = buf.indexOf("\n\n")) >= 0) { const b = buf.slice(0, i); buf = buf.slice(i + 2); if (b.trim()) evs.push(parse(b, performance.now())); } } } catch {}
  })();
  return { evs, close: () => ac.abort() };
}
const post = (ops: unknown[]) => fetch(`${base}/ops`, { method: "POST", body: JSON.stringify({ ops }) }).then((r) => r.json());
const settle = () => Bun.sleep(30);
const ids = (e: Ev[]) => e.flatMap((x) => [...(x.data.elements ?? "").matchAll(/<g id="([^"]+)"/g)].map((m) => m[1])).filter((i) => i !== "nodes" && i !== "edges");

test("50 single ops, then 50-op batch: patch sizes + only changed elements", async () => {
  const s = await connect();
  await settle();
  const initial = s.evs.length; // 2 reconnect-view events (edges, nodes), empty diagram
  await post([{ op: "addNode", id: "n0" }]);
  await settle();
  const sizes: number[] = [];
  for (let i = 1; i < 50; i++) {
    const before = s.evs.length;
    const r = await post([{ op: "addNode", id: `n${i}`, near: `n${Math.floor((i - 1) / 2)}` }]);
    await settle();
    const got = s.evs.slice(before);
    // Only the new node and its new edge are on the wire.
    expect(ids(got).sort()).toEqual([`e-n${Math.floor((i - 1) / 2)}-n${i}`, `n${i}`].sort());
    sizes.push(r.bytes);
  }
  const avg = sizes.reduce((a, b) => a + b) / sizes.length;
  const timing = s.evs.slice(initial + 1).map((e) => e.t);
  const gaps = timing.slice(1).map((t, i) => t - timing[i]);
  console.log(`single ops: avg ${avg.toFixed(0)} B/op (min ${Math.min(...sizes)}, max ${Math.max(...sizes)}), total ${sizes.reduce((a, b) => a + b)} B; arrival gap avg ${(gaps.reduce((a, b) => a + b) / gaps.length).toFixed(1)} ms (includes 30ms settle)`);

  const full = app.diagram.view();
  console.log(`full view at 50 nodes: ${full.nodes.length + full.edges.length} B (excl. SSE framing)`);

  const batch = Array.from({ length: 50 }, (_, i) => ({ op: "addNode", id: `b${i}`, near: `n${i % 50}` }));
  const t0 = performance.now(); const before = s.evs.length;
  const r = await post(batch); await settle();
  const got = s.evs.slice(before);
  console.log(`batch of 50: ${r.bytes} B in ${r.events} SSE events (${(r.bytes / 50).toFixed(0)} B/op), delivered ${(got.at(-1)!.t - t0).toFixed(1)} ms after POST start`);
  expect(ids(got).length).toBe(100); // 50 nodes + 50 edges, nothing else
  s.close();
});

test("reconnect re-sends current view", async () => {
  const s = await connect(); await settle();
  const all = ids(s.evs);
  expect(all.length).toBe(app.diagram.nodes.size + app.diagram.edges.size);
  expect(s.evs.every((e) => e.data.namespace === "svg")).toBe(true);
  console.log(`reconnect: ${s.evs.length} events, ${s.evs.reduce((a, e) => a + e.bytes, 0)} B for ${all.length} elements`);
  s.close();
});

test("partial layout: pinned positions never change", () => {
  const d = new Diagram();
  d.apply([{ op: "addNode", id: "a" }, { op: "addNode", id: "b", near: "a" }, { op: "move", id: "b", x: 500, y: 40 }]);
  const pinned = new Map([...d.nodes].map(([k, n]) => [k, { x: n.x, y: n.y }]));
  for (let i = 0; i < 100; i++) d.apply([{ op: "addNode", id: `x${i}`, near: i % 3 ? "a" : "b" }]);
  for (const [k, p] of pinned) expect({ x: d.nodes.get(k)!.x, y: d.nodes.get(k)!.y }).toEqual(p);
  const pts = [...d.nodes.values()];
  for (let i = 0; i < pts.length; i++) for (let j = i + 1; j < pts.length; j++) expect(Math.hypot(pts[i].x - pts[j].x, pts[i].y - pts[j].y)).toBeGreaterThanOrEqual(105);
});

test("Datastar 1.0.5 morph in happy-dom: svg namespace, identity (transitions), remove", async () => {
  const win = new Window({ url: "http://localhost/" });
  const doc = win.document;
  doc.body.innerHTML = `<svg id="canvas"><g id="viewport"><g id="edges"></g><g id="nodes"></g></g></svg>`;
  // Expose happy-dom's DOM classes (HTMLScriptElement etc.) as globals for the bundle.
  for (const k of Object.getOwnPropertyNames(win)) {
    if (/^(HTML|SVG|DOM|Document|Node|Element|Event|CustomEvent|MutationObserver|Text|Comment|Range|NodeFilter)/.test(k)) { (globalThis as any)[k] = (win as any)[k]; }
  }
  Object.assign(globalThis, { window: win, document: doc });
  // The bundle is an ES module; drop its trailing export statement to run it as a classic script.
  (0, eval)((await Bun.file(import.meta.dir + "/datastar.js").text()).replace(/export\s*\{[^}]*\};?/, ""));
  const patch = (args: Record<string, string>) =>
    doc.dispatchEvent(new (win as any).CustomEvent("datastar-fetch", { detail: { type: "datastar-patch-elements", el: doc.body, argsRaw: args } }));
  const node = (x: number) => `<g id="n1" class="node" style="transform:translate(${x}px,0px)"><circle r="32"/></g>`;
  patch({ selector: "#nodes", mode: "append", namespace: "svg", elements: node(10) });
  await Bun.sleep(20);
  const el = doc.getElementById("n1")!;
  expect(el?.namespaceURI).toBe("http://www.w3.org/2000/svg");
  expect(el.firstElementChild!.namespaceURI).toBe("http://www.w3.org/2000/svg");
  patch({ namespace: "svg", elements: node(200) });
  await Bun.sleep(20);
  expect(doc.getElementById("n1")).toBe(el); // same node => a CSS transition on transform would run
  expect(el.getAttribute("style")).toContain("200px");
  expect(el.namespaceURI).toBe("http://www.w3.org/2000/svg");
  // Pitfall check: the same patch without namespace svg.
  patch({ elements: node(300) });
  await Bun.sleep(20);
  console.log("no-namespace morph of existing <g>: ns =", doc.getElementById("n1")!.namespaceURI, "same node:", doc.getElementById("n1") === el);
  patch({ selector: "#nodes", mode: "append", elements: `<g id="n2"><circle r="5"/></g>` });
  await Bun.sleep(20);
  console.log("no-namespace APPEND of new <g>: ns =", doc.getElementById("n2")?.namespaceURI, doc.getElementById("n2")?.constructor.name);
  patch({ selector: "#n1", mode: "remove" });
  await Bun.sleep(20);
  expect(doc.getElementById("n1")).toBeNull();
});
