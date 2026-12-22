---
status: accepted
amends: [19]
summary: >-
  An optional postgres Cargo feature, selected by RESTACT_DATABASE_URL, lets N stateless nodes share one PostgreSQL: a Store impl plus Coordinator (advisory-lock write exclusion, LISTEN/NOTIFY, single-fire claims) and SharedState (idempotency, operations, quota) seams. Fails safe on TLS; unset is byte-identical to today.
---
# ADR-0050 — Optional PostgreSQL backend for active-active horizontal scaling

Amended by [ADR-0155](0155-verb-management-writes-serialized-across-postgres-nodes.md): verb management writes take a cluster-wide lock and re-read the committed row (the control-plane bullet below still describes convergence).

Amended by [ADR-0016](0016-persistence-content-addressed-store.md) (2026-11-21 amendment): the reconcile also re-reads the code of each fenced record.

Amended by [ADR-0143](0143-sse-replay-stops-at-deletion.md): a delete whose onDelete boundary cannot be recorded is refused, not best-effort.
Amended by [ADR-0151](0151-blob-reference-counting-and-reclamation.md): the first database triggers, `blob_refs` and `blob_pins`, and their lock order.
Amended by [ADR-0159](0159-ondelete-carries-its-pre-delete-read-set.md): `event_log` carries an `onDelete`'s pre-delete read set, cleared after `RESTACT_PG_RETENTION_SECS` (migration 0016).
Amended by [ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md): the webhook replay guard joins the shared state.
Amended by [ADR-0184](0184-filesystem-batch-rolls-back-on-error.md) (2026-11-24): the `put_attrs_batch` contract is all or nothing on any error it returns, on every store; atomic across a crash only where the backend says so (PostgreSQL's transaction does, the filesystem store does not).

Amended by [ADR-0156](0156-deletion-floor-beyond-replay.md): a prune mark's count restarts at a trimmed onDelete (migration `0015_event_prune_mark_deletion.sql`), so a resume's gap reflects only events after the topic's last deletion (no gap carries `missed` since ADR-0169).


## Context

The reference host is single-node by construction: it binds one address, and every piece of shared
state lives in-process. To run REST:ACT
**horizontally scaled in a cloud environment** we need N equal nodes behind a load balancer sharing
one source of truth.

The **compute layer already scales for free**: each node embeds its own Wasmtime, so adding a node
adds execution capacity with no change. The `Executor` seam ([ADR-0019]) does *not* need a new
backend for this. The entire problem is **shared state + cross-node coordination**. Six mechanisms
that are correct in one process break under N:

1. **Object-write locks** — object writes are read-modify-write serialized by per-process locks
   (a striped array, `coordinator.rs`); across nodes → lost updates.
2. **Atomic-invocation commit** — `persist_atomic` ([ADR-0046]) takes sorted per-key
   guards and commits the whole write set in one process. In-process locks only.
3. **Event bus** — `EventBus` (`events.rs`) is an in-process `tokio::broadcast` per topic + a replay
   ring + a global tap + a process-local `seq: AtomicU64`. SSE subscribers and subscription delivery
   only ever observe publishes from *their* node.
4. **Schedules** — `spawn_schedule_loop`/`fire_due_schedules` ([ADR-0045]) run on **every** node, so
   a schedule fires N times; `spawn_subscription_loop` taps only the local bus.
5. **Idempotency + async operations** — `AppState.idempotency`/`operations` are per-node
   `BoundedMap`s; a key claimed/replayed on node A is invisible on B, and an op started on A cannot
   be polled/cancelled on B.
6. **Quota** — `Quotas.usage` is an in-memory `HashMap`; with N nodes the effective cumulative cap
   is N× the configured one.

The single durable seam today is `trait Store` ([ADR-0016]), with `MemStore`/`FsStore` impls.

We want one dependency, genuinely cloud-agnostic, and locally testable. **PostgreSQL** collapses all
six concerns into one well-understood service available as a managed offering on every cloud
(RDS / Cloud SQL / Azure DB / Neon / self-host) and trivially run locally via Docker.

## Decision

Add an **optional, feature-gated PostgreSQL backend** (`postgres` Cargo feature; default build gains
zero dependencies) selected at runtime by `RESTACT_DATABASE_URL`. When unset, behavior is
**byte-identical** to today — this is a *secondary* backend, not a replacement. The smallest
correct set of seams is **two new traits plus a `Store` impl**, each with an
in-process default that reproduces today's behavior:

### Seam (A): `PgStore: Store`

Postgres implements the existing `Store` trait, so all current call sites
(`WasmtimeExecutor::new(store)`, `RegState::from_env(store)`, `EventBus`) keep working unchanged.
The `objects.json` path index is unnecessary on PG — `list_objects` is `SELECT object_path FROM
object_attrs` (the FS index existed only because state filenames are path hashes).

### Seam (B): `Coordinator` (new)

The genuinely-distributed concerns that are *not* behind `Store` today: distributed write locks +
atomic write-set commit, cross-node publish, schedule single-fire claim, and subscription-fire
dedupe. The in-process default is exactly today's striped locks + a no-op cross-node path; the PG
impl uses session-scoped `pg_advisory_lock` (not `pg_advisory_xact_lock`, see the mechanism table) and `LISTEN`/`NOTIFY`. The three write paths
(`persist_object_data`, `persist_atomic`, `buffer_foreign_set`) are refactored to commit through a
single `Coordinator` entry point so the lock+transaction discipline lives in one place — the PG impl
then runs the whole write set in **one transaction**.

### Seam (C): `SharedState` (new)

Idempotency single-flight, async operations, and quota tallies. Default impl = today's `BoundedMap`s
+ `Quotas` HashMap; PG impl = rows. Kept separate from `Coordinator` for clarity; the two always
co-vary (both in-process or both PG), so one branch selects them together (`select_fs_coordinator` in `boot.rs` for the Fs side; the cross-process Fs coordinator is [ADR-0072](0072-cross-process-write-coordination.md)).

The `EventBus` is **extended, not replaced**: a `with_transport(Arc<dyn Coordinator>)` hook and a
`publish_local(ev)` entry point. SSE rings, broadcast, tap, and capture mode are untouched — the PG
transport republishes cross-node events onto the local bus, the same mechanism the isolation worker
already uses.

### Schema (one database, embedded migrations)

The tables are illustrative; the migrations in `host/src/pg/migrations/` are the source of truth. `blobs(sha256 pk, bytes bytea)`, `deployments(route pk, record jsonb)`,
`object_attrs(object_path pk, attrs jsonb)`, `registrations(id pk, record jsonb, kind,
interval_seconds, last_fired_unix)`, `idempotency(ck pk, state, result bytea, owner, created_at)`,
`operations(id pk, owner, done, cancelled, result bytea, error jsonb, created_at)`,
`quota_usage(tenant pk, fuel, calls, window_start)` ([ADR-0057](0057-windowed-quota.md)), `event_log(seq bigserial pk, topic, name, data, created_at)`,
`subscription_cursors(sub_id pk, seq)` (one row per subscription, cascading from `registrations`). Only core Postgres features
(advisory locks, `LISTEN`/`NOTIFY`, `jsonb`, `bigserial`, `hashtextextended`) — **no extensions**, so
any managed PG works. Whole records are stored as `jsonb` of the existing serde forms so backward-
compat (e.g. `de_string_or_vec`) is preserved verbatim.

### The six concerns → mechanism

| Concern | Postgres mechanism |
|---|---|
| Object writes / atomic-invocation | a session `pg_advisory_lock(hashtextextended(path))` per key in **sorted** order (matches `persist_atomic`'s deadlock-avoidance) gives cross-node write **exclusion** across the reload→revalidate; the multi-key write set then **commits in ONE `sqlx` transaction** (`put_attrs_batch`) so it is atomic + isolated (a peer reader never sees a torn subset). The lock holder runs on a dedicated `lock_pool` connection and `pg_advisory_unlock_all`s on release |
| Events | `INSERT … RETURNING seq` (bigserial = cluster-wide id) + `NOTIFY restact_events '<seq>'` (a tiny pointer, dodging the ~8 KB NOTIFY cap); every node `LISTEN`s, `SELECT`s the row, and `publish_local`s it — SSE + subscription loops work unchanged on top |
| Schedules | a **due-based CAS** `UPDATE registrations SET last_fired_unix=now WHERE id=$id AND last_fired_unix + interval <= now RETURNING last_fired_unix` — the winner is whichever node's UPDATE still finds the DB row due (NOT a per-node `prev`, which goes stale), so exactly one node fires per interval AND any node fails over if the usual one dies. Updates only the denormalized column (no per-fire jsonb rewrite; `registrations()` reads the column). A `NOTIFY restact_registrations` + per-node reconcile loop keeps every node's live set current, so a schedule registered on one node is known cluster-wide |
| Subscriptions | advance the subscription's `subscription_cursors` row when it is below the event's seq (`INSERT … ON CONFLICT DO UPDATE … WHERE seq < $2 RETURNING`) — one node fires each (sub, event) once cluster-wide, in seq order; the cursor lives as long as its subscription, so nothing prunes it |
| Idempotency | a single-statement claim-or-read CTE (`INSERT … ON CONFLICT DO NOTHING` + a co-selected current state); fails **closed** (→ 503) on a DB error so a blip can't double-execute a side effect; `UPDATE` on done, conditional `DELETE` on failure (matches the RAII `IdemClaim` drop) |
| Async ops | rows; owner-scoped `WHERE`; `op_settle … WHERE NOT cancelled` so a cross-node cancel wins a race |
| Quota | `INSERT … ON CONFLICT (tenant) DO UPDATE SET fuel=fuel+$, calls=calls+1 RETURNING` |

### Async/sync bridge

`Store`/`Coordinator`/`SharedState` are sync `io::Result`, called from `spawn_blocking` threads
(`run_wasm_blocking`, the object data plane). The PG impls bridge to the async `sqlx` driver via
`run_blocking`: it `spawn`s the future onto the backend's **dedicated** runtime and blocks the
calling thread on a sync channel — so unlike `block_on` it is panic-safe from ANY context (an async
reactor worker, a `spawn_blocking` thread, or the isolation worker's plain OS thread, which has no
ambient runtime). The recv is bounded by `RESTACT_PG_OP_TIMEOUT_MS` so a wedged runtime/DB can never
pin the calling thread forever (the server `statement_timeout` should fire first).

### Driver

`sqlx 0.8` with `tls-rustls` — preserving the deliberately **C-free** auth/crypto posture
([ADR-0026]'s `jsonwebtoken rust_crypto` + `ureq` rustls) — chosen for `PgListener`
(auto-reconnecting LISTEN), compile-checked embedded migrations, and a built-in pool. The LISTEN
connection is held separately from the query pool.

### Recorded limits

- **The multi-key atomic-invocation commit is atomic + isolated on PG.** The whole write set
  commits in one `sqlx` transaction (`Store::put_attrs_batch`), so a crash mid-commit rolls the
  set back (all-or-nothing) and a reader on another node sees only the pre- or post-commit state,
  never a torn subset — the cross-node isolation the per-key autocommit path lacked. The
  reload→revalidate runs under the keys' session advisory locks (cross-node write exclusion), so
  two writers of the same set can't interleave (no lost update). The default `conditional` level
  stays per-key last-writer-wins (one short write per key). Note this is *write-set* atomicity +
  isolation, not a single all-encompassing transaction over lock+reload+write; the advisory lock
  (not `pg_advisory_xact_lock`) provides the mutual exclusion and the transaction provides the
  commit guarantee. The realized guarantee is the multi-key commit, matching FsStore's per-key
  durability for the single-key `conditional` path.
- **Connection security is fail-safe.** The host defaults the DB connection to `sslmode=require`
  (never a silent plaintext downgrade) and refuses the downgradeable modes
  (`disable`/`allow`/`prefer`) unless `RESTACT_PG_ALLOW_PLAINTEXT=1` (the loopback/dev opt-out);
  `verify-full` (with a CA) is recommended for MITM protection. A server `statement_timeout` (env
  `RESTACT_PG_STATEMENT_TIMEOUT_MS`, default 30 s) bounds any single statement — a stuck write body
  OR an advisory-lock acquire waiting on a contended key — so a wedged op can't pin a connection or
  stall a hot key cluster-wide; the pool `acquire_timeout` + a `run_blocking` recv deadline back it.
- **Per-seam DB-error degradation policy.** On a DB error each seam fails in the safer direction for
  its risk: `claim_subscription_fire` fails **closed** (skip — a missed delivery beats a duplicate
  side effect); `idem_claim` fails **closed** (→ `Unavailable`, so the HTTP layer answers `503` `unavailable` with
  `Retry-After: 1` and the client retries: a transient blip during a double-submit must not let BOTH
  side-effecting actions run, so a refusal beats a double-execute); `op_create` is fail-closed
  (`Saturated`). Quota is the sole fail-**open** seam — the cumulative cap is a soft circuit breaker,
  so a blip opens it (logged `restact.pg.quota read_failed fail_open=true`) rather than blocking
  everyone. The async-op in-flight cap is **per-tenant** and enforced atomically (a per-owner
  `pg_advisory_xact_lock` serializes one owner's creates, then one
  `INSERT … WHERE count(owner) < cap` that also evicts the owner's settled operations past the newest
  `MAX_OPERATIONS`), so one tenant can't starve the cluster and an owner's listing is complete.
- **Write concurrency is bounded by the lock pool.** Each in-flight object write holds one
  `lock_pool` connection for its critical section, so the per-node concurrent-write ceiling is the
  lock-pool size (`RESTACT_PG_LOCK_POOL_SIZE`, default 16) — tune it (and `RESTACT_PG_POOL_SIZE`)
  for write-heavy clusters. A hot key serializes its cluster writers through one advisory lock by
  design (the cross-node lost-update guarantee); `statement_timeout` bounds the worst case.
- **Bounded growth is mandatory.** Postgres rows lose the `BoundedMap` FIFO cap, reintroducing the
  unbounded-table DoS unless a background prune job runs: idempotency keys + settled ops are
  pruned by `RESTACT_PG_RETENTION_SECS`; the `event_log` is bounded on every insert (see the
  2026-10-27 amendment below); and subscription claim state is one cursor per subscription, bounded
  by the registration quota, so it needs no prune (2026-10-27 amendment, restact#683). The prune is **leader-elected** (a
  `pg_try_advisory_lock` per tick) so exactly one node scans/deletes per interval, not N×. The
  predicate columns are indexed. These are part of the backend, not optional.
- **Quota overshoot widens to cluster scale.** The cap stays a *cumulative circuit breaker*
  (`quota.rs`'s soft-cap stance), now bounded by cluster-wide in-flight rather than per-node — a
  larger but still-bounded overshoot, not a hard rate limit. The cross-node usage read fails **open**
  on a DB error (a blip opens the breaker rather than blocking everyone), logged with a greppable
  `restact.pg.quota read_failed fail_open=true` marker. Under `RESTACT_ISOLATION=process` the parent
  still pre-checks `quota_exceeded` before spawning each worker, so an over-quota tenant is gated.
- **`reset`/`wipe_all` ([ADR-0047])** TRUNCATEs every table but does **not** reset the `event_log`
  sequence (the "seq survives" rule). `TRUNCATE` takes a cluster-wide `ACCESS EXCLUSIVE` lock, so reset
  is a maintenance-window operation. Peers do NOT receive an explicit flush signal; they converge on
  the wipe at their next reconcile (see the control-plane bullet) — re-bootstrap re-notifies
  the bootstrap routes, while user-deployed routes the reset wiped clear on peers at that reconcile.
- **Durability is always-on under PG** (ignoring `RESTACT_DURABLE_EVENTS`): the `event_log` *is* the
  cross-node transport and SSE replay source. An `event_log` INSERT that errors is **best-effort**:
  the publish is logged and returns seq `0` (the event is dropped — no fan-out), matching the
  push-notification stance of the in-process bus (no caller blocks on a publish).
- **Cross-node schedule/subscription firing.** A subscription's `RESTACT_SUB_MIN_GAP_MS` is a
  **node-local** rate limiter (each node keeps its own `Instant`-based `sub_last_fired`), so it is not
  a cluster-wide guarantee. The min-gap gate therefore runs **before** the cross-node
  `claim_subscription_fire` (so a node inside its own gap window does not consume the claim and leave
  every peer to skip it too — which would drop the firing cluster-wide); a node that wins the claim and
  is past its gap fires, a loser records nothing. Schedules use a due-based CAS that **every node
  re-runs each ~1s tick** with no backoff — losers get a single 0-row indexed `UPDATE` (cheap), the
  cost of the failover guarantee; a busy cluster pays N×(schedules) cheap CAS attempts per second.
- **Deployment / operability.** A bad URL or disallowed TLS mode is fatal immediately, while a transient connect failure is retried with bounded backoff. `/readyz` probes the store (`SELECT 1`) and is the readiness probe. Pooling must be **session** mode, because the session advisory locks `with_locks` relies on break under transaction-mode pooling. Capacity sizing and PgBouncer are in [`docs/configuration.md`](../../docs/configuration.md). Migrations are forward-only and append-only (never edit an applied one; sqlx checksums it, and every node would fail to start). The migrator is advisory-lock-guarded, so a cold cluster racing the first apply is safe. There are no down-scripts: roll back with a new forward migration plus the database's own point-in-time recovery. The schema needs PostgreSQL 12+ with no extensions.
- **No checkpoint.** `PgStore::checkpoint` refuses and discovery withholds `admin-checkpoint` ([ADR-0048](0048-durable-checkpoints-and-host-events.md)); use the database's own backup tooling.
- **Not advertised in discovery.** A storage/deployment choice like `RESTACT_DATA_DIR`, it changes no
  protocol behavior, so it does not enter `service.features`; the 501-on-unsupported rule does not apply.
- **Cross-node verb-registry propagation (control plane) is eventually-consistent.**
  Each node builds its in-memory `Arc<Registry>` once at startup from the shared `deployments` table.
  The DATA plane is active-active — object reads/writes and invoking already-deployed verbs work
  identically on every node. A runtime *deploy* / *remove* / *policy* / *property* change updates the
  acting node's registry + the shared table AND `pg_notify`s `restact_deployments` with the route (the
  `Coordinator::notify_registry_change` seam; a no-op in-process). Every node runs a deployment LISTEN
  loop (reusing the event `LISTEN` infrastructure) that reloads just that route from the shared store
  (`Executor::reload_route`) so its registry converges; on each (re)connect it first does a FULL
  reconcile (`reload_all` — re-index present, drop store-absent) so a notification missed during a
  disconnect can't leave a route permanently stale. This is the control-plane analogue of the
  data-plane event fan-out and does not affect the lost-update / single-fire / cross-node-replay
  guarantees above. The propagation is **eventually-consistent** (a brief window between the deploy on
  one node and the reload on the others) and **best-effort** (the record is already durably committed,
  so a lost NOTIFY only delays convergence to the next reconcile (a reconnect or the periodic one)). The operator clean-reset
  (ADR-0047) converges the same way: a reset + re-bootstrap on one node re-notifies the bootstrap routes, and user-deployed routes the reset wiped clear on peers at their next reconcile.

### Convergence bound for the verb registry

Every node converges on the stored deployments and policies within a bounded time, whatever
happens to its LISTEN connection, to a peer's NOTIFY or to one reload. A node reconciles its whole
registry (`reload_all`) when its LISTEN connection is re-established, including a short drop the
driver heals on its own (sqlx's `try_recv` reports it as `Ok(None)`; `recv` would swallow it), and
every `RESTACT_PG_RESYNC_INTERVAL_SECS` (default 60, 1 to 86400; anything else, `0` included, is
refused at startup, there is no off switch). A tick reads the deployments table once, plus one
indexed single-row read per in-memory entry the table lacks, plus the code blob of a record whose
code changed since the node indexed it or whose entry is fenced because its code could not be read
(ADR-0016, 2026-11-21 amendment). It also heals a failed `pg_notify` or a failed
single-route reload.

Rules that make a reconcile safe:

- Reconciles (`reload_all` and the per-route `reload_route`) run one at a time, and each takes its
  floor (the registry's write sequence) only once it holds the lock, so a read is never older than
  an earlier reconcile's result.
- Read-your-writes on the writing node: an entry written on this node after the floor is neither
  replaced nor dropped by that reconcile, and a local removal leaves a tombstone (same sequence)
  only while the reconcile lock is held (by a reconcile, or by the operator reset), because only a
  reconcile holding it can have read the store before the removal; so a read older than the removal
  cannot re-add the verb. With the lock free no tombstone is kept, and tombstones are discarded at the start of the next reconcile. The
  operator reset holds the lock across the registry clear and the store wipe, so no reconcile
  interleaves between them, and the clear records no tombstones. *Amended 2026-11-07 (restact#1177,
  approved by Nathan):* a management write inside its cluster-locked section refreshes its own held
  key with a local write that takes no reconcile mutex (ADR-0108 D11, amended), so "no reconcile
  interleaves" has one PostgreSQL exception: such a write can land between the reset's registry clear
  and its store wipe. The next resync heals that window.
- A verb that is in the store is never dropped: each drop candidate is re-checked against the
  store with an indexed single-row read. Native defaults are never candidates.
- A record that stays unindexable is logged once, not at every tick.

## Consequences

- N stateless nodes behind a load balancer share writes, fire each schedule/subscription exactly
  once cluster-wide, fan SSE events across nodes, and enforce idempotency + quota cluster-wide.
- The default and `FsStore`/`MemStore` paths are untouched (feature-gated, env-selected); the
  existing suites stay green on both executor backends, and a single PG node passes conformance +
  spike-smoke.
- **Process isolation composes with the backend (Phase 8).** Under `RESTACT_ISOLATION=process` the per-request
  worker subprocess inherits `RESTACT_DATABASE_URL` and re-opens the SAME database (a small,
  migration-skipping pool — the parent migrated; no prune loop or event transport, which the parent
  owns), so a worker's `object.set`/`set-at` commits serialize cluster-wide through the same advisory
  locks instead of per-process ones, and isolation no longer needs a data dir. Worker quota stays
  ephemeral (`RESTACT_QUOTA_*` is stripped; the parent debits the reported fuel), and worker-published
  events are captured and republished by the parent as before.
- The `Coordinator`/`SharedState` seams are reusable injection points: a future Redis/etcd or other
  coordinator could implement them without touching the protocol layer (the `Executor`-seam precedent).
- `scripts/postgres-test.sh` runs two nodes against one Postgres and asserts the six fixes.

**Amendment (2026-10-20, restact#477).** A binary built without the `postgres` feature that is given
`RESTACT_DATABASE_URL` refuses to start (`fatal:` on `restact.boot`, exit 1). An operator who set the
variable asked for the shared store, and a fallback to the filesystem or memory store would run N
isolated nodes that silently disagree. Unset stays byte-identical to a build without the feature.

**Amendment (2026-10-27, restact#595, restact#618): registrations converge exactly.** On PostgreSQL
a schedule or subscription deleted on a peer must not fire once the delete has returned. The rule:

- Each firing reads its registration row by primary key just before it starts, and fails closed
  on a read error.
- The registration listener reloads every registration when its connection is re-established.
- The periodic reconcile (`RESTACT_PG_RESYNC_INTERVAL_SECS`) reloads them too.
- A reload holds the live table's write lock across the store read, so it cannot drop a
  registration created while it ran.

**Amendment (2026-10-27, restact#669): the `event_log` is bounded at every insert.** The
prune-based bound above left the log unbounded between ticks. The rule now:

- Every publish runs the plpgsql function `restact_event_append` as one statement. It locks the
  single row of `event_log_ledger`, deletes the oldest events until the new one fits both bounds,
  inserts the event, updates the ledger, sends the `NOTIFY` and returns the seq. The lock is taken
  before the seq is allocated, so seq order is commit order and delivery never skips a late commit.
- `RESTACT_PG_EVENT_LOG_MAX_BYTES` (default 64 MiB, counted as the in-memory ring counts) and
  `RESTACT_PG_EVENT_LOG_CAP` (default 10000, now a hard row cap) both hold at every insert, so the
  log never exceeds `max(bytes, newest event)`. Boot refuses a byte bound below the largest verb
  event, and refuses junk, `0` or a value above `i64::MAX` for either variable, naming it.
- `event_prune_marks` records, per topic (keyed by the SHA-256 of the topic), the highest trimmed
  seq and how many rows were trimmed. A resume misses only what was trimmed from its own topic, so a
  quiet topic whose cursor is its last event gets no `gap`. The marks are capped at the row cap;
  folding the overflow raises a floor that gaps every resume below it, which can only be a false
  gap, never silence.
- Replay signals a `gap` when the rows a cursor needs were trimmed, when a node catches up below the
  trim point, and when a replay query fails (no gap carries `missed`, the replay gap included: see ADR-0169 "A lag gap carries no count", accepted 2026-11-18). The
  gap reaches a subscriber even when the topic's object was deleted or became unreadable.
- `reset` / `wipe_all` locks the ledger row, truncates `event_log`, the marks and
  `subscription_cursors`, and zeroes the ledger; the seq still survives. On PostgreSQL a reset then
  gives a pre-reset cursor a `gap`; the in-memory and filesystem buses are unchanged.
- The leader prune no longer touches `event_log`. Migration `0010_event_log_bounds.sql`. Nodes should share the same bounds:
  each publish applies its own node's values.

**Amendment (2026-10-27, restact#683, restact#220): one claim cursor per subscription.** The
per-event `subscription_fires` markers grew between prune ticks with every claim, including read-gate
skips, which no quota meters. Each subscription now has one cursor in `subscription_cursors`, created
at the log head with the registration and removed with it (`ON DELETE CASCADE`). A node claims an
event by advancing the cursor and wins only when the cursor was below the event's seq. So a
subscription is delivered or skipped at most once per event and in seq order across the cluster; once
any node decides an event, no node delivers an earlier event of that subscription; and an event
published before the registration is never delivered. The claim state is one row per live
subscription, bounded by `RESTACT_MAX_SUBSCRIPTIONS`, and nothing prunes it. Migration
`0011_subscription_cursors.sql`. A node's event listener starts at the log head it read when it
connected, so a node attempts only events published after it connected and a restart delivers nothing
published before it. Cross-node replay (`Last-Event-ID`, first-subscribe replay) still comes from
`event_log`. Delivery is live-only on every backend. Mem and Fs are unchanged.

**Amendment (2026-12-21, restactd#2230): a claim that could not be made is not one in flight.**
`409` `request-in-flight` tells a client that another run holds its key or delivery and will run at most
once, so a node answers it only when it knows that. A failed statement or an exhausted race in
`idem_claim` and `webhook_claim`, and a webhook start that fails or finds its row gone, answer
`Unavailable`: `503` `unavailable` with `Retry-After: 1`, and nothing runs. A row still pending under
another holder stays `InFlight`. A failed random source, or a replay-log write fault on a filesystem
host, is the same `Unavailable`, not a full guard. After a failed claim statement the node deletes, by its
fresh holder token, any pending row the statement left: best effort, and it can name no other holder's row.

A pending idempotency row has no lease, and no request holds one left by a node that stopped, a failed
commit or release, or a claim whose reply was lost after it committed. So a pending row older than any
live request can hold it is an unknown outcome: `409` `conflict` with no `Retry-After`, and the claim
does not grant the key again. Its detail says that no outcome was recorded and that the first request may
still be running, not that it was lost, which the reading node cannot know. The bound is the webhook lease (95 s at the defaults), plus
`RESTACT_REQUEST_TIMEOUT_MS` rounded up to a second for the wait for a wasm permit (the default 60 s
stands in when the timeout is off), plus 30 s: 185 s at the defaults. The database clock stamps the row
and measures its age. A `respond-async` start commits its key once the run is spawned, so a long run
holds no pending row. The bound is an estimate: a request queued longer on a host with no timeout, or a
run that outlasts it, reads as unknown, which runs nothing twice, and its late commit still stores the
result for later repeats. The node that reads the row applies its own settings, so nodes should share
them. The prune removes a pending row only once it is older than both `RESTACT_PG_RETENTION_SECS` and this
bound (the pruning node's), so a retention shorter than a run does not free the key of a run inside the bound. A
settled row goes on retention alone. Once a row is gone the key is new. Commit and release therefore need
no holder token: a live request's row is not pruned.

[ADR-0013]: 0013-consistency-and-transactions.md
[ADR-0016]: 0016-persistence-content-addressed-store.md
[ADR-0019]: 0019-process-isolation-backend.md
[ADR-0026]: 0026-frontend-agnostic-identity-seam.md
[ADR-0045]: 0045-schedules-and-subscriptions.md
[ADR-0046]: 0046-atomic-invocation-consistency.md
[ADR-0047]: 0047-admin-clean-reset.md
