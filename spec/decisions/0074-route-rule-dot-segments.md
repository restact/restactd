---
status: accepted
summary: >-
  The UI-catalog route rule mirrors the path rule's dot-segment constraint: no segment of a
  route's path portion (everything before the final colon) is "." or "..". Nothing else of the
  path rule is mirrored (empty segments, leading slash and the length cap stay permitted).
---
# ADR-0074 — The route rule mirrors the path rule's dot-segment constraint

## Context

The registry's two grammar rules ([`../registries/ui-catalog-nodes.md`](https://github.com/stackumi/restact-specs/blob/main/registries/ui-catalog-nodes.md)
§"Registry-wide client obligations") were asymmetric about traversal. The **path rule** states,
beyond its character-class grammar, that a valid path has **no segment which is `.` or `..`** —
and its by-construction reasoning ("no traversal … this closes exfiltration and tracking-pixel
vectors") depends on that clause, not on the character class alone: `.` and `-` are legal segment
characters, so `ws/../secrets` matches the path grammar and only the segment constraint excludes
it.

The **route rule** carried only its character-class grammar. But a route's path portion —
everything before the final `:` — resolves under the same `/v1/` base when a client issues the
invocation, so the same reasoning applies: the asymmetry let a conformant server advertise a
traversal-shaped route (`ws/..:view`) that no consumer can safely fetch.

## Decision

Mirror the path rule's dot-segment constraint into the route rule — the minimal one-clause
mirror, nothing else. A route is a **string** whose entire value matches the route grammar
(anchored at both ends; the grammar is in the registry's Route rule, whose path quantifier was
later widened from `+` to `*` by ADR-0081) **and** no segment of whose path portion is `.` or
`..`. A non-string value MUST fail validation without coercion. The registry's Route rule is the
normative text.

**Deliberately minimal:** the path rule's other structural constraints — no empty segments
(`//`), no leading `/`, the 1024-character length cap — are not folded in. Those shapes are not
traversal vectors (they still resolve inside the data plane; they cannot climb out of the `/v1/`
base). Folding them in would outlaw route shapes no security argument demands outlawing, and each
remains addable later if an argument appears.

## Alternatives considered

Leaving the asymmetry and treating a client's refusal as a permitted client-side tightening. The
route rule's design is that validation happens **before any fetch is issued** because a route is
server-authored data, not trusted code; a grammar that admits values every safe consumer must
refuse has mislocated the boundary. The registry, not each client, says a traversal-shaped route
is invalid.

## Consequences

- **Docs-only.** No WIT, no OpenAPI, no host code, no js-runner change; no discovery token. One
  clause in one registry rule; every route-bearing field inherits it, since the rule is stated
  once and referenced everywhere.
- **A narrowing, not an addition.** Every value it newly excludes was already unfetchable by any
  consumer applying the path rule's reasoning. No known emitter produces such routes.
- Clients that validated only the character class now render a dot-segment route's control inert
  (the route rule's standing degradation — inert control, unreachable callback) instead of
  fetching a traversal-shaped URL.
