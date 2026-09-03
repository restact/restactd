# ADR-0097 — UI catalog v0.15: semantic tone on `badge` and `action`, a `danger` callout style

- Status: proposed
- Date: 2026-09-03

## Context

The catalog can say *what* a chip, a note, or a button is. It cannot say what any of them
**means**. Three fields' worth of that gap were found together, in one benchmark pass, by the
registering consumer (`cognitivegears/tabularasa`) driving two applications end to end and
reviewing what a real user sees —
`docs/benchmarks/appbench/runs/2026-09-02-ui-ux-review.md` in that repo, findings **F3**
(line 182), **F24** (line 203) and **F27** (line 206).

**F3 is the one that can cause a real-world error, and it is the reason this batch exists.** A
`badge` carries `label` and nothing else, so a client has no meaning to render — and a generic
client still has to choose a color. The consumer's shell derives one by **hashing the label to a
hue**. In its pharmacy application that renders "out of stock" **green**, "1 in cart" **red**, and
"empty" **violet**. Nothing is malformed, no rule is broken, every layer behaves exactly as
specified: the vocabulary simply has no way for the emitting verb to say "this is a bad state,"
so the client substitutes an arbitrary signal for a semantic one. Hue is the fastest-read channel
on the surface, and here it is reliably wrong. This is not a client bug to be fixed downstream —
any conforming generic client faces the same choice with the same information, and the ones that
pick a single neutral chip instead merely trade a wrong signal for no signal.

**F27** is the same shape one node over. `callout` has `info | hero | ok | warn`, so a
**permission refusal** and an **empty-cart hint** are both `info` and wear the same color. `warn`
is available but wrong: caution is not refusal, and an author who reaches for it to get a
non-blue box has mislabeled the note rather than described it.

**F24** is the control tier. An `action` cannot say that it is the page's principal control, nor
that invoking it destroys something. The consumer's applications show both consequences. For
primacy, the workaround already shipped: because a `form`'s submit is the only control a client
renders with weight, apps wrap a **field-less form** around "Place order" purely to get a primary
button — vocabulary abuse driven by a missing field, and its own finding (F14, line 193) before
anyone traced it here. For destruction, there is no workaround at all: a delete and a refresh are
the same button. `confirm` (v0.2) already exists and covers the *interaction*, which is the
evidence the axis is real and the reason this ADR mints appearance rather than a second
confirmation mechanism.

Three registry properties make the fix safe by construction: the **unknown-field rule**
("Unrecognized fields on a known node type are ignored") means every conforming client already
tolerates `badge.tone`, `action.emphasis` and `action.tone`; the **strict-whitelist fallback**
each enumerated field already carries means a pre-v0.15 client renders `style: "danger"` as `info`
by the rule it has implemented since v0.1; and the **additive-only** policy names "new optional
fields" as a sanctioned evolution path.

## Decision

**A v0.15 batch minting three semantic fields' worth of vocabulary on three existing nodes, and no
node types.** Registry node count is **unchanged (40)**.

### D1 — `badge` gains an optional `tone`

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `tone` | `"ok"` \| `"warn"` \| `"danger"` \| `"neutral"` | no (default: the untoned treatment) | Strict whitelist: any other value — absent, non-string, or unrecognized — MUST fall back to the untoned treatment, and the raw value MUST never reach a class name or attribute (text rule). A consumed value selects the client's own semantic treatment for that meaning — success, caution, danger, muted respectively; the palette, the contrast, and any accompanying non-color cue are the client's and are non-normative. The field is presentational only: it MUST NOT change what text renders, MUST NOT make the chip interactive, and carries no authorization, validation, or enforcement meaning. |

The registry also states, for the first time, what the **untoned** treatment may be: it does not
constrain it — a client MAY derive it from the label (hashing to a hue is one shipped choice) or
use one neutral chip — but a treatment **derived from the label MUST NOT be applied when `tone` is
consumed**. That single MUST NOT is what closes F3. Without it a client could reasonably keep
hashing and tint the toned chip too, and the field would buy nothing.

`neutral` is a member rather than an omission because "explicitly not a status" and "the author
said nothing" are different authorial acts, and only the first can be honored deterministically.

### D2 — `callout.style` gains `danger`

The enum becomes `"info" | "hero" | "ok" | "warn" | "danger"`, default `info` unchanged. `danger`
carries a refusal or a destructive outcome — a request the server declined, or something the
reader has lost — and a client that consumes it renders the note in its own danger treatment,
**distinct from `warn`'s**. The fallback sentence is untouched, so a pre-v0.15 client renders a
`danger` callout as `info`: today's exact rendering, by a rule it already implements.

