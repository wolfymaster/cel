import type { Model, ReconcileEvent } from "./reconcile";
import { key } from "./reconcile";

export type CodeRef = { path?: string; glob?: string; symbol?: string; anchors: string[] };
export type DriftStatus = "ok" | "drifted" | "moved" | "ambiguous";
export type DriftResult = { status: DriftStatus; detail: string; probable: boolean };

export function resolve(model: Model, ref: Pick<CodeRef, "path" | "glob" | "symbol">): string[] {
  const paths = ref.glob
    ? Object.values(model.nodes).filter((n) => n.kind === "module" && new Bun.Glob(ref.glob!).match(n.path)).map((n) => n.path)
    : ref.path && model.idMap[key(ref.path)]
      ? [ref.path]
      : [];
  return paths.map((p) => (ref.symbol ? model.idMap[key(p, ref.symbol)] : model.idMap[key(p)])).filter(Boolean).sort();
}

// A ref is anchored to the ids it resolved to when the human curated it. Later
// drift is judged against those ids, so a rename that keeps the id is "moved",
// and a ref pointing at a vanished id is "drifted".
export function anchor(model: Model, ref: Omit<CodeRef, "anchors">): CodeRef {
  return { ...ref, anchors: resolve(model, ref) };
}

export function drift(model: Model, ref: CodeRef, events: ReconcileEvent[] = []): DriftResult {
  const now = resolve(model, ref);
  const same = now.length === ref.anchors.length && now.every((id, i) => id === ref.anchors[i]);
  if (same && now.length > 0) {
    return { status: "ok", detail: "", probable: false };
  }
  const alive = ref.anchors.filter((id) => model.nodes[id]);
  if (now.length === 0) {
    if (alive.length === 0) {
      const merged = events.find((e) => e.kind === "module-merged" && ref.anchors.includes(e.id!));
      return { status: "drifted", detail: merged ? `module merged into ${merged.to}` : "anchors gone", probable: false };
    }
    const probable = events.some((e) => alive.includes(e.id!) && e.probable);
    return { status: "moved", detail: alive.map((id) => model.nodes[id].path + (model.nodes[id].name ? `#${model.nodes[id].name}` : "")).join(","), probable };
  }
  if (!ref.glob && alive.length === 1 && now.length === 1 && now[0] !== alive[0]) {
    return { status: "ambiguous", detail: "path now holds a different node", probable: false };
  }
  return { status: "ambiguous", detail: `matches ${now.length}, anchored ${ref.anchors.length}`, probable: false };
}
