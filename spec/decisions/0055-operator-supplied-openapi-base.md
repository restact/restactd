# ADR-0055 — Operator-supplied OpenAPI base document

- Status: accepted
- Date: 2026-07-06

## Context

ADR-0054 gave `/openapi.json` a generated OpenAPI 3.1 document of the server's live surface, but that
document's `paths` are, by construction, ONLY deployed-verb routes — the SAME registry iteration
discovery uses. The bare-object **data plane** (`GET`/`PUT`/`DELETE /v1/<obj>`, ADR-0023) has no
per-object schema anywhere: it is real REST, but the host has no registered notion of what properties
an object "should" have, so there is nothing for a generator to iterate.

This showed up concretely in the book-API demo (root `DEMO.md`, `scripts/seed-demo.sh`): the seeded
`library/book/{id}` etc. objects are the whole point of the forge-loop exercise, but an agent pointed at
`/openapi.json` saw no trace of them and fell back to blind curl probing to learn the shape of `title`/
`pages`/`author`/`series`.

Two ways to close that gap were considered:

1. **Infer** a data-plane schema from observed instances (sample a few objects under a prefix, guess
   property types). Rejected: guessing from live data is unsound (an absent property isn't
   distinguishable from a null-valued one, types are all strings on the wire, and a sparse/evolving
   object shape would make the inferred schema flicker between requests) and it silently manufactures
   documentation the operator never reviewed or approved — aliability once an agent starts trusting it.
2. **Let the operator supply a base document** that already describes the data plane by hand (exactly
   the tool a human technical writer would reach for), and have the host merge the ADR-0054 generated
   parts into it. Accepted: the operator is the only party who actually knows the intended shape of
   their objects, and hand-written documentation is uncontroversially the norm for REST APIs generally.

## Decision

### 1. `RESTACT_OPENAPI_SPEC=<path>`

An operator MAY point the host at a base OpenAPI 3.1 document. Read once at startup: `.yaml`/`.yml`
parses as YAML (`serde_yaml_ng`), anything else as JSON, into a `serde_json::Value` held on `AppState`.
A missing file or a syntax error is **fatal at startup** — same posture as a bad `RESTACT_DATABASE_URL`:
a broken base is an operator configuration mistake, caught immediately rather than silently ignored or
serving a stale/partial document. Absent (the default) → `/openapi.json` behaves exactly as ADR-0054
specified, unchanged.

### 2. The merge (`GET /openapi.json`, per request)

When a base is loaded, every request MERGES it with the SAME generated parts ADR-0054 produces (never
a second code path, so the live parts can't drift):

- **`info."x-restact"` is ALWAYS overwritten** with the live `service_config_json` — never a stale
  operator claim, exactly the ADR-0054 no-drift invariant extended to the merged case. The base's
  `info.title`/`info.version`/other `info` keys and the top-level `openapi` version field are otherwise
  preserved untouched; only when the base omits `info`/`openapi` entirely are the generator's own
  defaults filled in.
- **Per generated verb path+method:**
  - path present, method present (a collision — the operator documented the same verb): the
    OPERATOR's operation object (summary, request/response schemas, everything) is kept as-is, and
    ONLY its `x-restact-verb` member is overwritten with the live, redacted descriptor — so an
    operator-authored schema enrichment survives, but the descriptor (capabilities, call graph, kind)
    can never go stale or claim authority the running server doesn't grant.
  - path present, method absent: the generated operation is inserted beside the operator's other
    methods on that path.
  - path absent: the whole generated path item is inserted.
- **Everything else in the base passes through untouched** — data-plane paths, `servers`,
  `components`, prose, and even routes documenting a verb that isn't (or isn't currently) deployed. The
  base is the ONLY source of data-plane documentation; the host performs **no automated data-plane
  generation or schema inference** — extending ADR-0054's redaction invariant, not replacing it.

The merge is pure `serde_json::Value` transformation (`merge_openapi_base` in `openapi_doc.rs`), so it
is unit-testable without an HTTP round trip. ETag/304 machinery is unchanged — it hashes whatever the
final merged body is.

### 3. Demo wiring + a worked sample

`openapi/examples/library.openapi.yaml` is a new annotated example — modeled on `docs.openapi.yaml` —
documenting the seeded book/author/series data plane with the seeder's real fields (string-valued;
`author`/`series` hold another object's slug). It deliberately does NOT document any aggregate verb:
the forge-loop demo's premise is that the agent must notice the gap and forge that verb itself, so the
doc must not hand it the answer. Root `DEMO.md` wires `RESTACT_OPENAPI_SPEC` at it.

## Rationale

Keeping the base entirely operator-authored (never inferred) means the host makes no claim about data
it can't actually verify structurally, and it composes cleanly with the ADR-0054 invariant: whichever
parts are "live" (`x-restact`, verb descriptors) stay live under merge, and whichever parts are
declarative prose (the base) stay exactly what the operator wrote. The collision rule (keep the
operator's operation, refresh only the descriptor) means an operator can enrich a verb's OpenAPI
operation with real request/response schemas — the actual point of documenting verbs by hand — without
that enrichment being clobbered by regeneration, while the descriptor itself still can't be forged into
claiming capabilities the server doesn't grant.

## Consequences

- `host/src/openapi_doc.rs`: `load_openapi_base` (the fallible loader) + `merge_openapi_base` (the pure
  merge) + `openapi_document` now branches on `AppState::openapi_base`. `host/src/app_state.rs`: new
  `openapi_base: Option<serde_json::Value>` field. `host/src/lib.rs`: `RESTACT_OPENAPI_SPEC` startup
  wiring, fatal on load failure. `host/Cargo.toml`: `serde_yaml_ng` dependency (already in the workspace
  tree via `mcp/`).
- New `openapi/examples/library.openapi.yaml`; `python3 openapi/scripts/validate.py` covers it.
- No WIT change, no x-restact schema change (no new fields needed — the merge is host-side behavior,
  not a new protocol member), no new discovery feature token (`/openapi.json` stays "the one surface
  with no on/off env var" per the root `CLAUDE.md`; a base document changes what body it serves, not
  whether it's served).
- `plugins/restact-client/skills/*/SKILL.md`: an OpenAPI-first lead-block rule (read the OpenAPI
  document right after discovery, before manual probing) plus updated `references/*.md` cheat-sheets in
  `restact-http-basics`.

## Verification

Unit tests in `openapi_doc.rs` (x-restact always overwritten; base `info`/`openapi` preserved; the
collision/insert-beside/insert-whole merge rules; undeployed documented routes untouched; YAML and
JSON both load; the loader returns `Err` on a missing file or bad syntax — never a panic). An in-crate
HTTP test (`http_tests.rs`) starts state with a temp base spec and asserts the merged document serves
the base's data-plane path, a live verb route with an injected descriptor, an overwritten `x-restact`,
and that `ETag`/304 still works. `scripts/spike-smoke.sh` starts the host with
`RESTACT_OPENAPI_SPEC=openapi/examples/library.openapi.yaml` and asserts the merged document contains
the base's `/v1/library/book/{id}` path alongside a live verb route, and that `info."x-restact".version`
matches discovery (the overwrite invariant) — the existing ADR-0054 OpenAPI asserts stay green
unmodified. `python3 openapi/scripts/validate.py` validates the new example.
