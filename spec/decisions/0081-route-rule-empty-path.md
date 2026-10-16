---
status: accepted
amends: [74]
summary: >-
  The UI-catalog route rule admits an empty path portion (path quantifier widened from + to *), so
  ":verbName", the protocol's unbound verb route resolving at the service root, is a valid route.
  The dot-segment constraint holds vacuously for it; the object-path rule still needs at least one
  character.
---
# ADR-0081 — The route rule admits the empty path (the unbound verb route)

## Context

The protocol draft and the UI-catalog registry disagreed about what a route can be, and a
conformant server could sit on the wrong side.

**The draft admits an unbound verb.**
[`../draft-byrd-restact-protocol-00.md`](https://github.com/stackumi/restact-specs/blob/main/draft-byrd-restact-protocol-00.md) §Addressing:

~~~ abnf
act-path   = "/" segment *( "/" segment )
segment    = name [ ":" verb ] / ":" verb   ; never empty
name       = pchar-nc *pchar-nc           ; object/property id
verb       = lalpha *( ALPHA / DIGIT )    ; camelCase method name
~~~

The second arm of `segment` is explicit, and the draft spells it out twice more: the addressing
examples carry `/:bulkImport   an unbound verb on the service root`, and §Resolution states "An
**unbound** verb (`/:verb`) is resolved only at the service root, with no ancestor walk, and
executes with `this` set to the root." The shape is load-bearing elsewhere: ADR-0030's SEC-1
distinguishes it from a leading wildcard, and ADR-0079 relies on the unbound route being exempt
from the object-binding deploy gate.

**The registry's Route rule rejected it.**
[`../registries/ui-catalog-nodes.md`](https://github.com/stackumi/restact-specs/blob/main/registries/ui-catalog-nodes.md) §"Registry-wide client
obligations" required the route grammar `[A-Za-z0-9_.\-/{}]+:[A-Za-z][A-Za-z0-9]*`. The `+` on
the path portion demands at least one path character, rejecting every route the draft's second arm
produces. A server may legitimately define `:bulkImport`, advertise it in discovery and emit it as
an `action.verb`, and no registry-conformant client may accept it. The failure is silent: a
working server affordance is rendered inert by a client doing exactly what the registry said. A
client that transcribes the registry faithfully inherits the defect and cannot fix it
unilaterally without diverging from the registry.

**The registry is the defect, not the draft.** The registry serves the protocol; where they
disagree about what an address *is*, the draft's addressing grammar is the authority. Nothing in
the route rule's security reasoning wants the empty path excluded: that reasoning is about
traversal (ADR-0074) and escaping the data plane, and `:verbName` resolves to `/v1/:verbName`,
strictly inside the same-origin data plane.

## Decision

The route rule's path portion may be empty: the grammar is
`[A-Za-z0-9_.\-/{}]*:[A-Za-z][A-Za-z0-9]*` (one quantifier, `+` → `*`; the registry's Route rule is
the normative text). `:verbName` is the protocol's **unbound** verb route (draft §Addressing,
second arm), resolving under the same base as every route, `/v1/` + the route.

**Exactly one string family is newly admitted:** a colon followed by a conforming verb name. The
verb-name grammar, the path character class, both anchors, the dot-segment constraint (ADR-0074),
the non-string refusal, the validate-before-fetch obligation and the inert-degradation obligation
are unchanged. The **path rule** for object-path fields is untouched and still requires at least
one character: an empty object path names nothing on the data plane, and there is no "current
object" for a fetch to be relative to.

**The dot-segment interaction.** With an empty path portion there are zero segments, so the
constraint holds vacuously. An implementation that splits the path portion on `/` reaches the same
answer (`"".split("/")` yields one empty string, neither `.` nor `..`). No special case is needed.

## Alternatives considered

1. **Narrow the draft instead** (delete the `/ ":" verb` arm). The unbound verb is not vestigial:
   it is documented in three places in the draft, has its own resolution rule (service root, no
   ancestor walk) and an explicit exemption in the deploy-authorization gate. Removing it would
   break servers to fix a client pattern.
2. **Let each client tighten**, treating the registry as a floor and the draft's second arm as
   something clients may refuse. ADR-0074 rejected the symmetric case: a grammar that rejects
   values a conformant server may legitimately emit has mislocated the boundary just as surely as
   one that admits values every safe client must refuse.
3. **Fold in the full draft `segment` production.** The route rule is not a path parser and
   should not become one; the fix is the one arm the registry lost.

## Consequences

- **Docs-only.** No WIT, no OpenAPI, no host code, no js-runner change; no discovery token; no
  registry version bump and no node-count change (nothing is minted — the ADR-0074 precedent).
- **A widening, compatible in the safe direction.** No value that validated before fails now.
  Every existing emitter and fixture carries a non-empty path portion. Clients gain permission,
  not an obligation to break.
- **Servers gain nothing they did not already have.** The draft always admitted `:verbName`; this
  removes the registry's veto on presenting one to a user.
- The dot-segment constraint (ADR-0074) is preserved verbatim and now has a stated reading for the
  empty case, so the two changes at this locus compose rather than interact.
