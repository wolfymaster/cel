# MCP

cel speaks the Model Context Protocol so that agents can read the model, propose changes as
layers and narrate them. The tools are the same everywhere; only the transport differs.

## Connecting

### Streamable HTTP, on the server's port

`cel serve` and `cel-server` mount MCP at `/mcp` on the port the page uses (default
`http://127.0.0.1:7878/mcp`). The endpoint shares the running server's model and layers, so what an
agent does shows up on open pages at once.

The `Host` header of every request must be one of:

- a loopback name (`localhost`, `127.0.0.1`, `::1`),
- the bind address, when it names a specific non-loopback interface (`--bind 192.168.1.20:7878`;
  `0.0.0.0` names none),
- a value given with `--allow-host HOST` (repeatable), for a server reached under another name.

Any other `Host` is refused with HTTP 403. This is what stops a web page from reaching the server
through DNS rebinding. Changes made on the page are held to the same list.

A client that negotiates protocol version 2026-07-28 is served statelessly; one that negotiates an
older version gets a session (`Mcp-Session-Id`). Both work.

### stdio, as its own process

`cel-mcp` serves one model over stdin and stdout, with no page. Stdout carries the protocol and logs
go to stderr (level from `RUST_LOG`, default `info`).

```sh
cel-mcp --base SOURCE [--layer NAME=SOURCE]...
```

- `--base SOURCE`: the base model, either a directory holding `.cel/` or `<repo-dir>@<rev>` for
  `.cel/` as committed at a revision (`/path/to/repo@master`).
- `--layer NAME=SOURCE`: a drafting layer loaded at startup, from the same kinds of source.
  Repeatable.

The stdio process keeps its layers in memory: nothing it does is written back to the repository,
and it has no git facts, so the `merge` step always fails its guard there.

### Client configuration

Most MCP clients take a configuration of this shape (check your client's documentation for the
file it reads):

```json
{
  "mcpServers": {
    "cel": {
      "type": "http",
      "url": "http://127.0.0.1:7878/mcp"
    }
  }
}
```

```json
{
  "mcpServers": {
    "cel": {
      "command": "cel-mcp",
      "args": ["--base", "/path/to/repo@master", "--layer", "feat/x=/path/to/repo@feat/x"]
    }
  }
}
```

Use HTTP when a person is watching the page: the agent and the page then share one model. Use
stdio for a private sandbox.

### The server's own endpoint

A server started with `--registry` serves its own tools at `/mcp`: `register_project`,
`unregister_project`, `list_projects`, `use_project`, `add_codebase`, `sync_project`, `list_conflicts`
and `settle_conflict`. It also lists every project tool below, each with an optional `project`
argument, so one global configuration works in every project and a client that reads the tool list
once is enough. The tools are also at `/p/<name>/mcp` for a fixed endpoint.
See [Registering projects over MCP](live-page.md#registering-projects-over-mcp).

## Sessions and the active layer

Each session has an **active layer**, set by `create_layer`, `create_or_select` or `select_layer`. Tools that act on
"the layer" use it; the narration tools and `diff` also take an explicit `layer`.

The tool list follows the active layer's lifecycle state:

- these are always listed, whatever the state: every reading and narration tool, `create_layer`,
  `create_or_select`, `select_layer`, `apply_ops`, `check_rules` and `abandon`. Called where they
  do not apply (`apply_ops` on a layer that takes no edits, `abandon` on a merged layer, any of them
  with no active layer), they return the app's refusal rather than "unknown tool";
- `generate_spec` is listed until the layer is `merged` or `abandoned`;
- one tool per other lifecycle step the layer can take next (`propose`, `approve`, ...).

Whenever that list changes, for this session's own call or because another session or the
repository moved the layer, the server sends `notifications/tools/list_changed`. Lifecycle steps
are dispatched by name even when they are not listed, so calling one in the wrong state returns
the app's refusal rather than "unknown tool".

## Results and errors

A successful call returns one text content item. It is JSON, except `generate_spec`, which returns
Markdown.

A refusal is a tool result with `isError: true` whose text is the error envelope:

```json
{"error": {"code": "layer_not_editable", "message": "layer feat/x is read from a branch: edits arrive by committing to the branch"}}
```

An unknown tool name or arguments that do not match the tool's input schema (an unknown field, a
word outside an `enum`, a malformed id) are protocol errors (`-32602 invalid params`), not results.

