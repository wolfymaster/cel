# Model stores

cel describes a project with a model: nodes, edges and statecharts, kept as the `.cel/` file
set described in [cel-format.md](cel-format.md). A **store** is the place that keeps that
model. The default store is the project's own `.cel/` directory, committed with the code. Other
stores keep the model somewhere else, so a project that does not want cel files in its tree (or
cannot have them) can still be described, and a team can share a model through a remote the way it
shares code.

This page is the reference for developers and operators. [store-protocol.md](store-protocol.md)
specifies the wire protocol the object-store backend speaks; it is the only backend below that uses it.

## Project and store are separate

The **project** is the repository whose code is described. The **store** is where the model of that
code lives. They are chosen independently:

- Code is always read from the project (`--project`, default: the current directory).
- The model is read from and written to the store.
- The store keeps one model per project branch, named by the branch. In the git-held stores
  (hidden-refs and sidecar) a branch that has no model yet starts from the model of the project's
  default branch, which the first write copies under the new branch.

Nothing about the model's format depends on the store. Every store holds the same files, down to the
byte: `cel.json`, `guide.md`, `nodes/`, `edges/`, `machines/` and `rules/` under a `.cel/`
root, in canonical form. A model moves between stores unchanged (see
[Moving between stores](#moving-between-stores)).

A project whose [codebases](cel-format.md#codebases) are in several repositories cannot keep its
model inside one of them: a branch of that repository would stand for work in all of them. Keep it in
an object-store, a local-dir, or a repository of its own, which can be a sidecar or a repository that
holds only `.cel/`. Otherwise saving the model fails, a server does not load it, and `cel check` reports
`model-in-codebase`. Codebases that are folders of one repository may keep their model there. A
local-dir placed inside a codebase's checkout is not noticed.

## The backends

| Backend | Spec | The model lives in | Shared with a team through |
| --- | --- | --- | --- |
| in-repo | `in-repo` | the project's `.cel/`, committed with the code | the project's own branches |
| hidden-refs | `hidden-refs` or `hidden-refs:<remote>` | hidden git refs inside the project's repository | the named remote of the project |
| sidecar | `sidecar:<location>` | a separate git repository | that repository |
| object-store | `object-store:s3://<bucket>[/<prefix>][?<options>]` | an S3-compatible bucket (AWS S3, Cloudflare R2, MinIO) | that bucket |
| local-dir | `local-dir:<directory>` | a directory on disk | nothing: it is local to the machine |

A store spec is `<backend>:<location>`, split at the first `:`. A backend id uses only `a-z`, `0-9`
and `-`. A location that carries a password in a URL (`https://user:secret@host/...`) is refused
everywhere a spec is accepted, and a user name in a URL is removed from anything cel prints.

### in-repo (the default)

The model is the `.cel/` directory of the working tree. Edits write files; history is the
project's git history. Nothing else is needed, and this is what every project had before stores
existed.

Use it when the project is yours to add files to and the model should be reviewed in the same pull
requests as the code.

- There is one model: the checked-out one. A detached `HEAD` works, because the model is addressed
  through the working tree and not by a branch name.
- It is the only store that can read the model at any project revision (`cel diff HEAD~3`).
- Writes refuse to go through a symlinked `.cel` or element directory.
- Layer records (the drafted and proposed layers of the app) live in the project's git as
  `refs/cel/layers/<branch>` and `refs/cel/drafts/<name>`.
- The store records no lineage, serial or described commit: the commit that holds the model already
  says which code it goes with. There is nothing to pull or push; share the branch.

### hidden-refs

The model is kept in the project's own repository, on refs that branch listings and `git status`
never show:

```text
refs/cel/models/<branch>        one commit per version of the branch's model
refs/cel/state/<branch>         local bookkeeping about the remote (see "The local copy")
refs/cel/layers/<branch>        layer records of branches
refs/cel/drafts/<name>          layer records of layers without a branch
refs/cel/remotes/<remote>/...   copies of the remote's models, layer and draft records
```

A model commit has `.cel/` at the root of its tree and nothing else, so `git diff`, `cel diff`
and the loader read it like a project commit. Commits are written under a fixed identity
(`cel <cel@localhost>`) and the caller's clock, so the same model written at the same time
is the same commit.

Use it when the project's repository is shared but its tree must not hold cel files: the model
travels with the repository's remote and nothing shows up in a diff or a pull request.

The location is empty (the models stay on this machine) or the name of a remote of the project that
will share them (`hidden-refs:origin`). A remote name uses letters, digits, `.`, `_` and `-` and is at
most 64 characters. Models and layer records go to the remote under the same ref names; the remote
needs no setup beyond accepting pushes to `refs/cel/*`. `cel init` teaches git to fetch the
layer and draft records on a normal `git fetch`; models are fetched by `cel pull`.

### sidecar

The model is kept in a separate git repository, and the project's repository is not touched at all.
Use it when the project cannot take any cel data, even hidden refs, or when one repository holds
the models of many projects.

The location is where git fetches the sidecar from: an absolute path, an `https://`, `ssh://`,
`git://` or `file://` URL, or the scp form `git@host:owner/models.git`. Anything else is refused: a
relative path (it would mean something different in every directory), another URL scheme or a
`::` remote-helper address (git runs programs for these), and a location starting with `-`.

The sidecar's remote holds one branch per project branch. Each developer has a local **working
copy**, a repository that cel creates on the first write and never checks out:

- It is a plain directory with its own repository whose `origin` is the sidecar's location. Inside it
  lie the model commits (branches named like the project's), the fetched copies under
  `refs/remotes/origin/`, the state refs and the layer records, as in hidden-refs.
- Where it lives: the `clone` of the project's entry in `stores.toml` (an absolute path), else
  `$XDG_DATA_HOME/cel/sidecars/<key>` (default `~/.local/share/cel/sidecars/<key>`). `<key>` is
  a hash of the project identity and the sidecar location, so each project and sidecar pair has its
  own directory and every command finds the same one.
- It is created in a staging directory with mode `0700` and renamed into place, so a half-made copy is
  never at the final path, and two first writers racing make exactly one.
- It carries a marker in its local git config (`cel.sidecar`, holding that key). A directory that
  exists at the path but has no matching marker, a different `origin`, or a checked-out tree is
  refused: cel never moves refs in a repository it did not make, including your own clone of the
  same sidecar.
- Nothing exists on disk until the first write; reading a store that has no working copy yet finds no
  model.

The `clone` setting is only honoured from `stores.toml`. A project's committed `cel.toml` cannot
set it, because a hostile checkout must not be able to choose where on your machine a repository is
created.

### object-store

The model is kept in a bucket of an S3-compatible service, under one prefix, and the project's
repository is not touched. Use it when a team has no git repository to spare for the models, or
wants CI to read them with an ordinary bucket credential. The wire protocol, the bucket's layout and
the options of the location (`endpoint`, `region`, `path_style`, `allow_http`, `credentials`) are in
[store-protocol.md](store-protocol.md); a setup walkthrough is in
[where-the-model-lives.md](where-the-model-lives.md).

- It has a remote, like hidden-refs and sidecar: you edit a local copy and share it with `cel pull`
  and `cel push`. The local copy lives under `$XDG_DATA_HOME/cel/object-stores/<key>` (default
  `~/.local/share/cel/object-stores/<key>`), one directory per project and location. It holds your
  models, the layer records, a cache of what the bucket held when last fetched, and the bookkeeping
  of pulls. Nothing exists on disk until the first write.
- **Locks are explicit**: one lock object per branch, taken by every pull and push and released
  afterwards. Releasing writes the lock back as released; nothing in the bucket is ever deleted by
  cel (see [Locks](#locks)).
- **Conditional writes.** A push is safe because the bucket refuses a write whose condition fails.
  The first time it writes, cel checks that the service really does (a short test object under
  `probe/`, which it deletes when the bucket allows) and refuses a service that ignores the conditions, so no write is
  made.
- **Credentials** come from the environment or from an AWS profile, in one fixed order that is the
  same on a laptop and in CI (see [Bucket credentials](#bucket-credentials)). A secret is never
  written in a spec or in cel's own config. The client is built when the bucket is first reached, so
  commands that stay local, such as `cel check --ci`, need none.
- **CI**: `cel pull --branch "$BRANCH"` then `cel check --ci --rules --branch "$BRANCH"`, with the
  credential as a CI secret. A pull takes the branch lock, so the credential needs write access to
  the prefix.
- **Layer records travel**: a push sends the records that are ahead, a pull brings the others in,
  and records both sides changed are merged as with the git stores. Differences from them: the
  bucket keeps one immutable object per record version, and the removal of a **branch layer's**
  record is never sent (only a draft's is); the bucket's copy stays as the seed of any branch layer
  started from it. A draft a teammate removes is removed for everyone, but a record that
  merely disappears from the bucket (someone pruned it, a lifecycle rule expired it) is not a
  removal: whoever still has it sends it again.
- **What it costs**: every fetch lists all record versions ever written, and cel deletes
  nothing from the bucket except what `cel layer gc` expires (abandoned drafts, below). Prune old
  versions and unreferenced objects yourself when the listing gets long.
- A bucket model that is damaged (an object that does not hash to its name, a state that does not
  load) makes `pull` and `status --fetch` report that branch as one the fetch could not bring in;
  the other branches are fetched normally.

### local-dir

The model is a directory outside the project, with no git in it. Use it for a private model of a
project you do not control, for backups (it is what `cel export` writes) and for trying things out.

```text
<dir>/cel-store.json                      marker: {"schema": "cel.local-store", "version": 1}
<dir>/branches/<branch>/current.json         the live version number and its metadata, written last
<dir>/branches/<branch>/v<n>/.cel/...     one immutable directory per saved version
<dir>/branches/<branch>/floor.json           the last version number of a deleted model
<dir>/locks/<branch>.lock                    a writer's short lock, with an expiry and a token
<dir>/layers/<layer>/v<n>/record.json        layer records, one immutable directory per version
<dir>/layers/<layer>/v<n>/spec.md            the layer's spec, when it has one
<dir>/plans/<name>.json                      plans
<dir>/plans/releases/<name>.json             releases
```

In a branch directory name `%` is written `%25` and `/` is written `%2F`; in a layer directory name
`/` is written `%2F`. A
write stages a whole new version directory and then points `current.json` at it, so a reader sees the
old model or the new one, never a mix. The previous version is kept and older ones are removed.
Deleting a branch keeps `floor.json`, so a model created again continues the numbering and a revision
is never issued twice.

`current.json` is `{"version": <n>, "meta": {"lineage": "...", "serial": <n>, "describes":
{"commit": "...", "project": "..."}}}`, with a list of such objects in `describes` when the model
covers several repositories; `meta` and `describes` may be `null`. The directory must be
empty or already hold the marker when cel first opens it; anything else is refused. It has no
remote: nothing to pull or push.

A writer holds `locks/<branch>.lock` for the length of one write. A lock left behind by a crash
expires after five minutes and is then taken over. A write that finds a live lock fails and says when
it expires.

### Layer records

Layer records (a layer's state, its generated spec, and the layers drafted in the app) follow the
store, so they travel with the model:

| Store | Records are kept in |
| --- | --- |
| in-repo | the project's git: `refs/cel/layers/<branch>`, `refs/cel/drafts/<name>` |
| hidden-refs | the project's git, the same refs |
| sidecar | the working copy's git, the same refs |
| object-store | the bucket: `records/<kind>/<layer>/v<n>/record.json` (`layers` or `drafts`), one object per version |
| local-dir | `<dir>/layers/` as above |

`cel serve --layer-store` takes `memory` (kept in the server's memory, lost on restart; the default)
or `store` (the store's own place from the table above). `git` is accepted as another spelling of
`store`. Choosing `store` does not make the server push anything. With hidden-refs and sidecar, records
reach teammates when `cel push` sends them (see below), and so do they with object-store; with in-repo, push the refs yourself with
`git push origin 'refs/cel/layers/*' 'refs/cel/drafts/*'`.

#### Expiring abandoned layers

Layers made for pull requests pile up once the pull requests close. `cel layer gc` deletes, from an
object-store bucket, every draft that was abandoned longer ago than `--older-than` (default 14
days), together with all its stored versions and the spec stored with it; a spec that another
record still uses is kept. `--dry-run` shows what would go first. It is safe to run again and to run
from several places: whatever is already gone counts as deleted, and a layer a failure cut short is
finished by the next run. Layers that are not abandoned, abandoned recently, or read from a branch
are never touched.

A teammate who still has a copy of a deleted draft on their machine sends it again with their next
push; the next `gc` removes it again. Delete it on their machine with `cel layer delete` to stop
that. This is the one place the object-store deletes anything besides its own probe object, so give
the job that runs it a credential that may delete under the prefix.

#### The record file

A record is `record.json` (canonical JSON, schema `cel.layer-record`) plus, when the layer has
one, its spec. Fields: `schema`, `version`, `name`, `origin` (`branch` or `draft`), `state`,
`spec_base`, `created_at`, `updated_at`, `record_version` (the optimistic-lock counter), `changes`
(the layer's structural diff against the base), the narration fields below and `branches`.

`version` is the format version. A record without narration is version 1 and is written exactly
as it always was. A record with a description or annotations is version 2; a build that only knows
version 1 reports such a record as unsupported instead of reading it as corrupt. A version 1 record
that carries narration fields is corrupt. A record with linked branches is version 3, with or
without narration, and an older build reports it as unsupported in the same way. Narration changes neither `updated_at` nor the
layer's spec.

Narration fields (both omitted when empty):

- `description`: `{text, author, updated_at, changes_digest}`. `changes_digest` is an `xxh3:` digest
  of the layer's `changes` as written in the record, taken when the text was written. The
  description is **stale** once the layer's current changes digest differently. The digest is fixed
  for a record format version; a format change makes every description stale once.
- `annotations`: a list in the order added, each `{id, anchor, kind, severity, status, status_by,
  text, author, created_at, updated_at}`. `anchor` is `{"type": "layer"}`, `{"type": "node", "id"}`
  or `{"type": "edge", "id"}`. `kind` is `gap`, `risk`, `question`, `decision` or `note`;
  `severity` is `info`, `should` or `must`; `status` is `open`, `resolved` or `dismissed`.
  `status_by` is omitted until the status first changes; `updated_at` moves with it. Ids are unique
  within the layer.

`branches` (omitted when empty, at most 100) lists where the layer's code is written, each
`{codebase, branch, commit, merged}`: the branch's last known commit, and whether the codebase's
default branch had everything on it. Linking a branch or looking at it again changes neither
`updated_at` nor the spec. When both sides changed a record, each branch is merged on its own.

An annotation is **orphaned** when its element anchor names an element that is in neither the base
model nor the layer's branch model. This is computed when the narration is read and is never stored;
a node the layer removes is not orphaned, because the base still has it.

Limits when an agent writes (`NarrationLimits` in the app configuration; defaults): description
16 KiB, annotation text 4 KiB, 500 annotations per layer, author 64 characters, and 3 attempts for
a write that loses a race with a structural write of the same layer. Text must not be blank and may
not contain control characters other than newline and tab; an author is one line.

A record is read from a store anyone may have pushed to, so reading checks it again: the same content
rules, unique annotation ids, and hard caps well above the write limits (1 MiB per description or
annotation text, 10,000 annotations, 256 characters per author or `status_by`). A record over a cap
or breaking a rule is corrupt and named as such, so a layer saved under looser limits still loads
and a hostile record cannot make a reader allocate without bound.

Narration travels with the rest of the record: `cel export` and `cel import` copy whole
records, so it moves between stores, and importing a record that differs from the stored one only by
its narration is refused without `--replace`. Push and pull send and bring in whole records
too, and a record both sides changed is merged, so two people's annotations on one layer are
combined (see [Layer records on pull and push](#layer-records-on-pull-and-push)). The record format
is unchanged: an older reader sees an ordinary version 1, 2 or 3 record.

### Plans and releases

| Store | Plans and releases are kept in |
| --- | --- |
| object-store | the bucket: `plans/<name>.json` and `plans/releases/<name>.json`, with a local copy |
| local-dir | `<dir>/plans/` |
| in-repo, hidden-refs, sidecar | the project's git directory, `cel/plans/`, on this machine only |

The first time a project is opened with an object-store or local-dir store, the plans and releases in
its git directory are copied into the store. The originals stay where they are and are not read
again. A name the store already uses for a different plan is not copied, and cel says which.

With the object-store, `push` sends the plans and releases that changed here, `pull` brings in the
ones that changed in the bucket, and a server that fetches on a schedule brings them in too. Deleting
a plan deletes it for everyone at their next pull. A plan that changed on both sides is
merged by the next `pull` or `push`: step by step and field by field, with the references, arrows and
chat lines of both. A step one side started and the other finished is finished. When both sides wrote
chat lines, those lines get new numbers, and the agent may be shown one it has already read.

A plan is left as each side has it when the changes clash: both changed the same thing differently,
one removed what the other changed, one shipped a release the other edited, or the result would not be
a valid plan. Nothing of that plan is merged then, and `pull` and `push` say what clashed. To settle
it, make both sides say the same about that and pull again.

`cel export` and `cel import` carry plans and releases too, chat included (see
[Moving between stores](#moving-between-stores)).

## What a stored model carries

Stores other than in-repo keep a small amount of metadata with each version of each branch's model:

| Field | Meaning |
| --- | --- |
| lineage | 32 lowercase hex digits drawn once, when the model is first created. Two models with different lineages never shared a history, and cel refuses to merge or push one over the other. |
| serial | How many times the model was saved in its lineage, counting from 1. Each save adds one; a merge is one above both sides. |
| describes | The project commit the model was last brought up to date with, and the identity of the project that commit belongs to. |

In the git-held stores these are trailers in the commit message of each model version:

```text
cel model <branch>: serial <n>

Cel-Lineage: <32 hex digits>
Cel-Serial: <n>
Cel-Describes: <full project commit id>
Cel-Project: <project identity>
```

`Cel-Lineage` and `Cel-Serial` come together, as do `Cel-Describes` and `Cel-Project`
(the latter pair may be absent, for example in a repository with no commits yet). For a model of
several repositories that pair is repeated, sorted by project. The commit is
named in text and never as a git parent, so rewriting the project's history cannot rewrite the
model's. A commit message is untrusted: every other key may appear once, values are validated (the serial
is a plain decimal number from 1, the commit id is 40 or 64 lowercase hex digits), and a `Cel-`
key cel does not know is an error naming the commit. In local-dir the same values are in
`current.json`.

### Project identity

A model names the project it describes by an identity, so the same project is recognised in any
clone and on any machine:

- A project whose `origin` is a URL is `host/owner/repo`: the scheme, user name, port, trailing `/`
  and `.git` are dropped and the host is lowercased. `https://me@GitHub.com/o/r.git`,
  `ssh://git@github.com:22/o/r` and `git@github.com:o/r` are all `github.com/o/r`.
- A project with no usable origin (none, or a local path) is `path:<hash>`, a hash of its absolute
  path. The hash, never the path, is what is written into commit trailers, so a shared model does not
  disclose your home directory. `cel backend set` uses the same `path:<hash>` as the project's key in
  `stores.toml`; an entry written by hand may use the absolute path instead.

## Choosing a store

Where the model is kept is decided in this order; the first match wins:

1. `--repo PATH` keeps the model in that repository's own `.cel/`, whatever the files below say.
   It cannot be combined with `--store`.
2. `--store <backend>:<location>` on the command line.
3. The `[store]` table of the project's `cel.toml`.
4. The entry for the project in your `stores.toml`.
5. The project's own `.cel/`.

Global options, available on every command:

- `--project <PROJECT>`: any directory inside the project to describe (default: the current
  directory).
- `--store <SPEC>`: the store for this command.
- `--branch <BRANCH>`: the branch whose stored model to use, instead of the checked-out branch. It
  cannot be combined with `--repo`, whose model is the checked-out one.

`cel backend show` prints the store in use, which of the above chose it, the working copy of a
sidecar, whether the store has a remote and what kind of locks it uses. `cel backend set <SPEC>`
records a choice.

### `cel.toml`: the project's choice, committed

```toml
[store]
spec = "hidden-refs:origin"
```

This file belongs to the project (the adopters), is committed, and applies to everyone who clones it.
`cel backend set --committed <SPEC>` writes it and leaves the rest of the file and its comments
alone. It is read strictly: an unknown key is an error naming the file. Because it is whatever the
project's authors, or a hostile checkout, wrote, it is more restricted than your own file:

- `clone` is refused (see sidecar above).
- A `local-dir` location must be relative and stay inside the project: an absolute path or one with
  `..` is refused, and belongs in your `stores.toml`.
- A spec with a password is refused, as everywhere.

A `cel.toml` without a `[store]` table does not choose a store; resolution goes on to the next
step.

### `stores.toml`: your choice, on this machine

`$XDG_CONFIG_HOME/cel/stores.toml`, else `~/.config/cel/stores.toml`. Each entry is keyed by
the project, so one file serves every project you work on and the choice follows the project
whatever directory it is cloned into:

```toml
[projects."github.com/owner/repo"]
spec = "sidecar:git@host:team/models.git"
clone = "/home/me/cel-clones/repo"   # optional, sidecar only, absolute path

[projects."/home/me/code/scratch"]       # a project with no remote: its path
spec = "local-dir:/home/me/models/scratch"
```

A key may be a URL, an scp-style address, a bare `host/owner/repo`, an absolute path, or the
`path:<hash>` identity of a project with no usable origin (what `cel backend set` writes for one); every spelling
is normalised as described under [Project identity](#project-identity), so `git@github.com:owner/repo`
and `https://github.com/owner/repo.git` find the same entry. Two keys that name one project are an
error. `cel backend set <SPEC>` writes the entry under the normalised key and keeps other entries,
comments and layout.

Both files are capped at 256 KiB and are never read through a symlink. `cel backend set` checks the
spec (the backend exists, the store opens, a `hidden-refs` remote is one the project has), checks
that the updated file gives the new spec back for the project before writing it, and fetches
nothing.

## The local copy and remote state

A store with a remote (hidden-refs with a remote name, sidecar and object-store) works like a version-controlled
file: you edit a **local copy**, and `pull` and `push` move it to and from the **remote**. Editing
(curate, apply, the app) never needs the network; it writes the local copy only.

For each branch, cel remembers in `refs/cel/state/<branch>` (a local commit holding one
sorted-key `state.json`; it is never fetched or pushed) what the model looked like when it last
matched the remote:

- the **pulled revision** and content, and the serial it had: this is the version the next push
  must find on the remote;
- the open **conflicts**, until they are resolved;
- a **tombstone**, when the model was deleted here (see [Deletes](#deletes)).

The object-store keeps the same bookkeeping in files of its local copy (`work/<branch>/`), since it
has no git refs.

The state is read as untrusted text: bad versions, too many conflicts (more than 10,000), control
characters in a target and oversized files are refused.

### status

```text
cel status [--json] [--fetch]
```

Without `--fetch` it uses what the last fetch saw and never touches the network. It prints how the
model stands against the remote:

| State | Meaning |
| --- | --- |
| `in-sync` | the remote has the same model |
| `ahead` | you changed the model; `push` publishes it |
| `behind` | the remote changed the model; `pull` brings it in |
| `diverged` | both sides changed (or they were never matched and differ); `pull` merges them |
| `local-only` | the remote has no model for this branch; `push` publishes it |
| `remote-only` | only the remote has a model for this branch; `pull` brings it in |
| `not-stored` | neither side has a model of this branch, as far as the last fetch saw: run `cel status --fetch` or `cel pull` |

It also prints whether the model still describes the code at `HEAD` (see
[Staleness](#staleness-against-the-code)), any live lock, the open conflicts and, when some layer
records are not level with the remote, one line such as
`layer records: 1 ahead (push sends them), 2 behind (pull brings them in), 1 changed on both sides (pull merges them)`.
`--json` prints the
branch, `sync`, `freshness` (`{"state": ...}` and its details, or `null`), `lock` (id, owner,
operation, created_ms, expires_ms, or `null`), `lock_mode` (`atomic` or `explicit`) and `conflicts`
(`target`, `ours`, `theirs`) and `records` (`{"ahead": [...], "behind": [...], "diverged": [...]}`
of record names such as `drafts/plan`; the arrays are empty, never null). Exit status is 0 whatever it shows, including `not-stored`: it reports,
it does not judge; it is 2 when it could not run.

### pull

```text
cel pull [--theirs]
```

Fetches, brings records level (below), and merges the remote's model into the local one:

- If you changed nothing since the last pull, the remote's model simply becomes yours.
- If both sides changed, the two versions are merged from the version they last agreed on. Changes
  to different elements merge. The same change on both sides is not a conflict.
- If the remote has no model any more, see [Deletes](#deletes).

A pull that merged is saved as a new version with a serial one above both sides, so that the next
push is accepted. If the merge adds architecture-rule violations the base did not have, they are
printed as `new rule violation` lines.

Exit status: 0 when nothing is left in conflict, 1 when something is, 2 when it could not run.

### push

```text
cel push
```

Fetches, then publishes the local model if the remote still has the version you last pulled and your
serial is above the remote's. Otherwise nothing is overwritten:

- The remote moved on: refused, exit 1, "pull first". This is also the answer when a teammate pushes
  between your fetch and your push: the push itself is guarded by the version it expects, so it fails
  rather than overwrites.
- You have open conflicts: refused, exit 1, naming them.
- The remote's model has another lineage: refused, exit 1.

A model that was never pulled can be pushed when the remote has none; if the remote has one, you must
pull first. A model deleted here is deleted on the remote by a push (see [Deletes](#deletes)).

### Conflicts

Elements are nodes, edges and statecharts (`node:<id>`, `edge:<id>`, `machine:<id>`), and the
document files of the model, `cel.json`, `guide.md` and each `rules/` file (`file:<path>`), merge
separately. An element that both sides changed differently, or that one changed and the other
removed, is a **conflict**. A pull keeps your version, records the conflict with what each side did
(`added`, `modified` or `removed`), prints it and exits 1:

```text
pull main: merged the remote's changes into yours
1 conflict(s), your version kept; push is blocked until they are resolved:
  node:api (you modified, the remote modified)
```

Nothing is lost: the other side's version still exists in the version it came from. The merged model
always loads: an element one side removed and the other still depends on (an edge into a removed
node) stays, as a conflict.

Resolve in one of three ways:

- Open the served page. While there are conflicts the header has a **Settle conflicts** link to a page
  that shows both versions of each one side by side. **Keep yours** or **Use the remote's** settles
  that one and leaves the others open. With `--sync` the branch is sent once the last one is settled;
  otherwise run `cel push`. A choice is refused, and says why, when a newer version was fetched since
  the page was opened, or when you would take a removal of something your model still uses.
- `cel pull --theirs` takes the remote's version of every conflicted element, including conflicts
  an earlier pull left open. It does not choose per element.
- Export the model, edit the files, and import them with `--replace`:

  ```sh
  cel export /tmp/mine
  # edit /tmp/mine/branches/main/v<n>/.cel/...
  cel import /tmp/mine --replace
  ```

  This also puts back the plans as they were at the export. Delete `/tmp/mine/plans` before the
  import if someone may have changed one since.

  A replaced branch has its conflicts marked resolved, and so does importing the model you already
  have with `--replace`: that is how "keep mine" is said. Run `cel push` afterwards.

### Layer records on pull and push

Layer and draft records ride along with the model. A push sends the records that are new or ahead of
the remote's; a pull brings the remote's records in when yours are behind. A record the remote
dropped, which you did not touch since, is not sent back (a bucket is different: a record that
vanishes from it is sent again by whoever still has it).

A record both sides advanced since they last matched is **merged** by the pull (or by the push, once
it knows the push is not refused as stale; the server's fetch tick does it too), starting from the
version they last shared:

- Annotations are the union by id. When both sides changed the same annotation, the one with the
  later `updated_at` wins; equal stamps fall back to the status order `open < resolved < dismissed`,
  then `status_by`. Two different annotations that happen to share an id are both kept, the later one
  re-keyed to `<id>-<16 hex>`, and the output names it. The original id stays with the annotation
  created earlier, so changing a status by that id applies to that one. The new id depends only on
  the annotation itself, so every store ends up with the same ids however the merges were grouped.
  If no free id can be found (only possible when ids were made up on purpose), the record is not
  merged: it stays as each side has it and the output names the id that clashed.
- The description is the later one by `updated_at`. The superseded one is named in the output and
  stays in the record's git history.
- The lifecycle state, and a draft's changes, are merged only when one side left them alone. If both
  sides changed them differently the record is not merged: it stays as each side has it (yours stays
  here, the remote's stays there) and the output names it with the reason.
- A branch layer's changes and spec are derived data that the watcher recomputes, so when both sides
  changed them the newer side's copy is taken.
- Nothing is ever dropped. Over the per-layer annotation limit the merge keeps everything, says so
  in the output, and new annotations are refused until the layer is back under it. Over the hard
  read cap of 10,000 annotations the record is not merged.
- A layer removed on one side and changed on the other, and a record that cannot be read, are left
  as they are and named with the reason. One such record never stops the others.
- The merge needs the version both sides last shared. When there is none, every difference counts as
  a change on both sides, which only makes the merge more careful. When there is one but it cannot be
  read, the record is not merged: it stays as each side has it and the output names the reason, since
  guessing would make an unchanged side look changed.
- Failing to bring the records in at all never stops a pull or a push, and never undoes one that
  went through: the model is pulled or pushed as usual and the output says that the layer records
  could not be brought in, and why. A pull whose model step fails merges no records, so the next
  pull reports the merges.

The merge is written as a commit with both sides as parents, so history keeps both. A record
never goes back to a lower version: when one side already holds the whole result at a higher version
(or both are identical), that side is kept as it is; otherwise the merge is a new version above both,
so a stale writer is refused. Two stores merging the same pair can therefore end with different
commits that hold the same content. The merge descends from the remote's version, so it
is ahead of the remote and the next push sends it, under the usual lease: a teammate's push in
between makes the record diverge again and the next pull merges again. A record that is still
diverged never blocks a model push.

The output of `pull` and `push` lists `merged layer record <name>` for each merge, what each merge
decided as `layer record <name>: <note>`, and each record left as it is with its reason.

With the in-repo store the records live in the project's git refs, but cel does not sync them (you
push the refs yourself), so no merge happens there. A local-dir store is one machine: there is nothing
to share.

### Locks

How two people (or two processes) are kept from overwriting each other depends on the store:

- **Atomic.** Git stores. The push is a compare-and-swap on a ref: it names the version it expects and
  the remote refuses it if someone else moved the ref. The update itself is the lock, so there is
  never a lock to hold, show or clear. `cel force-unlock` says so and exits 1.
- **Explicit.** A backend that cannot swap atomically (the object-store, specified in
  [store-protocol.md](store-protocol.md), and the in-memory remote of the test suite) keeps a lock object per branch with an owner, an operation
  (`pull` or `push`), a creation time and an expiry (five minutes by default). Pull and push take it
  first and release it afterwards. An expired lock is taken over only if it still carries the version
  that was seen expired, so two takeovers cannot both win. `cel status` shows a live lock with its
  id; `cel force-unlock <ID>` removes it, whoever holds it.

With the object-store the lock is a small object in the bucket. Letting go of it, whether by the
holder or by `cel force-unlock`, writes it back marked as released; it is never deleted. For the
git stores (hidden-refs, sidecar) and the stores with no remote (local-dir, in-repo)
`cel force-unlock` reports that there is nothing to clear, or that the store has no remote. The local-dir store's short per-write lock is internal to the store and is not shown by
`status`.

### Deletes

A model deleted on one side must not be silently restored by the next fetch, and must not delete work
the other side has not seen. So:

- Deleting a model that was pulled or pushed records a **tombstone** with the version that was
  deleted. The next fetch does not bring it back, and the next push deletes the remote's copy, if the
  remote still has that very version.
- If the remote's version changed meanwhile, the deletion loses: a pull brings the remote's version
  back (`deleted here, but the remote changed it meanwhile`). An edit is never discarded by a deletion
  it did not see, and a push of the deletion is refused as stale.
- A model that was never pulled or pushed is deleted locally and nothing else: it says nothing about
  what is on the remote.
- The other direction: when the remote deleted a model you did not change, a pull deletes yours. If you
  changed it, a pull keeps it as a `local-only` model.
- A model that a bucket **lost** is not a deleted one. cel leaves a marker when it deletes a model
  from a bucket, so a model that is missing without a marker was lost, for example because the bucket
  was emptied. A pull keeps yours, and the next push, or a server with `--sync`, sends it again. To
  remove a model from a bucket for good, use `cel delete-model` and push: one removed by hand comes
  back. If a teammate with an older copy sends theirs first, yours is not replaced: the two are
  merged, and what differs is a conflict for you to settle. A git remote keeps no marker, so there a
  missing model counts as deleted.

```text
cel delete-model [--branch <BRANCH>]
```

deletes the model of the current branch (or of `--branch`) from the store. For a store with a remote
it records the tombstone when the model was pulled or pushed, and the next `cel push` deletes it
on the remote; it says which of the two happened. It is refused while a pull's conflicts are open,
and for the in-repo store, whose model is the working tree: delete `.cel/` with git instead. A
sidecar remote can refuse to delete the branch its own `HEAD` names (git's
`receive.denyDeleteCurrent`).

## Staleness against the code

A model is a statement about code at some commit. The `describes` metadata records which. `cel
status` and `cel check` compare it with the head of the code and report:

| State | Meaning |
| --- | --- |
| Current | the model describes the head |
| Behind | it describes an ancestor of the head; the code moved on by N commits |
| Rebased | it describes a commit that is not in the head's history, but a commit there makes the same change (the same patch id): the branch was rebased |
| Foreign project | it describes another project |
| Commit missing | the described commit is not in this clone: fetch it |
| Not in history | the commit exists but not in the head's history, and no equivalent was found |
| Shallow | the clone is shallow, so a missing commit may only be out of reach: cel cannot tell |

The search for a rebased copy looks at the newest 500 commits between the merge base and the head; a
copy further back is reported as Not in history. `cel check` reports anything but Current as a
warning with the rule name `stale-model`; freshness is advice and never fails the check. The in-repo
store never has this to say, because the model is committed with its code.

Every save by cel records the code head at that moment as the `describes` commit. With `--branch`,
that is the head of the named branch.

In a project that lists [codebases](cel-format.md#codebases) `describes` holds one commit for each
repository. A save moves the commit of the repository it runs in and leaves the others, and a save
from a repository that is no codebase moves none. `cel status` and `cel check` judge the repository
they run in, and say nothing before the first save there. When both sides of a pull saved, each
repository keeps the commit of the side that moved it, and yours when both did. The server compares
them all: see [live-page.md](live-page.md#codebases).

## Editing the model by hand

`cel curate` and the app write the model for you. To change one element yourself, edit the files:

- With the in-repo store, edit the files under `.cel/` and run `cel check --ci`, which names any
  file that is not in canonical form (sorted keys, two-space indent, a final newline).
- With any other store, export the model, edit the canonical JSON of the element, and import it with
  `--replace`:

  ```sh
  cel export /tmp/mine
  # edit /tmp/mine/branches/main/v<n>/.cel/nodes/api.json
  cel import /tmp/mine --replace
  ```

  This also puts back the plans as they were at the export. Delete `/tmp/mine/plans` before the
  import if someone may have changed one since.

  The import checks that the edited set still loads as a model before it stores anything. In a store
  with a remote it also marks the branch's open conflicts resolved, so edit the files to settle a
  conflict and then `cel push`.

## Continuous integration

A CI checkout differs from a developer's in three ways that matter to stores:

- **Detached `HEAD`.** CI usually checks out a commit, not a branch. A store that keeps models by
  branch name (everything except in-repo) cannot guess one, and fails with "HEAD is detached ... pass
  --branch <name>". Pass the branch the pipeline is about: `cel check --ci --branch "$BRANCH"`.
  With `--branch`, the code head used for staleness is the head of that local branch, which must exist.
- **No model yet.** With hidden-refs, sidecar and object-store the model is not in the checkout, so a fresh clone
  has none. `cel check --ci` is offline by design (it never fetches), so run `cel pull
  --branch "$BRANCH"` first. For hidden-refs that fetches from the named remote; for a sidecar it
  creates the working copy and fetches the sidecar, so the job needs read access to it. For an
  object-store it fetches from the bucket, so the job needs the bucket credential in its environment
  (`AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`, as CI secrets); a pull takes the branch lock, so
  that credential must be allowed to write under the prefix.
- **Shallow clones.** A shallow clone cannot say whether a model's commit is in history, so staleness
  is reported as Shallow. Fetch the full history (for example `fetch-depth: 0`) when you want the
  answer.

```sh
cel pull --branch "$BRANCH"
cel check --ci --rules --branch "$BRANCH"
```

To check a pull request's own layer, create or refresh it in the same job with `cel layer upsert` and
check it with `cel layer check`; see [cli.md](cli.md#layers-in-ci).

Credentials for the remote come from the CI environment in the usual git ways (see
[Credentials](#credentials)).

## Moving between stores

`cel export DIR` writes every branch's model, layer record, plan and release of the current store into a
new local-dir store at `DIR` (which must not exist or must be empty). It is built beside `DIR` and
renamed into place, so a failed export leaves nothing that looks finished. From a store that keeps no
metadata (in-repo), the exported models get one fresh lineage, serial 1 and the code head as their
described commit. A layer record, plan or release that cannot be read is named, skipped and makes the
exit status 1.

`cel import DIR` reads such an export into the store now in use. Each branch becomes a new local
version, keeping the lineage of the model already stored, else the export's, with a serial above both.
A branch the store already has with different content is refused (exit 1, nothing written) unless
`--replace`. The in-repo store takes only the checked-out branch's model. An import is not atomic: what
landed is printed even if a later step failed.

Layer records, plans and releases follow the same rule: one the store already has with different
content stops the import before anything is written, and every such name is listed. `--replace` then
takes the export's version whole, so a chat message or a finished step added since the export is lost
in those plans. Delete `DIR/plans` first to import the rest and leave plans alone.

Into a git-held shared store from `.cel/`:

```sh
cel export /tmp/models                          # from the in-repo model
cel backend set --committed hidden-refs:origin  # or: sidecar:git@host:team/models.git
cel import /tmp/models
cel push
```

Out of a store back into the tree:

```sh
cel export /tmp/models
cel backend set in-repo     # or pass --repo .
cel import /tmp/models
```

The git directory may still hold older copies of the plans from before the project moved out of the
tree. The import lists them as different; `--replace` brings the current ones back.

After moving a project into another store, remove the old `.cel/` from the tree yourself when you
no longer want it: a project whose store is not in-repo never reads it.

## Safety

A stored model is untrusted input: anyone who can write the store wrote it. Every read, whichever
backend, goes through the same loader as a working tree and is held to limits:

- At most 20,000 files, 64 MiB in total and 16 directory levels (library defaults).
- Only regular files and directories. A symlink or special file anywhere in a stored model is
  refused. A model commit in a git store that holds anything besides `.cel/` is refused. Paths
  must be safe `.cel/` paths and the whole set must load as a model, before anything is stored.
- Branch and layer names follow one strict rule (1 to 100 characters of `A-Z a-z 0-9 . _ / -`, no
  `..`, no segment starting with `.` or ending in `.lock`), so a name is safe in a ref, a directory
  name and a URL. Git cannot hold branches `a` and `a/b` at once; the second is refused with a
  message, and nothing is written.
- Locations, lock owners, conflict targets and warnings from a remote are untrusted text. Anything
  cel prints from them has control characters replaced, so a hostile remote cannot move the cursor
  or retitle the terminal.
- Working state and layer records read from a store are validated the same way.

Transport:

- The object-store refuses a service that ignores conditional writes, a bucket name or prefix
  outside the S3 naming rules, and any object it reads that is over its size limit or does not
  hash to its name.
- Git runs with a protocol allowlist for fetch and push: `https`, `ssh`, `git` and `file` are allowed;
  `http`, `ext` and everything else are not, whatever your own git configuration says.
- Refspecs are spelled out on the command line, so your git configuration is neither read for
  refspecs nor changed. A push names the exact commit and a lease on the value it last saw, so a
  teammate's push in between is refused rather than overwritten.
- Git commands never prompt. Terminal prompts are off, ssh runs with `BatchMode=yes` and every askpass
  program is replaced by one that fails: a remote that needs a typed password or passphrase fails with
  an error instead of hanging or opening a dialog.

### Credentials

Credentials are never part of configuration and cel never stores, prints or logs one:

- A store spec with a password in a URL is refused (`a store location must not contain a password`),
  and the error does not echo it. Config-file errors report the line and column, never the line.
- Remote access uses what git already has: your credential helpers, `ssh-agent`, `url.*.insteadOf`,
  `core.sshCommand`, and the environment of the process. In CI, give the job a deploy key or a token
  through git's usual means.
- A user name in a URL is allowed in a spec, and is dropped from anything cel shows.
- The object-store takes its credential from the process environment or from your AWS profile (see
  [Bucket credentials](#bucket-credentials)), sends it only in signed requests over `https` (plain
  `http` only to a loopback address, for tests), and never writes it to disk, a log, an error or the
  bucket. Give a CI job the credential as a secret.

### Bucket credentials

cel looks for the bucket's credentials in the same order everywhere, so a command that works on your
machine works the same way in CI. The first step that applies wins:

1. **What the store location says.** `?profile=<name>` uses that profile and nothing else.
   `?credentials=instance` uses the cloud machine's own identity (an EC2 instance) and nothing else.
   `?credentials=env` uses only the environment variables. Use one of these when you want to be
   certain which credential is used. `profile` cannot be combined with `credentials`.
2. **The AWS environment variables.** An access key pair (`AWS_ACCESS_KEY_ID` and
   `AWS_SECRET_ACCESS_KEY`, plus `AWS_SESSION_TOKEN` for temporary keys), or the container and
   web-identity variables that AWS sets for jobs running with a role. This is what a CI secret
   normally provides.
3. **An AWS profile.** The profile named by `AWS_PROFILE`, or `default` when it is not set, read from
   `~/.aws/credentials` and `~/.aws/config` (set `AWS_SHARED_CREDENTIALS_FILE` or `AWS_CONFIG_FILE` to
   use other files). A profile in `~/.aws/config` is written `[profile name]`. When the profile
   sets a `region` or an `endpoint_url`, cel uses them where the location and the environment leave
   them out.

The EC2 instance identity is used only when the location asks for it with `credentials=instance`; cel
never falls back to it, and never to anonymous access, so a missing credential is an error and not a
surprise.

If only half of an access key pair is set, cel stops and says so instead of trying the next step.
When nothing is found, the error lists what was tried (for example "the AWS_* environment variables;
profile default (profile default is in neither the AWS credentials nor the config file)"), and never
shows a key, a secret or a token.

```sh
# laptop: use the profile you already log in with
cel backend set 'object-store:s3://team-models/cel?profile=work'
# or leave the profile out of the location and choose it per shell
AWS_PROFILE=work cel pull

# CI: the job's secret variables are enough
AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... cel pull
```

## Limits

- One model per project branch; a branch name must be a valid name (above). A detached `HEAD` works
  only with in-repo, or with `--branch`.
- Remote state exists for hidden-refs with a remote, for sidecar and for object-store. local-dir has no remote;
  `pull`, `push` and `status` on a store without one fail with "the store has no remote".
- Conflict resolution is per pull (`--theirs`) or by hand (export, edit, import `--replace`); there is
  no per-element choice.
- A merge that cannot produce a loadable model (a containment cycle, two ids differing only in case)
  fails with an invalid-model error and writes nothing.
- Staleness compares at most 500 commits for a rebased copy.
- A write that finds the model changed since it was read fails (`the model of branch ... changed since
  it was read; nothing was written`) and changes nothing; run the command again. The in-repo store's
  check is exact among threads of one process and best effort among processes editing the same
  files.
- The tunables above (model limits, lock lifetime, rebase scan, retry counts) are defaults in the
  library's configuration, not command line options.

## Serving a store

`cel serve` shows the model and its layers as a live diagram. It takes the same `--project`,
`--store` and `--branch` options as every command and serves the model of the store in use. The
`cel-server` binary takes the same options (`--project`, `--store`, `--branch`), and `--repo`,
which serves the project's own `.cel/` and excludes `--store` and `--branch`.

```sh
cel serve --project ~/code/app --store sidecar:git@host:team/models.git --fetch-interval 60
```

- The layers are the stored branches whose model differs from the default branch's model and whose
  code branch exists and is not merged into the default branch.
- `--fetch-interval SECS` makes the server fetch that often (0 to 86400; the default, 0, never
  fetches): the project's `origin` (skipped without a warning when the project has none) and, for a
  store with a remote, the store's remote. A fetch only downloads. After it, the server
  fast-forwards each branch whose local model is exactly what was last pulled (or is missing) and
  where the remote moved on. A model the remote no longer has stays here until you run `cel pull`.
  Without `--sync` it never merges a model, never records a conflict, never pushes and never
  overwrites a local edit: if an edit
  lands while it works, that branch is left for the next tick. Layer records are the exception:
  records the remote advanced are brought in, and a record both sides advanced is merged (see
  [Layer records on pull and push](#layer-records-on-pull-and-push)); the open page is refreshed for
  each and what the merge decided is logged as a warning once. Where a merge is needed, the header
  says `diverged` and `cel pull` does the merge. A fetch or a pull that fails is logged as a
  warning once per message and the server carries on; each fast-forward is logged at info.
- `--sync` keeps the store and its remote level in both directions, so nobody has to run `cel pull`
  and `cel push`:
  - What changes here is sent within about five seconds, and once more when the server stops: models,
    model deletions, layer records, plans and releases.
  - The remote is fetched every 60 seconds, or as often as `--fetch-interval` says. What both sides
    changed is merged as `cel pull` does, and then sent.
  - A bucket that lost models, layer drafts, plans or releases gets them back from the server's copy
    at the next fetch (see [Deletes](#deletes)).
  - A conflict keeps the version here, shows in the header, and holds that branch back until you
    settle it, on the page the header links to or in another way (see [Conflicts](#conflicts)).
    Other branches, layers and plans go on syncing.
  - When the remote cannot be reached, you can go on working. Changes stay on disk and the header
    shows the error. cel tries again after about five seconds, then waits twice as long after each
    further failure, up to the fetch interval. Changes that could not be sent before the server
    stopped are sent after it starts again.
  - The server starts with what is on disk and fetches a moment later, so it also starts while the
    remote is down. A server with an empty disk shows an empty model until that first fetch is done.
  - Layer state is kept in the store unless you pass `--layer-store memory`, which is never sent. For
    a project whose model is in its own `.cel/` there is nothing to sync, but its layer state is then
    kept in the project repository's refs.
  - The server needs write access to the remote.
  - To move to another machine, or to come back after losing a disk, start the server there with the
    same project and `--store`. It gets back the diagram, rules, layers, plans, releases and chat as
    they were last sent.
- The header has an indicator. It names the backend and the location (shortened: a path under a home
  directory shows its last two segments and a URL shows no user name or query string), then, when the
  store has a remote, how the model stands against it: `in sync`, `ahead`, `behind`, `diverged`,
  `local only`, `remote only` or `no model yet`. A note `stale vs code` follows when the model
  describes older code than the branch head (stores that record it), and `error` with its text when
  the last pull failed or the standing could not be worked out. The indicator follows the branch
  `--branch` names, else the default branch. A store without a remote shows the backend, the
  location and the staleness. The in-repo store shows the backend and `.cel` alone. The
  indicator changes live over the page's event stream, without a reload.
- `--include-working-tree` shows the uncommitted `.cel/` as a layer, which only the in-repo store
  has: with another store the server refuses to start and says so.
- `--layer-store memory|store` is described under [Layer records](#layer-records).
