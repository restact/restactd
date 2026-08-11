# ADR-0088 — UI catalog v0.12: the `diffView` node

- Status: proposed
- Date: 2026-08-11

## Context

The registering consumer (`cognitivegears/tabularasa`, its M18 governance milestone) renders
change proposals as approval cards: for each changed property the emitting verb produces a
label-carrier `field` naming the property, then two bare `text` nodes — the current value,
then the proposed value. That emission is deliberate (its ADR-0026 d4: paired text nodes,
never one opaque dumped blob) and it is safe — every value crosses the boundary as text. What
it cannot express is the *pairing*: nothing in the document states that those two text nodes
are one before/after comparison. The consequences are concrete. A generic client cannot lay
the values out as a comparison — the relationship is positional convention known only to the
emitting verb. It cannot convey the old/new roles accessibly — an assistive-technology reader
hears three unrelated leaves. And any styling that distinguishes the sides would be a
client-side heuristic over node adjacency, exactly the guessing a closed vocabulary exists to
prevent.

The registry has the two-member labeled pair (`field`; `fieldList.fields`' `{label, value}`
entries) but no labeled pair of *compared* values (`stat`'s three members — value, label,
hint — are one metric with captions, not two values in comparison), and no node whose
contract names a before/after relationship.

Two standing registry properties make the additive fix safe by construction: the unknown-type
rule means a pre-v0.12 client renders the new node as an inert, text-only placeholder naming
the type — never markup, never skipped-and-interpreted — and the additive-only policy names
new node types as the sanctioned evolution path.

## Decision

**A v0.12 batch minting one node type** (version bumps mint vocabulary — the
[ADR-0070]/[ADR-0075] rule; registry node count 37 → 38).

**`diffView`** — an ordered list of labeled before/after value pairs. One field, `pairs`:
`{label, old, new}`[], optional. Per entry, in input order: `label` is the pair's caption and
`old`/`new` are the two compared values, and each of the three members renders **as text**
(text rule); a nullish member renders as empty text, never the literal `"null"`
(malformed-input rule). Each value renders as a single text run: the client MUST NOT parse,
reformat, or diff the values — it MUST NOT compute or display intra-value differences
(insertions, deletions, highlights); old and new are compared by the reader, not the client.
The presentation MUST convey which value is the old and which the new (order, captions, or
affordance — form and copy non-normative), and that distinction MUST NOT be conveyed by color
alone. A nullish or malformed entry renders as an empty entry (empty label, empty old, empty
new); any non-array `pairs` value — including array-likes such as strings — is treated as
`[]`, with no per-character or per-element coercion (malformed-input rule).

**The registry assigns no meaning to an absent side.** "This property was never set" is
authoring vocabulary — the emitting verb chooses its own placeholder (the registering consumer
emits `(not set)`) — because a client-side absence convention would conflate "never set" with
"set to the empty string", both real states one pair must be able to show honestly (a
conflation the consumer's own view already had to repair once, verb-side). An emitting verb
that means to distinguish never-set from empty-string therefore MUST NOT omit the side: the
placeholder substitution happens verb-side, before emission.

**Deliberate scope:**

- **No facets at registration.** `diffView` joins neither the component-carrier list nor the
  facet-exclusion list — the `toolbar`/`menu` v0.9 posture, the registry's prior facetless
  mints — so the carrier paragraph is untouched. `edit`/`move`/`remove` are additive later if
  a consumer exercises them; a diff is a reviewing surface, and its commit affordances
  (approve/deny) are ordinary `action` nodes beside it, not facets on it.
- **No intra-value diffing, normatively.** Two independent reasons: diff output is
  algorithm-dependent, so two conforming clients would present different "changes" for the
  same document — the same reproducibility argument that fixed `table`'s comparison rule on
  code units rather than locale collation; and a computed highlight is an interpretation
  layer over untrusted values that can misrepresent the change it decorates. If finer
  granularity is ever wanted, it enters as new explicit vocabulary under its own ADR, never
  as client inference.
- **No discovery token** (the unchanged v0.10/v0.11 posture: client capability over ordinary
  rendering — nothing server-side to negotiate). A verb emits the node unconditionally; the
  degradation valve is the unknown-type placeholder.
- **No new field kinds, no grammar.** Three opaque strings per entry; nothing route-shaped,
  nothing validated beyond text-ness, nothing that may reach a class name, attribute, or
  markup.

*Rejected alternatives:* keep composing existing nodes (the consumer's shipped emission — a
`field` plus two bare `text` nodes; expressible today, which is exactly why adoption is
non-gating, but the pairing and roles stay unnameable and unaccessible — the measured gap);
widening `field`/`fieldList` with optional `old`/`new` members (a second reading grafted onto
the registry's most ubiquitous v0 shapes — every existing consumer re-checks, the union-shape
hazard [ADR-0065]'s D-1 refused and [ADR-0076] declined again for `link`); a two-column
`table` (column meaning is authored copy, so the comparison semantics stay invisible to the
client, and the sort/pagination machinery is dead weight on a pair list); per-pair rich
structure — marked-up insert/delete runs (puts a diff grammar on the DOM side of the trust
boundary; the values must stay opaque text); client-computed diff highlighting (the
reproducibility and misrepresentation arguments above, as a client behavior instead of a wire
form).

## Consequences

- **Docs-only.** No WIT, no OpenAPI, no host code, no js-runner change — nothing to rebuild
  or resync. Registry node count 37 → 38.
- **Backward-compatible by construction:** additive; every existing document is already valid
  v0.12. Old-client degradation is the unknown-type inert placeholder naming the type —
  identical to every prior node mint, and the registering consumer's paired-text emission
  remains the standing proof the surface is expressible without the node.
- The trust boundary gains **no new crossing class**: three opaque strings per entry rendered
  as text nodes — the `field` crossing shape with one more member. No value may be
  interpreted as anything but text.
- The conformance reference (tabularasa) transcribes the node into its `nodes.json`
  (`catalogVersion` 0.12), its authoring-skill table, and its renderer per its spec-change
  process — the three in one task, per its own vocabulary-triple rule.
- Registry permanence applies as always: the entry text was approved verbatim by the
  registering consumer's owner before being carried upstream.

[ADR-0065]: 0065-ui-catalog-v05-data-grid.md
[ADR-0070]: 0070-ui-catalog-v08-pager.md
[ADR-0075]: 0075-ui-catalog-v09-toolbar-menu.md
[ADR-0076]: 0076-ui-catalog-v010-external-link.md
