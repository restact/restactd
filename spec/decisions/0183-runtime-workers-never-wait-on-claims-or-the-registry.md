---
status: accepted
summary: >-
  Idempotency and webhook claims, their releases and async-operation bookkeeping run in blocking hops holding a
  claim-limiter permit (PG pool size, else 16; 1 s wait, then 503). One principal holds a quarter and waits for
  its own slot within that 1 s, else 429. Guards are built in the hop; a release is never refused. The
  registration registry is a published snapshot behind a writer mutex.
---
# ADR-0183 — Runtime workers never wait on idempotency claims or the registration registry

**Status.** Accepted 2026-11-24. The release coordinator chose this design and ruled the shape of the per-principal
share (D3) · **Date:** 2026-11-24 · **Amends:** none · **Feature token:** none; this is host scheduling and capacity,
like `RESTACT_MAX_BLOCKING_READS` · **Driven by:** restactd#1796 · **Relates to:** ADR-0022, ADR-0045, ADR-0050,
ADR-0144 (the per-principal share it mirrors), ADR-0161 (D20, D21), ADR-0170, ADR-0175. No draft, `wit/`, x-restact
schema, registry or discovery change. `unavailable` and `quota` are registered codes with these meanings.

## Context

The PostgreSQL bridge (`PgBackend::block`) runs a query on its own runtime and parks the calling thread until the
answer arrives, for up to the pool's acquire timeout plus the statement timeout. Called from a Tokio runtime worker,
it parks the worker. A node has as many workers as cores, so that many concurrent waits stall every request on it,
the main-port health probe included.

Two paths are exposed to this:

- **The idempotency claim.** An `Idempotency-Key` claim is one statement that inserts the key's row or reads the
  existing one. It waits for pool capacity and, when another session holds an uncommitted row for the same key,
  for that row. A claim guard dropped on a runtime worker makes its release call there. An asynchronous start
  (`Prefer: respond-async`) adds a quota read, an operation create that takes a per-owner advisory lock, a settle
  and a commit. Any caller with a credential can send many keyed calls, and a slow database needs no caller at all.
- **The registration registry.** The live table of schedules and subscriptions is read by the schedule sweep and
  the subscription delivery loop on runtime workers. Its writers do store I/O: a create, a delete, a schedule
  claim, an outcome record, a reset, a reload. On PostgreSQL a create also waits for the registration cap's
  advisory lock, which another node may hold for up to the statement timeout. A reader-writer lock held across
  that I/O parks both loops behind any writer, and a stalled delivery loop lets the event tap lag and skip other
  tenants' deliveries.

Moving a wait to the blocking pool is only half a fix. ADR-0175 bounds blocking reads because a hop that outlives
its dropped request is capacity an attacker can pile up by connecting and disconnecting. The same holds for claims.

## Decisions

- **D1. Scope.** Runtime workers never wait on store I/O, or on a lock held across store I/O, for:
  - the idempotency claim, commit and release;
  - a verified webhook delivery's replay claim and its release;
  - an asynchronous start's quota check and operation create, and its settle and commit;
  - every read of the registration registry.

  Other synchronous store calls on runtime workers are outside this decision (Residual risk).
- **D2. The claim limiter.** Each node has one semaphore, the claim limiter.
  - **Size.** `RESTACT_PG_POOL_SIZE` on PostgreSQL (at least 1), 16 on the in-process stores. No variable sets it.
    More concurrent claims than query connections would only park threads waiting for the pool.
  - **What takes a permit:** the hops of D1's idempotency and asynchronous paths. A permit moves into its hop and is
    held until the hop returns, so a hop whose request was dropped keeps its permit. The limiter bounds the hops
    that run, orphaned ones included.
  - **Starting hops.** A claim hop or an asynchronous start hop waits for a permit until the request's 1 s
    starting deadline (D3). It then answers `503 unavailable` with `Retry-After: 1`, and nothing is claimed or
    created. This is ADR-0175's shape on its own semaphore. A claim is a write, and sharing the read permits would let a listing flood shed keyed actions.
  - **Finishing hops.** A release, settle or commit hop waits for a permit with no timeout and is never refused.
    The effect it records has already happened or must be undone.
  - **Stores.** Every store takes the same hops. An in-process claim does no I/O, but it hops anyway, so the three
    stores refuse alike and the in-process path tests the same code.
