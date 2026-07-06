# ADR-0054 — Discovery-advertised OpenAPI document

- Status: accepted
- Date: 2026-07-05

## Context

The companion OpenAPI extension (`openapi/x-restact-extension.schema.json`) has always let a REST/ACT
service be *described* by an OpenAPI 3.1 document carrying `x-restact` / `x-restact-verb` members, and
the discovery document (`GET /.well-known/restact`, {{discovery}}) is the live, machine-readable
manifest of the server's features and verbs. But nothing tied the two together at runtime: a generic
client (an MCP bridge, a code-gen tool, an agent skill) that wanted an OpenAPI view of a *live* server
had to be handed a hand-written `.yaml` **out of band**, which immediately drifts from the deployed
surface. The discovery document advertised its own location (`service.discovery`) but not an OpenAPI
one.

The reference host does serve some repository files in dev mode (`site.rs`'s `repo_doc` static
fallback, which serves files from the CWD), but that is a developer convenience, not a canonical,
redaction-aware surface derived from the live registry.

This ADR resolves the standing "discovery should advertise the OpenAPI location" gap. It does **not**
resolve the separate, still-tracked gap that per-verb *input schemas* are permissive — see Deferred.

## Decision

### 1. Protocol: an optional `service.openapi` advert + the `openapi-document` feature token

A server MAY add an `openapi` member to the discovery document's `service` object: a URI reference,
resolved relative to the discovery document's own URL (so it survives reverse proxies), naming an
OpenAPI document that describes the server's live surface — conventionally `/openapi.json`. A server
that advertises it MUST also advertise the new `openapi-document` feature token, and the referenced
document SHOULD carry the extension's `x-restact` (service-wide) and `x-restact-verb` (per-operation)
members. The document MUST NOT reveal more than the unauthenticated discovery document does.

`openapi` is added additively to the `serviceConfig` `$def` in the strict x-restact schema (mirroring
the existing `discovery` uri-reference), and `openapi-document` to the `featureToken` enum and the
draft's IANA feature-token seed list.

### 2. Reference host: a generated document at `GET /openapi.json`

The reference host serves a generated OpenAPI 3.1 document at `/openapi.json`, unauthenticated exactly
like discovery. It is `{ openapi: "3.1.0", info: { title, version, x-restact: <serviceConfig> },
paths: { … } }` with one `/v1/<route>` entry per deployed verb — the SAME descriptor iteration
discovery uses — mapping a `function` to `get` and an `action` to `post`. Each operation carries an
`operationId`, a summary, `x-restact-verb` = the redacted per-verb descriptor, and permissive
request/response body schemas (`{ "type": "object", "additionalProperties": true }`).

**No drift, no over-disclosure by construction.** The `"service"` JSON is factored into a single
`discovery::service_config_json(&AppState)` used by BOTH the discovery handler and the OpenAPI
generator, and the per-verb descriptor reuses the EXACT `verb_descriptor_redacted` function
unauthenticated discovery uses. So the generated document can neither drift from discovery nor reveal
more than it. The body is serialized once; a strong content-hash `ETag` (`"<sha256>"`, mirroring the
data plane) supports `If-None-Match` → `304`.

The dev-mode `repo_doc` static fallback is explicitly NOT the canonical OpenAPI surface — this
generated, registry-derived, redaction-aware document is.

## Rationale

Advertising the location on the server closes the out-of-band-file drift problem with the least
surface: it reuses the existing serviceConfig and redaction as single sources (one security
implementation, no divergence), lands as a new per-concern handler module (`openapi_doc.rs`) beside
`discovery.rs`, and stays fully optional + discovery-gated like every other feature. A relative
reference (`/openapi.json`) rather than an absolute URL keeps it correct behind proxies. Permissive
per-verb schemas keep the generator honest about what the protocol actually constrains today (opaque
payloads) instead of inventing a shape.

## Consequences

- `host/src/discovery.rs` (`service_config_json` factored out; `openapi` + `openapi-document` added),
  new `host/src/openapi_doc.rs` (the generator + `GET /openapi.json` handler), `host/src/lib.rs`
  (module + route). No WIT change (the frozen contract is untouched).
- x-restact schema: `serviceConfig.openapi` + the `openapi-document` featureToken; the annotated
  example (`openapi/examples/docs.openapi.yaml`) exercises the new field.
- New optional feature `openapi-document`; new unauthenticated route `/openapi.json`.

## Verification

Host unit tests (`service_config_json` advertises `openapi` + the token; the generator's document
shape, `function`→`get` / `action`→`post` mapping, `x-restact-verb` presence, and `ETag`
determinism) + an in-crate HTTP test (deploy a function + an action, `GET /openapi.json`, assert the
paths/methods/`x-restact-verb` and the `If-None-Match` 304). `scripts/spike-smoke.sh` asserts the
discovery advert + the live document + the 304. A feature-gated `conformance/` check
(`Level::Optional("openapi-document")`) resolves `service.openapi` against the base URL, fetches it,
and asserts it parses with an `openapi` member + `info.x-restact` and that every discovery verb route
appears in `paths`. `python3 openapi/scripts/validate.py` validates the schema + example.

## Deferred

- **Per-verb input schemas** remain permissive (`additionalProperties: true`) — deriving a real
  request schema per verb (e.g. from declared data properties or a future verb input declaration) is a
  separately tracked spec gap, not resolved here. Tracked in [`DEFERRED.md`](../../DEFERRED.md).
