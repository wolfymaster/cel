# Spike: where should the `.canvas/` model live?

Question: keep `.canvas/` committed in git, or move the source of truth to a central cloud store
that every developer reads, that shows every remote branch, and that leaves `.canvas/` as a
gitignored, never hand-edited local cache?

## Verdict

**Keep git as the owner. Do not move the model into a cloud database.** The merged model of
main should stay committed in `.canvas/`, in the same commit as the code it describes. That
link is what lets CI check the model offline, makes the PR show the architectural change, and
makes "base follows main" automatic when a branch merges. A database keyed by branch name loses
all three, and you would have to rebuild them by hand.

Most of what the proposal wants can be had without a server:

- **See every remote branch:** the server only needs to `git fetch` on its poll and turn on
  `--include-remote`. The listing code is already there. Nothing ever fetches today, so the
  server only sees what the developer last pulled.
- **Persist what doesn't belong in a commit:** lifecycle state, specs and drafts are the real
  gap. They can live in git too, under hidden refs (`refs/canvas/layers/<name>`). Those refs
  are pushed and fetched like branches but never checked out. The prototype below shows this
  works with today's code, and the existing `canvas diff` reads such refs unchanged.
- **Stop hand edits:** CI rejects any `.canvas/` file that is invalid or not canonical. Any
  other change shows up in the PR, so a reviewer sees it either way.

A hosted service is still worth building later for things git can't do: live comments,
presence, notifications, and a view across several repositories. It should be a read replica
that indexes git, not a second owner of the data.

So the answer is a hybrid, but not option C as written. It is **"A for the base, D for the
in-flight state, B-lite only as a derived index"**.

## Decision matrix

The score is 1 (poor) to 5 (good) for this project and a small team. A = status quo.
B = central cloud store owns the model. C = committed base plus a service for in-flight state.
D = everything in hidden refs, no server. E = local-first CRDT or op log with a relay.
**R** = the recommendation (A for the base, plus hidden refs for in-flight state).

| Criterion | A | B | C | D | E | R |
| --- | --- | --- | --- | --- | --- | --- |
| Offline use | 5: it is the repo | 2: a cache, so writes queue and reads go stale; conflict rules need building | 4: base offline, lifecycle reads stale | 5: refs are local objects | 5: by design | 5 |
| Sharing and freshness | 3: needs a push plus a fetch; nothing fetches today | 5: live | 4 | 3: same as A (push and fetch) | 4: needs a relay | 3, or 4 once the server fetches on its poll |
| See all remote branches | 3: `--include-remote` exists but is untested and needs a fetch | 5: via forge API or `ls-remote` | 4 | 4: `ls-remote 'refs/canvas/*'` lists every model in one round trip without fetching (11 ms locally) | 2: only branches that published to the log | 4 |
| Layer derivation | 5: falls out of `diff(base, branch)` by id | 3: the server must re-run `diff`, and branch rename, rebase and delete need stored state | 4 | 5: same `diff` over two refs; verified with `canvas diff` | 2: layers become log partitions with their own identity | 5 |
| Review story | 5: the PR shows per-element JSON diffs; CI can add a `canvas diff` summary | 2: the PR shows code only; review moves to a UI link with its own permissions | 4 | 2: GitHub shows nothing for custom refs; needs a CI comment | 1 | 5 |
| Same element changed by two devs | 4: a git conflict on that one file at merge; `compose()` already flags it earlier in the UI | 3: whatever the service builds (last write wins or compare-and-swap) | 4 | 4: push rejected as non-fast-forward, then `merge-tree` merges by element file; same-element edits conflict (verified) | 2: auto-merges into a model that may be invalid (an edge to a removed node); `merge()` would still have to report `issues` | 4 |
| Base follows main on merge | 5: merging the PR merges the model | 2: needs a webhook or poller to promote the branch model, and squash or rebase merges change SHAs | 5 | 2: needs a post-merge job with write access to advance `refs/canvas/heads/main` | 2 | 5 |
| Model in step with the code | 5: same commit; `canvas check` resolves refs at that commit | 1: keyed by name, so it drifts from history and has no defined answer for a past SHA | 4 | 3: needs a `Canvas-Describes:` trailer and re-anchoring after rebase (verified) | 1 | 5 |
| Hand-edit prevention and trust | 3: anyone can edit a file; CI canonical check plus review catches it | 4: only the API writes, but a service admin or compromised token can change anything, with no review | 3 | 3: not in the worktree, but rulesets don't cover custom refs, so anyone with write access can force-push them (unverified) | 2 | 4 |
| Auth, tenancy, secrets, hosting, cost | 5: none beyond the forge | 1: a new auth surface, per-repo tenancy, a forge token to list branches, hosting, backups | 2 | 5: the forge's own auth | 3: relay plus identity | 5 |
| Operational burden | 5 | 1 | 2 | 4: a prune job for orphans and a post-merge job | 2 | 4 |
| Failure modes | 5: no new ones | 2: service down, stale cache, a branch deleted or force-pushed behind its back, forks invisible | 3 | 4: orphan refs after a branch delete; stale anchor after rebase; forks keep their own refs | 2 | 4 |
| Migration | 5: none | 2: import every branch's `.canvas/`; history before the import is lost | 4 | 3: copy each branch's tree into a ref; old commits keep their `.canvas/` | 2 | 5: base unchanged; new refs only add state |
| Lock-in | 5 | 2: hosted API and schema | 3 | 5: plain git | 3 | 5 |
| LLM agent and CLI fit | 5: files plus `git`; curate already writes deterministically | 3: needs an API client and credentials in the agent sandbox | 4 | 4: plumbing, behind the CLI | 2 | 5 |
| Fit with the principles | 5: records stand alone (A16), one owner (A2) | 2: a second owner of architecture truth beside git (A2); CI needs network and secrets | 3: two owners for related data | 4: A2 kept (git owns), A17 via compare-and-swap; harder to audit in the UI | 2 | 5 |

