---
status: accepted
amends: [94, 95, 145]
summary: >-
  Every restact_code the host sends is a registered code or a documented host-only one. Store faults
  and capacity refusals answer 503 unavailable, other host faults 500 internal, a missing setting 501
  unsupported-feature, request content over a cap 413 payload-too-large. host-error, store-error,
  egress-busy and the other D1 names are retired; route-error stays host-only; quota-exceeded is quota.
---
# ADR-0150 — The host's error codes are registered or mapped (restactd#1088)

**Status.** Accepted 2026-11-05 by Chris Byrd on restactd#1088; documented 2026-11-09. **Origin.** restactd#1088.
**Feature token:** none; each registered code is covered by the feature that defines its condition. **No `wit/`,
x-restact schema or feature-token change.** The core and connectors drafts register the codes (the spec change is
restact/restact#84, merged).

**What this ADR amends**

- [ADR-0094](0094-mediated-outbound-call.md) D9, the code table: `egress-busy`, `egress-method-refused`,
  `connector-typed-not-http`, `egress-unavailable-in-worker` and `mediated-egress-unavailable` are retired, and
  `typed-call-unavailable-under-isolation` answers `501`.
- [ADR-0095](0095-typed-connectors-llm.md) D8, the budget plane's fault codes: `budget-internal-error` is
  `internal` or `unavailable`, and a feature-off `llm.complete` is `501 unsupported-feature`.
- [ADR-0145](0145-verb-count-quota.md), the unreadable-count refusal: it is `503 unavailable`, not a `500 store-error`.

## Context

The host sent `restact_code` values that no registry names, beside the registered ones. Two names covered one
condition (`host-error` and `internal`; `store-error` and the data plane's `unavailable`), a host fault answered
`422` through the unregistered-code default, two body-size refusals were bare text with no code, and a client
that did not know a name had no rule to fall back on. The spec registers `internal`, `unavailable`,
`unsupported-language`, `payload-too-large` and `cancelled` in the core, and the mediated-call and secret
refusals in the connectors draft, and requires a server not to answer with an unregistered code where a
registered one names the condition.

## Decisions

**D1. One name per condition; the status decides the client's fallback.**

| Was | Answers | Why |
|---|---|---|
| `store-error`, and `host-error` at a store fault | `503 unavailable` | The data plane already answers a store fault this way; deploy, registration, reown, cascade-delete and grant planes agree with it. |
| `host-error` elsewhere, `script-runtime`, `script-frame`, `budget-internal-error` (non-store) | `500 internal` | A fault in the server's own code, which no retry fixes. A runner fault is the server's own trusted code failing. |
| `egress-busy`, and ledger contention | `503 unavailable` | Same caller fallback as every capacity refusal: retry later (one code per fallback, [ADR-0094](0094-mediated-outbound-call.md) D9). `detail` says which capacity. |
| `module-too-large`, and the plain-text `413`s (a custom route's body, axum's body limit) | `413 payload-too-large`, as a problem document | A module is request content, not object data; the client's fix differs from `object-too-large`. |
| `too-large` (the 33rd foreign object one invocation writes) | `413 object-too-large` | The same kind of limit as the per-object cap. |
| a missing secret or issuer (no `RESTACT_JWT_SECRET` for sub-token or token exchange) | `501 unsupported-feature` | The gap is standing configuration, not a transient fault; a `503` invites a retry that cannot help. |
| `mediated-egress-unavailable` | `501 unsupported-feature` for a stored `llm` verb; `404 not-found` for an embedder route that gets `None` | The core's answers for a feature that is off and for a route the server does not serve. |
| `egress-method-refused` | `422 invalid-input` | The six admitted methods are restactd's choice, not the draft's. |
| `connector-typed-not-http` | `422 connector-kind-mismatch` | Same fix: use the right kind of connector. |
| `egress-unavailable-in-worker` | removed | Embedder routes run only in the parent, so the path cannot be reached; a bug there answers `internal`. |
| `quota-exceeded` | `429 quota`, no `Retry-After` | The registered code for a per-tenant quota; only a delete frees a slot. |

`typed-call-unavailable-under-isolation` answers `501`, not `503`: the condition is standing, not transient
(Chris Byrd, 2026-11-05). `secret-unresolvable` stays `503` (a backend that may recover); `secret-not-utf8` is
`422` (the stored value stays unusable until its owner rewrites it).

**D2. The mediated-call and secret refusals keep their names.** The other 19 codes of the family
(`egress-*`, `secret-*`, `splice-*`, `placeholder-in-caller-data`, `connector-birth-ungoverned`) are registered
in the connectors draft with the statuses the host sends, so a portable `llm` verb can tell a policy
refusal from a bound or an upstream failure.

**D3. One code stays host-only.** `route-error` carries whatever status the embedder's handler chose, often a
`4xx`, so no registered code names it. A registration records it as `internal`. The host-only code is documented
in one table in `docs/reference/errors.md`, with a plain name: no prefix (RFC 6648) and no reserved registry
block, so a later registration needs no rename. `script-error`, the runners' code for an uncaught
exception, is a verb's own code and answers `422`.

*Amended 2026-12-22 ([ADR-0214](0214-failure-detail-for-code-writers.md)):* `script-error` is a registered server code with a fixed
`detail`, not a verb's own. It still answers `422`.

**D4. Metering does not read the code.** The process-isolation charge for a worker reply the parent refused to
read in full keyed on the string `host-error` plus a detail prefix, so a rename would have let a flooding worker
escape it. `InvokeError::Remote` carries a typed `over_limit` marker, set only where the parent builds that
refusal and never by decoding a worker's reply, and the charge reads the marker. The SOH-delimited
`restact-host-error` tag that runners parse is a different mechanism and keeps its name.

**D5. The cancelled operation keeps `status: 200` in its problem document.** `cancelled` is registered with no
response status; the member stays because the stored problem shape carries six members on both stores.

## Alternatives considered

- *Keep the names as host extensions.* Rejected: the draft requires the refusals, and two names for one
  condition is the confusion this record removes.
- *A `restactd-` or `x-` prefix for host-only codes.* Rejected: RFC 6648, and a rename at registration.
- *Store faults stay `500`.* Rejected: the data plane answers `503`, and one fault should read the same on
  every plane. The cost is that a lasting fault, such as a full disk, reads as retryable.
- *Map `route-error` to `internal`.* Rejected: it would misname a handler's deliberate `4xx`.

## Consequences

- A client matches fewer names and falls back on the status for any it does not know.
- No deployments exist, so there is no alias for a retired name. A verb that returns one keeps it as its own code and
  gets a plain `422`, like any code the host does not reserve.
- `internal` and `unavailable` are host-attested: a verb that returns one gets `422 invalid-input` unless the host
  raised that code in the same request tree ([ADR-0147](0147-only-the-host-attests-host-codes.md)).

## Channel reach

HTTP, the `restact mcp` bridge (it relays the problem document), the registration firing outcomes and the
`llm` capability's errors. The WIT `invocation-error` code stays a string. A worker's reply under
`RESTACT_ISOLATION=process` carries the same codes.

## Residual risk

A verb whose call tree holds a host-raised `internal` or `unavailable` can return that code for a fault of its
own, since ADR-0147's record is keyed by code. A lasting store fault answers a retryable `503`.

## References

- `host/src/http_util.rs`: `CODES`, `REGISTERED_CODES`, `HOST_SIDE_CODES`.
- [`docs/reference/errors.md`](../../docs/reference/errors.md).
- [ADR-0087](0087-secrets-backend-and-mediated-mount.md) R5, [ADR-0094](0094-mediated-outbound-call.md), [ADR-0095](0095-typed-connectors-llm.md),
  [ADR-0147](0147-only-the-host-attests-host-codes.md).
