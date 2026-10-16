---
status: accepted
amends: [68]
summary: >-
  viewEmbed gains an optional chrome field. "none" suppresses, on the embed's own nested surface
  only, the embedded root page's title (and its titleEdit) and every toolbar that is a direct block
  of the root page; absent or unknown values are ignored. ADR-0098 D9 registers "readonly" as a
  second value.
---
# ADR-0078 — `viewEmbed` gains `chrome: "none"` (a v0.10 amendment, no version bump)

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

The no-spec-change fix was tried first (per the registry's requirement-1 discipline, "can
existing vocabulary or shell chrome carry it conformantly?"): re-apportion the tiers so the title
belongs to the *embedding* surface (the wrapper page's own title, or `viewEmbed.label`) and the
view verb demotes its own title emission and slims its control tier. That fails in general:
re-apportionment moves the tier for *every* rendering of that view, because a view is one route
and the verb cannot tell whether it is being fetched as a page or as an embed. So the standalone
view loses the title and controls the embed didn't want, or the embed keeps the ones the
standalone view needs.

The gap in catalog terms is precise and small: **the embed knows it is an embed; the embedded verb
does not.** Only the embedder can say so.

## Decision

### D1 — One new optional field on `viewEmbed`: `chrome`

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `chrome` | `"none"` | no | Strict whitelist; registered values are `"none"` and `"readonly"` ([ADR-0098](0098-ui-catalog-v016-slot-fixes.md) D9). Absent, non-string, or unrecognized → **the field is ignored** and the embed renders with full chrome (the `editFacet.kind` ignore-on-unknown posture — the forward-compatibility valve by which later versions register further values without breaking older clients). |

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
the two tiers identified (title tier, top-level control tier), both are
addressable structurally, and both are safe to suppress in the direction that matters: suppression
only ever removes affordances, never grants one.

*Non-normative author note:* because a suppressed top-level `toolbar` may contain `badge` entries,
an author targeting embeds should not put load-bearing status in the top-level control tier. This
is guidance, not a client obligation.

### D3 — A v0.10 amendment, not a v0.11 bump

No node type and no embedded shape is minted; one optional field is added to one existing node.
That is the [ADR-0069](0069-viewembed-block-facets.md) shape (fields added to `viewEmbed` itself, no
bump) and the [ADR-0073](0073-component-facet-carriers.md) shape (carrier membership, an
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
  identity — rejected.
- **Client-side heuristics** ("suppress the first block if it looks like a header"). Two clients,
  two behaviors; the failure mode D2 exists to prevent.
- **A boolean `chromeless: true`.** Closes the door on later values (`"minimal"`, a title-only
  tier). An enumerated string with the ignore-on-unknown valve is this registry's own established
  growth mechanism.
- **Suppressing all top-level chrome-ish nodes** (`toolbar` *and* `menu` *and* trailing
  `divider`s…). Unbounded and unstable; each addition to the catalog would silently change what an
  existing `chrome: "none"` embed renders. The enumeration is deliberately closed at two.
- **A render-surface "read mode"** that also suppresses editing facets throughout the embedded
  document. Rejected here as a larger and genuinely separate feature; conflating it with
  `"none"` would ship an untested authorization-adjacent behavior under a presentational name.
  It was later adopted as its own value, `chrome: "readonly"` (ADR-0098 D9; registry Since
  v0.16), a superset of `"none"` — the field's forward-compatibility valve working as designed.

## Consequences

- An embedded view can be a **dashboard tile** — the content, on the embedder's own title — without
  the view verb having to choose, once and globally, between serving pages and serving tiles.
- Registry node count **unchanged (37)**; no new node, no new embedded shape, no new field kind, no
  discovery token, no WIT/host/js-runner change. Docs-only.
- The client gains exactly one new obligation, and it is subtractive.
- Residual: an author who moves status into the top-level control tier loses it inside a
  `chrome: "none"` embed. Named above as author guidance rather than fixed by widening the rule,
  because widening the rule is D2's rejected direction.
