import { type Edge, EdgeSchema, emptyModel, type Model, type Node, NodeSchema } from "./schema";
import { validate } from "./ops";

const sortKeys = (v: unknown): unknown =>
  Array.isArray(v)
    ? v.map(sortKeys)
    : v !== null && typeof v === "object"
      ? Object.fromEntries(Object.keys(v).sort().map((k) => [k, sortKeys((v as Record<string, unknown>)[k])]))
      : v;

// Sorted keys, 2-space indent, trailing newline: stable, line-diffable text.
export const canonical = (v: unknown): string => JSON.stringify(sortKeys(v), null, 2) + "\n";

const ROOT = ".canvas";
const PATH = new RegExp(`^${ROOT}/(nodes|edges)/([A-Za-z0-9][A-Za-z0-9_-]*)\\.json$`);

export function serialize(m: Model): Map<string, string> {
  const files = new Map<string, string>();
  for (const n of m.nodes.values()) { files.set(`${ROOT}/nodes/${n.id}.json`, canonical(n)); }
  for (const e of m.edges.values()) { files.set(`${ROOT}/edges/${e.id}.json`, canonical(e)); }
  return new Map([...files].sort(([a], [b]) => (a < b ? -1 : 1)));
}

export type ParseResult = { ok: true; model: Model } | { ok: false; error: string };

export function deserialize(files: Map<string, string>): ParseResult {
  const m = emptyModel();
  for (const [path, text] of files) {
    const hit = PATH.exec(path);
    if (!hit) { return { ok: false, error: `unexpected path ${path}` }; }
    let json: unknown;
    try { json = JSON.parse(text); } catch { return { ok: false, error: `${path}: bad JSON` }; }
    const isNode = hit[1] === "nodes";
    const p = (isNode ? NodeSchema : EdgeSchema).safeParse(json);
    if (!p.success) { return { ok: false, error: `${path}: ${p.error.message}` }; }
    const el = p.data as { id: string };
    if (el.id !== hit[2]) { return { ok: false, error: `${path}: id mismatch` }; }
    if (isNode) { m.nodes.set(el.id, p.data as Node); } else { m.edges.set(el.id, p.data as Edge); }
  }
  const issues = validate(m);
  return issues.length ? { ok: false, error: issues.join("; ") } : { ok: true, model: m };
}
