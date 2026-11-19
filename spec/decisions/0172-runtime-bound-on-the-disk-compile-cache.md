---
status: accepted
amends: [119]
summary: >-
  The disk compile cache stays under RESTACT_COMPILE_CACHE_MAX_BYTES while the host runs, not only at boot.
  Every writer (server, worker, another host on the root) writes through one locked protocol and deletes least
  recently used entries to make room. Runners are never evicted. Each entry counts at least 1/16,384 of the
  cap. A write that cannot be made is skipped and the call still runs.
---
# ADR-0172 — A runtime bound on the disk compile cache

**Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md) (2026-11-18):** under process isolation D5's cap, pins and `read_only` are no longer handed to workers, D8's workers no longer delete entries or temporary files, and B2, B5, D4's worker pass budget and the `set_deadline` seam no longer apply to a worker, which holds no bound and runs no pass; the server alone keeps the bound.

**Status.** Accepted 2026-11-12 by Christopher Byrd. D9 was amended on 2026-11-13 by Christopher Byrd: a lazy miss compiles in the compile child (ADR-0164), outside the component-cache guard. **Amends:** ADR-0119, in four places: D4's write (and its "a
failed write is logged at debug level"), D6's boot sweep, D8's account of what a worker does to the directory, and the
residual-risk bullet on growth between boots. **Feature token:** none; this is a host resource limit, with no discovery
change. **Driven by:** restactd#1406. **Relates to:** ADR-0164 (the compile child, whose hand-off stores an entry) and
ADR-0165 D10 (the strict parse of request limits, which D7 deliberately does not copy).

**No draft, `wit/`, x-restact schema or registry change.** No request or response changes shape or status.

## Context

ADR-0119 bounds the cache once, at boot: the server deletes the oldest entries of its own fingerprint down to three
quarters of `RESTACT_COMPILE_CACHE_MAX_BYTES`. After that, every distinct component compiled writes one more entry, and
nothing removes any until the next boot.

- A principal allowed to deploy chooses every byte of an upload (up to 10 MiB) and how many it sends. A 1.3 KB upload
  can compile to an entry as large as the entry cap (64 MiB after ADR-0164). Under authentication M3 keeps anonymous
  callers out; on an open host the principal is anyone.
- A deploy refused after its compile (for a disallowed import) has already written its entry, and does not count against
  the verb quota.
- Any caller who can invoke a verb chooses which stored sha is loaded, and how many loads run at once.
- Under process isolation every worker writes an entry on every miss, and several hosts on one machine share
  `~/.cache/restactd` unless the operator sets a directory.

So the cache's disk, which may be the data directory's disk, grows by the attacker's upload rate for as long as the
host stays up. The boot sweep also runs in one process only, and cannot bound what workers and other hosts write.

The properties this decision establishes. C is the cap. For a writer, P is the bytes of the pinned entries on disk, Q
the bytes of pinned entries being rewritten (at most one write per pinned sha and length), and U the bytes of unpinned
writes in flight (at most C/4, or one entry when only one is in flight).

| Property | Statement |
|---|---|
| B1, the bound | Every write leaves the current fingerprint directory at or under max(C, P + Q + U), and the directory never passes that during the write. Sizes are the counted sizes of D3, and in-flight files count at their reservation. An unpinned write is admitted only when the total, its own length included, stays at or under C. The P + Q + U term applies only while a pinned entry is rewritten past the cap. |
| B2, no call fails because of the cache | A write that cannot be made is skipped, logged and counted, and the compiled component serves that call. In a worker the cache adds at most about 0.5 s per cold component, a small share of that component's compile, and never runs a pass past the deadline minus 0.5 s. A call that loads several cold components pays this for each. A verb that needs all but its last second can still run out of time, as it can after slow compiles. An in-process lazy load's pass has no budget (see Residual risk). *Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md):* under process isolation a worker runs no pass and writes nothing, so this worker clause does not apply; the server's passes have no deadline budget. |
| B3, pinned entries are safe | A pinned entry is never deleted by this process's passes and is never refused room. Pins are the runners this process registered and every runner sha a stored record names (D5). |
| B4, least recently used goes first | A pass removes the least recently used unpinned entries first, down to three quarters of the cap less the floor of pinned and in-flight bytes. With the in-flight limit, at least about C/2 − P − Q of the newest unpinned entries survive every pass. The one exception is a single write larger than C/4 admitted with nothing else in flight, which needs a cap below four entries. |
| B5, waits are bounded | A write's two lock acquisitions each wait at most 250 ms on a call path (the server's alone under process isolation; [ADR-0180](0180-workers-hold-no-compile-cache-key.md)), 2 s on a deploy and 10 s for the boot pass. A hold is milliseconds, apart from a pass. No lock wait, pass or entry write runs under the executor's in-process component-cache guard: a lazy load on an executor that compiles in-process compiles under the guard, drops it, then stores, and with a compile child nothing compiles under the guard at all. |

