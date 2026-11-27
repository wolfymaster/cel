# Curating the woofx3 model

This guide is for agents that add to or correct `.canvas/`. Read `canvas.json` for the allowed
vocabulary; this file says how woofx3 uses it.

## What the model is

woofx3 is a unified streaming control plane that runs locally: a monorepo of cooperating services.
The model shows how those services and the parts inside them fit together, not every file.
Keep terms from the repo: the engine, the db proxy, barkloader (the Rust module host), the
connectors host, sceneManager, the orchestrator, modules (end-user code), the bus (local NATS speaking CloudEvents).

## Levels

- Level 1: `sys-engine` and the outside actors (`ext-*`: Twitch, OBS, Convex and UI, marketplace, companion, overlay clients).
- Level 2: one node per running service or shared library family (`svc-*`, `lib-*`).
- Level 3: the components inside a service: a package, directory or file with one responsibility.
- Between level 2 and level 3, `grp-*` subsystems cluster components. A parent holds 3 to 8 children, so
  split or merge clusters instead of growing past 8.

Every node carries exactly one `level:<n>` tag. Every node except the root `sys-engine` and the invariant groups carries one `area:<name>` tag; outside actors take the area of the service they talk to.

## Areas

An area is decided by who owns the code, not by who calls it:
`storage` is the db proxy, `workflow` the workflow engine, `modules` barkloader and the bundled modules,
`scene` sceneManager and the overlay clients, `platform` the connectors host and the platforms it talks to,
`ui-bridge` the engine API and the Convex and UI side, `events` the NATS bus, `shared` code under `shared/`,
`infra` the orchestrator and local run rules. A node never has two areas; a component inherits the area of its service.

## What counts as a component

Include a directory, package or file that has its own contract and that another component calls, reads or
subscribes to. Leave out tests, fixtures, generated code (`*.pb.go`, `*.twirp.go`, `*_pb.ts`, `shared/common/contracts/gen`),
vendored `third_party`, build output, examples and docs. Do not model a helper that only one sibling uses; fold it into that sibling's contract.

A contract is one or two sentences saying what the component does and what it guarantees, in present tense,
without file names that the code refs already carry. Code refs point at a path inside the repository, optionally with a symbol.

## Ids and edges

- Node ids are a prefix plus a slug, joined by `-`: `svc-` services, `lib-` library families, `ext-` actors,
  `grp-` subsystems and groups, `inv-` invariants, `sys-` the system, and a short per-service prefix for components:
  `api-` engine API, `bk-` barkloader, `bus-` NATS, `con-` connectors, `db-` db proxy, `mdl-` bundled modules,
  `orc-` orchestrator, `scn-` sceneManager, `shc-` shared clients, `shm-` shared common, `wf-` workflow.
  A new service gets one new short prefix, used for all its components.
- Edge ids are `<prefix>-e-<from-slug>-<to-slug>-<n>`, with the prefix of the source's service and a counter that keeps them unique.
- Use `depends` for build or startup coupling, `calls` for synchronous RPC or HTTP, `publishes` and `subscribes` for bus traffic,
  `reads` and `writes` only toward stores. Draw an edge when one component really uses the other, not for every import.

## Invariants

An invariant is a rule from CLAUDE.md or another project document that code must keep. Write it as one sentence
in the contract, with the reason when the source gives one. Each invariant has:

- `severity`: `must` when the source states a hard rule (never, only, all services); `should` for guidance and style.
- `source`: `file#heading`, naming a heading that exists in that file.
- `check`: `manual`, or a short description of the command or step that verifies it.

Link it with a `constrains` edge to every component it governs, and keep it under the matching `grp-inv-*` group.
