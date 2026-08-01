# ADR-0076 — UI catalog v0.10: the `externalLink` node and the shared external-href gate

- Status: accepted
- Date: 2026-08-01

## Context

Through v0.9 the catalog can express exactly one external hyperlink: the External-link rule
(Since v0.5) sanctions a `gridCell` in a `url`-typed `gridColumn`, gated by the client-fixed
`^https?://` prefix allowlist. Every other href-shaped surface is deliberately unrepresentable —
the route rule's grammar cannot match an absolute URL, and the path rule states "External URLs
and `data:` URIs are unrepresentable by design."

The driving consumer (`cognitivegears/tabularasa`, its M13 Phase 3 finding — the T3.8 ruling)
measured the consequence: a `url`-typed table field is a live anchor on the grid but inert plain
text on board and gallery cards, because no **node** carries an external href — `link.view` is a
verb route by contract, and a `link` built from a URL fails route validation into an inert span,
strictly worse than text. The gap is precisely that the card surfaces cannot express a link and
only the grid can.

Separately, the shipped v0.5 gate has two measured weaknesses: a prefix regex passes userinfo
forms (`https://evil@good.com` renders as a live link today), and the authored bytes reach the
DOM as `href`, so IDN-confusable hosts present their confusable glyphs in the environment's
destination preview.

The consumer's owner (Chris) proposed evaluating a structured-decomposition wire form — the URL
crossing the boundary as individually validated pieces (scheme from a closed allowlist, fqdn,
path). The evaluation (recorded in the consumer's
`docs/plans/external-link-upstream-proposal.md`) adopted its substance — component-level
validation against client-fixed allowlists — and rejected its wire form: the decomposer is
untrusted code, so piece validation is mandatory regardless and the transmitted pieces buy no
trust; client-side reconstruction is itself an injection surface (delimiter smuggling across
pieces); and a hand-grammar validator whose output the navigator re-parses guarantees a
validator-vs-navigator parser differential, the classic URL-validation vulnerability class. The
exact registry text below was approved as written by the consumer's owner before being carried
upstream.

## Decision

**A v0.10 batch minting one node type** (version bumps mint vocabulary — the [ADR-0070]/
[ADR-0075] rule; registry node count 36 → 37) **plus one generalized registry-wide rule and one
carriage widening.**

**1. The external-href gate** (replacing the v0.5 External-link rule's prefix check; the rule now
names **two** sanctioned surfaces — url grid cells and the `externalLink` node — consuming one
gate). A candidate passes iff: it is a string of at most 2048 characters; it parses as an
**absolute** URL under the URL implementation the client's rendering environment itself navigates
with (for web clients, the WHATWG URL parser), with **no base URL supplied** — a relative
reference fails; the parsed scheme is exactly a member of the client-fixed allowlist
`https`/`http` (never an author-supplied pattern — the advisory-validation rule is preserved);
the parsed username and password components are empty; the parsed host is non-empty. A passing
value renders as an external anchor whose `href` is the **parse's canonical serialization** —
never the authored string — with `rel="noopener noreferrer"` and a new browsing context; a
failing value takes the consuming surface's inert disposition, never truncated or repaired, and
the authored value reaches the DOM in no form. Validation and navigation deliberately share one
parser: checking the parsed scheme (post-normalization) rather than the raw bytes closes the
obfuscation forms a pattern cannot model, and serializing the parsed host yields punycode ASCII —
honest homograph presentation in the environment's own destination preview, for free. The gate
admits user-activated navigation only — no request at render time — preserving the path rule's
anti-exfiltration property rather than excepting it. For url grid cells this supersedes the
prefix check **fail-closed**: every value that stops rendering as a link becomes inert text;
nothing becomes a link that was not one.