- **D3. A per-principal share of the claim limiter.** One principal may hold at most a share of the limiter.
  - **The cap.** It is the per-principal in-flight cap of ADR-0144 with its own instance. A principal holds
    max(1, size/4) slots. Under authentication, anonymous callers share max(1, size/2). No variable sets it and it
    has no off switch: it follows the limiter's size.
  - **Key.** The principal's label. A verified webhook delivery's replay claim uses the owner's webhook account, as
    its wasm slot does (ADR-0161 D20).
  - **When it is held.** The slot is taken before the limiter wait and held for the request's starting hops: the
    claim hop and, for an asynchronous start, its start hop. It is dropped when they return, before the run. A
    finishing hop takes no slot.
  - **At the share, the request waits for one of its own slots.** It waits only on its own principal's slots, never
    on another principal's, and holds no limiter permit while it waits. Starting hops last milliseconds on a healthy
    store, so a burst past the share drains instead of being refused. A request dropped while it waits holds
    nothing.
  - **The deadline.** That wait and the limiter wait (D2) share one 1 s deadline, so no request waits longer than
    1 s in total before it is refused.
  - **Over the share at the deadline.** A request still waiting for its own slot is refused `429 quota` with
    `Retry-After: 1`. Nothing is claimed or created, and other principals are unaffected. This is `429`, not `503`,
    because the caller is refused for its own load. `503` stays the answer that the node is full: a request that
    holds its slot but is still waiting for a limiter permit at the deadline gets `503`.
  - **Implementation shape.** `PrincipalInflight` gains a waiting acquire with a deadline. Dropping a slot hands it to
    that key's oldest waiter, first in, first out, and the immediate try-acquire that ADR-0144's cap uses is unchanged.
  - **Replays.** The claim statement decides whether a key replays, so a replay takes a share slot too.
  - **Anonymous callers.** Under authentication an anonymous caller's key is ignored and its `respond-async` runs
    synchronously, so the anonymous bucket binds no path this decision covers. It keeps the share's shape uniform
    with ADR-0144. With no authentication every caller is anonymous and exempt, as there.
- **D4. The guard is built in the hop.** When the store grants a claim, the hop constructs its guard before it
  returns: the idempotency claim guard, and the webhook replay guard. No moment exists at which the store holds a
  claim that nothing owns, wherever the request is dropped.
- **D5. The release rule.**
  - **Ordered release.** A path that gives up a claim for any reason other than cancellation releases it and waits
    for the release before it answers. That covers a refusal after the claim, a failed run and a failed operation
    create, so a retry never meets the caller's own stale claim.
    - Inside a blocking closure the release is a direct call. The wasm permit already bounds that thread.
    - In async code the release is a spawned task. The task takes a limiter permit (D2: no timeout, never refused),
      hops and releases. The caller awaits it, and the task finishes even if the request is dropped.
  - **Drop fallback.** A guard dropped without a commit or release spawns the same task and does not wait for it.
    That happens when a request is cancelled or a closure panics. With no runtime reachable, the guard releases
    inline. A guard may drop on any thread without blocking it, including a runtime worker that drops a finished
    hop's unread output.
  - **When the task never runs.** At shutdown, PostgreSQL's pending row ages out through the leader's prune and
    answers `409` until then, as a lost worker's does. The in-process table ends with the process.
- **D6. Asynchronous bookkeeping.** Starting a `respond-async` request is async. It runs:
  - the claim (D2 to D4);
  - then the quota check and the operation create, in limiter hops under the share slot.

  The quota check, the per-principal wasm slot and the create keep their order. A failure after the claim releases
  it by D5. The settle and the idempotency commit run on the run's blocking thread once the outcome is known, or
  in a finishing hop where the outcome arrives elsewhere.
- **D7. Precedence.** The share slot comes first, then the limiter permit, both within one 1 s deadline, then the
  claim. The claim answers with a
  replay, a `409` or a new claim. A new claim continues to the per-principal wasm slot, the wasm permit and the
  run. A replay or `409` holds no wasm slot and no wasm permit, as ADR-0144 decision 5 says. A disconnected
  request keeps its key claimed until its verb ends, because the guard still moves into the run.
  On the webhook path the audit reason is `quota` for the owner's share and `guard-full`, with no `scope`, for the
  limiter, both from the draft's closed set; both answer with `Retry-After: 1` and claim nothing.