## Decisions

**D1 — Recency is the entry's modification time, refreshed on use.** An entry's age is its `mtime`, read with
nanoseconds; ties go by file name. A verified load from disk refreshes it when it is ten seconds or more away from now
(in either direction, so a backward clock step cannot invert the order), with `futimens` on the descriptor the load
already read through. A rejected entry is not refreshed. A call served from the loaded-component cache is a use too:
the executor calls `note_use` with the 32-byte digest after it drops its guard, and `note_use` refreshes the file by
`utimensat` without following a link, at most once per entry per ten seconds, from a map capped at 65,536 digests.

Access time is not usable: `noatime` never updates it and `relatime` at most daily. Without the loaded-component hook
the bound would protect nothing in the default backend, because a hot in-process verb is loaded once and never reopened,
so a flood would evict exactly the verbs in heaviest use. The cost is at most one metadata write per used entry per ten
seconds, plus one map lookup per in-process call.

**D2 — One write protocol, a lock in the fingerprint directory, held twice for milliseconds.** Sharing is supported
(ADR-0119 D3 has hosts that share a directory agree on a key), so the bound needs a lock that crosses processes.
`<root>/v1/<fp>/` gains `bound`, a mode 0600 regular file that holds the lock and the total, and `inflight/`, a
mode 0700 directory that holds every file being written, named `<hex>.<L>.tmp` with L the reservation's counted size.
`bound` and `inflight/` are opened descriptor-relative without following a link and must be owned by the effective uid
with no group or other write bit; anything else is "unusable".

The lock is an exclusive `flock`. `EINTR` retries, `EWOULDBLOCK` polls every 10 ms until the budget ends (B5), and any
other error (`ENOLCK` on NFS without a lock daemon, `EOPNOTSUPP` on some SMB and FUSE mounts) skips the write at once.
Nothing is waited on while it is held: the steps below only try the in-flight files' locks, and a compile slot
(ADR-0164) may be held while taking it, never the reverse.

A write takes three steps:

1. Reserve, under the lock. Read the total (unknown means scan, D3). If the caller saw a miss and the entry now exists,
   release and return. List `inflight/`: a live file with the same name means another writer has these bytes (return); a
   dead one is reclaimed. An unpinned write is skipped, evicting nothing, when the other unpinned in-flight bytes F
   satisfy F > 0 and F + L > C/4, after probing and reclaiming the dead ones. One write may always be in flight, so an
   entry larger than C/4 under a small cap can still be cached, and a pinned write is exempt. Then make room (D4), write
   total + L, create `inflight/<hex>.<L>.tmp` and take its own exclusive `flock`, and release.
2. Write the sealed bytes through that file's descriptor, with no bound lock held.
3. Settle, under the lock again. Read the replaced entry's counted size S, `renameat` the file into place, write
   total − S, release. A failed rename unlinks the file and subtracts only its own L, never S. If this acquisition
   fails, the writer unlinks its file and skips, leaving L counted until the next pass.

