---
status: accepted
amends: [53, 61, 71, 136]
summary: >-
  An object's ETag also covers its own stored $owner and $policy, so If-Match detects a concurrent
  policy write, policy removal or owner reassignment, on JSON and binary objects. The tag is an HMAC
  keyed from the store's host key and bound to the object path, so a reader learns only that they
  changed. ?meta=policy carries no tag. Every tag changes once. No feature token or WIT change.
---
# ADR-0148 — The object ETag covers its own `$owner` and `$policy` (restactd#252)

**Status.** Accepted 2026-11-07 (proposed 2026-11-05). The direction is a maintainer ruling (Nathan Byrd, 2026-11-05, on
restactd#252): the object ETag also covers the object's own stored `$policy` and `$owner`; there is
no per-creation or incarnation id, so the delete-then-identical-recreate window stays open (a
follow-up issue); the draft's ETag definition may change. The construction (D2), the binary coverage
(D5) and the `?meta=policy` answer (D7) were accepted by Nathan Byrd on 2026-11-07: the keyed HMAC bound to the path, binary
coverage including `$blob-type`, and no tag on `?meta=policy`. **Origin.**
restactd#252. **Feature token:** none (D8). **No
`wit/`, x-restact schema or registry change.**

**What this ADR amends**

- [ADR-0136](0136-typed-property-values.md) D2, the "ETag" line (`sha256_hex(JCS(readable map))`)
  and its claim that cached tags stay valid, and the threat-model sentence "ETags see only the
  readable view": the tag's input gains `$owner` and `$policy`, and what a reader can learn from it
  is the readable view plus one bit (D9).
- [ADR-0061](0061-atomic-conditional-writes-and-cas.md), amendment bullet "The ETag is the current
  representation's": the tag covers the representation plus `$owner` and `$policy`, and a binary
  value's tag is no longer its content hash.
- [ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md) §3: a binary value is served
  with an opaque tag, not a content-hash tag.
- [ADR-0071](0071-verb-object-query.md) A4: the store's page-token key also seeds the object-tag
  key (D2).

**Standard changes**, each needing a maintainer's approval on the stackumi/restact PR: the draft
text under "Standard text". The ruling covers the direction; the wording, the non-disclosure MUST
and the binary sentence are new.

## Context

`object_etag(&Attrs)` (`host/src/data_plane.rs`) is the quoted sha256 of the RFC 8785 form of the
caller-readable member map. That map never holds `$owner` or `$policy` (ADR-0023, ADR-0031; draft
§Native representation). So a `PUT` that only sets `$policy`, a `"$policy": null` removal
(`put-null-removes`, ADR-0127) and an operator reassignment of `$owner` (ADR-0111 D3, ADR-0131)
leave every caller's tag unchanged, and `If-Match` cannot see them. A policy editor that reads
`?meta=policy`, edits and writes back (stackumi's `objectPolicyEditor.ts`; the bridge's `get_policy`
then `put_object`) silently overwrites a concurrent manager's change.

Where a tag is made or compared today: the JSON `GET` (`data_plane.rs`, from the readable map), the
binary `GET` (sha256 of the bytes), the write preconditions (`current_etag` and
`check_http_preconditions` in `wasm_exec/data.rs`, used by `PUT`, `DELETE`, the blob `PUT` and the
secrets mount), and the budget ledger's internal `WritePrecondition::IfMatch` (`check_precondition`),
whose tags `budget.rs` computes as `object_etag(read_object(..))` at six sites. Out of scope: the
verb tier's `set-at-if` (a property compare-and-swap that refuses `$` names), the output tags of
functions and `get`/`list` accessors, the `:verb/*` facet tags (ADR-0108), and the listing (no
per-item tags). The process-isolation worker never serves the data plane (the parent does); the
budget ledger runs in whichever process calls it, so every executor must compute the same tag.

Four facts shape the design:

1. Every object created since ADR-0111 stores `$owner` (an anonymous writer stores `"anonymous"`).
   Covering `$owner` therefore changes nearly every tag, whatever the construction.
2. `?meta=policy` is gated on manage authority and answers not-found otherwise, so that a
   non-manager learns nothing about the policy. A reader knows its own readable map exactly, so a
   plain hash over that map plus `$owner` and `$policy` would let it confirm guesses offline: hash
   each candidate owner or policy and compare. That is an oracle on the gated data.
3. The provenance facet (`?meta=provenance`, ADR-0109 D10, advertised unconditionally here) is
   gated by the object's own `read` and already tells every reader when any write happened,
   `$policy` and `$owner` writes included, and who created the object.
4. The store already holds one 32-byte host key, shared by every node of a deployment (ADR-0071 A4:
   in process for Mem, `page-token.key` for Fs, the `host_keys` row for PostgreSQL), which the
   server creates at boot and the isolation worker loads. Every executor builds its key through
   `PageTokenKey::from_bytes`.

## Decisions

- **D1 — The tag basis.** The tag is computed over a basis map: for a JSON value, the
  caller-readable member map exactly as today (per-property ACLs, inherited values, the
  `$create_time`/`$update_time` carve-out); for a binary value, that same readable map plus
  `"$blob": <stored sha>` and `"$blob-type": <stored type>` (a JSON `PUT` onto a binary object
  merges members beside the blob, so the binary tag covers them too; amended 2026-11-07 on review,
  Nathan Byrd). To either, the object's own stored `$owner` and `$policy` are added
  under their own names, each only when stored, as their stored JSON values. Reserved names never
  appear in a readable map (stored ones are skipped and declarations cannot carry them), so the
  additions cannot collide with a member.
- **D2 — Opaque, keyed and bound to the path.** The tag is `"` + lowercase hex of
  `HMAC-SHA256(k_tag, be32(len(path)) ‖ path ‖ JCS(basis))` + `"`, where `path` is the concrete
  object path the store keys and `k_tag = HMAC-SHA256(k_host, "restact object-etag v1")`, `k_host`
  being the store's host key (fact 4). `PageTokenKey::from_bytes` derives `k_tag` beside the AEAD
  key, so the server, the isolation worker and every test executor hold it with no new plumbing,
  and all PostgreSQL nodes compute the same tag. The key stops offline guessing (fact 2); the path
  stops comparing two objects' tags to learn that their owners or policies are equal. The tag keeps
  its format (quoted, 64 hex digits).
- **D3 — The object's own policy only.** A governing anchor's policy (ADR-0062) is not in a
  descendant's basis: an anchor's `$policy` write changes the anchor's tag, not its descendants'.
  An `If-Match` on a descendant guards that descendant's stored state only. Writing a descendant's
  own `$policy` under an anchor is the anchor owner's manage act; that owner guards the anchor with
  the anchor's own tag, and no one request can guard both.
- **D4 — Stored values, verbatim.** The tag hashes the stored `$policy` and `$owner` values as
  stored; it does not parse or normalize them. The data plane already stores `$policy` as the
  serialization of a validated `ObjectPolicyRecord`, so two policies written through it differ only
  by token order within a dimension. Equivalent spellings may give different tags, which costs at
  most a spurious `412`; different stored values never share a tag. An identical rewrite leaves the
  tag unchanged.
- **D5 — Binary values are covered.** A `$policy` write on a binary object (avatars, attachments)
  races the same way. The binary basis is D1's, so the binary tag is no longer the content hash.
  It also covers `$blob-type`, so the same bytes stored under another content type get another tag
  (RFC 9110 §8.8.1 names a Content-Type change as a reason for a strong validator to change, since
  caches holding the old type should be invalidated); that member costs nothing and can be dropped
  if the maintainer prefers the narrow change. Because the basis also holds the readable members, a
  member write on a binary object changes its tag too, closing a lost update that the content-hash
  tag had (and that a budget `state` holding `$blob` would otherwise hit). No in-repo client derives a tag from bytes. A secrets-mount slot keeps the JSON basis and
  keeps refusing `If-Match` (ADR-0061).
- **D6 — One computation, one snapshot.** `ExecCtx` computes every object tag. `current_etag(path,
  principal, stored)` stays the single entry point (`None` when nothing is stored or the caller may
  not read; the binary basis when `$blob` is stored off the secrets mount; else the readable map).
  `object_get_repr` returns the tag inside `ObjectRepr::Json` and `ObjectRepr::Binary`, computed
  from the attributes it loaded, so the body and the tag of one `GET` describe the same state (a
  second read for the tag could pair a body with a later tag). The budget ledger's
  `WritePrecondition::IfMatch` compares against `current_etag`, with `*` holding exactly when that
  is `Some`, as today; `budget.rs` reads through a new `read_object_tagged(path, principal)` that
  returns the readable map and its tag from one `get_attrs`. `data_plane::object_etag(&Attrs)` is
  deleted: a function of the readable map alone cannot produce the tag, and deleting it makes the
  compiler list every caller. A naive change that kept it would make every budget `reserve` miss
  its own `If-Match` and spin to `busy`.
- **D7 — `?meta=policy` carries no tag.** The effective view can change without the object's tag
  changing (an anchor's policy, the defaults), so the object's tag is not a validator for that
  response. A manager closes the race in three requests: `GET /v1/<obj>` and keep its `ETag`; then
  `GET /v1/<obj>?meta=policy` (or `&raw=1`); then `PUT` the new `$policy` (or `"$policy": null`)
  with `If-Match: <ETag>`, and on `412` start again. The order matters: a tag read after the policy
  could describe a later policy than the one edited.
- **D8 — No feature token.** Nothing new is requested or returned; the meaning of an existing
  validator is corrected, before outside adoption, by a change to the draft's `conditional`
  definition. Clients pin a host version. The conformance checks gate on the existing
  `conditional-requests` and `object-policy` tokens.
- **D9 — Disclosure.** A caller who may read an object but not its policy now sees its tag change
  when the owner or policy changes, though not to what. On this host that bit is already disclosed
  by provenance (fact 3) to the same callers, under the same gate. The owner's value is already
  disclosed there too (`created.subject`, unless reassigned); the tag discloses nothing about it.
  The tag still says nothing about members the caller cannot read.
- **D10 — Every tag changes once.** Fact 1 makes this unavoidable for anything covering `$owner`;
  D2 extends it to every tag. A cached validator misses once (`200` instead of `304`), and an
  `If-Match` taken before the upgrade gets `412` once.
- **D11 — No incarnation id** (the ruling). An object deleted and recreated by the same owner with
  the same members and policy has the same tag, so a client's old tag still matches.

## Threat model

An attacker who controls a **request** learns, for an object it may read, whether its owner or
policy changed (D9) and nothing about their values: it cannot compute a tag without `k_tag`, and
tags of different paths never compare. Authority is decided before any precondition (ADR-0061), so
a caller who may not write still gets `403` (or the not-found answer of a non-reader), never a
`412` that would show whether the tag matched. An attacker who controls an **object value** cannot
make one state's tag equal another's: members cannot take reserved names, the binary basis holds
the stored sha rather than the bytes, and a collision of the keyed MAC is negligible. An attacker
who controls a **verb** cannot write `$owner` or `$policy` (the object capability refuses `$`
names) and never sees an object tag (no WIT surface carries one). The tag gates nothing: it only
makes a write fail. `k_host` lives in the store, readable by whoever can already read every policy
there; the isolation worker already loads it. No invariant in `CLAUDE.md` is weakened. ADR-0136's
"ETags see only the readable view" is narrowed on purpose, to the readable view plus the D9 bit.

## Standard text

Against stackumi/restact `main` (f045aff).

1. **`draft-byrd-restact-protocol-00.md` §Consistency, the `conditional` bullet.** Replace

   > concurrency: a representation carries an `ETag` ({{RFC9110}}, Section 8.8.3; a strong tag over
   > the RFC 8785 canonical form {{RFC8785}} of the caller-readable member map), a data-plane write
   > (`PUT`, `PATCH` or `DELETE`) MAY carry `If-Match` / `If-None-Match`, and a precondition failure
   > results in `412`. A

   with

   > concurrency: a representation carries an `ETag` ({{RFC9110}}, Section 8.8.3), a data-plane
   > write (`PUT`, `PATCH` or `DELETE`) MAY carry `If-Match` / `If-None-Match`, and a precondition
   > failure results in `412`. An object's entity tag is a strong tag computed over the RFC 8785
   > canonical form {{RFC8785}} of the caller-readable member map (for a binary value, also over its
   > content and content type) together with the object's own stored `$owner` and `$policy`
   > ({{representations}}), so it changes when any of them changes, including on a write that sets
   > or removes only `$policy` and on an operator reassignment of `$owner` ({{ownership}}). It does
   > not cover a policy that governs the object without being stored on it ({{extensions}}, E6).
   > Because `$owner` and `$policy` are not part of the representation, the tag MUST NOT disclose
   > anything about either beyond whether it changed: a caller MUST NOT be able to confirm a guessed
   > owner or policy from a tag, or learn by comparing two objects' tags whether theirs are equal.
   > (Informative: the reference host uses a keyed MAC bound to the object's path.) A

2. **Same draft, §Native representation**, after "(they are authorization metadata, read back only
   through the gated channel above)." insert

   > They are nonetheless covered by the object's entity tag ({{consistency-txn}}), so a conditional
   > write detects a concurrent change to either. The read-back carries no entity tag: a manager
   > that replaces `$policy` conditionally reads the object, and its `ETag`, before the read-back,
   > and sends that tag in `If-Match`. A tag read after the read-back could already describe a later
   > policy than the one being edited.

3. **Same draft, §Security Considerations**, a bullet after "Existence of unreadable objects":

   > * **Entity tags and authorization metadata.** An object's entity tag covers its `$owner` and
   >   `$policy` ({{consistency-txn}}). A caller who may read the object but not its policy therefore
   >   learns when its owner or policy changes, though not what changed; the provenance facet of
   >   {{RESTACT-DELEGATION}}, where advertised, already tells such a caller when any write happened.
   >   A tag computed as an unkeyed hash of those members would let that caller confirm a guessed
   >   owner or policy offline, which {{consistency-txn}} rules out.

4. **`draft-byrd-restact-objects-00.md` §Prefix-inherited object policy**, at the end of the
   paragraph that ends "including an `inherit` marker if present).":

   > An object's entity tag covers only its own stored `$policy` (the "Consistency" section of
   > {{RESTACT}}): changing a governing anchor's policy changes the anchor's tag and not the tags of
   > the descendants it governs, so a client that rewrites a descendant's policy from its inherited
   > view cannot make that write conditional on the anchor's.

No registry row changes: `conditional-requests` and `binary-values` already say only "an entity tag".

## Alternatives considered

- **A plain hash of the basis.** Simplest, and keeps today's tag for an object with neither
  member. Lost: fact 2's offline oracle on the manage-gated policy and on the owner, for every
  reader; and fact 1 means the kept tags would be almost none.
- **Cover `$owner`/`$policy` only for a caller with manage authority.** No key and no D9 bit.
  Lost: the tag's input then depends on an authorization decision at every `GET` and precondition
  (another policy evaluation and span on the read path, which the ADR-0100 span-tree tests pin),
  and the anchor owner may write a descendant's `$policy` without passing its `write` (ADR-0062 Q3),
  so the predicate must also run the manage-tightening rule. A drift between the read-time and
  write-time predicates would silently drop coverage.
- **A revision nonce stamped on every `$owner`/`$policy` write.** No key and no oracle. Lost: every
  path that writes those members (the data plane, both reown doors through each store's
  `put_attrs_owner_move`, the secrets-mount birth policy) must stamp it, a missed path silently reopens the bug, and it
  is the stored-id machinery the ruling declined.
- **Fold `$provenance` into the basis.** Readers can already read it, so no key. Lost: its `at` has
  one-second resolution, so a policy write in the same second, by the same subject as the last
  write, leaves the tag unchanged, which is the race itself; objects written before provenance
  have none.
- **The effective policy, anchors included.** Lost on the ruling, on cost (an ancestor walk and a
  fault branch in every tag) and on blast radius (one anchor write would invalidate the cached tags
  of a whole subtree).
- **Normalize the policy before hashing.** Lost: it needs a fallback for a stored value that does
  not parse, and buys only the avoidance of a spurious `412` after a token reordering.
- **Keep the binary tag as the content hash.** Lost: it leaves the bug open on binary objects.
- **Return the object's `ETag` on `?meta=policy`, or an `objectETag` body member.** The header is
  not a validator for the effective view (D7), and a shared cache revalidating `?meta=policy` with
  it would be misled; the body member is a new response member and draft change to save one
  request.
- **A separate stored key for tags** (a second `host_keys` row and key file). Cleaner key
  separation. Lost on size: a new `Store` method in three backends and the worker's load path.
  Revisit if the page-token key ever rotates on a schedule.
- **A feature token.** A permanent token for a pre-adoption correction; clients pin instead.

## Consequences

- Every object tag changes once at upgrade (D10). stackumi's cached tags (`client/src/facetHttp.ts`)
  miss once.
- A member writer's `If-Match` now also fails when a manager changed the policy, or the operator
  reassigned the owner, since it was read: a spurious `412` for that writer, who re-reads and retries.
- A binary tag is not the content hash: the same bytes at two paths, or under two content types,
  have different tags.
- Deleting or replacing the store's host key changes every tag once (and voids page tokens, as
  before). A Fs checkpoint restored without `page-token.key` does the same.
