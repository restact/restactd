---
status: accepted
summary: >-
  A prop:<name> matcher admits the principal whose subject equals THIS object's stored <name> value, or one text element of it when it is a list (missing attribute, anonymous or no instance never match). Valid in property ACLs and object $policy; 400 in verb policy. A verb may not change a list that the object's own $policy names. Feature prop-matchers.
---
# ADR-0042 — Per-instance `prop:<name>` subject matcher

Interaction with [ADR-0112](0112-property-acl-only-narrows.md): a property ACL only narrows the object grant, so `prop:` admission is additionally subject to the effective `$policy.read`/`write`.

For a value inherited from an
ancestor ([ADR-0112](0112-property-acl-only-narrows.md), restact#407), the object a `prop:<name>`
reads is the ancestor holding the value, and in the
declaration in effect at the inheriting object it matches only when the caller may read `<name>`
on that ancestor directly. An inherited value is never a `prop:` source.

## Context

The canonical matcher vocabulary (`public`/`owner`/`sub:`/`role:`/`group:`/`scope:`/`claim:`,
ADR-0007/ADR-0032) resolves every matcher against the *principal* and a single static *owner*. No
matcher could name a subject **per concrete object**, so "this letter is readable only by its
addressee" was inexpressible as a declared ACL and had to be gated in an accessor verb, leaving a
residual where a `readMask` projection on the `GET /act` LISTING could surface raw values to other
authenticated users.

## Decision

Add one matcher: **`prop:<name>`** — admits a principal whose **subject equals the exact value** of
THIS concrete object's stored `<name>` attribute, or one element of it when the value is a list.

```json
[{"name":"body","acl":{"read":["prop:for","owner"],"write":["owner"]}}]
```

declared once on `mail/{id}` makes each letter's `body` host-hidden from everyone but that letter's
own `for` addressee (plus the owner, by the OR-list).

A list lets somebody other than the owner look after the members. With
`{"$policy":{"read":["prop:members","owner"],"write":["owner","prop:keeper"]}}` on a folder that carries
`inherit`, the subject in `keeper` adds and removes people in `members` without any right over the
`$policy` itself.

### Semantics (fail closed)

- **Exact subject match.** A text value names one subject. A list names the subject of each of its text
  elements; any other element names nobody, a list inside the list included, and so does a value that is
  neither text nor a list. No globbing, and no matcher is read out of the value: `group:team` in a list is
  a subject spelled that way and not a group. A list has no length limit of its own; the object's size
  limit bounds it.
- **Missing attribute → no match. Anonymous principal → no match.** (An anonymous caller has no
  subject to compare; the name `anonymous`, alone or in a list, therefore admits no one.)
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

### A verb changes no member list

A verb runs with its caller's authority. Code that somebody else wrote could add a name to a member list
whenever a person who may write that list calls it, and the name would keep its access after the call. So
where the object's own `$policy` names a property with `prop:<name>`, no verb changes that property while
the stored value or the value written is a list: `set`, `set-at`, `set-at-if`, `update-at`, `update-at-if`,
`set-subject`, `set-subject-at`, `remove`, `remove-at` and `remove-at-if` fail with `forbidden`, and the detail
says to change the list with a `PUT`. The rule holds for every caller, the object's owner included, and for a native verb.

- The check follows the authority the write needs, and at the call it comes before `final`. It is judged at the
  call and again under the object's lock when the write is committed, in both executor modes.
- A single name stays writable: a property that holds one name or none may be given one name, which is what
  `set-subject` is for. A verb that its caller lets write such a property can therefore name another person
  in the place of the first. Declare the property `final`, or owner-writable, where that matters.
- A list that only a per-property ACL names is not covered: such an ACL narrows and never admits anybody
  whom the `$policy` does not ([ADR-0112](0112-property-acl-only-narrows.md)).
- An object whose `PUT` an accessor verb serves has no way left to change such a list. Keep the list on a
  folder above it, which governs the object through `inherit` ([ADR-0062](0062-prefix-inherited-object-policy.md)).

### Which attribute map

Always the **concrete bound/target object's instance attrs** — including for the ACL of a
`shared`-scoped property (whose *value* lives on the definition object) and for the foreign-shared
branch of the capability's buffered read. One consequence: `object.get-at` loads the target's
attrs *before* the property-ACL gate; an attrs read error fails closed to `None`.

### Mechanics

`Subject::Prop(String)` with `matches_ctx(principal, owner, attrs)`; the context-free `matches`
delegates with no attrs. Every evaluation site that has the instance map passes it (the data-plane
read and write cores, the `object` capability's buffered read/write checks, `$policy` gates, and the
under-lock racing re-check in `persist_object_data`).

Advertised as feature **`prop-matchers`**; the x-restact `subjectMatcher` pattern gains
`prop:[a-zA-Z][a-zA-Z0-9_-]*`.

## Consequences

- **The documented listing leak closes for free.** `GET /act` (and its `readMask` projection,
  ADR-0038) filters values through `object_get` → `read_object`, which now applies the per-instance
  gate — a projection can no longer surface a value the bare GET would withhold.
- The capability path (C1) keeps parity: `buffered_prop_read`/`write_check` apply the same
  per-instance decision, so a verb cannot be used to bypass the addressee gate.
- A `prop:`-gated property's *ACL input* (`for`) is itself an ordinary property: whoever its own
  write ACL admits (and the object grant allows, ADR-0112) decides whom it names, one person or a list. Declarations
  should make the naming property `final` or owner-writable when re-addressing matters.
- Evaluation stays linear in the matcher list and the member lists it names: every site has the record, or in a
  listing the store's answer about it (ADR-0071 B7); no extra I/O —
  except the one `get-at` shared-branch read noted above.
- Coverage: `policy.rs` unit tests, the capability-path and HTTP end-to-end tests, conformance `ACL/PROP-MATCHER` gated on `prop-matchers`.