The bulk write stays outside the lock because under the flood this bound exists for, writeback throttles and a 64 MiB
write can take half a second; held across it, the lock would be busy nearly all the time and waiters would skip. The
in-flight limit exists because a reservation outside the lock cannot be evicted: K concurrent large writes would
otherwise push the pinned-and-in-flight floor past three quarters of the cap and make every pass delete every unpinned
entry. A quarter fits the low-water arithmetic: the mark is reachable whenever P + Q ≤ C/2. The in-flight directory
makes the figure exact and cheap, since a listing is bounded by concurrent writers, not entries, and a count kept in
`bound` would go stale whenever a writer died.

A probe of an in-flight file opens it `O_RDONLY` without following a link and takes `flock(LOCK_SH | LOCK_NB)`.
Acquired means no writer holds it, so it is dead; `EWOULDBLOCK` means live; any other error means unknown, and the file is
kept and counted at max(L, size). A shared lock needs only read access, so it works wherever the writer's exclusive lock
does, including NFS's emulated locks.

The server probes the lock before the bootstrap (D5). An error other than busy, or an unusable `bound` or `inflight`,
makes the cache read-only for the process's life: verified loads continue, and nothing is written, refreshed, passed or
deleted. Busy past 10 s logs a warning and leaves the cache writable, since a holder proves the lock works. After a good
probe, a runtime error other than busy skips that one write.

**D3 — A running total, counted at a floor.** `bound` holds 16 bytes: the magic `RACCBND1` and the total as a
little-endian u64. Any other content means unknown, and the next writer scans.

A length counts as `max(round4k(len), m)` with the floor `m = round4k(⌈C / 16,384⌉)`. The 4 KiB rounding follows block
allocation. The floor is 128 KiB at the default cap, 1 MiB at 16 GiB, and one 4 KiB block at any cap up to 64 MiB. Only a
cap of 0 gives a floor of 0. The total counts every regular `.cwasm` in the current fingerprint directory at its counted
size, every in-flight file at the L in its name (or max(L, size) when its probe errs, or the counted size of its size
when its name does not parse), and an old-format `.tmp` file in the directory itself at the counted size of its size.

The floor exists because a pass lists and stats every entry and deletes about a quarter of them, so its time is linear in
the entry count. Without a floor the count at the cap is C over the entry size, and an uploader sets the size (about
14 KB for the smallest real entry) while the operator sets C with no ceiling. One pass over the 2 GiB default full of
the smallest entries (131,072 of them) took 1.43 to 1.71 s. With every file counted at least C/16,384 and the total held
within C, a full directory holds at most 16,384 entries at any cap, and a pass's work has a constant bound. The floor
changes only the size a file counts at, so the bytes on disk stay at or under the counted total. Pinned entries past the
cap and files written outside the protocol are the exceptions.

Invariant T: every file in `inflight/` has at least its L in the stored total. The reservation is written before the file
exists, and a pass that rewrites the total counts every in-flight file it keeps, so reclaiming a dead file subtracts its L
exactly. Every addition precedes the bytes it counts and every subtraction follows their removal; a crash at any step
leaves an over-count, which the next pass corrects. Subtractions saturate at 0 and additions at `u64::MAX`. An unknown
total stays unknown: an update that reads it writes nothing, and a reservation never adds to it, because it scans first.
The boot pass always scans, whatever the file says.

**D4 — Making room: synchronous, in the reservation, bounded.** A writer scans when the total is unknown or the total
plus L would pass C.

- The scan lists the fingerprint directory once, `statat`s each regular `.cwasm` without following a link, and splits
  pinned entries from candidates. A name that vanished is skipped. Any other failure to stat an entry fails the scan
  closed: it writes "unknown" to `bound`, evicts nothing and skips this write. A directory entry whose type is unknown
  and whose stat fails fails it closed the same way. It then probes every in-flight file: dead ones are deleted, live
  ones counted at L, unknown ones kept and counted at max(L, size), and one whose name does not parse is deleted when its
  probe finds it dead and otherwise counted at the counted size of its size. An in-flight file that cannot be read still
  counts at its reservation.
