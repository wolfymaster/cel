# Layered architecture canvas

A codebase described as a hierarchy of diagrams. Each git branch is a toggleable layer: a
structural diff against main, stored under `.canvas/`. Agents drive the canvas through MCP; the UI
is a Datastar page over server-rendered SVG, kept live by SSE.

## Build, test, lint

```sh
cargo build --workspace            # binaries land in target/debug/
cargo test --workspace
cargo clippy --workspace --all-targets
cargo fmt --check
```

`cargo test -p canvas-e2e` runs only the end-to-end tests: the real server, an rmcp HTTP client
on `/mcp`, the SSE stream and the lifecycle, plus a temporary git repository served through
`--base <repo>@<rev>`. Those tests spawn `git`, so it must be on the `PATH`.

## Run

The server takes the model of main as `--base` and any number of layers as `--layer NAME=SOURCE`.
A source is a directory holding `.canvas/`, or `<repo-dir>@<rev>` for `.canvas/` as committed at a
revision.

```sh
# two working-tree directories
cargo run -p canvas-server -- --base /path/to/main --layer feat=/path/to/feature

# git revisions of one repository (branch, tag, sha, HEAD~1)
cargo run -p canvas-server -- --base /path/to/repo@main --layer feat/x=/path/to/repo@feat/x
```

Open `http://127.0.0.1:7878/`. Other flags: `--bind ADDR` (default `127.0.0.1:7878`),
`--allow-host HOST` (extra `Host` values the MCP endpoint accepts when the server is reached under
another name), `--shutdown-timeout SECS` (default 10). SIGINT and SIGTERM stop it gracefully.
Log level comes from `RUST_LOG`.

### Repo mode

```sh
cargo run -p canvas-server -- --repo /path/to/repo [--default-branch NAME] [--include-remote] \
  [--include-working-tree] [--include-worktrees] [--poll-interval SECS] [--fetch-interval SECS] \
  [--layer-store memory|store]
cargo run -p canvas-server -- --project /path/to/repo [--store SPEC] [--branch NAME] ...   # model kept in a store
```

