import { ServerSentEventGenerator as SSE } from "@starfederation/datastar-sdk/web";
import { Diagram, type Changes, type Op } from "./diagram";

export type PatchLog = { t: number; bytes: number; events: number };

// Datastar wire frame size for one patch call (what the SDK emits).
const frame = (lines: string[]) => lines.join("").length;

export function createApp(opts: { port: number }) {
  const d = new Diagram();
  const subs = new Set<SSE>();
  const log: PatchLog[] = [];

  // Patches only the touched elements; added ones are appended to their layer, changed ones morph by id.
  function patchesFor(c: Changes, g: SSE): string[][] {
    const out: string[][] = [];
    const ns = { namespace: "svg" as const };
    const isEdge = (id: string) => d.edges.has(id);
    const addedNodes = c.added.filter((i) => d.nodes.has(i)).map((i) => d.nodeSvg(d.nodes.get(i)!));
    const addedEdges = c.added.filter(isEdge).map((i) => d.edgeSvg(d.edges.get(i)!));
    const changed = c.changed.map((i) => (d.nodes.has(i) ? d.nodeSvg(d.nodes.get(i)!) : d.edgeSvg(d.edges.get(i)!)));
    if (addedEdges.length) out.push(g.patchElements(addedEdges.join(""), { selector: "#edges", mode: "append", ...ns }) as string[]);
    if (addedNodes.length) out.push(g.patchElements(addedNodes.join(""), { selector: "#nodes", mode: "append", ...ns }) as string[]);
    if (changed.length) out.push(g.patchElements(changed.join(""), ns) as string[]);
    for (const id of c.removed) out.push(g.patchElements("", { selector: `#${CSS_ID(id)}`, mode: "remove" }) as string[]);
    return out;
  }
  const CSS_ID = (id: string) => id.replace(/[^\w-]/g, "");

  const server = Bun.serve({
    port: opts.port,
    idleTimeout: 0,
    async fetch(req) {
      const url = new URL(req.url);
      if (url.pathname === "/") return new Response(Bun.file(import.meta.dir + "/index.html"));
      if (url.pathname === "/datastar.js") return new Response(Bun.file(import.meta.dir + "/datastar.js"), { headers: { "content-type": "text/javascript" } });
      if (url.pathname === "/stream") {
        return SSE.stream(
          (g) => {
            // Reconnect: re-send the whole current view; morph-by-id makes it idempotent.
            const v = d.view();
            g.patchElements(v.edges, { namespace: "svg" });
            g.patchElements(v.nodes, { namespace: "svg" });
            subs.add(g);
            req.signal.addEventListener("abort", () => subs.delete(g));
          },
          { keepalive: true },
        );
      }
      if (url.pathname === "/ops" && req.method === "POST") {
        let ops: Op[];
        try { ops = ((await req.json()) as { ops: Op[] }).ops; } catch { return Response.json({ error: { code: "bad_json", message: "invalid body" } }, { status: 400 }); }
        let c: Changes;
        try { c = d.apply(ops); } catch (e) { return Response.json({ error: { code: "bad_op", message: String(e) } }, { status: 422 }); }
        let bytes = 0, events = 0;
        for (const g of subs) {
          const frames = patchesFor(c, g);
          events = frames.length;
          bytes = frames.reduce((s, f) => s + frame(f), 0);
        }
        log.push({ t: performance.now(), bytes, events });
        return Response.json({ ok: true, bytes, events, changes: c });
      }
      if (url.pathname === "/state") return Response.json({ nodes: [...d.nodes.values()], edges: [...d.edges.values()], log });
      return new Response("not found", { status: 404 });
    },
  });
  return { server, diagram: d, log, stop: () => server.stop(true) };
}

if (import.meta.main) {
  const app = createApp({ port: Number(Bun.env.PORT ?? 3000) });
  console.log(`http://localhost:${app.server.port}`);
}