### D3 — `action` gains optional `emphasis` and `tone`

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `emphasis` | `"primary"` \| `"default"` | no (default `default`) | Strict whitelist; any other value falls back to `default` (text rule). `primary` marks the surface's principal control; a consuming client gives it **at most the visual weight it gives a `form` submit** and MUST NOT change the control's behavior on its account — same route, same payload, same `confirm` step, same notification. No cap on how many carry it; a client MUST render every one and MUST NOT suppress, reorder, or de-duplicate on that basis. |
| `tone` | `"default"` \| `"danger"` | no (default `default`) | Strict whitelist; any other value falls back to `default` (text rule). `danger` marks a control whose invocation is destructive; a consuming client renders it in its own danger treatment. Presentational only and **never a security control**: it MUST NOT change the route, the payload, or whether the verb is invoked, it does not itself introduce a confirmation step, and the server enforces every precondition regardless (advisory-validation rule). Authors SHOULD also supply `confirm`; the two fields are independent and either may appear without the other. |

Three things this deliberately does **not** do. It does not make `tone: "danger"` imply
`confirm` — a field that silently changes a control's interaction is a field two clients implement
differently, and `confirm` is already the registered way to ask for the step. It does not cap
`primary` at one per document — a client cannot enforce such a cap without suppressing a control
the verb emitted, and suppressing an author's control to punish a style mistake is a worse failure
than a page with three loud buttons. And it does not give `emphasis` an **absolute** weight: the
registry prescribes appearance nowhere, so the only implementable ceiling is one relative to a
treatment the client already has.

### D4 — A v0.15 mint, not a dated amendment

[ADR-0073](0073-component-facet-carriers.md) states the criterion in the registry's own words:
"version bumps have always minted vocabulary (node types, shapes, `kind` values)." This batch
mints three field names and eight enum members — `kind`-value-class vocabulary, four times over —
where [ADR-0078](0078-viewembed-chrome-none.md)'s no-bump amendment added one optional field to
one node and ADR-0073's own no-bump amendment widened two **existing** membership lists and added
no vocabulary at all. [ADR-0086](0086-ui-catalog-v011-node-identity.md) and
[ADR-0070](0070-ui-catalog-v08-pager.md) settle the remaining question: a version bump does not
require a new node type.

The bump also earns its keep here in a way it did not for `chrome`. Old-client degradation in this
batch is **semantic**: a pre-v0.15 client renders a refusal as an informational note and a delete
button as a routine one. That is safe — degradation only ever removes emphasis, never grants an
affordance or hides a control — but an author shipping to mixed-version clients needs a nameable
tier to reason about it, and "a pre-v0.15 client" is that name.

### D5 — Deliberate scope

- **`badge.tone` and `action.tone` are per-node enums with different members** (`ok | warn |
  danger | neutral` vs `default | danger`). A badge is a **status** chip, and status has four
  useful states; an `action` is a **control**, and only the destructive distinction carries a
  client obligation — `ok`/`warn` on a button would name a state the button does not have. The
  registry already carries per-node enums under a shared field name pattern (`text.style` and
  `callout.style` share neither members nor defaults), and a single shared tone vocabulary would
  have to admit members that are meaningless on one of its carriers.
- **`action` only, for `emphasis`/`tone`.** A `form`'s submit is the surface's principal control
  by construction; a `link` navigates rather than commits, so a danger treatment on one would name
  no destructive act. The fields travel with the `action` node wherever it appears — a
  `card.actions` entry, a `toolbar` item, a `menu` entry — since those carriers add no behavior of
  their own.
- **No node-table change, no new embedded shape, no new field kind, no grammar.** No value in this
  batch participates in a route, a path, or a fetch; each is matched by equality against a
  client-fixed whitelist.
- **No discovery token.** Client capability over ordinary rendering, with nothing server-side to
  negotiate — the standing v0.10–v0.14 posture. A verb emits these fields unconditionally.
- **The Text rule's parenthetical is left alone.** It reads "Enumerated fields (`text.style`,
  `callout.style`)" and is illustrative, not exhaustive — `editFacet.kind`, `viewEmbed.chrome`,
  and `text.runs[].marks` are already absent from it. Each new row cites the text rule inline
  instead, which is what [ADR-0078](0078-viewembed-chrome-none.md) did for `chrome`. Extending a
  list that would still be incomplete would read as a promise the sentence does not keep.

## Alternatives rejected

- **Fix F3 downstream in the client** (stop hashing; render every badge neutral). Available today
  and needs no registry change, which is why requirement-1 forces it to be considered first. It
  removes the *wrong* signal and replaces it with *no* signal: a stock-status chip and a
  cart-count chip stay indistinguishable, and every generic client faces the same choice with the
  same missing information. The defect is in the vocabulary, and it is the vocabulary's to fix.
- **Reuse `warn` for refusals on `callout`.** No spec change at all — and it makes the author
  mislabel the note to obtain a color. Caution and refusal are different messages; collapsing them
  is how `info` came to mean both an empty cart and a denied permission.
