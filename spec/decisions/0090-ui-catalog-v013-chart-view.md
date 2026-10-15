---
status: accepted
summary: >-
  UI catalog v0.13 mints chartView, a single node with four frozen kinds (bar, line, area, scatter) over verb-declared series. Each finite value maps to exactly one mark on a linear scale; clients compute no new information (no binning, stacking, aggregation or trend) and build SVG only from trusted shell code. Declared y bounds widen but never clip. It carries move/remove facets.
---
# ADR-0090 — UI catalog v0.13: the `chartView` node

## Context

The catalog has no general chart node; `barChart` is single-series and CSS-width-driven.
Downstream products want agent-shipped visualizations without waiting for (or resorting to) a
sandboxed-iframe escape hatch. [ADR-0088] rejected client-computed diff highlighting on two
grounds — reproducibility ("two conforming clients would disagree") and interpretation ("a
computed highlight is an interpretation layer over untrusted values") — and a chart node must
be designed so neither objection applies.

## Decision

**D1 — one node, four kinds, frozen.** `chartView` with `kind ∈ {bar, line, area, scatter}`.
A fifth kind is a future registry amendment, never a config knob. Chosen set: `bar`
(categorical comparison), `line` (ordered series/time), `area` (line with magnitude emphasis —
nearly free once line exists), `scatter` (correlation — the one shape none of the others can
approximate). Excluded, with reasons recorded: **pie/donut** (angle-judgment perception costs;
part-of-whole at small n is already served by `progress`/`meter`/`stat`), **histogram**
(requires binning — a client-side derivation, which D3 forbids), **stacked variants**
(cumulative summing is client-side arithmetic over multiple values — kept out of v1 to keep
D3's "no derived information" claim airtight; grouped bars cover the comparison need).

**D2 — the node contract** (the normative field table is in `spec/registries/ui-catalog-nodes.md`;
all fields are subject to the registry's standing rules: additive-only, malformed-input
never-throw, non-array → `[]`, text rule, identity rule):

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `kind` | `"bar"` \| `"line"` \| `"area"` \| `"scatter"` | yes | unknown value → the node renders as the inert unknown placeholder |
| `title` | string | no | text node only |
| `x` | `{label?: string, values: (string\|number)[]}` | yes | the shared domain; labels/values reaching the DOM are text nodes only |
| `series` | `[{label?: string, values: (number\|null)[]}]` | yes | index-aligned with `x.values`; the shorter length governs; `null`/non-finite → no mark (a gap), never a fabricated point |
| `yLabel` | string | no | text node only |
| `yMin`, `yMax` | number | no | may **widen** the y domain, never silently clip (D4) |

Bounds: a conforming client MUST handle at least 8 series and 1000 points per series; beyond
its caps it MUST indicate truncation as visible text, never silently drop. For `scatter`,
`x.values` must be numeric; non-numeric x values there produce gaps, same rule as y.

**D3 — what is normative (content) vs non-normative (form).** Normative: every finite numeric
value in a rendered series maps to exactly one mark; marks are ordered by x index; the y scale
is **linear**; a bar chart's baseline is zero; series-to-mark correspondence is stable within
a render; every verb-supplied string reaches the DOM as text content only. The client computes
**no new information**: no aggregation, no comparison, no trend/regression, no binning, no
inferred axes — `kind`, axes, series names, and every value are verb-declared. Non-normative:
palette, typography, exact geometry, gridlines, tick count/placement, legend layout (tick
labels are numeral formatting of positions on the declared linear scale, not new information —
stated here so the reproducibility question is answered in the text). Animation: none.

**D4 — the y domain rule.** Effective domain = the union of the data extent and any declared
`yMin`/`yMax` (plus zero for `bar`). Declared bounds can widen the view; they can never
silently clip data — clipping semantics are how charts lie, and the union rule deletes the
question.

**D5 — why [ADR-0088]'s rejections do not apply (pre-empted head-on).**
*Reproducibility:* 0088's computed highlight WAS the content, so client divergence changed
meaning. Here the content — the value→mark mapping — is pinned normatively by D3; where
conforming clients may differ (ticks, colors, geometry) is form, the same latitude text
rendering already has (fonts, wrapping). Two conforming clients render the same marks for the
same values. *Interpretation:* 0088's diff DERIVED new information from untrusted values. A
chart PRESENTS given values under a verb-declared spec; the only client arithmetic is a linear
map applied to each value independently — the same class as `barChart`'s percent-to-width,
already blessed.

**D6 — the shell-built-SVG precedent, named.** This is the first registry node whose client
obligation includes emitting **non-text DOM** (SVG elements) from verb data. The text rule is
untouched because no verb string ever reaches markup: strings become text nodes; numbers reach
attributes only after numeric validation. The normative implementation posture: SVG is built
exclusively by trusted shell code via `createElementNS`/`setAttribute` against a fixed
tag/attribute allowlist (the same discipline icon paths follow); no string-built markup path may
exist.

**D7 — facets: `move` + `remove` minted at registration.** Unlike `diffView` (toolbar/card
posture, zero facets), `chartView` is page content — a chart a user cannot place or remove is
half a node, and deferring the mint costs a registry amendment later. `chartView` therefore
joins the **block-capable** carrier set at registration (the set that carries `move`/`remove`,
including the positional commit form). Edit stays unminted (chart specs are
verb/agent-authored; there is no in-place edit posture in v1), so it does **not** join the
edit-capable set.

**D8 — degradation.** Old clients render the inert unknown placeholder — the registry's own
versioning mechanism; no token, no gate.

## Consequences

- Catalog v0.13, 39 node types.
- Clients that adopt it take on an SVG-builder obligation with an allowlist and a
  trust-boundary entry; clients that don't stay conforming via the placeholder.
- The spec is compact by construction (numbers + short strings): a 2-series × 100-point chart
  is ~2–3 KB of JSON — comfortably inside result-envelope caps; a verb that emits thousands
  of points hits those caps' own honest overflow handling, which is the intended
  pressure toward pre-aggregation in the verb.
- Docs-only: no WIT, no OpenAPI, no host code, no js-runner change — and **no feature token**
  (catalog nodes don't mint tokens; the unknown-type inert placeholder is the versioning
  mechanism, the unchanged v0.10/v0.11/v0.12 posture).

## Alternatives considered

- **A Vega-Lite-subset spec** — rejected: an expression grammar is an interpreter on the
  client side of the trust boundary and an unboundable conformance surface.
- **Client-side binning/stacking/aggregation conveniences** — rejected per D3/D5; the verb
  pre-computes, the client presents.
- **Canvas rendering latitude** — rejected for v1 text: SVG's DOM keeps strings as text nodes
  and is testable with the same tools as the rest of the catalog; a future amendment could
  admit canvas as non-normative form if a client proves the text rule some other way.
- **Deferring facets** (the `diffView` zero-facet posture) — rejected for a content node; see
  D7.

[ADR-0088]: 0088-ui-catalog-v012-diff-view.md
