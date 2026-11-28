# Object-store backend: wire protocol

Status: designed, not built. No backend speaks this protocol yet. It is written down so that a
backend over an HTTP object store (S3-compatible storage, a plain HTTP service) can be added by
implementing the store interfaces and passing the conformance suite below, without touching the CLI
or the sync logic. Everything here is the contract such a backend implements; the behaviour the
rest of canvas expects from any remote is in [stores.md](stores.md).

The protocol needs only four things from the server: put and get an object by key, create an object
only if the key is free, replace an object only if it still has the version the caller saw, and list
keys under a prefix. It needs no server code of canvas's own.

## Object layout

All keys are under one prefix chosen by the store's location (for example
`https://models.example.com/team-a/`). `<branch>` is a branch name with `%` written `%25` and `/`
written `%2F`; `<layer>` is a layer name encoded the same way.

```text
objects/<sha256>                          one model file, named by the hex SHA-256 of its bytes
states/<branch>.json                      the current state of a branch's model: the pointer writes compare against
states/<branch>/<lineage>-<serial>.json   one immutable state per saved version: the history a merge reads its base from
locks/<branch>.json                       the lock on a branch, when one is held
layers/<layer>/v<n>/record.json           one immutable version of a layer record
```

### Objects

An object is the exact bytes of one file of the model (`.canvas/nodes/api.json`, `.canvas/guide.md`,
and so on), keyed by its SHA-256. Objects are immutable and content-addressed, so:

- A writer uploads every object a state names before it writes the state, and uploading an object
  that already exists is a no-op (create with `If-None-Match: *`; a `412` means it is already there
  and is success).
- A reader verifies that the bytes it received hash to the key it asked for, and treats a mismatch
  as a corrupt store.
- Objects are never overwritten and never deleted by a push. Garbage collection of objects no state
  names is a maintenance task of the store's operator.

### State file

`states/<branch>.json` is canonical JSON: keys sorted at every level, two-space indent, one trailing
newline.

```json
{
  "describes": {
    "commit": "<40 or 64 lowercase hex digits>",
    "project": "<project identity>"
  },
  "files": {
    ".canvas/canvas.json": "<sha256>",
    ".canvas/guide.md": "<sha256>",
    ".canvas/nodes/api.json": "<sha256>"
  },
  "lineage": "<32 lowercase hex digits>",
  "schema": "canvas.store-state",
  "serial": 7,
  "version": 1
}
```

| Field | Rule |
| --- | --- |
| `schema` | exactly `canvas.store-state` |
| `version` | exactly `1`; a client refuses a state with another version |
| `lineage` | 32 lowercase hex digits, the same for every version of a branch's model |
| `serial` | an integer from 1, one above the previous state's serial for an ordinary save, and above both sides' for a merge |
| `describes` | `{commit, project}` or `null`: the project commit the model describes and the project's identity |
| `files` | path to SHA-256 of the file's bytes. Every key is a safe `.canvas/...` path with `/` separators, and the set must load as a model |

Clients treat the state as untrusted, like any stored model: they refuse unknown keys, a model over
the file, size or depth limits, a path that is not a plain `.canvas/` path, and an object that does
not hash to its name, before anything is written locally.

### State history

`states/<branch>.json` is a pointer: it always holds the same bytes as the newest history object. Each
save also writes `states/<branch>/<lineage>-<serial>.json` (the same state, immutable), so an older
version of the model stays readable and a merge can find the version two sides last agreed on
(`read_remote_at`). The lineage in the key keeps a model deleted and created again from ever
colliding with the history of the one before it.

A push writes in this order: upload the objects the state names; create the history object with
`If-None-Match: *`; then replace the pointer with `If-Match` (or create it with `If-None-Match: *`). A
`412` on the history object means another writer took that serial: the push is stale. A `412` on the
pointer is a stale push too, and the history object it leaves behind is harmless. History objects
are not deleted by a push or a delete; the operator's garbage collection may remove old ones, and a
merge whose base is gone treats every element only one side has as a conflict.

