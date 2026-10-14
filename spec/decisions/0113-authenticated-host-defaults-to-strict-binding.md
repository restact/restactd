# ADR-0113 — An authenticated host defaults to `strict` object binding (restact#282)

- Status: accepted
- Date: 2026-10-14
- Amends: [ADR-0030](0030-object-binding-modes.md) ("`implicit` is the default" becomes
  posture-dependent); [ADR-0079](0079-fresh-key-deploy-authorization.md) (adopting `strict` moves from
  downstream configuration to the upstream default)
- Feature token: none (discovery's `objectBinding` is unchanged and advertises the resolved mode).
  Env flag: the semantics of `RESTACT_OBJECT_BINDING` change (D2)
- Driven by: restact#282 (option 1) and Chris's ruling 125, with rulings 130 F3 (the draft says MUST)
  and F4 (an explicit `implicit` on an authenticated host is a boot `warning:` only)

## Context

Under `implicit`, a verb's binding does not depend on owning the object it is bound under. On a host
with more than one authenticated principal, any caller could deploy `ws:get` (a reserved accessor),
a lifecycle hook or a property declaration on an ancestor of another principal's objects and answer or
observe their requests. stackumi adopted `strict` downstream (T18.13); the reference host did not.

## Decisions

- **D1 — One predicate.** "Authentication configured" is `policy::auth_configured(jwt_secret, oidc,
  trusted_header)`: an HS256 secret, an OIDC verifier, or a trusted forwarded-identity header — the
  draft's own phrase (§Authorization). `AppState::auth_configured()`, the `RESTACT_ADMIN_REOWN` parse
  and the binding resolver all call it; it is callable at boot before any `AppState` exists.
- **D2 — Resolution.** `policy::resolve_object_binding(raw, auth_configured)` returns the mode and why:
  unset/empty -> `strict` when authenticated, else `implicit`; an explicit `implicit`, `auto-create` or
  `strict` is honored; an unrecognized value -> `strict` when authenticated (a typo is not an
  explicit choice), else `implicit`. Boot lines key on the reason, never on re-parsing the string.
- **D3 — Warning.** An explicit `implicit` on an authenticated host boots with one `warning:` on
  stderr (the `TARGET_BOOT` channel) naming the hazard and this ADR. Warning only: no acknowledgement
  variable and no refusal (F4). It is emitted in the server process only, never on the
  `RESTACT_WORKER` path, so worker stdout stays clean.
- **D4 — Existing authenticated hosts.** The resolved mode becomes `strict`: a deploy onto an absent
  object is `409 object-binding`; onto an object the caller does not own, `403`; a route whose
  binding begins with a wildcard (`{id}:verb`) is `409` for everyone, operator included; `DELETE
  /v1/{obj}` cascades to the verbs bound exactly to it. Nothing is retroactive: verbs already deployed
  keep running. An operator who needs the old behavior sets `implicit` explicitly.
- **D5 — Normative text.** The draft's §Object Binding says a server that supports `strict` and has
  any authentication configured MUST default to `strict` unless its operator explicitly chooses
  another mode, and SHOULD warn on `implicit`; the OpenAPI descriptions say the same.
- **D6 — Conformance and scripts.** No black-box conformance check: a runner cannot tell an operator's
  choice from a default. The rule is pinned by `policy.rs` unit tests, the `adr0113_object_binding_default`
  boot tests and the default-auth cells in `scripts/object-binding-test.sh`.
  `scripts/conformance-test.sh` pins `RESTACT_OBJECT_BINDING=implicit` on both legs (its fixtures deploy
  onto absent objects), and other scripts pin it only where their measured failure is the strict default.
- **D7 — What this does not close.** `strict` tests ownership of the route's deepest concrete ancestor
  only if that ancestor EXISTS. With no anchor and governed creation off, any principal may create an
  absent object — including one above existing objects owned by someone else — and then own it.
  Measured: alice owns `ws/1`; bob `PUT /v1/ws`, deploys `ws:get` (201) and, with `exec=public`,
  alice's `GET ws/1` is answered by bob's verb. Pre-create every collection root before users reach
  the host. Closing it (refusing creation above another principal's descendants) is tracked separately.

## Alternatives considered

- Leave `implicit` and document it: leaves the #282 hijack one deploy away on every default auth-on host.
- Require an acknowledgement variable for `implicit` on an authenticated host (stackumi's off-box
  pattern): rejected for now (F4); `implicit` stays possible with a warning.
- Make the suite binding-aware first: wanted, but it does not block the default.

## Consequences

- The reference host's own conformance run pins `implicit` until the suite is binding-aware.
- `{id}:verb` routes cannot be deployed on a default authenticated host.
- Seeds must create each collection root before deploying verbs under it.

## Channel reach (ADR-0052)

Host-side; identical for every channel that deploys through the HTTP API.

## Residual risk

An explicit `implicit` (warned); D7 (unclaimed ancestors).

## References

restact#282; ADR-0030, ADR-0079, ADR-0112; stackumi ADR-0026.