| Code | Meaning |
| --- | --- |
| `no_active_layer` | the tool needs an active layer: call `create_layer` or `select_layer` first |
| `unknown_layer` | no layer has that name |
| `invalid_layer_name` | the name is not a valid layer name |
| `layer_exists` | `create_layer` with a name already in use |
| `duplicate_layer` | the same layer named twice in `layers` |
| `layer_not_editable` | `apply_ops` on a layer that does not accept edits: a branch layer (edits arrive by committing to the branch), or a drafted layer outside `drafting` and `implementing` |
| `layer_terminal` | `generate_spec` on a `merged` or `abandoned` layer |
| `invalid_transition` | the lifecycle step is not allowed from the current state |
| `guard_failed` | the step is allowed but its guard does not hold (`approve` without a current spec, `merge` before the branch is in main, or on a drafted layer, which has no branch) |
| `invalid_op` | an op in `apply_ops` was rejected; the message names its index |
| `invalid_model` | the change would leave the model inconsistent (dangling edge, cycle, a parent that does not exist, ...) |
| `unknown_node`, `unknown_edge`, `unknown_machine` | an op names an element that does not exist |
| `duplicate_id` | an op adds an id that is already taken |
| `invalid_value` | a value of the wrong shape: an invalid id or rule name, an unknown rule, a blank or too long narration text, a control character |
| `empty_query` | `search` with a blank query |
| `invalid_revision` | `impact` was given a revision that is empty or starts with `-` |
| `unknown_revision` | `impact` was given a revision that names no commit |
| `no_default_branch` | `impact` was given no `base` and the repository has no default branch to use |
| `unknown_codebase` | `impact` was given a codebase the project does not list |
| `codebase_required` | `impact` was given no `codebase` and the project lists several |
| `codebase_not_cloned` | the server has no clone of the codebase yet, or keeps none |
| `no_repository` | `impact` or `describe_code_change` on a server that has no git repository |
| `unknown_plan` | no plan has that name |
| `unknown_reference` | a link in chat text or a block question, such as `[[step:build]]`, leads nowhere |
| `plan_exists` | `create_plan` with a name already in use |
| `plan_cycle` | a plan link would make a plan its own descendant |
| `plan_has_parent` | a plan link names a plan that is already the child of another node |
| `child_plan_incomplete` | a node was marked `done` while its child plan is not complete, or the finished child plan of a `done` node would open again |
| `plan_in_use` | `delete_plan` of a plan that is the child of a node; unlink it there first |
| `unknown_release` | no release has that name |
| `release_exists` | `create_release` with a name already in use |
| `invalid_release` | a release name or text is invalid, or an edit was refused (a need that names itself, repeats or loops, a size limit, any edit of a shipped release) |
| `release_shipped` | a plan tried to join or leave a release that has shipped, or a finished plan of one would open again |
| `release_not_ready` | shipping a release whose plans are not all complete, or that has a blocked node |
| `release_in_use` | deleting a release that still holds plans |
| `need_not_in_release` | `add_need` names a plan that is not one of the release's plans |
| `plan_not_top_level` | `set_release` on a plan nested under a step of another plan: it ships with its parent's release |
| `plan_in_release` | `link_plan` of a plan that belongs to a release: take it out of the release first |
| `unknown_adr` | no decision record has that id, or `supersedes` or `relates` names something else |
| `invalid_adr` | `record_adr` with a blank title, decision or reasoning, or a title already in use |
| `invalid_plan` | a plan name, text or id is invalid, or an edit was refused (a status guard such as starting a node whose predecessor is not done, a cycle, a task not on a path from `start` to `complete`, a size limit) |
| `stale_version` | another write to the layer won a race; retry |
| `model_conflict` | the model store refused the write (it moved, is locked or has unresolved conflicts) |
| `unknown_annotation` | no annotation with that id on the layer |
| `unknown_anchor` | the anchor names an element in neither the base nor the layer's branch |
| `too_many_annotations` | the layer holds its maximum number of annotations |
| `internal` | the server's own failure; the detail is in the server log, not in the message |