**2. `externalLink`** — an outbound hyperlink to a destination outside the application. `href`
(string, required): MUST pass the external-href gate at render time before any anchor is created
or handler wired; missing, non-string, or failing → inert non-interactive text of the `label`,
navigation unreachable. `label` (string, required): the visible text, as text; the
required-label-or-inert posture (`pagerNav`), and the client MUST NOT substitute the `href` for a
missing label. Rendering is contract, not styling: a true hyperlink element carrying the
canonical `href` (never script-mediated navigation, so native destination previews reflect the
canonicalized truth); a new browsing context with `rel="noopener noreferrer"`, client-fixed; a
mandatory out-of-application indicator with an accessible name conveying that activation leaves
the application (form and copy non-normative); optional host display, punycode-canonical if
shown. The node joins both facet carrier sets at registration exactly as `link` did in
[ADR-0073]: block-capable (`move`/`remove`) and edit-capable under the component-carrier rule
(no canonical display string — an `edit` whose `value` is absent is ignored, never seeded empty).

**3. `card.fields` widens `field`[] → `node`[]** — the `boardCard.fields` posture, with the v0
form preserved verbatim: an entry bearing a string `type` renders per the node-position rule; a
**type-less `{label, value}` object**, or a nullish or malformed entry, renders as a label/value
pair, empty where members are missing — every pre-v0.10 emission renders unchanged. This is the
carriage that lets a gallery card (a `card` in a `grid`) hold an `externalLink`; board cards need
nothing (`boardCard.fields` is already `node[]`). It also aligns the registry with its named
conformance reference, whose renderer and transcription already implement this reading.

**Deliberate scope:**

- **No discovery token** (the unchanged posture: client capability over ordinary rendering —
  nothing server-side to negotiate). Old-client degradation is the standing valve: a pre-v0.10
  client renders `externalLink` as an inert placeholder naming the type.
- **`calendarItem` is untouched** — it carries no field-display slot of any kind (label only), so
  there is nothing for the node to occupy; additive-reversible when calendar grows field display.
- **`card.link`, `image.link`, `table.rowLinks`, and every route-bearing field stay route-only.**
  Whole-surface external activation would invert the visual-distinction obligation.
- **`toolbar`/`menu` expected-entry sets are unchanged** ([ADR-0075]); admitting `externalLink`
  there is additive later.
- **No author-supplied pattern anywhere** — the scheme allowlist and length cap are client-fixed
  constants (advisory-validation rule preserved).

*Rejected alternatives:* transmitting the URL as structured pieces (the decomposer is untrusted,
reconstruction is an injection surface, and hand-grammar validation of pieces guarantees a
validator-vs-navigator parser differential — component validation is instead performed on the
platform parse's output); widening `link` with a discriminated `kind` (a required route-validated
v0 field made conditional on a sibling — the union shape ADR-0065's D-1 refused, and two trust
regimes on one node type); a `field.type = "url"` presentation hint (puts the gate on the
ubiquitous label/value shapes, conflates display and destination on one member, and does nothing
for `boardCard.fields`); client-side auto-linkification of url-shaped text (navigation surface
with no author intent — the inverse of the catalog's posture).

## Consequences

- **Docs-only.** No WIT, no OpenAPI, no host code, no js-runner change — nothing to rebuild or
  resync. Registry node count 36 → 37.
- **One deliberate non-additive edge, fail-closed:** url grid cells under the shared gate stop
  rendering userinfo-bearing and malformed-after-prefix values as links (inert text instead), and
  the rendered `href` becomes the canonical serialization rather than the authored bytes. No
  value gains linkness. The consumer re-rules its pinning assertions with the change.
- The trust boundary gains one crossing (the node's `href` → anchor), governed by the same gate
  as the existing grid-cell crossing — one validator, not two.
- Old-client degradation: unknown-type inert placeholder for the node; ignored fields for the
  facets; the `card.fields` widening renders the v0 form byte-identically. The registering
  consumer ships client and server in lockstep, where degradation carries no weight.
- The conformance reference (tabularasa) transcribes the node, the gate, and the rule into its
  `nodes.json`, skill table, validator, and renderer per its spec-change process.
- Registry permanence applies as always: a registered node type is never removed or redefined —
  the reason the wording was approved verbatim before being carried upstream, and the reason the
  gate's constants (scheme set, 2048 cap) were fixed by the consumer's owner rather than left
  client-discretionary.

[ADR-0070]: 0070-ui-catalog-v08-pager.md
[ADR-0073]: 0073-component-facet-carriers.md
[ADR-0075]: 0075-ui-catalog-v09-toolbar-menu.md
