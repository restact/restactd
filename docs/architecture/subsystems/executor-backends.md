---
slug: executor-backends
name: 'Executor and store backends: in-process vs process isolation; Mem/Fs/Postgres'
sources:
  - path: host/src/executors.rs
  - path: host/src/query_params.rs
  - path: host/src/process_exec.rs
  - path: host/src/child_wait.rs
  - path: host/src/lib.rs
  - path: host/src/worker.rs
  - path: host/src/phase_timing.rs
  - path: host/src/frames.rs
  - path: host/src/site_checks/parent.rs
  - path: host/src/site_checks/asking.rs
  - path: host/src/compile_cache/artifact.rs
  - path: host/src/compile_cache/instance.rs
  - path: host/src/compile_cache/slots.rs
  - path: host/src/boot.rs
  - path: host/src/confine.rs
  - path: host/src/confine/socket_filter.rs
  - path: host/src/store.rs
  - path: host/src/store/path_set.rs
  - path: host/src/store/rule_files.rs
  - path: host/src/store/record_scan.rs
  - path: host/src/object_log.rs
  - path: host/src/coordinator.rs
  - path: host/src/pg/mod.rs
  - path: host/src/pg/store.rs
  - path: host/src/pg/coordinator.rs
  - path: host/src/pg/shared.rs
  - path: host/src/pg/refused.rs
  - path: host/src/wasm_exec/governor_hold.rs
  - path: host/src/shared_state.rs
  - path: host/src/webhook_replay.rs
  - path: host/src/webhook_replay_fs.rs
  - path: spec/decisions/0019-process-isolation-backend.md
  - path: spec/decisions/0177-worker-confinement-under-process-isolation.md
  - path: spec/decisions/0180-workers-hold-no-compile-cache-key.md
  - path: spec/decisions/0050-postgres-active-active-backend.md
  - path: spec/decisions/0151-blob-reference-counting-and-reclamation.md
  - path: spec/decisions/0209-a-write-below-a-governing-anchor-holds-the-anchor.md
  - path: scripts/isolation-test.sh
  - path: scripts/conformance-test.sh
  - path: scripts/postgres-test.sh
  - path: host/src/identity.rs
---

# Executor and store backends

In `host/src/executors.rs`, the `Executor` trait connects HTTP handlers to verb execution. Both
implementations must give clients the same observable behavior.

