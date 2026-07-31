# ADR-0074 — The route rule mirrors the path rule's dot-segment constraint

- Status: accepted
- Date: 2026-07-31

## Context

The registry's two grammar rules ([`../registries/ui-catalog-nodes.md`](../registries/ui-catalog-nodes.md)
§"Registry-wide client obligations") were asymmetric about traversal. The **path rule** states,
beyond its character-class grammar, that a valid path has **no segment which is `.` or `..`** —
and its own by-construction reasoning ("no traversal … this closes exfiltration and
tracking-pixel vectors") depends on that clause, not on the character class alone: `.` and `-`
are legal segment characters, so `ws/../secrets` matches the path grammar and only the segment
constraint excludes it.

The **route rule** carried only its character-class grammar
(`[A-Za-z0-9_.\-/{}]+:[A-Za-z][A-Za-z0-9]*`). But a route's path portion — everything before the
final `:` — resolves under the very same `/v1/` base when a client issues the invocation, so the
identical reasoning applies identically: the asymmetry let a conformant server advertise a
traversal-shaped route (`ws/..:view`) that no consumer can safely fetch. The conformance
reference (`cognitivegears/tabularasa`) already enforces this refusal at its trust boundary as of
2026-07-31 (its M13 Phase 3 hardening, 84-case coverage), so the standard-side mirror makes the
reference client's behavior conformant rather than stricter-than-spec. Approved by the consumer's
owner (Chris) on 2026-07-31.

## Decision

Mirror the path rule's dot-segment constraint into the route rule — the minimal one-clause
mirror, nothing else. The route rule's grammar sentence, before:

> is a **string** whose **entire value** matches the route grammar
> `[A-Za-z0-9_.\-/{}]+:[A-Za-z][A-Za-z0-9]*` (anchored at both ends — a substring match does not
> satisfy this rule). A non-string value MUST fail validation without coercion.

After:

> is a **string** whose **entire value** matches the route grammar
> `[A-Za-z0-9_.\-/{}]+:[A-Za-z][A-Za-z0-9]*` (anchored at both ends — a substring match does not
> satisfy this rule), and **no segment of whose path portion — everything before the final `:` —
> is `.` or `..`** (the path rule's segment constraint: a route resolves under the same `/v1/`
> base, so a traversal-shaped route is exactly as unsafe as a traversal-shaped path). A
> non-string value MUST fail validation without coercion.

**Deliberately not folded in:** the path rule's other structural constraints — no empty segments
(`//`), no leading `/`, the 1024-character length cap. The approval is for the minimal mirror
only: those shapes are not traversal vectors (an empty or `/`-prefixed segment sequence still
resolves inside the data plane; it cannot climb out of the `/v1/` base), and the reference client
deliberately does not refuse them. Folding them in would outlaw route shapes no security argument
demands outlawing, and each remains addable later if an argument appears.

*Rejected alternative:* leaving the asymmetry and treating the reference client's refusal as a
permitted client-side tightening. The route rule's whole design is that validation happens
**before any fetch is issued** because a route is server-authored data, not trusted code; a
grammar that admits values every safe consumer must refuse is a grammar that has mislocated the
boundary. The registry, not each client, should say a traversal-shaped route is invalid.

## Consequences

- **Docs-only.** No WIT, no OpenAPI, no host code, no js-runner change; no discovery token. One
  clause in one registry rule; every route-bearing field listed by the route rule inherits it at
  once, since the rule is stated once and referenced everywhere.
- **A narrowing, not an addition.** This is the registry's first tightening of an existing
  grammar, and it is justified the same way the unknown-node rule is: every value it newly
  excludes was already unfetchable by any consumer applying the path rule's reasoning — a server
  emitting `ws/..:view` was emitting a control no conformant deployment could ever act on. No
  known emitter produces such routes; the reference implementation's demo verbs and the
  conformance reference's verb corpus are unaffected.
- Clients that validated only the character class now render a dot-segment route's control inert
  (the route rule's standing degradation — inert control, unreachable callback) instead of
  fetching a traversal-shaped URL. The conformance reference already does; other clients gain a
  conformance obligation, not a breakage (the degraded rendering path already exists in any
  conformant client).
