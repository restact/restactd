---
status: accepted
summary: >-
  Persistence sits behind a small Store trait with an ephemeral in-memory default and a durable
  content-addressed filesystem store. Modules are written once by SHA-256, and the in-memory verb
  index is rebuilt from the store at startup without compiling.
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
