# ADR-0081 — The route rule admits the empty path (the unbound verb route)

- Status: accepted
- Date: 2026-08-04

## Context

Two artifacts in this repository contradict each other at `83bd9f6`, and a conformant server can
sit on the wrong side of the contradiction.

**The protocol draft admits an unbound verb.**
[`../draft-byrd-restact-protocol-00.md`](../draft-byrd-restact-protocol-00.md) §Addressing:

~~~ abnf
act-path   = "/" segment *( "/" segment )
segment    = name [ ":" verb ] / ":" verb   ; never empty
name       = pchar-nc *pchar-nc           ; object/property id
verb       = lalpha *( ALPHA / DIGIT )    ; camelCase method name
~~~

The second arm of `segment` is explicit, and the draft spells out what it means twice more: "A
`segment` is a name, a `:verb`, or `name:verb` … or to the preceding object when the name is
empty, i.e. an unbound verb on the current object"; the addressing examples carry
`/:bulkImport   an unbound verb on the service root`; and §Resolution states "An **unbound** verb
(`/:verb`) is resolved only at the service root, with no ancestor walk, and executes with `this`
set to the root." The shape is load-bearing elsewhere in the standard too — ADR-0030's SEC-1
distinguishes it from a leading wildcard, and ADR-0079 re-verified at this pin that "a truly
unbound `:v` stays exempt" from the object-binding deploy gate. The unbound verb is a first-class
address, not a curiosity.

**The registry's Route rule rejects it.**
[`../registries/ui-catalog-nodes.md`](../registries/ui-catalog-nodes.md) §"Registry-wide client
obligations" required a route-bearing field's entire value to match

~~~
[A-Za-z0-9_.\-/{}]+:[A-Za-z][A-Za-z0-9]*
~~~

The `+` on the path portion demands **at least one** path character, so the pattern rejects every
route the draft's second arm produces. A server may legitimately define `:bulkImport`, advertise
it in discovery, and emit it as an `action.verb` — and no registry-conformant client may accept it.
The route rule's own design is that a control whose route fails validation "renders inert … and
the navigation/invocation callback MUST be unreachable," so the failure mode is silent: a working
server affordance is rendered dead by a client doing exactly what the registry told it to do.

**The registry is the defect, not the draft.** The registry serves the protocol; where they
disagree about what an address *is*, the protocol's addressing grammar is the authority and the
registry pattern is a transcription that lost an arm. Nothing in the route rule's security
reasoning wants the empty path excluded — that reasoning is about traversal (ADR-0074) and about
routes escaping the data plane, and `:verbName` resolves to `/v1/:verbName`, strictly inside the
same-origin data plane, addressing less than any non-empty route does.

**Consumer evidence.** The conformance reference (`cognitivegears/tabularasa`) carries exactly
**one** open divergence in its 284-row client conformance suite: `PROTO-06`, "`ROUTE_RE` rejects
an unbound `:verb` route," pinned as an `it.fails` row plus a change-detector asserting the
divergence set is exactly `["PROTO-06"]`. It cannot be closed client-side. That client's
`ROUTE_RE` transcribes this registry's pattern **byte-for-byte**, and its drift comparator
(`scripts/check-catalog-upstream.mjs`) pins that equality — so widening the client unilaterally
would trade conformance-with-the-draft for divergence-from-the-registry and red the guard built to
catch exactly that. The contradiction is upstream's to resolve, and resolving it here empties the
consumer's divergence set: the healthy end state for a change-detector whose job is to notice the
*next* drift.

Approved by the consumer's owner (Chris) on 2026-08-04.

## Decision

Widen the route rule's path portion to admit the empty path — one quantifier, `+` → `*` — plus the
prose that says what the newly admitted shape is and confirms the dot-segment clause reads
correctly over it. Before:

> is a **string** whose **entire value** matches the route grammar
> `[A-Za-z0-9_.\-/{}]+:[A-Za-z][A-Za-z0-9]*` (anchored at both ends — a substring match does not
> satisfy this rule), and **no segment of whose path portion — everything before the final `:` —
> is `.` or `..`** (the path rule's segment constraint: a route resolves under the same `/v1/`
> base, so a traversal-shaped route is exactly as unsafe as a traversal-shaped path). A
> non-string value MUST fail validation without coercion.

