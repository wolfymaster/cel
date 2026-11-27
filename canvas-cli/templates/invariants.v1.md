# Record the invariants stated in a document as canvas nodes

You are curating the architecture model of a repository. The document below states rules the
code must keep. Extract each rule as a node of kind `invariant` and connect it to the existing
nodes it governs. Read the repository files yourself where you need to see what a rule governs.

## Answer contract

Reply with a JSON array of ops only. No prose, no explanation, no code fence. The first
character of your reply is `[` and the last is `]`. Every element is an `add_node` or
`add_edge` op that matches the ops schema below.

- Every invariant is an `add_node` with `kind` `invariant`, a short `name` that states the rule,
  `parent_id` null, `tags` `[]`, `contract` set to the rule in one or two sentences, and
  `code_refs` `[]` unless one file is the rule's natural home.
- Every invariant has these `props` (all values are strings):
  - `severity`: `must` or `should`, following the document's wording.
  - `source`: `{{source_file}}#<heading>` where `<heading>` is the exact text of the heading in
    the document under which the rule is written.
  - `check`: how the rule is verified, in a short phrase, or `manual`.
- Connect every invariant with at least one `add_edge` of kind `constrains`, from the invariant
  to an EXISTING node it governs (use the ids from the list of existing nodes below).
- Give each node and edge you add a short temporary `id` (letters, digits and `-`) and use it
  wherever another op refers to it. The tool replaces temporary ids with final ones under the
  prefix `{{id_prefix}}`.
- Record only rules the document states. Do not invent rules, and do not add a rule that an
  existing invariant already covers.

## Ops schema

```json
{{ops_schema}}
```

## Vocabulary

```json
{{vocabulary}}
```

## Existing nodes

{{existing}}

## Document `{{source_file}}`

{{source_text}}
{{retry}}
