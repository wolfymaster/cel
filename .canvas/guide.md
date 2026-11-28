# Curation guide

How canvas describes its own architecture in `.canvas/`. Read this before adding or changing
anything in the model.

## Terminology

- **Model**: the nodes, edges and statecharts in `.canvas/`.
- **Layer**: a branch's model seen as a diff against the default branch.
- **Delivery shell**: a crate that only adapts the app to one way of reaching it: the server
  (HTTP, SSE), MCP and the CLI.
- **Spike**: an earlier prototype kept as the project record. Spikes are not part of the
  workspace build.

## What counts as a component

Each crate of the workspace is one component at level 1, tagged with its own area. Its
children are modules: one source file, or a few files that share one concern. A crate shows
at most eight modules, the `max_children` of the manifest; more means the crate is split along
a concern. The spikes sit under one archive group, one node per spike.

## What to leave out

Tests inside a crate, test helpers, fixtures (the woofx3 fixture of canvas-rules), build
output and the dependencies of the TypeScript spikes.

## Naming

Nodes are named for what they do ("Layer store", "Git runner"), not after the file. Ids come
from `canvas curate`: the plan unit's prefix (the crate directory) and a slug of the name.
Never write an id or a `level:` tag by hand.

## Invariants

The rules the code keeps. Layering and the single git runner are written down in the README
under "Crates", canonical JSON in `docs/canvas-format.md`; the rules below are written down
here. Layering and the git runner are checked by the rule files in `.canvas/rules/`; the
others are checked by review, clippy and `canvas check --ci`.

### One error enum per crate

Every crate has exactly one `thiserror` error enum, in `src/error.rs`, with `#[from]` for the
errors it wraps. Other modules return that type; they do not declare error enums of their own.

### No panics outside tests and startup

`unwrap`, `expect` and `panic!` appear only in tests and in a binary's startup. Library code
returns errors, so a request, a refresh or a tool call can never take the process down.

### serde_json keeps sorted maps

The `preserve_order` feature of `serde_json` stays off in every crate. Canonical JSON relies on
`serde_json::Map` being a sorted map: with the feature on, keys keep insertion order and every
written file changes.