- **D8. The registry is a published snapshot behind a writer mutex.**
  - **Readers** clone a shared pointer to the current map under a lock held only for the clone, then read
    without a lock. The readers are the schedule sweep, delivery's matching, the list and item reads, a delete's
    lookup and a firing's presence check.
  - **Writers** hold a node-local writer mutex from before their store I/O until they publish the next map. The
    writers are create, delete, schedule claim, outcome record, reset and reload. Each builds the next map outside
    the snapshot lock, swaps it in, and publishes before it answers.
  - **Store I/O** runs under the writer mutex and never under the snapshot lock. That includes the cap's advisory
    lock and the schedule claim's compare-and-swap.
  - **The create's count** for the in-process cap is taken under the writer mutex. A create already at its cap is
    refused from the snapshot before it takes the mutex, so a flood of refusals never queues behind a writer; the
    count under the mutex still decides every create that passes.
  - **Both locks are poison-free** (ADR-0022).
- **D9. What the registry keeps.**
  - **Writer-against-writer rules keep their spans:** a delete and a claim never resurrect a schedule, a reload
    never drops a create that completed while it ran, and a reset and a claim never bring a schedule back.
  - **Readers.** A reader can see the map from before an in-flight writer. Every writer publishes before it
    answers, so a request that follows a `201` or `204` sees the change, and a firing whose presence check follows
    a delete's `204` does not run.
  - **Lock order:** writer mutex, then store I/O, then the snapshot lock for the swap. Nothing takes the writer
    mutex while holding the snapshot lock, and no runtime worker takes the writer mutex. A create waiting for
    another node's cap lock waits on a transaction that holds nothing of this node's, bounded by the statement
    timeout, so no cycle forms.
- **D10. One path everywhere.** The claim, the limiter, the share and the registry live in the parent. The
  in-process and process-isolation backends therefore take one path, and no new variable reaches the worker's
  environment. The Mem, Fs and PostgreSQL stores take the same hops and the same registry.

## Alternatives considered

- **One hop behind the wasm permit for claim, run and commit.** It needs no limiter and has no refusal between the
  claim and the run. But a replay at the per-principal wasm cap would answer `429`, replays would wait for wasm
  capacity, and a slow database would hold wasm permits idle.
- **The blocking-read permits of ADR-0175.** A claim is a write, a listing flood would shed keyed actions, and that
  ADR's list of covered surfaces would grow to include writes.
- **Waiting for a permit until the request deadline.** It adds no refusal, but it leaves one global queue that a
  single principal can fill, and an asynchronous start has no deadline.
- **A share that refuses at once, as ADR-0144's cap does.** That would have kept every per-principal share in one
  shape. It lost because of bursts. ADR-0144's share is 64 wasm runs that last as long as the verbs do; this
  share is 4 starting hops that last milliseconds. Refusing at once would answer `429` to a healthy burst of a
  few dozen keyed calls from one client, including on the in-process stores, where a claim never waits on I/O.
  Waiting for the caller's own slot drains the burst, and other principals still never wait on it.
- **An async reader-writer lock for the registry.** No worker parks, but holds still span store I/O. The loops
  would stall for up to the statement timeout and the tap would skip deliveries. Its blocking calls panic if a later
  change makes them from async code, and it does not poison.
- **Moving only the loops' snapshot reads into blocking hops.** The loops stall the same way, and two threads park.
- **Store I/O outside the registry lock with no writer mutex.** It breaks the delete-against-claim and
  reload-against-create rules and the in-process cap count.
- **Yielding the worker inside the PostgreSQL bridge (`block_in_place`).** It panics on a current-thread runtime,
  consumes a thread per wait without a bound, and changes every store call.
- **A lock-free pointer-swap crate.** A new dependency for what a lock held only for a pointer swap already does.

## Consequences

- A guard dropped after the shutdown drain may find the runtime gone, so its release task never runs: on PostgreSQL the
  `idempotency` row stays `pending` until the prune removes it, and a retry sees `409` until then.
- At most the limiter's size of blocking threads do idempotency or asynchronous-start store work on a node, however
  many requests were dropped. Runtime workers keep serving through a database stall.
- Under a flood, keyed actions, keyed HTTP-verb calls, `respond-async` starts and verified webhook deliveries answer
  `503` after 1 s. A client that honours `Retry-After` comes back a second later.