Serves a repository's default branch as the base and every other branch whose `.canvas/` differs
from it (and is not merged into it) as a live, read-only layer. The default branch is
`--default-branch`, else the manifest's `project.default_branch`, else git's `origin/HEAD`, else
`main` or `master`. The repository is polled every `--poll-interval` seconds (1 to 3600, default
2); layers appear, update and retire as branches are created, changed, merged or deleted, and open
pages update without a reload. Areas declared in the base manifest use their manifest colours.
`--include-remote` adds remote-tracking branches (`origin/x`); `--include-working-tree` adds the
uncommitted `.canvas/` as a layer named `HEAD`. `--include-worktrees` reads every other worktree
(`git worktree add`) that has a branch checked out: that branch's layer is the worktree's
`.canvas/`, uncommitted edits included, so a write there reaches open pages within about a second.
The layer button and its sidebar heading say `uncommitted` while the files differ from the branch
tip, the heading names the worktree folder and when its model last changed, and the button pulses
for a few seconds after each change. A model caught halfway through a write is read again a moment
later; if it still does not load, the layer keeps its last good model and says `model invalid` with
the reason. Detached and missing worktrees are left out. `--repo` excludes `--base` and `--layer`.
`--project` serves the same way over the model of the store the project uses (see
[Where the model lives](#where-the-model-lives)); it takes `--store` to name one and `--branch` to
choose the branch whose standing the header shows. `--include-working-tree` and
`--include-worktrees` need the project's own `.canvas/` (the in-repo store) and refuse to start
with another store. Edits
to repo layers arrive by committing to the branch; MCP `apply_ops` refuses them with
`layer_not_editable`. `canvas serve` runs the same server for the `--repo` of the CLI.

Seeing teammates' work: `--fetch-interval SECS` makes the server fetch from `origin` that often
(0 to 86400; the default, 0, never fetches), so branches others have pushed show up as layers with
no manual `git fetch`; add `--include-remote` to list them. A fetch only downloads, it never
pushes, and a fetch that fails (offline, a remote that refuses) is logged as a warning and the
server carries on; a project with no `origin` has nothing to fetch and says nothing. With a store
that has a remote, each fetch also brings in the models teammates pushed, where you have no changes
of your own on that branch, and the page header shows how the model stands (in sync, ahead, behind,
diverged, local only, remote only). The fetch uses your own git setup (credential helpers, `url.*.insteadOf`, `core.sshCommand`),
but it can never ask you anything: a remote that needs a typed password or an ssh passphrase fails
with a warning, so `origin` has to work non-interactively (an ssh key in the agent, a credential
helper, or a token in the URL) for fetching to succeed. Stopping the server also stops a fetch that
is still waiting on a slow remote. A remote branch whose local branch has the same commit, or is
ahead of it, is shown once, as the local one; if the remote one has commits the local one lacks,
both appear, and a remote branch whose name a local branch already holds is shown as
`remotes/origin/NAME`.

Keeping layer state: by default the state of a layer (whether it is drafting, proposed or
approved, its generated spec, and the changes of layers you drafted in the app) lives in the
server's memory and is gone after a restart. With `--layer-store store` (`git` works too) it is saved in the
model store's own place (for the default store, inside the repository itself, out of sight of your
branches and working files; for another store, with its models), so it survives restarts.
Layers of branches that have been deleted are cleaned up on their own; layers you drafted in the
app are never deleted automatically, even when a branch of the same name exists (the branch is
then skipped, with a warning, until you rename one of them). A generated spec stays valid for as
long as the main branch's model is unchanged, restarts included, and shows as out of date once it
changes. Nothing is pushed for you: to share saved layers with your team, push them yourself
(`git push origin 'refs/canvas/layers/*' 'refs/canvas/drafts/*'`); teammates then receive them
with a normal fetch (after `canvas init` has been run once in their clone), and a
teammate's branch layer starts from the state you saved for that branch. With a hidden-refs or
sidecar store, `canvas push` sends them with the model. `--layer-store store` needs `--repo` or
`--project`.

### MCP

- Over HTTP, on the same port: `http://127.0.0.1:7878/mcp` (streamable HTTP; the `Host` header must be
  loopback, a specific non-loopback bind address (not `0.0.0.0`) or an `--allow-host` value,
  otherwise the request is refused with 403). It shares
  the running server's app, so agent edits show up in open pages at once.
- Over stdio, as its own process with its own model (stdout carries the protocol, logs go to
  stderr):

  ```sh
  cargo run -p canvas-mcp -- --base /path/to/main --layer feat=/path/to/feature
  ```

Each MCP session has an active layer, set by `create_layer` or `select_layer`. The tool list
follows the active layer's lifecycle state and the server sends `tools/list_changed` when it
changes. Tool refusals are results with `is_error` and the body
`{"error": {"code": "...", "message": "..."}}` (for example `guard_failed`, `invalid_transition`,
`unknown_layer`, `layer_not_editable`, `invalid_op`; the full list is in `canvas-mcp/src/error.rs`); unknown tools and malformed arguments are protocol errors.

#### Narration tools

Narration is what agents say about a layer: a description of what it is doing and annotations
anchored on the graph. These tools work on any layer in any lifecycle state, including layers read
from branches, and every one takes an optional `layer` (default: the session's active layer).
`author` defaults to the name the MCP client gave in `initialize`, else `agent`.

| Tool | Arguments | Result |
| --- | --- | --- |
| `set_layer_description` | `text`, `layer?`, `author?` | `{layer, description}`; replaces the previous description |
| `annotate` | `anchor`, `kind`, `severity`, `text`, `layer?`, `author?` | the new annotation, open, with its id |
| `list_annotations` | `layer?`, `status?` | `{layer, description, annotations}`, optionally only one status |
| `resolve_annotation` | `id`, `status`, `layer?`, `author?` | the annotation with its new status |

- `anchor` is `{"type": "layer"}`, `{"type": "node", "id": ...}` or `{"type": "edge", "id": ...}`.
- `kind` is one of `gap`, `risk`, `question`, `decision`, `note`; `severity` is one of `must`,
  `should`, `info`; `status` is one of `open`, `resolved`, `dismissed`. They are `enum`s in the
  tools' input schemas, so any other word is rejected as a malformed argument before the tool runs.
  `resolve_annotation` also reopens (`open`) and records who changed the status in `status_by`:
  its `author`, else the MCP client's name, else `agent`.
- An annotation is `{id, anchor, kind, severity, status, status_by, text, author, created_at,
  updated_at}` (times are milliseconds since the Unix epoch; `status_by` is `null` until the
  status changes). `list_annotations` adds `orphaned` to each: the anchor names an element that is
  in neither the base nor the layer's branch model. Annotations come in the order they were added.
- A description is `{text, author, updated_at, stale}`, or `null`. It is `stale` once the layer's
  changes differ from the ones it was written against.
- `anchor` must name an element of the base or of the layer's branch model when it is written; a
  later removal only makes the annotation `orphaned`.
- Every layer summary (`list_layers` and the tools that return a layer) carries `open_annotations`,
  `highest_open_severity` (`null` without open annotations) and `description_stale` (`null` without
  a description).
- Refusals use the usual envelope. New codes: `unknown_annotation` (no such id on the layer),
  `unknown_anchor` (the anchor names no element), `too_many_annotations` (the layer holds its
  maximum), and `invalid_value` for a blank or control-character text, a text or author over its
  limit, or a malformed id. A write that loses a race with a
  structural write is retried a few times before it fails with `stale_version`.
- Limits (`NarrationLimits`, defaults): description 16 KiB, annotation 4 KiB, 500 annotations per
  layer, author 64 characters. Text may span lines; control characters other than newline and tab
  are refused, and an author is one line.

## The `canvas` CLI

`canvas [--project PATH] [--store SPEC] [--branch NAME] <command>` works on one project (default: the
current directory). The code is read from the project; the model is read from its store, the
project's own `.canvas/` unless a store is chosen (see [Where the model lives](#where-the-model-lives)).
`--repo PATH` keeps the model in that repository's own `.canvas/` whatever store is configured. Exit
codes: 0 ok, 1 findings or validation failure, 2 usage or environment error.

- `init`: writes `.canvas/canvas.json` and `.canvas/guide.md` from detected facts; never overwrites. When the
  repository has a remote called `origin`, it also teaches git to fetch the hidden canvas branches
  (layers and drafts that teammates pushed) on a normal `git fetch`. They arrive in their own
  place, so a layer you have not pushed yet is never overwritten. It adds each setting once, so
  running it again changes nothing; without an `origin` it says so and skips this. It never pushes
  or contacts the remote.
- `scan`: repository facts as JSON (directories, languages, build manifests, entrypoints, schema
  files, and the module graph of every language the extractor reads).
- `plan`: splits the repository into curation units; stored under `<git-dir>/canvas/plan.json`.
- `curate [UNIT | --all] [--update] [--dry-run]`: asks the configured agent for ops per unit,
  assigns ids, validates against the manifest and conventions, feeds errors back for a bounded
  number of retries and writes only validated results.
- `invariants import FILE`: the same loop for rules in CLAUDE.md, AGENTS.md or CONTRIBUTING files.
- `check [--json]`: format, vocabulary, container bounds, invariant rules and code references at
  `HEAD`; CI friendly.
- `check --ci [--rules ...] [--json]`: the check to run in CI. On top of the normal check, every
  file in `.canvas/` must be exactly what canvas itself would write (sorted keys, two-space
  indent, a final newline), so a hand edit or a stray reformat fails the build and names the
  file. It works from the checked-out files only and never touches the network; with a store that
  keeps the model outside the checkout (hidden-refs, sidecar), run `canvas pull --branch NAME`
  first, because a fresh CI checkout has no model and its `HEAD` is detached. In the JSON these
  show up as ordinary issues with the rule `not-canonical`; the shape is the same as without
  `--ci`.
- `check --rules[=NAME,NAME] [--rules-dir DIR] [--json]`: also runs the architecture rules kept in
  `.canvas/rules/`, all of them or only the ones you name. A rule you break is listed with the
  elements it flags; breaking a `must` rule makes the command fail, breaking a `should` rule only
  prints it. A name that matches no rule is a usage error. `--rules-dir` tries rule files from
  another folder on top of the repository's own (handy on a repository you may not edit); a rule
  name that exists in both places is an error. A bare `--rules` means all rules; `--rules=` with
  nothing after it is a usage error. With `--json` the output holds `findings` (the usual
  report) and `violations`; without `--rules` nothing changes.
- `backend show` and `backend set SPEC [--committed]`: show where the model is kept and who chose
  it, or choose a store for this machine (or for everyone, with `--committed`).
- `pull [--theirs]`, `push`, `status [--json] [--fetch]`, `force-unlock ID`: keep a shared store's
  local copy and its remote in step. `delete-model` removes the current branch's model from its
  store (and from the remote on the next push). `export DIR` and `import DIR [--replace]` move
  every branch's model and the layer records between stores. All of them are described in
  [docs/stores.md](docs/stores.md).
- `sync [--apply]`: re-resolves code references after the default branch moves.
- `diff REF [REF]`: layer summary between two refs (one ref: against the default branch). It also
  lists the rule violations the newer ref adds, judged by the rules that ref carries; a violation
  the older ref already had is not listed, and rules that only the older ref has are ignored. A
  rule that needs a checker this build does not have stops the command with an error instead of
  being skipped. The command exits 0 whenever the comparison ran, whatever it found.
  `--format markdown` prints the same report as a pull request comment: new rule violations first
  (`must` before `should`), then what was added, changed and removed. Post it from CI with your
  usual comment tool. `--format text|json|markdown` picks the output; `--json` still works.
- `describe LAYER [--text T | --file PATH] [--author NAME]`, `annotate LAYER --kind K --severity S
  [--node ID | --edge ID] [--text T | --file PATH] [--author NAME]`, `annotations LAYER [--status
  open|resolved|dismissed|all] [--json]` and `annotation resolve|dismiss|reopen LAYER ID [--author NAME]`: write and
  read layer narration. They are clients of a **running** server's MCP tools, not of the project
  files, so the tools stay the one implementation and open pages follow every change. `--server URL`
  names the MCP endpoint (default `http://127.0.0.1:7878/mcp`). The text comes from `--text`, from
  `--file` (`-` is standard input), or from standard input when neither is given (a terminal is
  not read: pass `--text`, `--file` or pipe the text); it must not be blank. `annotate` anchors on the layer unless `--node` or `--edge` is given and prints the new
  annotation's id. `annotations` lists open annotations by default and prints a table, or the
  server's JSON with `--json`. Exit codes: 0 done; 1 the server refused (its error code and message
  are printed); 2 the server could not be reached or the arguments are wrong. The connection and
  every call have deadlines. A call that gets no answer in time exits 2 saying the change may
  already be applied: check with `canvas annotations LAYER` before repeating it. Text that came
  from an agent is printed with control characters replaced.
- `schema [--kind ...]`: JSON Schema of the format for editors.
- `serve`: the repo-mode server, over the model of the store in use.

The agent is a command from `$XDG_CONFIG_HOME/canvas/config.toml` (or `--agent-config PATH`); it
gets the prompt on stdin and answers on stdout, and the CLI handles no credentials:

```toml
[agent]
command = ["claude", "-p", "--tools", ""]
timeout_secs = 600
```

## Working on canvas with canvas

canvas describes itself in `.canvas/`, and every task branch is a layer of that model.

1. Start a task: `scripts/new-task feat/my-change` makes the branch from `main` and a worktree
   in `../wt/canvas-spike/feat-my-change`. Build there with `CARGO_TARGET_DIR` set to the main
   checkout's `target/` (the script prints the line to export), so all worktrees share one
   build cache.
2. Update the model in the worktree after each completed task, not only at the end:
   `canvas sync --apply` for moved code refs, `canvas curate <unit> --update` for changed
   structure. Leaving it uncommitted is fine; commit it with the code.
3. `canvas check --ci --rules` must pass on the branch.
4. While it is open, `canvas-server --repo . --default-branch main --include-worktrees` shows
   the branch as a layer, read from its worktree: each model update reaches the page within
   about a second, marked `uncommitted` until it is committed. Merging it into `main` retires
   the layer on its own.

## Crates

Dependencies point downward:

```
canvas-cli -----> canvas-server   canvas-mcp
    |                  \         /
    +--------------->  canvas-app  ---->  canvas-extract
                            |
                       canvas-core
```

- `canvas-core`: pure model, ops, diff, compose, serialization, statecharts, lifecycle and ids.
  No I/O, clock or randomness.
- `canvas-extract`: per-language extraction (tree-sitter) through a registry of languages (TypeScript, Go and Rust; the
  rules of each are in `docs/canvas-format.md`); import resolution, reconciliation with git
  renames, drift detection, the review queue logic and the shared git runner.
- `canvas-app`: the use-case layer (`App`, layer store, model sources, diagrams, search, spec
  generation, change events, and storage and exposure of the review queue). Synchronous; clock and entropy are injected.
- `canvas-server`: axum server with the Datastar page, the SSE stream, the `/mcp` mount and the
  `canvas-server` binary.
- `canvas-mcp`: the rmcp adapter and the stdio `canvas-mcp` binary.
- `canvas-cli`: the `canvas` binary (adoption, curation with an agent, checks, sync, serve).
- `canvas-e2e`: tests only.

## The `.canvas/` format

A `.canvas/` directory holds a manifest (`canvas.json`), a curation guide (`guide.md`) and one
JSON file per node, edge and statechart. Files are canonical JSON, reading is strict, and a
directory without a manifest still loads as legacy v0. The full description (layout, manifest
fields, node `notes` and `props`, invariants, check rules, id rules) is in
[docs/canvas-format.md](docs/canvas-format.md). `canvas_core::serialize_canvas` and
`canvas_core::deserialize_canvas` write and read it; `serialize` and `deserialize` handle the model alone.

## Where the model lives

By default the model is the `.canvas/` directory of the project, committed with the code. A project
that cannot or does not want to carry canvas files can keep its model somewhere else, in a **store**,
and a team can share the model through a remote the way it shares code. There are four: the project's
own `.canvas/` (`in-repo`), hidden refs in the project's repository (`hidden-refs`), a separate git
repository (`sidecar`) and a plain directory (`local-dir`). The model is the same files whichever
store holds it, and `canvas export` and `canvas import` move it between them.

The store is chosen with `--store`, else by a `[store]` table in a committed `canvas.toml`, else by
your own `~/.config/canvas/stores.toml`. `canvas backend show` says which is in use and why. Models in
a store that has a remote are edited locally and shared with `canvas pull` and `canvas push`; two
people who change different parts of the model merge, and a part both changed is reported as a
conflict and never overwritten silently. The full description, including safety, CI use and the
limits, is in [docs/stores.md](docs/stores.md).

Describing a project you do not own, with the model kept in a sidecar repository and nothing added to
the project:

```sh
cd ~/code/someone-elses-app
canvas backend set sidecar:git@host:me/models.git   # remembered for this project on this machine
canvas init                                         # writes the model into the sidecar, not the tree
canvas curate --all
canvas push                                         # publish it to the sidecar's remote
```

A shared remote, two developers. The project's `canvas.toml` says `[store]` with
`spec = "hidden-refs:origin"`, so both use the project's own remote:

```sh
# Ana
canvas push                      # first publish of the model of her branch

# Ben, in his own clone
canvas pull                      # brings Ana's model in
canvas curate api --update       # edits his local copy; no network
canvas push                      # refused if Ana pushed meanwhile: pull first, then push
canvas status                    # in-sync, ahead, behind, diverged, local-only, remote-only or not-stored
```

To change one element by hand instead of curating it, export the model, edit its JSON and import it
with `--replace`; [docs/stores.md](docs/stores.md#editing-the-model-by-hand) has the steps.

## Layers

A layer is the diff between its model and the base. Layers are composed over the base in the order
the caller lists them (on the page, the order you toggle them on; in MCP, the `layers` argument),
and later layers win element values. Which elements conflict does not depend on the order: an
element touched by more than one composed layer is a conflict, drawn with class `conflict` on the
page and listed under `conflicts` in the `diagram` tool result (`node:<id>`, `edge:<id>`,
`machine:<id>`). Removed elements stay drawn from their base value, with `status-removed`.

### Rules on the page and in MCP

If the base model has architecture rules, the page marks what they flag: a magenta ring for a
`must` rule, a dashed amber one for a `should` rule, and a glow on a box that has a flagged element
inside it. The rings sit beside the change and conflict colours, so a flagged box still shows
whether it is new or changed. Hover a box or a line to read what is broken and which invariant asks
for it. A badge in the header counts problems that point at no box or line, such as a rule that
names something missing. The **Rules** button in the header turns the marks on and off. Marks follow the layers you have toggled
on, so you can see a breakage that only appears once two layers are combined. The `diagram` MCP tool
lists the same marks under `violations`, and `check_rules` runs the rules over the base or over
chosen layers and, for layers, also reports which violations are new compared with the base.
Rules always come from the base: a rule a branch adds or edits shows up once that branch is merged
(`canvas diff` is the exception, and judges with the head's rules).

### The changes sidebar

The right-hand side of the page lists what the toggled layers change. Each layer has a heading
with its counts of added, modified and removed elements, and, when the base has rules, how many
rule problems the layer brings in. Click a heading to open that layer. Inside, the changed boxes
and lines are grouped by where they sit in the drawing, and every row says in words whether it is
added, modified or removed, so you never have to rely on colour. A modified row also names what
changed.

Click a row and the drawing jumps to that element, opens the level it lives on, centres it and
pulses a blue ring around it. Click an empty spot on the canvas to clear the ring; dragging the
canvas to move around leaves the ring alone. A row that is greyed out cannot be shown in the
drawing, for example because a later layer removed again what an earlier one added; the row says
why. Rows that break a rule are marked "breaks a rule", and the rules a layer breaks are listed at
the top of its section with the boxes and lines involved, each one a button that takes you there.
Elements that more than one layer touches are marked "conflict" and listed together as well.

A long list shows the first rows and a **Show more** button for the rest; long lists of rules and
conflicts are cut the same way and end in a "+N more" line. The **Changes** button at the top of
the sidebar collapses it to give the drawing the full width; the browser remembers your choice.

### Layer narration on the page

When a toggled layer has a description or open layer-level annotations, a banner above the drawing
shows them per layer, with a marker when the description is stale. The banner's toggle hides it and
the browser remembers the choice. A drawn node or edge with open annotations carries a count badge
coloured by the most urgent severity (`must`, `should`, `info`), and hovering it lists the first
lines. A node the current depth does not draw counts toward its nearest drawn ancestor; an edge
counts only where it is drawn. In the changes sidebar each layer section has an **Annotations**
block: one row per annotation, clicking a node or edge row navigates to the element, while
layer-anchored and orphaned rows do not navigate. The **Open / Resolved / All** buttons filter the
rows in the browser (dismissed annotations count as resolved); the choice applies to every layer's
block. Open annotations are listed first, most urgent first, and the open and the closed ones are
capped separately, each with its own "+N more". The banner lists at most eight layer-level notes
per layer, most urgent first.

Narration lives in the layer's record. With the default `--layer-store memory` it is gone after a
restart; with `--layer-store store` it survives. A branch layer's narration is local, like its
lifecycle state: it is saved in the record of that branch and travels with a push or fetch of layer
records. When you and a teammate both narrated the same layer, `canvas pull` (or the server's fetch)
combines the two: every annotation is kept, the newer status and the newer description win, and the
output says what was decided (see [docs/stores.md](docs/stores.md#layer-records-on-pull-and-push)).

## Lifecycle

States: `drafting`, `proposed`, `approved`, `implementing`, `in_review`, `merged`, `abandoned`.

| From | Event | To | Guard |
| --- | --- | --- | --- |
| drafting | `propose` | proposed | |
| proposed | `approve` | approved | a current spec exists |
| proposed | `reject` | drafting | |
| approved | `start` | implementing | |
| implementing | `request_review` | in_review | |
| in_review | `merge` | merged | head is an ancestor of main |
| in_review | `changes_requested` | implementing | |
| any state but merged and abandoned | `abandon` | abandoned | |

`merged` and `abandoned` are terminal. Only `drafting` and `implementing` layers accept edits
(`apply_ops`). `generate_spec` writes the Markdown implementation spec of the layer: its node,
edge and machine changes as a checklist, plus a skeleton for each added or modified statechart. A
spec is current until the layer is edited or the base is replaced; `approve` fails with `guard_failed` otherwise. The
server and the stdio binary run without git facts, so `merge` always fails its guard there.
