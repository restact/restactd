# ADR-0012 — Active properties via accessor verbs

- Status: accepted; **dispatch-default amended by [ADR-0031]**
- Date: 2026-05-29

> **Amended (MOD-R2).** This ADR set bare-path → accessor dispatch as **opt-in (default = serve stored
> data)**. [ADR-0031] reversed that to **on by default** (`RESTACT_ACCESSOR_DISPATCH`, set `off` to
> disable): the GET-safety concern that motivated opt-in is now met by the deploy-time accessor-kind
> gate (a `:get`/`:list` accessor MUST be a function), so a deployed accessor is safe to dispatch to.
> The rest of this ADR (the accessor mechanism, reserved names, role tagging) stands.

## Context

We want resource data to be optionally backed by code — computed/virtual properties, read-time
redaction, write-time validation/triggers, and "upload functionality to a database to interact
with the data." An earlier framing (the host *automatically* intercepting every `GET`/`PUT` and
dispatching to a hidden accessor) put arbitrary code on the hottest path and raised GET-safety,
caching, performance, and core-complexity concerns.

## Decision

Reframe getters/setters as **reserved-name verbs composed through the existing machinery**, not a
new interception mechanism:

- The verb names `get`, `list`, `create`, `update`, `set`, `delete` are RESERVED as representation
  accessors. (These are the standard data-method names that AIP-136 already forbids as
  custom-method names, so there is no collision with application verbs.)
- Producing/accepting a representation is done by such a verb, which MAY **compose** child
  accessors (`/pet/dog:get` may invoke `/pet/dog/tail:get`, …). This is ordinary composition
  ([ADR/§8]); its shared budget, cycle detection, depth/fan-out bounds, and attenuation apply.
- `get`/`list` accessors MUST be **functions** (pure → GET-safe and cacheable); `set`/`update`/
  `create`/`delete` accessors are **actions**.
- Accessors resolve up the inheritance chain ([ADR-0005]); a base type may define defaults a
  subtype overrides (and may invoke the inherited accessor — a "super" call).
- **Bare-path → accessor dispatch is OPTIONAL and server-selected**, default = serve stored data.
  A host MAY dispatch `GET /pet/dog` to a defined `:get`; it is not mandated. (Project owner
  confirmed: opt-in, not a mandate.)

## Rationale

- No new core mechanism: getters/setters become a naming convention over verbs + composition,
  both already specified (including their safety properties).
- Pay-for-what-you-use: plain stored data stays plain; only objects that define accessors run code.
- Explicit, not magic; debuggable (the accessor is itself a readable verb).
- It is GraphQL-resolver-like but REST-native and recursive (field-level fetch via the path;
  `read_mask` can prune which child accessors a `get` composes).

## Consequences

- A short, OPTIONAL "Active Properties (Accessor Verbs)" section in the Internet-Draft and a note
  in `concepts.md`; no change to the mandatory core.
- "Wrapping vs virtual" (whether an accessor reads/writes underlying storage) and "ETag for
  computed data" are determined by the verb's granted capabilities and its own logic — not by new
  core rules.
- Servers that perform bare-path dispatch SHOULD advertise it in discovery.