Option D on notes: `git notes` doesn't fit. A note is keyed by one commit object, holds a blob
rather than a tree, and is carried across a rebase only by local `notes.rewriteRef` config. A
whole model per branch in notes would mean storing a tree id inside a blob. A plain ref
namespace is simpler. (This comes from git's design; I didn't prototype notes.)

## B under pressure

### Risks of B the proposal may not have weighed

- **Version skew between model and code.** In A, `.canvas/` at commit X describes the code at
  X, so `canvas check` and `canvas sync` can reason over history (sync walks commits since
  `synced_commit`). A store keyed by branch name has one "current" model per name, which leaves
  four questions open:
  - What was the model at the SHA a bug report names?
  - Which model goes with a revert?
  - What does a tag describe?
  - What is the model at a commit that never had a branch name of its own (a squash merge)?

  You end up storing `(branch, sha)` pairs and re-implementing ancestry checks against the forge
  API. That is git, rebuilt inside a database.
- **Force-push and rebase.** After a rebase the stored model's commit is no longer in the
  branch, and the service can't tell whether "same name" still means "same work". The prototype
  shows the same problem for D. There it can at least be detected locally with
  `merge-base --is-ancestor`, and recovered by `patch-id`, which matched across the rebase in the
  run. B must do this through the API or a webhook, with no working copy.
- **Who owns a branch's model when two devs push?** Branches already answer this: the remote
  rejects a non-fast-forward push and someone merges. A service needs its own
  optimistic-concurrency rules. `LayerStore::put` already has a version check, so this is
  buildable, but it duplicates what git gives for free. A dev who works offline and comes back
  hits it every time.
- **GitHub-only versus forge-agnostic.** "Show all branches" through the GitHub API ties the
  service to one forge's auth and rate limits. `git ls-remote` is forge-agnostic, but needs
  credentials that the service then has to hold, so secrets end up in a new place.
- **CI without network or credentials.** Today CI checks the model from the checkout alone. With
  B, every CI run needs the service up and a secret able to read the store. A PR from a fork
  can't hold that secret, so fork PRs can't be checked at all.
- **Losing "the PR shows the architectural diff".** This is the most valuable review signal
  canvas produces, and it would move to a separate UI that reviewers have to remember to open.
  The approval would also be recorded outside the repository.
