import { z } from "zod";
import { cloneModel, type Model, Id, NodeSchema, EdgeSchema } from "./schema";

export const OpSchema = z.discriminatedUnion("op", [
  z.object({ op: z.literal("add_node"), node: NodeSchema }).strict(),
  z.object({ op: z.literal("update_node"), id: Id, patch: NodeSchema.omit({ id: true }).partial().strict() }).strict(),
  z.object({ op: z.literal("remove_node"), id: Id }).strict(),
  z.object({ op: z.literal("add_edge"), edge: EdgeSchema }).strict(),
  z.object({ op: z.literal("remove_edge"), id: Id }).strict(),
]);
export type Op = z.infer<typeof OpSchema>;

export type OpErrorCode =
  | "invalid_op"
  | "unknown_id"
  | "duplicate_id"
  | "cycle"
  | "dangling_edge"
  | "has_children"
  | "has_edges";

export type ApplyResult =
  | { ok: true; model: Model }
  | { ok: false; index: number; code: OpErrorCode; message: string };

type Fail = { code: OpErrorCode; message: string };
const fail = (code: OpErrorCode, message: string): Fail => ({ code, message });

function applyOne(m: Model, op: Op): Fail | null {
  switch (op.op) {
    case "add_node": {
      const n = op.node;
      if (m.nodes.has(n.id)) { return fail("duplicate_id", `node ${n.id} exists`); }
      if (n.parent_id !== null && !m.nodes.has(n.parent_id)) { return fail("unknown_id", `parent ${n.parent_id}`); }
      m.nodes.set(n.id, n);
      return null;
    }
    case "update_node": {
      const cur = m.nodes.get(op.id);
      if (!cur) { return fail("unknown_id", `node ${op.id}`); }
      const next = { ...cur, ...op.patch };
      if (next.parent_id !== null) {
        if (!m.nodes.has(next.parent_id)) { return fail("unknown_id", `parent ${next.parent_id}`); }
        for (let p: string | null = next.parent_id; p !== null; p = m.nodes.get(p)?.parent_id ?? null) {
          if (p === op.id) { return fail("cycle", `${op.id} under itself`); }
        }
      }
      m.nodes.set(op.id, next);
      return null;
    }
    case "remove_node": {
      if (!m.nodes.has(op.id)) { return fail("unknown_id", `node ${op.id}`); }
      for (const n of m.nodes.values()) {
        if (n.parent_id === op.id) { return fail("has_children", `${op.id} has child ${n.id}`); }
      }
      for (const e of m.edges.values()) {
        if (e.from === op.id || e.to === op.id) { return fail("has_edges", `${op.id} has edge ${e.id}`); }
      }
      m.nodes.delete(op.id);
      return null;
    }
    case "add_edge": {
      const e = op.edge;
      if (m.edges.has(e.id)) { return fail("duplicate_id", `edge ${e.id} exists`); }
      if (!m.nodes.has(e.from) || !m.nodes.has(e.to)) { return fail("dangling_edge", `edge ${e.id}`); }
      m.edges.set(e.id, e);
      return null;
    }
    case "remove_edge": {
      if (!m.edges.delete(op.id)) { return fail("unknown_id", `edge ${op.id}`); }
      return null;
    }
  }
}

// Atomic: works on a copy; the input model is never touched.
export function applyOps(model: Model, ops: unknown[]): ApplyResult {
  const work = cloneModel(model);
  for (const [index, raw] of ops.entries()) {
    const parsed = OpSchema.safeParse(raw);
    if (!parsed.success) { return { ok: false, index, code: "invalid_op", message: parsed.error.message }; }
    const err = applyOne(work, parsed.data);
    if (err) { return { ok: false, index, ...err }; }
  }
  return { ok: true, model: work };
}

// Whole-model invariants, for models assembled outside applyOps (compose, deserialize).
export function validate(m: Model): string[] {
  const issues: string[] = [];
  for (const n of m.nodes.values()) {
    if (n.parent_id !== null && !m.nodes.has(n.parent_id)) { issues.push(`node ${n.id}: unknown parent ${n.parent_id}`); }
    const seen = new Set<string>([n.id]);
    for (let p = n.parent_id; p !== null; p = m.nodes.get(p)?.parent_id ?? null) {
      if (seen.has(p)) { issues.push(`node ${n.id}: containment cycle`); break; }
      seen.add(p);
    }
  }
  for (const e of m.edges.values()) {
    if (!m.nodes.has(e.from) || !m.nodes.has(e.to)) { issues.push(`edge ${e.id}: dangling`); }
  }
  return issues;
}