- Cost: one HMAC-SHA256 per tag instead of one SHA-256, and no extra store read.
- Parity: the tag is a pure function of one `get_attrs` snapshot and the store's key, so Mem, Fs
  and PostgreSQL agree, the PostgreSQL nodes agree with each other, and both executor backends agree
  (the data plane runs in the parent under isolation; the worker derives the same key).

## Channel reach

- **HTTP API:** the change itself. Responses keep their shape.
- **`restact mcp` bridge:** no code change. `get_object`'s `_meta.etag` is the new tag and
  `put_object`'s `if_match` now guards a `$policy` write; `cli/docs/mcp/README.md` gains the D7
  order for `get_object`, `get_policy` and `put_object`.
- **`plugins/`:** the `restact-data-plane` cheat-sheets drop "the binary ETag is the content hash"
  and gain the D7 order.
- **stackumi:** `objectPolicyEditor.ts` adopts the D7 order after the restact pin bump (a
  downstream issue).

## Residual risk

- **The recreate window (D11).** Tracked by a follow-up issue.
- **Anchor-governed edits (D3).** No single request can be conditional on an anchor's policy.
- **Write-only managers.** A manager who may write the object but not read it has no tag (a tag
  list needs a representation the caller can read, ADR-0061), so only `If-Match: *` is open to it.
  Unchanged here.