- **Base follows main.** Something has to notice the merge and promote the branch's model into
  the base. With squash merges the branch's SHA never reaches main, so the promotion has to go
  by PR number or branch name. If the poller misses a merge, the base is silently wrong.
- **Deleted branches and forks.** A deleted branch leaves an orphan model until the service
  notices. Branches in a fork are invisible unless the service has access to every fork.

### What B genuinely solves that A does not

- **A teammate who hasn't pulled still sees new work.** This is real, but it is mostly a missing
  `git fetch`. A shared, always-on canvas server that fetches on its poll gives the same result
  from git.
- **State that doesn't belong in a code commit.** Lifecycle state, generated specs, review
  comments and presence. This is B's strongest point. Today lifecycle and specs live only in
  memory and are lost on restart. Lifecycle and specs fit hidden refs (D-style). Comments and
  presence are truly real-time and multi-user, and are the one part a service does best.
- **Cross-repository views.** One canvas across several repositories (for example the woofx3
  family). Git can't join repositories, but a read-only index over each repo's refs can.
- **Unpushed layers.** A draft only exists on one laptop. B helps only if drafting writes to the
  service, which is pushing under another name. A pushed `refs/canvas/drafts/<name>` gives the
  same result.
- **Merge conflicts on generated files.** Per-element files keep conflicts to the element both
  sides changed, which is a real conflict under every option. B hides it behind last-write-wins
  rather than removing it.
- **Hand edits can't happen.** True for files, but it moves the trust to the API and its
  admins, and removes review.

## Prototype: the model under hidden refs (option D)

Script: `hidden-ref-proto.sh` in this folder.

```sh
hidden-ref-proto.sh <work-dir> [path/to/canvas] [node-count]
```

It builds a bare "remote" and two clones in a throwaway directory. Everything is git 2.53 on this
machine, with a local bare repository standing in for the forge. Full output is in
`run-300.log`; the 2000-node timings are in `run-2000-timings.log`.

The layout used:

- `refs/canvas/heads/<branch>` holds one commit per model version. Its tree is `.canvas/...` at
  the root, so the existing `GitRefSource` and `canvas diff` read it as a normal revision. The
  commit carries two trailers, `Canvas-Branch:` and `Canvas-Describes: <code sha>`.
- Fetched copies land in `refs/canvas/remotes/origin/<branch>`, not under `refs/remotes/`. The
  watcher's `branches(include_remote)` lists everything under `refs/remotes`, so it would show
  canvas refs as branches named `canvas/...`.
- One extra fetch refspec turns it on:
  `git config --add remote.origin.fetch '+refs/canvas/heads/*:refs/canvas/remotes/origin/*'`.

Writing a model version without a worktree (the core of `canvas_commit` in the script):

```sh
find .canvas -type f | sort > paths                     # run in the model directory
sed "s|^|$model/|" paths | git hash-object -w --stdin-paths > oids
paste -d'\t' <(sed 's/^/100644 /' oids) paths | GIT_INDEX_FILE=$tmp git update-index --add --index-info
tree=$(GIT_INDEX_FILE=$tmp git write-tree)
commit=$(printf 'msg\n\nCanvas-Branch: b\nCanvas-Describes: <sha>\n' | git commit-tree "$tree" -p "$prev")
git update-ref refs/canvas/heads/b "$commit" "$prev"   # compare-and-swap on the old value
```

### Results

