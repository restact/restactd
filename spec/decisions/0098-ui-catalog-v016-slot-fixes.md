# ADR-0098 — UI catalog v0.16: fixes to existing slots (card chips and link label, pre-formatted prose, upload ergonomics, callout controls, format hints, option values, muted code, read-only embeds, typed entries)

- Status: proposed
- Date: 2026-09-08

## Context

[ADR-0097](0097-ui-catalog-v015-semantic-tone.md) (v0.15) gave the catalog a way to say what a
chip, a note or a button *means*. The registering consumer (`cognitivegears/tabularasa`) then ran
its second AppBench round — three more applications built and reviewed end to end
(`docs/benchmarks/appbench/runs/2026-09-03-*.md` in that repo) — and its product-backlog board
(`docs/plans/product-backlog-2026-09.md` §3 Tier 4, concluded 2026-09-08) sorted every remaining
catalog gap into two proposals: **v0.16, fixes to slots that already exist**, and v0.17, new
surfaces. This ADR is v0.16. Its ruling of record is that backlog's §6 decision 2, option (b), as
ruled by the consumer's owner on 2026-09-08: one version = one upstream ADR, additive-only between
versions.

Every item below is a slot the registry already has, doing less than a real application needed
it to do. The recurring shape is the one v0.15 stopped one element short of: **the vocabulary
has the concept, but not on the slot the author actually reached for.**

- **`card.badges` cannot carry a tone** (findings T1-F4, T5-P4, T1-P5 — Major). `badge.tone`
  shipped in v0.15, but a card's chip row is `string[]`, so a card's chips still hash their hue
  while a `badge` node in the same card's `fields` renders its meaning: `AAPL` in the client's
  danger color directly above a green `tone:"ok"` chip — on a market page, a red ticker is a
  claim about the stock. One card, two color systems.
- **`card.link.label` is silently discarded** (T5-F11 — Major). An application wrote
  `link: {label: "Open room", view: ...}` — the obvious shape, since the `link` node has a
  `label` — and the card rendered a chevron and nothing else. The card's link is `{view}` only.
- **No block preserves line structure without being `code`** (T3-F6 — Major; T3-F21). A verb with
  pre-formatted *prose* (retrieved context, an address, a poem, a log excerpt written for people)
  must emit `code`, which brings monospace, `white-space: pre`, and a 1,659 px line in a 521 px
  pane.
- **`upload` hands its registering verb only `{path}`** (T3-P2, T3-F13, and the consumer's
  shell-fix rows 6–7). The client already computed the content type it sent and knows the byte
  count it transferred; the verb has to re-declare both by hand, and cannot check what was
  uploaded without pulling the file into the runner's 24 MiB heap — so a PNG can be registered as
  a video. The `then` submit cannot be marked principal, and a user uploading six photos does it
  six times.
- **`callout` carries a title and a body, and nothing a reader can do about it** (F26, T5-F19's
  shell half). A note that says "you are not a member of this room" cannot offer "Join", and one
  that says "3 items need review" cannot be put away.
- **Every application re-implements date and number formatting** (lessons-learned §2 item 28,
  the "gap 7 / gap 6" of two pilots): each prelude slices an ISO string by hand, so users read
  `2026-09-04 01:35 UTC` and `01:52:10 UTC` where they expected "1:35 AM" in their own clock.
  This is the batch's widest-breadth item, and the reason it rides in batch one rather than with
  the new surfaces — it is a hint on existing slots.
