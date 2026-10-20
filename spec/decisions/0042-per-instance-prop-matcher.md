---
status: accepted
summary: >-
  A prop:<name> subject matcher admits the principal whose subject equals the value of THIS object's stored <name> attribute (fail closed: missing attribute, anonymous or no instance context never match). Valid in property ACLs and object $policy; rejected 400 in verb policy. Feature prop-matchers.
---
# ADR-0042 — Per-instance `prop:<name>` subject matcher

Interaction with [ADR-0112](0112-property-acl-only-narrows.md): a property ACL only narrows the object grant, so `prop:` admission is additionally subject to the effective `$policy.read`/`write`.

*Note (2026-10-19, ADR-0112 Amendment A1/A3, restact#407):* for a value inherited from an
ancestor, the object a `prop:<name>` reads is the ancestor holding the value, and in the
declaration in effect at the inheriting object it matches only when the caller may read `<name>`
on that ancestor directly. An inherited value is never a `prop:` source.

## Context

The canonical matcher vocabulary (`public`/`owner`/`sub:`/`role:`/`group:`/`scope:`/`claim:`,
ADR-0007/ADR-0032) resolves every matcher against the *principal* and a single static *owner*. No
matcher could name a subject **per concrete object**, so "this letter is readable only by its
addressee" was inexpressible as a declared ACL and had to be gated in an accessor verb, leaving a
residual where a `read_mask` projection on the `GET /v1` LISTING could surface raw values to other
authenticated users.

## Decision

Add one matcher: **`prop:<name>`** — admits a principal whose **subject equals the exact value** of
THIS concrete object's stored `<name>` attribute.

```json
[{"name":"body","acl":{"read":["prop:for","owner"],"write":["owner"]}}]
```

declared once on `mail/{id}` makes each letter's `body` host-hidden from everyone but that letter's
own `for` addressee (plus the owner, by the OR-list).

### Semantics (fail closed)

- **Exact, single-value subject match.** The stored value is one subject string; no list splitting,
  no globbing, no nested matcher evaluation. Multi-recipient is future work (a `props:` list-valued
  variant could be added additively).
- **Missing attribute → no match. Anonymous principal → no match.** (An anonymous caller has no
  subject to compare; a value of `"anonymous"` therefore admits no one.)
- **No instance context → no match.** Evaluation requires the concrete object's instance attribute
  map. The context-free `Subject::matches` (kept for call sites without an instance) treats `prop:`
  exactly like `Never`.
- **Name grammar:** the `prop:` argument must be a plain property name (a letter, then
  letters/digits/`_`/`-`), so the reserved `$`/`@` namespaces are unrepresentable. Anything else
  parses to `Never` (lenient path) / rejects 400 (strict path).

### Where it is valid

- **Per-property ACLs** (ADR-0020) and **object `$policy`** (ADR-0031) — both always evaluate with
  the concrete object's attrs in hand.
- **Verb policy: rejected** with a context-specific `400` at the strict management parse
  (`parse_action`) — a verb may be unbound or pattern-bound, so there is no instance to resolve
  against. Defense in depth: if a `prop:` token ever reaches a verb-policy evaluation through the
  lenient persisted path, it evaluates as no-match.

### Which attribute map

Always the **concrete bound/target object's instance attrs** — including for the ACL of a
`shared`-scoped property (whose *value* lives on the definition object) and for the foreign-shared
branch of the capability's buffered read. One consequence: `object.get-at` now loads the target's
attrs *before* the property-ACL gate (previously the shared-scope branch skipped that read); an
attrs read error fails closed to `None` either way.

### Mechanics

`Subject::Prop(String)` with `matches_ctx(principal, owner, attrs)`; the context-free `matches`
delegates with no attrs. Every evaluation site that has the instance map passes it (the data-plane
read and write cores, the `object` capability's buffered read/write checks, `$policy` gates, and the
under-lock racing re-check in `persist_object_data`).

Advertised as feature **`prop-matchers`**; the x-restact `subjectMatcher` pattern gains
`prop:[a-zA-Z][a-zA-Z0-9_-]*`.

## Consequences

- **The documented listing leak closes for free.** `GET /v1` (and its `read_mask` projection,
  ADR-0038) filters values through `object_get` → `read_object`, which now applies the per-instance
  gate — a projection can no longer surface a value the bare GET would withhold.
- The capability path (C1) keeps parity: `buffered_prop_read`/`write_check` apply the same
  per-instance decision, so a verb cannot be used to bypass the addressee gate.
- A `prop:`-gated property's *ACL input* (`for`) is itself an ordinary property: whoever its own
  write ACL admits (and the object grant allows, ADR-0112) can re-address the letter. Declarations
  should make the naming property `final` or owner-writable when re-addressing matters.
- Evaluation stays O(list length): the attrs map is already loaded at every site; no extra I/O —
  except the one `get-at` shared-branch read noted above.
- Coverage: `policy.rs` unit tests, the capability-path and HTTP end-to-end tests, conformance `ACL/PROP-MATCHER` gated on `prop-matchers`.
