# Describe one part of a repository as a canvas model

You are curating the architecture model of a repository. The model is a set of nodes (boxes)
and edges (arrows) kept in `.canvas/`. Your job is to describe ONE curation unit of the
repository by proposing operations on the model. Read the repository files yourself to learn
what the unit does; the facts below only say where to look.

## Task

{{mode}}

## Answer contract

Reply with a JSON array of ops only. No prose, no explanation, no code fence. The first
character of your reply is `[` and the last is `]`. Every element is an op that matches the ops
schema below.

- Give every node and edge you add a short temporary `id` (letters, digits and `-`). Use the
  same temporary id wherever another op refers to it (`parent_id`, `from`, `to`, `node`). The
  tool replaces temporary ids with final ones, so do not try to make them pretty.
- Every node you add has an `id`, `kind`, `name`, `parent_id`, `tags`, `contract`, `code_refs`
  (use `[]`, `""` or `null` when there is nothing to say). `kind` must be a node kind of the
  vocabulary and an edge `kind` must be an edge kind of the vocabulary.
- A `code_refs` entry is `{"path": "<file at HEAD>", "symbol": "<exported name, or empty>"}`. The
  path must exist in the repository; for TypeScript the symbol must be an exported name of that
  file. Leave `symbol` empty when the node is the whole file or directory.
- New node ids will be placed under the prefix `{{id_prefix}}`. Edges you add must touch at
  least one node of this unit.
- Do not write `level:` tags; the tool tags each node with its level.
- {{area_rule}}
- Stay inside the unit: do not modify or remove elements that are not part of it.
- Respect the conventions: a container node has between the minimum and maximum number of
  children given below.
- Do not add two nodes with the same name under one parent, or two edges with the same
  `from`, `kind` and `to`.

## Ops schema

```json
{{ops_schema}}
```

## Vocabulary

```json
{{vocabulary}}
```

## Conventions

```json
{{conventions}}
```

## Project guide

{{guide}}

## Curation unit

```json
{{unit}}
```

## Existing model of this unit

{{existing}}
{{retry}}