- **The D9 bit** is new information for readers on a host that does not offer provenance.
- **ABA.** A policy changed and changed back between a client's read and its write leaves the old
  tag valid, as for members today.
- **Key reuse.** `k_tag` is derived from the key the page-token AEAD uses directly; the two
  primitives never see each other's outputs. Anyone holding `k_host` can confirm guesses again, and
  that party can already read the store.

## Testing

Tests come first and fail on today's host for the stated reason. Cargo cells run over
`grants_tests::backends()` (Mem, Fs, and PostgreSQL when `RESTACT_DATABASE_URL` is set) with the
HS256 helpers: alice owns, bob reads (`$policy.read` public, not a manager). Black-box suites run
their in-process and `RESTACT_ISOLATION=process` legs.

Cargo (`host/src/`):

1. **Policy write changes the tag.** alice `PUT {"a":"1"}`, `GET` → T0. `PUT {"$policy":
   {"read":["public"],"write":["owner"],"delete":["owner"]}}`. `GET`: the body is byte-identical,
   the tag T1 ≠ T0.
2. **A stale tag is refused and nothing is written.** With T0 after cell 1: `PUT {"a":"2"}`
   `If-Match: T0` → `412`, `a` still `"1"`; `PUT` a different `$policy` with T0 → `412` and
   `?meta=policy&raw=1` still shows cell 1's policy; `DELETE` with T0 → `412`, the object remains.
   Each then succeeds with the current tag.