- **In-process** — `WasmtimeExecutor` (see `restact-execution-engine`).
- **Process isolation** (`RESTACT_ISOLATION=process`, ADR-0019) — `host/src/process_exec.rs`.
  The parent keeps the management/state plane (deploy, registry, quotas), resolves the route and checks
  the method and then the quota, in the in-process order, and sends each invocation that passes
  as a small `WireRequest` to a fresh worker subprocess in a request frame on stdin; the worker re-execs the same
  binary (on Linux the parent's running image, not the file on disk: `boot::running_exe`) with `RESTACT_WORKER` set (`run_worker` / `build_worker_executor` in `host/src/worker.rs`),
  re-opens the parent's durable store, runs the whole composition tree, and ends with ONE reply frame on
  stdout. The host gives the executor the feature set the server advertises (it refuses a verb that
  requires another token until it has one), and the parent sends that set to the worker in
  `WireRequest`. **Worker stdout is sacred**: it carries only frames (the worker's queries, commit requests, trapped-frame forfeits, the objects it is about to mark, its requests for site-check verdicts, and its reply), and every diagnostic is `eprintln!`. An
  HTTP-shaped verb's entry, pin and checked response cross this seam too; see the isolation
  paragraph of [http-verbs](http-verbs.md).
  A worker marks itself non-dumpable (ADR-0178) first, before it reads stdin or any secret, and
  refuses to run if it cannot. The parent removes any inherited `RESTACT_WORKER_DUMPABLE` and sets it
  on a worker only when its own `RESTACT_PARENT_DUMPABLE` is true. Embedder
  registration (`HostBuilder`: native verbs, custom routes) runs identically in parent and worker,
  so native verbs resolve the same everywhere. Site checks (ADR-0221) are the exception: every hook runs
  in the parent, and the worker asks it for each verdict
  (see [Site checks under isolation](#site-checks-under-isolation)). The parent republishes a worker's captured events when it reaps
  it, and drops those on a topic deleted since just before the spawn (the bus's `deletion_mark`; on PostgreSQL also
  the log's answer). The deletion is decided again at the append, under the rings' lock in-process and under the
  log's ledger lock in the append's transaction on PostgreSQL, because the worker's events carry no seq and cannot be
  ordered against the delete (ADR-0156). The parent also drops, with a warning, an event of any kind on a topic that is not an object path.
  The parent likewise drops those, the host's own `onDelete` aside, on a topic whose authorization floor is at or above `S0`
  or cannot be read, where `S0` is a sequence value the parent reserves at dispatch (the bus counter in-process, `nextval` on PostgreSQL; 0 if the
  reservation fails), with one seq-0 `gap` to the topic's live exact subscribers on this node that can read it. The
  run's own `pending` commit counts, so an isolated verb that changes a `prop:`-read property loses its other events
  on that object and on the objects whose floor it governs (ADR-0158 D7, D10).
  A verb-side `delete` in a worker captures its `onDelete` with the object's encoded pre-delete read set as a fifth
  element of the event record; the parent republishes it as the host's own lifecycle event on an addressable object
  path, decoding the set fail-closed to an empty one (ADR-0159). It is always recorded, and the floor is not applied to
  it: the read set alone says who receives it, whoever moved the floor during the run. One narrowed to admit no one
  (over the reply's lifecycle budget, or with a missing, oversized or undecodable read set) signals one gap; the object is gone, so the gap carries the
  decoded read set and reaches only those it admits. A missing, oversized or undecodable set carries none, so that gap
  reaches nobody unless the object is re-created, whose withheld events signal their own plain gap. The parent's reply limit has room for that lifecycle budget beside the run's other
  output. A worker reduces its lifecycle events only when its whole reply would pass the limit. It then keeps every
  `onDelete` boundary, and fits read sets, bodies and the other events in capture order.
  A boundary sent without its body gets it back from the parent; one sent without its read set is the missing-set case
  above. A reply whose events are not allowed (an HTTP answer the parent's record refuses) still records it, with a read set that
  admits no one; every other event of that reply is dropped. A later event of the run on that topic is measured against the
  `onDelete`'s own seq. A `publish-ephemeral` crosses in the same list, marked as ephemeral: it reaches the parent with the
  run's other events, the parent holds it to its smaller data cap and takes it only from a verb on an object's topic, and
  one it withholds causes no gap (ADR-0233 D9). The request carries whether the parent's bus keeps history, so a delete under
  `RESTACT_DISABLE_EVENTS` still records its boundary on a durable parent. A marked anchor's tombstone is stored `pending` and reported through
  `pending_marks` like a property floor, and the parent dates it after the run (ADR-0158 D4, D11). A worker that ends with no usable
  reply reports nothing, so the parent dates the objects its `mark` frames named instead. The boundary
  reaches the bus only after the store delete, so a worker killed in between loses the event; the `pending` tombstone
  keeps replay closed only for a marked anchor's descendants.
  On PostgreSQL a subscription claim decides the topic's deletion under the claim's own lock, after taking the log
  tables the reset's `TRUNCATE` takes first, and the node whose claim advanced the cursor logs a pre-delete skip.
  A stream opened when the log head cannot be read is refused `503`.

  **A worker that cannot read the store answers instead of exiting.** When its restore cannot list the deployments, or the root route's code cannot be read (a fenced record, or, in a worker, the check at invoke that replaces fencing at restore; see `restact-execution-engine`), or it cannot open the store or build its executor (a page-token key it cannot read, a format stamp it refuses), `run_worker` replies with a typed error carrying `WireResponse.store_fault` (`ReadError` or `Missing` for that code, `ReadError` also for a worker that could not start on the store, `ListError` for a restore that could not list, which has a detail of its own). The field is internal wire only: only the worker host sets it, never a guest or error text, and a fenced hook or composed child cannot set it. The parent maps it to the same `Busy` or `Unavailable` the in-process executor returns, with its own fixed detail, so both backends answer the same 503 and the raw store error stays on the worker's stderr. A typed reply also releases an `Idempotency-Key` claim and the webhook replay guard, so a retry is accepted. A broken spawn still ends without a reply, and its outcome is unknown: a request the worker cannot use, or a store location that is missing or that the database URL rules refuse. So does a worker that cannot take the cross-process write locks, a missing or invalid `stripe.key` included: it refuses to start.

  **A worker reserves no instance pool.** `StoreRole::IsolationWorker` takes an engine on the on-demand allocator (`default_engine` in `wasm_exec/lifecycle.rs`); the server's is the pool, sized for the in-flight cap times `MAX_DEPTH`. The allocator is not part of the engine fingerprint, so an artifact of either opens in the other, except in the shapes only a pool refuses (two memories or tables in one module, a first memory over the ceiling). The parent therefore opens an entry on its own engine before it stores it, and again at the first ask for that component after a start (`ArtifactServer::vet`), since the entry can come from a start with other limits. A refused entry never reaches a worker. `HostState`'s limiter holds what one store may create, its table elements and the operator's memory ceiling, the same on both (ADR-0018). Only the server counts what each account's frames hold of the pool (`wasm_exec/pool_share.rs`): a frame's memories and tables are taken before it starts and given back after its store is dropped.

  **A busy host's retry time crosses as a typed value**, `WireResponse.busy_retry_after`: the worker sets it only from its own `InvokeError::Busy`, and the parent rebuilds that error, so the `503` carries `Retry-After` on both backends. A verb that returns `unavailable` itself cannot set it.

  **A refused write of a declared property crosses as a flag** (ADR-0020), `WireResponse.property_refused`: the worker sets it when the root verb itself was refused. The parent only uses it to decide that an ordinary keyed call stores the refusal; the answer comes from the reply's code either way.

  **A failed verb crosses as a typed value** (ADR-0214), `WireResponse.failure`: bounded fields that the parent cuts and checks again (`Failure::from_wire`), dropped when its kind does not match the reply's code, after a timeout and on a refused reply. For a trap or a script error the parent writes `detail` from its own table (`worker_detail`), whatever the worker wrote, and a failed exchange answers a fixed sentence while the cause goes to the log. The parent decides from its own registry who may see the text, but it cannot tell a worker that named another verb with that verb's true hash, claimed it was not on lent authority, or gave a false owner for it; a worker that has escaped the guest already writes the call's output.

  **A worker's environment** is built by `worker_command` with `env_clear`, then filled from three places: the
  allowlist (`WORKER_INHERITED`, plus `WORKER_INHERITED_PG` for a PostgreSQL parent), the variables the command sets
  itself (the data directory, delegation, the ancestry guard, the object and storage caps, the WASI caps) and the
  parent's trace parent. Values a worker needs but whose settings it must not hold travel in `WireRequest`: the
  resolved connector prefix, which the worker installs on its engine before it runs the
  verb, so the born-governed rule and the refusal of a verb's write under the prefix decide the same way in both backends. The worker re-runs
  `configure_host`, so a variable that function reads must be allowlisted (`RESTACT_DEMO_NATIVE` is). A test in
  `process_exec.rs` fails on any environment name a worker-path module reads that is neither allowlisted, handed
  over nor listed as parent-only with a reason.
  `RESTACT_WORKER_PHASE_TIMING` (`phase_timing.rs`) makes the parent and each worker log one `restact-phase` line per
  phase of an isolated call, an `INFO` event on the `restact.phase` target, for `scripts/bench-isolation.sh`; it is
  off by default and never writes to stdout.

  **A worker's confinement** (ADR-0177, `confine.rs`, `confine/socket_filter.rs`) is decided once at boot and handed
  to every worker in `WireRequest.confinement` as `Undecided`, `Skip` or `Apply(plan)`. `ProcessExecutor::new` starts at
  `Undecided`, which a worker refuses, so an embedder that never decides gets no unconfined worker. Boot builds the plan from
  the configuration (`boot::plan_worker_confinement`): the store directory `<data-dir>/store` or, on PostgreSQL, the URL's port
  plus the files the connection names (its unix socket, TLS files and password file); the system library paths, read-only; the loader's library cache; `/proc/self` read-only; `/dev/urandom`. No rule carries execute, so no program file can be run by path. Landlock does not path-check a memfd, so the seccomp filter refuses `execve` and `execveat`, along with `ptrace` and every new process. Threads start: `clone` passes with `CLONE_THREAD`, and `clone3`, whose flags a filter cannot read, answers `ENOSYS` so that glibc falls back to `clone`. The plan names neither the host binary nor the compile-cache root. A secret path (the secrets files,
  the compile-cache root with its key file, `identity.key` and `identity.key-id` at the data-directory root) overlapping any of those grants (one lies beneath the other) refuses
  boot, unless confinement is `off`. The plan is resolved once, at boot, and travels in `WireRequest.confinement` beside `WireRequest.parent_pid`. A probe child then applies the real plan, and `RESTACT_WORKER_CONFINEMENT` decides from its result: `required`
  refuses, `best-effort` drops the socket filter and then the whole plan with a warning, `off` skips all of it. The boot
  line names the Landlock ABI, the rights that are on and what stays open.

  A worker runs this sequence while it is still single-threaded: `PR_SET_PDEATHSIG`, `oom_score_adj` 1000 (written
  first, since a non-dumpable process cannot write its own), non-dumpable, reading the one request frame (size-bounded, so an oversize header exits it before confinement), a strict check that its
  parent is the pid the request names (`spawner_alive`, which with the parent-death signal keeps a worker from outliving the server), a refusal if more than one thread exists, the Landlock domain, then the seccomp
  filter (sockets, exec, `ptrace` and new processes) on every thread. The
  data-directory lock is close-on-exec, like every descriptor the server opens, and startup marks every inherited
  descriptor from 3 up close-on-exec too (`host/cwasm/src/inherited_fds.rs`, ADR-0119 D7), so a worker holds only 0 to 2. The filter refuses every socket for a
  filesystem or in-memory worker; a PostgreSQL worker keeps unix, TCP and UDP sockets. `socketpair` is limited to
  `AF_UNIX`, and `io_uring` is refused for all. Refusals return `EACCES`, except that `clone3` returns `ENOSYS`. A syscall from a foreign architecture is
  killed by the filter's architecture check, which no code in the worker reaches. The worker's code spawns no child: the server's compile child gets its own domain from the same decision (see [compile-cache](compile-cache.md)).

  **A worker's components** come from the parent, never from the cache or a compile (ADR-0180, `frames.rs`,
  `compile_cache/artifact.rs`). The parent writes one `Request` frame and keeps stdin open; the worker, once confined,
  sends `Query` frames on stdout, one outstanding at a time, and ends with a `Reply` frame. Before it writes an atomic
  batch it also sends a `Commit` frame and waits for a one-byte `Answer`. The parent serves the exchange on the
  request's thread, with a deadline of the spawn time plus the worker timeout, and answers each query with an `Answer`
  frame. It grants a commit only before that deadline and with a full 5 s grace left, and a grant moves the deadline
  to the request plus the grace, never past the original plus 10 s. A refusal, or any fault on the channel, makes the
  worker discard the batch before writing; a worker killed at the moved deadline is logged as a commit overrun. Frame lengths are checked against a per-type cap from the five-byte header before anything is
  allocated. An answer, which only the parent writes, is read into one buffer of its length; any other frame's buffer grows by at most what has arrived. The only query kind served is `artifact`, `{sha, fp, left_ms}` (`left_ms` is the time the worker's call tree has left): the parent returns the component's cache entry
  re-tagged under K_b, or a compile outcome the worker maps to the error the in-process path would give; a bad sha or a
  different engine fingerprint is refused. A worker may ask at most 256 times per request, and request a commit at most 1024 times. For each trapped frame of the request's own tree it also writes a `Forfeit` frame (eight bytes, the fuel that frame left unmeasured, ADR-0022 item 12) with no reply; no count is capped, the parent tallies the figures saturating, and it charges them, added to the root fuel limit, only when it kills the worker: a reply's measure already includes them. Before it stores a `pending` mark it writes a `Mark` frame (the object's path, once per object, at most 1024 of them) with no reply either; the parent keeps at most 1024 and reads them only when it has no usable reply, once the worker is gone and the reader has read what the pipe still held. The reader stops tallying 250 ms after the exchange ends, so a process that escaped the worker cannot hold it. The request carries K_b
  (`artifact_key_b64`, generated once per boot and held in memory) and `artifact_answer_cap`, the largest answer the
  worker accepts. It carries no cache key, no cache root, no compile limits, no pool size and no instance id, and
  `worker_command` starts from an empty environment, so no `RESTACT_COMPILE_*` variable reaches the worker. A broken exchange
  ends the worker, and the parent reaps it and answers by cause. The deadline answers a timeout. On EOF without a
  reply (a crash, or an answer lost after the write committed) the parent waits up to the deadline for the worker to
  exit, so a worker still running is not cut early, and answers `internal` once it has exited, or a timeout if it is still running then. Any other
  fault (an unknown frame type, a wrong id, an oversize query frame, a stray write on stdout, a query past its cap) kills
  the worker at once and answers `internal`; an oversize reply is refused from its header and answers the
  over-limit error. The parent's own compiles draw from its `slots/<id>/compile-<i>.lock` pool (ADR-0164 D4;
  `compile_cache/{instance,slots}.rs`), which no worker touches.

  `WireResponse.fuel_audience` accompanies the worker's fuel total only for a measured request
  tree. It tells the parent whether the original caller owned every resolved frame. Without that field
  the parent uses the total for accounting alone. A delegated report also needs the defining routes
  and code hashes from the worker, so the parent can apply ADR-0214 to each one (ADR-0235).

  **The end of a call.** Once the parent has the reply it waits for the worker to exit, since that exit proves the
  worker's store writes are complete (ADR-0077), up to the deadline. `child_wait.rs` holds the wait: `pidfd_open` and
  `poll` on Linux, so it ends as the worker does, and where those are refused or missing a `try_wait` after pauses of
  0.1 ms doubling to 5 ms. The deadline kill, the exit status behind the exit class and the `ReapGuard` are the
  caller's. The worker, for its part, does not free all of its executor: once it has replied,
  `leave_to_process_exit` leaves the registry, the engine with its instance pool and the filesystem store's index to the
  kernel. The rest drops as usual: the identity key and K_b are wiped, an embedder's native handlers run their `Drop`, and
  the PostgreSQL store and coordinator release their connection pools (`Store::must_drop_at_exit`), whose runtime shuts
  down in the background. The worker then returns through `run`, so its last phase line and the telemetry guard
  still run. A worker that panics or returns early, before that point, drops everything.

  **A worker's loaded-component bound** is the parent's. The parent reads `RESTACT_LOADED_COMPONENTS_MAX_BYTES` once at
  boot and builds the worker request in one place, which carries it as `WireRequest::loaded_components_max_bytes`
  (512 MiB when the field is absent); the worker's environment allowlist does not name the variable, so a value the parent holds never reaches it. The worker
  builds its cache from the wired value without the floor check, with one key (the request's principal), so the same
  charge rule bounds what one request's tree keeps loaded. The parent itself keeps loaded only the pinned runners and the
  data-plane hook trees (the writer's key), because `set_warm_on_deploy(false)` stops its deploy from loading an
  upload it will not run; every invocation and capability-write hook runs in a worker (ADR-0168, `wasm_exec/pre_cache.rs`).

`Executor::query_refusal` (ADR-0207) keeps the undeclared-query refusal in step: the in-process executor answers it from its registry and quota ledger, and `ProcessExecutor` delegates to its parent-side `inner`, so no worker round trip is made and both backends answer alike.

Storage is the `Store` trait in `host/src/store.rs` (property values are typed `serde_json::Value`s, ADR-0136): `MemStore` (ephemeral), `FsStore`
(`RESTACT_DATA_DIR`, files under `<data-dir>/store/`: `blobs/` (content-addressed, reference-counted since ADR-0151), `deployments.json`, per-object `state/` (a reset renames it to `state.wiped/` in one step before it removes it, and an open by the server or by an offline command that writes removes what an interrupted one set aside), the
`objects.log` path index, an append-only log (`host/src/object_log.rs`, ADR-0218): a write appends one checksummed record under the index lock and applies it to the process's own set without reading it back, the set is kept in chunks (`host/src/store/path_set.rs`) so a write under a running listing copies only the chunks it changes, a parent reads only the new lines, a worker loads the log before its verb's clock starts, only for a tree that can reach it (`tree_may_use_index` in `wasm_exec.rs`, `Store::prepare_index`), leaves `registrations.json` unread, and reads `grants.json` only where a deployed verb was saved by a delegated agent to run as its owner or as a hook, and only the server's store rewrites a log that deletes dominate or whose appended creates have outgrown the part last rewritten, also checking when it reaps a worker), and `PgStore` (`host/src/pg/`, `RESTACT_DATABASE_URL`, ADR-0050 —
active-active, advisory-lock-serialized writes, leader-elected prune). Per-key write locks are a
fixed striped array (`coordinator.rs`) whose key-to-stripe hash is keyed (`store/locks/stripe.key` under
`RESTACT_ISOLATION=process`, else a random per-process seed); Postgres keeps a striped array of its own for its
per-node snapshot-read locks (`pg/coordinator.rs`; its cross-node write locks are advisory
locks; `Coordinator::spans_nodes` is true only there, and those advisory locks also serialize
verb-management writes, `management::verb_section`, restact#204).

A read that needs two records as of one moment (an object's row and a `shared` record) is one statement on
PostgreSQL, and goes through `Coordinator::read_settled` elsewhere. The in-process and file-lock coordinators keep a
counter per stripe that `with_locks` makes odd as it starts and even as it ends; a read that finds the same even
count before and after had no save beside it, so reads do not wait for each other. It takes the stripe lock when
the count keeps changing or stays odd. Under the file locks the counters are `store/locks/marks`, which every look
opens by path. The server makes a missing or short file with every count at 1, which sends reads to the lock. A
writer that cannot move a count removes the file, and reads take the lock until the next server start; if it
cannot remove it either, the save is refused before it writes.

A verb's snapshot takes its stripes once each, in ascending order, through `lock_set_for`, and holds them until it has read the ancestors for inherited values. It takes none where they exclude no writer (`Coordinator::snapshot_locks_exclude_writers`, true in-process, false on PostgreSQL and under the file locks).

With policy inheritance on, a write that makes an object newly governed by a marked anchor also holds that anchor
through `Coordinator::with_locks_shared`, in the same sorted acquisition as the object's key, taken on a second pass
once the first has found the anchor (`wasm_exec/governor_hold.rs`, ADR-0209). With the ancestor-creation guard also on,
a creation holds its missing parents the same way, up to that anchor; past 4 segments they fold into the path's 4-segment
prefix, which a creation with a marked `$policy` that deep holds exclusively. PostgreSQL holds shared keys with
`pg_advisory_lock_shared`, so creations below one anchor or missing parent do not wait for each other; the other
coordinators keep the default and take them exclusively.

Inside a management section the PostgreSQL executor re-reads its held key with `Executor::refresh_held`
(no reconcile mutex, no floor), or `refresh_held_repairing` when the request may repair a verb whose stored code
is lost (ADR-0155 D4), and resolves wildcard definitions before the section with
`Executor::refresh_definitions` (internal traits, not part of the embedding API). A write that an operator reset
refuses re-reads no held key (ADR-0047). The
definition refresh lists candidate routes through `Store::deployment_routes(prefix, verb)`, a default
method that PostgreSQL overrides with an index-only range scan (restact#1177, #1167; ADR-0108 D11).
On a multi-node host a property save and the `propertyOverlaps` list read other verbs' uploaded declarations,
with each verb's owner and read policy, through `Store::visit_declarations`: one record at a time by default, and
on PostgreSQL in batches by route that select only those members (ADR-0220). A single-node host reads its registry.

The test harnesses that prove "both backends" are shell scripts: `scripts/conformance-test.sh`
runs the conformance suite twice (in-process + process isolation; its `postgres` leg does the same against a PostgreSQL
store, only when named), `scripts/isolation-test.sh`,
and `scripts/postgres-test.sh` (two nodes + isolation; needs Docker).

## Blob reads are bounded

`Store::get_blob_bounded(sha, max)` is the only blob read and has no default: it answers `Found`, `Missing` or
`TooLarge { len }`, and refuses an oversize blob before reading it (`FsStore` measures the open descriptor and
reads at most `max + 1` bytes; `PgStore` runs `BLOB_BOUNDED_SQL`, which sends no bytes for an over-max row;
`MemStore` compares the length before it clones). `FsStore` opens a blob without following a link and treats a
link or a non-regular file as an integrity fault. Callers pass a class, not a number: `read_blob(store, sha, class)`
takes a `BlobClass`, whose ceiling is the largest write cap that can store that kind (`Component`
`MAX_MODULE_BYTES`, `Source` `MAX_SOURCE_BYTES`, `Data` `RESTACT_MAX_BLOB_BYTES`), and maps `TooLarge` to an
integrity fault carrying the stored length (`blob_oversize_len`), so each call site treats an oversize blob as
it treats a corrupt one and the length reaches only the log. The data step bounds its read by the lower of the
caller's cap and the `Data` ceiling, the only caller that passes a number. A process-isolation worker opens its own store through the same
implementations, so it has the same bound.

## Blob reference counting and reclamation (ADR-0151)

The store deletes binary object values when nothing references them. The `Store` trait
separates writes, repairs and cleanup.

- `put_data_blob(sha, bytes, pin)` pins the blob before writing and replaces stored bytes that
  fail their hash check. For code, `put_blob` marks the blob as code.
- `repair_code_blob(sha, bytes)` replaces stored bytes that fail their hash check when the same
  code is redeployed or a runner is registered. The ordinary `put_blob` never checks the stored bytes.
- `release_blob_pins(scope, tree)` releases pins. The repair and test method `recount_blob_refs()`
  has no production caller.
- `reclaim_unreferenced_blobs()` runs at filesystem startup and does nothing on Mem or PostgreSQL.
- `discard_writer_temp(pid)` removes a dead worker's half-written files on the filesystem store.

A pin identifies a `(scope, tree)` pair. The scope belongs to the process or, for an isolated
worker, comes from the parent's `WireRequest.blob_scope`. If the tree pinned anything,
`run_tree` releases its pins on drop. A killed worker cannot report what it wrote, so the parent
releases the worker's entire scope after reaping it, regardless of how it exited. If a kill,
signal or failed exit could have interrupted a write, the parent also removes the temporary files.

- **Fs:** counts live in `blob-refs/<sha>.json` and the per-scope pin index in `blob-pins/s<scope>/<sha>`,
  both derived, written under the index flock and rebuilt at boot. A release writes the meta or reclaims
  before it removes the index entry, so a kill leaves an entry the parent's scope release still visits.
  A worker killed inside a write leaves a `.tmp` file in `blobs/`, the store root (the object index and
  the owner tallies), `state/` or `blob-refs/`. The parent removes a dead worker's temp files in `blobs/` and the root by
  the pid in their name. It then clears `state/` and `blob-refs/` of temp files, at most once in 10 minutes because
  `state/` holds a file per object: every write there holds the index flock, so under the exclusive flock
  each one is a leftover, whatever its pid. No timer runs it: a file it misses, because the flock was busy or the
  10 minutes were not over, waits for the next killed worker or the restart. A batch's shadow (`….json.shadow.<pid>.<n>.tmp`) stays until boot,
  because it can be the only copy of a row (ADR-0184). The boot pass removes the leftovers in `blobs/`, the root
  and `state/`. A temp file that cannot be removed is a warning,
  never a boot failure. A live checkpoint creates `store/locks/blob-reclaim.hold`, which every reclaim
  path obeys until the copy ends.
- **PostgreSQL:** the tables `blob_refs` and `blob_pins` (migration 0014) are kept by triggers on
  `object_attrs` and `deployments`, so an older node's writes are counted too. The write path takes an
  advisory path lock, then the rows, the owner counts and the `blob_refs` rows, in that order. It then writes the rows of
  the set in one upsert, or in several where a path repeats or the rows are large (`upsert_runs`).
  A release or the leader's pin prune deletes the pins and reclaims in one transaction, locking the
  `blob_refs` rows first as a pin writer does, so a process killed part-way leaves its pins, never an
  unpinned blob nothing visits again.
- **Mem:** a `blob_meta` map under its mutex.

Every `Store` wrapper must forward the five methods that lack trait defaults.

**Children listing.** `Store::object_children(parent, after, limit)` lists one object's direct children in byte
order, for a verb's `shape`. Mem and Fs skip-scan their sorted path index; PostgreSQL uses the partial index
`object_attrs_parent_path` (migration 0021) over keys of at most 1,024 bytes. Store-parity tests pin that every store
returns the same children in the same order.

**Paged reads.** A listing or query takes sort keys from `Store::page_keys` and records from `Store::load_rows`,
which stops after the record that passes its byte limit and fails once the call's deadline has passed.
With an empty prefix `page_keys` leaves out the host's own keys, which start with `@`, so they count towards no page.
The caller says what it wants of each record: all of it, or every name, every `$` member and the values of the names it
gives (`Want`). For any other member the row says that it is stored and whether its value names the caller's subject,
which is what a `prop:` matcher asks (ADR-0042). `FsStore` reads the file and skips those values:
`store/record_scan.rs` checks them as JSON without building them, and a record it does not take is parsed by
`serde_json`, which decides what is damaged. PostgreSQL leaves them out in SQL, and `MemStore` leaves nothing out. The
byte limit counts the values asked for, so it falls at the same row on every store. The object listing and a verb's `shape` name their members; a verb's `query`, the walk below a governing
anchor and a row that a site check judges load whole records. Code above the store that needs a value the load left out
fails with `unavailable` and never treats it as absent. `Store::query` returns whole rows and serves the replay
floor's scan. A row carries a `Record`. `MemStore` hands out the record it holds, shared, so a listing copies only
the readable values its projection keeps, and it copies them without the lock of all objects. A write puts a new
record in the map and never edits one. The size estimate is kept with the record.

**Access rules above an object.** `Store::get_rule` answers the part of a record that what is below it is judged by.
`MemStore` takes it from the record without a copy of the rest. `Store::get_rules` answers all the ancestors of one walk
in one PostgreSQL query, as of one moment. It leaves out a farther record whose rule is over 16 KiB or takes the whole
record, and the walk asks for that one when it gets there. One page asks for at most 4,096 rules ahead this way, and for
each further one when its walk gets there. `Store::get_rules_beside` adds the whole record of one more path
to that query, and a store that cannot answers without it. `FsStore` keeps the last few rules with their state files open
(`host/src/store/rule_files.rs`) and uses one again only while the path still names that file, unchanged. This holds
across processes, an isolation worker's included, because every write puts a new file in the place of the old one. A
file it has not kept is parsed whole, so a damaged record fails the read here as it does in `get_attrs`.

**Storage residency cap (ADR-0152).** `RESTACT_QUOTA_STORAGE_BYTES` caps the bytes each owner holds, kept
beside the object count: `{owner:{n,bytes}}` in the Fs `object-counts.json` (an old-format or missing
file is rebuilt under the lock) and a `bytes` column on the PostgreSQL `object_counts` (migration 0018).
Under process isolation the parent resolves the value once and passes it to every worker; a worker
without it refuses to start. A verb's in-flight bytes are tracked per tree on the tree's `CallStack`
inside the worker, so the check at the call refuses with guest code `quota` before the commit. A lifecycle hook's tree
is linked to the tree that fired it, on the same thread, and its check also counts what that tree has staged and not
stored. Each write or removal of a binary value marks the path in both before its hook runs (`mark_blob`), and a Wasm
or native frame releases its holds after its commit was attempted or skipped (`CallStack::end_frame`).
Under an object cap the `CallStack` also holds a ledger of pending creations: for each frame waiting on a composed
call or on a write that can fire a hook, the paths it leaves a set at and their owner, so what runs below counts
them (`CallStack::pending_creations`). A lifecycle hook's tree shares the ledger of the tree that fired it, on the
same thread. Each object write and delete marks its path there before its hook runs, so the check reads no record,
and a host without a cap records nothing.

## The webhook replay guard (ADR-0161 D21)

The guard sits behind `SharedState` (`webhook_claim`, `webhook_start`, `webhook_accept`,
`webhook_release`, `webhook_replay_fill`) and follows the store type. `host/src/webhook_replay.rs` holds
the shared rules: the holder token, the caps, and `ReplayTable`, the exact in-memory count. The owner's
own cap is tested before the host's, and an identity already present answers before either.

- **Mem:** a `ReplayTable` under a mutex. A pending claim never lapses; it ends with its outcome.
- **Fs:** the same table plus `webhook-replay.log` at the data-directory root (`host/src/webhook_replay_fs.rs`), loaded and
  compacted when the parent builds its `SharedState`, never in `FsStore::open`, so a worker leaves it alone.
  Pending claims are not written, so a restart forgets them.
- **PostgreSQL:** the `webhook_replay` table (migrations 0019 and 0020). Every time is the database's `now()`:
  a claim stamps `lapse_at`, the start re-stamps it for the holder only, and a node whose claim was lost
  finds no row to update. The caps use counts cached for at most ten seconds plus the node's own claims. The
  prune job deletes an accepted row on its own `retain_until`, and a pending row only once its lease has lapsed too.
- **Claim capacity:** `SharedState::claim_capacity()` sizes the node's claim limiter, which bounds the blocking hops that claim
  and release idempotency keys and replay identities, and that start an asynchronous operation. Mem and Fs take the trait default (16); PostgreSQL returns its query pool's
  size (`RESTACT_PG_POOL_SIZE`), since a claim hop holds one query connection.
- **Idempotency claims on PostgreSQL** have no lease. A pending row older than `idem_live_secs` (the webhook lease, the
  request timeout and a margin) reads as an unknown outcome, and the prune removes a pending row only past both that
  bound and the retention. A claim the store cannot answer for is `IdemOutcome::Unavailable` (`503`, nothing runs),
  never `InProgress`.

`reset` keeps the guard on every store, since forgetting accepted identities would reopen replay.

## Site checks under isolation

Every hook of an embedding application runs in the parent (`site_checks/parent.rs`); the worker holds none
(`site_checks/asking.rs`). On a host with registrations the parent sends a `CheckedRequest` frame in place of
`Request`: the request plus each registration's scope, hook type and skipped kinds, and the site's check time, which
the worker uses only to know when to ask. The worker sends a `Judge` frame for a covered result, before any commit request,
or a `Prepare` frame for a prepared call, and waits for the `Answer`. A preparation's predicate stays in the parent
under a ticket. A frame names no principal: the parent takes the request's own, or looks up the registrant of the hook
route named.

The parent runs each hook on a thread of its own, so it can kill the worker while a hook blocks; that thread keeps the
wasm permit and the principal's slot until the hook returns. It reads the root result's kind from its own record before
it spawns, keeps what the hooks accepted for the root, and answers `500 internal` if the reply differs where a check
judges that kind. A worker whose own builder has registrations refuses a plain `Request` before any guest code.

## The write scope under isolation (ADR-0187)

The invocation write scope (`Restact-Write-Scope`, see `restact-execution-engine`) bounds every write of a call tree,
so a worker, which runs the whole tree out of process, must hold it. `WireRequest.write_scope` carries the tree's scope
as its canonical text (`WriteScope::wire_text`), filled in `wire_request` from the thread-local hand-off beside `actor`,
and absent for an unscoped request, so an unscoped request is byte-identical to one sent before the feature and an older
payload reads as unscoped. `run_worker` re-parses it (`write_scope::from_wire`) and sets it around its invoke with
`with_invoke_write_scope`; `run_tree` then derives the scoping caller's subject from the principal the worker rebuilt, as in
process, so the checks are the same code on both backends. Text the worker cannot parse is refused like a failed restore
(a typed `internal` reply, with no store-fault tag): the verb never runs unbounded. No environment variable is involved,
so the worker allowlist is untouched.

## Lent authority under isolation (ADR-0196, ADR-0197)

A schedule or subscription firing lends its registrant's authority to its target, so the root frame of a firing is
lent in a worker as in process. `WireRequest.firing` carries that fact: `wire_request` fills it from the thread-local
`delegation::in_firing`, which `registrations::fire` sets around its one `Executor::invoke`, and it is omitted when
false, so any other request is byte-identical to one sent before the rule. `run_worker` re-establishes it with
`with_firing` around its invoke, and `tree_origin` reads it at the two invoke entries and hands the origin to
`run_tree` for the root frame. `WireRequest.firing_target_owner` carries the owner pinned at the registration's create
(`RegistrationRecord.target_owner`) the same way: `wire_request` fills it from `delegation::firing_target_owner`, which
`registrations::fire` sets around the invoke, it is omitted when absent, and `run_worker` re-establishes it with
`with_firing_target_owner`; `run_tree` puts it on the root frame's `CallerCtx.pinned_owner`. A hook tree needs no member: its
origin is passed by `fire_hook`, which runs in the process that made the write. The writer check reads
`DeployedVerb.code_writer`, derived from the stored record's `code_full_authority` and `code_written_delegated`
members when the registry indexes it, in the parent and in every worker; the reach check before it reads
`DeployedVerb.call_owners`, from the record's `call_owners` map, which a worker indexes the same way. The store keeps
all of them in the record's JSON.
No environment variable is involved.

## Refused subjects under isolation

The server alone reads the list of refused subjects, from the data directory's file or the PostgreSQL table
(`refused_subjects/reader.rs`, `pg/refused.rs`). `wire_request` puts the names the call tree holds in
`WireRequest.refused_subjects`, omitted when there are none, and `run_worker` holds them for its thread. A worker reads
neither the file nor the table, so both backends answer alike.

## Identity under isolation (ADR-0173)

The worker computes pairwise subjects itself with the same `identity::Host` code as the in-process backend, because it
meets frames of owners the parent cannot know in advance. `WireRequest` carries the identity key (`identity_key_b64`,
on stdin like the artifact key, never in the environment), `identity_disclose_real` and `identity_claims`; the key
is absent when the host discloses, and the worker never loads it from the store. A request without these fields fails
closed (`subject()` traps). The key is one 32-octet value per store (a `Mutex<Option<…>>` in Mem, `<data-dir>/identity.key`, beside
`store/` because only the parent reads it, and `store/identity.key-id` on the filesystem, the `host_keys` rows on PostgreSQL). A store that
holds data but has no key refuses to boot until `restactd identity-key create` runs or disclosure is set. The store also records the identity mode (`store/identity.mode`, a PostgreSQL `identity_mode` row); data written under a mode that differs from the configured one refuses until `restactd identity-key mode` runs.
