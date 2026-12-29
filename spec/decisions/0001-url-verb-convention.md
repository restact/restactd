---
status: accepted
summary: >-
  Verbs are encoded with the AIP-136 colon separator, as in POST /act/docs/123:summarize.
  GET invokes pure, cacheable functions and POST invokes side-effecting actions.
---
# ADR-0001 — Encode verbs with the AIP-136 colon separator

## Context

REST:ACT needs a URL convention for invoking a verb ("action") on a resource ("noun"). The
convention is the single most foundational protocol decision: it shapes the URI grammar, every
example, and tooling. Candidates considered:

1. **Colon separator (Google AIP-136):** `POST /act/docs/123:summarize`
2. **Sub-resource path:** `POST /act/docs/123/actions/summarize`
3. **OData namespace style:** `POST /act/Docs('123')/RestAct.Summarize`
4. Query parameter (`?action=…`) — rejected outright (breaks caching/proxy semantics).

## Decision

Use the **AIP-136 colon separator**. The verb is the final path segment's suffix after `:`.
The HTTP method conveys safety/idempotency: `GET` for pure **functions** (safe, cacheable),
`POST` for side-effecting **actions**.

## Rationale

- The `:` is a natural linguistic separator between the resource noun and the action verb, and
  it maps directly onto REST:ACT's "verbs for nouns" model.
- Avoids the sub-resource ambiguity (`/docs/123/archive` reads like a GET-able/DELETE-able
  sub-resource, not an action).
- Avoids OData's verbosity and its coupling to an EDM metadata system.
- Backed by a published convention used across all Google Cloud APIs (thousands of endpoints);
  modern frameworks support `:` in path segments.

## Consequences

- The URI grammar (ABNF in the Internet-Draft) defines the `:verb` form precisely.
- Verb names are `camelCase` and avoid prepositions. AIP-136's "no standard CRUD words" rule is
  relaxed on purpose: [ADR-0012](0012-active-properties-accessor-verbs.md) reserves
  `get`/`list`/`create`/`update`/`set`/`delete` as accessor verbs.
- A small set of older proxies and frameworks mishandle `:` in paths.
- `GET`-functions are cacheable and edge-deployable — a deliberate performance lever.
