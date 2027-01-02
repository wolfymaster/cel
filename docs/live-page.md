# The server and the live page

`cel-server` (and `cel serve`, which runs the same server for the CLI's project) serves the model
as a live diagram at `/`, its SSE stream at `/stream` and MCP at `/mcp` ([mcp.md](mcp.md)); a server
hosting several projects serves each under `/p/<name>/` ([below](#several-projects-on-one-server)). The page
is server-rendered SVG driven by Datastar: the server lays the diagram out, and every change reaches
open pages as an SSE patch, without a reload.

## Starting it

```sh
# repo mode: the default branch is the base, every other branch a layer
cel-server --repo /path/to/repo [--default-branch NAME] [--include-worktrees] [--include-working-tree] \
  [--include-remote] [--poll-interval SECS] [--fetch-interval SECS] [--sync] [--layer-store memory|store]

# repo mode over a model kept in a store
cel-server --project /path/to/repo [--store SPEC] [--branch NAME] ...

# fixed sources: a directory holding .cel/, or <repo-dir>@<rev>
cel-server --base /path/to/repo@master --layer feat/x=/path/to/repo@feat/x

# every project in the registry `cel init` writes, one server for all of them
cel-server --registry [FILE] [--data-dir DIR] [--poll-interval SECS] ...
```

Common flags: `--bind ADDR` (default `127.0.0.1:7878`), `--allow-host HOST` (another name
the server is reached under; without it the MCP endpoint and every change made on the page are refused
there), `--shutdown-timeout SECS` (default 10). SIGINT and SIGTERM stop it
gracefully. The log level comes from `RUST_LOG`.

## Several projects on one server

`--registry` serves every project listed in a registry file (default: `projects.toml` in the user's
cel config directory, `~/.config/cel/` unless `XDG_CONFIG_HOME` says otherwise). The registry names
each project and the repository it lives in:

```toml
[[project]]
name = "api"
path = "/home/me/code/api"
```

Each project is loaded the way `--project PATH` loads it: its model is kept where its own
`cel.toml`, else the user's `stores.toml`, else its `.cel/` says. The polling options
(`--poll-interval`, `--fetch-interval`, `--sync`, `--include-*`, `--layer-store`,
`--default-branch`) and `--push-author` apply to every project. The registry is read again every
couple of seconds: a project added to it starts, a project removed from it stops (its open streams
and MCP sessions end), and a project whose path or `push` address changed is restarted. A project
that cannot start does not stop the others: it is listed with the reason on the Projects page,
answers `503 project_unavailable`, and is tried again when the registry changes or, failing that,
every thirty seconds. A registry that cannot be read at startup is an error; one that breaks while
running leaves the projects as they are and says so on the Projects page.

### Registering projects over MCP

A server started with `--data-dir DIR` (an absolute path) lets callers add and remove projects over
MCP, at the server's own `/mcp`. A server started with `--registry` always has that endpoint, whatever
number of projects it hosts, but without `--data-dir` it refuses `register_project`. Besides the tools below it lists every project tool.

- `register_project {name, repo?, store?, codebases?}` adds a project and returns where its pages and MCP
  endpoint are. Registering the same arguments again changes nothing; the same name with another
  repo or store is refused until it is unregistered.
- `unregister_project {name}` stops serving the project. Its clone and model stay in the data
  directory, so registering the name again resumes them.
- `list_projects` shows each project's state and the reason when it failed to start, how its codebases
  stand, and, for a model kept in a store with a remote, `sync`: how it stands to the remote, whether
  conflicts wait to be settled, and the last problem.
- `add_codebase {project?, codebase: {name, repo, default_branch?, folder?, description?}, current?}` adds
  a repository to a project, as `cel codebases add` does but without its backup. It applies to everybody at
  once, and there is no tool to take a codebase off again. When the project had one codebase or listed none,
  every reference in the diagram, layers and plans that names no codebase then names the first one; `current`
  is what to call the project's own repository when it lists none yet. Refused with `model_not_owned` for a
  model kept in the project's repository, which lists its codebases in a commit, and with `store_in_codebase`
  when the model would sit inside one of several repositories.
- `sync_project {project?}` fetches the project's repositories and brings its model level with its store's
  remote now, also on a server started without `--fetch-interval`. It returns before that is done. It sends
  changes only on a server started with `--sync`.
- `list_conflicts {project?}` and `settle_conflict {project?, branch, target, keep, seen?}` do what the
  Conflicts page does: show both versions of what was changed differently, and keep `ours` or `theirs`.
  `seen` is the value `list_conflicts` gave, so that a choice is refused when the remote changed since.
- `use_project {name}` makes a project this session's default. It is a convenience: every project
  tool is listed on this endpoint from the start and takes an optional `project` argument naming the
  project it acts on, so a client that reads the tool list only once, when it connects, works too.
  A call that names no project and follows no `use_project` is refused with `project_required`. Each
  project keeps its own active layer within a session. A project's own endpoint, `/p/<name>/mcp`,
  stays available for a client that wants a fixed one.

`store` says where the project's model is kept, the way the project itself would configure it:

| Project | Send | What the server does |
| --- | --- | --- |
| Model committed in the repository | `repo` | clones it to `DIR/repos/<name>` and serves its `.cel/`; with `--fetch-interval` branches show up as layers |
| Model in a bucket, a sidecar repository or hidden refs | `repo` and `store` (`object-store:s3://...`, `sidecar:<url>`, `hidden-refs`) | clones the code and reads the model from the store |
| Model not committed anywhere | `store` `local-dir`, no `repo` needed | keeps the model in `DIR/models/<name>`; the agent fills it through the project's own MCP endpoint |
| Several repositories | `codebases` (a list of `{name, repo, default_branch?, folder?, description?}`), no `repo` | keeps the model in `DIR/models/<name>`, starting with an empty one that lists them, and clones each; see [Codebases](#codebases) |

`codebases` works with the `local-dir` store only. A model that is already there is never changed: it
is used when it lists the same codebases, else the registration is refused. For another store, put a
`cel.json` that lists the codebases there and register the project without `codebases`.

A `repo` must be an `https://` or `git://` URL without credentials, an `ssh://` URL or
`user@host:path`; local paths and `file:` are refused. A private repository is reached with a
[stored SSH key](#ssh-keys), or with an SSH key or credential helper set up for the user the server
runs as. A `local-dir` store takes no
location: the server picks it from the name. Clones and models are always placed under the data
directory by project name, never by anything else the caller sends.

The endpoint has no authentication of its own: anyone who can reach it can make the server clone
repositories and write to its data directory. Run it on a trusted network or put a gateway in
front of it.

Where things are:

- `/p/<name>/` is a project's whole UI (`/p/<name>/plans`, `/p/<name>/releases`, `/p/<name>/stream`,
  ...), and `/p/<name>/mcp` is its MCP endpoint. Every link and stream a project's pages use stays
  under that prefix.
- `/projects` is the Projects page: a card per project with its repository, plan count and
  unshipped releases and their status, and above them **Waiting on you**, every blocked step in
  every project with its question, linking to that plan's chat. Its notification button and tab
  title work as on the plans page. It redraws live as projects start and stop and as plans and
  releases change. Inside a project the header has a **Projects** link and the project's name.
- A server that hosts exactly one project (a registry with one entry, or `--repo`, `--project` or
  `--base`) also answers at the root, with the same pages and no prefix (`/`, `/plans`), so
  URLs configured before projects existed keep working. With zero or several projects `/` is the
  Projects page and the other root pages are `404`. A server started with `--registry` answers `/mcp`
  with its own tools whatever number of projects it hosts; see
  [Registering projects over MCP](#registering-projects-over-mcp).
- `/ssh-keys` is the page of the keys the server pulls with; see [SSH keys](#ssh-keys).
- `/datastar.js`, `/healthz` and `/ready` belong to the server, not to a project.

### SSH keys

A server started with `--registry` and `--data-dir` can hold private SSH keys, so it can pull private
repositories with an SSH address (`ssh://host/path` or `user@host:path`).

To add one, open **SSH keys** from the Projects page, give the key a name, and choose the private key
file or paste its text. Then give the public key, which the page has a button to copy, to the host of
the repository. Repositories that could not be pulled are tried again at once, and the page shows how
each one went. When a repository needs a key, its project's card on the Projects page links here.

You do not say which key belongs to which host. The server tries each stored key, then the SSH setup of
the user it runs as, and starts with the one that worked the next time. Addresses with `https://` or
`git://` never use the keys.

- **Anyone who can open the page can use the keys.** The server has no sign-in. Use a key that can only
  read, unless you want to [push layers](#pushing-a-drafted-layer), and run the server on a trusted
  network or behind a gateway.
- A key must not have a passphrase: nobody is there to type it in.
- The page never shows a private key once it is stored, and no MCP tool takes or returns one.
- Keys are kept in `ssh-keys` in the data directory, readable only by the user the server runs as. They
  are not encrypted, so a backup of the data directory contains them.
- The first time the server meets a host it remembers the host's identity. When that changes later, it
  refuses to connect and says `Host key verification failed`. If you expected the change, forget the old
  identity with `ssh-keygen -R <host> -f <data-dir>/ssh-keys/known_hosts`.

## Repo mode

The default branch is `--default-branch`, else the manifest's `project.default_branch`, else git's
`origin/HEAD`, else `master` or `main`. Every other branch whose `.cel/` differs from it and is not
merged into it is a read-only layer. The repository is polled every `--poll-interval` seconds (1 to
3600, default 2); layers appear, update and retire as branches are created, changed, merged or
deleted.

- `--include-worktrees` reads every linked worktree (`git worktree add`) that has a branch checked
  out: that branch's layer is the worktree's `.cel/`, uncommitted edits included, so a write there
  reaches open pages within about a second. The layer says `uncommitted` while its files differ from
  the branch tip, and its button pulses after each change. A model caught halfway through a write is
  read again a moment later; if it still does not load, the layer keeps its last good model and says
  `model invalid` with the reason.
- `--include-working-tree` adds the uncommitted `.cel/` of the main checkout as a layer named `HEAD`.
  This and `--include-worktrees` need the project's own `.cel/` (the in-repo store).
- `--include-remote` adds remote-tracking branches (`origin/x`). A remote branch whose local branch
  has the same commit, or is ahead of it, is shown once, as the local one.
- `--fetch-interval SECS` fetches `origin` that often (0 to 86400; 0, the default, never fetches).
  A fetch only downloads: your own branches and files stay as they are. A repository the server
  cloned itself (see [Registering projects over MCP](#registering-projects-over-mcp)) also moves
  forward to what was fetched, so work merged upstream shows up. It uses your own git setup but can never prompt, so `origin` must work
  non-interactively. With a store that has a remote, each fetch also brings in teammates' models
  where you have no changes of your own, and the header shows how the model stands.
- `--sync` also merges and sends your changes, plans and layers included, without anyone running
  `cel pull` or `cel push`. See [Serving a store](stores.md#serving-a-store).
- A model that lists [codebases](cel-format.md#codebases) has each of them followed on its own: see
  [Codebases](#codebases).
- `--layer-store store` (`git` is an alias) keeps layer state (lifecycle, specs, narration, drafted
  layers) in the store's own place, so it survives restarts; the default, `memory`, loses it. Saved
  layer records are not pushed for you (see [stores.md](stores.md)).

### Codebases

When the default branch's manifest lists codebases, a server started with `--data-dir DIR` clones
each repository to `DIR/codebases/<project>/`, without writing its files out, and fetches it every
`--fetch-interval` seconds (never by default). A codebase in the same repository as the project's
own checkout is read there instead. Two codebases in one repository share a clone.

The Projects page and `list_projects` show the branch and commit each codebase is at, and how many
commits that is ahead of the diagram: those since the model was last
[saved](stores.md#staleness-against-the-code) in that repository. For a codebase in a folder only
commits that change the folder count. Each repository
is handled on its own, so one that is slow or cannot be reached holds up nothing else:

- one that cannot be cloned is `unavailable`, with the reason, and is tried again every minute;
- one whose fetch fails stays at the last commit fetched and says why;
- a branch or folder the repository does not have makes only that codebase `unavailable`.

A codebase that leaves the list is no longer followed; its clone stays on disk. Cloning uses the git
setup of the user the server runs as and never prompts. Whoever can change a project's model decides
what the server clones, with those credentials.

The Code tab and the `impact` tool read a change in one codebase, which they ask for when the project
lists several; it touches only the nodes whose references name that codebase. In a clone, a branch
name means the branch as last fetched and `HEAD` the default branch. `cel check` and `cel sync` do not
read the clones: they check the codebases of the repository they run in.

## Layers

A layer is the structural diff between its model and the base: the elements it adds, modifies and
removes. Layers are composed over the base in the order you toggle them on, and later layers win
element values. An element touched by more than one composed layer is a conflict, drawn with class
`conflict`. Removed elements stay drawn from their base value.

### Lifecycle

States: `drafting`, `proposed`, `approved`, `implementing`, `in_review`, `merged`, `abandoned`.

| From | Event | To | Guard |
| --- | --- | --- | --- |
| drafting | `propose` | proposed | |
| proposed | `approve` | approved | a current spec exists (`generate_spec`) |
| proposed | `reject` | drafting | |
| approved | `start` | implementing | |
| implementing | `request_review` | in_review | |
| in_review | `merge` | merged | the branch is an ancestor of the default branch, and every [linked branch](#branches-of-a-layer) is merged |
| in_review | `changes_requested` | implementing | |
| any state but merged and abandoned | `abandon` | abandoned | |

`merged` and `abandoned` are terminal. A spec is current until the layer is edited or the base
changes. Only layers drafted through MCP accept `apply_ops`, and only in `drafting` and
`implementing`; branch layers change by committing to the branch. A server started with `--base`
has no git facts, so `merge` always fails its guard there.

In repo mode a layer drafted through MCP has no branch. It takes edits and every lifecycle step up
to `in_review` like anywhere else, but with no branch head there is nothing to be an ancestor of
the default branch, so `merge` fails its guard (`guard_failed`); it ends by being
[merged into the diagram](#merging-a-drafted-layer) or with `abandon`, and from review it can go back with
`changes_requested`. A branch created later under a draft's name is not
shown as a layer: the server logs `branch skipped` with a warning, and the draft keeps the name
until one of the two is renamed.

### Branches of a layer

In a project that lists [codebases](#codebases), a layer can be linked to the branches its code is
written on, any number in each codebase. An agent links the branch it works on with `link_branch`
once it is pushed. A branch that has the layer's name is offered in the Layers tab under **Code
branches**, and a person links it: nothing is linked by name alone. **Unlink** takes a branch off.
Merged and abandoned layers keep the branches they had.

The server looks at linked branches as often as it looks at the codebases. A branch is **merged** when
merging it into the codebase's default branch would change nothing, so squash and rebase merges
count, and so does a branch with no work on it yet. The last known commit is kept with the layer, so a
branch deleted after its merge stays merged.

A layer counts as merged only when every linked branch is:

- a layer read from a branch of the model cannot take `merge` before that;
- a drafted layer cannot be [merged into the diagram](#merging-a-drafted-layer) before that. It never
  takes `merge` itself, because merging code does not put its changes in the model.

### Merging a drafted layer

When the work a drafted layer describes is done, **Merge into the diagram** in the Layers tab makes
its changes part of the diagram everybody sees, and marks the layer merged. The page asks first, and
says how many rules the layer breaks. It cannot be undone from the page. An agent can do the same with
`promote_layer`, and a job with [`cel layer promote`](cli.md).

- A layer in any open state can be merged; it need not have gone through review.
- It is refused, and nothing changes, while a linked branch is not merged, and when the layer no
  longer fits, for example because the box its new box sits in was removed.
- Where the layer and the diagram both changed the same box since the layer was drafted, the layer's
  version is kept.
- With a [store that has a remote](stores.md) the change is sent like any other: by `--sync`, or with
  `cel push`.
- The button is there only when the server keeps the model itself. A model in the project's own `.cel/`
  changes with a commit, so there `cel layer promote` writes the files for you to commit, or the server
  [pushes the layer](#pushing-a-drafted-layer).

### Pushing a drafted layer

For a project that keeps its model in its own `.cel/`, **Push as a new branch** in the Layers tab sends a
drafted layer to the repository as one commit on a new branch. You then open the pull request where the
repository is hosted: the page links to it when the host offers a link, and names the branch otherwise.
Any host that takes SSH works. An agent can do the same with `push_layer`.

Once the branch is merged and pulled, the button becomes **Merge into the diagram**, which then only
marks the layer as merged. It does not matter how the branch was merged.

If something the layer changes was edited before the merge, or changed since, the button is **Close this
layer** instead. Pushing the layer again would undo that edit, so it is refused. Closing it changes nothing
in the diagram. What is only in the layer does not reach it, so draft what is still missing in a new layer.

To set it up:

1. Start the server with the name and email the commits are made with:
   `--push-author "Ada Lovelace <ada@example.com>"`. Without it nothing is pushed.
2. Give the server an [SSH key](#ssh-keys) that may write to the repository.
3. On a server with `--registry`, name the SSH address to push to in the registry file. A project without
   that line is never pushed, and neither is one an agent registers until you add it. The project goes on
   being pulled as before:

   ```toml
   [[project]]
   name = "api"
   path = "/home/me/code/api"
   push = "git@example.com:me/api.git"
   ```

   With `--project` or `--repo` layers go to `origin`, when that has an SSH address.

- The server only ever makes new branches, called `cel/<layer>-<version>`. It never pushes to the default
  branch and never changes a branch that is there. Pushing a layer again after changing it makes another
  branch.
- **Anyone who can open the page can push a branch**, because the server has no sign-in.
- The commit starts from the default branch as it was last pulled.
- A layer is refused for the same reasons as when [merging it](#merging-a-drafted-layer), and when the
  default branch has its changes already.
- cel 0.39 and older cannot read a registry with a `push` line, nor a layer that was pushed. Before going
  back to one, remove the line. The pushed layers are missing there, with a
  warning in the log, and come back after an update.

## The page

- **Drill down.** Click a box with children to open it; **Back** and the path beside it lead back
  up. Drag to pan, scroll to zoom.
- **Layer buttons** in the header toggle each layer on and off.
- **Addresses.** The page opens on the top level with no layers on. The URL follows the view:
  `/node/<id>` is the diagram of one node (`/` the top level), with one `layer` parameter per
  layer toggled on, in composition order (`/node/api?layer=feat%2Fx`). Opening such a URL opens
  that view, and the browser's back and forward walk the drills, **Back** and layer toggles. A
  link to a node that is gone opens the top level; unknown layers are dropped.
- **Changes sidebar.** Two tabs: **Layers** and **Code**. **Changes** collapses the sidebar; the
  browser remembers the choice.
- **Layers tab.** For the toggled layers: per layer, the counts of added, modified and removed
  elements and the rule problems it brings in, then the changed boxes and lines grouped by where
  they sit, each row saying in words what happened. Click a row to jump to the element, centred
  and ringed. Rows that break a rule or conflict are marked.
- **Code tab.** The form asks what a change between two git revisions touches (blank fields mean
  the default branch and `HEAD`). The change is read once and shared, so everyone with the page
  open sees the same one, but each viewer sees it mapped onto their own diagram: only boxes of
  the layers they have toggled on are touched, and toggling a layer remaps it straight away.
  The changed files are listed as a tree; under each file are the boxes it belongs to. Click a
  file (or one of its boxes) to jump to that box. The tree follows the drill-down: inside a box
  it lists only the files of that box and the boxes within it (files no box owns are listed at
  the top level only). Boxes that own or sit nearest to a changed
  file get a cyan outline, glow and a tag with their file count; boxes that hold one get the
  glow, so a change inside a collapsed box still shows. Click a tag to select its box. The selected box
  gets a note beside it on the diagram: a short plain-language description of what the change
  does to it, then its files. The description is written by an agent: `impact` asks it to send
  one per box with `describe_code_change` ([mcp.md](mcp.md)); until it does, the note says the
  change is not described yet. The changed lines are left to the diff. Files no box has a place for are listed but not linked. **Clear** removes it all.
  It needs a server over a git repository (`--repo` or `--project`); without one, the tab says so.
- **Rule marks.** When the base has rules, a magenta ring marks what a `must` rule flags, a dashed
  amber ring a `should` rule, and a glow a box with a flagged element inside. Hover to read the
  rule and the invariant or decision it comes from. **Rules** turns the marks on and off. Marks follow the toggled layers, so
  a breakage that only appears when two layers combine is visible. Rules always come from the base.
- **Description banner.** A toggled layer's description and open layer-level annotations show in a
  banner above the drawing, with a marker when the description is stale. The toggle hides it.
- **Annotations.** A drawn node or edge with open annotations carries a count badge coloured by the
  most urgent severity. Each layer section of the sidebar has an **Annotations** block with
  **Open / Resolved / All** filters; clicking a node or edge row navigates to it.
- **Store badge.** With a store that has a remote, the header shows how the model stands (in sync,
  ahead, behind, diverged, local only, remote only).
- **Conflicts page.** When you and a teammate changed the same thing, the header has a **Settle
  conflicts** link. The page shows both versions side by side, and you pick the one to keep.
- **Phones.** Below 720px wide the canvas gets the screen. The layer buttons become one bar that
  scrolls sideways, the legend folds behind **Key**, and **Back** grows to thumb size. Drag with one
  finger to pan, pinch to zoom, and use the **+**, **−** and fit buttons in the corner; tap a box
  to open it. The sidebar floats over the drawing and starts folded; it folds away again when you
  tap the drawing or a row that takes you to an element. A drag may start on a box at any width.

## Decisions

The header's **Decisions** link opens `/adrs`: a table of every architecture decision record, with
its status, its date and what it governs. Those to follow come first, newest at the top; superseded
and rejected ones are greyed out below them. A record that only exists on a layer so far is marked
with the layer. Reload the page to see new records.

**Search decisions** narrows the table as you type. Every word has to appear somewhere in the
record: its text, status, date, layer or what it governs. Press Enter to get an address you can share.

Pick a decision to open its own page (`/adrs/<id>`): what was decided, why, what it governs, how it
is checked, and the other decisions around it: what it superseded, what supersedes it or will once
a layer merges, and related ones.

On the diagram a decision is a box with a dotted outline, joined by lines to what it governs. Click
it to read the record. Superseded and rejected decisions are drawn faded. A plan step that follows a
decision links to it in its panel.

## Rules

**Architecture rules** in the diagram's header (**Rules** on the other pages) opens `/rules`: a table
of every [architecture rule](cel-format.md#rules) with how strict it is and how much it flags in the
diagram now. The ones that flag something come first, and **Search rules** narrows the table as you
type.

Pick a rule to open its own page: what it flags, with links to the boxes, and a form to change it.
**Add a rule** opens the same form empty.

- Choose what the rule checks and fill in the fields that appear. For connections that must not
  exist, each group of fields is one case; leave out what does not matter.
- **Preview** shows what the rule would flag, without saving anything. It says so when the rule names
  a box that does not exist.
- **Save rule** appears after a preview and saves exactly what was previewed. If you changed something
  since, you get a new preview instead. A saved rule applies to everyone and every layer at once, also
  when it flags things.
- Rules that read source files are not checked by the server, only by `cel check --rules`.
- A layer cannot bring in a rule, and rules cannot be removed from the page.
- When the model is kept in the project's own `.cel/`, the pages show the rules without a form: they
  change with a commit.

## Releases

A release (or feature) is the unit that ships: it groups the plans that must all be complete
before it goes out, and unrelated releases run side by side. The header has a **Releases** link.

- `/releases` is the board. Each release is a card with its status (planned, in progress, ready
  to ship or shipped), a progress bar over every task of its plans, and a roadmap strip: its
  top-level plans in a row, the ones others wait on first, each with its own progress and a
  marker when it is waiting on you. **Waiting on you**, with the same tab-title count and
  notification button as the plans list, sits above the cards. Plans that belong to no release
  are listed under **Unassigned plans**. By default the board shows releases that have not
  shipped (`?show=shipped` and `?show=all` show the rest), and it redraws live.
- `/releases/<name>` shows one release: its description, status and progress, a link to its layer's
  diagram when it has one, and its plans drawn as a flow from **Start** to **Ship**, an arrow
  running from each plan to the plans that need it. The flow pans and zooms like a plan; picking
  a plan shows its progress and a link to it. Under the flow the plans are listed, nested plans
  beneath their parents.
- A release is ready once every plan in it is complete and nothing is waiting on you. Then, and
  only then, the page offers **Ship this release**: a person signs it off, after a confirmation,
  and from then on it no longer changes. Until then the page says what it waits for.
- A plan's page names its release, and `/plans` marks each plan with its release.

## Plans

Plans are the proposed and in-progress efforts of agents; layers hold the real, branch-based
diagrams. The header of the diagram page has a **Plans** link, and the plan pages link back to
**Diagram**.

- `/plans` lists plans with their title and how many of their steps are done. A plan nested
  under a step of another plan is listed beneath that plan, marked with the step it hangs from.
  By default it shows the plans that are running or not started (`?show=all` lists the finished
  ones too). Above the list, **Waiting on you** shows every step an agent has blocked on a
  question, across all plans, and the list redraws live. The tab title counts the questions
  waiting, and a button offers desktop notifications for new ones; browsers allow those only on
  https or localhost.
- `/plans/<name>` draws one plan as a left-to-right flow from **Start** to **Complete**. Each step
  is a box with a status: proposed (muted), in progress (blue, gently pulsing unless the system
  asks for less motion), done (green, with a check) or blocked (red). A dashed outline marks the
  steps that can begin now. A box shows how many files it names and, when it is tied to a box of
  a layer, which one. Click (or press Enter on) a step to read its notes, files and layer link in
  the panel beside the flow (below it on phones); the layer link opens the diagram on that box
  with its layer toggled on. A progress bar above the flow shows done out of total. The plan is
  complete as soon as its last step is done; there is nothing to mark.
- The flow moves like the diagram: drag to pan, scroll or pinch to zoom, and it opens fitted to
  the window. On a phone, buttons at the corner of the flow zoom in, zoom out and fit it again.
  There are no scrollbars.
- A step with a child plan shows `↳ done/total` on the canvas, and its panel links to the child
  plan with its progress. A child plan's page opens with a "Part of" link back to the parent.
- The plan's chat is the column on the right; **Hide chat** makes room for the plan. On a phone the
  plan and the chat are two tabs. Your messages are on the right, the agent's on the left, and the
  line under the title says whether the agent is listening, working or away. A message of yours
  says "sent, not read yet" until the agent confirms it has read it, then "seen".
- A question from the agent is a highlighted card in the chat, naming the step it holds up. When it
  is the only one open, the box is already aimed at it ("Replying to: ..."); the × beside that lets
  you write about something else. With several open, a line at the top counts them, and **Reply** on
  a card says which one you mean. Answering a question lets its step go on. A question that is
  settled says how: the option you chose, or a link to your answer.
- **Reply** works on every message, so several conversations can run at once: the agent gets your
  reply together with the conversation it belongs to, the step it is about and what it links to.
  **Ask the agent about this step**, in a step's panel, starts a conversation about that step.
- Names in the agent's messages are links: a step opens in the plan, another plan or a release opens
  its page, and a box opens the diagram with the box picked out. You can write links too:
  `[[step:build]]`, `[[step:other-plan/build]]`, `[[plan:name]]`, `[[release:name]]` and
  `[[node:api]]`. A link to something that was removed is shown struck through.
- The chat keeps the newest 200 messages. Anyone who can open the page can write to the agent, so
  keep the server off untrusted networks.
- A decision is a diamond holding the question, with one labelled arrow per option leading to the
  steps of that option. While it is open its panel lists the options (with what each says and how
  many steps follow it) as buttons, and a blocked decision shows the same buttons in its
  card in the chat. Picking one takes the decision at once and leaves a line in the plan's chat for
  the agent; picking again is refused. Once it is taken the diamond names the option, the arrows
  of the option taken are emphasised, the others dashed and dim, and the steps only the other
  options led to are shown dimmed as skipped (skipped steps do not count in the progress bar).
  The choice is picked up by `POST /plans/<name>/nodes/<node>/decide/<option>`; a decision that is
  already taken answers 409 `decision_taken` and an unknown node or option 400 `invalid_decision`.
- `/plans/<name>?step=<id>` opens a plan on a step, and `/plans/<name>#m-<number>` on a message of
  its chat. `/open/<id>` (optionally with `?layer=<layer>`) leads to an element of the diagram
  wherever it is now: its box, with the layer that has it turned on, or its entry under Decisions.
  Such a link keeps working after the layer is merged.
- The page stays live: when an agent edits the plan, the open page redraws, keeping the step you
  picked and the place and zoom you had. A plan that is deleted while open says so. Plans themselves are not part of the model
  and are never saved with it.