The **revision** the sync logic calls a model's version is `<serial>-<etag>`: the state's own serial
and the ETag the server returned for the pointer, joined by the client. The serial in front means
two versions of one lineage never share a revision, whatever a server does with ETags, and a model
deleted and created again starts a new lineage, so its revisions differ from the old ones' too.
The sync logic never interprets a revision; `read_remote_at` splits it to find the history object.

## Compare-and-swap

Writes to `states/<branch>.json` are conditional, which is what makes a push safe without a server
that understands canvas:

- **Create** (the branch has no state): `PUT` with `If-None-Match: *`.
- **Replace**: `PUT` with `If-Match: <ETag>` where the ETag is the one the client's last read (the
  last pull or push) returned.
- **Delete** (a pushed deletion): `DELETE` with `If-Match: <ETag>`.

Reads (`GET`) return the ETag. A server that cannot honour `If-Match` and `If-None-Match` on writes
cannot back this protocol, and a client that finds the header ignored (a write succeeds against a
stale ETag in the conformance test) refuses the store.

## Locks

An object store has no atomic multi-object update, and a pull or push touches more than one key, so
this backend uses explicit locks (`LockMode::Explicit`), one per branch.

`locks/<branch>.json`:

```json
{
  "created_ms": 1700000000000,
  "expires_ms": 1700000300000,
  "id": "<32 lowercase hex digits>",
  "operation": "push",
  "owner": "<who took it>"
}
```

| Field | Meaning |
| --- | --- |
| `id` | drawn by the holder when it takes the lock; what `canvas status` prints and `canvas force-unlock` takes |
| `owner` | the login name of the holder; untrusted text on a shared store, escaped before it is shown |
| `operation` | `pull` or `push` |
| `created_ms`, `expires_ms` | milliseconds since the Unix epoch on the holder's clock; the lifetime defaults to five minutes |

The lock's version (`LockVersion`, what a release or a takeover must still find) is the ETag the
server returns from the `PUT` that took the lock or from a `GET` of it. It is never a field of the
body, so it cannot disagree with the object the server holds.

- **Take**: `PUT` with `If-None-Match: *`. A `412` means the lock exists: the client reads it, and
  if it has not expired fails with "locked" (naming the owner and the time left).
- **Take over an expired lock**: `PUT` with `If-Match: <ETag of the expired lock that was read>`. Two
  clients that both saw it expire cannot both win, because only the first `If-Match` still matches.
- **Release**: `DELETE` with `If-Match: <ETag of the lock this client took>`. Releasing a lock that is
  gone, or that expired and was taken over by someone else (the ETag no longer matches), succeeds and
  touches nothing.
- **Force-unlock** `<id>`: reads the lock, checks its `id`, and deletes it with `If-Match`. An `id`
  that no lock holds is the error "no lock with id ... is held".
- A lock is held for the length of one pull or push and is released afterwards, also when the work
  failed. The lock is advisory beyond that: correctness of the model comes from the conditional state
  write, never from the lock alone.

## Layer records

A layer record is stored as immutable version directories: `layers/<layer>/v<n>/record.json`. The
body is the record, canonical JSON, with its spec (when it has one) referenced by hash instead of
embedded:

```json
{
  "removed": false,
  "spec": "<sha256 of the spec's bytes, or null>",
  "...": "the record's other fields"
}
```

