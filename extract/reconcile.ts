import type { Extraction } from "./extract";

export type ModelNode = {
  id: string;
  kind: "module" | "symbol";
  path: string;
  name?: string;
  hash?: string;
};
export type Model = {
  nextId: number;
  nodes: Record<string, ModelNode>;
  // Persisted id map: "path" or "path#symbol" -> stable id. Never derived from hashing names.
  idMap: Record<string, string>;
  edges: { from: string; to: string }[];
};
export type GitRename = { from: string; to: string; similarity: number };

export type EventKind =
  | "file-moved" // carried via git -M rename
  | "module-lineage" // carried because most symbols came from a vanished module
  | "module-split" // new module whose symbols mostly came from a surviving one
  | "module-merged" // vanished module whose symbols went to one place
  | "module-removed"
  | "module-added"
  | "symbol-renamed" // same file, same body hash, new name
  | "symbol-moved" // other file, same body hash
  | "symbol-ambiguous" // several equal-hash candidates; nothing carried
  | "symbol-removed"
  | "symbol-added";
export type ReconcileEvent = { kind: EventKind; id?: string; from?: string; to?: string; probable: boolean };

export const emptyModel = (): Model => ({ nextId: 1, nodes: {}, idMap: {}, edges: [] });
export const key = (path: string, name?: string) => (name === undefined ? path : `${path}#${name}`);

export function gitRenames(dir: string, from: string, to: string): GitRename[] {
  const r = Bun.spawnSync(["git", "-C", dir, "diff", "-M", "--name-status", from, to]);
  if (r.exitCode !== 0) {
    throw new Error(`git diff failed: ${r.stderr.toString()}`);
  }
  const renames: GitRename[] = [];
  for (const line of r.stdout.toString().split("\n")) {
    const [status, a, b] = line.split("\t");
    if (status?.startsWith("R")) {
      renames.push({ from: a, to: b, similarity: Number(status.slice(1)) });
    }
  }
  return renames;
}

function majority(tally: Map<string, number>, total: number): string | undefined {
  const best = [...tally].sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))[0];
  return best && best[1] * 2 >= total ? best[0] : undefined;
}

