# The `cel` command

`cel [--project PATH] [--store SPEC] [--branch NAME] <command>` works on one project (default: the
current directory). The code is read from the project; the model is read from its store, the
project's own `.cel/` unless a store is chosen (see [where-the-model-lives.md](where-the-model-lives.md)).
`--repo PATH` keeps the model in that repository's own `.cel/` whatever store is configured. These
options can also follow the command name. Exit codes: 0 ok, 1 findings or validation failure, 2
usage or environment error.

## Adopting a project

- `init`: writes `.cel/cel.json` and `.cel/guide.md` from detected facts; never overwrites. When the
  repository has a remote called `origin`, it also teaches git to fetch the hidden cel refs (layers
  and drafts that teammates pushed) on a normal `git fetch`. They arrive in their own place, so a
  layer you have not pushed yet is never overwritten. Running it again changes nothing; without an
  `origin` it says so and skips this. It never pushes or contacts the remote. It also registers the
  project with the cel server (see [Projects](#projects)): `--name NAME` picks the name,
  `--no-register` skips it. In a repository that already has a model it registers and then reports
  that the model exists (exit 1), which is how a project that predates the registry joins.
- `scan`: repository facts as JSON (directories, languages, build manifests, entrypoints, schema
  files, and the module graph of every language the extractor reads).
- `plan`: splits the repository into curation units, stored in `<git-dir>/cel/plan.json`.
- `curate [UNIT | --all] [--update] [--dry-run] [--json]`: asks the configured agent for ops per
  unit, assigns ids, validates against the manifest, the conventions and the rules in
  `.cel/rules/` (a new `must` violation is an error, a new `should` one a warning), feeds errors
  back for a bounded number of attempts and writes only validated results. A unit already in the model needs
  `--update`; `--all` reports such units as failed and exits 1.
- `invariants import FILE`: the same loop for the rules written in a document such as AGENTS.md or
  CONTRIBUTING.md, recorded as invariant nodes. A large document is fine: the time it takes does
  not grow with the number of rules found.
- `invariants export`: prints the model's invariants, and the edges that tie them to what they
  constrain, as JSON (`{"invariants": [...], "constrains": [...]}`).
- `invariants import FILE.json [--replace] [--dry-run] [--json]`: loads such a file back, with no
  agent. Without `--replace` it only adds, and refuses an invariant that differs from the model's.
  With `--replace` the model's invariants become exactly the file's, in one write: edit the
  exported file, import it with `--replace`, then `cel push`. Nothing is written when the file
  does not fit the model.

### The agent

`curate` and `invariants import` run an agent: any command that reads a prompt on stdin and prints
its answer on stdout. It is configured in `$XDG_CONFIG_HOME/cel/config.toml` (else
`~/.config/cel/config.toml`, or `--agent-config PATH`):

```toml
[agent]
command = ["my-agent", "--print"]   # program and arguments; required
timeout_secs = 600                  # optional, 1 to 14400, default 600
max_output_bytes = 8388608          # optional, default 8 MiB, at most 64 MiB
```

The command runs in the repository with your own environment and permissions; cel passes no
credentials. The prompt carries the unit, the vocabulary, the conventions, the guide and the
existing model of the unit, and asks the agent to read the unit's files itself, so give it
read access to the repository and nothing more: run it in a non-interactive print mode with
read-only tools. An agent that cannot read files still answers, but only from the facts in the
prompt, which gives a thin model. The answer is a JSON array of ops; a run that changes `.cel/`
itself is rejected. Without a config file, `curate` exits 2 naming the file it looked for.

## Decisions

- `adr list [--node ID] [--all] [--format text|json]`: the architecture decision records to follow.
  `--node` keeps those that apply to one part of the system; `--all` adds superseded and rejected ones.
- `adr show ID [--format text|json]`: one record in full, with what replaced it and what it replaced.
- `adr add TITLE --decision TEXT --reasoning TEXT`: records a decision in the working branch's model,
  dated today. `--considerations`, `--assumptions` and `--constraints` add the background,
  `--governs` names the nodes it is about, `--rule` the rule that checks it, `--supersedes` the older
  records it replaces and `--relates` ones to read with it. `--status proposed` records one that is
  still being discussed; `--severity should` makes it advice rather than a requirement.

To change a decision, add a new record that supersedes the old one. The old one stays as history and
its rule stops being checked, unless something else still links to it.

Exit codes: 0 done; 2 could not run (no such record or node, a title already in use).

## Checking

- `check [--format text|json]`: format, vocabulary, container bounds, invariant rules and code references at
  `HEAD`.
  It also warns about every extracted module inside the manifest's `extract` scope that the
  model has no place for (rule `unowned-module`). A ref covers a module when it names the file, a
  directory above it or a glob matching it, whatever symbol it carries. A module no ref covers
  still has a home, the nodes whose refs sit in the closest enclosing directory that has any
  (refs to files at the repository root do not count), and is not reported; only a module with
  neither is. Exclude what should not be described in `extract.exclude`.
- `check --ci`: on top of that, every file in `.cel/` must be exactly what cel itself would write
  (sorted keys, two-space indent, a final newline), so a hand edit or a stray reformat fails and
  names the file (rule `not-canonical`). It works from the checked-out files only and never
  touches the network; with a store that keeps the model outside the checkout, run
  `cel pull --branch NAME` first.
- `check --rules[=NAME,NAME] [--rules-dir DIR]`: also runs the architecture rules in
  `.cel/rules/`, all of them or the ones named. Breaking a `must` rule fails the command; breaking a
  `should` rule only prints it. `--rules-dir` adds rule files from another folder (a name defined
  in both places is an error). `--packs-dir DIR` (default `rule-packs/`) is where the rule packs
  pinned in `cel.json` live, one folder per pack; each must match its pinned version exactly. With
  `--format json` (or its alias `--json`) the output holds `findings` and `violations`.
- `check --layers NAME[,NAME] [--rules[=NAME,NAME]] [--rules-dir DIR] [--format json]`: judges a
  pull request's stored layers before they merge. The layers are laid over the model in `.cel/`
  and the rules (all of them unless `--rules` names some) run over the result. The JSON holds
  `layers`, `findings`, `violations` (every violation of the merged model) and `new_violations`
  (the ones the layers introduce, which the model alone does not have). Exit 0 when the findings
  pass and the merged model breaks no `must` rule, 1 otherwise, 2 when the check could not run
  (for example a layer that does not exist).
- `diff REF [REF] [--format text|json|markdown]`: the layer between two refs (one ref: against the
  default branch), plus the rule violations the newer ref adds, judged by that ref's rules. It exits
  0 whenever the comparison ran. `--format markdown` prints it as a pull request comment.
- `diff --layer NAME [REF] [--format text|json|markdown]`: the same report for a stored layer laid
  over the model at REF (default: the default branch), judged by REF's rules. The report's `head` reads
  `layer:NAME`; JSON keys are `base`, `head`, `added`, `modified`, `removed` and `new_violations`.
- `impact REF [REF] [--json]`: the nodes a code change touches. Each file that differs between
  the two refs (one ref: against the default branch) is looked up in the model at the newer ref
  through the same coverage rule as `unowned-module`; a deleted file, or the old path of a renamed
  one, is looked up in the model at the older ref. A file no node names is listed under its home
  nodes and marked `(nearby)`. Changed files inside the `extract` scope with no home at all are
  listed as unmapped. Under each file it lists the changed line ranges (one
  `git diff` per file; `del 12-14` marks lines that were removed outright, and a file that only
  moved has none) and the symbols whose declaration
  was added, removed, changed or renamed, each with the lines it spans and, for an edited symbol,
  the lines inside it that changed (`~ big 3-8 (edited 5)`; a deletion inside a symbol has no
  line left to point at, so it is not listed). A file that only moved lists no symbols. This reads the code
  at both refs, so it takes as long as two extractions. A moved Go package or Rust module
  directory is not followed: its symbols read as removed from the old place and added to the new
  one. It exits 0 whenever the comparison ran.
- `sync [--apply]`: re-resolves code references after the default branch moved; `--apply`
  rewrites the refs that moved to exactly one place.
- `schema [--kind manifest|node|edge|machine|ops|rule]`: the JSON Schemas of the format.

## Projects

One cel server and one UI can host many projects. The user's registry (`projects.toml` in the config
directory, `$XDG_CONFIG_HOME/cel` or `~/.config/cel`) lists them: a name and the repository's path.
Where each project keeps its model is still decided by the project's own `cel.toml`, the user's
`stores.toml` or its `.cel/`. On the server a project's pages live at `/p/<name>/` and its MCP
endpoint at `/p/<name>/mcp`; a server with a single project also answers the old `/` and `/mcp`.

`cel init` registers the project under a name taken from the manifest, else the directory. A name
that another repository holds is asked about on a terminal (Enter takes the next free name, a typed
name is used, `-` skips). With no terminal, or with `--name`, it exits 1 and says to pass `--name`
or `--no-register`. Without a config directory (neither `XDG_CONFIG_HOME` nor `HOME`) init says the
project was not registered and carries on. Registering again with the same path is harmless.

- `projects list [--format json]`: the registered projects, with their paths and URLs.
- `projects add [PATH] [--name NAME]`: registers a repository without initialising it. An explicit
  name for a path that is registered under another name renames it.
- `projects remove NAME`: forgets a project; its files are left alone.
- `projects show [NAME] [--format json]`: name, path and URLs; without a name, the project that
  holds the current directory.

Exit codes: 0 done; 1 refused (a name taken, no such project); 2 could not run.

## Serving

- `serve [--bind ADDR] [--include-worktrees] [--include-working-tree] [--include-remote]
  [--default-branch NAME] [--poll-interval SECS] [--fetch-interval SECS] [--sync] [--layer-store
  memory|store]`: the live page and MCP for this project, over the store in use. Default bind
  `127.0.0.1:7878`. See [live-page.md](live-page.md).
- `serve --all [--bind ADDR] [--poll-interval SECS]`: serves every project in the registry from one
  server, following the registry while it runs. It takes no repository options (`--repo`,
  `--project`, `--store`, `--branch`) because each project resolves its own store.

The server also answers `GET /healthz` (200 `{"status":"ok"}` while the process runs) and
`GET /ready` (200 `{"status":"ready"}` while it takes traffic). The port opens only after the
model is loaded, so a probe that cannot connect means "not ready yet"; once shutdown begins
`/ready` answers 503 so a load balancer stops routing while open streams drain. Use `/ready` to
wait for the server in CI.

## Narration

`describe LAYER [--text T | --file PATH] [--author NAME]`, `annotate LAYER --kind K --severity S
[--node ID | --edge ID] [--text T | --file PATH] [--author NAME]`, `annotations LAYER [--status
open|resolved|dismissed|all] [--json]` and `annotation resolve|dismiss|reopen LAYER ID [--author
NAME]` write and read layer narration. They are clients of a **running** server's MCP tools, so
open pages follow every change. `--server URL` names the endpoint; without it the commands use the
MCP endpoint of the registered project that holds the current directory (`/p/<name>/mcp`), else
`http://127.0.0.1:7878/mcp`. The text comes from `--text`, from `--file` (`-` is standard input) or
from piped standard input; it must not be blank. `annotate` prints the new annotation's id.
Exit codes: 0 done; 1 the server refused (its error code and message are printed); 2 the server
could not be reached or the arguments are wrong. A call that gets no answer in time exits 2 saying
the change may already be applied: check with `cel annotations LAYER` before repeating it.

## Layers in CI

`layer upsert|check|abandon|delete|gc` work on a layer straight in the model's store, with no server
running, so a pull request job can keep one layer per pull request. They use the same store as every
other command (`--store`, `cel.toml`, `stores.toml`). With a shared store (object-store, sidecar,
hidden-refs with a remote) each command first fetches the layers others have written and afterwards
sends its own change, so the layer is visible to the next job and to everyone using the store.
Every command takes `--format text|json` (text is the default); with `json` the result is one
object on standard output.

- `layer upsert NAME [--from DIR | --ops FILE] [--description-file PATH | --description TEXT]`:
  creates the layer, or brings it level with the input. `--from DIR` makes the layer's model the one
  in `DIR/.cel/`; `--ops FILE` makes it the current model with the ops in `FILE` (a JSON array)
  applied. Run again with the same input it changes nothing. Without either, only the layer's
  existence is ensured. The description is read from a file, from standard input (`--description -`)
  or taken from the command line, so a job can pipe in the pull request's title and body. A layer
  that is abandoned, merged, in review or read from a branch takes no new content and the command
  is refused; delete it first to start over.
- `layer check NAME [--rules[=a,b]]`: the model with the layer merged over it, and the rules run
  over the result. The same report and exit status as `cel check --layers NAME`.
- `layer promote NAME`: for the job that runs after the pull request merged. It applies the
  layer's changes to the model in `.cel/` (written like any other model change, so push it to share
  it), marks the layer merged and says what changed. Running it again changes nothing and still
  succeeds. It is refused (exit 1) for an abandoned layer, a layer that mirrors a git branch, and a
  layer whose changes no longer fit the model; nothing is written then. It is also refused while a
  [branch linked to the layer](live-page.md#branches-of-a-layer) is not merged, naming the branches:
  it looks at those of the repository it runs in and keeps what it saw, and takes those of other
  codebases as last seen, so running it in each repository after its merge ends in one promotion. A layer that never went
  through the review steps can be promoted: running the command is the statement that the pull
  request is merged.
- `layer abandon NAME`: marks the layer abandoned. Abandoning one already abandoned is a success.
- `layer delete NAME`: removes the layer. A layer that is already gone is a success. A layer that
  mirrors a git branch is refused: delete the branch.
- `layer gc [--older-than DURATION] [--dry-run]`: permanently deletes the drafts that were
  abandoned longer ago than `DURATION` (a number and a unit, `s`, `m`, `h`, `d` or `w`; default
  `14d`), and the specs stored with them, from the shared store. `--dry-run` lists what would go.
  Only an object-store can do this; another store fails with exit 2. Run it on a schedule.

Exit codes: 0 done; 1 the command ran and found problems or was refused (rule violations from
`check`, a layer that cannot take new content, a change another writer beat to the store, a `gc`
that could not finish a layer); 2 it could not run (unknown layer, bad input, the store or network
failing).

JSON results:

```json
{"layer": "pr-7", "action": "created", "state": "drafting", "described": true}
```

for `upsert`, `promote`, `abandon` and `delete`. `action` is `created`, `updated`, `unchanged`,
`promoted`, `already_merged`, `abandoned`, `already_abandoned`, `deleted` or `absent`; `promote`
adds `folded`, the counts of nodes and edges it added, modified and removed in the model; `state` is `null` once the layer is gone; `described` is
true when this run wrote a description. `check` prints the same object as `cel check --layers
--format json` (`layers`, `findings`, `violations`, `new_violations`). `gc` prints:

```json
{"dry_run": false, "removed": [{"name": "pr-7", "versions": 3, "objects": 1}],
 "failed": [], "unreadable": []}
```

A typical pull request job:

```sh
cel pull --branch "$BRANCH"
cel layer upsert "pr-$NUMBER" --ops ops.json --description-file pr-body.md
cel layer check "pr-$NUMBER" --format json
# when the pull request closes
cel layer abandon "pr-$NUMBER"
```

## Plans

While an agent works it can keep a plan: a short list of tasks and the order they must happen in. A
task that has several steps of its own can have a plan of its own, nested under it. `cel plans` lets
you read and change these plans from the terminal; it does not need a server, and it works in any
git repository, with or without a model.

- `plans list [--format text|json]` shows every top-level plan with its progress, and the plans
  nested under its tasks, indented.
- `plans show NAME [--format text|json]` shows one plan: each task and where it stands, what can
  start now, the files and layer nodes each task points at, and any plan nested under a task.
- `plans tree NAME` shows a plan with the progress of everything nested under it.
- `plans create NAME --title TITLE [--description TEXT]` starts an empty plan. Add
  `--parent PLAN --node TASK` to nest it under a task of another plan in the same step; if that
  cannot be done, no plan is created.
- `plans link NAME TASK --plan CHILD` nests an existing plan under a task, and
  `plans unlink NAME TASK` takes it out again (the nested plan itself is kept).
- `plans create ... --release RELEASE` puts the new plan into a release, and
  `plans move NAME RELEASE|none` moves a top-level plan into one, or out of any.
- `plans decide NAME NODE OPTION` takes a decision: it becomes done with that option, and the
  steps only the other options lead to are marked `skipped` (they count as satisfied and are left
  out of progress). `plans show` lists a decision's options with the one taken marked, and names
  the option each edge leaving a decision belongs to. Agents add decisions through MCP.
- `plans wait [NAME] [--release RELEASE] [--server URL] [--format text|json]` waits until you write to the agent in a
  plan's chat, then prints your message, with the question it answers and
  the conversation before it, and exits. An agent runs it in the background so that your
  reply reaches it even when it has stopped to wait. It also exits when every plan it watches is
  complete. Add `--server` with the project's MCP address when the plans are kept by a cel server on
  another machine.

The rules: a plan can sit under only one task, a plan cannot end up inside itself, and a task with
a nested plan can be marked done only once that plan is complete. The command refuses anything
that breaks them and says why, leaving the plans as they were.

Exit codes: 0 done; 1 refused (no such plan, a name already taken, a link the rules forbid); 2 the
command could not run (a plan file that cannot be read, or a mistake in the command line).

## Releases

A release (or feature) is what plans ship with: it groups related plans, and every plan in it must
be complete before it can ship. Releases that are open at the same time are usually unrelated.
`cel releases` reads and changes them from the terminal, with no server, in any git repository.

- `releases create NAME --title TITLE [--description TEXT]` starts an empty release.
- `releases list [--format text|json]` shows each release with where it stands (planned,
  in_progress, ready or shipped) and its plans.
- `releases show NAME [--format text|json]` shows one release: its plans, the order they must
  finish in, and its layer.
- `releases need add|remove RELEASE PLAN NEEDS` makes `PLAN` finish after `NEEDS` (or drops that
  ordering). Both must be top-level plans of the release, and the order must not loop.
- `releases layer RELEASE LAYER|none` names the layer that models the whole release.
- `releases ship NAME` signs a ready release off. A release is ready when it has plans, every plan
  is complete and nothing is blocked; only a person ships, there is no agent tool for it.
- `releases delete NAME` removes a release that holds no plans.

A plan nested under a task ships with its parent's release, so only top-level plans move between
releases. A shipped release keeps its plans and refuses every change.

Exit codes: 0 done; 1 refused (no such release, a name already taken, shipping one that is not
ready, deleting one that still holds plans); 2 the command could not run.

Plans are never committed: they do not live in `.cel/`. With an object-store or local-dir store they
live in the store, and `push` and `pull` share them through the bucket; with any other store they live
in the repository's git directory, on this machine only. See
[Plans and releases](stores.md#plans-and-releases).

## Stores

- `backend show`, `backend set SPEC [--committed]`: where the model is kept and who chose it, or
  choose a store for this machine (or for everyone, with `--committed`).
- `pull [--theirs]`, `push`, `status [--json] [--fetch]`, `force-unlock ID`: keep a shared store's
  local copy and its remote in step.
- `delete-model`: removes the current branch's model from its store (and from the remote on the
  next push).
- `export DIR`, `import DIR [--replace]`: move every branch's model and the layer records between
  stores.

All of them are described in [stores.md](stores.md).
