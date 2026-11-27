import { cloneModel, type Element, type Model, type Ref } from "./schema";
import { canonical } from "./serialize";

export type ChangeKind = "added" | "modified" | "removed";
// `after` carries the full element so a layer is self-contained (no op replay needed).
export interface Change { kind: ChangeKind; after: Element | null }
export type Diff = Map<Ref, Change>;

function* elements(m: Model): Generator<[Ref, Element]> {
  for (const n of m.nodes.values()) { yield [`node:${n.id}`, n]; }
  for (const e of m.edges.values()) { yield [`edge:${e.id}`, e]; }
}

export function diff(base: Model, branch: Model): Diff {
  const out: Diff = new Map();
  const before = new Map(elements(base));
  const after = new Map(elements(branch));
  for (const [ref, el] of after) {
    const old = before.get(ref);
    if (!old) { out.set(ref, { kind: "added", after: el }); }
    else if (canonical(old) !== canonical(el)) { out.set(ref, { kind: "modified", after: el }); }
  }
  for (const ref of before.keys()) {
    if (!after.has(ref)) { out.set(ref, { kind: "removed", after: null }); }
  }
  return out;
}

export interface Layer { name: string; changes: Diff }
export interface Touch { layer: string; kind: ChangeKind }
export interface Composed {
  // Only touched elements; untouched ones are the base's.
  touched: Map<Ref, { touches: Touch[]; value: Element | null }>;
  conflicts: Ref[];
}

// Layers are applied in order; on a conflict the last layer wins the value but the conflict is flagged.
export function compose(layers: Layer[]): Composed {
  const touched: Composed["touched"] = new Map();
  for (const l of layers) {
    for (const [ref, c] of l.changes) {
      const t = touched.get(ref) ?? { touches: [], value: null };
      t.touches.push({ layer: l.name, kind: c.kind });
      t.value = c.after;
      touched.set(ref, t);
    }
  }
  const conflicts = [...touched].filter(([, t]) => t.touches.length > 1).map(([r]) => r).sort();
  return { touched, conflicts };
}

export function materialize(base: Model, c: Composed): Model {
  const m = cloneModel(base);
  for (const [ref, t] of c.touched) {
    const [kind, id] = [ref.slice(0, 4), ref.slice(5)];
    const store = (kind === "node" ? m.nodes : m.edges) as Map<string, Element>;
    if (t.value === null) { store.delete(id); } else { store.set(id, t.value); }
  }
  return m;
}
