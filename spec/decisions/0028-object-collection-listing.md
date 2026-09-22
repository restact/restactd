# ADR-0028 — Object collection listing (`GET /v1`)

- Status: accepted
- Date: 2026-06-02

## Context

The object data plane ([ADR-0023](0023-object-data-capability.md)) lets a client read and write a
bare object's stored representation: `GET`/`PUT /v1/<obj>`. But there was no way to **enumerate**
the objects that have data — the `Store` trait exposed only `get_attrs`/`put_attrs` keyed by an
exact path. A caller had to already know an object's path to read it.

That gap shows up most in the playground (`site/playground.html`): you can author/deploy a verb and
invoke it, but to "build something and then test it" you also need to seed an object's data, read it
back, and *see what objects exist* — a build-and-test loop the verb-only console couldn't close.

Enumeration has two real constraints:

1. **`FsStore` can't recover paths from disk.** Object state lives at
   `state/<sha256(object_path)>.json` (the filename is a hash so any path string is a legal key) and
   the file holds only the attribute map. The path is therefore unrecoverable by scanning the
   directory.
2. **The threat model is untrusted callers.** A listing must not become a way to discover objects —
   or property counts — a caller could not already read directly.

## Decision

Add an OPTIONAL, discovery-gated **object collection listing**: `GET /v1` returns
`{ "objects": [ { "path", "properties" }, … ] }`, advertised by the `object-listing` feature token.

- **Store seam.** `Store::list_objects()` returns every object-state key the store holds — raw,
  including the internal `@shared/<def>` keys. It is a pure persistence layer and does not apply the
  addressability rule.
  - `MemStore`: the keys of its attribute map.
  - `FsStore`: a new `objects.json` index (mirroring `deployments.json`), since the state filenames
    are path hashes. **The on-disk file is authoritative** (review OPS-1): `list_objects` reads it
    fresh and `put_attrs` does a read-merge-write of it for a not-yet-seen path. A per-process
    `BTreeSet` is kept only as a "definitely-indexed" cache so repeat writes skip all index I/O. This
    matters under process isolation: an isolation *worker* runs in its own process with its own
    `FsStore`, so if the in-memory set were authoritative the parent's `GET /v1` would miss objects a
    worker created (and a parent rewrite-from-cache could drop them). Reading the file fresh and
    merging on write makes parent and worker share one source of truth. A corrupt/unreadable
    `objects.json` degrades to an empty index *with a warning* rather than failing — the object data
    under `state/` is intact (review OPS-2).
- **Executor seam.** `Executor::object_paths()` filters the store's raw keys to client-addressable
  paths (`is_addressable_object_path`) — dropping the `@` namespace — and sorts them. The process
  backend delegates to its in-process `inner`, like `object_get`/`object_put` (parent-side state).
- **Handler.** `GET /v1` authenticates, then for each `object_paths()` entry calls the existing
  `object_get(path, principal)` and includes the path only when it returns a **non-empty** readable
  map; `properties` is that map's size. Reusing `object_get` makes the security invariant structural:
  **the listing is a subset of what `GET /v1/<obj>` would reveal** — it can never name an object, or
  count a property, the caller couldn't read directly. The `@` namespace is excluded twice (store
  filter + the data plane's own confinement check).
