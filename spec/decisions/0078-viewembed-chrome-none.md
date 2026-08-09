# ADR-0078 — `viewEmbed` gains `chrome: "none"` (amends ADR-0068; a dated v0.10 amendment, no version bump)

- Status: **accepted 2026-08-08** (a stale status line, not a fresh ruling: both conditions the
  old line named were met on 2026-08-04 — the consumer's owner approved the exact wording verbatim
  and this repo merged it as PR #42 / `ce181f3`, landing the `chrome` row, the "Embedded chrome"
  paragraph and the Since tag in `spec/registries/ui-catalog-nodes.md`. Only the status line was
  left behind. Batch-flipped with ADR-0071 and ADR-0080.)
- Date: 2026-08-04

## Context

`viewEmbed` ([ADR-0068](0068-ui-catalog-v07-views-relations-embeds.md), v0.7) renders another
view's catalog document on a **nested render surface** with its own subscribe/refresh lifecycle,
through the same generic renderer as a first-class surface. That is exactly right for the case it
was minted for — a database view living inside a document page — and it is the reason the embed is
*live* rather than a screenshot.

It also means the embedded document arrives with **everything the view verb emits when that view is
the whole page**: its root `page` title, and its top-level control tier (since v0.9, typically one
`toolbar`). Embedded, those are a second title and a second control bar stacked inside a document
that already has its own. A dashboard of four embedded tiles renders four redundant headers.

The registering consumer (tabularasa) hit this in its M13 review as finding R18 and, per this
registry's requirement-1 discipline ("can existing vocabulary or shell chrome carry it
conformantly?"), **first solved it without a spec change**: its ADR-0019 decision 5 re-apportions
the tiers — the title belongs to the *embedding* surface (the wrapper page's own title, or
`viewEmbed.label`), and the view verb demotes its own title emission and slims its control tier.
That shipped. A `chrome` field was, at that time, explicitly recorded as the **rejected**
alternative.

**What re-opened it.** Re-apportionment moves the tier for *every* rendering of that view, because
a view is one route and the verb cannot tell whether it is being fetched as a page or as an embed.
So the standalone view loses the title and controls the embed didn't want, or the embed keeps the
ones the standalone view needs. The consumer's owner ruled on 2026-08-04 to raise it upstream after
weighing "every dashboard pays this" against "design it together with a fuller embed read-mode
later" — the decision record is that repo's M14 docket Q12.

The gap in catalog terms is precise and small: **the embed knows it is an embed; the embedded verb
does not.** Only the embedder can say so.

## Decision

### D1 — One new optional field on `viewEmbed`: `chrome`

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `chrome` | `"none"` | no | Strict whitelist; `"none"` is the only registered value in this version. Absent, non-string, or unrecognized → **the field is ignored** and the embed renders with full chrome (the `editFacet.kind` ignore-on-unknown posture — the forward-compatibility valve by which later versions register further values without breaking older clients). |

**Behavior when `"none"` is consumed.** The client renders the embedded document on its nested
surface exactly as it does today, with **two** elements suppressed and nothing else:

1. the embedded root `page`'s **`title`** — and, with it, any `titleEdit` facet on that root, which
   has no anchor once the title is not rendered;
2. every **`toolbar`** node that is a **direct entry of the embedded root `page`'s block list**.

Everything else renders unchanged: blocks at every other position, `toolbar` nodes nested inside
other blocks, and every facet on every surviving block. Suppression is **presentational only** — it
does not change what the verb emitted, does not suppress the fetch, the subscription, or the
refresh lifecycle, and MUST NOT be applied to any surface other than **this embed's own** nested
surface (an embed does not nest further, so there is no recursion to consider). `viewEmbed.label`
is unaffected: the embedding surface owns the title tier, which is the whole point.

**Where `chrome` has no effect.** A `viewEmbed` that degrades to a validated `link` (the
never-nest-further rule) ignores `chrome`, as it ignores `view`'s render obligations generally.

### D2 — Two structural elements, enumerated — not a "hide the chrome" instruction

`chrome: "none"` is defined by **naming the nodes it suppresses**, not by asking a client to decide
what looks like chrome. A generic client has no way to tell a "header" from content except by
position and type, and a rule it must guess at is a rule two clients will implement differently —
which is the failure mode a closed vocabulary exists to prevent. The two elements named are exactly
the two tiers the consumer's finding identified (title tier, top-level control tier), both are
addressable structurally, and both are safe to suppress in the direction that matters: suppression
only ever removes affordances, never grants one.

