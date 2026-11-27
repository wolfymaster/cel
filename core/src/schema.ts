import { z } from "zod";

// Ids become file names, so the alphabet is path-safe by construction.
export const Id = z.string().regex(/^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$/);

export const NodeSchema = z
  .object({
    id: Id,
    kind: z.string().min(1),
    name: z.string(),
    parent_id: Id.nullable(),
    tags: z.array(z.string()),
    contract: z.string(),
    code_refs: z.array(z.object({ path: z.string(), symbol: z.string() }).strict()),
  })
  .strict();

export const EdgeSchema = z
  .object({ id: Id, from: Id, to: Id, kind: z.string().min(1), label: z.string() })
  .strict();

export type Node = z.infer<typeof NodeSchema>;
export type Edge = z.infer<typeof EdgeSchema>;
export type Element = Node | Edge;

// Maps, not records: ids like "constructor" must not hit Object.prototype.
// Elements are immutable; updates replace them, so shallow Map copies are safe.
export interface Model {
  nodes: Map<string, Node>;
  edges: Map<string, Edge>;
}

export const emptyModel = (): Model => ({ nodes: new Map(), edges: new Map() });
export const cloneModel = (m: Model): Model => ({ nodes: new Map(m.nodes), edges: new Map(m.edges) });

// Diff/compose address elements as "node:<id>" / "edge:<id>" (separate id namespaces).
export type Ref = `node:${string}` | `edge:${string}`;
