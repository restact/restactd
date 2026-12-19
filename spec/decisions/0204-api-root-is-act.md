---
status: accepted
amends: [52]
summary: >-
  The API root is /act, not /v1. The segment separates the object tree from the fixed paths and an embedder's own
  routes; it is not a version, and /act is the protocol's name. The host switches outright: /v1 is an ordinary
  unrouted 404, with no alias, no feature token and no transition.
---
# ADR-0204 — The API root is `/act` (restactd#2251)

**Status.** Accepted 2026-12-17. Ruled by the maintainers in restact/restact#296, 2026-12-17 · **Date:** 2026-12-17 ·
**Amends:** ADR-0052 (its rule that `register_route` mounts routes beside the API root now reads "beside `/act`") ·
**Feature token:** none · **Driven by:** restactd#2251 ·
**Relates to:** restact/restact#296 (the ruling), restact/restact#320 (the spec text), restact/restact-js#717 (the JavaScript host). The four doc comments in `wit/object.wit` that cite the root, and their copies in `host/wit/` and `sdk/rust/wit/`, changed; comment text only, no declaration, approved under ADR-0116 by Nathan Byrd on 2026-12-17. Three `description` strings in `openapi/x-restact-extension.schema.json` that cite the root changed the same way (text only, no structural change), with the same approval.

## Context

The fixed path under which object, verb and verb-property paths are served was `/v1`. The name reads as a protocol
version, and it is none: what the host serves under it is whatever is deployed, the capabilities of the protocol are
stated by feature tokens in discovery, and an incompatible revision of the protocol would not have to move the root.
The segment has one job, to separate the object tree from the host's fixed paths (`/.well-known/restact`,
`/healthz`, `/mcp`, `/openapi.json`) and from an embedder's own routes. `/act` is the protocol's name and the
grammar's `act-path` production.

## Decisions

### D1. The root is `/act`

Object paths are `/act/<path>`, a verb is `/act/<obj>:<name>`, a verb property is `/act/<obj>:<name>/<property>`, the
listing is `GET /act`, and the host's own endpoints that sat under the root (`/act/modules`, `/act/tokens/...`,
`/act/schedules`, `/act/subscriptions`) sit under the new one. `/operations`, `/admin/...`, `/openapi.json`,
`/.well-known/restact` and the probes were never under the root and do not move. The reown path rule (`is_object_path` in `host/src/reown.rs`, ADR-0111 D3) that
refused a first segment equal to the root now refuses a first segment `act`. Its consequence: a top-level object
named `act`, or one under `act/...`, cannot be reowned, and a path under `v1/...` now can.

### D2. An outright switch

The host does not answer `/v1` as well. There is no alias, no feature token and no transition period: a request to
`/v1/...` gets the ordinary `404` of an unrouted path. This is a breaking wire change, accepted because it lands
before the first release, when no deployment depends on the old root.

### D3. Foreign `/v1` paths are untouched

The OpenBao client paths (`/v1/auth/...`, `/v1/secret/...`), the Anthropic Messages endpoint (`/v1/messages`) and
the OTLP signal paths (`/v1/traces`, `/v1/metrics`, `/v1/logs`) belong to other APIs and keep their names. So do
things that merely carry `v1`: the compile cache's `v1` directory, signature schemes such as Stripe's `v1`, and
release tags.

## Alternatives considered

- **Keep `/v1` and add `/act`.** Two roots double every route table and every cache key, and an alias outlives its
  reason. Rejected by the ruling.
- **Advertise the root in discovery and let a host choose it.** A client would resolve every path against it, and the
  spec grammar would lose its fixed `act-path`. Not chosen; the root is fixed.
- **A feature token for the new root.** A token says a capability is present; here the old root is gone, so a client
  has nothing to fall back to.

## Consequences

- `/v1/...` is an unrouted `404` and is free for an embedder to mount with `register_route`. ADR-0052's rule that
  `register_route` mounts non-API routes "beside `/v1`", and the host's refusal to start with a route at or under the root,
  now apply to `/act`.
- Every client, script, fixture, plugin cheat-sheet and doc that names the root moves with this change; the `restact`
  client, the `restact mcp` bridge and the conformance runner build the new paths.
- Existing decision records keep their text; they name `/v1` as it was when they were written, and this record is
  the key to read them.
- The change is in step with restact/restact#320 (the draft and its examples) and restact/restact-js#717.

## Channel reach

- **HTTP API and discovery:** every object, verb and verb-property path.
- **`restact` CLI and the `restact mcp` bridge:** the paths they build and the `resources/read` uri they accept.
- **`/mcp` facet:** the object and verb paths it reports.
- **`plugins/` skills and cheat-sheets:** the paths they show.
- **Embedders:** a route that sat beside `/v1` is unaffected; one that mounted at or under `/act` now makes the host
  refuse to start.

## Residual risk

- A client written against `/v1` fails with `404`, which does not say that the root moved. The release notes call
  the change out as breaking.
- A copied path in a document outside this repository keeps the old root until it is updated.

## References

restactd#2251; restact/restact#296, restact/restact#320, restact/restact-js#717; ADR-0052.
