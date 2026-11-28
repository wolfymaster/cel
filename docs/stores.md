# Model stores

canvas describes a project with a model: nodes, edges and statecharts, kept as the `.canvas/` file
set described in [canvas-format.md](canvas-format.md). A **store** is the place that keeps that
model. The default store is the project's own `.canvas/` directory, committed with the code. Other
stores keep the model somewhere else, so a project that does not want canvas files in its tree (or
cannot have them) can still be described, and a team can share a model through a remote the way it
shares code.

This page is the reference for developers and operators. [store-protocol.md](store-protocol.md)
specifies the wire protocol an object-store backend speaks; none of the four backends below uses it.

## Project and store are separate

The **project** is the repository whose code is described. The **store** is where the model of that
code lives. They are chosen independently:

- Code is always read from the project (`--project`, default: the current directory).
- The model is read from and written to the store.
- The store keeps one model per project branch, named by the branch. In the git-held stores
  (hidden-refs and sidecar) a branch that has no model yet starts from the model of the project's
  default branch, which the first write copies under the new branch.

Nothing about the model's format depends on the store. Every store holds the same files, down to the
byte: `canvas.json`, `guide.md`, `nodes/`, `edges/`, `machines/` and `rules/` under a `.canvas/`
root, in canonical form. A model moves between stores unchanged (see
[Moving between stores](#moving-between-stores)).

## The backends

| Backend | Spec | The model lives in | Shared with a team through |
| --- | --- | --- | --- |
| in-repo | `in-repo` | the project's `.canvas/`, committed with the code | the project's own branches |
| hidden-refs | `hidden-refs` or `hidden-refs:<remote>` | hidden git refs inside the project's repository | the named remote of the project |
| sidecar | `sidecar:<location>` | a separate git repository | that repository |
| local-dir | `local-dir:<directory>` | a directory on disk | nothing: it is local to the machine |

A store spec is `<backend>:<location>`, split at the first `:`. A backend id uses only `a-z`, `0-9`
and `-`. A location that carries a password in a URL (`https://user:secret@host/...`) is refused
everywhere a spec is accepted, and a user name in a URL is removed from anything canvas prints.

### in-repo (the default)

The model is the `.canvas/` directory of the working tree. Edits write files; history is the
project's git history. Nothing else is needed, and this is what every project had before stores
existed.

Use it when the project is yours to add files to and the model should be reviewed in the same pull
requests as the code.

- There is one model: the checked-out one. A detached `HEAD` works, because the model is addressed
  through the working tree and not by a branch name.
- It is the only store that can read the model at any project revision (`canvas diff HEAD~3`).
- Writes refuse to go through a symlinked `.canvas` or element directory.
- Layer records (the drafted and proposed layers of the app) live in the project's git as
  `refs/canvas/layers/<branch>` and `refs/canvas/drafts/<name>`.
- The store records no lineage, serial or described commit: the commit that holds the model already
  says which code it goes with. There is nothing to pull or push; share the branch.

### hidden-refs

The model is kept in the project's own repository, on refs that branch listings and `git status`
never show:

```text
refs/canvas/models/<branch>        one commit per version of the branch's model
refs/canvas/state/<branch>         local bookkeeping about the remote (see "The local copy")
refs/canvas/layers/<branch>        layer records of branches
refs/canvas/drafts/<name>          layer records of layers without a branch
refs/canvas/remotes/<remote>/...   copies of the remote's models, layer and draft records
```

A model commit has `.canvas/` at the root of its tree and nothing else, so `git diff`, `canvas diff`
and the loader read it like a project commit. Commits are written under a fixed identity
(`canvas <canvas@localhost>`) and the caller's clock, so the same model written at the same time
is the same commit.

Use it when the project's repository is shared but its tree must not hold canvas files: the model
travels with the repository's remote and nothing shows up in a diff or a pull request.

The location is empty (the models stay on this machine) or the name of a remote of the project that
will share them (`hidden-refs:origin`). A remote name uses letters, digits, `.`, `_` and `-` and is at
most 64 characters. Models and layer records go to the remote under the same ref names; the remote
needs no setup beyond accepting pushes to `refs/canvas/*`. `canvas init` teaches git to fetch the
layer and draft records on a normal `git fetch`; models are fetched by `canvas pull`.

### sidecar

The model is kept in a separate git repository, and the project's repository is not touched at all.
Use it when the project cannot take any canvas data, even hidden refs, or when one repository holds
the models of many projects.

The location is where git fetches the sidecar from: an absolute path, an `https://`, `ssh://`,
`git://` or `file://` URL, or the scp form `git@host:owner/models.git`. Anything else is refused: a
relative path (it would mean something different in every directory), another URL scheme or a
`::` remote-helper address (git runs programs for these), and a location starting with `-`.

The sidecar's remote holds one branch per project branch. Each developer has a local **working
copy**, a repository that canvas creates on the first write and never checks out:

- It is a plain directory with its own repository whose `origin` is the sidecar's location. Inside it
  lie the model commits (branches named like the project's), the fetched copies under
  `refs/remotes/origin/`, the state refs and the layer records, as in hidden-refs.
- Where it lives: the `clone` of the project's entry in `stores.toml` (an absolute path), else
  `$XDG_DATA_HOME/canvas/sidecars/<key>` (default `~/.local/share/canvas/sidecars/<key>`). `<key>` is
  a hash of the project identity and the sidecar location, so each project and sidecar pair has its
  own directory and every command finds the same one.
- It is created in a staging directory with mode `0700` and renamed into place, so a half-made copy is
  never at the final path, and two first writers racing make exactly one.
- It carries a marker in its local git config (`canvas.sidecar`, holding that key). A directory that
  exists at the path but has no matching marker, a different `origin`, or a checked-out tree is
  refused: canvas never moves refs in a repository it did not make, including your own clone of the
  same sidecar.
- Nothing exists on disk until the first write; reading a store that has no working copy yet finds no
  model.

The `clone` setting is only honoured from `stores.toml`. A project's committed `canvas.toml` cannot
set it, because a hostile checkout must not be able to choose where on your machine a repository is
created.

### local-dir

The model is a directory outside the project, with no git in it. Use it for a private model of a
project you do not control, for backups (it is what `canvas export` writes) and for trying things out.

```text
<dir>/canvas-store.json                      marker: {"schema": "canvas.local-store", "version": 1}
<dir>/branches/<branch>/current.json         the live version number and its metadata, written last
<dir>/branches/<branch>/v<n>/.canvas/...     one immutable directory per saved version
<dir>/branches/<branch>/floor.json           the last version number of a deleted model
<dir>/locks/<branch>.lock                    a writer's short lock, with an expiry and a token
<dir>/layers/<layer>/v<n>/record.json        layer records, one immutable directory per version
<dir>/layers/<layer>/v<n>/spec.md            the layer's spec, when it has one
```

In a branch directory name `%` is written `%25` and `/` is written `%2F`; in a layer directory name
`/` is written `%2F`. A
write stages a whole new version directory and then points `current.json` at it, so a reader sees the
old model or the new one, never a mix. The previous version is kept and older ones are removed.
Deleting a branch keeps `floor.json`, so a model created again continues the numbering and a revision
is never issued twice.

`current.json` is `{"version": <n>, "meta": {"lineage": "...", "serial": <n>, "describes":
{"project": "...", "commit": "..."}}}`; `meta` and `describes` may be `null`. The directory must be
empty or already hold the marker when canvas first opens it; anything else is refused. It has no
remote: nothing to pull or push.

A writer holds `locks/<branch>.lock` for the length of one write. A lock left behind by a crash
expires after five minutes and is then taken over. A write that finds a live lock fails and says when
it expires.

### Layer records

Layer records (a layer's state, its generated spec, and the layers drafted in the app) follow the
store, so they travel with the model:

| Store | Records are kept in |
| --- | --- |
| in-repo | the project's git: `refs/canvas/layers/<branch>`, `refs/canvas/drafts/<name>` |
| hidden-refs | the project's git, the same refs |
| sidecar | the working copy's git, the same refs |
| local-dir | `<dir>/layers/` as above |

`canvas serve --layer-store` takes `memory` (kept in the server's memory, lost on restart; the default)
or `store` (the store's own place from the table above). `git` is accepted as another spelling of
`store`. Choosing `store` does not make the server push anything. With hidden-refs and sidecar, records
reach teammates when `canvas push` sends them (see below); with in-repo, push the refs yourself with
`git push origin 'refs/canvas/layers/*' 'refs/canvas/drafts/*'`.

#### The record file

A record is `record.json` (canonical JSON, schema `canvas.layer-record`) plus, when the layer has
one, its spec. Fields: `schema`, `version`, `name`, `origin` (`branch` or `draft`), `state`,
`spec_base`, `created_at`, `updated_at`, `record_version` (the optimistic-lock counter), `changes`
(the layer's structural diff against the base), and the narration fields below.

`version` is the format version. A record without narration is version 1 and is written exactly
as it always was. A record with a description or annotations is version 2; a build that only knows
version 1 reports such a record as unsupported instead of reading it as corrupt. A version 1 record
that carries narration fields is corrupt. Narration changes neither `updated_at` nor the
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

Narration travels with the rest of the record: `canvas export` and `canvas import` copy whole
records, so it moves between stores, and importing a record that differs from the stored one only by
its narration is refused without `--replace`. Push and pull send and bring in whole records
too, and a record both sides changed is merged, so two people's annotations on one layer are
combined (see [Layer records on pull and push](#layer-records-on-pull-and-push)). The record format
is unchanged: an older reader sees an ordinary version 1 or 2 record.

## What a stored model carries

Stores other than in-repo keep a small amount of metadata with each version of each branch's model:

| Field | Meaning |
| --- | --- |
| lineage | 32 lowercase hex digits drawn once, when the model is first created. Two models with different lineages never shared a history, and canvas refuses to merge or push one over the other. |
| serial | How many times the model was saved in its lineage, counting from 1. Each save adds one; a merge is one above both sides. |
| describes | The project commit the model was last brought up to date with, and the identity of the project that commit belongs to. |

In the git-held stores these are trailers in the commit message of each model version:

```text
canvas model <branch>: serial <n>

Canvas-Lineage: <32 hex digits>
Canvas-Serial: <n>
Canvas-Describes: <full project commit id>
Canvas-Project: <project identity>
```

`Canvas-Lineage` and `Canvas-Serial` come together, as do `Canvas-Describes` and `Canvas-Project`
(the latter pair may be absent, for example in a repository with no commits yet). The commit is
named in text and never as a git parent, so rewriting the project's history cannot rewrite the
model's. A commit message is untrusted: each key may appear once, values are validated (the serial
is a plain decimal number from 1, the commit id is 40 or 64 lowercase hex digits), and a `Canvas-`
key canvas does not know is an error naming the commit. In local-dir the same values are in
`current.json`.

### Project identity

A model names the project it describes by an identity, so the same project is recognised in any
clone and on any machine:

- A project whose `origin` is a URL is `host/owner/repo`: the scheme, user name, port, trailing `/`
  and `.git` are dropped and the host is lowercased. `https://me@GitHub.com/o/r.git`,
  `ssh://git@github.com:22/o/r` and `git@github.com:o/r` are all `github.com/o/r`.
- A project with no usable origin (none, or a local path) is `path:<hash>`, a hash of its absolute
  path. The hash, never the path, is what is written into commit trailers, so a shared model does not
  disclose your home directory.

## Choosing a store

Where the model is kept is decided in this order; the first match wins:

1. `--repo PATH` keeps the model in that repository's own `.canvas/`, whatever the files below say.
   It cannot be combined with `--store`.
2. `--store <backend>:<location>` on the command line.
3. The `[store]` table of the project's `canvas.toml`.
4. The entry for the project in your `stores.toml`.
5. The project's own `.canvas/`.

Global options, available on every command:

- `--project <PROJECT>`: any directory inside the project to describe (default: the current
  directory).
- `--store <SPEC>`: the store for this command.
- `--branch <BRANCH>`: the branch whose stored model to use, instead of the checked-out branch. It
  cannot be combined with `--repo`, whose model is the checked-out one.

`canvas backend show` prints the store in use, which of the above chose it, the working copy of a
sidecar, whether the store has a remote and what kind of locks it uses. `canvas backend set <SPEC>`
records a choice.

### `canvas.toml`: the project's choice, committed

```toml
[store]
spec = "hidden-refs:origin"
```

This file belongs to the project (the adopters), is committed, and applies to everyone who clones it.
`canvas backend set --committed <SPEC>` writes it and leaves the rest of the file and its comments
alone. It is read strictly: an unknown key is an error naming the file. Because it is whatever the
project's authors, or a hostile checkout, wrote, it is more restricted than your own file:

- `clone` is refused (see sidecar above).
- A `local-dir` location must be relative and stay inside the project: an absolute path or one with
  `..` is refused, and belongs in your `stores.toml`.
- A spec with a password is refused, as everywhere.

A `canvas.toml` without a `[store]` table does not choose a store; resolution goes on to the next
step.

### `stores.toml`: your choice, on this machine

`$XDG_CONFIG_HOME/canvas/stores.toml`, else `~/.config/canvas/stores.toml`. Each entry is keyed by
the project, so one file serves every project you work on and the choice follows the project
whatever directory it is cloned into:

```toml
[projects."github.com/owner/repo"]
spec = "sidecar:git@host:team/models.git"
clone = "/home/me/canvas-clones/repo"   # optional, sidecar only, absolute path

[projects."/home/me/code/scratch"]       # a project with no remote: its path
spec = "local-dir:/home/me/models/scratch"
```

A key may be a URL, an scp-style address, a bare `host/owner/repo`, or an absolute path; every spelling
is normalised as described under [Project identity](#project-identity), so `git@github.com:owner/repo`
and `https://github.com/owner/repo.git` find the same entry. Two keys that name one project are an
error. `canvas backend set <SPEC>` writes the entry under the normalised key and keeps other entries,
comments and layout.

Both files are capped at 256 KiB and are never read through a symlink. `canvas backend set` checks the
spec (the backend exists, the store opens, a `hidden-refs` remote is one the project has) and
fetches nothing.

## The local copy and remote state

A store with a remote (hidden-refs with a remote name, and sidecar) works like a version-controlled
file: you edit a **local copy**, and `pull` and `push` move it to and from the **remote**. Editing
(curate, apply, the app) never needs the network; it writes the local copy only.

For each branch, canvas remembers in `refs/canvas/state/<branch>` (a local commit holding one
sorted-key `state.json`; it is never fetched or pushed) what the model looked like when it last
matched the remote:

- the **pulled revision** and content, and the serial it had: this is the version the next push
  must find on the remote;
- the open **conflicts**, until they are resolved;
- a **tombstone**, when the model was deleted here (see [Deletes](#deletes)).

The state is read as untrusted text: bad versions, too many conflicts (more than 10,000), control
characters in a target and oversized files are refused.

### status

```text
canvas status [--json] [--fetch]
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
| `not-stored` | neither side has a model of this branch, as far as the last fetch saw: run `canvas status --fetch` or `canvas pull` |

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
canvas pull [--theirs]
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
canvas push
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
document files of the model, `canvas.json`, `guide.md` and each `rules/` file (`file:<path>`), merge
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

Resolve in one of two ways:

- `canvas pull --theirs` takes the remote's version of every conflicted element, including conflicts
  an earlier pull left open. It does not choose per element.
- Export the model, edit the files, and import them with `--replace`:

  ```sh
  canvas export /tmp/mine
  # edit /tmp/mine/branches/main/v<n>/.canvas/...
  canvas import /tmp/mine --replace
  ```

  A replaced branch has its conflicts marked resolved, and so does importing the model you already
  have with `--replace`: that is how "keep mine" is said. Run `canvas push` afterwards.

### Layer records on pull and push

Layer and draft records ride along with the model. A push sends the records that are new or ahead of
the remote's; a pull brings the remote's records in when yours are behind. A record the remote
dropped, which you did not touch since, is not sent back.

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

With the in-repo store the records live in the project's git refs, but canvas does not sync them (you
push the refs yourself), so no merge happens there. A local-dir store is one machine: there is nothing
to share.

### Locks

How two people (or two processes) are kept from overwriting each other depends on the store:

- **Atomic.** Git stores. The push is a compare-and-swap on a ref: it names the version it expects and
  the remote refuses it if someone else moved the ref. The update itself is the lock, so there is
  never a lock to hold, show or clear. `canvas force-unlock` says so and exits 1.
- **Explicit.** A backend that cannot swap atomically (the one [store-protocol.md](store-protocol.md)
  specifies, and the in-memory remote of the test suite) keeps a lock object per branch with an owner, an operation
  (`pull` or `push`), a creation time and an expiry (five minutes by default). Pull and push take it
  first and release it afterwards. An expired lock is taken over only if it still carries the version
  that was seen expired, so two takeovers cannot both win. `canvas status` shows a live lock with its
  id; `canvas force-unlock <ID>` removes it, whoever holds it.

The shipped backends are atomic (hidden-refs, sidecar) or have no remote (local-dir, in-repo), so
`canvas force-unlock` always reports that there is nothing to clear, or that the store has no
remote. The local-dir store's short per-write lock is internal to the store and is not shown by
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

```text
canvas delete-model [--branch <BRANCH>]
```

deletes the model of the current branch (or of `--branch`) from the store. For a store with a remote
it records the tombstone when the model was pulled or pushed, and the next `canvas push` deletes it
on the remote; it says which of the two happened. It is refused while a pull's conflicts are open,
and for the in-repo store, whose model is the working tree: delete `.canvas/` with git instead. A
sidecar remote can refuse to delete the branch its own `HEAD` names (git's
`receive.denyDeleteCurrent`).

## Staleness against the code

A model is a statement about code at some commit. The `describes` metadata records which. `canvas
status` and `canvas check` compare it with the head of the code and report:

| State | Meaning |
| --- | --- |
| Current | the model describes the head |
| Behind | it describes an ancestor of the head; the code moved on by N commits |
| Rebased | it describes a commit that is not in the head's history, but a commit there makes the same change (the same patch id): the branch was rebased |
| Foreign project | it describes another project |
| Commit missing | the described commit is not in this clone: fetch it |
| Not in history | the commit exists but not in the head's history, and no equivalent was found |
| Shallow | the clone is shallow, so a missing commit may only be out of reach: canvas cannot tell |

The search for a rebased copy looks at the newest 500 commits between the merge base and the head; a
copy further back is reported as Not in history. `canvas check` reports anything but Current as a
warning with the rule name `stale-model`; freshness is advice and never fails the check. The in-repo
store never has this to say, because the model is committed with its code.

Every save by canvas records the code head at that moment as the `describes` commit. With `--branch`,
that is the head of the named branch.

## Editing the model by hand

`canvas curate` and the app write the model for you. To change one element yourself, edit the files:

- With the in-repo store, edit the files under `.canvas/` and run `canvas check --ci`, which names any
  file that is not in canonical form (sorted keys, two-space indent, a final newline).
- With any other store, export the model, edit the canonical JSON of the element, and import it with
  `--replace`:

  ```sh
  canvas export /tmp/mine
  # edit /tmp/mine/branches/main/v<n>/.canvas/nodes/api.json
  canvas import /tmp/mine --replace
  ```

  The import checks that the edited set still loads as a model before it stores anything. In a store
  with a remote it also marks the branch's open conflicts resolved, so edit the files to settle a
  conflict and then `canvas push`.

## Continuous integration

A CI checkout differs from a developer's in three ways that matter to stores:

- **Detached `HEAD`.** CI usually checks out a commit, not a branch. A store that keeps models by
  branch name (everything except in-repo) cannot guess one, and fails with "HEAD is detached ... pass
  --branch <name>". Pass the branch the pipeline is about: `canvas check --ci --branch "$BRANCH"`.
  With `--branch`, the code head used for staleness is the head of that local branch, which must exist.
- **No model yet.** With hidden-refs and sidecar the model is not in the checkout, so a fresh clone
  has none. `canvas check --ci` is offline by design (it never fetches), so run `canvas pull
  --branch "$BRANCH"` first. For hidden-refs that fetches from the named remote; for a sidecar it
  creates the working copy and fetches the sidecar, so the job needs read access to it.
- **Shallow clones.** A shallow clone cannot say whether a model's commit is in history, so staleness
  is reported as Shallow. Fetch the full history (for example `fetch-depth: 0`) when you want the
  answer.

```sh
canvas pull --branch "$BRANCH"
canvas check --ci --rules --branch "$BRANCH"
```

Credentials for the remote come from the CI environment in the usual git ways (see
[Credentials](#credentials)).

## Moving between stores

`canvas export DIR` writes every branch's model and every layer record of the current store into a
new local-dir store at `DIR` (which must not exist or must be empty). It is built beside `DIR` and
renamed into place, so a failed export leaves nothing that looks finished. From a store that keeps no
metadata (in-repo), the exported models get one fresh lineage, serial 1 and the code head as their
described commit. A layer record that cannot be read is named, skipped and makes the exit status 1.

`canvas import DIR` reads such an export into the store now in use. Each branch becomes a new local
version, keeping the lineage of the model already stored, else the export's, with a serial above both.
A branch the store already has with different content is refused (exit 1, nothing written) unless
`--replace`. The in-repo store takes only the checked-out branch's model. An import is not atomic: what
landed is printed even if a later step failed.

Into a git-held shared store from `.canvas/`:

```sh
canvas export /tmp/models                          # from the in-repo model
canvas backend set --committed hidden-refs:origin  # or: sidecar:git@host:team/models.git
canvas import /tmp/models
canvas push
```

Out of a store back into the tree:

```sh
canvas export /tmp/models
canvas backend set in-repo     # or pass --repo .
canvas import /tmp/models
```

After moving a project into another store, remove the old `.canvas/` from the tree yourself when you
no longer want it: a project whose store is not in-repo never reads it.

## Safety

A stored model is untrusted input: anyone who can write the store wrote it. Every read, whichever
backend, goes through the same loader as a working tree and is held to limits:

- At most 20,000 files, 64 MiB in total and 16 directory levels (library defaults).
- Only regular files and directories. A symlink or special file anywhere in a stored model is
  refused. A model commit in a git store that holds anything besides `.canvas/` is refused. Paths
  must be safe `.canvas/` paths and the whole set must load as a model, before anything is stored.
- Branch and layer names follow one strict rule (1 to 100 characters of `A-Z a-z 0-9 . _ / -`, no
  `..`, no segment starting with `.` or ending in `.lock`), so a name is safe in a ref, a directory
  name and a URL. Git cannot hold branches `a` and `a/b` at once; the second is refused with a
  message, and nothing is written.
- Locations, lock owners, conflict targets and warnings from a remote are untrusted text. Anything
  canvas prints from them has control characters replaced, so a hostile remote cannot move the cursor
  or retitle the terminal.
- Working state and layer records read from a store are validated the same way.

Transport:

- Git runs with a protocol allowlist for fetch and push: `https`, `ssh`, `git` and `file` are allowed;
  `http`, `ext` and everything else are not, whatever your own git configuration says.
- Refspecs are spelled out on the command line, so your git configuration is neither read for
  refspecs nor changed. A push names the exact commit and a lease on the value it last saw, so a
  teammate's push in between is refused rather than overwritten.
- Git commands never prompt. Terminal prompts are off, ssh runs with `BatchMode=yes` and every askpass
  program is replaced by one that fails: a remote that needs a typed password or passphrase fails with
  an error instead of hanging or opening a dialog.

### Credentials

Credentials are never part of configuration and canvas never stores, prints or logs one:

- A store spec with a password in a URL is refused (`a store location must not contain a password`),
  and the error does not echo it. Config-file errors report the line and column, never the line.
- Remote access uses what git already has: your credential helpers, `ssh-agent`, `url.*.insteadOf`,
  `core.sshCommand`, and the environment of the process. In CI, give the job a deploy key or a token
  through git's usual means.
- A user name in a URL is allowed in a spec, and is dropped from anything canvas shows.

## Limits

- One model per project branch; a branch name must be a valid name (above). A detached `HEAD` works
  only with in-repo, or with `--branch`.
- Remote state exists for hidden-refs with a remote and for sidecar. local-dir has no remote;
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

`canvas serve` shows the model and its layers as a live diagram. It takes the same `--project`,
`--store` and `--branch` options as every command and serves the model of the store in use. The
`canvas-server` binary takes the same options (`--project`, `--store`, `--branch`), and `--repo`,
which serves the project's own `.canvas/` and excludes `--store` and `--branch`.

```sh
canvas serve --project ~/code/app --store sidecar:git@host:team/models.git --fetch-interval 60
```

- The layers are the stored branches whose model differs from the default branch's model and whose
  code branch exists and is not merged into the default branch.
- `--fetch-interval SECS` makes the server fetch that often (0 to 86400; the default, 0, never
  fetches): the project's `origin` (skipped without a warning when the project has none) and, for a
  store with a remote, the store's remote. A fetch only downloads. After it, the server
  fast-forwards each branch whose local model is exactly what was last pulled (or is missing) and
  where the remote moved on, including a deletion on the remote of a model you did not change. It
  never merges a model, never records a conflict, never pushes and never overwrites a local edit: if an edit
  lands while it works, that branch is left for the next tick. Layer records are the exception:
  records the remote advanced are brought in, and a record both sides advanced is merged (see
  [Layer records on pull and push](#layer-records-on-pull-and-push)); the open page is refreshed for
  each and what the merge decided is logged as a warning once. Where a merge is needed, the header
  says `diverged` and `canvas pull` does the merge. A fetch or a pull that fails is logged as a
  warning once per message and the server carries on; each fast-forward is logged at info.
- The header has an indicator. It names the backend and the location (shortened: a path under a home
  directory shows its last two segments and a URL shows no user name or query string), then, when the
  store has a remote, how the model stands against it: `in sync`, `ahead`, `behind`, `diverged`,
  `local only`, `remote only` or `no model yet`. A note `stale vs code` follows when the model
  describes older code than the branch head (stores that record it), and `error` with its text when
  the last pull failed or the standing could not be worked out. The indicator follows the branch
  `--branch` names, else the default branch. A store without a remote shows the backend, the
  location and the staleness. The in-repo store shows the backend and `.canvas` alone. The
  indicator changes live over the page's event stream, without a reload.
- `--include-working-tree` shows the uncommitted `.canvas/` as a layer, which only the in-repo store
  has: with another store the server refuses to start and says so.
- `--layer-store memory|store` is described under [Layer records](#layer-records).
