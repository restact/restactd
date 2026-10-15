---
status: accepted
amends: [1]
summary: >-
  The names get, list, create, update, set and delete are reserved accessor verbs, composed through
  ordinary verb machinery; get and list must be functions. Bare-path dispatch to them is optional
  and server-selected, and the reference host dispatches by default.
---
# ADR-0012 — Active properties via accessor verbs

## Context

We want resource data to be optionally backed by code — computed/virtual properties, read-time
redaction, write-time validation/triggers, and "upload functionality to a database to interact
with the data." Having the host *automatically* intercept every `GET`/`PUT` and dispatch to a
hidden accessor would put arbitrary code on the hottest path and raise GET-safety, caching,
performance, and core-complexity concerns.

## Decision

Getters/setters are **reserved-name verbs composed through the existing machinery**, not a new
interception mechanism:

- The verb names `get`, `list`, `create`, `update`, `set`, `delete` are RESERVED as representation
  accessors. (These are the standard data-method names AIP-136 forbids as custom-method names;
  reserving them here is a deliberate exception to [ADR-0001](0001-url-verb-convention.md)'s
  naming rule, with no collision with application verbs.)
- Producing/accepting a representation is done by such a verb, which MAY **compose** child
  accessors (`/pet/dog:get` may invoke `/pet/dog/tail:get`, …). This is ordinary composition: its
  shared budget, cycle detection, depth/fan-out bounds, and attenuation apply.
- `get`/`list` accessors MUST be **functions** (pure → GET-safe and cacheable; checked at
  deploy); `set`/`update`/`create`/`delete` accessors are **actions**.
- Accessors resolve up the inheritance chain ([ADR-0005](0005-objects-verbs-inheritance.md)); a
  base type may define defaults a subtype overrides (and may invoke the inherited accessor — a
  "super" call).
- **Bare-path → accessor dispatch is OPTIONAL and server-selected.** A host MAY dispatch
  `GET /pet/dog` to a defined `:get`; it is not mandated, and a host that dispatches MUST
  advertise it in discovery. The reference host dispatches by default
  (`RESTACT_ACCESSOR_DISPATCH`, set `off` to disable) — changed by
  [ADR-0031](0031-object-policy-inheritance-accessors.md); that is safe because a deployed
  `get`/`list` accessor is a function. The accessor set was extended by
  [ADR-0037](0037-set-list-accessors.md).

## Rationale

- No new core mechanism: getters/setters become a naming convention over verbs + composition,
  both already specified (including their safety properties).
- Pay-for-what-you-use: plain stored data stays plain; only objects that define accessors run code.
- Explicit, not magic; debuggable (the accessor is itself a readable verb).
- It is GraphQL-resolver-like but REST-native and recursive (field-level fetch via the path;
  `readMask` can prune which child accessors a `get` composes).

## Consequences

- A short, OPTIONAL "Active Properties (Accessor Verbs)" section in the Internet-Draft and a note
  in `concepts.md`; no change to the mandatory core.
- "Wrapping vs virtual" (whether an accessor reads/writes underlying storage) and "ETag for
  computed data" are determined by the verb's granted capabilities and its own logic — not by new
  core rules.