- **`formField.options` has no label/value split** (the consumer's deferred row D-358). A select
  submits exactly what it displays, so a column picker that must show names can never submit an
  id — and when two columns share a name the server rightly refuses to guess, leaving an error
  whose own advice ("reference the column by its field id") cannot be followed from the product.
- **A stale dashboard tile cannot be de-emphasized** (deferred row D-410, RE-7). `text` has
  `style: "muted"`; the `code` block a cell's output renders in has no style at all, so an
  out-of-date tile is either shown at full weight or hidden.
- **`viewEmbed.chrome: "none"` strips the title and toolbars but not the editing chrome**
  (deferred row D-255's residual, the "fuller embed read-mode" [ADR-0078](0078-viewembed-chrome-none.md)
  itself deferred). A dashboard of embedded tiles still shows every edit, compose, move and remove
  affordance of every embedded block.
- **Three typed entry lists have no stated disposition for a wrongly-typed entry** (the
  consumer's `DEFERRED.md` `requiredType` rider). `card.actions` is typed `action`[] with no
  sentence for a non-`action` entry; `gridColumn.menu` and `boardColumn.add` say "expected to be
  `action`" and "degrades under the route/node-position/unknown-type rules", which admits two
  readings — render the foreign node as itself, or render it inert. The consumer's transcription
  (`requiredType: "action"`) and its client took the strict reading; the registry should say which
  is right so the two sides cannot drift.

Three registry properties again make every item safe by construction: the **unknown-field rule**
(a client ignores a field it does not know), the **strict-whitelist fallback** every enumerated
field carries, and the **additive-only** policy naming new optional fields and widened membership
as the sanctioned paths. Two items in this batch widen an *element* type from string to
string-or-object, and their old-client story is weaker than a new field's; D1 and D7 say exactly
how, and D11 records why the object form still won.

## Decision

**A v0.16 batch: ten decisions on existing nodes and shapes, no new node type.** Registry node
count is **unchanged (40)**. Every new string is governed by the text rule; every new enumerated
value is a strict whitelist with a documented fallback; no value in this batch participates in a
route, a path, a fetch, or a payload key other than the two D4 names the client itself writes.

### D1 — `card.badges` admits `{label, tone}` entries (finding T1-F4)

`card.badges` becomes `(string | {label, tone?})[]`, per element.

| Element | Client obligation |
|---|---|
| a string | Exactly today's chip: the string as the chip's text, in the **untoned treatment** (`badge`'s "The untoned treatment" paragraph applies by reference — the client MAY still derive it from the label). A bare string is the author saying nothing about meaning, and is *not* `tone: "neutral"` (ADR-0097 D1 keeps "explicitly not a status" and "said nothing" as different authorial acts). |
| an object | `label`: the chip's text, as text; nullish or non-string → an empty chip, never the literal `"null"` or `"[object Object]"`. `tone`: **exactly the `badge.tone` contract by reference** — the same four members, the same strict-whitelist fallback to the untoned treatment, the same text rule, and the same load-bearing sentence: **a treatment derived from the label MUST NOT be applied when `tone` is consumed.** Unrecognized keys on the object are ignored (unknown-field rule); a `type` key, if present, is ignored too — the entry is a chip descriptor, not a node. |
| anything else | A nullish entry renders an empty chip (today's rule, unchanged); any other non-string, non-object entry renders an empty chip. Non-array `badges` → no badges (malformed-input rule). |

The obligation with teeth is the cross-carrier one: **a consumed `tone` on a `card.badges` entry
and a consumed `tone` on a `badge` node MUST select the same treatment in the same client.** A
card's chip row and a `badge` in its `fields` can then never disagree about one status **when both
carry a consumed `tone`** — the state an author reaches by migrating to object entries. The untoned
state is the one every existing document is in, and **neither the MUST nor the SHOULD reaches the
mixed case**: a bare `"AAPL"` beside a `tone: "ok"` badge still disagrees on a client that hashes
the untoned chip. That disagreement is the **stated cost of reading a bare string as untoned**
(the `neutral` reading, rejected below, would have removed it); it goes away only when the author
migrates the string to an object entry, or when the client chooses a non-derived untoned treatment —
its own choice, which this registry leaves unconstrained. What the row's SHOULD delivers is
narrower and exact: two *untoned* carriers — a string entry here and a `badge` node with no `tone`
— SHOULD receive the same untoned treatment, so one card cannot hash one and neutral-chip the other.

**Old-client degradation (stated honestly).** A pre-v0.16 client renders an object entry per the
malformed-input rule's "any other value is stringified" — visibly, as `[object Object]`. That is
the one place in this batch where degradation is a visible defect rather than lost emphasis.
Authors shipping to mixed-version clients emit strings; the registering consumer ships client and
server in lockstep, where it carries no weight. D11 records the parallel-array alternative that
would have degraded cleanly, and why it lost.

### D2 — `card.link` gains `label` (finding T5-F11)

`card.link` becomes `{view: string, label?: string}`.

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `link.label` | string | no | Consumed **iff** the card is linked (`link.view` passes the route rule) **and** `label` is present as a string: not consumed when `label` is missing (nullish), non-string, empty, or whitespace-only. When consumed, it is rendered as the link's visible text, **after every other element of the card** (the card's foot), as text (text rule). It is **display only**: the card remains the single activation target; the label carries no handler, role, or focusability of its own, and an activation that begins on the label is the card's own activation, exactly once — a client MUST NOT make the label a second navigation. When not consumed the card renders **exactly as it does without the field** — a client MUST NOT synthesize link text (no "Open", no route text): the card's title stays the activation target's accessible name, as today. A label on a card whose `link.view` is absent or fails the route rule renders nothing and revives nothing — the card stays plain and inert (the `link` node's "MUST NOT substitute the route text" posture, applied to the card). |

Whitespace-only is folded into "not consumed" deliberately, a stated deviation from the presence
rule's "a present-but-falsy value still renders its element": an element that exists in the DOM
and is empty on screen is indistinguishable from a node that was dropped, which is the
skipped-and-interpreted shape the unknown-type rule forbids. The `link` node's own `label` row
already treats "empty after stringification" as malformed for the same reason.

`label` is minted on **`card.link` only**. `image.link` shares the `{view}` shape today and stays
`{view}`: an image already has `alt` as the activation target's accessible name and `caption` as
its visible text below, and no finding asks for a third. A transcription that models the two
carriers as one embedded shape must either split it or document `label` as present-but-unconsumed
on `image.link` (unknown-field rule) — the registry does not.

### D3 — `text.style` gains `pre` (finding T3-F6)

The enum becomes `"body" | "muted" | "heading" | "pre"`, default `body` unchanged, the same
strict-whitelist row.

`pre` is pre-formatted **prose**: a client that consumes it MUST preserve every line break and every
run of whitespace in the displayed text as rendered whitespace, MUST wrap a line that overflows its
container (never a horizontal scroll, and never an overflow that widens the page) — **including a
single unbroken run of non-whitespace characters longer than the container, which MUST also wrap**:
a client that preserves whitespace without also breaking long unbroken runs (a 400-character URL, a
base64 blob, a stack frame) has not satisfied this obligation, and T3-F6's 1,659 px line was exactly
that — and renders in the body register — the same face and size as `body`, **not** monospace. The
style applies to whichever text the node displays (`value`, or `runs` when consumed), and nothing in
it is ever parsed as markup. Whitespace-only lines are content and MUST NOT be collapsed. A
pre-v0.16 client falls back to `body` by its own row: the words render, the line structure collapses
— lost layout, never lost content.

Why `text.style` and not a `wrap` flag on `code` (T3-F6's other suggestion): the finding is about
prose that was forced into `code` to keep its lines; giving `code` a wrap would keep the monospace
and the "this is code" reading the author never meant. `code` stays what it is — a verbatim
monospace block — and gains one unrelated style member in D8.

### D4 — `upload`: a principal `then`, a richer `then` input, and `multiple` (findings T3-F13, T3-P2)

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `then.emphasis` | `"primary"` \| `"default"` | no (default `default`) | **Exactly the `action.emphasis` contract by reference** — strict whitelist, text rule, at most the visual weight the client gives a `form` submit, and no change to behavior on its account (same `PUT`, same `then.verb`, same payload, same notification). |
| `multiple` | boolean | no | Consumed **iff** exactly `true` (the `table.sortable` idiom; any other value → single-file, today's control). The picker admits several files. On activation the client processes the selected files **one at a time, in picker order**: each file is `PUT` to its own generated path (the `pathPrefix + "/" + segment` rule, one fresh `segment` per file), and on that `PUT`'s 2xx `then.verb` is invoked **once for that file** with that file's input (below) — never a batched payload, so a `then` verb written for a single upload keeps working unchanged. A non-2xx `PUT` or a failed `then` invocation for one file surfaces `err` (copy non-normative, SHOULD name the failing file's generated `path`), re-enables the control, and **stops the sequence**: files after it are not sent; files already registered stay registered (there is no rollback — the server owns what it accepted). A file whose `PUT` succeeded and whose `then` invocation then failed is a stored object with no registration — the orphan the single-file path can already leave; a sequence makes it likelier, and the `path` that same `err` names is what gets reconciled. The client MAY coalesce the per-file `ok` notifications and re-renders into one at the end of a fully successful sequence; it MUST NOT coalesce an `err`. In flight the control is disabled for the whole sequence. Activation with no file selected stays a no-op. |

**The `then` input (normative, Since v0.16).** On a `PUT`'s 2xx the client invokes `then.verb` with
input `{path, contentType, bytes}`: `path` unchanged (the string path, no leading `/v1/`);
`contentType` — **the exact `Content-Type` string the client sent on that `PUT`**, after the
media-type gate in the Behavior paragraph (so `application/octet-stream` when the file's reported
type failed it), never the picker's unfiltered report; `bytes` — the number of bytes the client
transferred in that `PUT`'s body, as a JSON number. Both are what the client *did*, not what the
file *is*: the server's stored `Content-Type` and length are the facts of record, and a registering
verb that must be certain reads the object. They are additive input keys — a verb reading only
`path` is unaffected, and the reverse holds: a `then` verb invoked by a **pre**-v0.16 client
receives `{path}` only and MUST tolerate their absence — and, like every declared affordance,
**advisory, never a security control** (advisory-validation rule): a verb MUST NOT treat
`contentType` as proof of content.

### D5 — `callout` gains `actions` and `dismiss` (finding F26)

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `actions` | (`action` \| `link`)[] | no | Rendered as the note's control row, in order, each entry per its own contract, validated independently (route rule before wiring). An entry whose `type` is not exactly `action` or `link` renders as the inert unknown-type placeholder in its position (the **typed-entry rule**, D10); nullish entries render nothing; non-array → no control row (malformed-input rule). A callout adds no behavior of its own: activating an entry does what that entry does and **MUST NOT dismiss the note on its account** (the `toolbar` posture — every entry keeps its own contract). |
| `dismiss` | boolean | no | Consumed **iff** exactly `true`: the note renders a dismiss affordance, operable by pointer and by keyboard. Activating it hides the note on the current surface. Dismissal is **client-local presentation state**: it MUST NOT issue any request, MUST NOT be round-tripped to the server, and MUST NOT be treated as an acknowledgement of the content by anyone. A client MAY keep the note hidden across repaints of the same view within the session when the node carries an `id` **and the node's rendered content is unchanged** (the Identity rule's "transient UI state across a refresh of unchanged content" — its qualifier is load-bearing here): a change to the note's rendered content (for example `style`, `title`, `value`, `actions`) MUST bring it back, so a verb that re-uses an `id` for a new message is never silenced by an old dismissal; without an `id` a repaint MAY restore it. Any other value → no dismiss affordance. |

`dismiss` is a boolean, not an enum, on the `sortable`/`required` precedent: it has one
consumable state and no plausible second member (a "dismiss for a day" would be server-held
preference, which is an ordinary `action`).

### D6 — Format hints on value slots (lessons-learned §2 item 28)

A new shared definition, **Format hints (Since v0.16)**, and a `format` field on four slots:
`field.format`, `fieldList.fields[].format`, `stat.format`, and `table.columnFormats` (an array
parallel to `columns`).

| Member | Consumed iff the value (stringified per the malformed-input rule, then trimmed) matches | Rendering when consumed |
|---|---|---|
| `datetime` | an RFC 3339 date-time **with an explicit zone**: `^\d{4}-\d{2}-\d{2}[Tt ]\d{2}:\d{2}(:\d{2}(\.\d+)?)?([Zz]\|[+-]\d{2}:\d{2})$` | the instant, in the viewer's own time zone and locale, as a date and time. |
| `date` | a calendar date `^\d{4}-\d{2}-\d{2}$` | the calendar date in the viewer's locale. A date-only value is a **civil** date: the client MUST NOT shift it by the viewer's time zone (the "midnight UTC becomes yesterday" defect this row exists to forbid). |
| `time` | a clock time `^\d{2}:\d{2}(:\d{2})?$` | the time of day in the viewer's locale, unshifted. |
| `relative` | the `datetime` shape | the distance between the instant and the client's current time ("3 minutes ago", "in 2 days" — copy and granularity non-normative). A client MAY re-render it on its own clock; it MUST NOT issue any request on its account. |
| `number` | `^-?\d+(\.\d+)?$` **with at most 15 digits, counting neither the sign, the decimal point, nor leading zeros** (integer-part leading zeros and the zeros before the first non-zero fractional digit; trailing zeros count; longer → verbatim) | the number with the viewer's locale's digit grouping and decimal separator, **preserving every digit as given** — no rounding, no padding; a client that cannot format a gated value without changing any of its digits MUST render it verbatim. A currency symbol or unit is not part of the value: an author places it in the slot's `label`/`hint`, or formats verbatim. |

**The rule with teeth.** When `format` is consumed and the value passes its gate, the client renders
**its own** localized text, generated by the client from the parsed value; the raw value does not
render as the slot's text (a client MAY additionally show it, as text). When the value **fails** the
gate, the raw value renders **verbatim as text** — never empty, never the client's "invalid"
placeholder, never a guessed interpretation (a zone-less date-time renders verbatim precisely
because its instant is ambiguous and the ambiguity MUST NOT be silently resolved). A value that
satisfies a member's shape but is not a valid date, time, or instant (month 13, day 30 in February,
hour 25, minute 61, a zone offset outside `-23:59`..`+23:59`, and — ruled for determinism, since
clients' calendar machinery disagrees about it — a seconds field of `60`, the leap second) MUST
render **verbatim**, exactly as a gate failure — the shape gate is necessary, not sufficient, and
"Invalid Date" is the forbidden placeholder. A format hint changes **nothing but the displayed
text**: it MUST NOT affect the `table` comparison rule (sorting operates on the raw cell, where ISO
dates and plain numbers already order correctly — which is why display formatting cannot disturb the
sort), MUST NOT change any submit payload, MUST NOT change an `edit` facet's seed text (a formatted
`stat` shows the localized text while its editor opens on the raw value — an accepted seam, and the
reason `gridColumn` is excluded), and no value it touches reaches a route, a path, a class name, or
an attribute (text rule). `format` is a strict whitelist: absent, non-string, or unrecognized → no
hint, verbatim text. Locale and time zone are the viewer's environment and non-normative; two
conforming clients in different locales legitimately render different text, so a test that must be
reproducible pins its locale.

`table.columnFormats` is `(string | null)[]`, parallel to `columns` by index (the `rowLinks`
idiom): an entry is consumed iff it is a member and applies to every cell of that column;
`null`, missing, non-string, or unrecognized entries format nothing; entries beyond
`columns.length` are ignored; non-array → no hints.

The gate is the trust argument. A format hint is the first place a verb-supplied string is
*interpreted* by the client for display, so each member admits exactly one closed shape, matched
by a client-fixed anchored regex **against the entire trimmed value, never a line within it** (an
implementation whose `^`/`$` are line anchors MUST use whole-string anchors; a value with an
interior line break fails every shape, so no line of verb-authored content can be silently
dropped), and hands only the matched value to the client's own
date/number machinery — never a free-form string, never an author-supplied pattern
(advisory-validation rule's "no author regex anywhere in the catalog" is preserved). The output is
client-generated text; nothing from the value reaches the DOM except as text. `gridColumn` is
deliberately **not** in scope: a grid's `date` and `number` columns are editable, and a formatted
display over an edit value is a second contract (what the editor shows, what it submits) this
batch does not need.

### D7 — `formField.options` admits `{label, value}` entries (deferred row D-358)

`fields[].options` becomes `(string | {label?, value})[]`, per element.

| Element | Client obligation |
|---|---|
| a string | Exactly today: rendered as text, submitted verbatim (label = value). |
| an object | `value`: the string **submitted** when the option is selected; nullish or non-string → the entry is skipped (an option that cannot be submitted is not an option). `label`: the text **rendered**; nullish → falls back to `value`; rendered as text. **A client MUST submit `value` and only `value`** — never the label, never a concatenation, never a string derived from the label: the split exists so the visible text can be a name while the submitted string is an identifier. Prefill: `fields[].value` preselects the option whose **`value`** equals it. Unrecognized keys ignored. |
| anything else | A nullish entry is skipped (today's rule); any other non-string, non-object entry is skipped. The existing degradation stands: when `type` is `select` and no entry survives, the field degrades to a `text` input. |

`suggestions` stays `string[]`: a suggestion never constrains the submitted value, so a label/value
split there would name nothing.

**Old-client degradation (stated honestly).** A pre-v0.16 client stringifies an object entry
and submits `[object Object]` — worse than D1's, because it reaches a payload, not just a chip.
The server's own validation (advisory-validation rule: the server validates all input) is the
backstop, as it is for every hand-typed value; authors shipping to mixed-version clients emit
strings.

### D8 — `code.style` gains `muted` (deferred row D-410, RE-7)

| Field | Type | Required | Client obligation |
|---|---|---|---|
| `style` | `"default"` \| `"muted"` | no (default `default`) | Strict whitelist: any other value — absent, non-string, or unrecognized — MUST fall back to `default`, and the raw value MUST never reach a class name or attribute (text rule). `muted` de-emphasizes the block in the client's own muted treatment (the `text.style: "muted"` treatment's monospace counterpart; palette and contrast non-normative) — for output that is stale, secondary, or superseded and should stay legible without competing. Presentational only: it MUST NOT change the text, the whitespace preservation, the monospace face, or the `language` label, and MUST NOT hide the block. |

### D9 — `viewEmbed.chrome` gains `readonly` (deferred row D-255; ADR-0078's deferred read-mode)

The whitelist becomes `"none" | "readonly"`. The row's ignore-on-unknown disposition is
unchanged — it is the valve ADR-0078 minted for exactly this addition.

`readonly` is a **superset of `none`**: the client suppresses everything `none` suppresses (the
embedded root `page`'s title and `titleEdit`; every `toolbar` that is a direct entry of the
root's block list) **and, on that nested surface, wires no facet**: every affordance the **Facet
contracts** section defines — `edit`, `compose`, `move`, `remove`, under whatever field name a
node carries it (`edit`, `titleEdit`, `compose`, `addColumn`, `add`, `move`, `remove`,
`board.move`, `gridRow.remove`, `gridCell.edit`, and the rest) — renders exactly as it would with
the facet absent. The obligations with teeth: a consuming client **MUST NOT wire any facet commit
on that surface**, and the suppression **MUST NOT cross the surface boundary** — the embedding
surface and every other surface render their facets as always, and the flag dies where `none`'s
does (an embed never nests further). Invoking nodes (`action`, `form`, `upload`) and navigation
(`link`, `externalLink`, `pageTree`'s navigation) are **content, not chrome**, and render
unchanged — an author who wants them out of an embed omits them from the view; `sandboxIframe`
renders unchanged.

`readonly` is **presentational only and never an authorization control**: the server's policy
governs every write regardless (advisory-validation rule). An embed with full chrome shown to a
reader who lacks write rights is exactly as safe as one with `readonly`; `readonly` merely stops
showing affordances that would fail or that a dashboard does not want. A client that knows
`viewEmbed` but not `readonly` ignores the field and renders full chrome (the v0.10 row's own
sentence) — a cosmetic redundancy, never an incorrect or unreachable rendering. One cost is not
cosmetic and is named: an author who upgrades an existing `chrome: "none"` embed to `readonly`
**loses the title/toolbar suppression on a pre-v0.16 client**, which ignores the unrecognized value
and renders full chrome — an author targeting mixed-version clients keeps `none`, because
`readonly` is not a superset there.

Why a member and not a second field (`facets: "none"`): ADR-0078 designed `chrome` as the single
"the embedder knows, the verb does not" field with ignore-on-unknown as its growth valve, and
every use of a read-only embed the consumer has recorded also wants the title and toolbars gone.
The orthogonal cell — keep the title, drop the facets — is inexpressible in v0.16 and is left for a
finding to justify.

### D10 — The typed-entry rule (the `requiredType` rider)

A new registry-wide rule, and three rows brought under it.

**Typed-entry rule (Since v0.16).** Four entry lists admit exactly the node types named
here — `card.actions`, `gridColumn.menu` and `boardColumn.add` (`action` only) and
`callout.actions` (`action` or `link`): an entry whose `type` is not exactly one of those renders
as the **inert unknown-type placeholder in its position** — never re-interpreted as the node it
names under the node-position rule, and never skipped (the `menu`-inside-`menu` disposition,
generalized). **The rule is carried as normative prose in each row; no pre-existing row's Type
column changes.** `card.actions` was typed `action`[] since v0 and gains the sentence it lacked;
`gridColumn.menu` and `boardColumn.add` stay `node[]` and their "expected to be `action` …
degrades under the route/node-position/unknown-type rules" sentence is resolved, in prose, to the
inert-placeholder reading — the one the consumer's transcription (`requiredType: "action"`) and
client already implement. `callout.actions` (D5) is born under it. `toolbar.items` and
`menu.items` are unchanged: `toolbar` is deliberately `node`[] (a badge in a toolbar is content),
and `menu` already states the strict disposition in its own words.

The prose-only form is chosen so that v0.16 stays **strictly additive** under the consumer's
owner's constraint: nothing is removed or redefined in a Type column, and the sentence resolves an
ambiguity the existing text left open rather than replacing a declared type. What it can change —
a `link` inside a column menu on a client that had chosen to render it as a link — has no known
implementation. Narrowing the two Type columns to `action`[] is recorded as a rejected alternative
the owner may upgrade to explicitly.

### D11 — A v0.16 mint, not a dated amendment; deliberate scope

**Why a version.** [ADR-0073](0073-component-facet-carriers.md)'s criterion — "version bumps
have always minted vocabulary (node types, shapes, `kind` values)" — is met many times over: nine
field names (`link.label`, `then.emphasis`, `multiple`, `actions`, `dismiss`, `format`,
`columnFormats`, `style` on `code`, and the two `then` input keys), eight enum members (`pre`,
`readonly`, `muted`, and five format hints), two element-type widenings (D1, D7) and one
registry-wide rule carried in prose (D10 — no Type column changes, so the batch stays strictly
additive). And as in v0.15, the tier needs a name: "a pre-v0.16 client" is what an
author reasons about when deciding whether an object entry in `badges` or `options` is safe to
emit.

**Why one version for ten items.** The consumer's board weighed one proposal against two
(backlog §6 decision 2) and chose two *by kind* — fixes to existing slots now, new surfaces
later — explicitly rejecting one version per item (its memo A5: fifteen data points say each
catalog version has carried a batch). Each item here is S-sized and none depends on another;
they share a version because they share a shape.

**Deliberately not in v0.16** (each is v0.17 or unruled, by the same ruling): a declared nav
label and suppressible tab per view (backlog 4.2 — its home, catalog or registry, is unruled);
compact row tiers and sticky composers (4.3); `table.rowActions` and column hints (4.7); a
download affordance for stored files (4.9); `page.filter` / a view that takes input (4.10, last
in v0.17 with its four constraints); a nav-tab count badge (4.11); the registration of the
action-outcome channel (`route`/`focusTarget`/`focusCaret`/`message`/`tone` on an action's 2xx
body); and **a navigation role for linked `table` rows** (T3-F10's shell half — `tr.row-link`'s
`role="button"` with no visual affordance), which the 2026-09-08 ruling assigned to v0.17 as a new
surface rather than a slot fix.

**Not changed.** The route rule's list (no new route-bearing field: `callout.actions` entries are
`action`/`link` nodes governed by their own rows), the path rule, the external-link rule, the text
rule's illustrative parenthetical (ADR-0097 D5's reasoning stands), every default, and every
existing fallback sentence. No discovery token: everything here is client capability over
ordinary rendering, the standing v0.10–v0.15 posture, and a verb emits these fields
unconditionally.

## Alternatives rejected

- **Fix D1 downstream — route `card.badges` through the client's badge renderer and stop
  hashing.** Available today; it removes the wrong signal and adds no right one. `AAPL` and
  "out of stock" become indistinguishable neutral chips on the very surface whose finding was
  that a chip's meaning was unreadable. The vocabulary's gap is the vocabulary's to fix — the
  same argument ADR-0097 made for `badge`, one slot over. (The client remains free to render
  *untoned* card chips neutrally; that is its untoned treatment, and the registry does not
  constrain it.)
- **A bare `card.badges` string ≡ `{label, tone: "neutral"}`.** Tidier to state, and it would
  retire the hashed hue for every existing card chip at once. Rejected because it contradicts
  ADR-0097 D1's deliberate distinction — `neutral` is "explicitly not a status", a bare string is
  "the author said nothing" — and because it would make a bare string on a card mean something
  different from a `badge` node with no `tone`, reintroducing two chip systems on one card. The
  harm-removal the alternative buys is available downstream without registry text (previous
  bullet).
- **Parallel arrays instead of object entries** — `card.badgeTones: (string | null)[]` beside
  `badges`, `formField.optionValues` beside `options` (the `rowLinks` idiom). These degrade
  *perfectly* on an old client (the parallel array is simply ignored) where D1/D7's object
  entries degrade to `[object Object]`. Rejected on ergonomics and error shape: an index-paired
  array drifts silently when an author inserts one entry and not the other, which for `options`
  submits the wrong id with no visible symptom; an object keeps each pair together. The
  consumer ships in lockstep, so the degradation the parallel form would have bought is not
  paid for; recorded because it is the honest trade.
- **`card.badges` entries as full `badge` nodes** (`{type: "badge", label, tone}`). The chip row
  is a compact, non-interactive slot; a node there would inherit `edit`/`move`/`remove` facets
  no card chip can carry. A descriptor object with two fields says exactly what the slot is.
- **Render `card.link.label` as a real anchor or second button.** Two activation targets for one
  destination — a double-navigation hazard and a second focus stop for every card — for no gain
  over the card's existing pointer-and-keyboard activation. Display only, by rule.
- **Synthesize a card link label when absent** ("Open", the route text). Invents copy the author
  did not write and, for the route, prints an internal identifier the consumer's own authoring
  rules forbid. The card's title is already the accessible name; absence stays exactly today.
- **A `wrap` flag on `code` for pre-formatted prose.** Keeps the monospace and the "this is code"
  reading; the finding's content is prose. D3 puts the member where the content belongs.
- **A dedicated `pre` node** instead of a `text.style` member. Mints a node type (registry 40 →
  41) for a presentation variant of one that exists, and forfeits `runs`/`edit`, which `text`
  already carries and pre-formatted prose plausibly wants.
- **A batched `then` payload for `multiple`** (`{paths: [...]}`). Changes the shape a
  single-upload verb was written against; every existing `then` verb would need a second code
  path. One invocation per file keeps the contract shape-stable and lets the verb stay ignorant of
  `multiple` entirely.
- **Continue past a failed file in a `multiple` sequence.** Hides which file failed behind a
  single `err`, and leaves the user to diff what registered against what they picked.
  Stop-at-first-failure gives one clear failure point; the already-registered files are the
  server's and stay.
- **Let `callout.actions` dismiss the note on activation.** Couples a control's meaning to its
  container; an "Undo" that also removes the note it explains is a worse surprise than an extra
  click. Dismissal is its own affordance.
- **Persist `dismiss` server-side.** A preference is a write, and a write is an ordinary
  `action` with a verb the author chose; the catalog must not grow a hidden write path.
- **A free-form format string** (`format: "MMM d, yyyy"`, a currency code parameter). An
  author-supplied pattern reaching the client's formatting machinery is the exact shape the
  advisory-validation rule forbids for regexes, and a currency code would be the first
  parameterized whitelist member. Five closed members with closed input shapes; currency and
  units stay the author's, as text.
- **Format hints on `gridColumn`.** A formatted display over an editable cell is a second contract
  (what the editor shows, what it submits); no finding asked for it; not foreclosed.
- **`viewEmbed.facets: "none"` as a second field** rather than a `chrome` member. Orthogonal and
  therefore more expressive; rejected because ADR-0078 built `chrome` with ignore-on-unknown as
  its growth valve for exactly this, and every recorded read-mode want also wants the title and
  toolbars gone. The orthogonal cell waits for a finding.
- **Loosen the consumer's transcription instead of tightening the registry (D10).** Would make a
  `link` in `card.actions` render as a link on one client and inert on another, which is the
  drift the rider exists to prevent; and a card's action row typed `action`[] since v0 was never
  meant to be a general node slot — `card.fields` (v0.10) is.
- **Narrow `gridColumn.menu` and `boardColumn.add` from `node[]` to `action`[] in their Type
  columns (D10).** The tidier statement of the same disposition, and this ADR's first draft did
  it. Withdrawn because it is the batch's one non-additive edit: the registry's own rule says a
  registered type is "never removed or redefined", a client that today renders a `badge` in a
  column menu as a badge is conforming and would stop being so, and the consumer's owner's
  constraint for this batch is additive-only — so the prose form ships and the narrowing waits for
  his explicit upgrade, which a later dated amendment can carry.

## Consequences

- **Docs-only and additive.** No WIT, no OpenAPI, no host code, no js-runner change — the host
  touches `application/vnd.restact.ui+json` only as an opaque media-type constant, and no
  conformance fixture, spike script, or plugin reads any node's field set (`plugins/tools/sources.lock`
  does not cover this registry). No `Cargo.toml` pin bump is implied downstream.
- **Backward-compatible on the wire, with two stated exceptions.** Every existing document is
  already valid v0.16 (every new field is optional and every default is the current behavior).
  Every pre-v0.16 client already ignores the new field names and falls back on the new enum
  members by rules it has implemented since v0.1. The exceptions are the two element-type
  widenings: an **object** entry in `card.badges` (D1) or `formField.options` (D7) is stringified
  by an old client to `[object Object]` — a visible chip in the first case, a submitted payload
  value in the second. Authors targeting mixed-version clients emit strings; the registering
  consumer ships in lockstep.
- **Old-client degradation is otherwise loss of emphasis or layout, never loss of a control or
  of content.** A `pre` text collapses its lines; a `readonly` embed shows its edit affordances;
  a `muted` code block renders at full weight; a formatted value renders as the raw ISO string; a
  `multiple` upload is single-file; a card's link label does not render; a callout's controls and
  dismiss do not render (the note's text does).
- **The trust boundary gains one interpreter, deliberately bounded.** D6 is the first place a
  verb-supplied string is parsed by the client for display. It is bounded by five client-fixed
  anchored shapes, hands only a matched value to the client's own date/number machinery, produces
  client-generated text, and falls back to verbatim text — never empty, never a guessed
  instant — on any mismatch. Every other new string reaches the DOM only as text; every enumerated
  value is matched by equality against a client-fixed whitelist; nothing new reaches a route, a
  path, or the network. D4's two new input keys are written by the client from what it itself did.
- **Nothing here is a security control, stated where it matters.** `readonly` does not gate a
  write; `dismiss` does not acknowledge anything; `contentType`/`bytes` do not prove content;
  `then.emphasis` changes no behavior. The server enforces every precondition regardless.
- **The consumer's next steps** (its own spec-change process, after approval): transcribe these
  rows into `spec/catalog/nodes.json` (`catalogVersion` 0.16, `source.rev` → this merge), its
  authoring skill's node table, its validator (which must split or annotate the shared
  `cardLink` shape per D2, and widen two element kinds), and its renderer — including the
  parked RED tests for D2 that this ADR's wording was written to satisfy exactly.
- Residual, accepted: D6's locale-dependence means two conforming clients render different text
  for one document, and a screenshot-comparing test across locales cannot pass; named so it is a
  known limit. D9's inexpressible orthogonal cell (title kept, facets dropped) is named in D9.
  D1/D7's old-client `[object Object]` is named twice above because it is the one place this
  batch's degradation is a defect and not a demotion.

## Provenance

Driven by `cognitivegears/tabularasa`'s second AppBench round and its product-backlog board:
findings **T1-F4 / T5-P4 / T1-P5** (`card.badges`), **T5-F11** (`card.link.label`, with that
repo's parked RED tests `client/tests/render-card-link-label.test.ts` as the exact semantics),
**T3-F6 / T3-F21** (pre-formatted prose), **T3-F13 / T3-P2** and shell-fix rows 6–7 (`upload`),
**F26 / T5-F19** (`callout`), lessons-learned §2 item 28 (format hints), and deferred rows
**D-358**, **D-410** (RE-7), **D-255** and the `requiredType` rider — all in
`docs/benchmarks/appbench/runs/2026-09-0{2,3}-*.md`, `docs/plans/product-backlog-2026-09.md` §3
Tier 4 and `DEFERRED.md` of that repo. Batch shape ruled by that consumer's owner on 2026-09-08
(backlog §6 decision 2, option (b)).

Registry permanence applies as always, and this ADR is filed **proposed** for that reason: per the
consumer's own protocol (its `CLAUDE.md` §"Changing the REST/ACT standard"), the exact wording
above is recorded in that repo's `docs/spec-changes.md` as **PROPOSED — awaiting its owner** and
returns to him for verbatim approval, which is what flips this record to `accepted` and unblocks
the merge — the [ADR-0097](0097-ui-catalog-v015-semantic-tone.md) posture. **Nothing downstream
is built against this text until then.**