export function reconcile(prev: Model, ext: Extraction, renames: GitRename[]): { model: Model; events: ReconcileEvent[] } {
  const next: Model = { nextId: prev.nextId, nodes: {}, idMap: {}, edges: [] };
  const events: ReconcileEvent[] = [];
  const mint = () => `n${next.nextId++}`;
  const files = new Set(ext.modules);
  const renamedFrom = new Map(renames.map((r) => [r.to, r.from]));
  const renamedAway = new Set(renames.map((r) => r.from));
  const claimed = new Set<string>(); // prev ids carried into next
  const modId = new Map<string, string>(); // new path -> id
  const oldPathOf = new Map<string, string>(); // new path -> prev path (carried modules)

  // 1. modules: same path, or git rename
  for (const p of ext.modules) {
    const old = renamedFrom.get(p) ?? (renamedAway.has(p) ? undefined : p);
    const id = old ? prev.idMap[old] : undefined;
    if (!old || !id || claimed.has(id) || (old !== p && files.has(old) && !renamedAway.has(old))) {
      continue;
    }
    claimed.add(id);
    modId.set(p, id);
    oldPathOf.set(p, old);
    if (old !== p) {
      events.push({ kind: "file-moved", id, from: old, to: p, probable: false });
    }
  }

  // 2. symbols: same name in a carried module, then body-hash matching
  const prevSyms = Object.values(prev.nodes).filter((n) => n.kind === "symbol");
  const symId = new Map<string, string>(); // new key -> id
  const origin = new Map<string, string>(); // new key -> prev path
  const claimedSym = new Set<string>();
  const carry = (s: { path: string; name: string }, prevNode: ModelNode) => {
    symId.set(key(s.path, s.name), prevNode.id);
    origin.set(key(s.path, s.name), prevNode.path);
    claimedSym.add(prevNode.id);
  };
  for (const s of ext.symbols) {
    const old = oldPathOf.get(s.path);
    const id = old ? prev.idMap[key(old, s.name)] : undefined;
    if (id) {
      carry(s, prev.nodes[id]);
    }
  }
  const newLeft = ext.symbols.filter((s) => !symId.has(key(s.path, s.name)));
  const prevLeft = prevSyms.filter((n) => !claimedSym.has(n.id));
  const byHash = <T extends { hash?: string }>(xs: T[]) => {
    const m = new Map<string, T[]>();
    for (const x of xs) {
      m.set(x.hash!, [...(m.get(x.hash!) ?? []), x]);
    }
    return m;
  };
  const prevByHash = byHash(prevLeft);
  for (const [h, us] of byHash(newLeft)) {
    const ps = prevByHash.get(h) ?? [];
    const pairs: [(typeof us)[number], ModelNode][] = [];
    if (us.length === 1 && ps.length === 1) {
      pairs.push([us[0], ps[0]]);
    } else if (ps.length > 0) {
      for (const u of us) {
        const same = ps.filter((p) => p.path === (oldPathOf.get(u.path) ?? u.path));
        const rivals = us.filter((v) => (oldPathOf.get(v.path) ?? v.path) === (oldPathOf.get(u.path) ?? u.path));
        if (same.length === 1 && rivals.length === 1) {
          pairs.push([u, same[0]]);
        } else {
          events.push({ kind: "symbol-ambiguous", from: ps.map((p) => key(p.path, p.name)).join(","), to: key(u.path, u.name), probable: true });
        }
      }
    }
    for (const [u, p] of pairs) {
      carry(u, p);
      const sameFile = (oldPathOf.get(u.path) ?? u.path) === p.path;
      events.push({
        kind: sameFile ? "symbol-renamed" : "symbol-moved",
        id: p.id,
        from: key(p.path, p.name),
        to: key(u.path, u.name),
        probable: true,
      });
    }
  }

  // 3. modules with no path/git match: carry by symbol lineage, else new
  const symsByModule = new Map<string, string[]>();
  for (const s of ext.symbols) {
    symsByModule.set(s.path, [...(symsByModule.get(s.path) ?? []), key(s.path, s.name)]);
  }
  for (const p of ext.modules) {
    if (modId.has(p)) {
      continue;
    }
    const keys = symsByModule.get(p) ?? [];
    const tally = new Map<string, number>();
    for (const k of keys) {
      const o = origin.get(k);
      if (o) {
        tally.set(o, (tally.get(o) ?? 0) + 1);
      }
    }
    const src = majority(tally, keys.length);
    const srcId = src ? prev.idMap[src] : undefined;
    if (src && srcId && !files.has(src) && !claimed.has(srcId)) {
      claimed.add(srcId);
      modId.set(p, srcId);
      events.push({ kind: "module-lineage", id: srcId, from: src, to: p, probable: true });
    } else {
      const id = mint();
      modId.set(p, id);
      events.push(src ? { kind: "module-split", id, from: src, to: p, probable: true } : { kind: "module-added", id, to: p, probable: false });
    }
  }

  // 4. removals and new symbols
  const where = new Map<string, Map<string, number>>(); // prev module path -> new module path tally
  const total = new Map<string, number>();
  for (const [k, id] of symId) {
    const o = prev.nodes[id].path;
    const t = where.get(o) ?? new Map<string, number>();
    const np = k.slice(0, k.indexOf("#"));
    t.set(np, (t.get(np) ?? 0) + 1);
    where.set(o, t);
  }
  for (const n of prevSyms) {
    total.set(n.path, (total.get(n.path) ?? 0) + 1);
  }
  for (const n of Object.values(prev.nodes)) {
    if (n.kind === "module" && !claimed.has(n.id)) {
      const dest = majority(where.get(n.path) ?? new Map(), total.get(n.path) ?? 0);
      events.push(dest ? { kind: "module-merged", id: n.id, from: n.path, to: dest, probable: true } : { kind: "module-removed", id: n.id, from: n.path, probable: false });
    }
    if (n.kind === "symbol" && !claimedSym.has(n.id)) {
      events.push({ kind: "symbol-removed", id: n.id, from: key(n.path, n.name), probable: false });
    }
  }

  // 5. assemble
  for (const p of ext.modules) {
    const id = modId.get(p)!;
    next.nodes[id] = { id, kind: "module", path: p };
    next.idMap[key(p)] = id;
  }
  for (const s of ext.symbols) {
    const k = key(s.path, s.name);
    let id = symId.get(k);
    if (!id) {
      id = mint();
      events.push({ kind: "symbol-added", id, to: k, probable: false });
    }
    next.nodes[id] = { id, kind: "symbol", path: s.path, name: s.name, hash: s.hash };
    next.idMap[k] = id;
  }
  next.edges = ext.imports.map((e) => ({ from: modId.get(e.from)!, to: modId.get(e.to)! }));
  return { model: next, events };
}
