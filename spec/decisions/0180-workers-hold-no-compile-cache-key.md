---
status: accepted
amends: [94, 95, 119, 164, 168, 172, 177]
summary: >-
  Under RESTACT_ISOLATION=process only the server holds the compile-cache key and touches the cache directory. A worker
  asks the server for each component by sha over its stdout and gets the entry re-tagged under a per-boot key that
  exists only in the server and the request frame. Workers never compile, lose the cache grant and every execute
  right, and a cache root under a worker grant refuses boot.
---
# ADR-0180 — Workers hold no compile-cache key

**Status.** Accepted 2026-11-18: Christopher Byrd approved the design and its six rulings (R1 to R6 below). **Date:** 2026-11-18 ·
**Amends:** ADR-0094 (D2.2) and ADR-0095 (D7), whose one-shot worker channel becomes the framed exchange; ADR-0119 (D3, D4, D5, D7, D8 and the worker-plant residual), ADR-0164 (D4, D5), ADR-0168 (D6, a note), ADR-0172 (B2, B5, D4's worker pass budget, D5, D8, the `set_deadline` seam), ADR-0177 (D4 to D9 and
two of its residual bullets) · **Feature token:** none · **Driven by:** restactd#1511 · **Relates to:** restactd#1512, restactd#1393,
restactd#1532, restactd#1593, ADR-0052, ADR-0168, ADR-0178.

**No draft, `wit/`, x-restact schema, registry or discovery change, and no new variable.** No request or response changes shape or
status; the one operator-visible change is the boot refusal in D7.

## Context