## Layers that come from branches

In repo mode (`cel serve`, `cel-server --repo` or `--project`) every branch whose model differs from
the default branch is a layer whose truth is the branch. These layers are read-only through MCP:
`apply_ops` is refused with `layer_not_editable`. Edit them by
changing `.cel/` on the branch (or in its worktree) and committing. Everything else works on them:
reading (`diagram`, `search`, `diff`, `check_rules`), `generate_spec`, the lifecycle steps (with
`merge` guarded by "the branch is merged into the default branch") and all narration tools.

`create_layer` works in repo mode too: the new layer is a draft with no branch, editable in
`drafting` and `implementing` and able to take every step up to `in_review`. Its `merge` is always
refused with `guard_failed`, because there is no branch head to be in the default branch;
`promote_layer` is what folds it into the model. With
`--layer-store store` the draft survives a restart. A branch created later under a draft's name is
not a layer until one of them is renamed.

## Tools

Arguments marked `?` are optional. `layers` arguments are lists of layer names composed over the
base in the order given; later layers win element values.

### Layers and lifecycle

| Tool | Arguments | Result |
| --- | --- | --- |
| `list_layers` | none | `{active_layer, layers: [summary]}` |
| `create_layer` | `name` | the new layer's summary; it becomes the active layer, in `drafting` |
| `create_or_select` | `name` | the layer's summary; it becomes the active layer. The layer is created in `drafting` when no layer has the name, and selected as it is otherwise |
| `select_layer` | `name` | the layer's summary; it becomes the active layer |
| `link_branch` | `layer?`, `codebase`, `branch` | the layer's summary. Says that code of the layer is on that branch; see [Branches of a layer](live-page.md#branches-of-a-layer). Refused with `unknown_revision` when the codebase has no such branch as last fetched |
| `unlink_branch` | `layer?`, `codebase`, `branch` | the layer's summary, without the branch |
| `promote_layer` | `layer?` | `{promoted, layer: summary}`; [merges a drafted layer into the diagram](live-page.md#merging-a-drafted-layer). `promoted` is `false` when it already was. Refused with `code_not_merged`, `layer_does_not_fit`, `layer_terminal`, `layer_not_editable` for a layer read from a branch, and `model_not_owned` for a model kept in the project's repository that does not have the changes yet. For a pushed layer the repository has newer versions of, it only closes the layer |
| `push_layer` | `layer?` | `{branch, link}`; [pushes a drafted layer to a new branch](live-page.md#pushing-a-drafted-layer) of the project's repository. `link` is the page that opens the pull request, or `null` when the host named none. Refused like `promote_layer`, and with `push_not_set_up`, `nothing_to_push`, `layer_superseded` when the repository has newer versions than were pushed, and `layer_not_pushed` |
| `apply_ops` | `ops` | `{layer: summary, touched: ["node:<id>", ...]}`; the ops apply to the active layer all or nothing. Refused with `layer_not_editable` when the layer takes no edits |
| `generate_spec` | none | the Markdown implementation spec of the active layer's changes; stored on the layer, so `approve` can pass |
| `propose`, `approve`, `reject`, `start`, `request_review`, `merge`, `changes_requested`, `abandon` | none | `{layer: summary, valid_events: [...]}` after taking that step on the active layer |

A layer summary is `{name, state, has_spec, change_count, open_annotations,
highest_open_severity, description_stale, branches, created_at, updated_at, version}`. `branches`
lists `{codebase, branch, commit, merged}`. Times are milliseconds
since the Unix epoch. `highest_open_severity` is `null` without open annotations and
`description_stale` is `null` without a description.

An op is `{"op": "<name>", ...}` with the names `add_node` (`node`), `update_node` (`id`,
`patch`), `remove_node` (`id`), `add_edge` (`edge`), `update_edge` (`id`, `patch`), `remove_edge`
(`id`), `set_machine` (`node`, `chart`) and `remove_machine` (`node`). `cel schema --kind ops`
prints the JSON Schema. `new_id` gives a fresh id when the element has no natural one.

```json
{"ops": [
  {"op": "add_node", "node": {"id": "api-queue", "kind": "queue", "name": "Order queue", "parent_id": null,
   "tags": [], "contract": "Buffers incoming orders.", "code_refs": []}},
  {"op": "add_edge", "edge": {"id": "api-publishes-queue", "from": "api-api", "to": "api-queue",
   "kind": "publishes", "label": ""}}
]}
```

### Reading

| Tool | Arguments | Result |
| --- | --- | --- |
| `diagram` | `focus?` (a node id; omit for the top level), `layers?` | one level of the composed model: `{focus, nodes, edges, conflicts, issues, rule_problems}` |
| `search` | `query`, `layers?` | `{hits: [{id, name, kind, parent_id, matched}]}`, matching ids, names, kinds and tags |
| `diff` | `layer?` (default: the active layer) | `{layer: summary, changes: [{ref, kind, after}], new_violations: [violation]}`, `kind` being `added`, `modified` or `removed`; `new_violations` are the violations the layer adds over the base (empty when the base has no rules) |
| `check_rules` | `layers?`, `rules?` (names; empty runs all) | `{violations: [violation]}`, plus `new_violations: [violation]` when `layers` is not empty |
| `list_rules` | none | `{rules: [rule view]}`, every [architecture rule](cel-format.md#rules) with what it flags in the base model |
| `preview_rule` | `name`, `severity`, `message`, `spec`, `codebase?` | the rule view the rule would have, without saving it |
| `save_rule` | like `preview_rule` | the rule view. Adds the rule, or replaces the one with that name, for everybody at once. Refused with `model_not_owned` for a model kept in the project's repository |
| `impact` | `codebase?` (needed when the project lists several), `base?` (a git revision; default: the repository's default branch), `head?` (default: `HEAD`), `layers?` | what `cel impact --json` prints: `{codebase?, base, head, nodes: [{node, name, files}], unmapped}`, plus `warnings` when some code could not be read. Files carry their changed `hunks`, their `symbols` with the lines they span and the lines `edited`, and `home: true` when no node names the file and it is listed under the nearest ones. The change is judged against the diagram with `layers` merged in. Also carries `base_commit` and `head_commit`, and, when nodes were touched, a `next_step` asking the agent to describe them with `describe_code_change`. Needs a server over a git repository |
| `describe_code_change` | `codebase?`, `base?`, `head?` (as for `impact`; the `base_commit` and `head_commit` it returned are safest), `summaries: [{node, summary}]` | `{base_commit, head_commit, described}`. Stores a plain-language summary (one line, at most 280 characters) of what the change does to each node, drafted by the agent from the impact. Summaries are kept by commit pair, so they show on the live page for the same change however its revisions are named, and stop showing once `HEAD` moves. A node described again is replaced; a blank or too long summary refuses the whole call with `invalid_value`. Needs a server over a git repository |
| `new_id` | none | `{id}` |

In `diagram`, each node entry is `{node, status, layers, area, child_count, changed_below,
conflicted, violations, violation_below}` and each edge entry `{edge, from, to, status, layers,
conflicted, violations}`, `status` being `unchanged`, `added`, `modified` or `removed`.
`conflicts` lists the elements more than one of the composed layers touches (`node:<id>`,
`edge:<id>`, `machine:<id>`). In `check_rules`, `violations` are all the violations of the model the
layers are merged into (the base's own included), and `new_violations` only those the layers add:
a violation the base already has is never in it. `diff` reports `new_violations` for its one layer
in the same sense. A violation is `{rule, severity, invariant_id, element_refs,
message}`, with `adr_id` as well when a decision record links to the rule. Rules always come from the base.

A rule view is `{rule, needs_source, linked_from, problems, violations}`. `rule` is the rule file's
content, `linked_from` the invariants and decision records whose `check` names it, and `problems` says
which nodes it names that the model lacks. `needs_source` is `true` for the kinds that read source
files: only `cel check --rules` checks those, so `violations` is empty for them.

### Decision records

Architecture decision records hold the long-term decisions about how the system works
([cel-format.md](cel-format.md#decision-records)). When it connects, the server tells every client
to look them up before a design choice, to follow them, and to offer to record a new one when such
a decision is made.

| Tool | Arguments | Result |
| --- | --- | --- |
| `list_adrs` | `node?`, `include_retired?`, `layers?` (default: the active layer) | `{adrs: [{id, title, status, decided, severity, decision, check, governs, superseded_by}]}`. With `node`, the records that govern it, something around it or the whole system. Superseded and rejected ones only with `include_retired` |
| `get_adr` | `id`, `layers?` | `{adr, current, history}`: the full record; the records to follow instead when it is superseded; the older ones it replaced |
| `record_adr` | `title`, `decision`, `reasoning`, `considerations?`, `assumptions?`, `constraints?`, `status?` (default `accepted`), `severity?` (default `must`), `rule?`, `governs?`, `supersedes?`, `relates?` | what `get_adr` returns. Adds the record to the active layer, dated today |

A branch layer takes no edits, so record a decision there with `cel adr add` in the checkout.

### Narration

Narration is what agents and people say about a layer: one description of what the layer is doing,
and annotations anchored on the graph. These tools work on every layer in every lifecycle state,
branch layers included. Each takes an optional `layer` (default: the active layer) and an optional
`author` (default: the name the client gave in `initialize`, else `agent`).

| Tool | Arguments | Result |
| --- | --- | --- |
| `set_layer_description` | `text`, `layer?`, `author?` | `{layer, description}`; replaces the previous description |
| `annotate` | `anchor`, `kind`, `severity`, `text`, `layer?`, `author?` | the new annotation, `open`, with its id |
| `list_annotations` | `layer?`, `status?` | `{layer, description, annotations}`, optionally only one status |
| `resolve_annotation` | `id`, `status`, `layer?`, `author?` | the annotation with its new status |

- `anchor` is `{"type": "layer"}`, `{"type": "node", "id": "..."}` or `{"type": "edge", "id": "..."}`.
  It must name an element of the base or of the layer's branch when it is written; a later removal
  only marks the annotation `orphaned`.
- `kind` is `gap`, `risk`, `question`, `decision` or `note`; `severity` is `must`, `should` or
  `info`; `status` is `open`, `resolved` or `dismissed`. `resolve_annotation` with `open` reopens
  an annotation, and records who changed the status in `status_by`.
- An annotation is `{id, anchor, kind, severity, status, status_by, text, author, created_at,
  updated_at}`; `list_annotations` adds `orphaned`. Annotations come in the order they were added.
- A description is `{text, author, updated_at, stale}`, or `null`. It is `stale` once the layer's
  changes differ from the ones it was written against.
- Limits (defaults): description 16 KiB, annotation 4 KiB, 500 annotations per layer, author 64
  characters. Text may span lines; control characters other than newline and tab are refused.

The `cel describe`, `cel annotate`, `cel annotations` and `cel annotation` commands are clients of
these tools on a running server (`--server URL`, default `http://127.0.0.1:7878/mcp`).

### Plans

A plan is an ephemeral workflow graph an agent keeps while it works: a `start` node, a
`complete` node and task nodes between them, joined by edges (`from` must be done before `to`).
Plans are not tied to a layer, so these tools are always listed. A node has `id`, `kind`
(`start`, `task`, `complete`), `title`, `status` (`proposed`, `in_progress`, `done`, `blocked`),
`notes`, `refs` (`{path, symbol?, note?}`), an optional `layer_link` (`{layer, node}`) and an
optional `child_plan` (the name of a plan holding the task's inner steps).

Every tool but `list_plans` and `delete_plan` returns `{plan, ready, progress, children, parent,
hints}`: the plan as
`{name, title, description, nodes, edges}`, `ready` the ids of the frontier (nodes that are
`proposed` with every predecessor `done`, so they can be started now), and `progress` as
`{done, total}` counting task nodes, `children` the plans nested under its nodes (one `{node, name,
title, done, total, complete}` each; empty when there are none), `parent` the `{plan, node}` this
plan hangs from (`null` for a top-level plan), and `hints` a list of short suggested next steps (empty
when there are none). Hints say, for example, that a started node has no layer yet (create one,
then `link_layer`), that no task is started and which ones are ready, or that a plan has no
steps yet. A started node with a child plan gets a
hint to work that plan, and once the child plan is complete a hint that `plan_done` on the node is
now allowed.

| Tool | Arguments | Result |
| --- | --- | --- |
| `list_plans` | none | `{plans: [{name, title, done, total, parent, complete, blocked, unread}]}`, ordered by name; `parent` is `{plan, node}` or `null`, `blocked` lists `{node, title, question}` for nodes waiting on the person, `unread` counts their chat messages you have not read |
| `create_plan` | `name`, `title`, `description?`, `parent?` | a new plan holding only `start` and `complete`; with `parent: {plan, node}` it is also linked as that task's child plan in one step, and nothing is created when the link is refused |
| `get_plan` | `name` | the plan with `ready`, `progress`, `children` and `parent` |
| `update_plan` | `name`, `ops` | the updated plan; the batch is atomic, all ops apply or none |
| `plan_start` | `name`, `node` | the plan after setting the node `in_progress` |
| `plan_done` | `name`, `node` | the plan after setting the node `done` |
| `plan_chat` | `name?` or `release?` (default: every plan), `confirm?`, `say?`, `reply_to?`, `node?`, `wait_seconds?` | `{messages, confirm, complete, said?, hint?}`: what the person wrote that you have not confirmed reading (`{plan, id, node, reply_to, text, question, picked, at, context}`; `question` is the one it answers, `picked` the option chosen on a decision, `context` what it is about, see below). `name` covers the plans nested under it too. Pass `confirm` back on the next call to mark those messages read; until then they are sent again. `say` first posts your own message in `name`, as an answer to the message `reply_to` or about `node`, and returns its id as `said`; `wait_seconds` (at most 55) waits for the person when nothing is unread. `complete` says every plan it covers is complete |
| `delete_plan` | `name` | `{deleted: name}` |

- `update_plan` ops are `add_node` (`id`, `title`, `notes?`; a `task`, `proposed`), `update_node`
  (`id`, `title?`, `notes?`), `remove_node` (`id`; only a `proposed` or `blocked` task),
  `add_edge` / `remove_edge` (`from`, `to`), `set_status` (`id`, `status`), `add_ref` (`id`,
  `ref`: `{path, symbol?, note?, codebase?}`), `link_layer` (`id`, `link`: `{layer, node}` or `null`), `block` (`id`, `question`: blocks a `proposed` or `in_progress` node on the person), `link_plan` (`id`, `plan`: the
  name of the task's child plan, or `null` to unlink), `link_adr` / `unlink_adr` (`id`, `adr`: a
  decision record the step follows or led to, listed in the node's `adrs`) and `set_description` (`description`). Adding a task needs `add_node` plus the `add_edge` ops that connect it into a
  path from `start` to `complete`, in the same batch; the result is validated as a whole.
- `set_status` refuses `blocked`: a node is blocked only with `block`, which records the question
  the person must answer. The plans page lists blocked nodes at the top and the browser can notify
  the person. The person answers in the plan's chat; read it with `plan_chat` (looping with
  `wait_seconds` while blocked). Their answer moves the node back to `proposed` and clears the
  question, which stays with the message. A message that names no node answers the one blocked node when
  there is exactly one. A decision is not taken by an answer in words: use `decide` when it names an
  option. An agent that can run commands in the background can run `cel plans wait` instead of
  looping, and is told when it exits. Every plan reply carries `inbox`, the unread messages, and the plan inside it leaves
  the chat out.
- Several conversations can run in one chat. Each message from the person carries a `context`:
  `plan_title`, `release`, `step` (the plan node it is about, whole), `thread` (the conversation it
  continues, oldest first), or `recent` when it starts a new one (the three lines before it, which
  may be about other things), and `references` (what the links in them lead to). Answer each message
  with its own `say` and `reply_to`. A `block` question is a chat message too, so the answer to it
  replies to that message, and a late answer to an older question does not answer a newer one.
- The read mark is one per plan: two agents working on the same plan share it. Give each its own
  plan, and pass `name` or `release` so that an agent reads and confirms only its own messages.
- `say` and `block` questions may link to things, which the person can click: `[[step:build]]`,
  `[[step:other-plan/build]]`, `[[plan:name]]`, `[[release:name]]` and `[[node:svc-api]]` (a diagram
  element or decision record). A link that leads nowhere is refused with `unknown_reference`. Text
  between backticks is left as it is, but becomes a link when it is exactly the id of a step of the
  plan or of a diagram element.
- A decision is a node of kind `decision` that holds a question (its title) and two to eight
  `options` (`{id, label, description?}`). `add_decision` (`id`, `question`, `notes?`, `options`)
  adds it as `proposed`; `add_edge` connects what comes before it, and `add_branch` (`decision`,
  `option`, `to`) connects each option to what it leads to. Every edge that leaves a decision must be
  an `add_branch`, and no other edge may name an option. `decide` (`id`, `option`) takes the
  decision: it becomes `done`, `decision` records the option, and every `proposed` step that only
  the other options lead to becomes `skipped`. A `skipped` step counts as done for the steps after
  it and is left out of `progress`; steps already started are left alone. `plan_done` and
  `set_status done` on a decision are refused with `invalid_plan` (use `decide`), and a decision
  is taken once. Block a decision with a question to let the person choose: their pick in the
  browser takes the decision itself and arrives in the `inbox`, so do not decide for them. Hints:
  a ready decision says to decide it or ask the person; a blocked one says to wait with
  `plan_chat`; one that was taken and has no decision record suggests making one. A step linked to a
  superseded record gets a hint naming the current one.
- `plan_start` and `plan_done` are `set_status` shortcuts for the common case. A task starts only
  when every predecessor is `done` and is `done` only after it was started; `complete` marks
  itself `done` once every step before it is done or skipped (marking it again is accepted), unless
  it is blocked on a question. Adding a task to a finished plan opens it again; that is refused
  once its parent step is done (`child_plan_incomplete`) or its release has shipped
  (`release_shipped`). A violation is refused with `invalid_plan` and changes nothing.
- Node ids are 1 to 64 characters of `a-z`, `0-9` and `-`; `start` and `complete` are reserved.
- A `layer_link` to a layer or node that does not exist is accepted: plans are drafts.
- Nested plans: when a task has several steps of its own, give it a child plan (`create_plan` with
  `parent`, or `link_plan`). `link_plan` applies to tasks only (not `start` or `complete`), and the
  child plan must exist (`unknown_plan`), must not be the child of another node (`plan_has_parent`)
  and must not lead back to the plan holding the link (`plan_cycle`); a plan linking to itself is
  `invalid_plan`. A node with a child plan can be marked `done` only once that plan is complete
  (`child_plan_incomplete`, naming the child). A child plan cannot be deleted while it is linked
  (`plan_in_use`, naming the parent); unlink it first. Deleting a parent leaves its children as
  top-level plans.

### Releases

A release (or feature) is the unit of shipping: it groups related plans, and every plan of a
release must be complete before it ships. Several releases can be open at once; they are usually
unrelated. Start with `create_release`, then `create_plan` with `release` for each workstream. A
top-level plan belongs to one release (`set_release` in `update_plan` moves it, `null` takes it
out); a plan nested under a step of another plan ships with its parent's release.

A release's `status` is derived from its plans, never set: `planned` (nothing started),
`in_progress`, `ready` (at least one plan, every plan complete, nothing blocked) and `shipped`.
Shipping is a person's sign-off, in the browser or with `cel releases ship`; there is no tool for
it, and an agent whose release is `ready` says so and waits. Releases are always listed.

| Tool | Arguments | Returns |
| --- | --- | --- |
| `list_releases` | none | `{releases: [{name, title, status, done, total, plans, shipped_at}]}`, ordered by name; `plans` counts nested plans too |
| `create_release` | `name`, `title`, `description?` | `{release, status, progress, plans, hints}` |
| `get_release` | `name` | the same: `release` is `{name, title, description, layer?, needs, shipped_at?}`, `plans` lists its plans as `list_plans` does (nested ones carry `parent`) |
| `update_release` | `name`, `ops` | the updated release; the batch is atomic |

- `update_release` ops are `set_title` (`title`), `set_description` (`description`), `set_layer`
  (`layer`: the layer that models the whole release, or `null`), `add_need` and `remove_need`
  (`plan`, `needs`: `plan` finishes after `needs`; both must be top-level plans of the release,
  and needs must not loop).
- `list_plans` and `create_plan` carry the plan's `release`. `create_plan` takes `release` or
  `parent`, not both.
- A shipped release refuses every edit, and no plan joins or leaves it.
- Release replies carry `hints`: an empty release says to create plans in it, a blocked plan is
  named, and a `ready` release asks the agent to tell the person.

## Working with plans and layers

The server tells every client, when it connects, how to work: for anything beyond a small fix,
start with a plan, then open a layer and draw what you are building on it. The plan shows what
you intend to do and how far you are; the layer shows the architecture taking shape. Link each
plan step to the layer node it builds, mark steps started and done as you go, keep their notes
up to date, and check the rules before you finish. Anyone watching the live page sees the plan
and the layer move together. Plan replies include `hints` that point at the next sensible step.

## Trying it with curl

```sh
URL=http://127.0.0.1:7878/mcp
HDR=(-H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream')
curl -s -D headers.txt "${HDR[@]}" "$URL" -d '{"jsonrpc":"2.0","id":1,"method":"initialize",
  "params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"me","version":"0"}}}'
SID=$(awk 'tolower($1)=="mcp-session-id:" {print $2}' headers.txt | tr -d '\r')
call() { curl -s "${HDR[@]}" -H "Mcp-Session-Id: $SID" -H 'MCP-Protocol-Version: 2025-06-18' "$URL" -d "$1"; }
call '{"jsonrpc":"2.0","method":"notifications/initialized"}'
call '{"jsonrpc":"2.0","id":2,"method":"tools/list"}'
call '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_layers","arguments":{}}}'
```

Replies arrive as server-sent events (`data: {...}` lines).
