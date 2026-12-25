---
status: accepted
amends: [19, 50]
summary: >-
  Persistence sits behind a small Store trait with an ephemeral in-memory default and a durable
  content-addressed filesystem store. Modules are written once by SHA-256, and the in-memory verb
  index is rebuilt from the store at startup without compiling; a record whose code cannot be read
  is fenced, not dropped.
---
# ADR-0016 — Persistence via a content-addressed store behind a `Store` trait

## Context

An in-memory-only host loses uploaded components and their deployment metadata on restart. The
reference host needs durable storage so it survives a restart, can content-address modules (dedup
+ provenance), and exposes a seam where a production deployment can swap in a heavier backend. The
Internet-Draft's security section also calls for content-addressing and provenance of stored
modules.

## Decision

Define a small **`Store` trait** (put/get content-addressed blobs; put/list deployment records) with
two implementations:

- **`MemStore`** — in-memory, ephemeral. The **default**, used by tests; nothing survives a restart.
- **`FsStore`** — a content-addressed directory (`blobs/<sha256>.wasm`, write-once) plus a
  `deployments.json` manifest, written atomically (temp + rename). **Durable** across restarts.

The backend is selected at startup by the `RESTACT_DATA_DIR` environment variable: unset →
`MemStore`; set → `FsStore` rooted there. The in-memory verb registry (resolution index) is
rebuilt from the store on startup from each record's persisted metadata; components are compiled
lazily on first use ([ADR-0022](0022-review-hardening-decisions.md)).

Verb deployment goes through one pipeline in the executor: validate → import allow-list →
write blob + record → index in memory. Component bytes are content-addressed by SHA-256, so
identical modules are stored once and share an `InstancePre`.

The trait has since grown the object, listing, query and blob surfaces
([ADR-0028](0028-object-collection-listing.md), [ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md))
and a PostgreSQL implementation ([ADR-0050](0050-postgres-active-active-backend.md)).

## Alternatives considered

Embedded SQLite (`rusqlite`) is transactional and single-file but adds a C dependency and implies
stronger consistency than the host advertises. An embedded pure-Rust KV (`redb`/`sled`) adds a
dependency without a need. A content-addressed **filesystem** store plus a JSON manifest uses only
crates already present (`serde`, `serde_json`, `sha2`, `std::fs`).

## Rationale

- Zero new dependencies; the content store is trivially inspectable (`ls blobs/`, `cat
  deployments.json`) — fitting for a reference implementation.
- Content addressing is the natural substrate for dedup and provenance, and matches the draft's
  "content-address and sign stored modules" guidance.
- A filesystem store offers no cross-record transaction, which matches the `conditional`
  consistency level the host advertises by default
  ([ADR-0013](0013-consistency-and-transactions.md)).
- The `Store` trait is the seam: a production or cloud deployment swaps the implementation without
  touching the executor, registry, or HTTP layer.

## Consequences

- Provenance recorded: content hash, declared imports, source media type, upload timestamp and the
  uploader (`owner`, [ADR-0017](0017-auth-depth-reference-host.md)). Cryptographic signing
  (Sigstore + transparency log) needs external infrastructure and is not implemented
  ([ADR-0003](0003-untrusted-upload-trust-model.md)).