- **A registry-wide `tone` rule on every node** (the ADR-0086 identity-rule shape). Attractive for
  symmetry and rejected on merits: most nodes have no status to report, a `divider` with a tone is
  meaningless, and a registry-wide field would oblige every client to decide what a toned `grid`
  or `pageTree` renders as. Tone is minted exactly where a finding demonstrated the need.
- **A boolean `destructive: true` on `action`**, and a boolean `primary: true`. Closes the door on
  later members (`caution`, a third emphasis tier) and forfeits the ignore-on-unknown valve. An
  enumerated string with a documented fallback is this registry's own established growth mechanism
  (ADR-0078's rejection of `chromeless: true`, reused here).
- **Make `tone: "danger"` imply a confirm step.** Conflates appearance with interaction, silently
  changes what a control does when an author changes how it looks, and duplicates `confirm` —
  which already exists, is already advisory, and is already the registered way to ask. The SHOULD
  in D3 carries the intent without the coupling.
- **Cap `primary` at one per document, enforced client-side.** Enforcement means suppressing or
  demoting a control the verb emitted; a client that hides an author's button because it counted
  two `primary`s has done something strictly worse than rendering both.
- **Let a verb supply the color** (a hex or a CSS token on `badge`). Author-controlled
  presentation values on the DOM side of the trust boundary, in a registry whose text rule exists
  to keep verb strings out of class names and attributes. Never seriously in contention; recorded
  because "just let the app pick" is the obvious first thought.
- **Extend `emphasis` to `form.submit`.** No finding asks for it, a submit is already the
  principal control, and a `default` submit would be a new degradation with no demand behind it.
  Not foreclosed — additive-only makes it available later on its own merits.

## Consequences

- **Docs-only and additive.** No WIT, no OpenAPI, no host code, no js-runner change — nothing to
  rebuild or resync. The host touches `application/vnd.restact.ui+json` only as an opaque
  media-type constant, and no conformance fixture, spike script, or plugin reads any node's field
  set (`plugins/tools/sources.lock` does not cover this registry, so no cheat-sheet re-bless).
- **Backward-compatible on the wire by construction.** Every existing document is already valid
  v0.15 (every new field is optional and every default is the current behavior); every conforming
  client already ignores the two new field names (unknown-field rule) and already falls back on an
  unrecognized `callout.style` (its own strict-whitelist rule, since v0.1).
- **Old-client degradation is loss of emphasis, never loss of a control.** A `danger` callout
  reads as `info`, a `danger` action as routine, a toned badge as untoned. Nothing becomes
  unreachable, unsafe, or interactive that was not already.
- **The trust boundary gains no crossing.** Every value is matched by equality against a
  client-fixed whitelist and is barred by each row's text-rule citation from reaching a class
  name, an attribute, or markup; none reaches a route, a path, or the network.
- **Not a security control, stated on the node.** `action.tone` says a control is destructive; it
  does not make it so, does not gate it, and does not add a step. The server enforces
  preconditions regardless — the standing advisory-validation posture, restated inline because a
  field named `danger` invites the opposite reading.
- The conformance reference (tabularasa) transcribes these entries into its `nodes.json`
  (`catalogVersion` 0.15), its skill table, and its validator per its own spec-change process, and
  chooses the actual palettes, which are deliberately unconstrained here.
- Residual, accepted: a client is free to render `tone` in color alone, and a color-only signal is
  invisible to some readers. The registry says the non-color cue is the client's and non-normative
  rather than mandating one, because mandating an accessibility affordance in a registry that
  prescribes no appearance would be unenforceable text. Named here so it is a known limit rather
  than an oversight.

## Provenance

Driven by `cognitivegears/tabularasa`'s AppBench UI/UX review of 2026-09-02
(`docs/benchmarks/appbench/runs/2026-09-02-ui-ux-review.md`), findings **F3** (line 182,
severity B — the only finding in that pass judged able to cause a real-world error), **F24**
(line 203) and **F27** (line 206), with **F14** (line 193) as F24's already-shipped symptom. Ruled
into an upstream batch by that consumer's owner on 2026-09-03.

Registry permanence applies as always, and this ADR is filed **proposed** for that reason: per the
consumer's own protocol (its `CLAUDE.md` §"Changing the REST/ACT standard"), the exact wording
above is recorded in that repo's `docs/spec-changes.md` and returns to its owner for verbatim
approval, which is what flips this record to `accepted` — the
[ADR-0090](0090-ui-catalog-v013-chart-view.md)/[ADR-0091](0091-ui-catalog-v014-sandbox-iframe.md)
posture, and the [ADR-0078](0078-viewembed-chrome-none.md) precedent for the approval step itself.