- If the scanned total plus L fits within C, it writes the scanned total and deletes nothing, so a scan triggered by an
  unknown or over-counted total evicts nothing it does not need to.
- For an unpinned write, if the floor (pinned entries plus every in-flight file) plus L passes C, it deletes nothing and
  skips: "no room beside the pinned runners and the writes in flight", or "larger than the cap" when L alone passes C.
- Otherwise it deletes candidates oldest first with `unlinkat` until the total plus L is at most three quarters of C or
  none remain. A pinned write then goes ahead whatever the total, so a runner's rewrite is never refused room. During
  the bootstrap's hold (D5) nothing is evicted, a pinned write goes ahead, and an unpinned one writes only when it fits.

Three quarters is the low-water mark the boot sweep already used, and it makes a pass run at most once per quarter of the
cap written. Past P + Q > C/2 that amortization fails and every write that needs room runs a pass; the pinned bytes are
chosen by the host, and the boot line reports them.

*Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md): a worker no longer runs a pass, so the budget in the next two paragraphs, and the deadline it reads, describe code that ADR-0180 removed and that no longer runs; the server's pass has no budget.*

In a worker, a pass has a budget. A worker whose deadline is less than 1 s away skips the write without scanning ("no
time for a pass"). Otherwise the budget starts when the reservation's lock acquisition returns, and the worker reads the
clock before each `statat` of the scan, before each in-flight or old-format file of the scan, before each probe in the
in-flight limit's loop and before each eviction's `unlinkat`. It stops at the earlier of that start plus 0.5 s and the
deadline minus 0.5 s. A stop in the in-flight limit's probes or in the scan writes nothing more to `bound` and skips the
write; the stored total is never an under-count, since the scan had deleted only dead files, which stay counted. A stop in
the eviction writes the scanned total less what it deleted, records those evictions as a finished pass does, and skips the
write, pinned or not. The deadline and the budget read a monotonic `Instant`.

The store runs before the verb in a worker, and the verb's wasm is cut at the same deadline, so the budget is the cache's
whole claim on the call. It is per store: each cold component's store starts its own budget, so a call that loads several
cold components can spend 0.5 s on each, up to the deadline term. A server's writer has no deadline and runs every pass to
the end. The floor bounds a pass's steps and the budget bounds a slow filesystem's time per step; on a local disk the
budget does not fire (one full pass at the floor took 0.11 to 0.14 s).

The pass runs on the thread that compiled, never on an async runtime worker: a deploy's `spawn_blocking` hop, the calling
thread of an in-process lazy load after the guard drops, a worker process, or the boot path.

**D5 — Pins, the hold and the workers.** The pinned entries are the JavaScript and Python runners. `register_script_runtime`
pins the sha it registers before its warm check and any compile, and `index_one` pins the runner sha of every stored
record with a source, before it checks whether the tier is withdrawn, in the server and in every worker. The second
source matters because a script verb runs on its record's runner, not on the runner registered now, so a verb deployed
under an older runner build keeps its runner pinned across restarts and upgrades. The server hands each worker its whole
pin set on the wire. Pins last for the process's life. Withdrawing a runner, a reset or deleting the last record that
names it leaves the pin until restart.

Pinned entries count toward the cap and are never evicted or refused room. If they alone exceed the cap, the boot pass
logs one warning, the host still starts (ADR-0119 D2 keeps cache configuration non-fatal), and every unpinned write is then
skipped. A cap of 0 caches the runners only.

A worker takes three internal fields on its stdin request, all defaulted: `compile_cache_max_bytes` (absent means the
2 GiB default), `compile_cache_pins` (lowercase 64-hex shas; a malformed one is ignored) and `compile_cache_read_only`.
`from_parent` takes them where it hard-coded the default before, and the worker sets its deadline from `deadline_unix_ms`.
Parent and worker are the same binary, so this is not a protocol change.

`serve` takes a hold on the cache before it moves the executor into the shared state, and the hold probes the lock (D2).
It then runs the bootstrap and then the boot pass (D6), which consumes the hold; dropping the hold re-arms eviction, so a
forgotten boot pass cannot leave it off. The bootstrap registers the JavaScript runner, deploys the JavaScript examples
and only then registers the Python runner, so a pass in between could evict a new Python runner build's entry that no
record names yet. While held, writes take the lock and keep the total exact but never evict, and an unpinned write writes
only when it fits, since the seeding writes fire lifecycle hooks that users may have registered on the seeded paths.

*Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md):* under process isolation the server no longer hands a worker the cap, the pin set or `read_only`; pins act in the server, which serves the runners from its memo.

