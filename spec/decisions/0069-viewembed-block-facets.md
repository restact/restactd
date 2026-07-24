# ADR-0069 — `viewEmbed` gains the block `move`/`remove` facets (amends ADR-0068)

- Status: accepted
- Date: 2026-07-24

## Context

[ADR-0068] registered `viewEmbed` — an inline live embed of another view's document, a block in
a document page — without the `move`/`remove` facet fields that every other main-surface block
node carries ([ADR-0063]'s block-capable set: `text`, `heading`, `todo`, `quote`, `code`,
`image`, `callout`, `divider`). The gap is real, not theoretical: an embed lives in the same
server-held block order list as its siblings, and the consuming application
(`cognitivegears/tabularasa`, its M11 "Databases II" milestone, task T11.9) needs the embed
block to ride the same block toolbar — reorder and delete through the standing `{target, dir}` /
`{target, after}` / `{target}` commit contracts. Its verbs already emit `move`/`remove` on embed
blocks; only the registry entry was missing. Requested by tabularasa M11 T11.9; approved by the
consumer's owner (Chris) on 2026-07-24.

## Decision

Additive amendment to the v0.7 vocabulary — no version bump, matching the ADR-0063/0067
amendment precedent (PR #28):

- The `viewEmbed` entry in
  [`../registries/ui-catalog-nodes.md`](../registries/ui-catalog-nodes.md) gains
  `move` / `remove` — the **`move` and `remove` facet contracts**, by reference, exactly as on
  every sibling block node. No new contract text: the facets' routes, targets, commit forms,
  validation gates, and ignore-on-invalid degradation are the unchanged [ADR-0063] contracts
  (positional form per the [ADR-0067]-era amendment).
- The facet-contracts intro's **block-capable** carrier set gains `viewEmbed`.

## Consequences

- **Docs-only and additive.** No WIT, no OpenAPI, no host code, no js-runner change — nothing to
  rebuild or resync. No discovery token (unchanged posture: client capability over ordinary verb
  invocation). Registry node count unchanged (34); two optional fields on one existing node.
- **The trust boundary gains nothing new.** The facet routes/targets join the route/path rules
  through the already-enumerated facet-contract references — the same crossings every block
  carrier already has.
- Old-client degradation is the standing valve: a client that does not consume the facets
  ignores the fields (unknown-field rule) and renders the embed without reorder/delete UI.
- The conformance reference (tabularasa) transcribes the two fields into its `nodes.json` and
  skill table per its spec-change process; its renderer already wraps `viewEmbed` in the shared
  block-facet chrome, so no client code change is expected.

[ADR-0063]: 0063-ui-catalog-v04-block-editing.md
[ADR-0067]: 0067-ui-catalog-v06-page-tree.md
[ADR-0068]: 0068-ui-catalog-v07-views-relations-embeds.md
