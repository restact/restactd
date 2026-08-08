# ADR-0057 — Presentation verbs promoted to normative; UI catalog node registry

- Status: accepted
- Date: 2026-07-14
- **Disambiguation: this number is used twice.** Two ADRs were numbered 0057 on branches that
  merged independently. This one is the presentation-verbs record; the other is
  [`0057-windowed-quota.md`](0057-windowed-quota.md) (windowed per-tenant quota,
  `RESTACT_QUOTA_WINDOW_SECS`, dated 2026-07-13). They are unrelated. **Neither is renumbered** —
  both are cited by number from other ADRs, the draft, the registries and downstream repos, and
  renumbering would silently redirect every one of those citations. Cite this one as
  "ADR-0057 (presentation verbs)" where the context does not already make it unambiguous.

## Context

[ADR-0056](0056-presentation-verbs.md) introduced presentation verbs and the
`application/vnd.restact.ui+json` media type, with the node catalog described by a **draft**
[`spec/presentation-verbs.md`](../presentation-verbs.md) and defined in practice by the reference
client. Since then, two parallel implementations of the catalog have existed: the original
single-file demo renderer ([`demo/tabularasa/ui/app.js`](../../demo/tabularasa/ui/app.js)) and the
tabularasa client (`cognitivegears/tabularasa`, `client/src/render.ts`), a full generic SPA at 100%
unit coverage with Playwright e2e. The draft spec still crowned the **older** demo renderer as the
reference, and the actual per-node field contracts — what a conforming client consumes, and how it
degrades absent or malformed input — lived only in code, in two renderers that had quietly
diverged.

A field-by-field divergence audit of the two renderers (in the tabularasa repo,
`docs/notes/catalog-divergence-audit.md`) found **19 divergences and 1 shared gap** (a `null` entry
in `form.fields` crashes both renderers). Its rulings (2026-07-14) are binding and resolve every
divergence; four rulings declare **current** renderer behavior non-conforming — `card`'s
always-present empty heading, the label-required inertness rule on `link`/`action`, `submit.extra`
precedence on key collisions, and the shared `null` form-field crash — and are recorded there as
tracked follow-up conformance gaps, together with the promoted spec's route-resolvability clause
(a client MUST NOT fetch an unresolvable route; the tabularasa client currently validates grammar
only).

## Decision

1. **Promote [`spec/presentation-verbs.md`](../presentation-verbs.md) to normative.** It now
   carries RFC-2119/8174 key words and an explicit client **conformance requirements** section
   (text-node-only rendering, route validation before any fetch — including resolvability — inert
   unknown-node placeholders, unknown-field tolerance, safe-scheme URL restriction, `page` root,
   `kind=function` for UI-producing verbs).
2. **Split the node vocabulary into a registry:**
   [`spec/registries/ui-catalog-nodes.md`](../registries/ui-catalog-nodes.md), the **REST/ACT UI
   Catalog Node Types registry** — 18 node types (13 at v0, 5 at v0.1), all **provisional**,
   registration policy **Specification Required**, and **additive-only** (a registered node type is
   never removed or redefined; inert unknown-type degradation is the versioning mechanism). Each
   entry states the fields a conforming client consumes and the client's obligation per field,
   including degradation for absent/malformed values; the contracts are derived from the
   two-implementation divergence audit above, as ruled.
3. **Name the tabularasa client the conformance reference implementation** (`render.ts`);
   [`demo/tabularasa/ui/app.js`](../../demo/tabularasa/ui/app.js) remains the minimal single-file
   example. The contract is the spec plus the registry, not either implementation.
4. **IANA additions** in [`spec/draft-byrd-restact-protocol-00.md`](../draft-byrd-restact-protocol-00.md):
   the UI Catalog Node Types registry, the `application/vnd.restact.ui+json` media type, and the
   `presentation-verbs` feature token in the feature-tokens registry request.

## Consequences

- **The registry is the single source of the vocabulary.** Per-node field contracts no longer live
  in renderer code; where the spec and the registry both speak, they agree, and the registry owns
  the per-node detail.
- **Future nodes register here**, under Specification Required and the additive-only rule — new
  capability enters only as new node types or new optional fields, and an older client degrades to
  inert placeholders rather than misrendering.
- **Both implementations now have conformance debts.** The four non-conforming behaviors ruled in
  the audit (plus the route-resolvability check) are tracked follow-up gaps in the tabularasa
  repo's `docs/notes/catalog-divergence-audit.md`; the demo additionally owes every adopt-tr
  ruling. The demo remains a minimal example and must track the conformance requirements — it is
  no longer the definition of correct behavior.
- **ADR-0056's "normative, versioned catalog registry" deferral is discharged**; a
  `catalogVersion` field in discovery remains deferred.
