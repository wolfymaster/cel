import { setup } from "xstate";

export interface LifecycleContext { headIsAncestorOfMain: boolean; hasSpec: boolean }
export type LifecycleEvent =
  | { type: "PROPOSE" } | { type: "REJECT" } | { type: "APPROVE" } | { type: "START" }
  | { type: "REQUEST_REVIEW" } | { type: "CHANGES_REQUESTED" } | { type: "MERGE" } | { type: "ABANDON" };

export const lifecycleMachine = setup({
  types: {} as { context: LifecycleContext; events: LifecycleEvent; input: LifecycleContext },
  guards: {
    hasSpec: ({ context }) => context.hasSpec,
    headIsAncestorOfMain: ({ context }) => context.headIsAncestorOfMain,
  },
}).createMachine({
  id: "layer",
  initial: "drafting",
  context: ({ input }) => input,
  on: { ABANDON: ".abandoned" },
  states: {
    drafting: { on: { PROPOSE: "proposed" } },
    proposed: { on: { APPROVE: { target: "approved", guard: "hasSpec" }, REJECT: "drafting" } },
    approved: { on: { START: "implementing" } },
    implementing: { on: { REQUEST_REVIEW: "in_review" } },
    in_review: { on: { MERGE: { target: "merged", guard: "headIsAncestorOfMain" }, CHANGES_REQUESTED: "implementing" } },
    merged: { type: "final" },
    abandoned: { type: "final" },
  },
});

// v5 has no snapshot.nextEvents; machine.events lists every event type, can() applies the guards.
// shortcut: can() sees a payload-less event, so guards that read event payload are judged on type only.
export function validEvents(snapshot: ReturnType<typeof lifecycleMachine.resolveState>): LifecycleEvent["type"][] {
  if (snapshot.status !== "active") { return []; }
  return (lifecycleMachine.events as LifecycleEvent["type"][])
    .filter((type) => snapshot.can({ type } as LifecycleEvent))
    .sort();
}
