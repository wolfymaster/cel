import type { MachineDiff } from "./diff";

const list = (xs: string[]) => (xs.length ? xs.map((x) => `\`${x}\``).join(", ") : "(none)");

// Deterministic: sections and entries are ordered by key (diff() already sorts).
export function specSkeleton(title: string, d: MachineDiff): string {
  const out: string[] = [`# Implementation spec: ${title}`, ""];
  const sec = (h: string, lines: string[]) => {
    out.push(`## ${h}`, "", ...(lines.length ? lines : ["_none_"]), "");
  };
  sec("Added states", d.states.added.map((s) =>
    `- [ ] \`${s.key}\` (${s.type}, path \`${s.path || "(root)"}\`): entry ${list(s.entry)}; exit ${list(s.exit)}`));
  sec("Removed states", d.states.removed.map((s) => `- [ ] \`${s.key}\`: remove and migrate inbound transitions`));
  sec("Modified states", d.states.modified.map((c) => `- [ ] \`${c.key}\`: changed ${list(c.fields)}`));
  const t = (x: { source: string; event: string; target: string | null; guard: string | null; actions: string[] }) =>
    `\`${x.source}\` --${x.event}--> \`${x.target ?? "(internal)"}\`${x.guard ? ` [guard \`${x.guard}\`]` : ""}${x.actions.length ? ` / ${list(x.actions)}` : ""}`;
  sec("Added transitions", d.transitions.added.map((x) => `- [ ] ${t(x)}`));
  sec("Removed transitions", d.transitions.removed.map((x) => `- [ ] ${t(x)}`));
  sec("Modified transitions", d.transitions.modified.map((c) => `- [ ] ${t(c.after)} (changed ${list(c.fields)})`));
  const guards = new Set([...d.transitions.added, ...d.transitions.modified.map((c) => c.after)].flatMap((x) => (x.guard ? [x.guard] : [])));
  sec("Guards to implement or review", [...guards].sort().map((g) => `- [ ] \`${g}\``));
  return out.join("\n");
}
