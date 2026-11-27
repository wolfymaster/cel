// Server-owned diagram: state, partial layout, element-level rendering.
export type Node = { id: string; label: string; x: number; y: number };
export type Edge = { id: string; from: string; to: string };
export type Op =
  | { op: "addNode"; id: string; label?: string; near?: string }
  | { op: "addEdge"; from: string; to: string }
  | { op: "move"; id: string; x: number; y: number }
  | { op: "removeNode"; id: string };

export type Changes = { added: string[]; changed: string[]; removed: string[] };

const GRID = 110; // node pitch; also min distance between node centres
const RING = [0, 1, 2, 3].flatMap((r) => [0, 45, 90, 135, 180, 225, 270, 315].map((a) => ({ r: r + 1, a })));

export class Diagram {
  nodes = new Map<string, Node>();
  edges = new Map<string, Edge>();

  // Pinned = every node that already has a position. Only the new node gets one.
  // shortcut: ring search + linear free check, O(n) per node; swap for elkjs when edge crossings matter.
  private place(near?: string): { x: number; y: number } {
    const free = (x: number, y: number) =>
      [...this.nodes.values()].every((n) => Math.hypot(n.x - x, n.y - y) >= GRID - 1);
    const anchor = near ? this.nodes.get(near) : undefined;
    if (anchor) {
      for (const { r, a } of RING) {
        const x = anchor.x + Math.cos((a * Math.PI) / 180) * GRID * r;
        const y = anchor.y + Math.sin((a * Math.PI) / 180) * GRID * r;
        if (free(x, y)) return { x: Math.round(x), y: Math.round(y) };
      }
    }
    for (let i = 0; ; i++) {
      const x = 80 + (i % 10) * GRID, y = 80 + Math.floor(i / 10) * GRID;
      if (free(x, y)) return { x, y };
    }
  }

  apply(ops: Op[]): Changes {
    const added = new Set<string>(), changed = new Set<string>(), removed = new Set<string>();
    for (const o of ops) {
      if (o.op === "addNode") {
        if (this.nodes.has(o.id)) throw new Error(`duplicate node ${o.id}`);
        this.nodes.set(o.id, { id: o.id, label: o.label ?? o.id, ...this.place(o.near) });
        added.add(o.id);
        if (o.near && this.nodes.has(o.near)) {
          const e = this.addEdge(o.near, o.id);
          added.add(e.id);
        }
      } else if (o.op === "addEdge") {
        added.add(this.addEdge(o.from, o.to).id);
      } else if (o.op === "move") {
        const n = this.nodes.get(o.id);
        if (!n) throw new Error(`unknown node ${o.id}`);
        n.x = o.x; n.y = o.y;
        if (!added.has(o.id)) changed.add(o.id);
        for (const e of this.edges.values()) if ((e.from === o.id || e.to === o.id) && !added.has(e.id)) changed.add(e.id);
      } else if (o.op === "removeNode") {
        if (!this.nodes.delete(o.id)) throw new Error(`unknown node ${o.id}`);
        added.delete(o.id); changed.delete(o.id); removed.add(o.id);
        for (const e of [...this.edges.values()]) {
          if (e.from === o.id || e.to === o.id) { this.edges.delete(e.id); added.delete(e.id); changed.delete(e.id); removed.add(e.id); }
        }
      }
    }
    return { added: [...added], changed: [...changed], removed: [...removed] };
  }

  private addEdge(from: string, to: string): Edge {
    if (!this.nodes.has(from) || !this.nodes.has(to)) throw new Error(`edge endpoint missing ${from}->${to}`);
    const e = { id: `e-${from}-${to}`, from, to };
    this.edges.set(e.id, e);
    return e;
  }

  // Ids come from the server's own op validation; escape anyway because labels are user text.
  private esc = (s: string) => s.replace(/[&<>"]/g, (c) => `&#${c.charCodeAt(0)};`);

  nodeSvg(n: Node) {
    return `<g id="${this.esc(n.id)}" class="node" style="transform:translate(${n.x}px,${n.y}px)"><circle r="32"/><text>${this.esc(n.label)}</text></g>`;
  }
  edgeSvg(e: Edge) {
    const a = this.nodes.get(e.from)!, b = this.nodes.get(e.to)!;
    return `<g id="${this.esc(e.id)}" class="edge"><line x1="${a.x}" y1="${a.y}" x2="${b.x}" y2="${b.y}"/></g>`;
  }
  view() {
    return {
      edges: `<g id="edges">${[...this.edges.values()].map((e) => this.edgeSvg(e)).join("")}</g>`,
      nodes: `<g id="nodes">${[...this.nodes.values()].map((n) => this.nodeSvg(n)).join("")}</g>`,
    };
  }
}
