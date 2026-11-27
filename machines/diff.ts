import { type Canonical, type CNode, type CTransition, normalize, stable, type Json } from "./normalize";

export interface Change<T> { key: string; before: T; after: T; fields: string[] }
export interface MachineDiff {
  states: { added: CNode[]; removed: CNode[]; modified: Change<CNode>[] };
  transitions: { added: CTransition[]; removed: CTransition[]; modified: Change<CTransition>[] };
}

function diffMap<T extends { key: string }>(a: Record<string, T>, b: Record<string, T>, ignore: string[] = []) {
  const keys = (o: Record<string, T>) => Object.keys(o).sort();
  const added = keys(b).filter((k) => !(k in a)).map((k) => b[k]!);
  const removed = keys(a).filter((k) => !(k in b)).map((k) => a[k]!);
  const modified: Change<T>[] = [];
  for (const k of keys(a)) {
    if (!(k in b)) continue;
    const fields = Object.keys(a[k]!).filter((f) => !ignore.includes(f) && stable((a[k] as any)[f]) !== stable((b[k] as any)[f])).sort();
    if (fields.length) modified.push({ key: k, before: a[k]!, after: b[k]!, fields });
  }
  return { added, removed, modified };
}

export const diffCanonical = (a: Canonical, b: Canonical): MachineDiff => ({
  states: diffMap(a.nodes, b.nodes),
  transitions: diffMap(a.transitions, b.transitions),
});
export const diff = (a: Json, b: Json) => diffCanonical(normalize(a), normalize(b));