*Non-normative author note:* because a suppressed top-level `toolbar` may contain `badge` entries,
an author targeting embeds should not put load-bearing status in the top-level control tier. This
is guidance, not a client obligation.

### D3 — A dated v0.10 amendment, not a v0.11 bump

No node type and no embedded shape is minted; one optional field is added to one existing node.
That is the [ADR-0069](0069-viewembed-block-facets.md) shape (fields added to `viewEmbed` itself, no
bump) and the [ADR-0073](0073-component-facet-carriers.md) shape (carrier membership, a dated
amendment at larger scale). [ADR-0075](0075-ui-catalog-v09-toolbar-menu.md)'s bump reasoning —
"a version bump because it **mints vocabulary**" — cuts the other way here.

### D4 — Old-client degradation is a redundant header, never a broken render

A client that does not know `chrome` ignores it under the standing **unknown-field rule** and
renders the embed with full chrome: exactly today's rendering, which is a cosmetic redundancy and
never an incorrect, unsafe, or unreachable one. This is the weakest-consequence degradation any
catalog growth in this registry has had, and it is the strongest argument that the field is safely
additive.

## Alternatives rejected

- **Add `input` to `viewEmbed` and let the embedder parameterize the view verb** (the registered
  `pagerNav.input` contract, reused verbatim with its existing client-enforced caps), so the verb
  emits the chrome-less form itself. Genuinely attractive under requirement-1 — no new client
  obligation, no new interpretation of the document, an already-registered contract — and it was
  the runner-up. Rejected because it makes chrome suppression an **app-plane convention**: every
  app invents its own input key, a generic client learns nothing, and two apps embedding each
  other's views disagree about how to ask. Encoding a cross-application presentational contract in
  the closed vocabulary is what the vocabulary is *for*. (Registering `viewEmbed.input` on its own
  merits, for verb input unrelated to chrome, remains open and is not foreclosed by this ADR.)
- **A second, chrome-less route per view.** Doubles the deploy surface and splits saved-view
  identity — recorded as rejected in the consumer's ADR-0019 decision 5 and still rejected.
- **Client-side heuristics** ("suppress the first block if it looks like a header"). Two clients,
  two behaviors; the failure mode D2 exists to prevent.
- **A boolean `chromeless: true`.** Closes the door on later values (`"minimal"`, a title-only
  tier). An enumerated string with the ignore-on-unknown valve is this registry's own established
  growth mechanism.
- **Suppressing all top-level chrome-ish nodes** (`toolbar` *and* `menu` *and* trailing
  `divider`s…). Unbounded and unstable; each addition to the catalog would silently change what an
  existing `chrome: "none"` embed renders. The enumeration is deliberately closed at two.
- **A render-surface "read mode"** that also suppresses editing facets throughout the embedded
  document. A larger and genuinely separate feature (the consumer tracks it as a deferred embed
  read-mode); conflating it with chrome would ship an untested authorization-adjacent behavior
  under a presentational name.

## Consequences

- An embedded view can be a **dashboard tile** — the content, on the embedder's own title — without
  the view verb having to choose, once and globally, between serving pages and serving tiles.
- Registry node count **unchanged (37)**; no new node, no new embedded shape, no new field kind, no
  discovery token, no WIT/host/js-runner change. Docs-only.
- The client gains exactly one new obligation, and it is subtractive.
- Residual: an author who moves status into the top-level control tier loses it inside a
  `chrome: "none"` embed. Named above as author guidance rather than fixed by widening the rule,
  because widening the rule is D2's rejected direction.

## Provenance

Driven by tabularasa M13 review finding **R18** (the `viewEmbed` chrome residual) and ruled into
its M14 upstream batch by the consumer's owner on 2026-08-04 (that repo's M14 docket **Q12**),
overriding the docket's own stays-deferred recommendation. Because this is a change to the REST/ACT
standard, the consumer's protocol applies on top of the batch approval: **the exact field wording
is recorded in that repo's `docs/spec-changes.md` and returns to its owner for approval before this
PR merges.**