| Step | Result | 300 nodes | 2000 nodes |
| --- | --- | --- | --- |
| Build a model commit with plumbing only | worktree stays clean | 85 ms | 340 ms |
| Build a layer commit (3 element changes) | | 49 ms | 89 ms |
| Push code plus `refs/canvas/*` to the bare remote | accepted | 77 ms | 261 ms |
| `git clone` with the default refspec | **0** canvas refs: custom refs are not fetched by default | | |
| Fetch with the extra refspec | both models fetched | 29 ms | 40 ms |
| `git ls-remote origin 'refs/canvas/heads/*'` | lists every branch's model with no fetch | 11 ms | 12 ms |
| Existing `canvas diff refs/canvas/remotes/origin/main refs/canvas/remotes/origin/feat/x` | `1 added, 1 modified, 1 removed`, correct, **no code change needed** | 58 ms | 182 ms |
| Rebase `feat/x` onto new main and force-push the code | model ref untouched; `Canvas-Describes` is no longer an ancestor of the head (detected); `patch-id` matches old and new head | | |
| Re-anchor (new commit, same tree) | tree reused, no new blobs | 45 ms | 86 ms |
| `gc --prune=now` on the remote after the force-push | old code commit gone: a trailer does not pin rewritten history | | |
| Two devs write `refs/canvas/heads/main` | second push rejected `(fetch first)` | | |
| `git merge-tree --write-tree` of the two | merged with no worktree; both element edits kept | 10 ms | 14 ms |
| Both devs edit the same element | `CONFLICT (content)` on exactly that element file | | |
| Delete code branch `feat/x` on the remote | `refs/canvas/heads/feat/x` **stays** (orphan, found by comparing with `refs/heads`) | | |
| `git push origin --delete refs/canvas/heads/feat/x`, then `fetch --prune` | remote and local copies removed | | |
| Pack size on the remote | | 28 KiB | 166 KiB |

The trailer must not become a reference. If the model commit made the code commit a second
parent, the canvas ref would keep force-pushed-away commits alive forever. That includes a commit
someone rewrote to remove a leaked secret. The trailer avoids this, at the cost of needing
re-anchoring after a rebase.

### What hosted forges do with custom refs

Checked against primary sources:

- **Pushing a custom namespace works in git.** The git-push docs say any object can be pushed to
  a namespace outside `refs/{tags,heads}/*`, and a commit there gets fast-forward rules like a
  branch. Confirmed locally above. [git-push](https://git-scm.com/docs/git-push)
- **GitHub hides `refs/pull/`.** That namespace is read-only: a push fails with
  `deny updating a hidden ref`. The docs name no ban on other namespaces.
  [Checking out pull requests locally](https://docs.github.com/en/pull-requests/how-tos/review-pull-requests/checking-out-pull-requests-locally)
- **GitHub's REST refs API.** Listing with no ref returns every reference, "including notes and
  stashes", and "anything in the namespace is returned, not just heads and tags". Creating a ref
  needs a fully qualified name starting with `refs` with at least two slashes.
  [REST: Git references](https://docs.github.com/en/rest/git/refs)
- **GitHub limits.** 5,000 branches, push size enforced at 2 GB, a recommended 6 pushes per
  minute per repository, objects of 1 MB recommended and 100 MB enforced. Nothing is said about
  custom refs, so whether they count toward the branch ceiling is **unverified**.
  [Repository limits](https://docs.github.com/en/repositories/creating-and-managing-repositories/repository-limits)
- **GitHub rulesets** target "branches or tags", plus push rulesets that cover every push by file
  path and size. Nothing says branch-style protection applies to `refs/canvas/*`. **Assume it
  doesn't (unverified):** anyone with write access could force-push or delete layer refs.
  [About rulesets](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/about-rulesets)
- **GitHub Actions checkout** fetches "only a single commit … for the ref/SHA that triggered the
  workflow". A CI step needs `git fetch origin '+refs/canvas/*:refs/canvas/*'`, using the job
  token checkout already has. That is enough to read; pushing needs `contents: write`.
  [actions/checkout](https://github.com/actions/checkout)

**Unverified:**

- whether the GitHub web UI shows custom refs anywhere (I expect not);
- whether deleting a branch, or "automatically delete head branches", touches custom refs (git
  doesn't, but GitHub's server behaviour isn't documented);
- whether forks copy custom refs;
- whether GitHub garbage-collects or rate-limits many custom refs;
- GitLab and Gitea behaviour. GitLab's branches page says nothing on custom namespaces. GitLab is
  known to reserve some of its own (`refs/merge-requests`, `refs/keep-around`), but I didn't find
  a primary source for that.

## Recommendation

1. **Keep the base committed.** `.canvas/` on main stays in git, atomic with the code. No
   migration.
   - Stop hand edits in CI: `canvas check` plus a canonical round-trip check that fails when a
     file doesn't reload and write back byte-identical. Confirm whether `check` already does
     this; add it if not.
   - Optionally mark `.canvas/**` with a `.gitattributes` merge driver later. Per-element files
     already keep conflicts small.
2. **Make the PR show the architecture.** Add a CI job that posts `canvas diff origin/main HEAD`
   on the PR. Reviewers then get the summary as well as the raw JSON, and a canvas UI link is an
   extra, not a replacement.
3. **See every remote branch.** Teach the repo source to fetch.
   - `GitRepo` gets a `fetch(prune)` call.
   - `RepoWatcher::refresh` runs it on its own interval (a `RepoConfig` tunable, with a timeout).
   - Test `--include-remote` end to end, including a local and remote branch of the same name
     (the watcher skips the remote one) and a branch deleted upstream.

   This is the cheapest fix for "a teammate who hasn't pulled", and it needs no new storage.
4. **Persist in-flight state in hidden refs.** Implement `GitLayerStore: LayerStore` over
   `refs/canvas/layers/<name>`. Each layer is a commit whose tree holds a `record.json` (state,
   versions, timestamps from the injected clock) and `spec.md`.
   - `put` maps to `update-ref <ref> <new> <old>`, the compare-and-swap that `StaleVersion`
     already describes.
   - Sharing is one push and fetch refspec, which `canvas init` can configure.
   - Drafts not yet on a branch go in `refs/canvas/drafts/<name>`.
   - Orphan refs whose branch is gone are pruned at refresh.
   - The layer's model itself still comes from its branch's `.canvas/`. Only the metadata lives
     in the hidden ref, so there is nothing to re-anchor on rebase.
5. **Later, only if wanted:** a hosted read-only index that mirrors the repo's refs by fetch.
   Use it for cross-repo views, comments, presence and notifications. It owns only comments and
   presence (A2). Everything architectural it derives from git and can rebuild from scratch.

What changes in the existing code:

- `canvas-core`: nothing.
- `ModelSource` and `GitRefSource`: nothing. They already read any rev, including hidden refs
  (verified).
- `canvas-app`:
  - `repo.rs` gains fetch, `ls-remote`, and listing and writing of `refs/canvas/*`.
  - `store.rs` gains `GitLayerStore`.
  - `watcher.rs` fetches, prunes orphans, and keeps canvas refs out of the branch listing.
- `canvas-cli`:
  - `check` gets a CI mode (canonical check).
  - `init` adds the refspec.
  - `diff` gets a PR-comment output.
- `canvas-server`: a fetch-interval flag and a choice of persistent layer store.
- `canvas-mcp`: no API change; lifecycle calls simply survive a restart.

If the team insists on a gitignored `.canvas/`, pick D-full over B. Put the base in
`refs/canvas/heads/main`, run a post-merge job to promote branch models, and post a CI comment for
review. It is plain git, offline, forge-agnostic and needs no server. The cost is the
re-anchoring and the merge job measured above.

### Where I push back on the wording

- **"Central datastore in the cloud"** treats storage as the problem. The real gaps are that
  nothing fetches and lifecycle state isn't persisted. Neither needs a new owner of the data.
- **"`.canvas` can be gitignored"** gives up the one property no other option matches: the model
  and the code it describes are reviewed, merged and reverted together.
- **"Never hand edited"** is better stated as "never invalid, never non-canonical, always
  reviewed". A valid, canonical edit made in an editor can't be told apart from one made by the
  tool, and doesn't need to be.

### The smallest experiments to settle what's left

- **GitHub's handling of custom refs.** Push `refs/canvas/heads/main` to a throwaway private
  GitHub repository. Then:
  1. delete a branch with auto-delete enabled;
  2. try a ruleset on `refs/canvas/*`;
  3. fork it;
  4. read the refs from a fork PR's Actions job with the default token.

  That settles the four unverified forge items in about 15 minutes. I didn't do it because it
  creates something on a real account.
- **Whether a server is needed at all.** Run the canvas server with `--include-remote` plus a
  scripted `git fetch` loop on a shared machine for a week. If nobody misses live comments or
  presence, no service is needed.
