---
status: accepted
summary: >-
  A verb is an object with properties. /obj:verb invokes it, and /obj:verb/<property> operates on
  a property such as code, policy or meta with ordinary HTTP methods. Property names are
  recommended and registered, not mandatory.
---
# ADR-0006 — Verbs are addressable objects with properties

## Context

Clients need to operate on a verb's *program* (read/upload/remove code), not just execute it —
e.g. `GET` the code, `PUT` new code. We considered: (a) hard-coded sub-resources (`/code`,
`/policy`, `/meta`); (b) a one-slash-distinct definition URI (`/obj/:verb`); (c) method-based
overloading on `/obj:verb` (GET=code, POST=invoke), which would reverse
[ADR-0001](0001-url-verb-convention.md)'s GET-invokes-a-function.

## Decision

Treat **a verb as an object that has properties**, mirroring how a noun has data:

```
/obj:verb              the verb — bare form INVOKES (POST action / GET function; ADR-0001 stands)
/obj:verb/<property>   a property of the verb — operated on with ordinary HTTP methods
```

`code`, `policy`, `meta` are **RECOMMENDED, registered conventional property names — not hard
requirements**. An implementation MAY expose none/some/all/additional properties and MAY restrict
methods per property (e.g. accept `PUT …/code`, never serve `GET …/code`). Reserved well-known
names live in a *Specification Required* registry; user-defined verb properties are allowed but
MUST NOT shadow reserved names. Support is discovered via `OPTIONS` + the discovery manifest, not
guessed. Each property is governed by the verb's policy (`read-code`, `write-code`, …).

## Rationale

- Collapses "the program's facets" into the same object/property idea already used for nouns —
  one concept instead of a special case.
- Keeps invocation clean and preserves cacheable `GET`-functions
  ([ADR-0001](0001-url-verb-convention.md) unchanged) while still letting `GET /obj:verb/code`
  return source.
- Convention-not-requirement matches the project's "define rich, implement a subset" principle:
  an execution-only host exposes no properties; a MOO-grade host exposes many.

## Consequences

- The normative grammar is tiny: `/obj`, `/obj:verb`, `/obj:verb/<prop>`.
- The registry of well-known verb-property names is `spec/registries/verb-property-names.md`.
- `OPTIONS` and discovery report supported properties/methods.
