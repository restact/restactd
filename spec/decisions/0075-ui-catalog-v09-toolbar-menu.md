# ADR-0075 — UI catalog v0.9: control grouping — the `toolbar` and `menu` nodes

- Status: accepted
- Date: 2026-07-31

## Context

Through v0.8 the catalog can emit every control a view needs — `action` buttons, `form`s,
`link`s — but has no way to say **"these controls form one compact group"** or **"these commands
hide behind a trigger."** The driving consumer (`cognitivegears/tabularasa`, its M13 Phase 3
design-system work, finding P1-12/R18) measured the consequence: a database view's configuration
controls (sort, filter, grouping, view switching) render as N identical full-width stacked bars,
because each `action`/`form` is an independent block-level node and the catalog carries no
grouping or disclosure semantics. Consumer-side layout mitigation reduces N but cannot state the
semantics — a client styling adjacent controls into a row is guessing at an intent the document
never expressed.

The conformant alternatives were evaluated and rejected in the consumer's ADR-0019 decision 7
(recorded there with costs): composing `grid`/`columns` around controls (a layout container, not
a semantic group — no accessible name, no overflow contract, no disclosure), and re-using
`tabs`/`accordion` as disclosure (content containers with always-rendered panels — a command
menu's entries must not exist in the document flow while closed). The exact registry text below
was approved **as written** by the consumer's owner (Chris) on 2026-07-31.

## Decision

**A v0.9 batch minting two node types.** Version bumps mint vocabulary ([ADR-0070] minted the
v0.8 `pager`/`pagerNav` shapes; [ADR-0073]'s "this mints none" reasoning cuts the other way
here — this batch mints two `type` values, so it is a bump, not an amendment). Registry node
count 34 → 36.

**1. `toolbar`** — a horizontal grouping of controls that configure or act on the content around
it. It conveys grouping and compactness and adds no behavior of its own — every entry keeps its
own contract. `items` (`node[]`, required): each entry rendered in order as a compact inline
member of one visual group; entries are expected to be `action`, `form`, `link`, `badge`, or
`menu` nodes, each validated independently (an invalid or other-typed entry degrades under the
route/node-position/unknown-type rules, never failing the toolbar); non-array, or no entry
renders → inert placeholder. The client MAY move trailing entries behind a single overflow
disclosure when space requires, but every valid entry MUST remain reachable, order MUST be
preserved, and the client MUST NOT reorder, drop, or merge entries. `label` (string, optional):
the group's accessible name, consumed for assistive technology only, never rendered as visible
content.

**2. `menu`** — a labeled disclosure containing a list of commands, closed by default; the
entries render only while open, and disclosure state is client-local and never round-tripped
(the `pageTree` posture). `label` (string, required): the trigger's visible text; missing or
empty → inert placeholder (the `pagerNav` required-label posture). `items` (`node[]`, required):
the disclosed entries, in order, expected to be `action` or `link` nodes, each validated
independently (the `gridColumn.menu` precedent); non-array, or empty after validation → the
trigger renders present, labeled, and **disabled** — never an empty popup, never skipped. The
interaction contract requires keyboard support (Enter/Space opens to the first entry, arrow keys
move focus, Escape closes and refocuses the trigger; outside interaction closes); activating an
entry commits per that entry's own contract and closes the menu, and entry activation MUST NOT
propagate to ancestors (the `card.actions` posture). A `menu` nested in a `menu`'s `items`
degrades inert under the entries rule — **submenus are deliberately inexpressible in v0.9**.

**Every client obligation reuses an existing registry posture** — per-entry independent
validation that degrades and never fails the container (`gridColumn.menu`),
required-label-or-inert (`pagerNav`), non-propagating entry activation (`card.actions`),
client-local disclosure state (`pageTree`), and inert-never-skipped throughout. No new
validation machinery enters the client.

**Deliberate scope:**

- **Additive-only and spec-only.** No discovery token (the unchanged posture: client capability
  over ordinary verb invocation — nothing server-side to negotiate). No new field kinds; both
  nodes' fields are ordinary strings and `node[]`.
- **Neither node joins the block-capable or edit-capable carrier sets** — view chrome, not page
  content. Exclusion is the default (the carrier sets are enumerated inclusively, so the
  carrier-set prose needs no edit), and each exclusion is additive-reversible later — the
  [ADR-0073] exclusion pattern.
- **The `menu` node type is a distinct namespace from the `gridColumn.menu` field name**;
  `gridColumn` is untouched by this batch.

## Consequences

- **Docs-only.** No WIT, no OpenAPI, no host code, no js-runner change — nothing to rebuild or
  resync. Registry node count 34 → 36 (no count is stated in registry or spec prose, so no prose
  count needed updating).
- Old-client degradation is the standing valve: a pre-v0.9 client renders either node as an
  inert placeholder naming the unknown type (unknown-type rule) — additive growth by
  construction. The registering consumer ships client and server in lockstep, where the
  degradation carries no weight.
- The conformance reference (tabularasa) transcribes the two entries into its `nodes.json`,
  skill table, and renderer per its spec-change process (its T3.12–T3.14).
- Registry permanence applies as always: a registered node type is never removed or redefined —
  the reason the wording was approved verbatim before being carried upstream, and the reason
  submenus were left inexpressible rather than half-specified.

[ADR-0070]: 0070-ui-catalog-v08-pager.md
[ADR-0073]: 0073-component-facet-carriers.md
