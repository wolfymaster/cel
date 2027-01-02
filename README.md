# cel

cel describes a codebase as a hierarchy of diagrams you can drill into: systems, then services,
then the modules inside them, each box anchored to the code it stands for. Every git branch is a
layer you can toggle on top of the default branch, showing what the branch adds, changes and
removes in the architecture. Agents propose and narrate changes over MCP while people review them
visually on a live page. Architecture rules and invariants ("only the api calls the engine") are
checked against the model, locally and in CI. Git is the source of truth; the model can live in the
repository or in a separate store, shared like Terraform remote state.

The name comes from animation: a cel is a transparent sheet laid over a background, and a layer
here is exactly that.

![The live page with a branch layer toggled on: added and modified boxes on the diagram, the layer's description in the banner, and its changes and annotations in the sidebar's Layers tab](docs/images/live-page-layers.png)

- [How it works](#how-it-works)
- [Install](#install)
- [Set up a project](#set-up-a-project)
- [MCP](#mcp)
- [Agent instructions](#agent-instructions)
- [Architecture model (cel)](#architecture-model-cel)
- [Where the model lives](#where-the-model-lives)
- [Build, test, lint](#build-test-lint)
- [Crates](#crates)
- [Docs](#docs)
- [Status and limits](#status-and-limits)
- [Releases](#releases)

## How it works

```text
  code (TypeScript, Go, Rust)                  agents                 people
          |                                       |                       |
     extract + curate                      MCP (/mcp or stdio)      browser (/)
          v                                       v                       v
   .cel/ model of master <-- base --+--  cel-server: base + layers --> SVG page, SSE patches
   .cel/ model of feat/x --layer---+         rules, narration
   .cel/ in a worktree  --layer---+
```

**The model.** A `.cel/` directory holds one JSON file per element: `nodes/<id>.json`,
`edges/<id>.json`, `machines/<id>.json` for statecharts, plus a manifest (`cel.json`: project,
vocabulary of node and edge kinds, areas, levels, conventions), a curation guide (`guide.md`) and
optional architecture rules (`rules/<name>.json`). Ids are path-safe slugs. Nodes nest through
`parent_id`, which makes the drill-down hierarchy; each node has a contract and `code_refs`
(`{path, symbol}`) that `cel check` resolves against `HEAD`. A node of kind `invariant` records a
rule the code must keep, with `constrains` edges to what it governs and an optional link to a rule
file that a program checks. A node of kind `adr` is an architecture decision record: a long-term
decision with its date, reasoning, assumptions and constraints. It can link to a rule file too, and
a newer record can supersede it while it stays as history. Files are canonical JSON, so diffs and merges stay small. The full
format is in [docs/cel-format.md](docs/cel-format.md).

**Layers.** A layer is the structural diff between a branch's model and the default branch's:
elements added, modified and removed, by id. Layers compose over the base in order; an element two
toggled layers both touch is a conflict. In repo mode the server reads the repository directly:
every branch whose model differs is a layer, and with `--include-worktrees` a branch checked out in
a worktree shows its uncommitted edits within about a second.

**The live page.** The server lays the diagram out and renders SVG; Datastar keeps the page live
over server-sent events. A changes sidebar lists what each toggled layer does, rule violations are
ringed on the drawing, a banner shows each layer's description and annotations are badges on the
elements they are about. The sidebar's Code tab shows what a code change between two revisions
touches: a tree of the changed files, each linked to the box it belongs to in the layers you have
on, and a note on the diagram with the lines and symbols that changed. Details in
[docs/live-page.md](docs/live-page.md).

![The Code tab: the files changed since a revision as a tree, and a note beside the selected box listing its changed lines and symbols](docs/images/live-page-code.png)

**The lifecycle of a layer.** `drafting` -> `proposed` -> `approved` (needs a current spec) ->
`implementing` -> `in_review` -> `merged` (needs the branch to be in the default branch), with
`reject`, `changes_requested` and `abandon` along the way. A layer drafted through MCP takes ops
while drafting or implementing; a branch layer changes by committing to the branch.

**Extraction.** cel reads TypeScript, Go and Rust with tree-sitter: modules, exported symbols and
the import graph. `cel scan` reports the facts, `cel plan` splits the repository into units,
`cel curate` asks an agent to describe each unit and validates the answer before writing it, and
`cel sync` follows code refs when code moves.

**Stores.** By default the model is the project's own `.cel/`, committed with the code. It can
instead live in a plain directory, in hidden refs of the project's repository or in a separate
sidecar repository, and be shared with `cel push` and `cel pull`, which merge by element and
report conflicts rather than overwrite them.

**Narration.** A layer carries a description of what it is doing and annotations (gap, risk,
question, decision, note) anchored on the layer, a node or an edge. Agents write them over MCP,
people with `cel describe` and `cel annotate`, and they travel with the layer's record.

## Install

You need:

- a recent stable Rust toolchain (the crates use edition 2024, so Rust 1.85 or newer; developed
  with 1.99) and a C compiler, which the tree-sitter grammars build with;
- `git` on the `PATH`: cel runs it for everything it reads from a repository;
- for `cel curate` and `cel invariants import`, an agent command that reads a prompt on stdin and
  prints its answer on stdout (see [The agent for curation](#the-agent-for-curation)).

Install the latest release (Linux x86_64) with the installer:

```sh
curl -fsSL https://raw.githubusercontent.com/wolfymaster/cel/master/install.sh | sh
```

It checks the download against its sha256 and puts `cel`, `cel-server` and `cel-mcp` in
`~/.local/bin`. Set `CEL_VERSION=v0.1.0` to pin a release and `CEL_INSTALL_DIR` to choose another
directory.

While the repository is private, the raw URL and the release assets need authentication. Set
`GITHUB_TOKEN` (the installer sends it), and fetch the script with the GitHub CLI:

```sh
gh api -H 'Accept: application/vnd.github.raw' repos/wolfymaster/cel/contents/install.sh \
  | GITHUB_TOKEN=$(gh auth token) sh
```

or download a release by hand and unpack it:

```sh
gh release download v0.1.0 --repo wolfymaster/cel --pattern '*.tar.gz*'
```

Other platforms build from source. Install the three binaries from a clone:

```sh
git clone https://github.com/wolfymaster/cel
cd cel
cargo install --path cel-cli      # the cel command
cargo install --path cel-server   # cel-server, the page and MCP over HTTP
cargo install --path cel-mcp      # cel-mcp, MCP over stdio
```

or straight from the repository:

```sh
cargo install --git https://github.com/wolfymaster/cel cel-cli
cargo install --git https://github.com/wolfymaster/cel cel-server
cargo install --git https://github.com/wolfymaster/cel cel-mcp
```

For development, `cargo build --workspace` puts all three in `target/debug/`.

## Set up a project

This walk-through was run against a small repository with a TypeScript web app, a Go api and a Rust
engine.

**1. Create the manifest and guide.**

```sh
cd ~/code/shop
cel init           # .cel/cel.json and .cel/guide.md, from detected languages and manifests
cel scan           # the facts as JSON: languages, manifests, entrypoints, module graphs
cel plan           # curation units, one per component; stored in .git/cel/plan.json
```

Edit `.cel/guide.md` to say what counts as a component and how things are named; the agent reads
it.

**2. Describe the code.** `cel curate` needs an agent; configure one first (next section). Then:

```sh
cel curate --all       # or one unit: cel curate web
```

Each unit reports `[written]` with the nodes and edges it added, or `[failed]` with the reason.
A unit already in the model needs `cel curate web --update`. Without an agent configured, the
command stops with exit 2 and names the config file it looked for; you can still write the model
by hand (one JSON file per element, see [docs/cel-format.md](docs/cel-format.md)), or over MCP.

**3. Check and commit.**

```sh
cel check --ci --rules     # 0 errors, 0 warnings, 0 rule violations
git add .cel && git commit -m "Describe the architecture in .cel/"
```

`--ci` also fails on any file that is not exactly what cel writes; `--rules` runs the rules in
`.cel/rules/`.

**4. Watch it.**

```sh
cel serve --include-worktrees       # or: cel-server --repo . --include-worktrees
```

Open `http://127.0.0.1:7878/` (`--bind` picks another address). Make a branch, change the model on
it and commit: within a poll interval (2 seconds) the branch appears as a layer button. With
`--include-worktrees`, a branch checked out in a `git worktree` shows up with its uncommitted model
edits. `cel diff feat/x` prints the same change in the terminal, and `--format markdown` as a pull
request comment. In CI, `cel check --layers NAME --rules --format json` gates a pull request's
layer and `cel diff --layer NAME --format markdown` comments it; `GET /ready` tells you when
`cel serve` is up.

The page opens on the top level with no layers on. The address bar follows what you look at, so a
view can be bookmarked or shared and the browser's back button walks back through it:
`/node/<id>` is the diagram of one node (`/` the top level), with one `layer` parameter per layer
turned on, in the order they compose, as in `http://127.0.0.1:7878/node/api?layer=feat%2Fx`.

**5. Add a rule and an invariant.** A rule file is a check a program runs; an invariant node says
the rule matters and where it is written down:

`.cel/rules/no-calls-into-engine.json`:

```json
{
  "engine": "predicate",
  "format": 1,
  "message": "only the api may call the engine",
  "name": "no-calls-into-engine",
  "severity": "must",
  "spec": {
    "kind": "edge-filter",
    "unless": [{"src_owner": "api-api"}],
    "when": [{"dst_under": "engine-engine", "edge_kind": "calls"}]
  }
}
```

`.cel/nodes/inv-engine-behind-api.json`:

```json
{
  "code_refs": [],
  "contract": "Only the api calls the pricing engine.",
  "id": "inv-engine-behind-api",
  "kind": "invariant",
  "name": "Engine behind the api",
  "parent_id": null,
  "props": {"check": "rule:no-calls-into-engine", "severity": "must", "source": "AGENTS.md#Architecture"},
  "tags": []
}
```

plus a `constrains` edge from `inv-engine-behind-api` to `engine-engine`. The snippets are compact
for reading; on disk every file must be canonical (sorted keys, two-space indent), or
`cel check --ci` names it. `cel invariants import AGENTS.md` asks the agent to do this for the rules
a document states. A branch that adds a `calls` edge from the web app into the engine now fails
`cel check --rules`, `cel diff` lists the violation as new, and the page rings the edge.

**6. Describe and annotate a layer** on the running server:

```sh
cel describe feat/web-pricing --text "Prices the cart in the browser by calling the engine."
cel annotate feat/web-pricing --kind question --severity should --node engine-engine \
  --text "Should the engine get its own HTTP front?"     # prints the annotation id
cel annotations feat/web-pricing
cel annotation resolve feat/web-pricing <id>
```

The banner and the badges on the page update at once.

**7. Connect an agent** over MCP at `http://127.0.0.1:7878/mcp`, or run `cel-mcp` over stdio. See
[MCP](#mcp) below.

**8. Or keep the model out of the project.** For a project that should not carry `.cel/`:

```sh
cel backend set sidecar:git@host:me/shop-models.git    # or hidden-refs:origin, or local-dir:/path
cel init && cel plan && cel curate --all
cel push
```

[docs/where-the-model-lives.md](docs/where-the-model-lives.md) has a recipe for each store.

### The agent for curation

`cel curate` runs the command in `$XDG_CONFIG_HOME/cel/config.toml` (else
`~/.config/cel/config.toml`, or `--agent-config PATH`):

```toml
[agent]
command = ["my-agent", "--print"]
timeout_secs = 600
```

Any command works that reads the prompt on stdin and prints a JSON array of ops on stdout. It runs
in the repository with your environment; cel handles no credentials. The prompt asks the agent to
read the unit's files, so allow it read-only access to the repository. More in
[docs/cli.md](docs/cli.md#the-agent).

## MCP

The server speaks MCP at `/mcp` on its own port (streamable HTTP), sharing the model and layers the
page shows; `cel-mcp --base SOURCE [--layer NAME=SOURCE]...` serves one model over stdio. The `Host`
header must be loopback, the specific address the server is bound to, or a value given with
`--allow-host`; anything else gets 403. The same goes for every change made on the page.

```json
{"mcpServers": {"cel": {"type": "http", "url": "http://127.0.0.1:7878/mcp"}}}
```

```json
{"mcpServers": {"cel": {"command": "cel-mcp", "args": ["--base", "/path/to/repo@master"]}}}
```

Each session has an active layer, set by `create_layer` or `select_layer`. The tool list follows
that layer's lifecycle state, and the server sends `tools/list_changed` when it changes.

| Tool | Arguments | Result |
| --- | --- | --- |
| `list_layers` | | `{active_layer, layers}` |
| `create_layer` | `name` | layer summary; becomes active |
| `create_or_select` | `name` | layer summary; creates the layer when new, becomes active |
| `select_layer` | `name` | layer summary; becomes active |
| `diagram` | `focus?`, `layers?` | one level: `{focus, nodes, edges, conflicts, issues, rule_problems}` |
| `search` | `query`, `layers?` | `{hits}` |
| `diff` | `layer?` | `{layer, changes, new_violations}` |
| `check_rules` | `layers?`, `rules?` | `{violations, new_violations?}` |
| `list_adrs` | `node?`, `include_retired?`, `layers?` | `{adrs}`: the decision records to follow |
| `get_adr` | `id`, `layers?` | `{adr, current, history}` |
| `record_adr` | `title`, `decision`, `reasoning`, ... | the new decision record, on the active layer |
| `new_id` | | `{id}` |
| `apply_ops` | `ops` | `{layer, touched}`; refused when the layer is not editable |
| `generate_spec` | | Markdown spec of the active layer |
| `propose`, `approve`, `reject`, `start`, `request_review`, `merge`, `changes_requested`, `abandon` | | `{layer, valid_events}` |
| `set_layer_description` | `text`, `layer?`, `author?` | `{layer, description}` |
| `annotate` | `anchor`, `kind`, `severity`, `text`, `layer?`, `author?` | the annotation |
| `list_annotations` | `layer?`, `status?` | `{layer, description, annotations}` |
| `resolve_annotation` | `id`, `status`, `layer?`, `author?` | the annotation |

A refusal is a result with `isError` whose text is `{"error": {"code": "...", "message": "..."}}`;
unknown tools and malformed arguments are protocol errors. Branch layers are read-only:
`apply_ops` is refused with `layer_not_editable`, while reading, specs, lifecycle steps and
narration work on them. The arguments, result shapes, every error code and a curl session are in
[docs/mcp.md](docs/mcp.md).

## Agent instructions

For an agent working on a project that uses cel, and for the person wiring it up.

**What it needs.** The `cel` binary on the `PATH`, `git`, and either a running server
(`cel serve --include-worktrees` in the primary checkout) with the agent connected to its `/mcp`, or
`cel-mcp` over stdio. The HTTP route is better when a person reviews: the agent's layers,
descriptions and annotations show on their page as they happen.

**First steps on a project without a model** (in a branch, not on the default branch):
`cel init`, read and fill in `.cel/guide.md` with the person, `cel scan`, `cel plan`,
`cel curate --all` (or describe units over MCP yourself), then `cel check --ci --rules` until it
reports 0 errors, and commit `.cel/`.

**The loop while implementing a task:**

1. Work in a branch, ideally in its own worktree, so the server shows it as a live layer.
2. Change the model with the code, one step at a time: `cel sync --apply` when code moved,
   `cel curate <unit> --update` when structure changed, or a hand edit of the element's file.
3. Run `cel check --ci --rules` before every commit and fix what it reports.
4. Look up the decision records before a design choice (`list_adrs` or `cel adr list`) and follow
   them. When a new long-term decision is made, offer to record it (`record_adr` or `cel adr add`);
   to change one, supersede it.
5. Narrate the layer: `set_layer_description` with what the branch is doing (update it when that
   changes), `annotate` for gaps, risks, open questions and decisions, `resolve_annotation` when
   one is dealt with.

**Never:** put anything but model files under `.cel/` (it is rejected); leave a hand-edited file
non-canonical; push hidden refs (`refs/cel/*`) or run `cel push`, `cel pull --theirs`,
`cel import --replace`, `cel delete-model` or `cel force-unlock` unless asked; take the `approve`
or `merge` step for a person; resolve or dismiss an annotation someone else wrote without saying
why.

A block a project can paste into its AGENTS.md or contributor guide:

```markdown
## Architecture model (cel)

This repository describes its architecture in `.cel/`, one JSON file per element; every branch is
a layer of that model. While you work on a task:

- Work in a branch (a worktree is best). Keep `.cel/` in step with the code as you go:
  `cel sync --apply` after moving code, `cel curate <unit> --update` after changing structure.
- Run `cel check --ci --rules` before committing; it must report 0 errors and 0 rule violations.
- Before a design or architecture choice, look up the decision records that apply
  (`cel adr list --node <id>`, or `list_adrs` over MCP) and follow them. When a decision is made that
  settles how the system works from now on, offer to record it (`cel adr add`, or `record_adr`). To
  change a decision, record one that supersedes it; never edit or delete the old one.
- If a cel server is running, connect to its MCP endpoint (`http://127.0.0.1:7878/mcp` unless told
  otherwise). Describe your layer with `set_layer_description` and record gaps, risks, questions
  and decisions with `annotate`.
- Only model files belong in `.cel/`, and they must stay canonical (sorted keys, two-space indent,
  final newline); `cel check --ci` names any file that is not.
- Do not push `refs/cel/*`, run `cel push`, `cel pull --theirs`, `cel import --replace`,
  `cel delete-model` or `cel force-unlock`, approve or merge a layer, unless a person asks you to.
```

## Where the model lives

| Store | Where | What the project sees | Sharing |
| --- | --- | --- | --- |
| `in-repo` (default) | `.cel/` committed with the code | the directory | git branches |
| `local-dir:<path>` | a directory of versioned copies | nothing | none |
| `hidden-refs:origin` | `refs/cel/models/<branch>` in the project's repository | `cel.toml`, if committed | `cel push` / `cel pull` |
| `sidecar:<url>` | a separate git repository | nothing | `cel push` / `cel pull` |
| `object-store:s3://<bucket>/<prefix>` | an S3-compatible bucket (S3, R2, MinIO) | nothing | `cel push` / `cel pull` |

The store comes from `--store`, else the project's committed `cel.toml` (`cel backend set
--committed`), else your `~/.config/cel/stores.toml` (`cel backend set`), else the project's own
`.cel/`. `cel export` and `cel import` move a model between stores. The object-store backend keeps
the model in an S3-compatible bucket ([docs/store-protocol.md](docs/store-protocol.md)). Step-by-step
recipes for every store, two developers sharing one, conflicts and CI are in
[docs/where-the-model-lives.md](docs/where-the-model-lives.md); the reference is
[docs/stores.md](docs/stores.md).

## Build, test, lint

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets
cargo fmt --all --check
```

`cargo test -p cel-e2e` runs only the end-to-end tests: the real server, an MCP client on `/mcp`,
the SSE stream and the lifecycle, over temporary git repositories. The tests spawn `git`, so it
must be on the `PATH`.

cel describes itself in `.cel/`. To work on it, `scripts/new-task feat/my-change` makes the branch
and a worktree beside the repository (`$CEL_WORKTREES`, default `wt/<repo folder>`); keep the model
in step with the change and make `cel check --ci --rules` pass on the branch;
`cel-server --repo . --default-branch master --include-worktrees` shows the branch as a live layer.

## Crates

Dependencies point downward:

```text
cel-cli ----> cel-server ----> cel-mcp
   |              |               |
   +-----------> cel-app <--------+
                 |     |
       cel-extract     cel-rules
                 |     |
                 cel-core
```

- `cel-core`: pure model, ops, diff, compose, serialization, statecharts, lifecycle and ids. No
  I/O, clock or randomness.
- `cel-rules`: the architecture rule engines and the rule checks of a layer merge.
- `cel-extract`: per-language extraction (tree-sitter) through a registry of languages, import
  resolution, reconciliation with git renames, drift detection and the one git runner every crate
  uses.
- `cel-app`: the use-case layer (`App`, layer store, model sources and stores, diagrams, search,
  spec generation, narration, change events). Synchronous; clock and entropy are injected.
- `cel-server`: the axum server with the page, the SSE stream, the `/mcp` mount and the
  `cel-server` binary.
- `cel-mcp`: the MCP adapter and the stdio `cel-mcp` binary.
- `cel-cli`: the `cel` binary.
- `cel-e2e`: tests only.

The folders `core`, `extract`, `live`, `machines`, `dogfood` and `spikes` hold the earlier
TypeScript and Rust prototypes and their write-ups.

## Docs

- [docs/cel-format.md](docs/cel-format.md): the `.cel/` format.
- [docs/cli.md](docs/cli.md): every `cel` command.
- [docs/live-page.md](docs/live-page.md): the server, repo mode, layers, lifecycle and the page.
- [docs/mcp.md](docs/mcp.md): connecting agents, the tools and their errors.
- [docs/where-the-model-lives.md](docs/where-the-model-lives.md): setting up each store.
- [docs/stores.md](docs/stores.md): the store reference.
- [docs/store-protocol.md](docs/store-protocol.md): the object-store protocol.

## Status and limits

cel is early and unreleased; formats carry version numbers but may still change.

- The page is tested over HTTP and SSE, not in a real browser; no browser automation runs in CI.
- The object-store backend is tested against a local test server, not against AWS S3, R2 or MinIO.
- Code is extracted for TypeScript, Go and Rust; other languages can be described, but their code
  refs resolve only as paths and text.

## Releases

Releases are automatic. Every push to `master` runs semantic-release over the conventional commit
subjects since the last tag: `feat` makes a minor release, `fix` and `perf` a patch, and a
breaking change is also a minor while cel is below 1.0. It tags `vX.Y.Z`, commits the bumped
version in `Cargo.toml` and `Cargo.lock`, and creates the GitHub release. The workflow then
builds Linux x86_64 binaries, checks them, and attaches
`cel-X.Y.Z-x86_64-unknown-linux-gnu.tar.gz` with its `.sha256` and a `SHA256SUMS` file. Pushes
with nothing releasable (docs, tests, chores) release nothing. Running the workflow by hand
reports the next version and builds without releasing.

## License

[MIT](LICENSE). The bundled `datastar.js` is MIT too, see its
[license](cel-server/assets/datastar.LICENSE). Dependencies must be usable under a permissive
license; CI checks them against `deny.toml`.
