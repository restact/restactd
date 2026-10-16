---
status: accepted
amends: [63, 68]
summary: >-
  viewEmbed carries the block move and remove facets, by reference to the ADR-0063 contracts, and
  joins the block-capable carrier set, so an embed reorders and deletes like every other block in
  a page's block order list. Additive, no version bump, no discovery token.
---
# ADR-0069 — `viewEmbed` gains the block `move`/`remove` facets (amends ADR-0068)

## Context

[ADR-0068] registered `viewEmbed`, an inline live embed of another view's document and a block in a
document page, without the `move`/`remove` facet fields every other main-surface block node carries
([ADR-0063]'s block-capable set). The gap is real: an embed lives in the same server-held block
order list as its siblings, so it must ride the same block toolbar, reordering and deleting through
the standing `{target, dir}` / `{target, after}` / `{target}` commit contracts.

## Decision

Additive amendment to the v0.7 vocabulary, no version bump (the ADR-0063/0067 amendment precedent):

- The `viewEmbed` entry in [`../registries/ui-catalog-nodes.md`](https://github.com/stackumi/restact-specs/blob/main/registries/ui-catalog-nodes.md)
  gains `move` / `remove`, the **`move` and `remove` facet contracts** by reference, exactly as on
  every sibling block node. No new contract text: routes, targets, commit forms (including the
  positional form), validation gates and ignore-on-invalid degradation are ADR-0063's.
- The block-capable carrier set gains `viewEmbed`.

## Alternatives considered

- **Leave embeds immovable and undeletable.** Rejected: an embed sits in the same block order list,
  so omitting it strands the block in place.

## Consequences

- Docs-only and additive: no WIT, OpenAPI, host or js-runner change; no discovery token (client
  capability over ordinary verb invocation); two optional fields on one existing node.
- The trust boundary gains nothing: the facet routes and targets join the route and path rules
  through the already-enumerated facet-contract references.
- An older client ignores the fields (unknown-field rule) and renders the embed without
  reorder/delete UI.

## Channel reach

Presentation documents on any channel that renders the catalog.

## Residual risk

None beyond ADR-0063's facet contracts.

## References

ADR-0063, ADR-0067, ADR-0068, ADR-0073.

[ADR-0063]: 0063-ui-catalog-v04-block-editing.md
[ADR-0068]: 0068-ui-catalog-v07-views-relations-embeds.md
