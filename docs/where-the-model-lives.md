# Where the model lives: setup recipes

The model is the same set of `.cel/` files wherever it is kept. A **store** decides where: in the
project's own repository, in a directory beside it, in hidden refs of the project's repository, or
in a separate git repository. This page has one worked recipe per store. The reference (safety
rules, locks, record merging, limits) is in [stores.md](stores.md).

| Store | Where the model lives | What the project repository sees | Sharing | Offline | Best for |
| --- | --- | --- | --- | --- | --- |
| `in-repo` (default) | `.cel/` in the working tree, committed with the code | the `.cel/` directory in every commit | normal git push and pull of branches | yes | projects that adopt cel |
| `local-dir:<path>` | a plain directory of versioned copies | nothing | none (copy or back it up yourself) | yes | trying cel on a project without touching it |
| `hidden-refs:origin` | commits under `refs/cel/models/<branch>` in the project's repository | a `cel.toml` if you commit the choice; no files, no branches | `cel push` and `cel pull` through the project's own remote | edits yes, sharing no | teams that want the model shared but out of the tree |
| `sidecar:<url>` | a separate git repository, cloned under `~/.local/share/cel/sidecars/` | nothing | `cel push` and `cel pull` through the sidecar's remote | edits yes, sharing no | describing a project you do not own or that will not carry cel files |

Built today: the four stores above. Designed but not built: an object-store backend over HTTP
(S3-compatible storage); only its wire protocol exists, in [store-protocol.md](store-protocol.md).

## Choosing a store

The first of these that says something wins:

1. `--store <backend>:<location>` on the command line (or `--repo PATH`, which always means the
   project's own `.cel/`).
2. A `[store]` table in the project's committed `cel.toml`. `cel backend set --committed SPEC`
   writes it; commit the file so everyone uses the same store.
3. Your own `~/.config/cel/stores.toml` (or `$XDG_CONFIG_HOME/cel/stores.toml`), an entry per
   project. `cel backend set SPEC` writes it for the current project.
4. Otherwise the project's own `.cel/`.

`cel backend show` prints which store is in use and what chose it.

A `stores.toml` entry is keyed by the project's identity, which comes from the URL of its `origin`
remote (`git@host:team/app.git` and `https://host/team/app` are the same project). For a project
whose `origin` is a local path, or that has no `origin`, the identity is its location on this
machine, and `cel backend set` keys the entry by `path:` and a hash of that location. An entry
written by hand can use the project's absolute path instead; both name the same project:

```toml
[projects."/home/me/code/app"]
spec = "local-dir:/home/me/cel-models/app"
```

`cel backend set` checks that the file it is about to write gives the new store back for the
project, and writes nothing (with an error) if it would not.

The recipes below start from a git repository with some code and no model. They were run as
written against throwaway repositories, with local bare repositories standing in for hosted remotes.

## (a) In the project repository

```sh
cd ~/code/app
cel init                       # writes .cel/cel.json and .cel/guide.md
cel plan                       # splits the repository into curation units
cel curate --all               # asks your agent to describe each unit
cel check --ci --rules         # must end with "0 errors"
git add .cel && git commit -m "Describe the architecture in .cel/"
git push
```

The model now travels with the code: every branch carries its own `.cel/`, and the server shows
each branch as a layer. When the project has an `origin`, `cel init` also adds fetch refspecs so a
normal `git fetch` brings in the layer records teammates pushed. Layer records (lifecycle state and
narration) are never pushed for you; share them with
`git push origin 'refs/cel/layers/*' 'refs/cel/drafts/*'` when you want to.

## (b) A plain directory outside the project

```sh
cd ~/code/app
cel --store local-dir:$HOME/cel-models/app init
cel --store local-dir:$HOME/cel-models/app plan
cel --store local-dir:$HOME/cel-models/app curate --all
cel --store local-dir:$HOME/cel-models/app check --ci --rules
git status                     # nothing changed in the project
```

Pass `--store` on every command, or record the choice once (see [Choosing a store](#choosing-a-store)).
The directory holds `cel-store.json` (its marker), `branches/<branch>/v<n>/.cel/` (one immutable copy
per saved version, `current.json` naming the latest) and `locks/`. It has no remote: `cel push`,
`cel pull` and `cel status` say so and exit 2.

To serve it: `cel --store local-dir:$HOME/cel-models/app serve`.

## (c) Hidden refs in the project's own repository

One person sets it up and commits the choice:

```sh
cd ~/code/app
cel backend set --committed hidden-refs:origin   # writes cel.toml
git add cel.toml && git commit -m "Keep the cel model in hidden refs" && git push
cel init
cel plan && cel curate --all
cel push                                          # publishes refs/cel/models/main on origin
```

`git ls-remote origin` now lists `refs/cel/models/main`. No file of the model is in the working tree
or in any branch, and normal clones do not fetch those refs; cel does, when you run `cel pull`.
Everyone else clones as usual and runs `cel pull`.

## (d) A separate sidecar repository

For a project you do not own, or one that will not carry cel files. Create an empty repository
for the models (here a bare one; a hosted empty repository works the same), then:

```sh
cd ~/code/someone-elses-app
cel backend set sidecar:git@host:me/app-models.git   # remembered for this project on this machine
cel init                                              # writes into the sidecar's working copy
cel plan && cel curate --all
cel push                                              # publishes it to the sidecar's remote
cel status                                            # sync: in-sync
```

The project's working tree is untouched. cel keeps its clone of the sidecar under
`~/.local/share/cel/sidecars/` (`$XDG_DATA_HOME`), one per project and sidecar. Each model version
is a commit of the sidecar whose trailers say which project and which project commit it describes
(`Cel-Project`, `Cel-Describes`).

## (e) Shared remote storage: two developers

With a store that has a remote (hidden refs or a sidecar), each developer edits a local copy and
shares it with `cel pull` and `cel push`, like code. Ana and Ben both work on `main` of a project
whose `cel.toml` says `hidden-refs:origin`.

```sh
# Ana
cel push                  # push main: pushed

# Ben, in his own clone
cel status                # sync: not-stored (nothing fetched yet)
cel pull                  # pull main: took the remote's model
```

Both then change the same node. Ana pushes first; Ben's push is refused:

```text
$ cel push
cel error: the remote moved on since this model was last pulled (pulled serial 2, remote serial 3): run cel pull first
$ cel pull
pull main: merged the remote's changes into yours
1 conflict(s), your version kept; push is blocked until they are resolved:
  node:engine-engine (you modified, the remote modified)
resolve with `cel pull --theirs` (take the remote's), or export, edit and `cel import --replace`
```

Changes to different elements merge on their own. For a conflict, either take the remote's version:

```sh
cel pull --theirs         # pull main: merged the remote's changes into yours
cel status                # sync: in-sync
```

or keep your own by editing the merged model and importing it back:

```sh
cel export /tmp/mine
# edit /tmp/mine/branches/main/v<n>/.cel/nodes/engine-engine.json
cel import /tmp/mine --replace
cel push
```

`cel status` reports `in-sync`, `ahead`, `behind`, `diverged`, `local-only`, `remote-only` or
`not-stored`, without touching the network (`--fetch` fetches first).

### In CI

A CI checkout has no local copy of the model and its `HEAD` is usually detached, so pull the model
of the branch under test first and name the branch:

```sh
cel pull --branch "$BRANCH"
cel check --ci --rules --branch "$BRANCH"
```

`cel check --ci` itself never touches the network.

## Moving a model between stores

`cel export DIR` copies every branch's model and the layer records into a new local-dir store at
`DIR`; `cel import DIR` copies them into the store in use (`--replace` to overwrite branches that
already have a model).

```sh
cel --repo . export /tmp/models                     # from the project's own .cel/
cel backend set --committed hidden-refs:origin      # choose the new store
cel import /tmp/models
cel push
```