The other fields, including `version` 1 or 2 and the optional `description` and `annotations` of a
narrated record, are described under [Layer records](stores.md#layer-records) in the stores guide.

The spec is an ordinary object, `objects/<sha256>`, uploaded first and idempotently, so writing a
record is one conditional write: a writer based on version `n` creates `v<n+1>/record.json` with
`If-None-Match: *`. A `412` means another writer won, and the loser sees the stale-record error. A
reader lists `layers/<layer>/` and takes the highest version that has a `record.json`.

**Removal** is a version too: a record that was removed gets a new version with `"removed": true`
and no spec, and readers treat a highest version that says so as no record. This is the tombstone:
a client that last matched version `n` does not send its older copy back over a remote that has
moved to the tombstone `n+1`, and one that never saw `n+1` finds out on the next fetch. Creating the
record again writes a version above the tombstone. Versions and the objects they reference are
never deleted by a client; clearing old ones is the operator's maintenance.

Records are not read or written on the model's compare-and-swap path: they travel with a push and
arrive with a pull, and a record that both sides advanced is merged by the client, as with git stores.

## Mapping to the remote-state interface

What a client does for each operation of `RemoteState` (see `canvas-app/src/store/remote.rs`):

| Operation | On the wire |
| --- | --- |
| `fetch` | `LIST states/` and `GET` the pointer of every branch whose ETag changed, then `GET` the objects of a changed state that the local cache lacks. Everything lands in a **local fetched cache**, which is what makes `read_remote` work offline. Layer records are fetched the same way (`LIST layers/`, newest version of each) and a fetch also notices a deleted pointer. |
| `read_remote` | none: reads the fetched cache. |
| `remote_branches` | none: the branches whose pointer the last fetch saw. `LIST states/` is how a fetch learns them. |
| `read_remote_at` | `GET states/<branch>/<lineage>-<serial>.json` for the serial in the revision, then its objects. `None` when the history object is gone. |
| `adopt` | none: local only. Makes the local model the very version `read_remote` sees (its files from the cache, its revision, its serial), if the local model is still at the revision the caller expected. A local change in between is a stale model, not an HTTP answer. |
| `push` | the ordered writes of [State history](#state-history). |
| `push_delete` | `DELETE states/<branch>.json` with `If-Match`; the history stays. |
| `working_state`, `set_working_state` | none: the local bookkeeping (pulled revision, content and serial, open conflicts, tombstone) is never uploaded. |
| `push_records` | for each record that is new or ahead of what was fetched, create its next version. Sends nothing, and makes no request, when no record is ahead. |
| `advance_records` | brings each local record level with a fetched one that is ahead of it, and merges a record both advanced (see [Layer records](#layer-records)): the merged record is written as the next version above both, as one conditional write with `If-None-Match: *` like any record write. A `412` means another writer won; the record is skipped and the next fetch retries. |
| `record_standing` | none: the local records that are ahead, behind or both advanced, from the local bookkeeping and the fetched cache. |
| `acquire`, `release`, `current_lock`, `force_unlock` | the lock operations under [Locks](#locks). |

A record is **ahead** when its local version has no counterpart on the remote, **behind** when the
fetched version is above the local one, and **both advanced** when the local record changed since
the version the client last matched and the remote has a newer version too. A client keeps, per
record, the version it last matched. A record both advanced is merged from that version, which is the
base: the version directories are the history, so the client reads `v<matched>/record.json` as the
common ancestor and the two newer versions as the sides. The merge is the one git stores do. A record
that cannot be merged (a lifecycle state changed on both sides, a removed record, an unreadable
version) is left alone on both sides and named in the output with the reason.

## Errors

A client maps what the server answers to errors the sync logic already understands:

| Answer | Meaning | Reported as |
| --- | --- | --- |
| `412` on a state write | the state is not what the client expected | a stale push: the remote moved, pull first |
| `412` on a lock create | the lock exists | the branch is locked until `expires_ms` |
| `404` on a state read | the branch has no stored model | no stored model |
| `404` on an object a state names | the store is damaged | an unusable store, naming the key |
| `401`, `403` | the credentials are missing or refused | an authentication error that names the store and the status, never a header, a token or the URL's userinfo |
| `409` | the model changed under the request (a server that reports a conflicting write this way) | a stale model |
| `5xx`, timeouts, connection failures | the server is unavailable | an unavailable error, retried (below) |
| any other `4xx` | the request is refused | an error carrying the status and nothing from the request |

Only the failures that say nothing about the stored data are retried: `5xx`, connection failures and
timeouts, with exponential backoff capped at a maximum (it stays at the cap), with jitter, reset on
success, and a bounded number of attempts. Every request has a deadline set on the HTTP client
itself. A `412` is never retried: it is an answer.

A client that gives up reports the operation it was doing and that the store is unreachable. Local
state (the local copy, the pulled revision, open conflicts) is untouched by a failed request, so the
same command can be run again.

## Credentials

- Credentials come from the environment of the process, from a credential helper, or from the OS
  keychain: never from the store spec, `canvas.toml` or `stores.toml`. A spec with a password in the
  URL is refused, as for every backend.
- A credential is sent only in a request header over `https`. A plain `http` store is refused except
  for a loopback address used for tests.
- A credential is never written to disk by canvas, to a log, to an error message or to a lock or
  state object. Errors that carry a URL carry it without userinfo and without a query string.
- A settings screen that lets a user supply a credential can write it to the keychain but never reads
  it back; it shows only that one is set.

## Conformance

A backend is correct when it passes the same suites as the shipped ones. They live in
`canvas-app/tests` and each runs over a table of backends, so adding a backend is adding a row, not
writing tests around it: a row in `backends()` of `store_conformance.rs`, and a `WorldKind` variant
in `common/remote_rig.rs` (with its arm in `World::peer`, its entry in `WorldKind::ALL` and its
answers for `explicit_locks` and `is_git`) for the remote suites.

- `store_conformance.rs`: the `ModelStore` contract, run over every row of `backends()`. A row names
  the backend, a constructor and its capability flags:

  | Flag | A backend sets it when it |
  | --- | --- |
  | `multi_branch` | keeps a model per branch, not only the checked-out one |
  | `keeps_meta` | stores the lineage, serial and described commit it was given |
  | `keeps_history` | still serves the previous version by `ModelAt::Revision` after a write |
  | `git_content` | names content by its git tree, so its content ids differ from the file-map hash |

  The suite covers the round trip, a missing model, writes that change nothing, stale and
  already-existing writes (nothing changes), revisions that are never reused after a delete, two
  writers racing with one winner, models refused before being stored, and reads that stop at the
  size limits. An object-store backend sets `multi_branch` and `keeps_meta`, and sets `keeps_history`
  only if it keeps old states.
- `sync_remotes.rs`: one table of remote semantics, run over each `WorldKind` (the in-memory remote
  and both git remotes): pulling and fast-forwarding, merges and conflicts, stale and raced pushes,
  lineage mismatch, every status state, deletions and tombstones, lock contention, expiry, takeover
  and force-unlock, layer records on both sides, and a pruned merge base. A kind says whether its
  remote has explicit locks (`explicit_locks`) and whether it shares records and refuses clashing
  branch names (`is_git`). An object-store world has explicit locks and is not git. Its remote may
  prune history: when the base of a merge is gone, every element only one side has is reported as a
  conflict, which is the case the suite pins down.
- `layer_store_contract.rs`: what every layer store that outlives the process promises, run over each
  of them.
- `common/fake_store.rs`: `FakeStore` and `FakeRemote`, the in-memory implementation with explicit
  locks that the suites use as the reference for a remote that is not git. It is the model for an
  implementation of this protocol.
- `store_git.rs`, `store_git_remote.rs` and `git_store.rs` test what is specific to git and are not
  part of the suite a new backend must pass.

On top of the suites, an object-store backend needs tests for its own wire behaviour against a real
HTTP server on a local port (never the network): a write with a stale `If-Match` is refused with
`412`, a server that ignores the condition is detected, an object that does not hash to its key is
refused, and every row of the error table maps as written.
