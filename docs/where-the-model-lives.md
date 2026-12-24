# Where the model lives: setup recipes

The model is the same set of `.cel/` files wherever it is kept. A **store** decides where: in the
project's own repository, in a directory beside it, in hidden refs of the project's repository, or
in a separate git repository, or in a bucket of S3-compatible storage. This page has one worked recipe per store. The reference (safety
rules, locks, record merging, limits) is in [stores.md](stores.md).

| Store | Where the model lives | What the project repository sees | Sharing | Offline | Best for |
| --- | --- | --- | --- | --- | --- |
| `in-repo` (default) | `.cel/` in the working tree, committed with the code | the `.cel/` directory in every commit | normal git push and pull of branches | yes | projects that adopt cel |
| `local-dir:<path>` | a plain directory of versioned copies | nothing | none (copy or back it up yourself) | yes | trying cel on a project without touching it |
| `hidden-refs:origin` | commits under `refs/cel/models/<branch>` in the project's repository | a `cel.toml` if you commit the choice; no files, no branches | `cel push` and `cel pull` through the project's own remote | edits yes, sharing no | teams that want the model shared but out of the tree |
| `sidecar:<url>` | a separate git repository, cloned under `~/.local/share/cel/sidecars/` | nothing | `cel push` and `cel pull` through the sidecar's remote | edits yes, sharing no | describing a project you do not own or that will not carry cel files |
| `object-store:s3://<bucket>/<prefix>` | a bucket on AWS S3, Cloudflare R2, MinIO or another S3-compatible service; a working copy under `~/.local/share/cel/object-stores/` | nothing | `cel push` and `cel pull` through the bucket | edits yes, sharing no | teams that already have a bucket and want CI to read the model with a plain access key |

The protocol the object-store speaks is in [store-protocol.md](store-protocol.md).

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

This also puts back the plans as they were at the export. Delete `/tmp/mine/plans` before the import
if someone may have changed one since.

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

## (f) A bucket on S3, R2 or MinIO

Shared remote storage without a git repository: the model lives in a bucket, and `cel push` and
`cel pull` work as in the recipe above. This section is for the person setting it up.

### What you need

- A bucket, and an access key that can use it. Use a key made for cel, and give it only the
  permissions below.
- Two environment variables in every shell (and CI job) that runs `cel pull` or `cel push`:

  ```sh
  export AWS_ACCESS_KEY_ID=...
  export AWS_SECRET_ACCESS_KEY=...
  # temporary credentials (for example from a role) also need:
  # export AWS_SESSION_TOKEN=...
  ```

  cel reads the key from the environment only. It is never put in the store setting, in `cel.toml`
  or in a file cel writes, so the setting is safe to commit. A role on a cloud machine can supply
  credentials without these variables; see [stores.md](stores.md#credentials) and
  [the protocol](store-protocol.md#credentials) for the others.

### What the key may do

cel lists, reads and writes objects under the prefix you choose. It never deletes anything from the
model; the exceptions are a short-lived test object under `probe/`, which cel writes and, when it may, removes
the first time it writes to a bucket, to check that the service honours conditional writes, and the
abandoned layers `cel layer gc` expires when you run it (that job also needs to delete under your
prefix). So the policy allows:

- listing the bucket, limited to your prefix;
- reading and writing objects under the prefix;
- optionally, deleting objects under `<prefix>/probe/` only.

A policy for AWS S3 (replace `my-bucket` and `models/team-a`; with no prefix, drop the `Condition`
and the `/models/team-a` part of the resources):

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": "s3:ListBucket",
      "Resource": "arn:aws:s3:::my-bucket",
      "Condition": { "StringLike": { "s3:prefix": ["models/team-a", "models/team-a/*"] } }
    },
    {
      "Effect": "Allow",
      "Action": ["s3:GetObject", "s3:PutObject"],
      "Resource": "arn:aws:s3:::my-bucket/models/team-a/*"
    },
    {
      "Effect": "Allow",
      "Action": "s3:DeleteObject",
      "Resource": "arn:aws:s3:::my-bucket/models/team-a/probe/*"
    }
  ]
}
```

The delete statement is optional. Without it cel still writes, and one small test object is left under
`probe/` each time a cel process writes to the bucket for the first time; remove them whenever you like. MinIO accepts the same kind of policy.
R2 manages access with API tokens instead: give the token read and write access to this bucket
(R2's own permission model decides whether it can be narrowed further).

### Point cel at the bucket

The location is `s3://<bucket>/<prefix>`; the prefix keeps several projects, or several teams, apart
in one bucket. Quote the whole setting when it has a `?`.

