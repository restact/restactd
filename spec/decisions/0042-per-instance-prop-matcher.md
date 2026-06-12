# ADR-0042 — Per-instance `prop:<name>` subject matcher

- Status: accepted
- Date: 2026-06-11

## Context

The canonical matcher vocabulary (`public`/`owner`/`sub:`/`role:`/`group:`/`scope:`/`claim:`,
ADR-0007/ADR-0032) resolves every matcher against the *principal* and a single static *owner*. No
matcher could name a subject **per concrete object**, so "this letter is readable only by its
addressee" was inexpressible as a declared ACL: the MOO demo's mailbox had to gate letters in an
accessor verb (`:get` shadowing the bare GET), and documented a residual where a `read_mask`
projection on the `GET /v1` LISTING could still surface raw property values to other authenticated
users. The demo's HOST-REQUESTS.md asked for "declared property ACLs that resolve a matcher per
concrete object (e.g. `read: [prop:for]`)".

## Decision

Add one matcher: **`prop:<name>`** — admits a principal whose **subject equals the exact value** of
THIS concrete object's stored `<name>` attribute.

```json
[{"name":"body","acl":{"read":["prop:for","owner"],"write":["public"]}}]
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

`Subject::Prop(String)` + `matches_ctx(principal, owner, attrs: Option<&BTreeMap>)`, with the old
`matches` delegating as `attrs: None`. `PropAcl`/`ObjectPolicy` gain `_ctx` variants; the old
methods delegate `None` so untouched call sites stay behaviorally identical. Every evaluation site
that has the instance map passes it: `read_object` (per-prop filter + inheritance loop + the
`$policy.read` gate), `write_object_props` (declared ACL + undeclared `$policy.write` gate),
`object_get_at`, `buffered_prop_read`/`buffered_prop_write_check`, `prop_read`/`prop_write_check`,
`object_read_allowed`, `object_delete`'s `$policy.delete`, `object_policy`'s manage gate, and the
under-lock racing re-check in `persist_object_data` (MOD-A3).

Advertised as feature **`prop-matchers`**; the x-restact `subjectMatcher` pattern gains
`prop:[a-zA-Z][a-zA-Z0-9_-]*`.

## Consequences

- **The documented listing leak closes for free.** `GET /v1` (and its `read_mask` projection,
  ADR-0038) filters values through `object_get` → `read_object`, which now applies the per-instance
  gate — a projection can no longer surface a value the bare GET would withhold. Covered by a
  regression assertion.
- The capability path (C1) keeps parity: `buffered_prop_read`/`write_check` apply the same
  per-instance decision, so a verb cannot be used to bypass the addressee gate.
- A `prop:`-gated property's *ACL input* (`for`) is itself an ordinary property: whoever its own
  write ACL admits can re-address the letter. Declarations should make the naming property
  `final` or owner-writable when re-addressing matters (the mailbox case: `write:["public"]` on
  `for` is the demo's choice — the sender addresses the letter once at creation; combine with
  `final:true` to freeze it).
- Evaluation stays O(list length): the attrs map is already loaded at every site; no extra I/O —
  except the one `get-at` shared-branch read noted above.
- Coverage: `policy.rs` unit tests (parse/round-trip/fail-closed/exact-match),
  `buffered_read_honors_prop_matcher` (capability path), `prop_matcher_per_instance_acl`
  (in-crate HTTP end-to-end: per-instance resolution, listing-leak regression, verb-policy 400,
  `$policy` gating), conformance `ACL/PROP-MATCHER` gated on `prop-matchers`, and the discovery
  token in `spike-smoke.sh`.