**D6 — The boot sweep becomes the boot pass.** `CompileCacheConfig::sweep` keeps its stale-fingerprint part, in the server
only: it removes foreign directories whose newest file is over 30 days old, and now also empties and removes a foreign
directory's `inflight/`, descriptor-relative and without following a link (an `inflight` that is a symlink is unlinked,
not followed). Its current-fingerprint part becomes a pass under the lock with L = 0 and the cache's pins. It always
scans, rewrites the total, evicts down to three quarters when the scan passes the cap, and logs the boot line (D8). It runs
after the bootstrap and before the HTTP bind. ADR-0119 D6's "server process only, never a worker" still holds for the boot
sweep; the runtime pass is not a sweep, and every writer runs it because every writer must keep the bound. D1's refreshes
and the writes to `bound` also keep a live fingerprint's newest time current, so another version's host does not sweep it
from under a host whose verbs are all served from memory.

**D7 — Configuration.** `RESTACT_COMPILE_CACHE_MAX_BYTES` keeps its name, its 2 GiB default, its lenient parse and its
warning on a non-number. It becomes a bound every process writing to the directory enforces while the host runs, and a
quarter of it also limits the unpinned writes in flight. There is no minimum: a cap below one entry, or below the runners,
degrades to caching less. The parse stays lenient, unlike the three request limits of ADR-0165 D10, because the fallback
is the default, which is itself a bound. A worker takes its parent's value (D5).

**D8 — Telemetry.** The boot pass logs one info line on `TARGET_BOOT`, "compile cache: N entries, B bytes of a C-byte cap
(P bytes pinned)", beside today's `compile cache: <root>` line. B is the counted total, which the floor can put well above
`du`. Two cases also warn on `TARGET_BOOT`: the pinned entries exceeding the cap (D5), and a lock that cannot be taken or
an unusable `bound` or `inflight`, where the warning names the directory and the error and says the cache is read-only.

On `TARGET_WASM` each process logs at most one line a minute, carrying the counts since the previous line, when a pass has
deleted entries or writes were skipped for in-flight room. Passes are amortized, so the log grows with bytes written, not
with requests. The rest go to debug. In a worker every line goes through `tracing` to stderr, never stdout.

A skipped write in the server warns once per entry path (`refuse_write`, which counts it too) for these reasons: no room
beside the pinned runners and the writes in flight (debug once the boot pass has warned that the runners exceed the cap),
larger than the cap, and not cached during the bootstrap. Four reasons concern the directory rather than the entry, so
they warn once per process: the bound lock was busy past its budget, the bound lock failed with an errno, the bound file
is unusable, and a scan that failed closed. In a worker every bound-skip reason logs at debug, because each worker is a
new process and warn-once there would mean one warning per request. Too many writes in flight (counted on the minute
line), already written, being written by another process, no time for a pass and an I/O error go to debug.

There is no metric. No compile-cache metric exists, and adding an OpenTelemetry counter would add a documented surface.
Counters for tests (`evicted`, `evicted_bytes`, `passes`, `reclaimed`, `skipped_by_reason`) are test-only.

*Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md):* a worker deletes no entry or temporary file; the server alone keeps the bound, so the per-process log lines come from the server.

