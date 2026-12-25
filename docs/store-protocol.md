# Object-store backend: wire protocol

Status: built. The backend id is `object-store`; its code is `cel-app/src/store/bucket/`. It talks
to any S3-compatible service through the `object_store` crate (version pinned exactly, because the
client reads a status out of that crate's error text). This page is the contract the backend
implements and a later backend over another HTTP object store would implement too; the behaviour
the rest of cel expects from any remote is in [stores.md](stores.md), and a setup walkthrough for
users is in [where-the-model-lives.md](where-the-model-lives.md).

The protocol needs only four things from the server: put and get an object by key, create an object
only if the key is free (`If-None-Match: *`), replace an object only if it still has the ETag the
caller saw (`If-Match`), and list keys under a prefix. It needs no server code of cel's own.

## The spec

```text
object-store:s3://<bucket>[/<prefix>][?<key>=<value>[&<key>=<value>]...]
```

| Query key | Values | Meaning |
| --- | --- | --- |
| `endpoint` | `https://host[:port]`, or `http://host[:port]` for a loopback host with `allow_http=true` | the service address, for a service that is not AWS. No userinfo, path, query or fragment. |
| `region` | 1 to 64 of `a-z`, `0-9`, `-` | the signing region. Default: `AWS_REGION`, else the profile's `region`, else `AWS_DEFAULT_REGION`, else `us-east-1`. R2 wants `auto`. |
| `path_style` | `true`, `false` | address the bucket in the path (`host/bucket/key`) instead of the host (`bucket.host/key`). Default `false`. |
| `allow_http` | `true`, `false` | permit a plain-HTTP `endpoint`. Only valid with a loopback endpoint (`localhost`, `127.0.0.0/8`, `[::1]`); with any other host the spec is refused whatever the scheme. |
| `credentials` | `env`, `instance` | pin the credential source (see [Credentials](#credentials)). Default: the environment, then a profile. |
| `profile` | 1 to 64 of `A-Za-z0-9._-` | pin an AWS shared-config profile. Cannot be combined with `credentials`. |

A key given twice, an unknown key, and an item that is not `key=value` are refused. The parser
(`cel-app/src/store/bucket/spec.rs`) is pure; it reads no environment.

- **Bucket**: 3 to 63 of `a-z`, `0-9`, `.`, `-`, starting and ending with a letter or digit, no `..`,
  not shaped like an IPv4 address, not starting with `xn--`, not ending with `-s3alias`. A bucket
  name with a `.` needs `path_style=true`, because a virtual-hosted certificate would not match it.
- **Prefix**: at most 512 bytes; `/`-separated segments of `A-Za-z0-9._-`, none empty, `.` or `..`.
  A trailing `/` is dropped. Every key below is under the prefix.
- **Endpoint from the environment**: when the spec has no `endpoint`, `AWS_ENDPOINT_URL` is used and
  checked by the same rules (including `allow_http` from the spec). An endpoint that is an IP
  address needs `path_style=true`, since a host name cannot be put in front of it.
- **What is shown**: errors and logs name the store `s3://<bucket>/<prefix>`; the query is never
  echoed. `cel backend show` and the badges show the location without its query.

## Object layout

All keys are under the prefix of the spec. `<branch>` is a branch name with `%` written `%25` and
`/` written `%2F`; `<layer>` is a layer name encoded the same way.

```text
objects/<sha256>                                           one model file or layer spec, named by the hex SHA-256 of its bytes
states/<branch>.json                                       the pointer: the current state of a branch's model, or a deletion marker
states/<branch>/<lineage>-<serial>.json                    one immutable state per saved version: the history a merge reads its base from
locks/<branch>.json                                        the lock on a branch
records/<kind>/<layer>/v<20 digits>/record.json            one immutable version of a layer record
plans/<name>.json                                          a plan, or the mark of its removal
plans/releases/<name>.json                                 a release, or the mark of its removal
probe/<token>                                              scratch object of the conditions probe, removed right after when the policy allows
```

`<kind>` in a record key is `layers` for a branch layer's record and `drafts` for a draft's.

### Objects

An object is the exact bytes of one file of the model (`.cel/nodes/api.json`, `.cel/guide.md`, and
so on) or of a layer spec, keyed by its SHA-256. Objects are immutable and content-addressed, so:

- A writer uploads every object a state names that the last seen pointer did not already name before
  it writes the pointer. Uploading an object that exists is a no-op: a create that finds the key
  taken is success, since the name is the hash.
- A reader verifies that the bytes it received hash to the key it asked for, and treats a mismatch
  as a corrupt store. The local cache verifies on write and on read, and repairs a damaged copy
  from the bucket.
- An object is never overwritten, and is deleted only as the spec of a collected draft (see Garbage collection). Collection of objects no state
  names is a maintenance task of the store's operator.
- A read refuses an object larger than `max_object_bytes` (`ObjectTooLarge`), before the body is
  read when `Content-Length` says so, and otherwise as soon as the bytes received pass the limit.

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
    ".cel/cel.json": "<sha256>",
    ".cel/guide.md": "<sha256>",
    ".cel/nodes/api.json": "<sha256>"
  },
  "lineage": "<32 lowercase hex digits>",
  "schema": "cel.store-state",
  "serial": 7,
  "version": 1
}
```

| Field | Rule |
| --- | --- |
| `schema` | exactly `cel.store-state` |
| `version` | `1`, or `2` when `describes` is a list; a client refuses a state with another version |
| `lineage` | 32 lowercase hex digits, the same for every version of a branch's model |
| `serial` | an integer from 1, one above the previous state's serial for an ordinary save, and above both sides' for a merge |
| `describes` | `{commit, project}` or `null`: the project commit the model describes and the project's identity. For a model of several repositories a list of two or more, sorted by `project` with each once |
| `files` | path to SHA-256 of the file's bytes. Every key is a safe `.cel/...` path with `/` separators, and the set must load as a model |

Clients treat the state as untrusted, like any stored model: they refuse unknown keys, a model over
the file, size or depth limits, a path that is not a plain `.cel/` path, a digest that is not 64
lowercase hex digits, and an object that does not hash to its name, before anything is written
locally. A refused object is `CorruptStore`; the reason names what was wrong, never the stored text.

### Deletion marker

A branch's model is never deleted with a `DELETE`. `cel push` of a deletion replaces the pointer,
under `If-Match`, with a marker:

```json
{
  "deleted": true,
  "lineage": "<lineage of the deleted model>",
  "schema": "cel.store-state",
  "serial": 8,
  "version": 1
}
```

The marker has the deleted model's lineage and one serial above it. No history object is written
for it, and the history of the deleted versions stays. A fetch that finds a marker treats the branch
as having no model (it is not listed by `remote_branches`). A model created again over a marker
replaces the marker with `If-Match`, and the push is refused as stale when it has the marker's
lineage and a serial below the marker's; any other lineage, or a serial equal to or above the
marker's, is accepted. Equal is allowed because a model edited while a teammate deleted it is one
serial past the common version, exactly like the marker.

Because of the marker, and because a pointer only moves forward, a client can tell that the bucket
lost a model it had pulled: the pointer is missing, or has the same lineage and a lower serial. It
then forgets the version it pulled, so the local model counts as never sent: it is pushed again, or
merged without a base when another client put an older version back first.

### State history

`states/<branch>.json` is the pointer: while the branch has a model it holds the same bytes as the
newest history object. Each save also writes `states/<branch>/<lineage>-<serial>.json` (the same
state, immutable), so an older version of the model stays readable and a merge can find the version
two sides last agreed on (`read_remote_at`). The lineage in the key keeps a model deleted and
created again from ever colliding with the history of the one before it.

**Push order.** A push writes in this order:

1. upload the objects the state names that the pointer last seen did not;
2. replace the pointer with `If-Match: <ETag last seen>`, or create it with `If-None-Match: *`
   when the branch has no pointer, or replace the deletion marker with `If-Match`;
3. create the history object with `If-None-Match: *`;
4. send the layer records that are ahead (see [Layer records](#layer-records)).

The pointer is the only compare-and-swap. A push that dies after step 1 leaves objects nobody
names, which is harmless. A `412` (or `409`) on the pointer is a stale push, unless the pointer
holds exactly the bytes this push wrote, which is the push having landed in an earlier interrupted
attempt. A push is also refused as stale, before any write of the pointer, when it would not move the
branch forward: the pointer last seen has another lineage or a serial not below the new one, or the
marker rule above applies.

The history object only serves as a merge base, so once the pointer has landed the push has
succeeded. A history object that cannot be written, or whose key already holds other bytes (the
bucket was edited by hand), is a **warning** on the push receipt, and the cache is updated to what
the push wrote. A lost history object costs only a merge base: `read_remote_at` returns `None`, and
a merge without a base treats every element only one side has as a conflict. History objects are
not deleted by cel; an operator's cleanup may remove old ones.

### Revision

The **revision** the sync logic calls a model's version is `<serial>-<16 hex digits>`: the state's
serial, and the xxh3-64 hash of the pointer's ETag as the server sent it (quotes included). The
ETag itself has characters a revision refuses and stays in the local cache, with the pointer's
bytes. The serial in front means two versions of one lineage never share a revision whatever a
server does with ETags (some servers give two writes of the same bytes the same ETag), and a model
deleted and created again starts a new lineage, so its revisions differ from the old ones' too.

The sync logic never interprets a revision; `read_remote_at` splits it to find the history object. It
returns `None` when the cached pointer has that serial under another ETag (an earlier write of the
same serial, not this model), when the history object is gone, or when an object it names is gone.

## Compare-and-swap

Writes are conditional, which is what makes a push safe without a server that understands cel:

- **Create**: `PUT` with `If-None-Match: *`.
- **Replace**: `PUT` with `If-Match: <ETag>` where the ETag is the one the client last read.

There is no conditional `DELETE` in the client library, so the backend never deletes except for the
probe's scratch object and the garbage collection of abandoned drafts (see
[Garbage collection](#garbage-collection)). Reads (`GET`, `LIST`) return the ETag.

### Conditions probe

A server that ignores `If-None-Match` or `If-Match` would let two writers both win. Before its
first write, once per client, the client probes the server on `probe/<token>` (a fresh token each
time), with six requests:

1. create the key (must succeed);
2. create it again with other bytes (must be refused);
3. replace it with `If-Match` on an ETag it does not have (must be refused);
4. read it back (must still have the ETag of step 1);
5. replace it with `If-Match` on its real ETag (must succeed);
6. delete it (best effort, see below).

Any other outcome is `ConditionsIgnored` and nothing is written. A server that answers `501` or
"not supported" to a conditional write is the same error. The `DELETE` is optional: a bucket policy
may allow it on `probe/*`, and when it is refused (`401`/`403`) the probe still passes, because the
conditions were honoured, and the scratch object stays. Without the delete one small `probe/` object
is left per client process that writes. Any other failure of the delete (an unavailable server) fails
the probe, and so the first write.
Reads, listings and local commands never probe.

### Lost answers

A write whose answer was lost (the request landed, the reply timed out) comes back from its retry as
"exists" or "precondition failed". After any retried try the client reads the key back, and an object
holding exactly the bytes it wrote counts as its own write. That is safe because every key it writes
holds content that names its writer: objects are content-addressed, and states and locks carry a
lineage and serial or a lock id.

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
  "owner": "<who took it>",
  "released": false
}
```

| Field | Meaning |
| --- | --- |
| `id` | drawn by the holder when it takes the lock; what `cel status` prints and `cel force-unlock` takes |
| `owner` | the login name of the holder, at most 256 bytes; untrusted text on a shared store, escaped before it is shown |
| `operation` | `pull` or `push` |
| `created_ms`, `expires_ms` | milliseconds since the Unix epoch on the holder's clock; the lifetime is `StoreConfig::lock_ttl`, default five minutes. A lock that expires before it was created is refused as corrupt. |
| `released` | `true` once the holder (or `force-unlock`) let go. A released lock stays in the bucket and counts as no lock. |

The lock's version (`LockVersion`, what a release or a takeover must still find) is derived from the
ETag the server returns for the lock object. It is never a field of the body, so it cannot disagree
with the object the server holds.

Nothing deletes a lock: letting go is a write.

- **Take**: `PUT` with `If-None-Match: *`. If the key exists, the client reads it. Its own bytes mean
  the request already landed. A lock that is not released and has not expired fails with "locked"
  (naming the owner and the time left). A released or expired lock is taken over with `PUT` and
  `If-Match: <ETag read>`, so two clients that both saw it free cannot both win; the loser reads again.
  The client tries `StoreConfig::lock_attempts` times (default 3) before it gives up.
- **Release**: reads the lock; if its version is still the one this client took and it is not
  released, `PUT` the same body with `released: true` under `If-Match`. A lock that is gone, was taken
  over, or changed under the write is left alone and the release succeeds.
- **Force-unlock** `<id>`: lists `locks/`, reads each lock, and writes the unreleased one with that
  `id` back as released under `If-Match`. An `id` that no live lock holds is the error "no lock with
  id ... is held".
- A lock is held for the length of one pull or push and released afterwards, also when the work
  failed. The lock is advisory beyond that: correctness of the model comes from the conditional
  pointer write, never from the lock alone. A pull takes the lock too, so a credential that can only
  read cannot pull.

## Layer records

A layer record is stored as immutable version directories:
`records/<kind>/<layer>/v<n>/record.json`, with `<n>` zero-padded to exactly 20 digits
(`v00000000000000000003`), so the lexical order of the keys is the numeric order of the versions. A
key with another width is not a record. The body is canonical JSON:

```json
{
  "record": { "...": "the layer record, as cel.layer-record JSON" },
  "removed": false,
  "schema": "cel.store-record",
  "spec": "<sha256 of the spec's bytes, or null>",
  "version": 1
}
```

`record` is the record as the local layer store writes it (including the optional `description` and
`annotations` of a narrated record, see [Layer records](stores.md#layer-records)), with its local
version counter replaced by `0`: the counter means nothing to another store. `spec` names an
ordinary object, `objects/<sha256>`, uploaded first and idempotently. A removal has `"removed": true`,
`"record": null` and no spec; any other combination is refused.

A writer based on the highest version `n` it saw creates `v<n+1>/record.json` with
`If-None-Match: *`. A write that finds the key taken, holding other bytes, lost the race: the record is
skipped with a warning and merged after the next fetch. A reader takes the highest version of each
record and ignores the older ones.

Semantics worth knowing:

- **Independent counters.** The bucket's version numbers and the local layer store's are unrelated.
  What ties a local record to the bucket is its **mark** in the local working copy: the bucket
  version it last matched, the local version it had then, and the text of that bucket version. The
  local record is *ahead* when it changed since the mark and the bucket's highest version is still
  the marked one, *behind* in the opposite case, and *diverged* when both moved.
- **Merge base.** The marked bucket text is the common ancestor of a merge. The merge is the one
  git stores do (see [Layer records on pull and push](stores.md#layer-records-on-pull-and-push)).
  A record that cannot be merged is left alone on both sides and named with the reason.
- **Merged records are sent on the next push.** `advance_records` never writes to the bucket. A
  merged record is written locally, ahead of the bucket, and the next push sends it as the version
  above the highest the bucket or the mark has seen, so versions never go backwards, even if the
  bucket lost the record.
- **Absence is not removal.** A record that vanishes from the bucket's listing (an operator's prune,
  a lifecycle expiry) is kept locally: the fetch drops its fetched copy and marks it ahead, and the
  next push sends it again above the version the mark remembers. Removal travels only as a
  tombstone, which a teammate removing a draft sends.
- **Remote-only drafts are materialised.** A draft that only the bucket has is written into the local
  layer store by `advance_records` and reported as advanced, so reads never touch the bucket. A branch
  layer's record that only the bucket has stays in the fetched cache and seeds a branch layer started
  from it (`LayerStore::seed_from_remote`); it is not a layer of this store.
- **Branch-layer removals are not sent.** Only a draft's removal becomes a tombstone version. A branch
  layer's record is retired locally by the watcher when its branch goes away, which is one
  developer's housekeeping and not a decision about the teammates' copies, and the bucket's copy
  seeds any branch layer later started from it. This differs from the git stores, which send both.
- **Isolation.** One record that cannot be fetched, decoded or sent never stops the others: a fetch
  keeps the copy it held and reports the record (`records_unfetched`), a
  version that is not a record or is too large is kept as a refusal that reads as unreadable, and a
  send failure is a warning.
- **Deletion only by garbage collection.** A client deletes the versions and spec objects of abandoned drafts, and nothing else.

## Plans and releases

A plan is one object, `plans/<name>.json`, and a release is `plans/releases/<name>.json`. Unlike a
layer record it is replaced in place: a plan changes with every chat line, so a version per change
would grow without end.

```json
{
  "document": { "...": "the plan or release" },
  "removed": false,
  "schema": "cel.store-plan",
  "version": 1
}
```

A removal has `"removed": true` and `"document": null`; any other combination is refused, and so is a
document whose own name is not the key's. The first write is `If-None-Match: *`; every later one is
`If-Match` with the ETag the last fetch saw, so a change the writer has not seen is never overwritten.
A refused write that finds exactly its own bytes at the key landed earlier and counts as sent.

The local working copy keeps, per document, the text and ETag it last matched. A side whose text
differs from it has changed: only the local one is *ahead*, only the bucket's *behind*, both
*diverged*. The next `advance_records` merges a diverged document with the kept text as the base; the
result is written locally, *ahead* of the bucket, and the next push sends it. One whose changes clash
is left alone on both sides. An object that is missing is not a
removal: whoever still has the document sends it again. An object this build cannot read is never
overwritten. A fetch lists `plans/` and reads only the objects whose ETag changed.

## Mapping to the remote-state interface

What the backend does for each operation of `RemoteState` (see `cel-app/src/store/remote.rs`):

| Operation | On the wire |
| --- | --- |
| `fetch` | `LIST states/` (one level), then for each branch whose pointer ETag differs from the cached one, or whose cached objects are missing or damaged, `GET` the pointer and the objects the cache lacks; a pointer gone from the listing leaves the cache. Then `LIST records/` recursively, and `GET` the newest version of each record whose newest version changed, with its spec. Everything lands in a **local fetched cache**, which is what makes `read_remote` work offline. |
| `read_remote` | none: reads the fetched cache. |
| `remote_branches` | none: the branches whose cached pointer holds a model. |
| `read_remote_at` | `GET states/<branch>/<lineage>-<serial>.json` for the serial in the revision, in the cached pointer's lineage, then the objects the cache lacks. `None` when the history is gone. |
| `adopt` | none: local only. Makes the local model the very version `read_remote` sees, if the local model is still at the revision the caller expected. |
| `push` | the ordered writes of [State history](#state-history). |
| `push_delete` | the marker write of [Deletion marker](#deletion-marker). |
| `working_state`, `set_working_state` | none: local bookkeeping, never uploaded. |
| `push_records` | for each record that is ahead, its next version. Makes no request when none is ahead. |
| `advance_records` | none: brings each local record level with the fetched one, merges one both sides advanced, and materialises remote-only drafts. |
| `record_standing` | none: the local records that are ahead, behind or diverged, from the marks and the fetched cache. |
| `acquire`, `release`, `current_lock`, `force_unlock` | the lock operations under [Locks](#locks). |

### Fetch isolation and cost

A branch whose pointer, history or objects are refused (`CorruptStore`, `ObjectTooLarge`) keeps what
the cache had for it and is reported in `Fetched::branches_unfetched`; the other branches are still
fetched. A record that cannot be fetched is reported the same way in `records_unfetched`. Any other
failure, authentication, an unavailable server or a failed listing, fails the whole fetch, and
nothing local changes when a listing fails. The CLI shows both as branches the fetch could not bring
in and records unfetched, and what was fetched earlier is still served.

A fetch costs one `LIST` of `states/`, one `GET` per changed pointer and per missing object, and a
**full recursive `LIST` of `records/`**: its cost grows with the number of record versions ever
written, until an operator prunes old versions. Only the newest version of each record is ever
read. A listing pages at the server's page size (1,000 keys for S3), so a long history costs one
request per page.

## Garbage collection

`cel layer gc` is the only operation that deletes layer data. It lists `records/` recursively and
reads the newest version of every record. A `drafts` record is collected when that version is a live
record in the `abandoned` state whose `updated_at` is at least the configured age before the
client's clock (default 14 days). Records of kind `layers`, tombstones and records that cannot be
read are never collected; unreadable ones are reported.

For each collected draft the client deletes its versions oldest first and the newest last, so a run
that stops half way leaves a record that is still abandoned and still collectable, never an older
live version showing through. It then deletes the `objects/<sha256>` spec objects those versions
name, except any the newest version of a surviving record also names. `DELETE` of a missing key
counts as success, so a rerun converges. A failure on one layer is reported with that layer and does
not stop the others; the listing or a read failing fails the run, and nothing is deleted before the
decisions are made.

## Local working copy

The backend keeps a working copy on this machine at
`<data home>/cel/object-stores/<key>`, where the data home is `XDG_DATA_HOME` or `~/.local/share`, and
`<key>` is the xxh3-128 (hex) of the project identity and the spec's location, so every command finds
the same one and each project and bucket pair has its own. Nothing exists until the first write.

```text
local/                      the models and layer records a developer works with (a local-dir store)
fetched/objects/<sha256>    model files and specs, verified against their name
fetched/pointers/<branch>.json   each pointer's bytes and real ETag, as last seen
fetched/records/<kind>/<layer>/v<n>   the newest version of each record, as received
records/<kind>/<layer>.json the marks: what each record last matched in the bucket
fetched/plans/[releases/]<name>.json   each plan and release, and its ETag, as last seen
plans/[releases/]<name>.json   what each plan and release last matched in the bucket
work/<branch>/<n>.json      the working state of a branch (pulled revision, conflicts, tombstone), mode 0700
```

The fetched copy is derived data: a damaged pointer file counts as none and the next fetch replaces
it. The working state changes by compare-and-swap without a lock: generation `n` is the file with
the highest number, and a change creates file `n + 1` exclusively, so of two processes that read
generation `n` only one creates `n + 1`. Half-written staging files older than `staging_ttl` are
removed by the next save. The client is built lazily, so a command that never reaches the bucket
(`cel check --ci`, `cel backend show`, reading the cached remote) needs no credentials.

## Errors

A client maps what the server answers to errors the sync logic already understands:

| Answer | Meaning | Reported as |
| --- | --- | --- |
| `412` on a state write | the state is not what the client expected | a stale push: the remote moved, pull first |
| `409` on a write | a concurrent conditional write; treated like `412` | the same, never retried |
| `412` or `409` on a lock create | the lock exists | the branch is locked until `expires_ms`, if it is live |
| `404` on a read | the key does not exist | absent: no stored model, no lock, no history |
| `404` on an object a state names | the store is damaged | an unusable store, naming the key |
| `401`, `403` | the credentials are missing or refused | an authentication error that names the store and the status, never a header, a token or the URL's userinfo |
| `501`, "not supported" | the server cannot do conditional writes | `ConditionsIgnored` |
| `5xx`, connection failure, request failure, timeout, interrupted body | the server is unavailable | retried (below); then an unavailable error naming the operation and the number of tries |
| `429`, `408`, any other `4xx` | the request is refused | an error carrying the status and nothing from the request; **final, not retried** |
| a body or status the client cannot read (a decode error, an answer with no status, a status this request cannot get) | the server is not speaking S3 | a corrupt-store error, never retried |
| an object over `max_object_bytes` | too large to trust | `ObjectTooLarge` |

`429` is final because the client cannot tell a throttle from a refusal and does not guess how long
to wait. R2 throttles with `429`, so a burst against R2 can fail an operation that a later run of the
same command completes.

Only the failures that say nothing about the stored data are retried: `5xx`, connection failures and
timeouts. `object_store`'s own retry is switched off; the client retries itself, with exponential
backoff from `retry_base`, doubling per try and capped at `retry_cap` (it stays at the cap), each
pause drawn uniformly from half its length to all of it from the injected entropy, and the pause itself
injected, so tests record durations instead of sleeping. Every request has a deadline set on the HTTP
client. A `412` or `409` is never retried: it is an answer.

The tunables are `StoreConfig::object_store` (`ObjectStoreConfig`) and are validated at startup:

| Field | Default | Meaning |
| --- | --- | --- |
| `request_timeout` | 30 s | deadline for each request |
| `connect_timeout` | 5 s | deadline for opening a connection |
| `retry_attempts` | 4 | tries per operation, the first included |
| `retry_base` | 200 ms | pause before the second try |
| `retry_cap` | 5 s | longest pause between two tries |
| `max_object_bytes` | 8 MiB | largest object a read accepts |
| `staging_ttl` | 1 h | age at which a leftover staging file in the working state is removed |

`StoreConfig::lock_ttl` (5 minutes) and `lock_attempts` (3) are shared with the other stores. A zero
deadline, attempt count or size, or a cap below the base pause, is refused. The HTTP client reads
`HTTP_PROXY`, `HTTPS_PROXY` and `NO_PROXY` from the process environment; a local endpoint behind such
a variable needs its host in `NO_PROXY`.

A client that gives up reports the operation it was doing and that the store is unreachable. Local
state (the local copy, the pulled revision, open conflicts) is untouched by a failed request, so the
same command can be run again.

## Credentials

- Credentials never appear in the store spec, `cel.toml` or `stores.toml`; they come from the process
  environment or an AWS shared-config profile. A spec with a password in the URL is refused, as for
  every backend. The order is: the spec (`profile=`, `credentials=`), then the environment, then the
  profile named by `AWS_PROFILE` (default `default`) in `~/.aws/credentials` and `~/.aws/config`
  (overridable with `AWS_SHARED_CREDENTIALS_FILE` and `AWS_CONFIG_FILE`; `HOME` and these variables are
  read through the injected environment). A profile's `region` and `endpoint_url` apply after the spec
  and `AWS_REGION` / `AWS_ENDPOINT_URL`. The credentials file wins over the config file for a key in both.
  Neither the keys nor their values appear in an error; `MissingCredentials` lists the steps tried.
- The environment step (`credentials=env`, and the first step of the default) takes the first complete source: `AWS_ACCESS_KEY_ID` and
  `AWS_SECRET_ACCESS_KEY` (with `AWS_SESSION_TOKEN` when the keys are temporary); then
  `AWS_CONTAINER_CREDENTIALS_RELATIVE_URI`; then `AWS_CONTAINER_CREDENTIALS_FULL_URI` with
  `AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE`; then `AWS_WEB_IDENTITY_TOKEN_FILE` with `AWS_ROLE_ARN`.
  A variable that is empty counts as unset. Only one of the key pair, or a session token without the
  pair, is `MissingCredentials`, as is nothing complete. A value that is not UTF-8 is an error, not a
  fallback.
- The EC2 instance metadata service is used only with `credentials=instance`. The client never falls
  back to anonymous access.
- A credential is sent only in a signed request, over `https`; a plain `http` endpoint is refused
  except for a loopback address with `allow_http=true`. `Debug` output of a credential is redacted.
- A credential is never written to disk, to a log, to an error message or to a lock or state object.
  The text of a failed request is read for its status and dropped, because the library's error text
  can carry URLs and response bodies.
- A settings screen that lets a user supply a credential can write it to the keychain but never
  reads it back; it shows only that one is set.

## Conformance

A backend is correct when it passes the same suites as the shipped ones. They live in
`cel-app/tests` and each runs over a table of backends, so adding a backend is adding a row, not
writing tests around it: a row in `backends()` of `store_conformance.rs`, and a `WorldKind` variant
in `common/remote_rig.rs` (with its arm in `World::peer`, its entry in `WorldKind::ALL` and its
answers for `explicit_locks`, `shares_records` and `is_git`) for the remote suites.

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
  size limits. The `object-store` row sets `multi_branch` and `keeps_meta`.
- `sync_remotes.rs`: one table of remote semantics, run over each `WorldKind` (`Fake`, `HiddenRefs`,
  `Sidecar` and `ObjectStore`): pulling and fast-forwarding, merges and conflicts, stale and raced
  pushes, lineage mismatch, every status state, deletions and tombstones, lock contention, expiry,
  takeover and force-unlock, layer records on both sides, and a pruned merge base. A kind answers
  three questions: whether its remote has explicit locks (`explicit_locks`: `Fake` and
  `ObjectStore`), whether it carries layer and draft records between developers (`shares_records`:
  both git kinds and `ObjectStore`), and whether it is a git repository (`is_git`: the two git
  kinds). `is_git` is the stricter of the last two: a git remote refuses a branch name that clashes
  with another and its records are commits a test can inspect with git, which neither holds for
  `ObjectStore`. The `ObjectStore` world has explicit locks, shares records and is not git. Its
  remote may prune history: when the base of a merge is gone, every element only one side has is
  reported as a conflict, which is the case the suite pins down.
- `layer_store_contract.rs`: what every layer store that outlives the process promises, run over each
  of them, the bucket's layer store included.
- `common/fake_store.rs`: `FakeStore` and `FakeRemote`, the in-memory implementation with explicit
  locks that the suites use as the reference for a remote that is not git.
- `object_store_wire.rs` and `store_object.rs` test what is specific to the object store against a
  real HTTP server on a local port (never the network): a write with a stale `If-Match` is refused,
  a server that ignores the conditions is detected, a lost answer is read back, an object that does
  not hash to its key is refused, and every row of the error table maps as written.
- `store_git.rs`, `store_git_remote.rs` and `git_store.rs` test what is specific to git and are not
  part of the suite a new backend must pass.

### The test S3 server

The object-store worlds talk to an in-process S3 server, `cel-app/tests/common/s3_server.rs`: path-style
`GET`, `HEAD`, `PUT` (with `If-None-Match: *` and `If-Match`), `DELETE` and `ListObjectsV2` over
HTTP on `127.0.0.1`, in its own thread and runtime, with every read-modify-write under one mutex so the
conditional writes are atomic. It does not verify signatures: the tests prove how the client reacts
to answers, not that AWS accepts its signing. `cargo run -p cel-app --example s3_test_server -- <port>
<bucket>` runs it in the foreground for trying the backend by hand; it is development-only and not
part of any shipped binary.

It was written, rather than taken from a crate, for its fault knobs, which the error table needs and
a stock server cannot give: force a status for the next N requests or for a key prefix, accept writes
whose condition fails (a server without the conditions), answer late, apply a write and then answer
`500` (a lost answer), cap the page size, and give objects content-hash ETags as S3 and R2 do. Error
bodies echo the request's `Authorization` header the way S3 echoes an access key id, so a client that
forwarded a response body would show up in the tests.

The two obvious alternatives do not fit. `object_store`'s `InMemory` store is not a server: it
bypasses HTTP, so the status mapping, retries, timeouts and ETag and header handling of the real
client would go untested, and it has no way to inject a fault. A filesystem-backed S3 server crate
such as `s3s-fs` (0.17) would exercise the client over HTTP and honours `If-Match` and
`If-None-Match`, but it adds about 80 crates to the build, checks a condition and then writes the
file as two steps (so two racing writers can both win), and has none of the fault knobs above. The
in-process server is built on `axum`, which the workspace already depends on, so it adds no crate.
