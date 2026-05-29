# ADR-0001 — Encode verbs with the AIP-136 colon separator

- Status: accepted
- Date: 2026-05-28

## Context

REST/ACT needs a URL convention for invoking a verb ("action") on a resource ("noun"). The
convention is the single most foundational protocol decision: it shapes the URI grammar, every
example, and tooling. Candidates considered:

1. **Colon separator (Google AIP-136):** `POST /v1/docs/123:summarize`
2. **Sub-resource path:** `POST /v1/docs/123/actions/summarize`
3. **OData namespace style:** `POST /v1/Docs('123')/RestAct.Summarize`
4. Query parameter (`?action=…`) — rejected outright (breaks caching/proxy semantics).

## Decision

Use the **AIP-136 colon separator**. The verb is the final path segment's suffix after `:`.
The HTTP method conveys safety/idempotency: `GET` for pure **functions** (safe, cacheable),
`POST` for side-effecting **actions**.

## Rationale

- The `:` is a natural linguistic separator between the resource noun and the action verb, and
  it maps directly onto REST/ACT's "verbs for nouns" model.
- Avoids the sub-resource ambiguity (`/docs/123/archive` reads like a GET-able/DELETE-able
  sub-resource, not an action).
- Avoids OData's verbosity and its coupling to an EDM metadata system.
- Backed by a published convention used across all Google Cloud APIs (thousands of endpoints);
  modern frameworks support `:` in path segments.

## Consequences

- The URI grammar (ABNF in the Internet-Draft) must define the `:verb` form precisely.
- Verb names follow AIP-136 lexical rules: `camelCase`, no standard CRUD words, no prepositions.
- A small set of older proxies/frameworks mishandle `:` in paths; documented as a known caveat.
- `GET`-functions are cacheable and edge-deployable — a deliberate performance lever.