3. **Removal.** `PUT {"$policy": null}` changes the tag; the same removal with the pre-removal tag
   → `412` and the policy remains.
4. **Identical rewrite.** Re-`PUT` cell 1's exact `$policy` (no member): the tag is unchanged.
5. **Owner reassignment** (`admin_reown_tests.rs`). Reassign a public-read object from alice to
   carol through `POST /admin/reown`: bob's tag changes; the new owner's `PUT` with the pre-move tag
   → `412`, then succeeds with a fresh tag.
6. **The D9 bit, pinned.** In cell 1, bob's tag changes while bob's body does not, and bob's
   `?meta=policy` stays `404`.
7. **Non-disclosure.** (a) The served tag equals neither `"` + sha256(JCS(readable)) + `"` nor the
   same over readable ∪ {`$owner`, `$policy`}. (b) Two paths with identical members, owner and
   policy have different tags. (c) Two executors built over one store (`server_key`, then
   `worker_key`) serve the same tag for the same state; on PostgreSQL, two connections do.
8. **Own policy only** (inheritance on, as the existing `data.rs` anchor tests seed it). An anchor's
   `$policy` write changes the anchor's tag and not a governed descendant's.
9. **Binary.** alice `PUT`s bytes as `image/png`: the tag is not `"` + sha256(bytes) + `"`; a `304`
   repeats it. A JSON `PUT {"$policy":…}` on that object changes the tag (if the host refuses that
   write, report it: the cell then uses reassignment, as in cell 5). A binary `PUT` and a `DELETE`
   with the pre-policy tag → `412`; with the current tag they succeed. The same bytes as
   `image/jpeg` change the tag.
