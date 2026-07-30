# ADR-0073 — The component nodes join the facet carrier sets (amends ADR-0063)

- Status: accepted
- Date: 2026-07-30

## Context

[ADR-0063] registered the facet contracts with deliberately narrow carrier sets: edit-capable =
the text family (`text`, `heading`, `todo`, `quote`, `code`, plus `page.titleEdit`);
block-capable = that family plus `image`, `callout`, `divider` (plus `viewEmbed`, since
[ADR-0069]). A page document can already *contain* any of the 34 registered node types —
`page.blocks` is `node[]` and the node-position rule renders anything anywhere — but "a facet
on any other node is ignored" is registry-normative, so a component node on a page (a `stat`, a
`card`, a `form`) can be rendered yet never conformantly moved, removed, or edited in place.

The driving consumer (`cognitivegears/tabularasa`, its M13 "universal page" work — a page that
holds a stat, a chart, a card, a form as first-class arrangeable blocks) needs exactly that
capability. The conformant workaround — per-block `action`/`form` sibling nodes as arrangement
chrome — was evaluated there and rejected: it renders as stacked full-width control bars and
cannot express drag. Requested by tabularasa M13 Phase 2; the exact registry wording was
approved verbatim by the consumer's owner (Chris) on 2026-07-30.

## Decision

Additive amendment within v0.8 — no version bump, the [ADR-0069] carrier-membership precedent:
version bumps have always minted vocabulary (node types, shapes, `kind` values); this mints
none — it widens the same two membership lists that amendment widened by one.

- **Thirteen component node types** — `stat`, `barChart`, `table`, `card`, `columns`, `tabs`,
  `accordion`, `progress`, `meter`, `badge`, `link`, `fieldList`, `form` — join
  **block-capable** (may carry `move`/`remove`) and **edit-capable** (may carry `edit`);
  **`callout`** (block-capable since v0.4 — the one v0.4 block carrier with content but no edit
  path) joins **edit-capable**. No new contract text: the facets' routes, targets, commit forms
  (adjacent and positional), validation gates, and ignore-on-invalid degradation are the
  unchanged [ADR-0063] contracts.
- **One carrier-specific rule**, stated in a new "Component carriers" paragraph in the
  registry's facet-contracts section: the thirteen component carriers have **no canonical
  display string** — a `stat`'s rendered value is not its stored configuration — so an `edit`
  facet whose `value` is absent is **ignored** (read-only render), never seeded from an empty
  control: a blur against an unseeded control would otherwise commit an empty value over the
  block's entire configuration. Ignore-on-absent reuses the facets' existing ignore-on-invalid
  posture rather than inventing a new one. (`callout` has a canonical display string and simply
  extends the `edit` `value` row's per-carrier list with `callout.value`.)
- **`edit.field` stays one contract, not a split**: it has always been opaque commit data —
  which stored property it names is the emitting verb's business (on `text` a verb happens to
  name its text property; on a `gridCell` a cell field id). A component carrier's verb will
  conventionally name its configuration property; that convention is application-plane,
  deliberately not registry text.
- **Deliberately excluded**, each additive-reversible later: `page` (the document root, never
  at block position by contract); `pageTree` (already carries `move`/`remove` under **tree
  semantics** — block semantics would put two contracts on one field name on one node);
  `dataGrid`/`board`/`calendar` (the view surfaces carry their own interactive facet machinery
  and reach pages through the already-block-capable `viewEmbed` — the composition primitive for
  anything live is the route, not inlining); `list` (its members are the block carriers — a
  node-level move contract would create two ordering authorities over one region);
  `section`/`grid`/`field` (composition helpers consumed inside other components; no engine
  emits them as free-standing user-arranged blocks); `action`/`upload`/`slideshow` (contextual
  controls/media emitted where needed, not stored user-arranged blocks in any current engine).

*Rejected alternatives:* per-block `action`/`form` arrangement chrome (conformant today, but
stacked full-width control bars with no drag path — the pathology the consumer's design work
exists to eliminate); a v0.9 version bump (label-only here — a version that mints no vocabulary
would dilute what a catalog version has meant; offered to the consumer's owner, not taken);
seeding an absent-`value` editor from an empty string (the empty-commit hazard above); widening
the sets to every non-excluded node for symmetry's sake (each exclusion has a contract or
emitter arguing otherwise, and additive-only makes every exclusion reversible without
breakage).

## Consequences

- **Docs-only and additive.** No WIT, no OpenAPI, no host code, no js-runner change — nothing
  to rebuild or resync. No discovery token (unchanged posture: client capability over ordinary
  verb invocation — there is nothing server-side to negotiate). Registry node count unchanged
  (34); optional facet fields on fourteen existing nodes.
- **The trust boundary gains nothing new.** The facet routes/targets join the route/path rules
  through the already-enumerated facet-contract references — the same crossings every block
  carrier already has.
- Old-client degradation is the standing valve: the pre-amendment carrier-set rule *is* the
  unknown-field rule, so an existing conformant client meeting a widened document renders the
  component's content exactly as before with no affordances — content is never lost, nothing
  throws, nothing is skipped. In a mixed fleet the residual cost is affordance asymmetry (one
  client can move a stat, an older one cannot), not data divergence.
- The only consumers that notice are strict authoring-time validators (development tools, not
  conformance subjects); the conformance reference (tabularasa) transcribes the widened sets
  into its `nodes.json`, skill table, and renderer per its spec-change process.
- Registry permanence applies as always: carrier membership cannot be un-shipped, only
  superseded — the reason the wording was approved verbatim before being carried upstream.

[ADR-0063]: 0063-ui-catalog-v04-block-editing.md
[ADR-0069]: 0069-viewembed-block-facets.md
