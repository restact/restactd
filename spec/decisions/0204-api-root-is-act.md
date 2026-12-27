---
status: accepted
amends: [52]
summary: >-
  The API root is /act, not /v1. The segment separates the object tree from the fixed paths and an embedder's own
  routes; it is not a version, and /act is the protocol's name. The host switches outright: /v1 is an ordinary
  unrouted 404, with no alias, no feature token and no transition. A verb reads the path with `host.api-root`.
---
# ADR-0204 — The API root is `/act` (restactd#2251)

**Status.** Accepted 2026-12-17 · **Date:** 2026-12-17 ·
**Amends:** ADR-0052 (its rule that `register_route` mounts routes beside the API root reads "beside `/act`") · **Feature
token:** `host-api-root` (D4); the switch itself has none · **Driven by:** restactd#2251; restactd#2706 (D4) · **Relates to:**
restact/restact#296 (the ruling), restact/restact#320 (the spec text), restact/restact#406 (D4), restact/restact-js#717
(the JavaScript host). The four doc comments in `wit/object.wit` that cite the root,
and their copies in `host/wit/` and `sdk/rust/wit/`, changed; comment text only, no declaration, approved under ADR-0116.
Three `description` strings in `openapi/x-restact-extension.schema.json` that cite the root changed the same way (text
only, no structural change), with the same approval.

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
`/.well-known/restact` and the probes were never under the root and do not move. The reown path rule (`is_object_path` in
`host/src/reown.rs`, ADR-0111 D3) refuses a first segment `act`. Its consequence: a top-level object named `act`, or one
under `act/...`, cannot be reowned, and a path under `v1/...` can.

### D2. An outright switch

The host does not answer `/v1` as well. There is no alias, no feature token and no transition period: a request to
`/v1/...` gets the ordinary `404` of an unrouted path. This is a breaking wire change, accepted because it lands
before the first release, when no deployment depends on the old root.

### D3. Foreign `/v1` paths are untouched

The OpenBao client paths (`/v1/auth/...`, `/v1/secret/...`), the Anthropic Messages endpoint (`/v1/messages`) and
the OTLP signal paths (`/v1/traces`, `/v1/metrics`, `/v1/logs`) belong to other APIs and keep their names. So do
things that merely carry `v1`: the compile cache's `v1` directory, signature schemes such as Stripe's `v1`, and
release tags.

### D4. A verb reads the root's path with `host.api-root`

A verb that writes a link into its output calls `api-root` of the ambient `host` interface, feature
`host-api-root`. The host answers the constant `/act` to every verb in every frame, whether or not the verb is an HTTP
verb, and never reads it from the request: this host's base URL has an empty path prefix. A server mounted under a
prefix answers the prefix and `/act`, so a verb that joins its links to this value works on both.

- **Always on.** The token is advertised on every host. It has no switch and does not follow
  `RESTACT_VERB_HTTP_HANDLERS`. The value is the same for every caller and stands in every URL of the host, so it tells
  a verb nothing its caller does not know and gives it no authority.
- **The names.** A script calls it as it calls `log`: `apiRoot()` in JavaScript, `api_root()` in Python. A Rust verb
  calls `restact_sdk::api_root()`.
- **Both executors.** The answer is a constant of the host state that both backends build, so a worker is handed
  nothing for it, and no store is read.
- **Native verbs** have no such call. They are compiled with the host, and its root is this constant.

## Alternatives considered

- **`api-root` on the `request` interface (D4).** Only an HTTP verb holds `request`. A page, a scheduled verb and a
  composed helper write links too, and each would have to take over its whole response to read one path.
- **An interface of its own for `api-root` (D4).** `host` would stay `log` alone, at the price of an interface and a set
  of worlds for one function that gives no authority. Every component imports `host` already.
- **The prefix as a deployment parameter or an input (D4).** The prefix belongs to the server, so a parameter is wrong on
  the next server, and an input is the caller's to choose.
- **Keep `/v1` and add `/act`.** Two roots double every route table and every cache key, and an alias outlives its
  reason. Rejected by the ruling.
- **Advertise the root in discovery and let a host choose it.** A client would resolve every path against it, and the
  spec grammar would lose its fixed `act-path`. Not chosen; the root is fixed.
- **A feature token for the new root.** A token says a capability is present; here the old root is gone, so a client
  has nothing to fall back to.

## Consequences

- `/v1/...` is an unrouted `404` and is free for an embedder to mount with `register_route`. ADR-0052's rule that
  `register_route` mounts non-API routes beside the root, and the host's refusal to start with a route at or under the root,
  apply to `/act`.
- Every client, script, fixture, plugin cheat-sheet and doc that names the root moves with this change; the `restact`
  client, the `restact mcp` bridge and the conformance runner build the new paths.
- The change is in step with restact/restact#320 (the draft and its examples) and restact/restact-js#717.
- A link a verb builds from `api-root` holds wherever a server is mounted; a link with `/act` in the verb's code holds
  only where the prefix is empty.

## Channel reach

- **HTTP API and discovery:** every object, verb and verb-property path, and `host-api-root` in `service.features`.
- **`restact` CLI and the `restact mcp` bridge:** the paths they build and the `resources/read` uri they accept. D4
  changes nothing here: `host` is an interface that holds no state (ADR-0190).
- **`/mcp` facet:** the object and verb paths it reports.
- **`plugins/` skills and cheat-sheets:** the paths they show, and `apiRoot()` / `api_root()` in the script and SDK
  sheets.
- **Embedders:** a route that sat beside `/v1` is unaffected; one that mounted at or under `/act` now makes the host
  refuse to start.

## Residual risk

- A client written against `/v1` fails with `404`, which does not say that the root moved. The release notes call
  the change out as breaking.
- A copied path in a document outside this repository keeps the old root until it is updated.
- This host always offers `host-api-root`, so no test here covers what a script gets on a server that does not (the
  draft says `trap`).
- A verb's stored output keeps the root it was written with: a link saved in an object is wrong after the server moves
  to another prefix. Store the object's path and build the link when it is shown.

## References

restactd#2251, restactd#2706; restact/restact#296, restact/restact#320, restact/restact#406, restact/restact-js#717;
ADR-0052, ADR-0116, ADR-0161, ADR-0190.
