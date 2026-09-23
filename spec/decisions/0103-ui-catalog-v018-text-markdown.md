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

## Registry text

The exact text lands in the same change as this ADR:
- [`spec/registries/ui-catalog-nodes.md`](../registries/ui-catalog-nodes.md) — the header's ADR
  list; the text, route and external-link rules; the new **Markdown rendering contract (Since
  v0.18)** section after **Format hints**; the `text` entry's `markdown` row, `edit` row, authoring
  guidance and `Since` line.
- [`spec/presentation-verbs.md`](../presentation-verbs.md) §4 — the plain-text sentence, the
  inline-editing bullet and the security model (D4).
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

## Provenance

Chris's ruling of 2026-09-23 drives this ADR, and Chris approved the wording of every normative
change listed above on the same date.