10. **GET and write agree.** For a JSON and a binary object that store `$owner` and `$policy`, the
    tag `GET` serves satisfies `If-Match` on `PUT` and `DELETE`, and refuses `If-None-Match` on
    `PUT` with `412`.
11. **Budget.** A budget whose `state` object stores a `$policy`: `reserve` commits (it does not
    end `busy`). The contention test (`budget.rs`, about line 2525) takes the attributes and the tag
    from one snapshot and still loses no update.
12. **Existing `data.rs` tests.** `etag_of` (about line 5512) and
    `if_match_retry_loop_has_no_lost_updates_under_contention` take the map and the tag from one
    snapshot; add a variant where `ctr/1` stores a `$policy`.
13. **Rewritten pins.** `typed_values_tests::etag_of_all_string_maps_is_unchanged` asserts the
    canonical bytes (`canonical_json_map(typed(m)) == serde_json::to_vec(m)`), not the tag; the
    typed-versus-string and UTF-16-order tests assert on the canonical bytes, or on the tag under a
    fixed test key. `http_tests::issue_816_etag_is_over_the_canonical_map` asserts that two writes
    which normalize to the same canonical map at one path (`{"n":5.0}`, then `{"n":5}`) keep one
    tag, and keeps its hand-written JCS check on `canonical_json_map`. Each rewrite cites this ADR.