After:

> is a **string** whose **entire value** matches the route grammar
> `[A-Za-z0-9_.\-/{}]*:[A-Za-z][A-Za-z0-9]*` (anchored at both ends — a substring match does not
> satisfy this rule). The path portion MAY be **empty**: `:verbName` is the protocol's **unbound**
> verb route (draft §Addressing's `segment = name [ ":" verb ] / ":" verb`, second arm — a verb
> invoked on the current object, resolved at the service root), and it resolves under the same
> base as every other route, `/v1/` + the route, giving `/v1/:verbName`. A route also has **no
> segment of whose path portion — everything before the final `:` — is `.` or `..`** (the path
> rule's segment constraint: a route resolves under the same `/v1/` base, so a traversal-shaped
> route is exactly as unsafe as a traversal-shaped path; an empty path portion contains no
> segments and satisfies this constraint vacuously). A non-string value MUST fail validation
> without coercion.

**Exactly one string family is newly admitted:** a colon followed by a conforming verb name. The
verb-name grammar (`[A-Za-z][A-Za-z0-9]*`), the path character class
(`[A-Za-z0-9_.\-/{}]`), both anchors, the dot-segment constraint (ADR-0074), the non-string
refusal, the validate-before-fetch obligation and the inert-degradation obligation are all
byte-identical. The **path rule** for object-path fields is untouched and still requires at least
one character: an empty object path names nothing on the data plane, and there is no "current
object" for a fetch to be relative to.

**The dot-segment interaction, stated so no implementer has to guess.** With an empty path portion
there are zero segments, so the constraint holds vacuously. Implementations that check it by
splitting the path portion on `/` reach the same answer by a different route — `"".split("/")`
yields a single empty string, which is neither `.` nor `..` — so both the set-theoretic reading and
the naive implementation accept `:verbName`. No implementation needs a special case.

*Rejected alternative 1:* **narrow the draft instead** — delete the `/ ":" verb` arm and make the
registry right. The unbound verb is not vestigial: it is documented in three places in the draft,
has its own resolution rule (service root, no ancestor walk), and has an explicit exemption in the
deploy-authorization gate that ADR-0079 re-verified against running code at this very pin.
Removing it would break servers, to fix a client-side pattern.

*Rejected alternative 2:* **let each client tighten** — treat the registry as a permitted floor and
the draft's second arm as something clients may refuse. This is the alternative ADR-0074 already
rejected in the opposite direction, and the reasoning is symmetric: a grammar that rejects values
a conformant server may legitimately emit has mislocated the boundary just as surely as one that
admits values every safe client must refuse. Worse, here the tightening is not optional in
practice — a client that transcribes the pattern faithfully inherits the defect, which is exactly
how the conformance reference acquired `PROTO-06`.

*Rejected alternative 3:* **fold in the full draft `segment` production**. The route rule is not a
path parser and should not become one; the ask is the one arm the registry lost.

## Consequences

- **Docs-only.** No WIT, no OpenAPI, no host code, no js-runner change; no discovery token; no
  registry version bump and no node-count change (the vocabulary is untouched — the ADR-0074
  precedent, not the ADR-0075 one: nothing is minted).
- **A widening, and therefore compatible in the safe direction.** No value that validated before
  fails now. Every existing emitter, demo verb and conformance fixture is unaffected: they all
  carry non-empty path portions. Clients gain permission, not obligation-to-break — the shape they
  must now accept is one they would previously have rendered inert, which is a strictly less
  useful behavior than fetching a route the server advertised.
- **Servers gain nothing they did not already have.** The draft always admitted `:verbName`; this
  removes the registry's veto on presenting one to a user.
- **The conformance reference's divergence set empties.** `PROTO-06` closes in the *conform*
  direction once the pin moves: `ROUTE_RE` and its hand-transcribed copy widen by one character,
  the suite's `it.fails` row becomes an ordinary passing row, the pinned divergence set becomes
  empty, and its conformance matrix's Addressing row goes from PARTIAL to CONFORMS. That work is
  the consumer's, tracked as its M14 task T14.33, and rides its next rev bump.
- **The dot-segment constraint (ADR-0074) is preserved verbatim** and now has a stated reading for
  the empty case, so the two changes at this locus compose rather than interact.
