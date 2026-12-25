---
status: accepted
amends: [13, 23, 33, 38, 61, 71]
summary: >-
  A property value is any JSON value except a top-level null, on the data plane and in the object
  interface (feature typed-values). The WIT carries it as a variant: text for a string, json for
  anything else. ETag and compare-and-swap equality use RFC 8785 canonical form. A stored string
  stays a string on every read path, and filter= and query order stay byte-compatible for strings.
---
# ADR-0136 — Typed property values (restactd #807, #814)

Accepted 2026-11-01, with D1, D4 and D8 ruled on #814 and the direction approved on #807
(restact/restact#36). Not yet implemented.
This ADR amends the following:

- [ADR-0013](0013-consistency-and-transactions.md): the object ETag.
- [ADR-0023](0023-object-data-capability.md) and
  [ADR-0033](0033-object-capability-shape-and-set-at.md): the value type.
- [ADR-0038](0038-object-collection-query.md): `filter=`.
- [ADR-0061](0061-atomic-conditional-writes-and-cas.md): CAS equality.
- [ADR-0071](0071-verb-object-query.md): the query row and its order.

It also fits [ADR-0127](0127-object-property-removal.md) (proposed). There a `null` member removes,
so `null` is never a stored value.

**Standard changes, each needing the maintainer's approval:**

- The `wit/object.wit` diff in D1. It is a breaking change before adoption
  ([ADR-0116](0116-wit-freeze-scope.md) D2/D3) and includes a re-bless of `wit/.contract-baseline`.
- A `typed-values` row in the restact-specs token registry, and the token in the x-restact schema's
  `featureToken` enum.
- The draft text (restact#37).

## Context

Today every user-data member is a UTF-8 string. The draft reserves richer values as "a reserved
increment" (§Native representation) and lets a server refuse a non-string member with `422`. The
reference host refuses one with `400` (`data_plane.rs`, "must be a string value"). Embedders store
JSON in string properties, often under CAS. The WIT package
can still change its `object` signatures once before the freeze (#798). After the freeze, typed
access would be a second API kept beside the string one for good.

## Decision

### D1. WIT carrier: a two-case variant

A string crosses the interface raw. Any other value crosses as JSON text. The `wit/object.wit` diff:

```wit
+    /// A property value (ADR-0136, feature `typed-values`). `text` is a JSON
+    /// string, carried raw. `json` is any other JSON value as JSON text; the
+    /// host emits it in RFC 8785 canonical form. Top-level null is not a value.
+    variant property-value {
+        text(string),
+        json(string),
+    }

-    get: func(name: string) -> option<string>;
+    get: func(name: string) -> option<property-value>;
-    set: func(name: string, value: string) -> result<_, invocation-error>;
+    set: func(name: string, value: property-value) -> result<_, invocation-error>;
-    get-at: func(path: string, name: string) -> option<string>;
+    get-at: func(path: string, name: string) -> option<property-value>;
-    set-at: func(path: string, name: string, value: string) -> result<_, invocation-error>;
+    set-at: func(path: string, name: string, value: property-value) -> result<_, invocation-error>;
-    set-at-if: func(path: string, name: string, value: string,
-                    expected: option<string>) -> result<_, invocation-error>;
+    set-at-if: func(path: string, name: string, value: property-value,
+                    expected: option<property-value>) -> result<_, invocation-error>;

     record query-object {
         path: string,
-        properties: list<tuple<string, string>>,
+        properties: list<tuple<string, property-value>>,
-        order-value: string,
+        order-value: property-value,
     }
```

Three things stay as they are:

- **`query-cursor.order-value` stays `string`.** It carries the sealed page token (ADR-0071
  amendment), not a value.
- **The `query` `predicate` stays `tuple<string, string>`.** It holds a filter literal (D4).
- **`path`, `shape*` and `get-bytes*` are untouched.**

The doc comments on `get` and `query` are rewritten to match D1 and D4.

How each stored value crosses the boundary:

| Stored | Crosses as |
|---|---|
| absent, or read-denied | `none` |
| `""` | `some(text(""))` |
| `"abc"` | `some(text("abc"))` |
| `5`, `true`, `[1]`, `{"a":null}` | `some(json(...))`, in canonical text |
| top-level `null` | never stored |

On a write the host checks the payload:

- **`json(t)`** must be valid JSON and pass D2's number rule, else the call fails with
  `invalid-input`.
- **A `json` payload that parses to a string** is stored as that string, so a string has one stored
  form.
- **`json("null")`** is refused with `invalid-input`.
- **`expected = none`** still means "iff absent".

Nested nulls are ordinary data.

How each guest maps values:

- **JS runner:** a `text` arrives as a string. A `json` arrives as its `JSON.parse` result. A write
  sends a string as `text` and anything else as its `JSON.stringify`. `undefined` and a top-level
  `null` throw `invalid-input`.
- **Python runner:** a `str` maps to `text`. A `dict`, `list`, `int`, `float` or `bool` maps to
  `json`. `None` is refused as a value and means absent as `expected`.
- **SDK:** exposes the variant. `serde_json::Value` conversions sit behind an optional `json`
  feature, because the SDK links no `serde_json` today.

**Alternatives.**

- *JSON text in the existing `string` positions* (#814's recommendation). It lost on ADR-0116 D4: a
  stored script verb keeps its deploy-time runner blob. With unchanged signatures, the old runner
  still links, so an embedder's stored verbs would silently misbehave. They would read `"\"abc\""`
  for `abc`, a legacy `obj.set(k,"123")` would store a number, and `obj.set(k,"abc")` would fail.
  The variant makes that runner fail loudly (`500` trap). This option also escapes every string
  crossing, and strings are nearly all of today's values.
- *A string raw and anything else as JSON text, in `string`* (#815's shim). `"123"` and `123` cross
  identically, so the value is lossy on a read-modify-write.
- *Typed methods added after the freeze.* That leaves two parallel APIs forever.
- *A flattened node list to emulate recursion.* No guest wants it.

**Consequences.**

- Importers of a changed function must be rebuilt.
- Stored script verbs must be rebound or redeployed (D8).
- Raw-bindings authors handle two cases.

### D2. Canonical form: RFC 8785 (JCS), in-tree

The ETag, CAS `expected` equality and the host's emitted `json` text are all defined on the RFC 8785
serialization. The canonicalizer is an in-tree function. `Cargo.lock` has no JCS crate and no
`ryu-js`, only `ryu` 1.0.23 (pulled in by `serde_json`).

- **Keys** are sorted by UTF-16 code units (§3.2.3). The canonicalizer sorts them itself and never
  relies on `serde_json::Map` order. That order is code-point order today, and it would become
  insertion order if feature unification enabled `preserve_order`.
- **Strings** are escaped exactly as `serde_json` does. Its escape table already equals JCS.
- **Numbers** follow §3.2.2.3 (ECMAScript Number-to-String). The canonicalizer takes `ryu`'s
  shortest digits and lays them out by the ECMAScript exponent rules. It is tested against the
  RFC 8785 Appendix B vectors. If that proves fragile, it falls back to the `ryu-js` crate.

**Number rule** (I-JSON, RFC 7493):

- A number must be finite.
- A number whose value is a whole number must lie within ±(2^53−1); every double of magnitude
  ≥ 2^53 is such a number (so `1e21` is refused). Anything else is `invalid-input` (`400` on the data
  plane). Big values are strings.
- A non-integer literal parses to the nearest double.
- The host normalizes on admission: integral doubles fold to integers, and `-0` to `0`.

As a result, stored-value equality is canonical equality, and each stored state has one
serialization.

**ETag:** `"` + `sha256_hex(JCS(readable map))` + `"`. For an all-string object, JCS bytes equal
today's input, `serde_json::to_vec(&BTreeMap<String,String>)`. The one exception is a pair of keys
that order differently by UTF-16 than by code point, which needs a character at or above U+10000
against one in U+E000–U+FFFF. **ETags therefore do not change in practice**, and a client's cached
ETags stay valid.

**Alternatives.**

- *Hash `serde_json` output.* Its key order is feature-dependent and its float text is
  non-standard. A Node second implementation gets JCS almost free from `JSON.stringify` plus a key
  sort.
- *A JCS crate.* None is in the lock. It would add supply-chain surface for about 80 lines, and
  `serde_jcs` is unmaintained.

**Consequences.**

- Big integers must be stored as strings.
- A float's text differs between the ETag input (ECMAScript form) and the body (`serde_json` form).
  Both are deterministic.

### D3. Path syntax: JSON Pointer

A location inside a value is a JSON Pointer (RFC 6901). This ADR names only that syntax for
`object-patch-at` (#812); everything else about #812 stays open.

**Alternative.** JSONPath (RFC 9535) selects node sets, which is wrong for writes.

**Consequence.** #812 is purely additive.

### D4. Typed `filter=` and typed keyset order

**Equality.** One rule covers both `GET /v1?filter=key=value` and the verb `query` predicate, since
they share `query_objects`. The literal stays a string. A caller-readable value matches in two
cases:

- It is a string equal to the literal byte for byte. This is today's rule, unchanged.
- It is a non-string, the literal parses as JSON under D2, and the canonical forms are equal.

So `filter=n=3` matches both `"3"` and `3`. The PostgreSQL pushdown is
`(jsonb_typeof(attrs->k)='string' AND attrs->>k=$raw) OR (jsonb_typeof(attrs->k)<>'string' AND attrs->k=$parsed::jsonb)`.
jsonb equality agrees with canonical equality on normalized values.

**Order.** The sort key is `(rank, within, path)`. `descending` reverses the whole key.

| Rank | Values | Within the rank |
|---|---|---|
| 1 | strings, and absent (sorts as `""`, as today) | bytewise UTF-8 |
| 2 | numbers | numeric |
| 3 | booleans | `false` < `true` |
| 4 / 5 | arrays / objects | none; the path breaks ties |

This is jsonb's type rank. On PostgreSQL it is a `CASE jsonb_typeof(...)` followed by `attrs->>k`
(`text_pattern_ops`), `::numeric` and `::boolean`. Comparing numerics agrees with `f64` order,
because shortest round-trip texts preserve the order of the doubles. An all-string collection pages
exactly as today.

**Cursor.** The sealed plaintext carries the order value's rank byte (1 to 5, the table above) and
its canonical text, under page-token version `0x02`; ADR-0071 A2 keeps the `0x01` layout. A `0x01` token decodes its order value as a string, so pagination already in flight across
the upgrade still resumes. When the order-by property is absent, a row reports `order-value =
text("")`.

**Alternatives.**

- *Parse the literal first* (#814's recommendation). It breaks clients: an embedder filters on
  stored `"true"` and `"1"`.
- *jsonb's native order.* It compares strings by collation, not bytewise as Fs/Mem do and as today's
  order does.
- *Bytewise canonical text for every type.* It sorts `10` before `9`.

**Consequences.**

- No filter matches `"3"` but not `3`. AIP-160 quoting could add that later.
- Containers have no intra-type order.

### D5. Advertisement: the `typed-values` token

The reference host advertises `typed-values` unconditionally once #816 lands, with no environment
variable. Like `object-self-path`, its off-switch is the token's absence.

A host without the token behaves as follows:

- It refuses non-string data-plane members as today.
- It refuses `json(...)` writes with `invalid-input`.
- It only ever returns `text`.

The token serves three consumers. Conformance gates the typed cells on it. An embedder detects
support at its pinned revision from discovery. The roadmap's "every wire change behind a token" rule
holds. The roadmap also treats typed values as core. Both hold, because the core profile can list
the token as required (restact#37), as it promotes `data-plane`.

**Alternative.** An un-tokened baseline. A string-only host would then look non-conformant, and
conformance would have nothing to gate on.

**Consequence.** There is no kill switch, so a bug is fixed forward. Typed values grant no
authority.

### D6. Boundaries kept

- **The property is the authorization unit.** Scope, `final`, `inherit`, the ACL
  ([ADR-0112](0112-property-acl-only-narrows.md)) and `$policy` all apply to the whole value. There
  are no nested ACLs (restact#45).
- **A `PUT` member replaces the whole value.** `{"cfg":{"a":null}}` stores `{"a":null}`. RFC 7396
  recursion stops at the property, and writes inside a value belong to #812.
- **`$` members keep their shapes.** `$policy` is accepted as an object and is stored and returned
  as a JSON string. `$owner` is a string. Other `$` names stay host-managed. A non-string value in
  any `$` member is refused (`400`), as today.
- **Readers fail closed.** `object_policy_from_attrs`, the owner match and provenance treat a stored
  non-string `$` member as unparseable: they deny and report no owner. They never coerce. This gets
  a code-reviewer pass.
- **Caps.** `MAX_OBJECT_BYTES` counts a string's UTF-8 bytes, as today, and any other value's
  canonical bytes. Depth is bounded at 64 levels by the host's single admission point
  (`MAX_VALUE_DEPTH`), leaving room for every store's own wrapping; `unbounded_depth` stays off.

**Threat model.** An attacker who controls a value can store any JSON type within the caps, and
gains nothing from it. Authority is decided per property before the value is examined. Filters and
ETags see only the readable view. `$` members cannot be typed. A verb that meets an unexpected type
is confused within the caller's own authority, which is the same exposure arbitrary string contents
carry today.

**Alternative.** Nested ACLs. Rejected, because they would push policy evaluation into the value
tree.

### D7. Compatibility invariants

A stored string reads as a string on every read path:

- data-plane `GET`;
- `get`, `get-at` and query rows (as `text`);
- MCP resources (`body_to_read_result` relays `GET`);
- OpenAPI: the generated document leaves members untyped (ADR-0054), and only an operator base
  document types them (ADR-0055).

No deployed verb's source has to change. The observable changes:

| # | Change | Verdict |
|---|---|---|
| 1 | Data-plane non-string member: `400` → stored | Acceptable: the feature |
| 2 | JS `obj.set(k, 5)`: throws (rquickjs `String` does not coerce) → stores `5` | Acceptable |
| 3 | Python `obj.set(k, 5)`: silently stores `""` (`as_str` default) → stores `5`. `obj.set(k, None)`: `""` → `invalid-input` | Acceptable: fixes silent data loss |
| 4 | A reader that `JSON.parse`s a property another writer typed now gets an object and throws | Acceptable only under the rule that a property goes typed when all its readers are typed-aware |
| 5 | An edge-case object's ETag changes once (D2) | Acceptable |
| 6 | Stored script verbs: `500` trap until rebound | Acceptable only with D8's mitigation |
| 7 | Compiled object components and the SDK API break | Acceptable: pre-adoption (ADR-0116 D3) |
| 8 | `NativeCtx` (ADR-0052) | Signatures kept, since embedders call `get_at`/`set_at`. A non-string reads as canonical text. Typed siblings are added |
| 9 | Non-string `dataProperty.default`: refused → admitted (the schema already allows one) | Acceptable |

### D8. Sequencing

#815's intermediate state is **not acceptable on main**: a data plane storing typed values behind a
shim that stringifies them at the WIT. That state breaks verbs in three ways:

- A verb reads a stored `5` as `"5"`.
- Its `set-at-if` with `expected "5"` never matches, so a retry loop spins to its limit.
- A read-modify-write turns the number into a string.

An embedder can bump to any main revision. The plan avoids that state:

1. **#815: no WIT change and no observable change.** It swaps the type to `serde_json::Value`, and
   adds D2's canonicalizer and normalization (the ETag is unchanged for strings), D4, and D6's
   fail-closed readers. The data-plane refusal and the string `default` stay, and the token is not
   advertised. No path can then store a non-string, so the shim is the identity. Typed cases are
   unit-tested at store and executor level on Mem, Fs and PostgreSQL.
2. **#517 (rebind script verbs to the current runner) does not gate #816** (it still
   needs a design, so it is not small enough to pull forward). #816's release notes require a
   redeploy of every stored script verb; an embedder's rev bump performs that redeploy.
3. **#816 is one PR under ADR-0116 D3.** It carries the D1 WIT change and removes the shim. It lifts
   the refusal and admits typed defaults. It adds the `NativeCtx` siblings and updates both runners,
   the SDK, examples, conformance, docs and cheat-sheets. It also advertises the token. It brings
   typed black-box cells on both backends (spike-smoke, `cas-test.sh`, `query-test.sh`,
   `py-parity-test.sh`, conformance), and the restact#37 PR merges in step.

Tests come first and pin these cases:

- D7 rows 2 and 3;
- all-string ETag byte-equality;
- the RFC 8785 vectors;
- refusal of `json("null")`;
- the ±2^53 boundary;
- a `0x01` cursor resuming.

**Alternative.** Ship #815 with the data plane open. Rejected, for the reason above.

## Channel reach

- **HTTP API:** typed members, `filter=` and the ETag, all string-compatible.
- **`restact mcp` bridge:** resources relay the `GET` JSON, so no bridge code changes. One typed
  resource cell is added to the m-suites.
- **`plugins/`:** the cheat-sheets that say "values are strings" are updated in #816
  (`make plugins-sync`).

## Residual risk

1. The ECMAScript number layout is subtle, and a bug would split ETag and CAS equality from a
   second implementation. The RFC vectors mitigate this.
2. Whether the locked rmcp 3.5.1 unifies `preserve_order` is unverified (3.2.0 enables only
   schemars' `chrono04`). This is harmless, because the canonicalizer sorts keys itself.
3. Host-side parsing is not fuel-metered. It is bounded by the 1 MiB object cap, a nesting depth of
   128 and the body limits.
4. Mixed-type properties during adoption (D7 row 4) are an application hazard the host cannot see.

## References

- restactd #807, #814, #815, #816, #812, #517, #798; restact/restact#37, #36, #45.
- ADR-0013, 0023, 0033, 0038, 0052, 0054, 0055, 0061, 0071, 0112, 0116, 0127.
- RFC 8785, RFC 6901, RFC 7493, RFC 7396.

## Amendment 2026-11-03: U+0000 (restactd#863, ADR-0140)

D2's normalization also refuses a string or member name holding U+0000 (`400 invalid-input` / verb-tier `invalid-input`), because PostgreSQL cannot store it.

## Amendment 2026-12-08: the raw-value member name (restactd#1982)

D2's normalization, and `strict_json`, also refuse the member name `$serde_json::private::RawValue` at any depth, and a property of that name (`400 invalid-input` / verb-tier `invalid-input`). When serde_json deserializes into a `Value`, it parses the string under that member as JSON and the result replaces the enclosing object, so a stored one would read back changed or unreadable, and a repeat or U+0000 inside the string would skip every check here. The validator that refuses repeated member names refuses the name too, so every body that rule covers (`POST /mcp` included) refuses it before authorization. The same refusal covers a verb's declared schema (now strictly parsed) and a property default, the other stored `Value`s, and a restore or checkpoint verification refuses a store holding one wherever it sits in a file.

## Amendment 2026-12-08: a ceiling on the values and objects in one JSON document

D6's size bounds (the 1 MiB object cap, 1024 properties, a nesting depth of 128) do not bound the number of values. Every JSON document the host parses (a request body, a verb's `json` property value, a stored object) now holds at most 1,048,576 values (every scalar, array and object counts one) and at most 65,536 non-empty objects. A document over either is refused `400 invalid-input` on the data plane and the management routes, and a verb's `set`, `set-at` and `set-at-if` get `invalid-input`; the refusal names the limit. `strict_json` counts both while it parses and while it validates, so the check costs no second pass.

The numbers: the value ceiling is twice the 524,288 values a 1 MiB array of single-digit numbers holds, the most a flat array can reach under the byte cap, with a 2x margin. The object ceiling allows 16 bytes of a 1 MiB document per non-empty object, which a realistic array of records stays well under. They are constants, not configuration.

Properties are checked one at a time as they arrive, so a merged object can pass each check and still hold more than the ceiling in total. The object-size check that enforces the 1 MiB and 1024-property caps therefore counts the values and non-empty objects across every property the merged object would hold, and a write that would exceed either is refused `413` like the existing caps. The object's own property map counts as one value and, when it holds any property, one non-empty object, so a stored object stays within the ceiling as a document: a read that parses it never meets one it would refuse, and a body read back and written again is admitted.

The `/mcp` facet's parse charge is in ADR-0165's amendment of the same date.

## Amendment 2026-12-23: a limit on the parsed size of an object and of a verb's declarations (restactd#2360)

Accepted by Christopher Byrd.

The byte cap and the count ceilings do not bound what a document takes in memory once parsed, which depends on how its values are shaped. One object now also has a limit of 24 MiB parsed, over its merged properties. The host computes an estimate of the parsed size in the same walk that counts values, and every write path that runs the object-size check refuses a write whose result is over it: `413` `object-too-large`. The count ceilings are reported first and stay. A stored object already over the limit stays readable, refuses a write that leaves it over and accepts one that brings it under. A seed over it refuses boot.

The estimate is not a measurement. The allocator can keep the buffers an array outgrows while it is parsed, so a process can hold more than the estimate.

The `413` is the check at the write. A verb's write is checked again at commit, and one that is over only then, because another write grew the object, follows the rule for policy discards at commit: it is not stored, the host logs it, and the call answers as it would without it (under atomic invocation the whole set is discarded). This is how the 1 MiB cap already behaves. A removal that a verb holds until commit is likewise checked only there. A `remove-bytes-at` that writes another object at the call is not checked, as it only makes the object smaller. A binary `PUT` and a `set-bytes-at` are checked at the write like any other, with the reference they add and before their bytes are stored.

One verb's declarations (the `dataProperties` array of `PUT …/props`) have a limit of 2 MiB parsed by the same estimate: `400` `invalid-input`, and the old declarations stay. A stored set over it still loads. Readers of a declaration share one copy of it, and a `default` is copied only where it is returned. Both limits are constants, not configuration.
