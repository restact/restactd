---
status: accepted
summary: >-
  `GET /v1` lists the caller's readable objects, `{objects:[{path, properties}]}`, behind feature
  `object-listing`. It runs on the ordered `Executor::query_objects` primitive with an ACL filter (so
  listing is a subset of what `GET /v1/<obj>` reveals) and keyset pagination (`pageSize` max 1000,
  `pageToken`, `nextPageToken`).
---
# ADR-0028 — Object collection listing (`GET /v1`)

## Context

The object data plane ([ADR-0023](0023-object-data-capability.md)) lets a client read and write a
bare object's stored representation (`GET`/`PUT /v1/<obj>`), but a caller had to already know an
object's path: nothing enumerated the objects that have data. A build-and-test loop (seed an object,
read it back, see what exists) needs enumeration.

Two constraints shape it:

1. **`FsStore` can't recover paths from disk.** Object state lives at
   `state/<sha256(object_path)>.json` and the file holds only the attribute map, so the path is
   unrecoverable by scanning the directory.
2. **The threat model is untrusted callers.** A listing must not become a way to discover objects —
   or property counts — a caller could not already read directly.

## Decision

Add an OPTIONAL, discovery-gated **object collection listing**: `GET /v1` returns
`{ "objects": [ { "path", "properties" }, … ] }`, advertised by the `object-listing` feature token.

- **Store seam.** The store keeps an object-path index: `MemStore` uses its attribute-map keys;
  `FsStore` keeps an `objects.json` index (mirroring `deployments.json`) that is **authoritative on
  disk** — read fresh, and read-merge-written for a not-yet-seen path, with a per-process
  "definitely-indexed" cache only to skip repeat I/O. This matters under process isolation: an
  isolation worker has its own `FsStore`, so an in-memory authority would make the parent's `GET /v1`
  miss objects a worker created. A corrupt `objects.json` degrades to an empty index with a warning;
  the data under `state/` is intact. Object `DELETE` ([ADR-0030](0030-object-binding-modes.md)) prunes
  the index via `delete_attrs`.
- **Executor seam.** `GET /v1` runs on `Executor::query_objects` (the ordered, keyset-cursor `query`
  primitive of [ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md), which rebased this
  implementation behavior-preservingly), which adds the ACL filter over the store's raw keys. Objects written before `objects.json` existed are not listed until rewritten (there is no
  backfill). The
  `@` namespace and other non-addressable keys (`is_addressable_object_path`) are excluded. The
  process backend delegates to its in-process `inner`.
- **Invariant.** The listing includes a path only when the caller's ACL-filtered read of it is
  non-empty (an empty object is listed for its owner, ADR-0030); `properties` is that map's size.
  **The listing is a subset of what `GET /v1/<obj>` would reveal** — it can never name an object, or
  count a property, the caller couldn't read directly.
- **Pagination.** Paginated per [AIP-158](https://google.aip.dev/158): `?pageSize` (default and hard
  max 1000, `MAX_PAGE_SIZE`) bounds per-request work — without a cap, an unauthenticated O(objects)
  scan is an asymmetric-cost DoS. `?pageToken` resumes strictly after the path it names; the response
  carries `nextPageToken` **only** when a further readable object exists — never a silent
  truncation. Further narrowing is ADR-0038.
- **Routing.** `GET /v1` (the API root = the object collection). It does not overlap `/v1/modules` or
  the `/v1/{*path}` catch-all (which requires at least one segment). `/v1/objects` was rejected: it
  would shadow an object literally named `objects`.
- **Access log.** With `RESTACT_ACCESS_LOG` set (off by default), data-plane and listing requests log
  one `access method=… path=… subject=… status=…` line to stderr — never object values. See below.

## Consequences

- **Security posture — anonymous enumerability.** On a host with no authentication configured and
  public-read undeclared properties, `GET /v1` lets any caller enumerate every object that has
  readable data in one request. This is a *strict subset* of what the data plane already exposes
  anonymously; only the "must already know the path" obscurity is removed, which was never a
  security control. Operators who want non-enumerable storage MUST enable auth and non-public read
  ACLs (an authenticated host defaults to `strict` object binding, ADR-0113), and SHOULD rate-limit
  (`RESTACT_MAX_INFLIGHT`, a reverse proxy) before exposing `GET /v1` to untrusted callers; the
  per-tenant quota meters writes/fuel, not this read.
- A rare cross-process interleave of two first-writes can drop one from the index; it self-heals on
  that path's next write.
- The frozen WIT contract is untouched — an HTTP/storage feature, not a guest capability.
- Advertised in discovery (`object-listing`), enumerated in `featureToken`
  (`openapi/x-restact-extension.schema.json`), specified in the draft (§Object collection listing),
  gated in conformance (`OPT/OBJLIST-01`, `AUTHZ/OBJLIST-FILTER`).

## Access log

[ADR-0100](0100-observability-tracing-otlp.md) D10 governs the `access …` line.

**Escaping, unconditionally.** `path` and `subject` pass through `escape_field` before the line is
built, so one access event is exactly one stderr line and one field is exactly one token: every ASCII
control byte (tab included), the space and the backslash become a `\xNN` escape. A parser MAY split
the line on single ASCII spaces and read each field at its first occurrence. `path` comes from the
**matched route parameter**, never from `req.uri()` — an invariant to preserve. The grammar
`access method=… path=… subject=… status=…` is fixed.

**Scope.** `RESTACT_ACCESS_LOG` covers every emitting site: the bare-object data plane, the
`?meta=…` facet read, the accessor-dispatch exit, the `GET /v1` listing, the SSE subscribe arm (a
synthetic `method=GET-SSE`), registration create and delete, the sub-token mint (at `/tokens/sub`,
without the `/v1` prefix), the grant and token routes (`/v1/tokens/grants`, `/tokens/exchange`,
grant redeem) and the MCP facet (synthetic method `MCP`). The authoritative list is the operator
row in [`docs/configuration.md`](../../docs/configuration.md). `RESTACT_ACCESS_LOG_INVOCATIONS` (default off, inert unless
`RESTACT_ACCESS_LOG` is on) extends the same line to verb invocations, one line per invocation, with
`path` including the `:verb` suffix and no new field. It is a second switch rather than a widening
because this line's volume is deployed behaviour. The line never logs object values and remains the
unsampled record of record: ADR-0100's metric route labels fold into an overflow series past their
cardinality limit, and this line does not.
