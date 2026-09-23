# ADR-0103 — UI catalog v0.18: `text.markdown` and the markdown rendering contract

- Status: proposed
- Date: 2026-09-23

## Context

The catalog's text rule makes every string field plain text, and
[`presentation-verbs.md`](../presentation-verbs.md) §4 forbids a client to "parse or serialize any
markup shorthand": rich text reaches the client only as the `runs` data model, and any
shorthand-to-runs parsing is the verb's job. [ADR-0063](0063-ui-catalog-v04-block-editing.md)
listed "client-side markdown/shorthand rendering or parsing" among its rejected alternatives.

Chris ruled on 2026-09-23, for the registering consumer (`cognitivegears/tabularasa`), that
markdown must be displayed for catalog types as well as for its agent chat, and that HTML never
may be ("markdown needs to be supported … for other catalog types. We can never have HTML code").

Verb-side parsing into `runs` cannot carry that ruling:
- it cannot express block structure inside one node — there is no strike mark, no nested list,
  and no table inside prose;
- it costs the verb's heap and fuel on every render;
- it puts a parser in every verb that wants to emit prose.

## Decision

### D1 — `text` gains an optional `markdown` field (string, Since v0.18)

It is consumed iff it is a non-empty string **and** the client implements the markdown rendering
contract (D2). When consumed it supersedes `runs` and `value` for display. `style` applies only as
the `body`/`muted` register (`heading` and `pre` fall back to `body`). Nullish or non-string →
absent (malformed-input rule). Authoring guidance: emit `value` too, preferably the raw source.
With `edit`, `edit.value` is the markdown source, and edit capture stays plain text. The
`text.edit` row's sentence "the client never parses or serializes any markup shorthand" is amended
to "…except display rendering of `markdown` per the contract".

### D2 — A normative registry section, "Markdown rendering contract (Since v0.18)"

It states:
- the render/refuse cut line: paragraphs, emphasis, strong, strikethrough, inline code, fenced and
  indented code, headings, lists including task lists, blockquotes, thematic breaks, tables, and
  links/autolinks render;
- line breaks inside a paragraph render as line breaks;
- the output is a closed element set, and **a client MUST NOT create any element or attribute from
  markdown content except through that set**;
- raw HTML, images, reference definitions, footnotes and math render as their literal characters;
- an image's source is never fetched;
- links follow the external-href gate or the route rule, else inert;
- titles are not rendered;
- **limits:** a client MUST bound the work it does per field and MUST render the source verbatim as
  text (with `pre` whitespace semantics) rather than fail, hang or truncate when a field exceeds its
  limits. **Author floor:** a field of at most 16,384 characters nesting no deeper than 8 is
  rendered formatted by every consuming client;
- a consuming client that offers an approve-this-text action SHOULD offer the exact source.

### D3 — The registry-wide rules follow

- **Text rule:** every string field is plain text … **except `text.markdown`, rendered only under
  the markdown rendering contract**.
- **External-link rule:** "exactly **two** sanctioned external-href surfaces" becomes **three**,
  adding "a link inside `text.markdown`", through the same shared gate.
- **Route rule:** adds "each link destination inside `text.markdown` that is not an external href"
  to the route-bearing list (validated before any navigation; unresolvable → inert).

### D4 — `presentation-verbs.md` §4 narrows its MUST NOT for display only

- "All string fields are plain text (the client escapes them at render)" gains: "…except a field
  the registry declares as **markdown source**, which a client renders only under the registry's
  *markdown rendering contract*, never as HTML."
- The inline-editing sentence becomes: "A client MUST NOT **serialize** edited content into any
  markup, and MUST NOT parse markup shorthand in any field **except a declared markdown-source
  field, which it parses only to render it** under the markdown rendering contract; rich text that
  is *edited* still reaches the client as `runs` or as plain source text, and edit capture stays
  plain text."
- The security model gains: "Markdown source is parsed to a closed element set with no raw-HTML
  path; raw HTML inside it renders as literal text."

### D5 — ADR-0063 is amended, not replaced

A dated amendment note: "The rejected alternative 'client-side markdown rendering' is superseded
for *display* by ADR-0103; editing capture and shorthand serialization remain as ruled."

### D6 — A v0.18 mint; deliberate scope

The catalog version becomes v0.18, recorded in the registry header's ADR list. There is no WIT
change, no OpenAPI change, no host code change, and **no discovery token**: a markdown field is a
client capability, and the host neither produces nor interprets catalog documents beyond stamping
the media type, so there is no server feature to gate on — ADR-0063 D4's reasoning.

### D7 — Grammar reference (addition A)

"Markdown source is interpreted per CommonMark 0.31.2 with exactly these extensions: GFM tables,
GFM strikethrough with a double tilde only, GFM task-list item markers, and literal autolinks for
`http://`/`https://` only (no `www.`, no e-mail). Every other construct follows the cut line."
Parsers differ on exactly these extension edges, and the cut line already refuses some
constructs; this makes the edges normative. The contract names a grammar and a structure, never a
parser.

### D8 — Conformance means structure (addition B)

"For any input within the author floor, conforming clients produce the same structure: the same
element kinds from the closed set, the same nesting, the same text content and the same link
classification. Class names, styling and the heading-level offset are client choices." Without
this, "conformant" cannot be tested across parsers.

### D9 — A shared corpus, upstream (addition C)

