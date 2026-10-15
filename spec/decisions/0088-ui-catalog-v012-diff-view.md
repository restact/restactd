---
status: accepted
summary: >-
  UI catalog v0.12 mints one node, diffView: an ordered list of labeled before/after value pairs ({label, old, new}), every member rendered as text. Clients never compute intra-value diffs, assign no meaning to an absent side, and convey old versus new without relying on color alone. No facets and no discovery token.
---
# ADR-0088 — UI catalog v0.12: the `diffView` node

## Context

A consumer renders change proposals as approval cards: for each changed property the emitting
verb produces a label-carrier `field` naming the property, then two bare `text` nodes — the
current value, then the proposed value. That emission is safe (every value crosses the boundary
as text) but cannot express the *pairing*: nothing in the document states that the two text
nodes are one before/after comparison. A generic client cannot lay the values out as a
comparison; an assistive-technology reader hears three unrelated leaves; and any styling that
distinguishes the sides would be a client-side heuristic over node adjacency — the guessing a
closed vocabulary exists to prevent.

The registry has the two-member labeled pair (`field`; `fieldList.fields`' `{label, value}`) but
no labeled pair of *compared* values (`stat`'s three members are one metric with captions), and
no node whose contract names a before/after relationship.

Two standing registry properties make an additive fix safe: the unknown-type rule (a pre-v0.12
client renders the node as an inert, text-only placeholder naming the type) and the
additive-only policy (new node types are the sanctioned evolution path).

## Decision

**A v0.12 batch minting one node type** (version bumps mint vocabulary — the
[ADR-0070]/[ADR-0075] rule; registry node count 37 → 38).

**`diffView`** — an ordered list of labeled before/after value pairs. One field, `pairs`:
`{label, old, new}`[], optional. Every member renders **as text**; each value is a single text
run. The normative field contract (nullish and malformed-entry handling, non-array `pairs`
treated as `[]`) lives in the registry entry in `spec/registries/ui-catalog-nodes.md`. The
decisions recorded here:

- **No intra-value diffing, normatively.** A client MUST NOT parse, reformat or diff the values
  or display insertions, deletions or highlights. Two reasons: diff output is
  algorithm-dependent, so two conforming clients would present different "changes" for the same
  document (the reproducibility argument that fixed `table`'s comparison rule on code units);
  and a computed highlight is an interpretation layer over untrusted values that can
  misrepresent the change it decorates. Finer granularity would enter as new explicit
  vocabulary under its own ADR, never as client inference.
- **Old versus new MUST be conveyed, and not by color alone** (order, captions or affordance —
  form and copy non-normative).
- **The registry assigns no meaning to an absent side.** "Never set" is authoring vocabulary —
  the emitting verb chooses its own placeholder (for example `(not set)`) — because a
  client-side absence convention would conflate "never set" with "set to the empty string",
  both real states one pair must show honestly. An emitting verb distinguishing the two MUST NOT
  omit the side; the substitution happens verb-side, before emission.
- **No facets at registration.** `diffView` joins neither the component-carrier list nor the
  facet-exclusion list (the `toolbar`/`menu` v0.9 posture). A diff is a reviewing surface; its
  commit affordances (approve/deny) are ordinary `action` nodes beside it. Facets are additive
  later if a consumer exercises them.
- **No discovery token** (the v0.10/v0.11 posture: client capability over ordinary rendering).
  A verb emits the node unconditionally; the degradation valve is the unknown-type placeholder.
- **No new field kinds, no grammar.** Three opaque strings per entry, nothing validated beyond
  text-ness, nothing that may reach a class name, attribute or markup.

## Alternatives considered

- **Keep composing existing nodes** (`field` plus two bare `text`): expressible today, but the
  pairing and roles stay unnameable and inaccessible.
- **Widen `field`/`fieldList` with optional `old`/`new`:** grafts a second reading onto the
  registry's most ubiquitous shapes — the union-shape hazard [ADR-0065]'s D-1 refused and
  [ADR-0076] declined again for `link`.
- **A two-column `table`:** column meaning is authored copy, so the comparison stays invisible to
  the client, and sort/pagination machinery is dead weight on a pair list.
- **Per-pair rich structure** (marked-up insert/delete runs): puts a diff grammar on the DOM side
  of the trust boundary; values must stay opaque text.
- **Client-computed diff highlighting:** the reproducibility and misrepresentation arguments
  above, as client behavior.

## Consequences

- **Docs-only.** No WIT, no OpenAPI, no host code, no js-runner change.
- **Backward-compatible by construction:** every existing document is already valid v0.12;
  old-client degradation is the unknown-type inert placeholder, as for every prior node mint.
- The trust boundary gains **no new crossing class**: three opaque strings per entry rendered as
  text nodes — the `field` crossing shape with one more member.

[ADR-0065]: 0065-ui-catalog-v05-data-grid.md
[ADR-0070]: 0070-ui-catalog-v08-pager.md
[ADR-0075]: 0075-ui-catalog-v09-toolbar-menu.md
[ADR-0076]: 0076-ui-catalog-v010-external-link.md
