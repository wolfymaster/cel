// Canonical form of a JSON machine definition, keyed by stable node id.
// Node key = explicit `id` field if present, else the dotted state path.
export type Json = { [k: string]: any };

export interface CNode {
  key: string;
  path: string;
  parent: string | null;
  type: string;
  initial: string | null; // resolved to key
  entry: string[];
  exit: string[];
}
export interface CTransition {
  key: string;
  source: string;
  event: string;
  target: string | null; // resolved to key
  guard: string | null;
  actions: string[];
}
export interface Canonical {
  nodes: Record<string, CNode>;
  transitions: Record<string, CTransition>;
}

const names = (x: any): string[] =>
  x === undefined ? [] : (Array.isArray(x) ? x : [x]).map((a) => (typeof a === "string" ? a : stable(a)));
const guardName = (g: any): string | null => (g === undefined ? null : typeof g === "string" ? g : stable(g));

// JSON.stringify with sorted object keys => key-order independent.
export function stable(v: any): string {
  return JSON.stringify(v, (_, x) =>
    x && typeof x === "object" && !Array.isArray(x)
      ? Object.fromEntries(Object.keys(x).sort().map((k) => [k, x[k]]))
      : x,
  );
}

export function normalize(def: Json): Canonical {
  const nodes: Record<string, CNode> = {};
  const transitions: Record<string, CTransition> = {};
  const byPath = new Map<string, string>(); // path -> key
  const byId = new Map<string, string>(); // explicit id -> key
  const pending: { key: string; path: string; def: Json }[] = [];

  const walk = (d: Json, path: string, parent: string | null) => {
    const key: string = parent === null ? "(root)" : d.id ?? path; // root key is fixed so renaming the machine id is not a diff
    if (nodes[key]) throw new Error(`duplicate node key ${key}`);
    byPath.set(path, key);
    if (d.id) byId.set(d.id, key);
    nodes[key] = {
      key, path, parent,
      type: d.type ?? (d.states ? "compound" : "atomic"),
      initial: null,
      entry: names(d.entry),
      exit: names(d.exit),
    };
    pending.push({ key, path, def: d });
    for (const [name, child] of Object.entries<Json>(d.states ?? {})) {
      walk(child, path ? `${path}.${name}` : name, key);
    }
  };
  walk(def, "", null);

  const resolve = (path: string, t: string): string => {
    if (t.startsWith("#")) return byId.get(t.slice(1)) ?? t; // unresolved ids kept verbatim
    const parentPath = path.includes(".") ? path.slice(0, path.lastIndexOf(".")) : "";
    const full = t.startsWith(".") ? (path ? path + t : t.slice(1)) : parentPath ? `${parentPath}.${t}` : t;
    const k = byPath.get(full);
    if (!k) throw new Error(`unresolvable target ${t} from ${path || "(root)"}`);
    return k;
  };

  for (const { key, path, def: d } of pending) {
    if (typeof d.initial === "string") nodes[key]!.initial = resolve(`${path}.__x`, d.initial);
    const add = (event: string, raw: any) => {
      const list = Array.isArray(raw) ? raw : [raw];
      for (const r of list) {
        const t = typeof r === "string" ? { target: r } : r;
        const target = t.target === undefined ? null : resolve(path, Array.isArray(t.target) ? t.target[0] : t.target);
        let k = `${key}|${event}|${target ?? "-"}`;
        for (let n = 2; transitions[k]; n++) k = `${key}|${event}|${target ?? "-"}#${n}`;
        transitions[k] = { key: k, source: key, event, target, guard: guardName(t.guard), actions: names(t.actions) };
      }
    };
    for (const [ev, raw] of Object.entries(d.on ?? {})) add(ev, raw);
    if (d.always) add("always", d.always);
    for (const [delay, raw] of Object.entries(d.after ?? {})) add(`after:${delay}`, raw);
    for (const [ev, raw] of Object.entries<Json>(d.invoke ? { "done:invoke": d.invoke.onDone ?? [] } : {})) {
      if (raw && (!Array.isArray(raw) || raw.length)) add(ev, raw);
    }
  }
  return { nodes, transitions };
}
