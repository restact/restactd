---
status: accepted
amends: [63]
summary: >-
  Thirteen component node types (stat, barChart, table, card, columns, tabs, accordion, progress,
  meter, badge, link, fieldList, form) join the block-capable and edit-capable facet carrier sets,
  and callout joins edit-capable; an edit facet on a component carrier with no value is ignored.
---
# ADR-0073 — The component nodes join the facet carrier sets

## Context

[ADR-0063] registered the facet contracts with deliberately narrow carrier sets: edit-capable =
the text family (`text`, `heading`, `todo`, `quote`, `code`, plus `page.titleEdit`);
block-capable = that family plus `image`, `callout`, `divider` (plus `viewEmbed`, since
[ADR-0069]). A page document can already *contain* any of the 34 registered node types —
`page.blocks` is `node[]` and the node-position rule renders anything anywhere — but "a facet
on any other node is ignored" is registry-normative, so a component node on a page (a `stat`, a
`card`, a `form`) can be rendered yet never conformantly moved, removed, or edited in place.

A page that holds a stat, a chart, a card or a form as first-class arrangeable blocks needs
exactly that capability. The conformant workaround — per-block `action`/`form` sibling nodes as
arrangement chrome — renders as stacked full-width control bars and cannot express drag.

## Decision

Additive amendment within v0.8 (the "v0.8 amendment, 2026-07-30" the registry's `Since` tags
name; that date is its identifier) — no version bump, following the [ADR-0069] carrier-membership
precedent: version bumps mint vocabulary (node types, shapes, `kind` values); this mints none —
it widens the same two membership lists that amendment widened by one.

- **Thirteen component node types** — `stat`, `barChart`, `table`, `card`, `columns`, `tabs`,
  `accordion`, `progress`, `meter`, `badge`, `link`, `fieldList`, `form` — join
  **block-capable** (may carry `move`/`remove`) and **edit-capable** (may carry `edit`);
  **`callout`** (block-capable since v0.4 — the one v0.4 block carrier with content but no edit
  path) joins **edit-capable**. No new contract text: the facets' routes, targets, commit forms
  (adjacent and positional), validation gates, and ignore-on-invalid degradation are the
  unchanged [ADR-0063] contracts.
- **One carrier-specific rule**, stated in the registry's "Component carriers" paragraph in the
  facet-contracts section: the thirteen component carriers have **no canonical display string** —
  a `stat`'s rendered value is not its stored configuration — so an `edit` facet whose `value`
  is absent is **ignored** (read-only render), never seeded from an empty control: a blur against
  an unseeded control would otherwise commit an empty value over the block's entire
  configuration. Ignore-on-absent reuses the facets' existing ignore-on-invalid posture.
  (`callout` has a canonical display string and simply extends the `edit` `value` row's
  per-carrier list with `callout.value`.)
- **`edit.field` stays one contract, not a split**: it is opaque commit data — which stored
  property it names is the emitting verb's business. A component carrier's verb conventionally
  names its configuration property; that convention is application-plane, not registry text.
- **Deliberately excluded**, each additive-reversible later: `page` (the document root, never
  at block position by contract); `pageTree` (already carries `move`/`remove` under **tree
  semantics** — block semantics would put two contracts on one field name on one node);
  `dataGrid`/`board`/`calendar` (the view surfaces carry their own interactive facet machinery
  and reach pages through the already-block-capable `viewEmbed` — the composition primitive for
  anything live is the route, not inlining); `list` (its members are the block carriers — a
  node-level move contract would create two ordering authorities over one region);
  `section`/`grid`/`field` (composition helpers consumed inside other components);
  `action`/`upload`/`slideshow` (contextual controls/media, not stored user-arranged blocks).

## Alternatives considered

- Per-block `action`/`form` arrangement chrome: conformant today, but stacked full-width control
  bars with no drag path.
- A v0.9 version bump: a version that mints no vocabulary would dilute what a catalog version
  means.
- Seeding an absent-`value` editor from an empty string: the empty-commit hazard above.
- Widening the sets to every non-excluded node for symmetry: each exclusion has a contract or
  emitter arguing otherwise, and additive-only makes every exclusion reversible.

## Consequences

- **Docs-only and additive.** No WIT, no OpenAPI, no host code, no js-runner change. No discovery
  token (client capability over ordinary verb invocation — nothing server-side to negotiate).
  Registry node count unchanged (34); optional facet fields on fourteen existing nodes.
- **The trust boundary gains nothing new.** The facet routes/targets join the route/path rules
  through the already-enumerated facet-contract references — the same crossings every block
  carrier already has.
- Old-client degradation is the standing valve: the pre-amendment carrier-set rule *is* the
  unknown-field rule, so an existing conformant client meeting a widened document renders the
  component's content exactly as before with no affordances. In a mixed fleet the residual cost
  is affordance asymmetry (one client can move a stat, an older one cannot), not data divergence.
- Only strict authoring-time validators (development tools, not conformance subjects) notice.
- Registry permanence applies as always: carrier membership cannot be un-shipped, only
  superseded.

[ADR-0063]: 0063-ui-catalog-v04-block-editing.md
[ADR-0069]: 0069-viewembed-block-facets.md