**D9 — Code seams.** `CompileCache::store(path, hex, sealed, ctx)` is the only path to the entry write, and runs D2's
three steps. `StoreCtx` carries the wait budget (a deploy's or a call's) and what the caller saw, a miss or a rejected
entry; a rejected entry skips the "already written" check so that a bad entry is still replaced. `lookup_entry` gets D1's
refresh in its verified branch. `load_component` keeps its signature and stores inline for deploys, runner registration
and the deploy-time checks. `load_component_deferred` is new, for the executor's lazy load on a call: a miss compiles
under the component-cache guard, inserts, drops the guard, and only then stores, so B5 holds. `CompileCache` also gains
`pin`, `note_use`, `hold` (with the probe), `boot_pass`, `set_deadline` and `read_only`. The seams touch `wasm_exec.rs`
(the deferred store, `note_use` after the guard), `deploy.rs` (`pin` first in `register_script_runtime`), `lifecycle.rs`
(`pin` in `index_one`, the wire fields, the boot-pass entry), `process_exec.rs` and `worker.rs` (the wire and the
deadline; *amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md): the wire carries no bound and the worker sets no deadline*) and `server/serve.rs` (the hold before the bootstrap, the boot pass after it). Any later change to how an
entry is stored must go through `store`, keep the reservation before the file, and keep nothing from `seal`, `open` or a
census closure under the bound lock.

