---
status: accepted
amends: [20, 46, 208, 220]
summary: >-
  A declared data property may carry maxBytes, the largest value a write may store in it. Every write of the property
  is checked, whoever makes it, after the authority to write and final, and a larger value answers 413
  object-too-large. Stored values stay readable. Several declarations: the smallest applies. Token property-max-bytes.
---
# ADR-0238: A property declaration limits the size of its value (restactd#2912)

**Status.** Accepted. · **Amends:** ADR-0020 (a new modifier), ADR-0046 and ADR-0208 (the answer at commit), ADR-0220
(how limits add up) · **Feature token:** `property-max-bytes` · **Driven by:**
https://github.com/restact/restactd/issues/2912 · **Relates to:** ADR-0042, ADR-0061, ADR-0112, ADR-0113, ADR-0136,
ADR-0137, ADR-0173, ADR-0222.

The Objects draft, the core draft and the x-restact schema change with it. `wit/` does not.

## Context

A write of an object is bounded at 1 MiB and 1,024 properties. Nothing bounds one property. Where several people may
write an object, one of them can store a title of 1,000,000 characters, and every later reader pays for it: a page that
renders the title ends with `429` `cpu-budget` for the person who opens it. A verb can check what it writes itself,
and an accessor what a client sends to it. Neither sees what another verb writes. The declaration is the one place that
every write of a property passes.

## Decisions

- **D1. The member.** A declaration takes an optional `maxBytes`: `{"name":"title","type":"string","maxBytes":200}`. It
  holds for `instance` and `shared` scope. A declaration without it has no limit of its own.
- **D2. The measure** is the one for a `default`: the length in bytes of a string in UTF-8, and of the canonical JSON
  form (RFC 8785) of any other value. It is the size of what is stored, not of what was sent.
- **D3. Every write of a value is checked:** a member of a `PUT` or `PATCH`, each `object` function that writes a value,
  `set-subject` included, native verbs, accessors, hooks, firings and seeding. Only the properties a write names are
  checked. A removal is never refused by a limit. A binary value is not a declared property and has its own cap.
- **D4. Order.** Object grant, property lists, the member-list rule (ADR-0042), `final`, then the size. An object's own
  size and count, and a comparison with a stored value, come after it. A `set-at-if` or `update-at-if` by a caller who
  may not read the compared property answers `precondition-failed` before `final` and the size (ADR-0061). Otherwise the
  two answers to one large value would say whether a `final` property is set.
- **D5. The refusal** is `413` `object-too-large`. It names the property and the limit. It does not give the size of the
  value, which for `set-subject` is a fact about the caller, and it does not say whose declaration sets the limit. It
  depends on the declarations and the value alone, and only a caller who may write the property gets it.
- **D6. Several declarations.** The smallest `maxBytes` of those that apply together counts. A changed `maxBytes` is a
  changed declaration: the overlap check of ADR-0220 D3 judges it, and it is no opening write (ADR-0222).
- **D7. At commit** a held write is checked again under the declarations then in force, at both consistency levels. A
  value over the limit fails the call with the `413`, and nothing the call still holds is stored. An isolation worker
  judges by the declarations it loaded at its start, as it does for `acl` and `final` (ADR-0019).
- **D8. The call goes on** when a verb catches the error, as with the object's own cap. `final` and `acl` end the call
  because they decide who may write. This decides what fits, and a verb can store a shorter value instead.
- **D9. Stored values.** A limit changes nothing that is stored. A larger value stays readable, is inherited and is
  listed. The next write of that property must fit, also when it sends the stored value again. A `PUT` of `props` does not
  look for larger values.
- **D10. Declaring.** An integer from 1 to 1,048,576, the cap of a whole object. `0`, a fraction, `null`, a string or a
  larger number is `400` `invalid-input`, and so is a `default` over the limit beside it. Closing a property is the work
  of `acl.write`. Where several declarations apply, the `default` of one may be over the limit of another. It is served
  and never stored.
- **D11. Where it shows.** Wherever `final` and `type` do: `props`, discovery, `meta`, `/openapi.json`. A caller who may
  not see the verb sees none of it.
- **D12. One rule.** The combined rule of a property (`host/src/registry/property_rule.rs`) decides the lists, `final` and
  the size in one call, so that no write path can ask for one and miss another. No switch: the token is always advertised.

## Alternatives considered

- **A limit in characters**, such as `maxLength` of JSON Schema. It does not bound what a reader pays: it measures
  strings only, `type` is advisory, and a character takes one to four bytes. Nor is there one count: JSON Schema counts
  code points, an HTML form counts UTF-16 units, and a person counts neither. In an `inputSchema` (ADR-0137) the same
  word is advice, so it would mean two things. A limit in characters is a rule about content, as a minimum and a
  pattern are, and a verb or an accessor checks those. It would be a member of its own beside `maxBytes`.
- **Enforcing `type`.** It is advisory, and it does not bound a size.
- **One limit for every property of a server.** An operator cannot know that a title is short and a page body is not.
- **`maxBytes: 0`.** It would be a second, weaker way to close a property, since the empty string still fits.
- **The most specific limit, or the largest.** A second declaration could then lift the limit of the first.
- **Cutting the value.** It stores something nobody wrote.
- **A check at the read.** It hides a value that is stored, and the reader still pays.
- **Refusing a limit below a stored value.** It needs a scan of every object under the route.
- **Admitting a stored value that is sent again.** A caller who may not read it could test guesses.
- **The size before `final`.** A write to a `final` property that is set is refused whatever its value is.
- **A new code.** `object-too-large` already says that data is over a cap, and clients know it.
- **Leaving `set-subject` out.** The limit would then not be one.

## Consequences

- An author states once how long a title may be, for every writer.
- A write without a limit costs one test of an option. With one it costs the length of the value, which for a string is
  known.
- The size of a value other than a string is that of its canonical form, so it can differ from the bytes a client sent.
- On a host without the token, `props` with `maxBytes` is refused `400` as an unknown member. Nothing is accepted and
  then ignored.

## Channel reach

- HTTP API: `props`, discovery, `/openapi.json` and the `413`.
- `restact mcp`: the schema of `set_verb_props` names the member. The host's own `/mcp` has no tool for declarations.
- `plugins/`: the sheets for objects, error codes and verb management.

## Residual risk

- Who may declare on a route may now also keep others from writing a large value there, as they may already with
  `acl.write` and `final`. Under `strict` binding that is the owner of the nearest object above. Under `implicit` binding it
  is anyone who may deploy, for all three.
- A nearer declaration of the same name replaces one further up (ADR-0220), its limit included.
- A limit ends with its declaration, as write lists do. ADR-0222 keeps read lists only.
- A limit bounds one value. Many properties of allowed size still fill an object up to its own cap.
- Someone who may write a `final` property and not read it can send a value that is too large and learn whether the
  property is set, without setting it. A value over the object's own cap tells them the same.
- A verb that may call `set-subject` can learn whether the subject fits a limit. It can already store the subject where
  it is read.

## References

The Objects draft, "Declared Data Properties"; RFC 8785.