- A burst past one principal's share (4 at the defaults) waits for that principal's own slots. Its starting hops
  run 4 at a time, which adds latency to the burst.
  - A request that is still waiting at the 1 s deadline gets `429`. A store slow enough that 4 hops cannot drain a
    burst in 1 s therefore turns the tail of the burst into `429`s, which come only after the wait.
  - A waiting request keeps its request slot (`RESTACT_MAX_INFLIGHT`) for up to 1 s, as a request waiting for a
    read permit does under ADR-0175.
  - On PostgreSQL, `RESTACT_PG_POOL_SIZE` raises the share with the limiter. On the other stores nothing raises it.
- On PostgreSQL the limiter's hops can occupy every query connection, so other store calls may wait on the pool,
  bounded by its acquire timeout, during a flood.
- A request cancelled during its claim holds the key until its fallback release runs, which takes milliseconds. A
  retry in that window answers `409`, which the idempotency rules already allow.
- Each registry write copies the live map, so the cost is linear in the node's registrations.
- A create waiting for another node's cap lock holds the writer mutex for up to the statement timeout. Other
  registry writers on the node wait, so schedule claims fire late. A finished firing waits for the mutex to record
  its outcome and keeps its firing lane meanwhile, so the lanes can fill and subscription deliveries on that node
  are delayed or skipped as queue-full. Readers and both loops' snapshot reads do not wait.
- Docs: the `429` and `503` rows and the Idempotency section of the HTTP API guide; the claim limiter and its share
  in the configuration guide, beside the blocking-read limit, as a separate bound; the postures list in `CLAUDE.md`;
  and the plugin cheat-sheets that list these answers.

## Channel reach

- **HTTP API:** a new `503` cause and a new `429` cause on keyed actions, keyed HTTP-verb calls, `respond-async`
  starts and verified webhook deliveries. The `restact` CLI prints them as it prints any problem.
- **`restact mcp` bridge:** keyed calls it forwards meet the same answers, which reach its agent as tool errors.
- **The host's `/mcp` facet** invokes without a key and never starts an asynchronous operation, so it meets no
  claim. Its behaviour is unchanged, except that it no longer stalls behind a parked worker.
- **`plugins/`:** the cheat-sheets for error codes and host configuration carry the two answers.
- **Registry change:** the snapshot is host-internal and visible on no channel.

## Residual risk

- **Cheap identities.** The share bounds a principal, not a person. Where identities are cheap, many principals
  can still fill the limiter. Their keyed calls then meet a `503`, not a stalled node.
- **Other synchronous store calls on runtime workers:**
  - the operations list, poll and cancel;
  - the quota check of data-plane writes and route-executor writes when tenant caps are set;
  - the operator reset;
  - a subscription delivery's per-event read gate.

  Once they move, a debug-build check in the PostgreSQL bridge can refuse any call made from a runtime worker.
- **Cap-lock holds.** A create waiting for another node's cap lock holds the writer mutex for up to the statement
  timeout, and firings waiting to record outcomes fill the firing lanes behind it. On PostgreSQL, where the store
  enforces the cap, the create could commit outside the writer mutex and only publish under it.
- **Lost fallback releases.** A fallback release lost at shutdown leaves a PostgreSQL key answering `409` until the
  prune removes it.
- **Write cost.** The registry's copy on write is linear per write. Measure it with the filesystem store's
  registration write cost before changing it.

## References

- Code:
  - `host/src/invoke.rs`: the idempotency gate and guard, the webhook replay guard, the asynchronous start.
  - `host/src/claim_limiter.rs`: the limiter, the share and the admission.
  - `host/src/principal_inflight.rs`.
  - `host/src/shared_state.rs`.
  - `host/src/pg/shared.rs`: the claim statement and `op_create`.
  - `host/src/pg/mod.rs`: `run_blocking` and the prune.
  - `host/src/registrations.rs`: `RegState`, `fire_due_schedules`, `deliver_event`, `create_registration`.
- Tests: `host/src/tests/idem_claim_tests.rs`, `host/src/tests/idem_runtime_thread_tests.rs`,
  `host/src/pg/rt_claim_tests.rs`, `host/src/registrations/pg_cap_tests.rs` (`pg_reg_snapshot_`),
  `host/src/tests/principal_inflight_http_tests.rs`,
  `host/src/tests/registration_read_blocking_tests.rs`, `host/src/tests/schedule_delete_tests.rs`.
- Docs: `docs/http-api.md` (Idempotency, Async operations).
- ADRs: ADR-0022 decision 6, ADR-0050 (the idempotency row of its seams table), ADR-0144 decision 5, ADR-0161 D20
  and D21, ADR-0175.