Amended 2026-11-13 (restactd#1386): with a compile child installed, a lazy miss compiles outside the guard, single-flight per sha, through the compile child (ADR-0164); it inserts under the guard and then stores, so B5 holds on both paths. `load_component_deferred` serves an executor that compiles in-process.

## Amendments to ADR-0119

| ADR-0119 | Change |
|---|---|
| D4 | The write is D2's protocol, with its temporary file in `inflight/`. "A failed write is logged at debug level and otherwise ignored" is corrected: a skipped write warns once per entry path in the server and logs at debug in a worker, as the code already does. |
| D6 | The current-fingerprint part of the boot sweep becomes the boot pass, run after the bootstrap, and the stale-directory removal also removes `inflight/`. |
| D8 | Workers now delete entries and temporary files under the lock, as well as read and write ([ADR-0180](0180-workers-hold-no-compile-cache-key.md): under process isolation workers touch none of these). |
| Residual risk | "Between boots, growth is bounded only by the distinct components compiled" is replaced by this decision's bound. |

## Alternatives considered

- Refuse writes at the cap. Under isolation every later load of an uncached sha would compile.
- Access time for recency. `noatime` never updates it, and `relatime` at most daily.
- An in-memory LRU seeded from the boot scan, or an index file. It is blind to workers, other hosts and restarts, or it
  is shared state to keep in step on every write and repair after a crash.
- A refresh on every disk load, or only disk loads counting as use. The first is a metadata write per request under
  isolation; the second leaves in-process hot verbs, which never reload, as the first to be evicted.
- A background evictor at a high-water mark. The bound would be only eventual, it needs a thread and its shutdown, and
  workers and other hosts would still need room. Letting only the server evict, with worker reports and rescans, fails
  when a worker is killed or another host writes.
- Lock-free accounting in each process. The overshoot grows with the writer processes, up to 256 workers per host.
- The bulk write inside the lock. Under a flood a hold is a throttled 64 MiB write, so waiters skip and an isolation
  victim's verb compiles on every request.
- Unlimited reservations in flight, a strict quarter with no one-write allowance, or a recency floor in place of the
  limit. The first lets K concurrent large writes empty the cache on every pass, the second can never cache an entry
  larger than C/4 under a small cap, and the third makes the cost depend on the attacker's rate.
- An in-flight count kept in `bound`. A writer that dies leaves it stale, and past the limit a stale count skips every
  unpinned write with no pass to correct it.
- Per-principal shares on disk, or a segmented LRU. Entries are content-addressed and ownerless, and an attacker that
  calls its own verbs promotes them anyway.
- Pinning only the registered runners, pins by a future modification time, or a pin list in `bound`. The first leaves
  every pre-upgrade script verb's runner evictable; the others block the 30-day sweep, break under clock skew or need
  pruning rules.
- Refusing boot when the runners exceed the cap or the lock probe fails, or treating every lock error as busy. ADR-0119
  D2 keeps cache configuration non-fatal, and on a filesystem without `flock` every write would stall for its budget.
- A worker that stores after it writes its response, or hands entries to the parent. The parent reads the worker's stdout
  to EOF and then reaps it, so work before exit still delays the call; the other pipes up to 64 MiB per miss and duplicates
  the protocol.
- One cap across every fingerprint directory. Each live fingerprint's host bounds its own, and the 30-day rule removes dead
  ones.
- To keep a pass short with no floor: evicting in batches that release the lock between them, renaming victims into a
  trash directory, accepting a larger time bound, or keeping an entry count in `bound`.
  - Batches cannot split the scan, shorten only the hold and not the work, and per-write batches lose the amortization.
  - A trash directory costs 0.87 s to rename 32,768 victims against 3.49 s to unlink them in place, leaves the listing
    and stats under the lock, and adds an uncounted state to recover after a crash.
  - A larger bound fails because the entry count at the cap has no ceiling: at 16 GiB with the smallest entries a pass
    would cover 1,048,576 entries.
  - A count in `bound` is a second invariant through every step and crash, for a gain that is cosmetic for the rare working
    set above about 12,000 components each under the floor. A fixed floor size (64 KiB at every cap) fails because the
    count then grows with C again.
- A cumulative pass budget per worker process, so the bound would hold per call. The lock waits would stay per store, so
  the claims would still need "per store", and it is more mechanism than a rewording. Its cost is in Residual risk.
- An OpenTelemetry counter, which would add a documented surface.

## Consequences

- The cache stays within the cap while the host runs, whoever writes: the server, a worker or another host on the root.
  Every write takes two short lock holds, and some pay a pass.
- A cap holds at most 16,384 entries, and entries smaller than the floor count at the floor, so a directory of small
  entries sits well under the cap on disk and the boot line's byte figure can be above `du`. The working set this
  shrinks is over about 12,000 distinct compiled components on one host, each under 128 KiB at the default cap.
- A pass discards the coldest entries down to three quarters at once. A cap below the working set means recompiles; the
  docs advise a cap of at least 4/3 of the working set plus the runners.
- A sha left uncached (a busy lock, no room, no in-flight room, a near deadline, an I/O error) compiles again at its next
  load from disk. Under isolation that is its next request.
- On a filesystem without working `flock` the cache is read-only: nothing new is cached, and under isolation every new sha
  compiles on each request, as with the cache off. The operator moves `RESTACT_COMPILE_CACHE_DIR` to a local filesystem.
  (Under isolation an unusable root now refuses boot instead; see ADR-0164's 2026-11-15 amendment.)
- Each fingerprint directory gains one file and one subdirectory, a worker's stdin request gains three internal fields,
  and the boot order changes: the pass runs after the bootstrap, and sticky pins keep a replaced runner's old entry until
  restart.
- Docs: `docs/configuration.md` (both cache variables), `docs/operate/{storage,performance,production,troubleshooting}.md`,
  `docs/architecture/security-model.md`, the compile-cache subsystem note and the configuration cheat-sheet.

## Channel reach

Host-side and channel-neutral. No request or response changes shape or status, a skipped write is invisible, and a deploy
whose write runs a pass answers that much later. The `restact mcp` bridge and the plugins see only the configuration
cheat-sheet row.

## Residual risk

- Least recently used does not protect a victim from a fast writer. A pass keeps about C/2 − P − Q of the newest entries,
  so a victim's entry goes when about that much newer data arrives within its use interval plus the ten-second window: about
  16 compiles of 64 MiB at the default cap. The next load compiles once, in
  the victim's own turn in-process or in one worker under isolation. There is no fairness on disk: a principal that
  calls its own verbs keeps them recent.
- In-flight saturation. An attacker that keeps a quarter of the cap in concurrent large writes (about 8 of 64 MiB at the
  default) makes other unpinned writes skip while those are live, so an already-evicted victim's verb compiles on every
  request until the flood ends. Entries already on disk are not wiped by it. The limit is per root, so it reaches other
  hosts sharing it. A per-principal share would close it, but the cache layer does not know the caller.
- A slow filesystem. The floor bounds a pass's steps, not their time. On a network filesystem or a disk stalled by
  writeback a pass can outlast 0.5 s. A worker's pass is cut at its budget; a server's has none, so a deploy that runs
  one answers that much later, and an in-process lazy load's pass delays its request, which fails with a `504` only past
  `RESTACT_REQUEST_TIMEOUT_MS`. A call that loads K cold components on such a filesystem with the cache full can spend
  0.5 s on each, plus each store's lock waits, up to the deadline term, so a composed call that needs most of its time
  can fail on time where a per-call budget would let it finish. The smallest components (about 14 KB compiled) may compile
  in under 0.5 s, and for them the pass is not a small share. Call-path writers that arrive during a long server pass skip
  after 250 ms and their calls run.
- Shared roots with different caps or pin sets. The largest cap bounds the directory and the hosts churn at the boundary.
  The floors differ too, so the 16,384 count is not held across them, and the in-flight name carries L, which depends on
  the cap, so the same-name check does not see another cap's writer of one sha: both writes complete and the second rename
  replaces the first. The drift is only floor padding and the next pass corrects it. A host with a different store and
  build does not pin this host's runners, so its pass can delete them when they are least recently used. Docs say hosts
  sharing a directory run one version and one cap.
- Writers outside the protocol. A binary from before this decision, or a copied file, is not counted until the next pass,
  and such a binary's unlocked temporary file is deleted by a pass, so its rename fails harmlessly. A host of that older
  version takes uploads and keeps no bound, so it can put more than 16,384 small entries in a shared directory, and this
  host's passes then take longer than the figure below; a worker's still stops at its budget.
- A filesystem-level actor with the server's uid can falsify the total, delete `bound` while it is held (two lock domains
  until the holder finishes, an overshoot of at most one entry), or fill the disk directly. This is outside ADR-0119's
  threat bound.
- The bootstrap window. In-process, seeding writes are held. Under isolation a worker pass during the JavaScript examples
  can evict a new Python runner build's entry if no record names it yet; its registration then recompiles it once. The
  boot pass bounds the directory before any request is served.
- Rounding to 4 KiB approximates allocation; filesystems with larger blocks use somewhat more, up to the floor. An entry
  stamped in the future by a clock step is evicted last until real time passes it, and stays within the cap. A root shared
  across machines holds the bound per machine only on an NFS mount that sets `local_lock`; the docs say to share a root
  on one machine only.
- Figures, run in a release build. F1: one pass over the default cap full of the smallest entries took 1.43 to 1.71 s
  without the floor, and 0.11 to 0.14 s over 16,384 entries with it (one run that overlapped other builds' writeback
  took 1.57 s). F2: the lock holds that run no pass had a p99 of 3.6 ms and a maximum of 237.9 ms, a `rename` stalled by
  another process's writeback. A pass's unlinks are most of its time, 19 to 27 µs each at 16,384 entries. The figures are
  guarded as ignored tests in `host/src/tests/compile_cache_tests.rs`, not asserted.

## References

- restactd#1406 (this decision), restactd#1386 (compile ceiling), restactd#1393 (retained compiled components).
- ADR-0119 (verified compile cache), ADR-0125 D1 (the data directory's lock), ADR-0164 (compile child, slot pool and
  hand-off), ADR-0165 D10 (strict request limits).
- `host/src/compile_cache.rs`, `host/src/compile_cache/bound.rs`, `host/src/wasm_exec.rs`,
  `host/src/wasm_exec/deploy.rs`, `host/src/wasm_exec/lifecycle.rs`, `host/src/process_exec.rs`,
  `host/src/server/serve.rs`.
- `host/src/tests/compile_cache_tests.rs`.
- `docs/configuration.md`, `docs/architecture/subsystems/compile-cache.md`.
- Linux `flock(2)` (NFS details), `renameat(2)`, `unlinkat(2)`, `futimens(2)`, `utimensat(2)`.