- Per-tenant quotas key on the principal (`quota.rs`, [ADR-0057](0057-windowed-quota.md)).
- There is no precompiled-`.cwasm` cache in the content store. The host keeps its own compile
  cache under `RESTACT_COMPILE_CACHE_DIR`, so a process-isolation worker does not recompile the
  QuickJS and monty runners on every request. The server produces every entry itself, seals it with
  an HMAC and verifies it in memory before loading, and an entry that fails the check is recompiled;
  the host never accepts a precompiled artifact from a client. wasmtime's own cache is not used
  ([ADR-0119](0119-verified-compile-cache.md)), which closes the draft's integrity requirement for
  precompiled artifacts (restact#323).

## Amendment (2026-11-21, restactd#1769): a record whose code cannot be read keeps its place

Accepted by Christopher Byrd, 2026-11-21.

Restore indexes each record from its persisted metadata, but reads the code blob to classify it. A record whose blob is missing, or whose read fails, would otherwise be left out of the registry. Its property declarations would then go with it. An undeclared property reads as public and writes as owner-only, so one blob fault would turn a declared `read: owner` into a public read: on the data plane after a restart, and in every isolation worker. Leaving the record out would also unmask any less specific definition or ancestor hook it shadows.

- **Fence, not skip.** When restore cannot read a record's code blob, it still indexes the record as a fenced entry. The entry keeps the record's property declarations, policy, place in resolution, `paused` flag and HTTP declaration, but carries no runnable code. This holds at server boot, in the isolation worker's restore and in the PostgreSQL reconcile. A record that ADR-0024 retires (readable bytes that are not a component, with no source binding) is still skipped.
- **A live entry is kept only while it runs the record's code.** When the node already holds a runnable entry for the same code (the record's SHA-256), a failed read keeps that entry. When the held entry runs older code, the fenced record replaces it, so the record's current declarations apply and the superseded code stops running. A fenced entry is never treated as current code, so each reconcile reads its blob again and lifts the fence once the read succeeds.
- **Invoking a fenced verb.** The invocation is refused right after the execute check, so a caller who may not run the verb learns nothing of the store. A failed read answers `503 unavailable` with `Retry-After: 1` and the detail "the verb's stored code could not be read; retry". A blob that is missing, or whose bytes fail the integrity or size check, answers `503 unavailable` with no `Retry-After` and the detail "the verb's stored code is missing or damaged; an operator must restore it, or its owner must redeploy it". The refusal applies to every path into a verb: a root call, a composed call, a lifecycle hook, and a schedule or subscription firing. A fenced hook still stops resolution, as a paused one does (ADR-0111 D4).
- **The deployment list cannot be read.** A server refuses to start, as the boot identity check already does on the same read. A worker indexes nothing and answers every request, before any guest code runs, with `503 unavailable`, `Retry-After: 1` and the detail "the list of deployed verbs could not be read; retry". It does not retry: the client's retry starts a fresh worker.
- **A failed admin reset.** Reset clears the registry before it wipes the store. If the wipe fails, the node indexes again what the store still lists, fencing as above, so no declaration is lost. If the deployment list cannot be read either, the node answers every request with the same `503` as such a worker until a reconcile or a successful reset reads the list again, except the health probes, discovery, the OpenAPI document and the reset itself. The same refusal holds from the registry clear until the wipe has ended, and after a clear or a wipe that stopped unexpectedly. *(Amended 2026-12-24, accepted by Christopher Byrd.)*
- **Isolation.** The worker replies; it never exits over a store fault. It reports one in a host-typed field, `WireResponse.store_fault`, which only the worker host's start, restore or fence check sets: a worker that cannot open the store or build its executor reports the failed read too, except one that cannot establish the cross-process write locks, which refuses to start (ADR-0072 D-2). The parent then serves its own detail and `Retry-After`, and never reads either from the text of an error (as ADR-0130 D4 and ADR-0161 D13 do). Because the verb never ran, the parent releases any replay or idempotency claim. A fenced definition resolves in the worker as it does in the parent, so ADR-0161 D13's pin matches, and the request answers the store fault, not "the verb's deployment changed".
- **Management, discovery, deletion.** Discovery lists a fenced verb, since its deployment exists. Management writes keep their own store re-read and its refusals (ADR-0131, ADR-0155). Deleting a fenced verb removes it like any other, and redeploying it writes its code and lifts the fence. On a store shared by several nodes, a redeploy drops history entries whose code is no longer stored, so the store accepts the new record, and the node logs how many it dropped.
- **Both backends and every store.** The server and the worker share one per-record restore, and the parent maps the wire flag to the answer the in-process executor gives. Mem, Fs and PostgreSQL feed it through `Store::deployments` and the blob read.
- **Threat model.** An uploader cannot cause the fault. A store fault, or load that provokes one, gains the uploader nothing: declarations, policy and shadowing stay as deployed, and only the fenced verb is unavailable. Refusing boot over one bad blob was rejected, because a single damaged blob would then stop every node at restart.

## Amendment (2026-11-24, restactd#1816): an isolation worker fences a record's code at invoke, not at restore

Accepted by Christopher Byrd, 2026-11-24.

Under process isolation every call runs in a fresh worker that restores the registry first. Reading each deployed blob there, to learn whether it is a component, made every call's cost follow the number of distinct deployed components, and one tenant's deploys slowed every other tenant's calls. At 10,000 distinct components on PostgreSQL a call spent about 4 s on those reads. The worker needs one bit per record, not the bytes.

- **The kind is recorded.** A `DeploymentRecord` carries `component`, set by the host at every write of code (deploy, `:code` replacement, rollback, script verbs, boot deploys) and never a deploy parameter. A rewrite of policy, properties or owner carries it unchanged. A record without it reads as unknown, so records written before the field load as they did.
- **The worker restores without reading.** Under `StoreRole::IsolationWorker`, a record that states `component`, or that names a script source, is indexed with no blob read. Every other record is read at restore as before. The server's boot and reload paths are unchanged and still fence at restore.
- **The worker fences at invoke.** Right after the fenced-entry check, every frame, hook and firing that runs code checks the blob it runs, once per distinct blob per invocation. An absent, oversize or damaged blob is `Missing`; a transient read error is `ReadError`; readable bytes that are not a component, for a record with no source binding, are `Missing`, so nothing runs. Each is handled as a fenced entry is: the same `store_fault` report, the same 503 and `Retry-After` from the parent, the restore's warning in the worker's log, and a replay or idempotency claim still released.
- **What a fenced record keeps.** The worker still holds the record's declarations, policy, place in resolution, `paused` flag and HTTP declaration, so a declared `read: owner` still refuses a non-owner and what the record shadows stays shadowed. The code that is not run is never read, so a fault in it fences nothing a call does not reach.
- **A wrong kind fails closed.** The field is host-derived, so only a store edit can make it wrong. A `component` claim over bytes that are not a component is refused at invoke; a module cannot be marked as a component by any request. Under such an edit the worker indexes a record the server would skip.
- **Authority.** A caller who may not execute a verb reads nothing, because the check follows the execute check. No authority path changes, and the worker gains no environment variable, path or socket.

This replaces, for the isolation worker, the Fence bullet's "when restore cannot read a record's code blob". Both backends, and Mem, Fs and PostgreSQL, answer a healthy verb, a missing blob, a damaged blob and an old-format record alike.