```sh
cd ~/code/app
# AWS S3: the region comes from AWS_REGION (default us-east-1)
export AWS_REGION=eu-west-1
cel backend set object-store:s3://my-bucket/models/team-a

# Cloudflare R2: your account's endpoint, and the region "auto"
cel backend set 'object-store:s3://my-bucket/models/team-a?endpoint=https://<account-id>.r2.cloudflarestorage.com&region=auto'

# MinIO (or another service that is not AWS): its endpoint, and path-style addresses
cel backend set 'object-store:s3://my-bucket/models/team-a?endpoint=https://minio.example.com&path_style=true'
```

Add `--committed` to `cel backend set` to write the choice to the project's `cel.toml`, so a whole
team uses the same bucket; it holds no secret. A MinIO server on your own machine without TLS can be
used for trying things out: `endpoint=http://127.0.0.1:9000&allow_http=true&path_style=true`. Plain
`http` is accepted for that kind of local address only.

Then it is the same as any shared store:

```sh
cel init
cel plan && cel curate --all
cel push                  # push main: pushed
cel status                # sync: in-sync
```

A teammate with the same variables and the same setting runs `cel pull`. Conflicts, `--theirs` and
`cel status` work as in the recipe above. While someone pushes or pulls a branch, the others wait:
cel keeps a small lock for that branch in the bucket, which runs out after five minutes if a
machine dies. `cel status` shows who holds it and `cel force-unlock <ID>` clears it.

### In CI

Give the job the two variables as secrets of your CI service, then:

```sh
cel pull --branch "$BRANCH"
cel check --ci --rules --branch "$BRANCH"
```

The pull takes the branch's lock for a moment, so the CI key needs the same write permission under
the prefix as everyone else's; a key that can only read cannot pull. `cel check` itself never
touches the network and needs no key.

### What it costs

- A push is a handful of requests: a lock (one write, then a read and a write when it is released),
  one write for each new or changed model file, one for the new version of the model, one for its
  history, and one or two per layer record that changed. The very first write adds six small requests for
  the test object.
- A pull or a status with `--fetch` lists the branches in the bucket, reads the ones that changed
  with their new model files, and lists **every** layer record version ever written, so that listing grows over
  time: S3 returns 1,000 entries per request.
- cel deletes no model or old version from the bucket, and a layer record only when `cel layer gc`
  expires an abandoned draft, so storage grows with every push. Clearing old versions is yours to do, by hand or with a script. Keep each branch's
  current state, the newest version of each layer record and every file in `objects/` that a current
  state or record still names; an old state you remove only costs a later merge its common starting
  point, so it reports more conflicts.
- Request prices and any transfer charges depend on your provider.

### Which services work

cel needs the bucket to refuse a write whose condition no longer holds (a write that must not
replace anything, or must replace only the version cel last read). Per the providers' own
documentation, as of this writing:

- AWS S3 supports both kinds of conditional write (create-only since August 2024, replace-if-unchanged
  since November 2024), and lists and reads are strongly consistent.
- Cloudflare R2 supports both and is strongly consistent. When a condition fails it answers `412`; its
  rate limit answers `429`, which cel does not retry, so a very large burst can fail a command that
  works when run again.
- MinIO supports both.

cel's own tests run against a small local test server, not against these services. The first time
cel writes, it checks that the service refuses what it should, and stops with an error before
writing when it does not, so a service that cannot do conditional writes is refused rather than
trusted. Check your provider's
current documentation, and run `cel push` once against a scratch prefix, before relying on it.

## Moving a model between stores

`cel export DIR` copies every branch's model, the layer records, the plans and the releases into a new
local-dir store at `DIR`; `cel import DIR` copies them into the store in use. When the store already
has something different under one of the names, the import stops and lists it (`--replace` to overwrite).

```sh
cel --repo . export /tmp/models                     # from the project's own .cel/
cel backend set --committed hidden-refs:origin      # choose the new store
cel import /tmp/models
cel push
```