14. **Secrets mount.** A slot `GET`'s tag is not the blob hash; `If-Match` on the slot's `PUT` and
    `DELETE` is still `400`; `If-None-Match: *` is still `412` when the slot exists.

Black-box:

15. `scripts/cas-test.sh`: cells 1 and 2 over curl, and the D7 sequence (`GET` object, `GET
    ?meta=policy&raw=1`, `PUT $policy` with `If-Match`) answering `204`.
16. `scripts/remove-test.sh`: cell 3.
17. `scripts/binary-test.sh`: cell 9. Rewrite the check near line 293, which compares two paths'
    tags, to compare one path's tag after a verb write and after a `PUT` of the same bytes and
    type; rewrite the check near line 409 to drop the exact `sha256('{}')` and keep "not the
    content hash".
18. `scripts/persistence-test.sh`: a JSON and a binary object keep their tags across a restart over
    the same data directory.
19. `scripts/postgres-test.sh`: nodes A and B serve one tag for one object and caller; B commits a
    `PUT` with A's tag; after a `$policy` write on A, B's tag changes and A's old tag is `412` on B.
20. `cli/scripts/mcp/m7-data-tools.sh`: `get_object`'s etag, then `put_object {"$policy":…}`, then
    a member `put_object` with the old etag as `if_match` → a tool error carrying the `412`.

