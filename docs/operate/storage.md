# Storage and scaling

restactd stores deployed verbs, object data, registrations and operation state together. Choose a store based on how many nodes you need and whether data must survive a restart. You can run verbs in the host process or, with a durable store, in a separate worker process per request.

## Pick a store

| Store | Select with | Survives restart | Nodes |
|---|---|---|---|
| Memory | nothing set | No | 1 |
| Filesystem | `RESTACT_DATA_DIR=/var/lib/restact` | Yes | 1 |
| PostgreSQL | `RESTACT_DATABASE_URL=postgres://…` | Yes | Many |

Leave both variables unset for development and tests where you can discard the data. Everything stays in memory and disappears when the process exits. If you set both variables, the host uses PostgreSQL.

### Filesystem

```sh
RESTACT_DATA_DIR=/var/lib/restact cargo run -p restactd --release
```

The store is content-addressed: verb components and binary values are kept by hash, and deployments, registrations and object data sit beside them. A read is bounded by what a write could have stored: 10 MiB for a component, 256 KiB for a script and `RESTACT_MAX_BLOB_BYTES` for a binary value. A stored file over its bound, a link in place of a blob file and a file that is not a regular file are refused as damaged, and the host logs the size of an oversize one. Writing the same binary value again replaces a copy whose content is wrong, on either store. The directory must exist or be creatable and be writable by the server's user.

The store's files live in `<data-dir>/store/`. Files that only the server process uses sit beside it: `locks/data-dir.lock`, `snapshots/`, `RESTORE-IN-PROGRESS.json`, `webhook-replay.log` and `identity.key`. The list of [refused subjects](#refuse-a-subject), `refused-subjects.json`, is there too; the server reads it and `restactd subject` writes it. A data directory that holds the older layout (`format.json`, `deployments.json`, `objects.json`, `state/` or `blobs/` at its top level) is refused at start, and nothing migrates it; see [Troubleshooting](troubleshooting.md#the-data-directory-has-the-old-layout).

`POST /admin/reset` renames `store/state/` to `store/state.wiped/` before removing the object data. If the reset fails partway through, either all objects remain or none do. The host never puts the renamed objects back. The next start or reset removes whatever is left.

If the reset fails, the client gets a fixed `500` response. Check the server log for the reason. The log says `not reset:` if this reset removed no objects, or `the objects are removed, but` if it removed the objects and a later step failed.

After a `500`, object data may remain on disk in `store/state.wiped/`. Until the directory is removed, offline `restactd checkpoint` refuses the data directory (exit 1). You can still take a checkpoint through the running server.

To recover, correct any permissions the startup warning names, move aside the directory it identifies or unmount what is mounted there. Keep `store/state.wiped/` itself as the marker of the interrupted reset. Start the server, then run the checkpoint. Startup removes only the remaining object data. **Repeating `POST /admin/reset` also clears verbs, schedules and grants and deletes everything written since the failed reset.**

If the host cannot create `store/state/`, for example on a full disk, object writes fail. If it stops before creating a new `store/state/`, `restactd audit`, `reown` and `identity-key` also refuse the data directory until a server starts.

Keep `store/state/` as an ordinary directory inside the store containing only files. The host refuses a reset without changing anything if this directory is a link or mount point, or if it contains a directory or `store/state.wiped/` contains one. Neither reset nor startup removes anything from `store/state/` or `store/state.wiped/` on a different filesystem from the store. A btrfs subvolume at either path counts as a different filesystem.

If the directory cannot be opened (not writable, or a corrupt `store/deployments.json`, `store/registrations.json` or `store/format.json`), the host refuses to start. It never falls back to memory, because that would lose every write at the next restart.

The filesystem store belongs to one host process. The host takes an exclusive lock on `locks/data-dir.lock` in the data directory before it opens the store and holds it until it exits, so a second host on the same directory refuses to start:

```text
fatal: data directory /data is in use (restactd server, pid 812, since 1792512000)
```

The text in that file only names the holder; the lock decides. Process-isolation workers hold no handle on the lock; on Linux each one is killed when the host dies, so a killed host frees the directory at once and its workers die with it. If the filesystem cannot lock (some network filesystems), the host logs one warning and serves without the lock, except under `RESTACT_ISOLATION=process`, where the host refuses to start. Use PostgreSQL to run more than one node.

#### Multi-key commits

A verb that writes several objects at `atomic-invocation`, or any HTTP verb, commits them as one batch. The filesystem store hard-links each row it is about to replace into `store/state/`, writes the rows, and appends one record to [the object index](#the-object-index). If a write fails, it puts the old rows back and answers `503`; nothing of the batch is stored. The data directory must support hard links, as it must for the page-token key.

If the rows cannot be put back, the log carries an error that lists each leftover shadow file in `store/state/`. The call's outcome is then unknown. Recover the old row from the shadow before you restart the host, because boot removes temp files from `store/state/`. A host that crashes in the middle of a batch can leave some of its rows written; the filesystem store has no journal. A worker killed mid-batch leaves its shadow files until the next boot removes them.

#### The object index

The store keeps the list of object paths in `store/objects.log`. A create or a delete appends one line to it. The server rewrites the file with only the live paths when deleted entries make up most of it, or when what creates have appended outgrows the part last rewritten. That happens inside the request that triggers it (under process isolation, the call whose worker exits with the file past the threshold pays for it) and takes about 30 ms at 100,000 objects and 250 ms at 1,000,000. Offline commands and isolation workers never rewrite it.

A `DELETE` removes the object's values at once (a binary value's bytes as soon as nothing else holds them, see below), but its path stays readable in `objects.log` until the next rewrite, and in any snapshot copied before that. A log that stays under the threshold, about 1 MiB of appended lines on a small store, is not rewritten, so do not put into an object path what must not be kept.

A damaged index is never read as an empty one. The host refuses to start on one and names the file, and a running host answers a request that needs the index (a listing, a query, a write of a new object, a delete) with a `503` `unavailable` problem, leaving the file as it is. A verb's `obj.query` fails the same way instead of returning an empty page. Under process isolation, any verb write is refused while the index is damaged. A worker logs the damage only for a call that [loads the index](performance.md#stored-objects); other calls run as usual. Under `RESTACT_CONSISTENCY=atomic-invocation`, a verb's write set is discarded and the call answers `503`. Restore the file from a snapshot, or repair it, before starting the host again. A missing `objects.log` is an empty index.

The limits of that check:

- A last line that is unfinished or fails its checksum is what an interrupted write leaves, so it is dropped with a warning. A zeroed tail that covers several lines is dropped the same way. Damage anywhere else refuses.
- A running server does not notice damage in lines it has already read or written. That includes the last line, if it is damaged while a write adds the next one. Creates it acknowledges after that are in a file that the next start refuses.
- A file cut short at the end of a line can go unnoticed, if the cut is past the part the last rewrite wrote. Two failed writes that are undone within one read can also leave a stale entry in memory until the file is next read whole.
- If a write to the index fails and the disk also refuses to undo it, a stored object can be missing from listings until its next write, and deleting the object whose policy governs it would miss it. For a batch that deletes objects, the log carries an error that names them, and the batch's outcome is unknown.
- An object can also stay unlisted if one process deletes it and creates it again and that create's index write fails.

#### Binary values and reclamation

