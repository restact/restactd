---
status: accepted
summary: >-
  RESTACT_OPENAPI_SPEC points at an operator-authored OpenAPI 3.1 base document; GET /openapi.json merges the generated live parts into it. x-restact and each deployed verb's descriptor always stay live, a documented-and-deployed verb keeps the operator's operation object, and the base is the only source of data-plane documentation (no inference).
---
# ADR-0055 — Operator-supplied OpenAPI base document

## Context

ADR-0054 gave `/openapi.json` a generated OpenAPI 3.1 document of the server's live surface, but that
document's `paths` are, by construction, ONLY deployed-verb routes — the SAME registry iteration
discovery uses. The bare-object **data plane** (`GET`/`PUT`/`DELETE /act/<obj>`, ADR-0023) has no
per-object schema anywhere: it is real REST, but the host has no registered notion of what properties
an object "should" have, so there is nothing for a generator to iterate.

Concretely, an agent pointed at `/openapi.json` saw no trace of a seeded `library/book/{id}` object and fell back to blind curl probing to learn the shape of its properties.

Two ways to close that gap were considered:

1. **Infer** a data-plane schema from observed instances (sample a few objects under a prefix, guess
   property types). Rejected: guessing from live data is unsound (an absent property isn't
   distinguishable from a null-valued one, types are all strings on the wire, and a sparse/evolving
   object shape would make the inferred schema flicker between requests) and it silently manufactures
   documentation the operator never reviewed or approved — a liability once an agent starts trusting it.
2. **Let the operator supply a base document** that already describes the data plane by hand (exactly
   the tool a human technical writer would reach for), and have the host merge the ADR-0054 generated
   parts into it. Accepted: the operator is the only party who actually knows the intended shape of
   their objects, and hand-written documentation is uncontroversially the norm for REST APIs generally.

## Decision

### 1. `RESTACT_OPENAPI_SPEC=<path>`

An operator MAY point the host at a base OpenAPI 3.1 document. Read once at startup: `.yaml`/`.yml`
parses as YAML (`serde-saphyr`), anything else as JSON, into a `serde_json::Value` held on `AppState`.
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

### 3. A worked sample

`openapi/examples/library.openapi.yaml` is an annotated example, modeled on `docs.openapi.yaml`, documenting a book/author/series data plane (string-valued fields; `author`/`series` hold another object's slug). It deliberately documents no aggregate verb.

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

- `openapi_doc.rs` gains `load_openapi_base` (fallible loader) and `merge_openapi_base` (pure merge); `openapi_document` branches on `AppState::openapi_base`. A bad base file is fatal at startup. `.yaml`/`.yml` parses as YAML (`serde-saphyr`), else JSON. Against the `serde_yaml_ng` it replaced, `<<` merge keys now merge, a duplicate key is an error, `1_000` reads as 1000, `.inf`/`.nan` error, and `yes`/`no`/`on`/`off` stay strings. An integer outside 64 bits that fits in 128 is an error.
- `openapi/examples/library.openapi.yaml` is a worked example, validated by `python3 openapi/scripts/validate.py`.
- No WIT change, no x-restact schema change and no new discovery token: `/openapi.json` stays always-on ([ADR-0054](0054-discovery-advertised-openapi.md)); a base document changes what body it serves, not whether it is served.
- The `restact-client` plugin skills lead with an OpenAPI-first rule (read the document right after discovery, before manual probing).
- Coverage: unit tests in `openapi_doc.rs` (the merge rules, loader errors), an in-crate HTTP test, and `scripts/spike-smoke.sh` (the merged document, including the overwrite invariant that `info."x-restact".version` matches discovery).