A worker runs as the server's user and holds the compile-cache key K (ADR-0119 D3): the parent hands it over on stdin so the worker
can verify entries and seal the ones it compiles. A worker that escapes its sandbox can therefore write an entry that carries a valid
tag, and the parent or any later worker loads it through the one `unsafe` deserialize (restactd#1511, CWE-653). ADR-0177 confines
workers with Landlock, but while workers compile it must grant the cache root read-write and the server binary for the compile
child's exec, so the confinement cannot take the cache away.

The way out is to stop workers needing the cache at all. A worker that asks the server for a component, and never compiles, needs no
key, no cache grant and no child process.

## Decisions

**D1. Only the server holds K and touches the cache directory.** Under `RESTACT_ISOLATION=process` a worker receives neither K, nor
the cache root, nor the compile-child hand-off (`WireCompile`). The server alone reads, verifies, compiles, stores and evicts.

**D2. The artifact query.** A worker obtains a component by sending the server a `Query` frame `{id, kind: "artifact", sha, fp, left_ms}`, where
`sha` is 64 lowercase hex, `fp` is the worker engine's fingerprint and `left_ms` is the time the worker's call tree has left, and reading the `Answer` frame with that id.

- **Shape.** A bad sha, or an `fp` that differs from the server's, is answered `ok:false` (`internal`), and the server logs one line
  naming both fingerprints. `ok:false` is for protocol faults only. The cap of 256 queries per exchange applies; the 257th
  ends the exchange as a violation.
- **Time left.** `left_ms` is an unsigned integer of
  milliseconds; the largest value means the tree has no deadline. A missing or malformed value is a protocol fault, as a bad
  sha is. The server waits and compiles by the earlier of this and its own deadline (ADR-0164 D4), so the value can only
  shorten the wait.
- **The class is derived by the server.** The first ask for a sha in an exchange is a `First` load; a repeat is a `Reload`, since a
  worker re-asks only after its own cache evicted the component. A worker cannot choose the priority class.
- **The principal is the request's.** The scheduler's ring key comes from the server's own copy of the principal, never from the query.
- **Hit and miss.** On a disk hit the server reads the entry, re-tags it from K to K_b (D3) and sends it, or sends the K_b copy
  it kept from an earlier read (D6). A failed tag is ADR-0119 D5:
  the server recompiles and overwrites. On a miss the server compiles through its own scheduler and compile child (ADR-0164), stores
  under K and sends a K_b copy, within the request deadline. One flight per sha across all exchanges means concurrent workers asking
  for one sha share one compile.
- **Outcomes (R3).** A compile that produces no component answers `ok:true` with `{outcome: "failed", class, detail, retry_after}` and
  no entry; a blob the store no longer has answers `{outcome: "missing"}`. The worker maps each to the `InvokeError` the in-process
  path gives, so the status, code and `Retry-After` match across backends. `detail` is written by the server and names no principal.
  - **`charge`.** A failed answer adds `charge: true` when the refusal is for the compiled form's
    charge (ADR-0168), not a compile limit. The class alone cannot tell them apart, and the worker maps a charge refusal to the
    in-process `trap` and a limit refusal to `internal`. The member mirrors `LazyFailure.charge`; a further flag of this kind is
    added to `LazyFailure` in both modes, not to the wire alone.
- **No deployment-reference check (R2).** The server does not check that some deployment references the sha (see Alternatives).

**D3. K_b.** The server draws 32 random bytes once per boot when isolation is on, holds them in memory only, and sends them to each
worker inside the request frame as `artifact_key_b64`, which replaces `compile_cache_key_b64`. The server re-tags with
`restact_cwasm::reseal` (verify under K, tag under K_b, no deserialize). The worker opens the answer with the same `open` and the same
census admit, so the single `unsafe` path of ADR-0119 D7 is unchanged. K_b seals nothing on disk and the server never
opens an entry under it, so a forged K_b entry feeds only the process that forged it.

A worker has no instance pool (restactd#2856), so it cannot refuse a component whose shape or size the server's pool refuses. The server
opens an entry under K on its own engine at the first ask for each digest after a boot, and treats a refusal as no hit, as the
in-process lookup does. Later hits are not opened again.

**D4. Frames on stdin and stdout.** The server writes one `Request` frame and keeps stdin open. The worker reads one `Request` frame in
place of reading stdin to the end, with a size bound both sides compute; a larger frame exits the worker non-zero before
confinement. It sends queries only after the Landlock domain and the seccomp filter apply, one outstanding at a time, and ends with
one `Reply` frame, besides the `commit`, `forfeit` and `mark` frames ([below](#the-commit-frame-adr-0185)). Any other frame
type, a wrong id, EOF or an oversize header exits the worker, and the request answers `internal` (EOF waits for the worker to exit and answers a timeout at the deadline).
The server serves the exchange on the request's thread with a deadline of the spawn time plus the worker timeout; a complete reply
read before the deadline counts. Descriptors 0 and 1 stay the pipes, so a worker still holds only the three standard descriptors.
Stdout carries only frames: a stray write fails the request at its first byte instead of corrupting a JSON reply.

**D5. Workers do not compile.** A worker has no slot files, no refusal markers, no compile child, no disk writes and no eviction. The per-instance `refused/<id>` directory and the file markers are deleted; the lazy negative cache is in memory only. A
code path in a worker that would compile answers `internal`.

**D6. The pinned-runner memo (R4).** The server keeps the K_b bytes of the pinned script runners in its own memory, about 34 MB for the
two, with no setting, so a JavaScript or Python request makes the server do no per-request hashing or reading of the runner entry.

The server also keeps the K_b bytes of other entries it read from the cache, at most 64 MiB in total and half of that for one, the
least recently used let go first, with no setting. An entry is kept only after its tag verified under K and the server's own engine
opened it (D3). It is sent again only while its file has the device, inode, length and times it had before that read; otherwise the
ask takes the disk path. Recording a use (ADR-0172 D1) changes those times, so an entry in steady use is read and verified again.

**D7. The worker's Landlock plan, and a withheld cache root.**

| Grant | Result |
|---|---|
| the server binary, execute | removed; it served only the compile child's exec |
| `/usr/lib*`, `/lib*` | read only, no execute; `dlopen` needs `open` and `mmap`, which Landlock does not mediate |
| the loader's library cache | unchanged, read |
| `/proc` | `/proc/self` only, which resolves to the applying worker's own entry; the grant does not show other workers' `cmdline` and `status` |
| the cache root | removed, and the root becomes a withheld path |
| `/dev/null`, `/etc/ld.so.preload` | removed |
| `/dev/urandom`, the store, the PostgreSQL files and port | unchanged |

The cache root and any granted path may not overlap (one lies beneath the other): a root beneath a grant, or a grant (the store, a TLS or password file) inside the root, is `SecretUnderGrant`, and boot refuses in `required` and `best-effort` (R5), naming the
variable. The check is skipped under `RESTACT_WORKER_CONFINEMENT=off`. The default root sits outside the data directory, so only a `RESTACT_COMPILE_CACHE_DIR` that holds or lies inside a grant is
affected. No rule carries execute, so no program file can be run by path. Landlock does not path-check a memfd, so `memfd_create` with `execveat(AT_EMPTY_PATH)`, or `execve` of `/proc/self/fd/N`, would run code under the domain alone. The seccomp filter refuses exec, new processes and ptrace (ADR-0177 D6), so a confined worker
runs no second program.

`/proc/self` stays granted in release builds so the shipped plan is the tested plan; only the debug-build probe reads it after the apply. The residual is `/proc/self/net`, documented in `docs/project/limits.md`.

**D8. In-process mode is unchanged.** With no worker the server loads under K through the existing paths and `frames` is unused. The
conformance suite runs on both backends and stays identical. Process isolation with the cache off still refuses to start (ADR-0164),
so the server always holds K.

## Alternatives considered

- **A read-only Landlock view of the cache, workers keeping K.** Workers still hold K, so #1511 stays open, and they cannot write
  markers.
- **Ed25519 signatures in place of the MAC.** It collides with the entry format, and a miss still needs the server.
- **An untagged channel.** It adds a second path to the `unsafe` deserialize and breaks ADR-0119 D7.
- **K_b per spawn.** It buys nothing over per boot and costs a re-tag per worker.
- **`seal` in the server in place of `reseal`.** It deserializes in the server on every hit.
- **A census admit in the server.** It needs a new safe accessor in the reviewed `restact-cwasm` crate, and the worker's `open`
  already admits against the same constant.
- **A sealed `memfd` on an inherited descriptor.** It is zero-copy but contradicts the three-descriptor rule and needs `SCM_RIGHTS`
  or a descriptor plan per worker. The memo gets most of the benefit.
- **A per-exchange byte budget.** It fails legitimate reload churn (ADR-0168 D6), and the request deadline already bounds the exchange.
- **A check that a deployment references the sha (R2).** It is not a boundary, since a filesystem worker's store grant is read-write and
  a PostgreSQL worker holds the database credentials, so an escaped worker can write the record that passes it. A guest cannot name a
  sha in any case: composition names routes and the worker resolves them. It costs a store read per miss, there being no index from
  sha to deployment, and adds a race a redeploy between the record read and the check would turn into a failed request that works
  in-process. Integrity rests on content addressing, K and the trusted compile child; resources rest on the 256 cap, the deadline,
  the scheduler's classes and the compile limits.
- **Workers keep compiling under a derived per-worker key.** The server must still trust worker-written entries or verify them under a
  list of keys, the slot and marker files stay, and workers keep exec, the cache grant and `/proc`.

## Consequences

- An escaped worker holds no key that opens or seals the on-disk cache and cannot write the cache directory, in `required` and in
  `best-effort` on a Landlock kernel. It can forge frames, which ends its own exchange (a forged `forfeit` only raises its own call's charge; see [the `forfeit` frame](#the-forfeit-frame)), and ask the server to compile any blob it can
  write into the store. That compile is correct for exactly those bytes, keyed by their digest, and charged to the request's
  principal, so it is a deploy of those bytes into the cache. The store rewrite ADR-0177 records as residual dominates it.
- Every worker load copies an entry over a pipe, about 17 MB for a compiled runner. Without the memo that is two HMAC-SHA256 passes in
  the server per load, an estimate of roughly 20 ms of server CPU per script request, not a measurement. 256 large components in one
  request multiply that work and the deadline bounds it.
- Concurrent workers asking for one sha share one compile, which ends the duplicate compile of restactd#1532.
- A cache root that overlaps a worker grant refuses boot (D7), unless confinement is `off`. No deployments exist, so nothing migrates.
- The engine fingerprint must match between the server and its workers or every load fails, with no fallback. The query carries `fp`
  so the mismatch is diagnosable.
- "Worker stdout is sacred" becomes "only frames: queries and the reply".
- Query kinds are added one each: this decision enables `artifact`, restactd#1593 enables `pairwise`, and neither re-wires the frames.

## Channel reach

Host-internal and neutral to every channel, per ADR-0052. The HTTP API (statuses are pinned to in-process parity), the `restact`
client, the `restact mcp` bridge, the SDK and the plugins see no change. The one operator-facing piece is the
`RESTACT_COMPILE_CACHE_DIR` row of the configuration reference and the host-config cheat-sheet, which gain the boot refusal of D7.

## Residual risk

- **`RESTACT_WORKER_CONFINEMENT=off`, or `best-effort` on a kernel without Landlock (R6).** A worker runs as the server's user with
  no filesystem rules, so it can read `<root>/key` (mode 0600, same user) and plant entries. This decision removes the key from the
  wire in every mode but keeps it unreachable on disk only where Landlock applies. Only a separate uid closes it, which ADR-0177
  does not plan. restactd#1511 closes with this residual documented in `docs/project/limits.md` and
  `docs/architecture/security-model.md`.
- **The server's CPU** carries the hashing of every load that is not answered from memory (D6).
- **A later narrowing of a worker's store access** would turn the artifact channel into a way to read any blob's compiled form by sha.
  That narrowing should bind each ask to a route and revisit R2.

## References

- restactd#1511 (this decision), #1512 (worker confinement), #1393 (retained compiled components), #1532 (the duplicate compile), #1593
  (the pairwise query).
- ADR-0052 (channel reach), ADR-0119 (verified compile cache), ADR-0164 (compile child), ADR-0172 (the cache's runtime bound),
  ADR-0177 (worker confinement), ADR-0178 (non-dumpable workers).
- ADR-0168 D6 (reload classes) carries a note that in a worker the server derives a reload's class per exchange, and that the
  worker's loaded-component census is read from the entry it was sent.
- `host/src/frames.rs`, `host/cwasm/src/lib.rs`, `host/src/process_exec.rs`, `host/src/confine.rs`.

## The `commit` frame (ADR-0185)

[ADR-0185](0185-commit-grant-before-a-worker-batch.md) adds one worker-to-parent frame type, `commit` (byte 4, empty payload), sent by host code before an atomic batch write. The parent answers it with a one-byte `answer`. A forged `commit` can move the kill deadline at most 10 s past the original.

## The `forfeit` frame

One more worker-to-parent frame type, `forfeit` (byte 5, a payload of exactly eight bytes: a big-endian `u64` of fuel). A worker sends one for each trapped frame with a non-zero forfeit in the request's own call tree, carrying the forfeit that frame was charged (ADR-0022 item 12); a lifecycle hook's tree is billed to its registrant and sends none. The parent tallies the figures as the frames-reader thread reads them, saturating, and answers nothing. A reply's own `consumed_fuel` already includes the forfeits, so the tally is read only when the parent kills the worker: the call is then charged the root verb's fuel limit plus the tally of the figures read before the kill, and the worker's figure can only raise the bill. A `forfeit` payload of any other length ends the exchange like any malformed frame. A forged forfeit can raise its own call's charge, never another's.

No count is kept, since a legal tree may trap many frames, and the sum saturates. What bounds a flood is time: the reader tallies while the exchange runs, which the deadline bounds, and keeps tallying for 250 ms after `serve_exchange` returns, while the kill lands. Nothing waits for it, so the charge holds the figures read before the kill. A 64 KiB pipe holds about 5,000 13-byte frames, which the reader clears in milliseconds, so 250 ms covers what a killed worker wrote last. Then the reader stops, even if a process that escaped the worker still holds the pipe, so a flood costs the parent parse time for the exchange plus that window and no core past it.

## Marks of a lost worker

A worker names each object in a one-way `mark` frame before it stores a `pending` mark on it; the parent keeps at most `MAX_PENDING_MARKS` of them and sends no answer.