Conformance (`conformance/src/main.rs`, run by `scripts/conformance-test.sh` on both backends; each
check deletes what it creates):

21. `OPT/ETAG-POLICY-01`, gated on `conditional-requests` and `object-policy`: cells 1 and 2's
    member leg.
22. `OPT/ETAG-POLICY-02`, also gated on `object-policy-read`: a stale-tag `$policy` write → `412`
    with `?meta=policy&raw=1` unchanged; the current tag succeeds.
23. `OPT/ETAG-POLICY-03`, also gated on `put-null-removes`: cell 3.
24. `OPT/ETAG-POLICY-BIN`, gated on `conditional-requests`, `binary-values` and `object-policy`: a
    `$policy` write on a binary object changes the tag its `GET` serves.

## Implementation plan

1. **Approval** (orchestrator): the maintainer accepts this ADR, including D2, D5 and D7, and the
   Standard text for a stackumi/restact PR.
2. **Tests** (test-engineer): cells 1-14 and 21-24. Done when each fails for the stated reason.
3. **Black-box tests** (test-engineer): cells 15-20.
4. **Host** (host-engineer): `page_token.rs` (derive `k_tag` in `from_bytes`; a tag method);
   `wasm_exec/data.rs` (basis, `current_etag`, `check_precondition`, `object_get_repr`,
   `read_object_tagged`); `executors.rs` (`ObjectRepr` carries the tag); `data_plane.rs` (delete
   `object_etag`, `if_match_satisfied` over a tag, `GET` uses the returned tag, doc comments);
   `budget.rs` (six reads). Done when cells 1-24 pass unweakened under `cargo clippy -p restactd
   --lib --bins --tests -- -D warnings`, the postgres clippy leg, `cargo test -p restactd`, the
   suites above, `./scripts/conformance-test.sh` and `./scripts/spike-smoke.sh`.
5. **Review** (code-reviewer): D1-D7, both backends, every store, test quality.
6. **Docs** (docs-keeper, same PR): `docs/http-api.md` (the object-data paragraph that says the tag
   is over the readable map, the binary-values section, §Conditional requests, the `?meta=policy`
   paragraph), `docs/building-applications.md`, the `restact-data-plane` skill's `SKILL.md` and
   `references/objects.md`, `cli/docs/mcp/README.md`; then `make plugins-sync`, the re-bless,
   `make plugins-check` and `make adr-check`.
7. **Spec PR** (orchestrator): the Standard text on stackumi/restact.
8. **Issues** (orchestrator): the recreate window (restactd) and the editor change (stackumi).

## References

restactd#252. ADR-0023, ADR-0031, ADR-0053, ADR-0061, ADR-0062, ADR-0071,
ADR-0100, ADR-0108, ADR-0109, ADR-0111, ADR-0127, ADR-0131, ADR-0136. Code in `host/src/`:
`data_plane.rs` (`object_etag`, `if_match_satisfied`, the `GET` branches, `meta_op`),
`wasm_exec/data.rs` (`read_object_from_attrs_held`, `object_get_repr`, `check_precondition`,
`current_etag`, `check_http_preconditions`), `executors.rs` (`ObjectRepr`), `page_token.rs`
(`PageTokenKey::from_bytes`, `server_key`, `worker_key`), `budget.rs`, `reown.rs`
(`move_object_owner`), `provenance.rs`.