A binary value is deleted from `blobs/` when no object references it any more: after an overwrite or a delete of the object that held it, at the end of an invocation that wrote bytes it then did not commit (a trap, a refused or discarded write), and for leftovers at boot. Code blobs are kept: a blob is code while a deployment (or an entry in a deployment's history) names it, or while it is a runner. The two backends differ once a component is no longer named. On the file store the code mark lasts until the next start, and the boot pass then deletes the bytes of an undeployed component or of one that fell out of the history ring. On PostgreSQL the mark is never cleared and nothing deletes a code blob, so those bytes stay. Disk is freed; quota meters do not credit it back.

The host keeps the reference counts in two derived directories of the data directory, `blob-refs/` (one small file per blob: its count, whether code uses it, and the writers that hold it) and `blob-pins/` (one directory per writer scope). Neither is part of a snapshot. The host rebuilds both from `state/` and `deployments.json` every time it starts, so they are safe to delete while the server is stopped. A binary value found at boot that nothing references is deleted, and the boot logs `reclaimed N unreferenced blobs (B bytes)`. If a state file cannot be read at boot, that pass deletes nothing and logs a warning.

A live checkpoint writes `store/locks/blob-reclaim.hold` while it copies and removes it when the copy ends, whether it succeeded or not. While the file exists no blob is deleted, so the snapshot stays complete; the deletions that waited happen as the checkpoint finishes. A hold file left by a crash is removed at the next boot. `restactd restore` needs nothing extra: the first boot after a restore rebuilds the counts, then deletes the blobs the restored objects do not name.

Two rare answers are `503`: a binary `PUT` or `set-bytes` whose bytes were reclaimed before it committed (retry it), and a binary `GET` that lost three races against an overwrite of the same object in a row (see [HTTP API](../http-api.md#binary-object-values)).

#### Replay-floor tombstones

Deleting an object whose policy governs its descendants (`inherit: true`) stores a small internal record under the reserved key `@replay-floor/<path>`, so that deleting and re-creating the object does not re-admit earlier events published below it to an event stream replay. (With `RESTACT_POLICY_INHERITANCE` on, the delete itself is refused `409` `governing-anchor` while a stored object below still takes its policy from the anchor.) It is not an object: it is never listed, counted against an owner or reachable over HTTP, and a checkpoint carries it like any other record. The server removes a record once no retained event at or under its path is one it withholds, anywhere a boot serves events from: the in-memory rings, the durable event log (whatever epoch it records, since the next durable boot resumes it even after a boot that kept no log), and on PostgreSQL the retained event rows. It does this at boot and then every hour, whether or not events are served, since a delete writes the record either way. An event of another path, or of a sibling that only shares a prefix, does not keep it. With `RESTACT_DISABLE_EVENTS` set nothing is published, so a record goes at the next sweep and creating and deleting anchors in a loop does not grow the store. A log record that cannot be read keeps every record. On PostgreSQL the check is an indexed range lookup per record on the event log's topic.

### PostgreSQL

PostgreSQL cannot hold U+0000, so the host refuses it in every write on every store (`400 invalid-input`), and the file store behaves the same.

The PostgreSQL backend is optional and compiled in with a Cargo feature. Build the binary or image with it:

```sh
cargo build -p restactd --release --features postgres
# or
make docker-build-pg
```

A binary built without the feature that is given `RESTACT_DATABASE_URL` refuses to start, so a missing feature never leaves nodes on isolated stores.

```sh
RESTACT_DATABASE_URL='postgres://restact:PASSWORD@db.internal:5432/restact?sslmode=verify-full&sslrootcert=/etc/ssl/db-ca.pem' \
  cargo run -p restactd --release --features postgres
```

The connection is encrypted by default. The URL's `sslmode` defaults to `require`, and the modes that can silently downgrade to plaintext (`disable`, `allow`, `prefer`) are refused:

```text
fatal: cannot connect to RESTACT_DATABASE_URL: RESTACT_DATABASE_URL permits a plaintext/downgradeable TLS connection (sslmode=disable|allow|prefer); set sslmode=require or verify-full, or set RESTACT_PG_ALLOW_PLAINTEXT=1 to allow it (loopback/dev only)
```

For a database that is reached over an untrusted network use `sslmode=verify-full` with a CA file. Set `RESTACT_PG_ALLOW_PLAINTEXT=1` only for a loopback or throwaway database such as the one in [`docker-compose.postgres.yml`](docker.md#docker-composepostgresyml). A bad URL is fatal at startup. A transient connect failure (a database that is still starting) is retried up to `RESTACT_PG_CONNECT_ATTEMPTS` times (default 5) within `RESTACT_PG_CONNECT_TIMEOUT_SECS` (default 180) so a node does not crash-loop.

Every connection the host opens runs at READ COMMITTED, whatever the database's `default_transaction_isolation` says, because the advisory-lock bounds (the async-operation cap and eviction, the schedule and subscription caps, the grants paths) rely on a transaction that waited on a lock seeing what committed meanwhile.

Tuning variables, with defaults:

| Variable | Default | Meaning |
|---|---|---|
| `RESTACT_PG_POOL_SIZE` | 16 | Query connections per node. |
| `RESTACT_PG_LOCK_POOL_SIZE` | 16 | Connections that hold write locks; the ceiling on concurrent object writes and verb-management writes per node. |
| `RESTACT_PG_STATEMENT_TIMEOUT_MS` | 30000 | Server-side `statement_timeout`; bounds a stuck write or a lock wait. A write takes its locks in one pass, or in two where the first finds more to lock. Each pass is one statement, so the bound is on its waits together, not on each lock. |
| `RESTACT_PG_ACQUIRE_TIMEOUT_MS` | 10000 | How long a writer waits for a pooled connection before failing. |
| `RESTACT_PG_PRUNE_INTERVAL_SECS` | 300 | How often the leader node prunes idempotency keys, settled operations and expired blob pins, and clears old `onDelete` read sets. The event log's rows are bounded on insert instead. Expired idempotency keys and operations are deleted 1000 at a time, at most a million per table per tick; a larger backlog drains over later ticks. |
| `RESTACT_PG_RETENTION_SECS` | 3600 | Age after which idempotency keys and settled async operations are pruned. A key with no recorded outcome is also kept until it is older than any request could hold it (see [Idempotency](../http-api.md#idempotency)). Also the age after which the stored read set of an `onDelete` event is cleared (see [PostgreSQL active-active](#postgresql-active-active)). Also the age after which a blob pin expires: it must exceed your longest invocation's wall time, or binary commits in long trees answer `503`; pins older than this are dropped by the leader's prune, and their unreferenced binary values are deleted (see [Binary values](#binary-values-and-reclamation)). Creating an operation also deletes the owner's settled operations past its newest 1024, whatever their age. The prune and that deletion skip rows the other holds, so neither waits on the other. A pin's age is its writer's clock against the leader's, so keep node clocks within a small fraction of the retention. |
| `RESTACT_PG_RESYNC_INTERVAL_SECS` | 60 | How often a node reconciles its verb registry with the stored deployments and policies (1 to 86400; no off switch). Bounds how long a lost notification can leave a stale verb or policy. |
| `RESTACT_PG_EVENT_LOG_MAX_BYTES` | 67108864 | Most bytes the event log holds, counting the stored read set of an `onDelete`. Every publish drops the oldest events until the new one fits, so the bound holds at every instant. Boot refuses a value below the largest event a verb can publish, and junk, `0` or a value above `i64::MAX`. |
| `RESTACT_PG_EVENT_LOG_CAP` | 10000 | Most recent events kept for SSE replay, across all topics. A hard row cap checked at every insert beside the byte bound, with the same refusals at boot. |

All of them are listed under [Clustering](../configuration.md#clustering--horizontal-scaling-postgresql).

## PostgreSQL active-active

With `RESTACT_DATABASE_URL` set, you can run any number of identical nodes behind a load balancer. They share one database, and these behaviors span the cluster:

- Object writes are serialized with advisory locks, so concurrent writers on different nodes do not lose updates.
- A schedule fires once cluster-wide, and another node takes over if the firing node dies.
- Idempotency keys and asynchronous operations (`202` plus a poll URL) work from any node. The row of a failed operation also keeps the runtime's message and position (the `failure` column, migration `0024_operation_failure.sql`) until it is pruned, so protect a backup as you would the data itself. A failed operation that a node of an older version settled holds that text in `error.detail` instead, where anyone who may read the operation sees it, until it is pruned (`RESTACT_PG_RETENTION_SECS`, one hour by default).
- Binary values are reclaimed by database triggers (migration `0014_blob_refs.sql`). The tables `blob_refs` (a reference count and a code mark per blob) and `blob_pins` (bytes written but not yet committed, per node and invocation) are kept by the database in the same transaction as the object write, so a node running an older version cannot cause a blob to be deleted while an object still names it. The reclaim counters do not count a blob freed by a trigger. A pin left by a node that died is dropped after `RESTACT_PG_RETENTION_SECS`, and the leader deletes the blobs it kept. There is no boot scan on PostgreSQL.
- Server-sent events and subscriptions are delivered through the database. An `onDelete` row also stores the read policy its object had when it was deleted (the `pre_delete_read` column, migration `0016_event_log_pre_delete_read.sql`): matcher names and the subjects they resolve to, never object content. Every node decides who may receive the event from that column, with no store read. The leader's prune tick sets it to null after `RESTACT_PG_RETENTION_SECS`, keeping the row, and a node that drains the row after that withholds the event. A backup taken inside the window carries the recent values. The event log is bounded in bytes and rows at every insert (migration `0010_event_log_bounds.sql` adds the ledger and the per-topic trim marks). A subscriber whose cursor points at trimmed events gets a `gap` event, as does one that resumes across a `POST /admin/reset`. Set both bounds to the same values on every node, since each publish applies its own node's. Subscription delivery is claimed through one cursor per subscription (migration `0011_subscription_cursors.sql`), so that state is bounded by the number of live subscriptions and nothing prunes it. A subscription is delivered or skipped at most once per event, in order, across the cluster; once any node has decided an event, no node delivers an earlier one for that subscription. An event published before the subscription was registered is never delivered, and a node attempts only events published after it connected, so a restart delivers nothing published before it. Delivery is live-only: an event that no live node attempts is not delivered later.

Use the same `RESTACT_OBJECT_BINDING` on every node. The verb critical section, the held refresh and the anchor lock for `reown` all depend on this. Nodes with different settings take different locks for the same write. Register the same native verbs on every node, including any you add as an embedder.

`POST /admin/reset` is not atomic across nodes. A management write on another node can land between the clear and the wipe. Stop the other nodes, check that no management write is in flight, reset on one node, then restart the others ([details](../http-api.md#operator-clean-reset-post-adminreset)).

Every node needs the same authentication settings. For HS256, set the same `RESTACT_JWT_SECRET` on all of them so a token issued for one node validates on the others. The fuel, call, object-count and storage quotas and the schedule and subscription caps are shared through the database. Only the egress quotas are tallied in each process, so on N nodes their effective cap is N times the configured value.

If you use [secrets](../configuration.md#secrets), point every node at the same OpenBao. A secrets file is for one node.

Behavior when the database misbehaves:

- An idempotency claim fails closed: the request gets `503` `unavailable` with `Retry-After: 1` and nothing runs. A signed webhook delivery whose replay guard cannot be read or written gets the same.
- The cross-node quota read fails open, and the host logs `restact.pg.quota read_failed fail_open=true`.
- `/readyz` runs a `SELECT 1`. Use it as the readiness probe so a node that lost its database link is taken out of rotation. Use `/healthz` as the liveness probe. See [Observability](observability.md#health-and-readiness).

Listings and `obj.query` scan a path prefix as a byte range (`object_path ~>=~ $lo AND object_path ~<~ $hi`), and the built-in `object_attrs_path_pattern` index (`text_pattern_ops`) serves it. Do not add a partial index of the form `... WHERE object_path LIKE 'notes/%'`. The range bounds and the ordering property arrive as bind parameters, and PostgreSQL may switch a prepared statement to a generic plan after a few executions. Under a generic plan the planner cannot prove a literal index predicate from those parameters, so a partial index cannot be relied on. An expression index on the ordering property (`attrs->>'published'`) fails the same way, because the property name is bound too. Both were checked with `EXPLAIN` on PostgreSQL 16 under `plan_cache_mode = force_generic_plan`: every plan used `object_attrs_path_pattern`.

Size `max_connections` on the database for the whole fleet: at least N × (`RESTACT_PG_POOL_SIZE` + `RESTACT_PG_LOCK_POOL_SIZE` + a few connections for event listening and one for the list of refused subjects), plus up to `RESTACT_MAX_WASM_INFLIGHT` more per node under process isolation. For a large fleet put PgBouncer in front in **session** mode; transaction mode breaks the session advisory locks.

With `RESTACT_POLICY_INHERITANCE` on, also size the database's lock table: `max_locks_per_transaction` × `max_connections` should be at least 166 × N × `RESTACT_PG_LOCK_POOL_SIZE`. One lock-pool connection can hold 166 locks, and the table is shared by every database on the server; while it is full, new connections and writes fail. Two default nodes need 5,312, within the 6,400 of a stock server.

## Pick an executor

The store decides where state lives. The executor decides where verb code runs. Both executors run the same components with the same limits, and the full conformance suite passes on each.

| | In-process (default) | Process isolation |
|---|---|---|
| Select with | nothing | `RESTACT_ISOLATION=process` |
| Where a verb runs | A Wasmtime instance inside the host process | A fresh worker process per request, the same binary re-executed |
| Protects against | Everything the sandbox enforces: no ambient authority, capability confinement, fuel, wall-clock and memory limits | The above, plus a separate address space per request: one request cannot read another request's memory or the host process's |
| Costs | Lowest latency | A process spawn and engine start per request, no worker pool, plus a reload of the deployed verbs and their components per request and, on the filesystem store, of the object index for a call that [needs it](performance.md#stored-objects) |
| Needs | Nothing | A durable store: `RESTACT_DATA_DIR` or `RESTACT_DATABASE_URL`. Without one, the host refuses to start (exit 1) and names `RESTACT_ISOLATION`, `RESTACT_DATA_DIR` and `RESTACT_DATABASE_URL`. On macOS, or a Linux kernel or container without Landlock, it also refuses to start until `RESTACT_WORKER_CONFINEMENT` is `best-effort` or `off` (workers then run unconfined); see [what process isolation buys](../project/limits.md#what-process-isolation-buys) |

Choose process isolation when untrusted tenants share the host. The [process-isolation envelope](performance.md#process-isolation-envelope) measures how its cost grows with deployed verbs, distinct components and stored objects. Choose in-process when verbs come from people you trust or when per-request latency matters more than the extra boundary.

Details of process isolation:

- The worker re-opens the same store as the parent, so composition, shared budgets and capability attenuation all behave as they do in-process. The parent debits quota and fuel and kills a worker that passes `RESTACT_WORKER_TIMEOUT_MS` (default 30000), except that a worker writing a granted batch of object writes gets up to 10 s more, so the batch is not cut off partway.
- The host caches compiled components on disk, and serves them to workers, so nothing recompiles on every request. The cache lives in `RESTACT_COMPILE_CACHE_DIR` (default under `$XDG_CACHE_HOME/restactd` or `$HOME/.cache/restactd`), each entry is authenticated with an HMAC before loading, and `RESTACT_COMPILE_CACHE_MAX_BYTES` (default 2 GiB) caps it while the host runs, least recently used first, keeping the runners. In a container, mount a volume there or accept a cold cache after each restart. See [Isolation](../configuration.md#isolation).
- Workers write diagnostics to stderr only; the parent captures the response from stdout.

## Limits that bound storage and load

| Variable | Default | What it bounds |
|---|---|---|
| `RESTACT_MAX_BLOB_BYTES` | 8388608 (8 MiB) | One binary value. A larger `PUT` gets `413`, and a stored value over it is not read: a `GET` that needs its bytes answers `500` and the log names its size. |
| `RESTACT_QUOTA_STORAGE_BYTES` | unset | Bytes of binary values one owner holds. A `PUT` that would leave the owner over the cap gets `429` with no `Retry-After`; overwrites, deletes and reclaims give bytes back and a write that does not raise the total is never refused. On PostgreSQL the tally is the cluster's, in the `bytes` column of `object_counts`; see [recounting the tally](#recount-the-owner-tally). |
| `RESTACT_QUOTA_CALLS` / `RESTACT_QUOTA_FUEL` | unset | Invocations and compute per tenant. |
| `RESTACT_QUOTA_OBJECTS` | unset | Objects one owner holds. A creation over the cap gets `429` with no `Retry-After`; updates and deletes are never refused. On PostgreSQL the count is the cluster's and lives in the `object_counts` table, which the boot migrations create. A filesystem host rebuilds it at every start. |
| `RESTACT_QUOTA_VERBS` | unset | Deployed verbs one owner holds (stored deployment records). A write that creates a record over the cap gets `429` with no `Retry-After`; replaces, rollbacks, policy and props writes on an existing record, and deletes are never refused. Boot deploys are never refused but count toward `anonymous`. The cap is soft: concurrent creates can overshoot it. |
| `RESTACT_QUOTA_WINDOW_SECS` | unset | Turns the calls and fuel caps into a rolling per-window budget. Without it they are lifetime totals and an active tenant eventually trips permanently. Storage bytes and the object count are levels, not rates, and are never windowed. |
| `RESTACT_MAX_INFLIGHT` | 256 | Concurrent HTTP requests. |
| `RESTACT_MAX_INFLIGHT_ANONYMOUS` | half of `RESTACT_MAX_INFLIGHT` | Under authentication, the requests without a verified identity that may be in flight at once; past it they get `429` `quota`. `off` or `0` removes it. |
| `RESTACT_MAX_INFLIGHT_BODY_BYTES` | 268435456 (256 MiB) | Bytes of request bodies buffered at once on one node, not shared across nodes. A body that does not fit gets `503` with `Retry-After: 1` and is not acted on. At least 12582912; `off` or `0` removes it. |
| `RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS` | half of the budget | Under authentication, the part of the budget that requests without a verified identity may hold; past it they get `429` `quota`. At least 12582912; `off` or `0` removes it. |
| `RESTACT_MAX_BLOCKING_READS` | 64 | Store reads running at once on one node for listings, `?meta`, `:verb` property reads, discovery, `/openapi.json`, event subscribes, schedule and subscription list and item reads, schedule or subscription create's reads, a poll, listing or cancel of a failed asynchronous operation whose reader may be shown `restact_failure`, a subscription delivery's gate and a webhook delivery's reads before its signature check. Checking a delegate’s right to see compute units also takes a permit. If none is available in time, the host omits the count and keeps the original response. Other reads wait 1 s for a permit, then get `503` with `Retry-After: 1`. `off` or `0` removes it. |
| `RESTACT_MAX_BLOCKING_READS_ANONYMOUS` | half of the limit | Under authentication, the part of the limit anonymous callers may hold; past it they get `429` `quota`. `off` or `0` removes it. |
| `RESTACT_MAX_INFLIGHT_RESPONSE_BYTES` | 268435456 (256 MiB) | Bytes of response bodies over 64 KiB held at once on one node for clients that have not read them. A `GET` that does not fit gets `503` with `Retry-After: 1`; a write waits for room. At least 12582912; `off` or `0` removes it. |
| `RESTACT_MAX_WASM_INFLIGHT` | 256 | Concurrently executing verbs. |
| `RESTACT_REQUEST_TIMEOUT_MS` | 60000 | One request, including its body transfer (`408` for a body still arriving, `504` otherwise). |
| `RESTACT_MAX_VERB_FUEL`, `RESTACT_MAX_VERB_MEMORY_MB`, `RESTACT_MAX_VERB_WALL_MS` | 1e11, 512, 30000 | The ceiling a deployer's per-verb `fuel`, `mem_mb` and `wall_ms` requests are clamped to. |

A verb that exceeds its own limit fails with `429` (fuel), `504` (wall clock) or `507` (memory); see [Troubleshooting](troubleshooting.md#budget-exhaustion).

### Query cost

A verb's `object.query`, the native `query` capability and the `GET /act` listing page through a path prefix. The listing is always in path order; the other two can order by a property.

- **Path order** (no `orderBy`): on the filesystem and memory stores a page starts in the sorted path index, at its cursor after the first page, and reads one record for each row it examines. A page where few rows are readable examines up to 10,000 rows.
- **Property order** (`orderBy` set): no store keeps an index over property values. The filesystem and memory stores read every object under the prefix once per page and hold the sort keys of about 10,000 rows in memory, not the whole prefix, then read again each row the page examines. They do not read the prefix again when access control or the predicate leaves the page short. PostgreSQL scans and sorts the matching prefix in SQL on each call, which returns sort keys; the records follow by key in short statements. A page that filtering leaves short can take several such calls, one per batch of keys (64, or twice the page size when larger). A property whose read access depends on the row (an `owner` or `prop:` ACL) is the exception on every store: each row is placed by what the caller may read on it, so PostgreSQL reads the prefix in path order, 256 rows per query, and keeps only the page's window in memory, as the other stores do. A sort key holds the first 1,024 bytes of a string value, so rows whose values are equal that far are read again to order them. Either way the cost of walking a collection grows with the prefix size times the pages walked.
- **Scan cap**: one page examines at most 10,000 candidate rows, spends about 20,000 ancestor reads (the check running before each row), and ends once the values it returns reach 64 MiB, or, for a verb's `object.query`, a share of the verb's memory (at the default memory limit 6 MiB in JavaScript, 2 MiB in Python and 8 MiB in a compiled verb). At any of these the page comes back short with a continuation token. Page off the token, never off a short page. A property order whose column's read access depends on the object (`owner`, `prop:`) needs every row before it can place the first, so past the row or ancestor-read bound it fails `501` `unsupported-feature` instead; narrow the prefix.
- A verb's wall-clock deadline applies to its `object.query` scan, so a verb that outruns it ends with `504`. `GET /act` and the `/mcp` listing stop at the request's deadline (`RESTACT_REQUEST_TIMEOUT_MS`) with `504` `timeout`. The native `query` capability passes no deadline.

For a collection ordered by a property, keep the prefixes narrow on every store.

### Recount the owner tally

On PostgreSQL the per-owner object count and stored bytes live in `object_counts`. During a rolling
upgrade an older node writes rows without moving the bytes, so the tally can drift, and nodes that
old do not enforce the storage cap. Once every node is current, rebuild it from the rows (writers
wait on the lock; run it in one transaction):

```sql
BEGIN;
LOCK TABLE object_attrs IN ACCESS SHARE MODE;
LOCK TABLE object_counts IN EXCLUSIVE MODE;
DELETE FROM object_counts;
INSERT INTO object_counts (owner, n, bytes)
SELECT attrs->>'$owner', count(*),
       COALESCE(sum(CASE WHEN jsonb_typeof(attrs->'$blob') = 'string'
                          AND (attrs->>'$blob-size') ~ '^[0-9]{1,18}$'
                         THEN (attrs->>'$blob-size')::bigint ELSE 0 END), 0)
FROM object_attrs
WHERE jsonb_typeof(attrs->'$owner') = 'string'
GROUP BY 1;
COMMIT;
```

A filesystem host rebuilds the tally at every start.

## Backup and restore

For a filesystem store, take a checkpoint and back up [the identity key](#the-identity-key) separately. Use `restactd restore` to install a trusted snapshot into a stopped host’s data directory. For PostgreSQL, use the database’s own backup tools.

### Filesystem store: take a snapshot

`restactd checkpoint` writes a verified snapshot. It reads the same `RESTACT_*` variables as the server, so run it with the same `RESTACT_DATA_DIR`:

```sh
restactd checkpoint
# /var/lib/restact/snapshots/checkpoint-1792512000-0
```

The snapshot path is the only thing on stdout (`--json` prints `{"snapshot": ..., "mode": "live"|"offline", "durationMs": ...}` instead). The command checks the data directory's lock to decide how to work:

- With no server running, it copies the store itself and holds the lock while it does. Nothing else writes meanwhile, so the snapshot is consistent. This needs no configuration.
- With a server running, it asks that server to do the copy by sending `POST /admin/checkpoint` to `RESTACT_BIND`. The server must have `RESTACT_ADMIN_CHECKPOINT` set (otherwise the command exits 3), and `RESTACT_BIND` must be an IP address and port such as `127.0.0.1:8080` or `[::1]:8080`, because the bearer token is sent to exactly one address (`0.0.0.0` and `[::]` map to loopback). Under authentication the command needs a bearer token on stdin, never on the command line:

```sh
restactd token mint --sub ops --ttl 5m | restactd checkpoint --token-stdin
```

With OIDC, pipe in a token from your issuer instead. The command verifies what the server wrote before it reports success.

`--out DIR` puts the snapshot in `DIR`, which must not exist yet and must not lie inside the data directory's store files. `--timeout` bounds the live request (default 15 minutes, a whole number followed by `s`, `m`, `h` or `d`). After a timeout the server still finishes the snapshot and announces it on `@host/checkpoint`.

| Exit | Meaning |
|---|---|
| 0 | Snapshot written and verified. |
| 1 | Failed: an I/O error, a snapshot that fails verification, a server error, or an interrupted restore or reset in the data directory. |
| 2 | Usage or configuration: a bad flag, `--out` already exists, no `RESTACT_DATA_DIR`. |
| 3 | Not available: PostgreSQL is configured, the server has no checkpoint endpoint, or the filesystem cannot lock. |
| 4 | The server refused the bearer token (401 or 403). |
| 5 | A server holds the directory but nothing answers at `RESTACT_BIND`, or `--timeout` passed. |
| 6 | Busy: another restactd command holds the directory, or the server is running a reset or another checkpoint. |

You can also call the endpoint yourself, for example from a cron job on another machine. It is described under [HTTP API](../http-api.md#durable-checkpoint-post-admincheckpoint). From another machine, `restact admin checkpoint` makes the same request (see [the command line reference](../cli.md)).

#### Interval checkpoints and retention

A filesystem host can take hourly snapshots even when the HTTP endpoint is off. This example keeps the newest 24 snapshots. Use the directory for your deployment and leave `RESTACT_DATABASE_URL` unset. Apply these settings when starting the host. Only one server can use the directory at a time.

```sh
RESTACT_DATA_DIR=/var/lib/restact \
RESTACT_CHECKPOINT_INTERVAL_SECS=3600 \
RESTACT_CHECKPOINT_KEEP=24 \
  cargo run -p restactd --release
```

Without a data directory or database, the host writes a diagnostic `memstore.json` dump. You cannot restore an in-memory dump. PostgreSQL does not support these checkpoints.

A positive `RESTACT_CHECKPOINT_INTERVAL_SECS` has a minimum of 30 seconds. Zero or an invalid value disables the timer. `RESTACT_CHECKPOINT_KEEP` keeps the newest N snapshots (default 8, `0` keeps all). The command applies the same retention when it writes into the checkpoint directory, but not when you use `--out`.

Snapshots land in `<data dir>/snapshots/checkpoint-<unix-time>-<seq>`. Set `RESTACT_CHECKPOINT_DIR` to put them elsewhere. A stopping host finishes a checkpoint that is already copying, with no cap; see [Containers and Kubernetes](#containers-and-kubernetes) for the grace period. A live snapshot is a crash-stop image of a running store, the same state the host would recover to after a crash. That directory is on the same disk as the store by default, so copy snapshots off the machine on a schedule. Two hosts must not share one `RESTACT_CHECKPOINT_DIR`: each sweeps the directory's `.partial-*` entries when it boots, and each prunes the other's snapshots.

A snapshot has the same shape as the data directory: the store's files under `store/`, `webhook-replay.log` and `refused-subjects.json` beside it, and a `CHECKPOINT.json` stamp. `webhook-replay.log` is the webhook replay guard, so a delivery accepted before the checkpoint is still a replay after a restore. A restore of a snapshot without the file starts an empty guard. `POST /admin/reset` leaves the file in place.

#### Copy by hand

Stop the host before copying the entire data directory or just the store files (`store/`, `webhook-replay.log` and, if there is one, `refused-subjects.json`). Either copy gives you a valid snapshot.

- Protect the keys. A full copy includes `identity.key` and `store/page-token.key`. A copy of `store/` includes `store/page-token.key`. A checkpoint omits both keys, and a restore never installs them. Keep a manual copy as secret as the keys or exclude both files.
- Keep `store/identity.key-id` so the host refuses to start after a restore beside a different key. Keep `store/identity.mode` too. Without it the next boot adopts the mode set by `RESTACT_IDENTITY_DISCLOSE_REAL`.

Do not copy a running host's directory with `cp` or `rsync`. The copy races every write.

A copy that misses a verb's code leaves the verb deployed but unrunnable: the host warns at startup, and invoking the verb answers `503`. See [`503` naming the verb's stored code](troubleshooting.md#503-naming-the-verbs-stored-code).

### Filesystem store: restore

Stop the host first. `restactd restore` refuses to run while a server or another restactd command holds the data directory (exit 6).

Set `RESTACT_DATA_DIR` to the destination. Keep the deployment’s matching `identity.key` there. On a new volume, put the separately backed-up key at `<data-dir>/identity.key` before restoring. The snapshot contains the key ID and identity mode. A mismatch can prevent startup. See [The identity key](#the-identity-key).

The next boot generates a fresh `store/page-token.key`. Discard old page tokens and query cursors and restart those listings from the first page.

```sh
restactd restore --from /var/lib/restact/snapshots/checkpoint-1792512000-0
# /var/lib/restact/pre-restore-1792512100
```

The command copies the snapshot into a staging directory inside the data directory and verifies it. It checks that every file parses, that every blob matches its hash, and that every blob a deployment or object refers to is present. Only then does it move the current store aside into `pre-restore-<unix-time>` and move the snapshot's files into place. The printed path is the `pre-restore-<unix-time>` directory. Pass it to `restactd restore --from` to recover the previous store. The command never deletes it; remove it when you no longer need it. A snapshot that fails verification leaves the data directory untouched (exit 1).

If a restore is cut off partway, the data directory holds `RESTORE-IN-PROGRESS.json` and the host refuses to start. Run `restactd restore --from` with the same snapshot again: it rolls back the interrupted run and restores afresh.

`restore` creates a missing data directory, so it also restores onto a fresh volume. It refuses (exit 2) a directory that holds files that are not part of a store, so a wrong `RESTACT_DATA_DIR` is not overwritten. `--from` may not be the data directory or lie inside its `store/` directory. A list of refused subjects that is already in the data directory stays as it is; the snapshot's list is used only when there is none. The same exit codes as `checkpoint` apply, minus 4 and 5.

Keep the snapshot intact. Let `restactd restore` verify the files and move the old store aside. Test recovery in a separate data directory with the matching identity key and mode. Start the restored host on a free loopback port and check that `GET /act` and a verb you care about answer.

### Containers and Kubernetes

In the image the server is the main process, so restore runs in a one-off container on the same volume while the server's container is stopped. The same goes for an offline checkpoint:

```sh
docker stop -t 75 restactd
docker run --rm -v restact-data:/data restactd:dev restore --from /data/snapshots/checkpoint-1792512000-0
docker start restactd
```

On Kubernetes, scale the Deployment to zero, run a Job that mounts the same PersistentVolumeClaim and runs `restactd restore --from /data/snapshots/<name>`, then scale back up. The image entrypoint is `restactd`, so the Job needs only `args: ["restore", "--from", "/data/snapshots/<name>"]`. A running pod can be checkpointed with `kubectl exec -i <pod> -- restactd checkpoint --token-stdin`, provided the pod has `RESTACT_ADMIN_CHECKPOINT` set and you pipe a bearer token in if it uses authentication. A bind mount must be writable by uid 65532 (see [Run with Docker](docker.md#run-it)).

A stopping host finishes a checkpoint that is already copying, with no cap, and starts no new interval checkpoint. If the grace period is shorter than the copy, the container is killed mid-copy: that snapshot is lost, the store is untouched, and the next boot removes the `.partial-*` directory. Size the grace period for your store, on top of the wait for requests in progress ([Stop a host](docker.md#stop-a-host)): `docker stop -t <seconds>`, Compose `stop_grace_period`, or Kubernetes `terminationGracePeriodSeconds`.

### What a snapshot leaves out

A snapshot holds the store: deployed verbs and their records, objects, registrations (including schedules and subscriptions) and grants. It also holds the list of refused subjects. It does not hold:

- The values of [secrets](../http-api.md#secrets). They are in the file or the OpenBao that `RESTACT_SECRETS_URL` names, and the store holds only a record of each. Back up both at the same moment and restore both: a record names one version of its value, so a store restored beside a backend that no longer holds that version leaves the secret without a value until somebody stores a new one.
- `identity.key`, the pairwise-identity key, in the data directory beside `store/` ([The identity key](#the-identity-key)). A snapshot carries only its non-secret id, `store/identity.key-id`, and the recorded identity mode, `store/identity.mode`; `restactd restore` installs both and keeps the live key. Back the key up on its own: a store restored beside the wrong key, or none, refuses to boot.
- `store/page-token.key`, the key that seals page tokens and query cursors. A restore makes a new one, so outstanding `pageToken`s and any query cursor a verb stored stop working. Nothing else depends on it. To rotate the key on purpose, stop every node and delete the file. Never delete it while a node runs: that node's isolation workers fail every invocation until it restarts. The data directory must support hard links, or the host refuses to boot.
- The compile cache (`RESTACT_COMPILE_CACHE_DIR`). Verbs recompile once after a restore.
- The lock files. `locks/data-dir.lock` belongs to the data directory and `store/locks/` to the store, and neither is copied. Under `RESTACT_ISOLATION=process` `store/locks/` holds the lock files, `stripe.key`, the seed that keys the write-lock stripe hash, and `marks`, one counter per stripe that shows a read whether a save ran beside it; the server creates a new seed at boot when none exists, and a new `marks` file when it is missing or short. Without process isolation, and on PostgreSQL, the host draws a random seed per process and writes no file. Never delete or replace `stripe.key` while the server runs: its isolation workers fail every invocation until it restarts, and a replaced seed would give the server and its workers different lock mappings.

JavaScript and Python verbs come back bound to the runner build recorded in their deployment record, and schedules come back with their stored last-fire time, so a schedule fires at most once to catch up.

### A snapshot is authority

A snapshot carries owners, `$policy` objects, grants, deployment records (with their `runs_as` and capability settings) and verb code. Restoring one trusts whoever wrote it. Verification shows that a snapshot is intact and consistent, not that it is harmless. Restore only snapshots you took yourself, and keep them where only operators can write. Restored verbs still run inside the sandbox; what their records grant is the question of trust.

### PostgreSQL

`restactd checkpoint` and `restactd restore` exit 3 when `RESTACT_DATABASE_URL` is set, without connecting to the database, and point here. `POST /admin/checkpoint` is also not available on PostgreSQL. Use the database's own tools: `pg_dump` and `pg_restore`, WAL archiving, or your provider's snapshots. Back up the whole database; restactd keeps nothing important outside it except the values of [secrets](#what-a-snapshot-leaves-out).

```sh
pg_dump --format=custom --file=restact.dump "$RESTACT_DATABASE_URL"
```

To restore, stop every restactd node first. Restore into an empty database (`pg_restore --clean --if-exists --dbname=...`). The dump brings its own list of refused subjects, which can be older than the last one you had: check it with `restactd subject list` and [refuse](#refuse-a-subject) who is missing. Then start the nodes. A node that keeps running against a database you are restoring serves stale caches and can write into the half-restored data.

The page-token key is the `host_keys` row named `page-token`; it travels with the dump. To rotate it, stop every node and delete the row.

## Upgrade from a secrets mount

The release candidates v0.1.0-rc.1 to v0.1.0-rc.3 kept secrets as objects under `RESTACT_SECRETS_MOUNT`. Secrets are now at [`/secrets/<name>`](../http-api.md#secrets), and nothing is moved for you: every value has to be stored again. A host with the variable still set refuses to start.

The paths under the old mount become ordinary object paths, and three things the mount held back no longer are:

- **An object there can show a `value` again.** The earlier release hid a `value` that was stored before the mount was configured. Now whoever may read the object sees it, and objects below it can inherit it. Treat such a value as leaked and replace it at its source.
- **A `PUT` with a `value` to an old path is stored in the clear.** From v0.1.0-rc.2 on it was refused. In v0.1.0-rc.1 it was the way to store a secret, so a client written for that release goes on without an error: it gets `201` or `204`, and everybody who may read the object can read the value.
- **A verb named `seal` runs again.** v0.1.0-rc.2 and v0.1.0-rc.3 kept such a verb from running. A client that still sends a value to `POST /act/<path>:seal` hands it to that verb.

So change the clients first, and keep them away until step 5 is done.

1. **Note what you have.** Take the names from the backend, because `GET /act?prefix=…` shows only what the caller may read, and most secrets can be read by their owner alone. For a secrets file that is `jq -r 'keys[]' secrets.json`, for OpenBao `bao kv list -mount=<mount> <path>`, level by level. An object whose `value` was stored before the mount was configured has no entry there, so each owner also lists their own objects with `GET /act?prefix=…` for every path the old mount covered. Tell the owners: each one notes the `connectors`, `verifiers` and `$policy` of their own secrets and does steps 5 and 6 for them, and step 5 for every other object they find. v0.1.0-rc.2 and v0.1.0-rc.3 name every stored verb called `seal` in a warning at start. v0.1.0-rc.1 stored objects below a secret's path like any other, so look there for values too.
2. **Move the clients.** Whatever writes secrets sends `PUT /secrets/<name>` from now on, with `connectors` and `verifiers` as JSON arrays, not strings. If a reverse proxy forwards only listed paths, add `/secrets` and `/secrets/*`: see [the proxy rules](production.md#running-behind-a-filtering-proxy).
3. **Stop every node, and copy the data directory (or the database) and the secrets backend at the same moment.**
4. **Unset `RESTACT_SECRETS_MOUNT`, prepare the backend and start the new release**, closed to clients.
   - Secrets file: point `RESTACT_SECRETS_URL` at a new file. The new release refuses to start on the old one, and leaves it as it is.
   - OpenBao: keep the URL. A value is now one path segment deeper, at `<name>/<version>`, so a token policy with `+` or a full path no longer matches it. [Secrets](../configuration.md#secrets) shows one that does.
5. **Remove the old objects and verbs.** Each owner sends `DELETE /act/<path>` for their objects from step 1, and `DELETE /act/<path>:seal/code` for each verb named `seal` that you did not deploy on purpose.
6. **Store each secret again** with `PUT /secrets/<name>`, and let the clients in. The secret belongs to whoever sends the `PUT`, and only that person can change its `$policy`, so an operator who stores one for somebody else keeps it. If you use the old object's path as the name, connectors and receivers need no change. Until a secret is stored, calls that need it are refused `secret-denied` and deliveries are not accepted.
7. **Remove the old values** when you are sure that you will not go back. No request does it for you. Delete the old secrets file and its copies. In OpenBao, run `bao kv metadata delete -mount=<mount> <old path>` for each object from step 1.

**To go back**, stop every node, restore the store from step 3, point `RESTACT_SECRETS_URL` at the old file or the same OpenBao, set `RESTACT_SECRETS_MOUNT` again and start the earlier release. This works until step 7. A secret that was stored or changed since is not carried back. In OpenBao its values stay at `<name>/<version>` and nothing removes them: delete them with `bao kv metadata delete`.

## Audit a store for ancestor claims

`restactd audit ancestry` reads a store and lists what the ancestor-claim guard would leave in place. It reads the same `RESTACT_*` variables as the server (`RESTACT_DATA_DIR`, or `RESTACT_DATABASE_URL` on a PostgreSQL build, the auth, `RESTACT_OBJECT_BINDING` and `RESTACT_POLICY_INHERITANCE` settings, `RESTACT_ADMIN_REOWN`, and `RESTACT_SEED_DIRS`), prints `ancestry-audit:` lines on stdout and exits. Run it with the server's environment and working directory: the environment decides what is in scope, and the seed directories are read from the same paths the server reads them from.

```sh
restactd audit ancestry
# ancestry-audit: claimed ancestor area/x owner alice class after: 3 descendants, 2 other owners, hosts 1 verbs; remedy: POST /admin/reown on area/x
# ancestry-audit: done (1 claimed ancestors, 0 precedence changes, 0 orphan definitions)
```

It reports three things:

- **Claimed ancestors.** A stored object with at least one descendant owned by someone else. The line names the ancestor and its owner, the descendant and other-owner counts, and whether the ancestor hosts verbs. `class` says whether the ancestor was created `after` its descendants, `before` them, or `unknown` (a missing stamp, the same second, or a mix). It rests on one-second wall-clock stamps, so treat it as a hint. An ancestor whose owner matches `RESTACT_ADMIN_REOWN` is listed as `exempt` and is neither counted nor reflected in the exit code, since an operator-owned ancestor is not a squat.
- **Precedence changes.** Same-level pattern pairs for one verb, such as `px/{id}:v` and `{id}/leaf:v`, where the pattern with the leftmost literal wins but literal count alone would tie or pick the other pattern. The line names the deploy-order, route-order and leftmost-literal winners; the leftmost-literal winner is the pattern served.
- **Orphan definitions.** A verb definition whose anchor object is absent or owned by someone other than the definition's owner.

Claims and orphans belong to the ancestor-creation guard, so they are listed and counted only when the guard is on in the audit's own environment, which means that authentication is configured. Orphans are in scope only under `strict`. When the guard is off the audit prints one `ancestry-audit: note:` line saying so. Precedence changes are always listed and counted.

With `RESTACT_SEED_DIRS` unset the host seeds nothing, so nothing is classed `host-bootstrap`. What this host's own startup seeding writes (see [Seed content at startup](../seeding.md)) is listed with class `host-bootstrap` and is not counted: an object or verb that matches its manifest entry exactly, `$policy` included, with the audit planning the manifests the way the server does. The match is exact. An edited seeded object, a seeded verb redeployed with other options, a different hash, an extra anonymous object that no entry names, or a seed file the audit cannot read is counted, and its line names the first item that differs. A claim is also listed `host-bootstrap` when its ancestor is exactly a seeded object and every foreign descendant is an instance of a seeded action's binding (`counters/<id>` under `counters`); a tampered ancestor, a deeper descendant or a redeployed verb is counted. A seeded binding anchor hides its callers' instances from the audit, so a bundle that names broad anchors hides whole collections from it.

The last line is always `ancestry-audit: done (<claims> claimed ancestors, <pairs> precedence changes, <orphans> orphan definitions)`.

| Exit | Meaning |
|---|---|
| 0 | No findings. |
| 3 | At least one finding. |
| 1 | The audit could not complete: the data directory holds an interrupted restore (`RESTORE-IN-PROGRESS.json`; finish it with `restactd restore`), or the store could not be read. |
| 2 | Usage error; `RESTACT_DATA_DIR` is missing, empty, unset, has no `store/format.json` naming a format this binary reads, holds the older layout, or lacks its `store/blobs/` or `store/state/` directory; or the environment is one the server refuses to start on. |

The audit writes nothing, by construction: it never creates or stamps a store or a directory, uses the in-process coordinator whatever `RESTACT_ISOLATION` says (so it creates no `store/locks/`), keeps its own page-token key in memory (so a snapshot, a restored store or one without `store/page-token.key` or the `host_keys` row audits like any other), takes no data-directory lock and opens no listener. It can run beside a live server, and it can run from a one-off container or Job before a new binary starts serving. On PostgreSQL, run it from one node or one Job. Warnings the store and the registry load raise while it reads print to stderr. A host serving a store with changed pairs prints one stderr line once serving has started, `warning: N same-level pattern pairs are won by the leftmost literal where literal count alone would tie or pick the other route; run restactd audit ancestry to list them`.

To fix a finding, see [Recovering from `ancestor-claim`](troubleshooting.md#recovering-from-ancestor-claim); the remedy for a claim or an orphan is `POST /admin/reown`, or [`restactd reown`](#move-ownership-offline) when no server is running.

## The identity key

Verbs see a pairwise caller identifier derived from a per-store key ([Identity key](../configuration.md#identity-key)). A host over an empty store creates the key at first boot. A store that holds data but has no key refuses to start unless `RESTACT_IDENTITY_DISCLOSE_REAL=1` is set; create the key with the server stopped:

```sh
restactd identity-key create             # filesystem: RESTACT_DATA_DIR; PostgreSQL: RESTACT_DATABASE_URL
restactd identity-key create --replace   # a new key over a readable one: every identifier changes
```

A new key also changes the caller ids an `llm` budget records, so its `subCeilings` entries stop binding until you re-key them ([Who a budget bills](../guides/egress.md#who-a-budget-bills)).

The command never prints the key and writes one stderr line. On the filesystem it takes the data-directory lock, so stop the server first. On PostgreSQL it connects as `restactd audit` does and migrates nothing; stop every node first.

| Exit | Meaning |
|---|---|
| 0 | Created, or replaced with `--replace`. |
| 1 | A key id is recorded but the key is gone (restore the key, or pass `--replace`), an interrupted restore is pending, or the store or lock could not be used. |
| 2 | Usage, no store configured, or an in-memory host. |
| 3 | A key is already present; nothing changed. |
| 6 | Busy: a server or another restactd command holds the data directory. |

`create`'s exit 3 makes it safe to run on every deploy. In a container, run it in a one-off container on the data volume; on Kubernetes, as a Job (or Helm hook) before the Deployment starts, as for [restore](#containers-and-kubernetes):

```sh
docker run --rm -v restact-data:/data restactd:dev identity-key create
```

**The identity mode.** The store records whether its data was written under pairwise or real identifiers, and a boot whose `RESTACT_IDENTITY_DISCLOSE_REAL` disagrees with that record over a store that holds data refuses ([troubleshooting](troubleshooting.md#refuses-to-start-over-the-identity-key)). To change the mode on purpose, stop every node and run:

```sh
restactd identity-key mode real        # or pairwise
```

then set `RESTACT_IDENTITY_DISCLOSE_REAL` to match before starting. `mode` is the deliberate switch: never run it from the same configuration that sets `RESTACT_IDENTITY_DISCLOSE_REAL`, because that would defeat the refusal that protects the data. Exit `0` switched, `3` already in that mode, `1` for `pairwise` when there is no key (run `identity-key create` first), `2` usage or an in-memory host, `6` busy. A record that cannot be parsed is overwritten, which repairs a store whose boot refuses over it; one that cannot be read at all exits `1` and is left as found. On PostgreSQL the command needs the `identity_mode` table, so start a node once on a database an upgrade has not migrated yet. Every identifier verbs read changes. A PostgreSQL node that keeps running keeps the setting it booted with until it restarts. The record survives `POST /admin/reset` and is part of a checkpoint.

**Restore.** `restactd restore` installs the snapshot's key id and keeps the live key, and accepts a data directory that holds only `identity.key`, so place the deployment's key at `<data-dir>/identity.key` before restoring its snapshot onto a new volume. Data restored beside a different key, or none, refuses at the next boot ([troubleshooting](troubleshooting.md#refuses-to-start-over-the-identity-key)). On PostgreSQL the key and its id are in `host_keys`, which `pg_dump` carries.

**Losing the key** (or running `--replace`) changes every pairwise identifier: anything a verb stored under its caller's identifier no longer matches that caller.

## Move ownership offline

Use `restactd reown` to transfer one subject's verbs and objects under a path to another subject. It runs the same code as [`POST /admin/reown`](../http-api.md#operator-ownership-recovery-post-adminreown) and gives the same result. It requires no running server, bearer token or `RESTACT_ADMIN_REOWN`. Use it when an owner has left and the server is down, or when no operator subject is set up.

```sh
restactd reown --from alice --to bob --path area/x --subtree --dry-run
# verb area/x/{id}:render runs-as-cleared=true invoker-cleared=false paused=false
# object area/x
# done from=alice to=bob path=area/x subtree=true dry-run=true verbs=1 objects=1 secrets-skipped=0
restactd reown --from alice --to bob --path area/x --subtree --yes
```

It reads the same `RESTACT_*` variables as the server: `RESTACT_DATA_DIR` or `RESTACT_DATABASE_URL`. It reads no authentication setting. A real move on a terminal selects first and asks `Move N verbs and M objects that alice owns under area/x to bob? [y/N]`; off a terminal it refuses with exit 2 unless you pass `--yes`. A dry run never asks.

It never moves a [secret](../http-api.md#secrets), whose value the old owner supplied. It counts the ones it leaves in `secrets-skipped`, and it does not open the secrets backend. A secret left behind can be deleted only by somebody its own policy names in `delete`; otherwise it stays until a reset.

**Filesystem.** A real move takes the data-directory lock, so it exits 6 while a server or another command holds the directory. Stop the server first, or send the move through the running server with `restact admin reown`. The change goes live when a server next starts on the directory and loads the records. A dry run takes no lock and runs beside a live server. A directory with an interrupted restore is refused (exit 1) and a directory that is not a store root is refused (exit 2).

**PostgreSQL.** The command connects as one more node beside live servers, checks that the database schema matches this build (exit 2 if it does not), and tells the other nodes about each moved verb. It takes no data-directory lock. Under a coupled object binding the command locks each anchor object, so it serializes with a delete of that object on a running node; it cannot know a server's binding, so every node must share `RESTACT_OBJECT_BINDING`. A reown on another node can leave a window the command does not cover. Run `--dry-run` again afterwards: it selects nothing when the move held. A stopped cluster has no such windows.

Pairwise caller identifiers are per owner, so after a move the verbs under it see each caller under the new owner's identifier, not the old one. Anything those verbs stored under the old identifiers no longer matches those callers, unless the host runs with `RESTACT_IDENTITY_DISCLOSE_REAL`. An llm budget whose owner changes is re-keyed the same way: its `subCeilings` entries stop binding until the new owner sets them again from the new `bySubject` keys.

A moved object's event replay starts after the move, as with the HTTP route. On PostgreSQL the command records the cluster's event sequence; on a filesystem store it records the position of the durable event log in the directory, if there is one, and nothing otherwise, since a boot that finds no log keeps no earlier event. A log that is present but unreadable stops the move. A durable boot that follows a boot without `RESTACT_DURABLE_EVENTS` keeps the log's earlier events away from any object whose authority changed in between.

Stdout has one line per moved item, verbs first and then objects, and a final `done` line; `--json` prints the HTTP route's `200` body on one line instead. For a real move, stderr carries the audit line `warning: admin reown by 'restactd:reown': ...`. Moved objects are stamped in their provenance with the subject `restactd:reown` and no actor. A verb's record does not record the move.

| Exit | Meaning |
|---|---|
| 0 | Done, including a dry run and a run that matched nothing. |
| 1 | The move could not complete (a store error part-way, an interrupted restore, an unreachable database, or stdout could not be written). Committed items are listed on stdout when it can be written and the audit line ends `(stopped part-way)`; run it again to finish. If stdout fails only after a complete move, when the `done` line or the `--json` body is written, the exit is still 1 but the audit line says the move completed, and a re-run then reports that nothing matched. |
| 2 | Usage or configuration: a refused value; no confirmation, or a declined prompt; no store configured; a directory that is not a store root; a PostgreSQL URL the server's TLS rule refuses; or a database schema this build does not match. |
| 3 | The filesystem cannot lock. |
| 6 | Busy: a server or another restactd command holds the directory. |

## Refuse a subject

`restactd subject` keeps a list of subjects the server refuses. Use it to stop one person, service or agent at once, without a restart and without signing everybody else out.

```sh
restactd subject refuse sam --note "left the company"
restactd subject list
restactd subject allow sam
```

While a subject is on the list, no credential for it is accepted, its open event streams end, and nothing starts as it: no schedule, subscription, lifecycle hook or `runs_as=owner` verb. A call that reaches one of its `runs_as=owner` verbs answers `503`, for everybody, until the verb has a new owner. A delegated token stops when either its user or its agent is refused. Calls and asynchronous operations that are already running finish; to stop those too, restart the server. Nothing is deleted. After `allow`, a token that has not expired works again and the schedules go on, without making up the firings they missed. See [Revoking access](../guides/authentication.md#revoking-access) for what a refusal does not stop.

The name is compared exactly: `Sam` and `sub:sam` are not `sam`. `refuse` prints how many schedules, subscriptions, hooks and owner-run verbs the name owns, so four zeros can mean a typing error. A name that begins with `-` goes after `--`. `anonymous` cannot be refused. The list holds up to 1,000 names, and a note up to 500 characters on one line.

Each server reads the list every two seconds. One that cannot read it keeps the last list it read and logs an error every 30 seconds. One that cannot read it at start refuses to start and names the file or the table.

**Filesystem.** The list is `<data-dir>/refused-subjects.json`. The command works while the server runs. Run it as the user that owns the store; it refuses any other. In a container:

```sh
docker exec <container> restactd subject refuse sam
```

**PostgreSQL.** The list is the table `refused_subjects`, so one command covers every node. The command needs `RESTACT_DATABASE_URL` and creates no table: after an upgrade, start a node of the new version first. A node that still runs an older version ignores the list.

**Backups.** `POST /admin/reset` keeps the list. A checkpoint carries it, names and notes included, and `restactd restore` uses the snapshot's list only when the data directory has none. A database restored from a dump has the list of the dump, so run `restactd subject list` before you start the nodes.

An in-memory host has no list. The list does not record who changed it; use the note for that.

| Exit | Meaning |
|---|---|
| 0 | Done. Refusing a name twice, or allowing one that is not on the list, is also 0. |
| 1 | Failed: a store error, a database that does not answer, or a damaged list. The message names it. |
| 2 | Usage or configuration: a name that is not accepted, a full list, no store configured, a directory that is not a store root, a database without the table, or the wrong system user. |
| 6 | Busy: another `restactd subject` command held the list for about 10 seconds. |

## Related

- [Run with Docker](docker.md)
- [Production checklist](production.md)
- [Observability](observability.md)
