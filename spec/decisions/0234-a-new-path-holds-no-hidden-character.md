---
status: accepted
amends: [28, 140]
summary: >-
  A new object path or verb route holds no control, format or blank character, and no segment starts or ends with a
  space: 400 invalid-input, decided from the path text alone. Joiners and variation selectors pass directly after a
  visible non-ASCII character. A stored object at such a path stays readable, listable, writable and deletable. No
  feature token.
---
# ADR-0234: A new path holds no hidden character (restactd#2946)

**Status.** Accepted. · **Amends:** ADR-0028 (which characters a path may hold), ADR-0140 (control characters other
than U+0000) · **Feature token:** none · **Driven by:** https://github.com/restact/restactd/issues/2946 · **Relates
to:** ADR-0100, ADR-0121, ADR-0193, ADR-0221.

## Context

A path is a name that people and models read and copy. A path with a character that shows nothing, such as U+200B or
U+3164, looks the same as the path without it. A line break or a direction override makes one path look like
another, or like two. The host's own log lines escape these characters (ADR-0100), but a path is also shown where
nothing escapes it.

A path deeper than 32 segments is refused only when it would be new, so a stored object stays usable. This rule works
the same way.

## Decisions

- **D1. The rule.** A new path is refused when it holds one of these:
  - a control character (Cc), a format character (Cf), a line or paragraph separator (Zl, Zp), or a space character
    (Zs) other than U+0020;
  - a character with the property `Default_Ignorable_Code_Point`, or U+2800, the blank Braille pattern;
  - U+0020 at the start or the end of a segment.

  A site-check address refuses the same characters (ADR-0221 D2), except that it accepts U+2800 and every variation
  selector, and refuses every joiner. The tables are those of `invisible.rs`.
- **D2. Joiners and variation selectors.** U+200C, U+200D and a variation selector pass directly after a visible
  character above U+007F. A joiner also passes directly after a variation selector that passes, and U+FE0F passes
  between a digit, `#` or `*` and U+20E3. Anywhere else they are refused, so no path of visible ASCII characters
  has a twin that differs only by a hidden character.
- **D3. Only creation is refused.** The rule stands beside the segment limit, at each place that limit is asked: the
  data plane (JSON and binary), every verb and native write, seeds, the `/mcp` tools and the recheck at a commit. It
  is asked after the segment limit and before any rule that reads a policy. A stored object at such a path stays
  readable, listable, writable and deletable. Once deleted, it cannot be created again at that path. A row the host
  keeps for itself and the value of a `shared` property are not held to the rule.
- **D4. The answer.** `400` `invalid-input`, and `invalid-input` at the verb tier. The detail is fixed: it states
  the rule and holds neither the path nor the character. A caller who may neither read nor write an object stored at such a
  path gets the answer of an absent path, which is this one. A read or a `DELETE` of an absent path stays `404`,
  whatever characters it holds.
- **D5. Routes.** A deploy and a `PUT …/code` refuse a route whose object part breaks the rule, and a deploy refuses such a
  `calls` entry, whether or not a verb is stored there. A stored verb on such a route still loads, runs, composes, can be
  narrowed and can be deleted, but takes no new code. A seed plan is held to the same rule and refuses startup.
- **D6. Names that create nothing.** A topic, a `readers:` matcher, a listing prefix, a write scope, the target of a
  composed call at run time and the target of a schedule or a subscription are not held to the rule. Each names something that may be stored already.
- **D7. No normalization.** Paths are compared code point by code point. A path is neither changed to a Unicode
  normalization form nor refused for not being in one.

## Alternatives considered

- **Escape in clients only.** Lost: a path reaches logs, chats, prompts and programs that no client of this project
  writes.
- **Printable ASCII only,** as for a secret's name. Lost: object names in other scripts are ordinary.
- **Refuse on every request.** Lost: an object stored at such a path could no longer be read, listed or deleted.
- **Refuse every joiner,** as a site-check address does. Lost: Persian words and joined emoji hold one. A site check
  can name a parent scope instead, and an object has no such way out.
- **Accept a joiner next to a non-ASCII character on either side.** It also admits U+200C between a Latin
  letter or a digit and a Persian suffix. Lost: the narrower rule can be widened later without breaking a
  stored path, and the wider one cannot be narrowed.
- **The CONTEXTJ rules of RFC 5892.** Lost: they need the joining type and the combining class of every character, and
  they refuse joined emoji.
- **Normalize to NFC, or refuse what is not NFC.** Changing a name silently gives the caller another path than it
  sent. Refusing them refuses single characters that NFC splits in two, such as the Bengali letter U+09DF, and names
  typed with separate accents. Both need a table that changes with the Unicode version.
- **Refuse letters that look alike across scripts** (UTS 39). Lost: the data is large, changes often and refuses honest
  names. It is also not enough, since a Latin name can imitate a Latin name.
- **An operator switch.** Lost: it would make the grammar differ between servers for no named need.

## Consequences

- An object name with a no-break space or the full-width space U+3000 is refused. Use U+0020.
- A subdivision flag such as the one of Scotland is refused, since it is built from format characters. So is U+200C
  after a Latin letter or an ASCII digit.
- The author of a refused path learns the kind of character, not its place.
- A verb that builds a path from a caller's text gets `invalid-input` for such text. A pairwise subject never holds
  such a character. A disclosed subject can, where the token's issuer allows it.
- The two executor backends and the three stores agree, because the rule is asked in the engine and reads only the path.

## Channel reach

The HTTP API and the `/mcp` endpoint answer the `400`. The `restact mcp` bridge and the `restact` client pass it on and
need no change. The plugin cheat-sheets state the rule.

## Residual risk

- Letters of different scripts that look alike, two canonically equivalent spellings, and two spaces in a row inside a
  name.
- One joiner or variation selector after a visible non-ASCII character that does not need it.
- A few rare symbols that some fonts draw blank and that no property above covers.
- Text in a right-to-left script can change the order in which a path is shown, without any control character.
- Property names and event names are not held to this rule.
- A path stored by other means, such as a restored checkpoint. A client that prints paths still escapes them.

## References

- ADR-0028 (listing), ADR-0100 (log hygiene), ADR-0140 (U+0000), ADR-0193 (seeds), ADR-0221 (site-check addresses).
- The core draft, "Grammar", "Refusing a caller who may not read" and "Security Considerations".
- Unicode Standard Annex 44, `Default_Ignorable_Code_Point` and `Variation_Selector`; RFC 5892, Appendix A.
