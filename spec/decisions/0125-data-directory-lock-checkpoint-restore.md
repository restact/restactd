---
status: accepted
amends: [47, 48]
summary: >-
  A filesystem host holds an exclusive flock on its data directory. restactd checkpoint copies a
  stopped store under that lock or asks the live server through POST /admin/checkpoint; restactd
  restore replaces a stopped store in place and can roll back. Checkpoints and resets share one
  admin-operation lock and refuse each other with 409, and a snapshot gets its name only when whole.
---
# ADR-0125 — The data-directory lock, checkpoint and restore (restact#508, restact#522, restact#551)

Amended by [ADR-0151](0151-blob-reference-counting-and-reclamation.md): D2's reference closure now rests on the reclaim hold a live Fs checkpoint keeps, not on blobs being write-once.
Amended 2026-11-17 (worker confinement, restactd#1512 and #1579): D1's workers no longer inherit the lock descriptor; they die with the server.
Ruling (Christopher Byrd, 2026-11-18): this D1 amendment is approved as written. The lock drops a moment before the parent-death signal lands on Linux, and off Linux a worker lives to its wall-clock budget; both are accepted residuals.
Amended by [ADR-0173](0173-pairwise-caller-identity.md): D3 step 2's list of entries a data directory without a store may hold gains `identity.key`; a checkpoint carries `store/identity.key-id` and `store/identity.mode` but not the key, and a restore leaves the live key in place.
Amended 2026-11-17 (#1512): the store's artifacts are under `<data-dir>/store/`, so a snapshot, the restore staging directory and `pre-restore-<ts>/` mirror the data directory (D3), and `verify_store_root` takes the store root.
Amended by [ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md): the filesystem replay guard's file is a store artifact that checkpoints and restores carry.
Amended by [ADR-0218](0218-object-index-append-only-log.md) (2026-12-22): `objects.log` replaces `objects.json` in D2's copy order and D3's artifact list. A live checkpoint copies it under the shared index lock, the verifier reads it with the log's own reader, and a snapshot of the `restact-fsstore/2` format is refused too.

Proposed 2026-10-21, from the command-line design of 2026-10-20. Accepted 2026-10-27.
The lock (restact#508), the commands (restact#522) and D5's admin-operation lock (restact#551) are
built. [ADR-0124](0124-restactd-command-line.md) holds the rest of the command line. Amends ADR-0048
(the live copy order, the offline path, how the endpoint's copy runs, and how a snapshot is named while it
is written; D2, D5) and ADR-0047 (a reset is refused while a checkpoint runs; D5). No feature token and
no discovery change: the commands run on the server's machine, and the two admin endpoints change only
behind their existing gates and tokens.

## Context

ADR-0048 gives a live copy of a filesystem store through `POST /admin/checkpoint` and a restore by
hand. Operators also want a copy taken while no server runs, and a command that puts one back.

Five store problems come with that:

- Nothing stops two servers, or a server and an offline tool, from opening one `RESTACT_DATA_DIR`.
  The ADR-0072 stripe locks serialize object writes between a parent and its workers, but they say
  nothing about who owns the directory, and a second process writing behind a running host leaves
  that host serving stale caches (the deployment manifest, the object index).
- `FsStore::checkpoint` copies `blobs/` and `state/` before the index files, so a deploy that lands
  between the blob copy and the manifest copy leaves a snapshot whose manifest names a blob it
  lacks.
- Nothing orders `POST /admin/reset`, which deletes blobs, against a live copy (restact#551).
- The endpoint's copy runs inside its request, so when `RESTACT_REQUEST_TIMEOUT_MS` (default 60
  seconds) cuts the request, the copy loses its stamp, its prune and its `checkpoint-finished`
  event.
- A copy cut off for any reason leaves an unstamped `checkpoint-*` directory, and `prune_old` counts
  it against `RESTACT_CHECKPOINT_KEEP`, so a run of killed checkpoints can push every good snapshot
  out of retention.

## Decisions

### D1. One server per data directory

A filesystem host holds an exclusive lock on `<data-dir>/locks/data-dir.lock`, beside the ADR-0072
stripe files.

- The lock is a non-blocking exclusive `flock`, through std's `File::try_lock` or the `rustix` call
  `coordinator.rs` already makes. No `unsafe`, no new crate.
- `locks/` is not a store artifact (the store's own lock files are in `store/locks/`). A checkpoint does not copy it, `POST /admin/reset` does not
  remove it and a restore does not replace it.
- A serving restactd holds the lock for its whole life. It takes it in `open_backends` before
  `FsStore::open`, so the lock is held before the first write. Each offline command (`checkpoint`
  on its offline path, `restore`, and later an offline `reown`) holds it while it works.
- The process-isolation worker, an in-memory host, a PostgreSQL host (ADR-0050's advisory locks
  cover its nodes) and `restactd audit ancestry` (ADR-0124 D1) take no lock.
- Under `RESTACT_ISOLATION=process`, a non-directory standing in `locks` (the create fails with
  `AlreadyExists` or `NotADirectory`) exits through the coordinator's own fatal pair (ADR-0072), in
  its words. Any other failure to create `locks`, such as a permissions error, is the
  cannot-open-data-dir pair with its "fix the directory's permissions" advice, in both modes.
- Workers do not hold the lock. The descriptor stays close-on-exec, so a worker has no handle on
  it: Landlock does not mediate an open descriptor, and an escaped worker holding one could
  `flock(LOCK_UN)` it or rewrite the holder text. Each worker instead dies with the server: it sets
  `PR_SET_PDEATHSIG` to `SIGKILL` first thing and exits if its parent is no longer the process that
  spawned it, so no writer outlives the server that holds the directory (Linux; elsewhere a worker
  ends at its wall deadline). A worker is spawned from the thread that serves the request and that
  thread waits for it, so the signal never fires early. A killed server therefore frees the
  directory within a moment, not after the longest verb budget: the lock drops when the server's descriptors close, a little before
  the parent-death signal reaches its workers, so a worker can briefly outlive the lock.
- The holder writes one JSON line into the file:
  `{"holder":H,"pid":N,"since":<unix>,"build":"<version line>"}`. A server writes `starting` when
  it locks, `server` only once it is listening, and `stopping` from the start of shutdown. An
  offline command writes its own name (`checkpoint`, `restore`, later `reown`). Each write
  truncates and rewrites the text through the locked descriptor, never by renaming a new file into
  place, since a rename would move the path to an inode the lock is not on.
- The `flock` alone decides whether the directory is free. A process that finds it busy reads the
  text to word its message, and `checkpoint` reads it to decide whether to take its live path,
  which it does only for `server` (D2). Text that is empty, torn by a rewrite or unreadable counts
  as another holder, never as `server`.
- A busy lock at server boot is fatal: exit 1 and one stderr line naming the directory and the
  recorded holder, such as
  `fatal: data directory /data is in use (restactd restore, pid 812, since 1792512000)`. A
  filesystem store is not a cluster backend (ADR-0072). Docker, Kubernetes and systemd restart
  policies retry and succeed once the holder exits.
- The lock file is opened without following a symlink and must be a regular file. A lock file that
  cannot be opened (a permissions error, a directory or a symlink in its place) is the same fatal
  as an unopenable data directory (`fatal: cannot open RESTACT_DATA_DIR=<dir>: <error>`, exit 1),
  never a warning. The server holds the lock until the process stops writing: `run` drops it after
  the Tokio runtime, which waits for verbs still running on blocking threads.
- When the filesystem cannot lock (the `flock` itself fails with any error other than "would
  block", as on some network filesystems), the server warns once and serves unlocked, and the offline commands refuse with
  exit 3 because they cannot prove the directory is free. Under process isolation the host warns
  the same way and the coordinator's boot probe (ADR-0072) then exits 1 on such a filesystem.
- A host that takes the lock and then finds `<data-dir>/RESTORE-IN-PROGRESS.json` (an interrupted
  restore, D3), readable or not, refuses to start, exit 1, and names the `restactd restore` command that finishes it.

The holder text is never trusted for more than that. A stale or forged one can change the exit
code, or send a live checkpoint's request to the `RESTACT_BIND` address while no server listens
there. Forging it takes write access to the data directory, which already lets that user rewrite
every owner, grant and deployment in the store.

Only the parent takes the lock and no worker holds it, so the in-process and
`RESTACT_ISOLATION=process` executors hold it the same way. An embedder's binary takes it too,
because it lives in `open_backends`.

### D2. restactd checkpoint

`restactd checkpoint [--out DIR] [--token-stdin] [--timeout D] [--json]` acts on the filesystem
store only. It reads the server's variables through the server's functions: the store decision in
`open_backends` and the checkpoint-directory default (in `boot.rs`).

The store decision, shared with `restore`, comes before anything else:

- `RESTACT_DATABASE_URL` set: exit 3 on a PostgreSQL build, pointing at `pg_dump`/`pg_restore` and
  `docs/operate/storage.md`; exit 2 on a build without PostgreSQL, with the server's own boot
  refusal for that case (restact#477). Nothing connects to the database. There is no wrapper around
  the database's tools, which matches `POST /admin/checkpoint`: it refuses on PostgreSQL, and
  discovery leaves its token out there.
- No `RESTACT_DATA_DIR`: exit 2. An in-memory host has nothing durable to copy.

Before it creates anything, the lock file included, `checkpoint` applies the audit's checks
(ADR-0124 D1): a directory that holds `RESTORE-IN-PROGRESS.json` is exit 1, checked first, and
one that is not a store root is exit 2. It then tries the lock (D1) and chooses its path:

- Free: the offline path. It holds the lock, copies the store artifacts with the function
  `FsStore::checkpoint` uses (made a free function over a root path), stamps `CHECKPOINT.json` with
  `"reason": "offline"`, verifies the copy, gives it its name (below) and releases the lock.
  Without `--out` the snapshot lands in the checkpoint directory (`RESTACT_CHECKPOINT_DIR`, default
  `<data-dir>/snapshots`) with the server's naming and `RESTACT_CHECKPOINT_KEEP` retention. Nothing
  else runs against the directory meanwhile, so the snapshot is consistent, not a crash-stop image.
- Held with holder `server`: the live path, below.
- Held with any other holder (`starting`, `stopping`, an offline command, unreadable text): exit 6,
  naming it.

The live path sends `POST /admin/checkpoint` to one address. `RESTACT_BIND` must be an IP literal;
an unspecified address maps to its loopback (`0.0.0.0` to `127.0.0.1`, `[::]` to `[::1]`). Any host
name, `localhost` included, is exit 2, with a message saying to write `127.0.0.1:PORT` or
`[::1]:PORT`. There is no fall-through to another address. A process already holding that exact
address makes the server's own bind fail, so the address the bearer goes to is the server's.

- The command sets `Host: localhost:<port>` itself, since the address may be an IP that ADR-0117's
  allowlist does not name, and sends no `Origin`, so ADR-0117's checks pass.
- The server treats the request as any caller's: the `RESTACT_ADMIN_CHECKPOINT` gate,
  authentication, the anonymous mutation rule, the sub-token and delegated-token refusals
  (ADR-0092, ADR-0109) and the `@host/checkpoint` events all apply.
- A 200 must carry a `snapshot` that is a single path component (not empty, no separator, not `.`
  or `..`), so a reply cannot point the command outside the checkpoint directory. The command joins
  it to the checkpoint directory computed from its own environment, verifies that snapshot and
  prints its path. When the path does not exist, because the command's environment differs from
  the server's, it says so and exits 1. The exit table (D4) maps every other answer.

The bearer comes from `--token-stdin`, one line on stdin: never argv, never `RESTACT_TOKEN`. Under
HS256 the documented form is
`restactd token mint --sub ops --ttl 5m | restactd checkpoint --token-stdin`; under OIDC the
operator brings a token from the issuer. Without the flag the request is anonymous, which only an
open host whose `RESTACT_ADMIN_CHECKPOINT` admits it accepts.

`--timeout` bounds only how long the command waits for the reply (default 15 minutes); the
server's copy does not depend on it. When it passes, the command exits 5, prints nothing on stdout,
and says on stderr that the server will still finish the snapshot and announce it on
`@host/checkpoint`. The output is the snapshot path alone; `--json` prints
`{"snapshot": PATH, "mode": "live"|"offline", "durationMs": N}`.

`--out DIR` must not exist and must not lie inside the store directory (exit 2). Offline, the copy
goes to DIR and no retention runs. Live, the server still writes into its own checkpoint directory,
because an HTTP caller never chooses a server path, and the command copies that snapshot to DIR and
verifies the copy.

Both commands verify with one function, `verify_store_root(dir)`, given the store root (`<snapshot>/store/`). It writes nothing. It checks that
`format.json` names a format this binary reads, every JSON artifact parses with the store's own
parsers, every blob's SHA-256 equals the hex in its file name (`blobs/<sha>.wasm`, the name every
blob has, code or data), and every blob that a deployment record or a stored `$blob` reference
names is present.

The live copy order (amends ADR-0048 D2): `FsStore::checkpoint` copies the index files first
(`deployments.json`, `objects.json`, `registrations.json`, `grants.json`, `format.json`), then
`state/`, then `blobs/`. Blobs are write-once outside `POST /admin/reset`, and every writer stores
a blob before the record that names it, so each blob a copied record names is on disk before the
blob copy starts. With D5 keeping resets out (built), every live snapshot is reference-closed, and the
verifier checks it. ADR-0048's crash-stop semantics are otherwise unchanged.

A snapshot gets its name only when it is whole (amends ADR-0048 D3). Every copy, live or offline,
goes into `<dir>/.partial-<name>`, writes `CHECKPOINT.json` inside, is fsynced, and is renamed to
`<name>`. `--out DIR` uses a sibling `.DIR.partial-<pid>` the same way. A `checkpoint-*` directory
is therefore always complete and stamped. Prune's `checkpoint-` filter does not match `.partial-*`,
which also stops a cut-off copy from counting against `RESTACT_CHECKPOINT_KEEP`. Stale `.partial-*`
directories in the checkpoint directory are removed at boot by a filesystem-store host and by
`restactd checkpoint` before it writes there (a stale `--out` sibling is left). A live checkpoint does not
sweep. The endpoint replies only after the rename.

### D3. restactd restore

`restactd restore --from DIR [--json]` replaces a stopped host's store with a snapshot, in place.
After the store decision (D2):

1. `--from` must be a directory that is neither the data directory nor inside its `store/`
   (exit 2), and a snapshot of a filesystem store (`store/format.json` naming the current format)
   rather than an in-memory dump (`memstore.json` without it is exit 1). A snapshot of the
   `restact-fsstore/1` format is refused (exit 1), and so is one whose `store/` is a symlink.
2. A missing data directory is created, so a restore onto a fresh volume works. An existing one
   must hold a store (`store/format.json`) or a restore marker (step 4); otherwise it may hold only
   `lost+found`, `locks/`, `snapshots/`, `identity.key`, a `store/` that holds nothing but `locks/`
   and `page-token.key`, `pre-restore-*` and leftover `.restore-staging-*` directories, and anything
   else is exit 2. A data directory with the old top-level layout is exit 2, and nothing migrates it.
3. It takes the lock. Held by a server or by another command: exit 6, nothing touched. The
   filesystem cannot lock: exit 3.
4. An unreadable `RESTORE-IN-PROGRESS.json`, or one whose staging directory is missing, is exit
   1, nothing touched. A readable one means an earlier restore was cut off, and it rolls that one
   back first (below). A `.restore-staging-*` directory that no marker names is removed.
5. It copies the snapshot's artifacts (the store's under `store/`, and `webhook-replay.log`) into
   `<data-dir>/.restore-staging-<ts>/`, laid out like the data directory, created create-new and on
   the same filesystem as the live artifacts, so the later renames are atomic. `CHECKPOINT.json`
   and anything else that is not an artifact stay behind.
6. It verifies the staged copy. On any failure it removes the staging directory and exits 1, with
   nothing live touched.
7. It writes the marker atomically and fsyncs it and the data directory. Phase A creates
   `<data-dir>/pre-restore-<ts>/` create-new and renames every current artifact into it, under the same
   paths (`pre-restore-<ts>/store/blobs`). Phase B
   renames every staged artifact into place, `store/format.json` first. Each live path is empty by the
   time anything is renamed onto it, so no rename lands on an existing path and a non-empty
   `blobs/` is never a target. Then it removes the marker, which is the commit point, then the
   empty staging directory, and releases the lock. A rename that fails in either phase rolls back
   and exits 1.
8. It prints the `pre-restore-<ts>` path. When the data directory held a store, that
   directory has a snapshot's shape, so `restactd restore --from` it undoes the restore. The command never
   deletes it.

The marker holds only `ts` and `from`. The command derives `<data-dir>/.restore-staging-<ts>` and
`<data-dir>/pre-restore-<ts>` itself and never reads a path from the marker; a `ts` that does not
match the command's own format makes the marker unreadable. `from` only words messages, and is
escaped wherever it is printed, the server's boot refusal included. `<ts>` is a timestamp with a
counter, and both directories are created create-new, so two restores in the same second never
share one.

Rollback undoes the phases in reverse, and staging tells it which side of phase B it is on. A
verified staged copy always holds `store/format.json`; phase B moves it out first and the rollback moves
it back last, so staging holds `store/format.json` exactly when no live artifact came from staging. If it
does, every live artifact is an original. Otherwise every live artifact came from staging, and the
rollback first moves each one back there, `store/format.json` last. Then it moves each original from
`pre-restore-<ts>/` back to its live path, and last it removes the marker, then staging and the
emptied `pre-restore-<ts>/`. Every step is a rename that first checks where its artifact is, so a
rollback that is itself cut off runs again from the same marker and reads its phase correctly, and
nothing is deleted until all the originals are back.

`store/page-token.key` moves aside with the artifacts, so the restored host makes a fresh key: a snapshot
never carries one (ADR-0071 A4), and page tokens issued before the restore stop working. The
artifact list is one constant shared by `checkpoint`, `wipe_all` and `restore`, so the three cannot
drift: `store/blobs/`, `store/state/`, `store/deployments.json`, `store/objects.json`,
`store/registrations.json`, `store/grants.json`, `store/identity.key-id`, `store/identity.mode`, `store/format.json` and the
root's `webhook-replay.log`, with `store/page-token.key` added for the move-aside only. The identity key
(`identity.key`, beside `store/`) is not an artifact: a snapshot never carries it and a restore leaves the live key in
place. Everything else in
the data directory stays where it is (`locks/`, `store/locks/`, the default `snapshots/`, earlier
`pre-restore-*` directories).

The restore works in place rather than by swapping directories because the data directory is often
a mount point (the images' `/data` volume, a Kubernetes volume), which cannot be renamed, and the
lock file lives inside it. Staging needs room for one snapshot; the move-aside is renames only. In a
container the restore runs from a one-off container or Job on the same volume while the server is
stopped; the storage guide gives the recipe (restact#509).

A restore is not a data-plane write: no lifecycle hooks, no events, no ACL checks. It runs with the
operator's filesystem rights on a stopped host. Schedules come back with their stored `last_fired`
and resume under ADR-0045's rule (at most one catch-up fire). Script verbs come back bound to the
runner hash in their records (ADR-0024); rebinding after a runner upgrade is restact#517.

### D4. Exit codes and trust

The exit codes, shared later by an offline `reown`. Codes 3 to 5 mean what they mean for the
`restact` client, so a script reads both binaries the same way.

| Code | Meaning |
|---|---|
| 0 | Done. `checkpoint`: the snapshot is written and verified, and its path is on stdout. `restore`: restored, and the previous state's path is on stdout. |
| 1 | Failed: an I/O error; a snapshot that fails verification; a restore marker in the data directory (`checkpoint`), or one that is unreadable or whose staging directory is missing (`restore`); from the live server, a 5xx, a 200 without a `snapshot` or with one that is not a single path component, or any answer this table does not list. A failed restore has replaced nothing, or has rolled back. |
| 2 | Usage or configuration: bad flags; `--out` exists or lies inside the store; `--from` is the data directory; no `RESTACT_DATA_DIR`; `RESTACT_DATABASE_URL` on a build without PostgreSQL; a data directory that is not a store root (`checkpoint`), or not empty and not a store (`restore`); on the live path, a `RESTACT_BIND` that is not an IP literal, or port 0. |
| 3 | Not available: PostgreSQL is configured; the live server has no checkpoint endpoint (404, `RESTACT_ADMIN_CHECKPOINT` unset); the filesystem cannot lock. |
| 4 | The live server refused the bearer (401 or 403). |
| 5 | Transport: nothing answers at the `RESTACT_BIND` address, or `--timeout` passed before the live server replied. After a timeout the server still finishes the snapshot and announces it on `@host/checkpoint`; the command prints nothing on stdout. |
| 6 | Busy: an offline command holds the directory, or a server does (for `restore` always, for `checkpoint` unless the holder text reads `server`), or the live server answered 409 because a reset or another checkpoint is running. |

A snapshot is authority. It carries owners, `$policy` objects, grants, deployment records (with
`runs_as` and capability settings) and verb code, so restoring one trusts whoever wrote it.
Verification proves a snapshot intact and self-consistent, not benign, and the storage guide says to
restore only snapshots you took and kept where only operators can write. Restored verbs still run
confined (C1, C2); what their records grant is the trust question. The live path adds no authority:
it is an ordinary admin request, and a server never writes a snapshot outside its own checkpoint
directory. The offline path and restore need write access to the data directory, which already lets
that user rewrite every file in it. `--out` and `--from` are canonicalized and refused when they
lie inside `store/`, and the staging and move-aside directories are named by the command
inside the data directory, never at a path the caller or the marker supplies.

### D5. The admin-operation lock

A reset is the one writer that deletes blobs, so a checkpoint and a reset never overlap
(restact#551). The server holds one admin-operation lock (amends ADR-0047 and ADR-0048 D3 and D4):

- It covers `POST /admin/reset` and every checkpoint, from the endpoint (and so the command's live
  path) or the interval loop. Any two exclude each other, two checkpoints included.
- An operation that finds the lock held is refused, never queued. The endpoints answer 409 with the
  existing `conflict` problem type, whose detail names the operation in progress. The interval loop
  skips that tick with one stderr warning and publishes no event.
- The 409 comes after the gate and the auth checks, so only a caller allowed to run the operation
  learns that another is in progress.
- A reset takes the lock before ADR-0047's quiesce, so a refused reset never drains the wasm
  permits. One detached task then owns the guard and the permits and runs the whole sequence, wipe
  and reseed, so a dropped request can neither release the lock mid-wipe nor skip the reseed.
- A checkpoint's copy runs in a detached task that owns the lock. Once started, the task always
  finishes: it copies, stamps, renames (D2), prunes, publishes `checkpoint-finished` and releases
  the lock, whether or not the request that started it still waits. A caller that disconnects, or a
  command whose `--timeout` passes, leaves a complete, announced snapshot behind.
- `POST /admin/checkpoint` is exempt from the outer `RESTACT_REQUEST_TIMEOUT_MS` deadline, scoped to
  that method and path as the SSE subscribe exemption is, so the caller gets the real result rather
  than a 408 while the copy runs on. The request-body deadline (restact#215) still applies. One
  checkpoint runs at a time, so at most one request waits past the deadline.
- Once shutdown starts, the interval loop starts no new tick, and a graceful shutdown waits for a
  running checkpoint task. There is no cap on that wait: the copy is blocking work, and the process
  exits when it ends, the way it waits for a running verb (D1).
- The lock lives in the server process. The parent runs every checkpoint and reset itself under
  either executor, so `RESTACT_ISOLATION=process` behaves the same. PostgreSQL has no checkpoint,
  and on a multi-node PostgreSQL deployment the lock keeps two resets apart only within one node.

## Alternatives considered

- Other locks. A pid file checked with `kill(pid, 0)` lost to pid reuse and check-then-act races.
  A shared lock for servers and workers, with an exclusive one for offline commands, lost because
  two servers could then share a directory, the stale-cache problem the lock exists to stop. A
  worker's own lock lost for the same reason: a worker cannot take its parent's exclusive lock, so
  it would need that split. A lock per store artifact lost because restore replaces the artifacts,
  and their locks would move with them.
- Following a host name on the live path (resolve it and try each address). Lost: the server's
  bind takes the first resolved address it can bind, skipping one another process holds
  (restact#555), so a local process squatting an earlier address would receive the bearer.
- A live checkpoint by signal (`SIGUSR1`). Lost: it is a second trigger that skips the
  `RESTACT_ADMIN_CHECKPOINT` gate ADR-0048 made deny-by-default, needs a signal task in the parent,
  and returns no result to report.
- Copying the directory under a running server. Lost: the copy would race every write with no
  ordering at all.
- Queueing an admin operation behind the one in progress. Lost: a queued request holds a
  connection and an inflight permit for as long as the other operation runs, and its caller cannot
  tell a slow operation from a queued one. A 409 names what is running, and the caller retries.
- Cancelling the copy when its caller goes away, or keeping `/admin/checkpoint` under the request
  deadline. Lost: a cancelled copy leaves an unstamped snapshot, no `checkpoint-finished` event and
  a released lock mid-copy, and a deadline shorter than the copy turns every large checkpoint into
  a 408.
- Answering `202` with an async operation the caller polls (`GET /operations/{id}`, ADR-0049). It
  keeps the request short and needs no deadline exemption. Lost: it changes the `admin-checkpoint`
  response contract that the registry entry points at, a standard change, and adds polling to the
  command and to every caller.
- Paths in the restore marker. Lost: anyone who can write the data directory could point the
  rollback's renames and removals at any tree the operator can touch.
- Restore by swapping directories. Lost: the data directory is often a mount point, and a swapped-in
  directory would arrive without the lock file.
- A `pg_dump`/`pg_restore` wrapper. Lost: the database's tools, or a provider's snapshots, already
  do this, and restactd would have to track their flags and versions.
- The checkpoint bearer on argv or from `RESTACT_TOKEN`. Lost: argv shows in the process list, and
  `RESTACT_TOKEN` is a client variable that a host command does not read (ADR-0124 D1).

## Consequences

- A second server on a directory in use fails at boot. Suites that restart a host on one data
  directory wait for the old process to exit, not only for its port to close, since a graceful
  shutdown closes the listener before the process exits.
- A live `restactd checkpoint` needs `RESTACT_ADMIN_CHECKPOINT`, an IP-literal `RESTACT_BIND` and,
  under authentication, a bearer. A host without them uses interval checkpoints
  (`RESTACT_CHECKPOINT_INTERVAL_SECS`) or stops and takes the offline path.
- A large store's `POST /admin/checkpoint` holds one connection and one `RESTACT_MAX_INFLIGHT`
  permit for the copy's length; a reset or checkpoint sent meanwhile gets a 409.
- A restore invalidates outstanding page tokens; `pre-restore-<ts>` directories, each a full store
  copy, accumulate until an operator removes them.
- Coverage: `host/tests/data_dir_lock_508.rs` (D1); `host/tests/checkpoint_restore_522.rs` and
  `store.rs` unit tests for the copy order, rename, verifier and rollback (D2, D3); `host/tests/admin_lock_551.rs` for the 409 in both orders, a checkpoint that
  outlives the request timeout or its caller, a reset whose caller left, and the 401 before the
  409 (D5), plus unit tests for the interval loop's stop. Each black-box test runs under both
  executors (a restored directory boots under the leg's), except the control test and the 401
  test, which run in-process only.

## Channel reach

- HTTP API: `POST /admin/reset` and `POST /admin/checkpoint` gain a 409 (`conflict`) while another
  admin operation runs, and `/admin/checkpoint` answers when its snapshot is named rather than at
  `RESTACT_REQUEST_TIMEOUT_MS` (D5). Both stay behind their existing gates and feature tokens; the
  registry rows for `admin-reset` and `admin-checkpoint` point at ADR-0047 and ADR-0048, so no
  draft or registry text changes. A second server on a directory in use does not start.
- restact-mcp bridge: unaffected; it has no checkpoint tool and gains none.
- `plugins/` skills: `restact-host-config-deploy` mentions `checkpoint` and `restore`.
- Embedders: the data-directory lock, taken in `open_backends`. Their own
  binaries carry neither command (ADR-0124 D1).

## Residual risk

- The lock is only as good as the filesystem's `flock`. Where locking fails, the server serves
  unlocked and the offline commands refuse. A network filesystem that accepts `flock` but does not
  enforce it across clients lets two machines share a directory; the storage guide says a
  filesystem store belongs to one machine.
- A worker dies with a crashed parent on Linux, but the lock drops at the parent's exit before the death signal arrives, so for a
  short window a worker can still write. Off Linux a worker lives to its wall-clock budget.
- A forged `server` holder (D1) can send the live request, bearer included, to whatever listens on
  the `RESTACT_BIND` address while no server does. Forging needs write access to the data directory,
  but an OIDC bearer may be accepted by other services too.
- A live snapshot is a crash-stop image (ADR-0048 D2): consistent per artifact and
  reference-closed, not a transaction across artifacts. A write that lands mid-copy can appear in
  the object index but not in `state/`, or the reverse (restact#223). The offline path has no such
  gap.
- Two hosts that share one `RESTACT_CHECKPOINT_DIR` remove each other's `.partial-*` directories at
  boot and prune each other's snapshots; the storage guide says each host needs its own.

## References

restact#508, restact#522, restact#551, restact#509, restact#392, restact#477, restact#517,
restact#555, restact#223, restact#215. ADR-0024, ADR-0045, ADR-0047, ADR-0048, ADR-0049, ADR-0050,
ADR-0052, ADR-0071, ADR-0072, ADR-0092, ADR-0109, ADR-0117, ADR-0124. `docs/operate/storage.md`,
`docs/operate/docker.md`.

## Amendment (2026-11-10, restact/restact#74, restactd#1149): a server-ended deadline is 504

The core draft answers a request the server ends at its own deadline with `504` `timeout`, and `408` only for a request whose content was still arriving. Read this record's `408` for a deadline as `504`.
