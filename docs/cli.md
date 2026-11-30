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
  `origin` it says so and skips this. It never pushes or contacts the remote.
- `scan`: repository facts as JSON (directories, languages, build manifests, entrypoints, schema
  files, and the module graph of every language the extractor reads).
- `plan`: splits the repository into curation units, stored in `<git-dir>/cel/plan.json`.
- `curate [UNIT | --all] [--update] [--dry-run] [--json]`: asks the configured agent for ops per
  unit, assigns ids, validates against the manifest, the conventions and the rules in
  `.cel/rules/` (a new `must` violation is an error, a new `should` one a warning), feeds errors
  back for a bounded number of attempts and writes only validated results. A unit already in the model needs
  `--update`; `--all` reports such units as failed and exits 1.
- `invariants import FILE`: the same loop for the rules written in a document such as AGENTS.md or
  CONTRIBUTING.md, recorded as invariant nodes.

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

## Checking

- `check [--json]`: format, vocabulary, container bounds, invariant rules and code references at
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
  in both places is an error). With `--json` the output holds `findings` and `violations`.
- `diff REF [REF] [--format text|json|markdown]`: the layer between two refs (one ref: against the
  default branch), plus the rule violations the newer ref adds, judged by that ref's rules. It exits
  0 whenever the comparison ran. `--format markdown` prints it as a pull request comment.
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

## Serving

- `serve [--bind ADDR] [--include-worktrees] [--include-working-tree] [--include-remote]
  [--default-branch NAME] [--poll-interval SECS] [--fetch-interval SECS] [--layer-store
  memory|store]`: the live page and MCP for this project, over the store in use. Default bind
  `127.0.0.1:7878`. See [live-page.md](live-page.md).

## Narration

`describe LAYER [--text T | --file PATH] [--author NAME]`, `annotate LAYER --kind K --severity S
[--node ID | --edge ID] [--text T | --file PATH] [--author NAME]`, `annotations LAYER [--status
open|resolved|dismissed|all] [--json]` and `annotation resolve|dismiss|reopen LAYER ID [--author
NAME]` write and read layer narration. They are clients of a **running** server's MCP tools, so
open pages follow every change. `--server URL` names the endpoint (default
`http://127.0.0.1:7878/mcp`). The text comes from `--text`, from `--file` (`-` is standard input) or
from piped standard input; it must not be blank. `annotate` prints the new annotation's id.
Exit codes: 0 done; 1 the server refused (its error code and message are printed); 2 the server
could not be reached or the arguments are wrong. A call that gets no answer in time exits 2 saying
the change may already be applied: check with `cel annotations LAYER` before repeating it.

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
