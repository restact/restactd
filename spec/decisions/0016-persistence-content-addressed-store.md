# ADR-0016 — Persistence via a content-addressed store behind a `Store` trait

- Status: accepted
- Date: 2026-05-29

## Context

The Phase 1 spike kept everything in memory: uploaded components and their deployment metadata
vanished on restart. Phase 4 Milestone C needs durable storage so the reference host survives a
restart, can content-address modules (dedup + provenance + the future precompiled-`.cwasm` cache),
and exposes a seam where a production deployment can swap in a heavier backend. The Internet-Draft's
security section also calls for content-addressing and provenance of stored modules.

We considered: (a) embedded SQLite (`rusqlite`) — transactional, single-file, but adds a C
dependency and implies stronger consistency than we currently advertise; (b) an embedded pure-Rust
KV (`redb`/`sled`); (c) a content-addressed **filesystem** store (blobs named by hash) plus a JSON
manifest, using only the crates already present (`serde`, `serde_json`, `sha2`, `std::fs`).

## Decision

Define a small **`Store` trait** (put/get content-addressed blobs; put/list deployment records) with
two implementations:

- **`MemStore`** — in-memory, ephemeral. The **default**, used by tests and the spike; nothing
  survives a restart.
- **`FsStore`** — a content-addressed directory (`blobs/<sha256>.wasm`, write-once) plus a
  `deployments.json` manifest, written atomically (temp + rename). **Durable** across restarts.

The backend is selected at startup by the `RESTACT_DATA_DIR` environment variable: unset → `MemStore`;
set → `FsStore` rooted there. The in-memory verb registry (resolution index) is rebuilt from the
store on startup by reading each record's blob and recompiling it.

Verb deployment goes through one pipeline in the executor: validate (compile) → import allow-list →
write blob + record → index in memory. Component bytes are content-addressed by SHA-256, so identical
modules are stored once and share an `InstancePre` (Milestone E-1).

## Rationale

- Zero new dependencies; the content store is trivially inspectable (`ls blobs/`, `cat
  deployments.json`) — fitting for a reference implementation.
- Content addressing is the natural substrate for dedup, provenance, and the self-produced
  precompiled `.cwasm` cache (Milestone E-2 / C), and matches the draft's "content-address and sign
  stored modules" guidance.
- A filesystem store offers no cross-record transaction, which honestly matches the `eventual`
  consistency level the host advertises today (ADR-0013). A future backend (SQLite) can raise that.
- The `Store` trait is the seam: a production or cloud deployment swaps the implementation without
  touching the executor, registry, or HTTP layer.

## Consequences

- New `host/src/store.rs` (`Store`, `MemStore`, `FsStore`, `DeploymentRecord`); the executor owns an
  `Arc<dyn Store>` and rebuilds its index on startup.
- Provenance recorded now: content hash, declared imports, source media type, upload timestamp.
  **Uploader identity** is deferred to ADR-0008 auth (Milestone D); **cryptographic signing**
  (Sigstore + transparency log) needs external infrastructure and is a later follow-up.
- **Per-tenant quotas** depend on a principal (Milestone D) and are deferred; the store gives them a
  home once identity exists.
- Precompiled-`.cwasm` serialization (Milestone E-2) slots into the same content store under a
  self-produced, hash-verified key.