- **Pagination.** `GET /v1` is paginated ([AIP-158](https://google.aip.dev/158)): `?pageSize` (default
  and hard max 1000) bounds per-request work — without a cap, an unauthenticated O(objects) scan (one
  `object_get`/state-file read per object) is an asymmetric-cost DoS (review PERF-1). `?pageToken`
  resumes strictly after the path it names; the response carries `nextPageToken` (the last path of a
  full page) **only** when a further readable object exists — never a silent truncation.
- **Routing.** `GET /v1` (the API root = the object collection). It does not overlap `/v1/modules`
  or the `/v1/{*path}` catch-all (which requires ≥1 segment), and the empty path is not a valid
  object, so the root is free to mean "the collection". `/v1/objects` was rejected — it would shadow
  an object literally named `objects`.

## Consequences

- The playground gains an objects panel (save/get + a browser populated from `GET /v1`) and the
  verb table becomes a way to load + edit existing verbs; the build-and-test loop closes.
- **Security posture — anonymous enumerability.** Under the default anonymous, public-read deployment
  (`RESTACT_JWT_SECRET` unset; undeclared properties default to public read), `GET /v1` lets any
  unauthenticated caller enumerate every object that has readable data — a full inventory in one
  request. This is a *strict subset* of what the data plane already exposes anonymously (the same
  caller can already `GET /v1/<obj>`), and the only thing removed is the "must already know the path"
  obscurity, which was never a security control. Operators who want non-enumerable storage MUST enable
  auth (bearer / trusted-identity perimeter) and non-public read ACLs, and SHOULD rate-limit
  (`RESTACT_MAX_INFLIGHT`, a reverse proxy) before exposing `GET /v1` to untrusted callers — note the
  per-tenant quota (`RESTACT_QUOTA_*`) meters writes/fuel, not this read.
- **`FsStore` migration note.** Objects written before `objects.json` existed are not in the index
  and won't appear until they are next written. Host-seeded objects (`bootstrap_docs`) are
  re-written on every boot, so they self-heal; a long-lived data dir with pre-existing user objects
  would need a one-time rewrite (or a future index-rebuild) to list those. Acceptable for v1.
- **Append-only index.** `objects.json` only ever grows — there is no object DELETE in v1, so nothing
  prunes it. When a data-plane DELETE is added it MUST also remove the path from the index (otherwise
  ghost entries accrue; `object_get` returns empty for a gone object so the listing still omits it,
  but the file grows unbounded). Tracked in `DEFERRED.md`. A rare cross-process interleave of two
  first-writes can also drop one from the index; it self-heals on that path's next write.
- **Cost / bound.** The listing calls `object_get` per object (one state-file read each under
  `FsStore`); pagination (above) caps per-request work at `pageSize` (≤1000). A future filtered
  variant ([AIP-160](https://google.aip.dev/160)) can narrow it further.
- The frozen WIT contract is untouched — this is an HTTP/storage feature, not a guest capability.
- Advertised in discovery (`object-listing`), enumerated in `featureToken`
  (`openapi/x-restact-extension.schema.json`), specified in the draft (§Object collection listing),
  gated in the conformance suite (`OPT/OBJLIST-01`, `AUTHZ/OBJLIST-FILTER`), and the playground's
  output encoding is regression-tested (`site/play.test.mjs`).

## Amendment (2026-09-22) — the access log is escaped, and its scope is operator-selectable

[ADR-0100](0100-observability-tracing-otlp.md) D10 changes two things about the `access …` line
this ADR defined.

**Escaping, unconditionally.** `path` and `subject` pass through `escape_field` (fix round 2, R8 —
the stricter sibling of `escape_for_audit`, needed here because this line's grammar puts a
variable-width, caller-influenced field BEFORE fixed ones) before the line is built, so one access
event is exactly one stderr line, and one field is exactly one token: every ASCII control byte
(tab included), the space, and the backslash become a `\xNN` escape, so a value contains none of
those bytes. Round 1 of this amendment closed only the newline vector — a caller who could reach
any emitting site with a crafted object path could write a newline into an operator-facing line
and forge a second one; a tab and every non-control byte, including a literal space, still passed
through, so a crafted path could still write a `key=value`-looking token ahead of a real field for
any parser that splits on spaces and reads the first occurrence of each key. Fix round 2 closes
that too: a parser MAY split the line on single ASCII spaces and read each field at its first
occurrence, and get the right answer. `path` continues to come from the
**matched route parameter** and never from `req.uri()` — that was already true at every call site
and is restated here as an invariant to preserve, not as a change. The grammar —
`access method=… path=… subject=… status=…` — is unchanged.

**The scope this line actually had.** This ADR's own summary, and `docs/configuration.md`, said
"data-plane + `GET /v1`". The emitting sites are in fact eight: the bare-object data plane, the
`?meta=…` facet read, the accessor-dispatch exit, the `GET /v1` listing, the SSE subscribe arm
(with a synthetic `method=GET-SSE`), registration create and delete, and the sub-token mint (at
`/tokens/sub`, without the `/v1` prefix the others carry). Anything auditing this line's volume — including the
downstream count-based assertions — takes that list as its baseline.

**Scope, behind a second switch.** `RESTACT_ACCESS_LOG` keeps exactly those sites. A new
`RESTACT_ACCESS_LOG_INVOCATIONS` (default off, inert unless `RESTACT_ACCESS_LOG` is on) extends
the same line to verb invocations, one line per invocation, with `path` including the `:verb`
suffix and **no new field**. A second switch rather than a widening, because this line's volume is
deployed behaviour and count-based assertions exist downstream.

Nothing else about the line changes: it still never logs object values, and it remains the
unsampled record of record — ADR-0100's metric route labels fold into an overflow series past
their cardinality limit, and this line does not.