A fixture set in the spec repo, [`spec/registries/fixtures/markdown/`](../registries/fixtures/markdown/),
holds inputs and the expected structure in a small JSON form (documented in its `README.md`). It
covers the cut line, link classification and hostile inputs; each hostile input past the author
floor carries the outcome "renders, or falls back to the verbatim source". No timing numbers belong
in the spec. Any consuming client can run it; it is the parser-independence mechanism. The corpus
is non-normative: where it and the contract disagree, the contract governs.

### D10 — Bounded work covers editing (addition D)

The limits item gains: "a client that renders a markdown field while it is being edited MUST keep
the editor responsive for any content, and MUST apply the same limit decision to the whole field as
it does for display." Non-normative note: some published markdown parsers are super-linear on runs
of emphasis delimiters and on nested brackets, and the corpus includes such inputs.

### D11 — The editing clause (addition E)

The registry's `edit`-facet "Editing behavior" paragraph and `presentation-verbs.md` §4's
inline-editing bullet gain:

> For a `text` node whose `markdown` is consumed and which carries an `edit` facet of kind
> `"multiline"`, `edit.value` is the markdown source. A client MAY present a source editor in place
> of the plain multi-line text area, and MAY render the in-progress source under the markdown
> rendering contract (live preview). This is an exception to "the edited value MUST reach the DOM
> only as a control value or text node". Capture stays plain text:
> - the committed value is exactly the source characters the author typed, or pasted as plain text;
> - a client MUST NOT build the value by serializing a document model, and MUST NOT normalize it;
> - every source character MUST remain reachable for editing: a rendered construct reveals its
>   source when the selection enters it, or a source mode is available.

Without this clause a live-preview editor breaks the "control value or text node" rule. The clause
also rules out WYSIWYG serializers in every client; that consequence is deliberate.

### D12 — Front matter and math are ordinary markdown (review ruling)

The review of this ADR found a contradiction: D2's cut line listed front matter and math among the
constructs that render as literal characters, but D7 admits exactly four extensions to CommonMark
0.31.2, which has neither. A client could render them literally only by recognizing them — an
extension D7 forbids. CommonMark parses `---\ntitle: x\n---` as a thematic break followed by a
level-2 setext heading, and `$a *b* c$` as text, emphasis and text.

Chris ruled on 2026-09-23 that front matter and math are ordinary markdown. The registry's
"Renders as literal characters" item drops both from its list and gains: "Front matter and math
have no special meaning: their characters are interpreted by the rules above, so a `---` line can
render as a thematic break and `$…$` text can contain emphasis." This supersedes D2's mention of
math. The corpus pins both cases as CommonMark parses them.

## Registry text

The exact text lands in the same change as this ADR:
- [`spec/registries/ui-catalog-nodes.md`](../registries/ui-catalog-nodes.md) — the header's ADR
  list; the text, route and external-link rules; the new **Markdown rendering contract (Since
  v0.18)** section after **Format hints** (D2, D7, D8, D10); the `edit` facet's **Markdown source
  editing (Since v0.18)** paragraph after **Editing behavior** (D11); the `text` entry's `markdown`
  row, `edit` row, authoring guidance and `Since` line.
- [`spec/registries/fixtures/markdown/`](../registries/fixtures/markdown/) — the corpus and its
  format (D9).
- [`spec/presentation-verbs.md`](../presentation-verbs.md) §4 — the plain-text sentence, the
  inline-editing bullet (D4, D11) and the security model (D4).
- [ADR-0063](0063-ui-catalog-v04-block-editing.md) — the amendment note (D5).

## Alternatives rejected

- **Verb-side markdown → catalog nodes** (keeps the client parser-free). The catalog lacks the
  vocabulary (strike, nested lists and tables inside prose), and every prose-emitting verb would
  carry a parser inside its heap and fuel budget.
- **A new node type `markdown`.** A client without it renders the unknown-type placeholder, so the
  words are lost — the worst possible degradation.
- **`text.format: "markdown"`.** It collides with v0.16's format-hint family (one closed input
  shape per member, changing nothing but the displayed text) and would reuse that name for a
  structural interpreter.
- **`text.style: "markdown"`.** `style` is a presentational register, and the v0.16 row says
  "nothing in it is ever parsed as markup"; this would redefine an existing field's contract.

## Consequences

- **Docs-only upstream.** No WIT, OpenAPI, host code or js-runner change, and no discovery token.
  The node count is unchanged.
- **Additive for older clients.** A pre-v0.18 client ignores `markdown` under the unknown-field
  rule and renders `runs` or `value`; a verb that also emits `value` keeps its words on every
  conforming client.
- **Narrows a normative MUST NOT.** `presentation-verbs.md` §4's prohibition on parsing markup
  shorthand gains a display-only exception for declared markdown-source fields; editing capture
  and serialization are unchanged.
- **Clients take on a parser.** A consuming client carries a markdown parser and a closed output
  mapping, bounded per field, with a verbatim-text fallback.
- **Parser-independent by structure.** Conformance is a structural comparison over the shared
  corpus, never a named parser (D7–D9).
- **No WYSIWYG serializer.** An editor for a markdown field may preview, but the committed value is
  the author's source characters, never a serialized document model (D11).

## Provenance

Chris's ruling of 2026-09-23 drives this ADR, and Chris approved the wording of every normative
change listed above on the same date: D1–D6 first, then the editor research's additions A–E
(D7–D11), approved as worded later that day.
