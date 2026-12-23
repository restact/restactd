---
status: accepted
amends: [30, 46, 127, 156, 157, 158, 199]
summary: >-
  A verb may delete an object (delete/delete-at, feature object-delete) and remove its binary value
  (remove-bytes/remove-bytes-at, object-binary-write), authorized and observed as a data-plane DELETE or binary write by the
  runs-as principal, through the same delete body. Under strict binding a delete that would cascade to a verb is refused 409
  object-binding.
---
# ADR-0208 — A verb deletes an object and removes its binary value (restactd#2234)

**Status.** Accepted 2026-12-20 by Nathan Byrd, with his rulings on the open questions recorded below · **Date:** 2026-12-19 · **Feature token:**
- `object-delete` (new): `delete`, `delete-at`;
- `object-binary-write` (existing): `remove-bytes`, `remove-bytes-at`.

**Driven by:** restact/restact#341 (merged Objects, Events and registry text), restactd#2234. **Amends:** ADR-0030,
ADR-0046, ADR-0127, ADR-0156, ADR-0157, ADR-0158, ADR-0199. **Relates to:** ADR-0023, ADR-0035, ADR-0039, ADR-0087, ADR-0116,
ADR-0143, ADR-0147, ADR-0151, ADR-0152, ADR-0159, ADR-0161, ADR-0162, ADR-0187.

`wit/` gains four functions in `interface object`. This is additive under ADR-0116 and was approved by Nathan Byrd on
2026-12-19. The x-restact `featureToken` enum gains `object-delete`, approved by Nathan Byrd on 2026-12-20.

Amended by [ADR-0217](0217-an-object-delete-does-not-remove-an-elevated-verb.md): `object-binding` answers `409`, not `422`.

## Context

A verb could set, remove and write binary values through the `object` capability (ADR-0023, ADR-0127, #227). It could
not delete an object or remove a binary value.
- A verb that manages records (archive, expire, move) had to hand the delete back to its client.
- An HTTP-shaped verb (ADR-0161) could not answer a `DELETE`-shaped request by deleting.
- A binary value, once written, could only be overwritten, never removed, except by deleting the object over the data
  plane.

restact/restact#341 specifies both, with three demands:
- authority and answers exactly those of the data plane;
- a verb never removes a verb;
- reads in the same invocation see the deletion.

ADR-0199 D6 anticipated this: "A verb-side delete must call the same body."

## Decisions

- **D1. Surface and tokens.**
  - `delete()` and `delete-at(path)` (actions only) are advertised as `object-delete`, unconditionally and at every
    consistency level.
  - `remove-bytes()` and `remove-bytes-at(path)` ride the existing `object-binary-write`.
  - A host without `object-delete` refuses a component that imports either delete function at upload: 403
    `disallowed-import`, from the link check, as for every unsupported import.
  - The reference host has no off-switch, as for `object-remove` (ruled 2026-12-20).
  - `NativeCtx` gains the four methods (ADR-0052), and both script runners and `restact-sdk` expose them; the script tiers get `remove-bytes`
    although `set-bytes` is exempt for them (ruled 2026-12-20).
- **D2. One delete body.**
  - The data-plane `DELETE`, the secrets mount delete and every verb delete run `object_delete_locked`.
  - Its `cascade: bool` becomes a mode:
    - `None`: the data plane under `implicit`, and every verb under `implicit`;
    - `Cascade`: the data plane under a coupled mode, unchanged;
    - `RefuseIfAnchored`: every verb under `strict`.
  - Existence, the effective `delete` list, credential bounds, the non-reader rule, ADR-0199's anchor authority and
    governing-anchor refusal, the `onDelete` boundary, the tombstone and the store delete are therefore one
    implementation.
  - The runs-as principal is the frame's (the caller, or the owner under `runs_as=owner`).
- **D3. A verb never removes a verb.**
  - Under `strict`, the delete is refused `object-binding` (`409`, ADR-0217), and nothing is deleted, when the set a data-plane
    `DELETE` would cascade to is non-empty. That set is the stored definitions anchored at the object:
    `registry::anchored_at(store.deployments_anchored_under(p), p)`, read under the object lock.
  - This holds whatever the caller's authority over those verbs. Natives never count, as they never cascade.
  - The detail is fixed and names no verb.
  - Under `implicit`, the data plane does not cascade, and the verb delete leaves verbs as the data plane does.
  - The `CODES` row of `object-binding` is `409`, as the Objects draft says, so a verb that propagates the refusal
    answers `409` (amended 2026-12-22, ADR-0217).
- **D4. Check order.** Each step answers as the data plane's equivalent:
  1. the `object` grant (`forbidden`), then function purity (`forbidden-side-effect`);
  2. for `delete-at`: the path cap, then addressability (`forbidden` for empty, `@`, or a secrets-mount path, ruled 2026-12-20);
  3. the invocation write scope (ADR-0187);
  4. a path this frame already deleted (`not-found`);
  5. under the object lock: existence (`not-found`); delete authority and anchor authority (`forbidden`, or
     `not-found` for a non-reader); **the strict refusal (`object-binding`)**; the governing-anchor refusal
     (`governing-anchor`, last per ADR-0199 D3);
  6. the `onDelete` boundary (fail-closed, `unavailable`), the tombstone, the delete.

  The strict refusal reaches only a principal who may delete the object, and `governing-anchor` only one the strict
  rule also admits.
- **D5. Commit timing.**
  - `delete()` is buffered with the bound object's writes. It is decided at the call against the invocation's view,
    so the verb can handle a refusal, and decided again at commit under the object lock. A commit-time refusal fails
    the invocation, and none of the frame's bound or shared writes commit (ruled 2026-12-20). Only the bound
    object's own, non-shared members are closed by the delete; the verb's `shared` members stay writable.
  - `delete-at` commits at the call at the `conditional` level, as `set-at` does. A trap afterwards does not restore
    the object. `delete-at` of the bound object is `delete()`.
  - At `atomic-invocation`, and in every HTTP frame (ADR-0161 D9), both join the write set and commit all-or-nothing
    with it. The store batch (ADR-0184) gains delete operations on Mem, Fs and PostgreSQL. `onDelete` boundaries and
    tombstones are recorded before the batch; hooks fire after it (ruled 2026-12-20: the delete joins the write set; the alternative, refusal with
    `unsupported-consistency` in atomic frames, was not taken).
  - A discarded atomic write set that held a delete answers `409 conflict` (nothing commits, the object remains, no
    `onDelete` fires), where a put-only discarded set keeps ADR-0046's silent discard (ruled 2026-12-20).
- **D6. Reads after a delete.**
  - After the frame's own delete of a path, `get`, `get-at`, `get-bytes` and `get-bytes-at` answer as for a free
    path.
  - `shape`, `shape-at` and `query` read committed state, as the draft says.
  - A composed child does not see its parent's buffered delete, as with any buffered write.
- **D7. Writes after a delete.** A path the frame deleted stays closed to writes for the rest of the frame:
  - `set`, `set-at`, `set-at-if`, `set-subject(-at)` and `set-bytes(-at)` answer `conflict` (409);
  - `remove`, `remove-at`, `remove-bytes(-at)` and a second delete answer `not-found`.

  A pending create that the frame deletes is cancelled: nothing is stored, and no event fires. The rule is the same at
  both levels and on both backends (ruled 2026-12-20).
- **D8. `remove-bytes`.**
  - Authorized and refused as `set-bytes` (`blob_write_gate`). `not-found` where no object is stored, and then also
    for a non-reader.
  - It tombstones `$blob`, `$blob-type` and `$blob-size` together. `$owner`, `$policy` and the properties stay.
  - Where no binary value is stored it succeeds and **writes nothing**: no provenance stamp, no ETag change, no event.
  - It commits as `set-bytes`/`set-bytes-at` do, joining the atomic write set as a put.
  - The stores' existing before/after blob deltas release the blob reference and the `storage_cap` charge (ADR-0151,
    ADR-0152). Per ADR-0152 D3, a blob staged by `set-bytes` earlier in the frame stays pinned in the tree's
    in-flight ledger until the tree ends, and a delete or `remove-bytes` of a blob the tree itself committed puts its
    length back into that ledger; only the path's credit is released.
  - ADR-0127's reserved-tombstone refusal exempts exactly the three blob keys tombstoned together.
- **D9. Hooks and events, with or without `targeted-invalidation`.**
  - A committed verb delete fires the `onDelete` hook (registrant authority, best-effort, `RESTACT_LIFECYCLE_HOOKS`)
    and publishes the `onDelete` event with its pre-delete read set (ADR-0159), as the data plane does. That includes
    the restact#983 boundary before removal, ADR-0143's replay bound, ADR-0156's deletion mark and ADR-0158's tombstone
    for a marked policy.
  - This holds whether or not `targeted-invalidation` is advertised. The Objects draft's `delete` text requires it
    unconditionally. The Events draft's auto-publish rule, which names `delete`/`delete-at` for a
    `targeted-invalidation` server, adds nothing here. This host withholds `targeted-invalidation` under process
    isolation and still publishes.
  - An effective `remove-bytes` publishes `onChange` and fires its hook, as ADR-0157 does for a binary write (ruled 2026-12-20; one switch, `remove_bytes_announces`).
  - A refused delete, a trapped invocation, a cancelled pending create and a no-op removal fire and publish nothing.
- **D10. Both backends.**
  - The executor carries the resolved binding mode, defaulting to `strict` so a missing setting can only refuse more.
    The isolation parent hands it to every worker, which refuses to start without it.
  - In a worker, the captured `onDelete` carries its encoded pre-delete read set. The parent accepts an unmarked
    `onDelete` from a worker and decodes the set fail-closed (`deny_all`).
  - A tombstone written in a worker is a `pending` mark (ADR-0158 D11) that the parent replaces.
  - The host's own worker `onDelete` is never dropped (ADR-0143 D2): withheld, over budget or with a bad read set, it
    is recorded with a deny-all read set and one gap. A gap on a deleted topic reaches only principals the delete's
    read set admits (extends ADR-0159 D4 to the gap). The worker's own post-delete `onCreate` is kept (refines
    ADR-0156 D8). A run's own `pending` mark still withholds its events, so children-then-anchor under isolation
    tells readers with a gap, not live events.
  - `RESTACT_OBJECT_BINDING` reaches a worker as its resolved value, and a worker without a valid one refuses to
    start.
- **D11. Native verbs.** `object-binding` joins `HOST_TRACKED_CODES`, so a native verb cannot forge it.
- **D12. An anonymous runs-as caller** is decided by policy alone, as `remove-at` (ruled 2026-12-20).

## Amendments

- **ADR-0030.** Under `strict`, an object to which a definition is anchored cannot be deleted by a verb. Only a
  data-plane `DELETE`, which cascades, removes it. The cascade is unchanged.
- **ADR-0046.** The atomic write set holds deletes as well as puts. A discarded set that held a delete answers `409
  conflict`; a put-only set stays silent (2026-12-20).
- **ADR-0156.** D8: the worker's own post-delete `onCreate` is kept.
- **ADR-0127.** The reserved-tombstone refusal exempts the three blob keys tombstoned together by `remove-bytes`.
- **ADR-0157.** A binary-value removal publishes `onChange` like a binary write.
- **ADR-0158.** D11's pending marks cover a tombstone written in a worker, and the host's own worker `onDelete` is
  never dropped: it is recorded with a deny-all read set and one gap when withheld.
- **ADR-0199.** D6's "No verb capability deletes an object today" no longer holds. The verb delete calls the same
  body, so D1-D4 apply to it unchanged, and the governing-anchor check counts creates pending in the same atomic
  frame. A discarded set holding a delete answers 409.
- **ADR-0152.** No change of rule: a verb delete or `remove-bytes` follows D3 (D8 above).

## Alternatives considered

- **A verb delete cascades as the data plane does under `strict`.** Rejected by the draft: a verb would remove verbs,
  including another principal's when the caller owns the object.
- **The strict refusal only when the caller lacks authority over the anchored verbs.** Rejected: it lets a verb
  change the deployed set through the data interface, and the draft refuses "whether or not the principal could have
  removed that verb".
- **A separate verb-side delete implementation.** Rejected: two bodies drift. ADR-0199 D6 asks for one.
- **Refusing delete in atomic and HTTP frames (ATOMIC-2).**
  - Cheaper: no store change, and the `unsupported-consistency` row of the core draft covers it.
  - Rejected (2026-12-20), because an HTTP verb, the natural handler of a `DELETE`, could never delete, and an
    `atomic-invocation` host would advertise a feature it refuses in practice.
- **Re-creating the object on a write after a delete in the same frame.**
  - Consistent with a data-plane `DELETE` followed by a `PUT`.
  - Deferred (2026-12-20): every commit path would carry an `onDelete`, an `onCreate` and the creation rules for one key.
  - Lifting the `conflict` later is additive. Tracked by no issue yet; the ruling is that no re-creation is offered.
- **Checking a delete only at commit.** Rejected: the guest could not see or handle a refusal, and the draft gives
  `delete` the data plane's answers.
- **A synchronous "publish boundary" frame from the worker.**
  - It would restore restact#983's boundary-before-delete under isolation.
  - Rejected for now: it is a new frame type (ADR-0180). See Residual risk.
- **Treating `remove-bytes` on an object without a binary value as `not-found`.** Rejected by the draft: it
  succeeds and changes nothing.
- **An operator off-switch for `object-delete`.** Not added, following `object-remove` (ruled 2026-12-20). It would cost an env
  variable, a `check_imports` gate, a call-time refusal and a worker hand-over.

## Consequences

- A verb can delete records and clear binary values with exactly the authority its runs-as principal has on the data
  plane. Clients and hooks observe the same `onDelete`/`onChange` either way.
- Under `strict`, a verb cannot delete the object it is bound to by an exact or anchored definition. It can delete
  records reached through a pattern, e.g. `notes/42` under `notes/{id}:archive`.
- A verb cannot delete and re-create an object in one invocation.
- `object-binding` answers `409` (amended 2026-12-22, ADR-0217).
- The atomic batch gains deletes on every store, a store-trait change carried by every wrapper.
- `wit/` changed, so the wasm-runner calibration is folded once by the coordinator on an integration branch;
  `check-calibration-inputs` stays red on this change until then.

## Channel reach

- **HTTP API.**
  - A new discovery token.
  - Verb invocations can delete and clear binary values.
  - `object-binding` 409 can reach a client from a verb.
  - Data-plane behaviour is unchanged.
- **`restact mcp` bridge.**
  - No code change. Tools come from discovery and invoke verbs, and the 409 reaches an agent as a tool error with the
    problem body.
  - `RESTACT_MCP_FOREIGN_ACTIONS=read-only` already sends another principal's actions with `Restact-Write-Scope:
    none`, which refuses the four functions.
  - The bridge's JS authoring guide lists the new methods.
- **`plugins/`.** The SDK, script-contract, data-plane, discovery and embed-host cheat-sheets.

## Residual risk

- **Boundary after delete under isolation.**
  - In a worker, the `onDelete` boundary reaches the bus when the parent republishes, after the store delete. A
    worker killed in between loses the live event.
  - Replay stays safe through the pending tombstone and ADR-0143's `onCreate` bound, but a live subscriber can miss
    the `onDelete`.
  - Worker-made property writes already carry the same class of loss.
  - Tracked in restactd#2293 (https://github.com/restact/restactd/issues/2293), with the other isolation residuals: an unreported `pending` tombstone withholds a subtree until the next authorization change (or a restart on the default bus).
- **A worker's reply has one size limit.** It has room for `RESTACT_EVENT_TOTAL_MAX_BYTES` of lifecycle events beside
  the run's other output. Where the whole reply would still pass the limit, the worker keeps every `onDelete` boundary
  first and fills in read sets and bodies in capture order. A boundary that lost its read set signals a gap that reaches
  nobody, as a missing set does (D10), and an `onCreate` or `onChange` that does not fit is dropped. A run whose bare
  boundaries alone do not fit still fails after its deletes.
- **A run's own pending marks withhold its own `onDelete` events** (ADR-0158 D11): children-then-anchor under isolation tells readers with a gap, not live events. An exemption is offered in restactd#2294 (https://github.com/restact/restactd/issues/2294).
- **Native commits and the ADR-0152 ledger.** The native commit path settles no in-flight ledger entry: restactd#2291 (https://github.com/restact/restactd/issues/2291).
- **Test gap.** No test covers the ADR-0152 put-back after a bound delete committed and a later shared merge failed: restactd#2295 (https://github.com/restact/restactd/issues/2295).
- **ABI goldens.** The cargo-component goldens drift on WASI clock imports; `obj-remove-probe`'s was trimmed by hand: restactd#2292 (https://github.com/restact/restactd/issues/2292).
- **A compromised worker** can forge a read set or an `onDelete`. It already holds full store access, so this grants
  nothing new. The parent decodes fail-closed.
- **Commit-time refusal of a buffered `delete()`** reports an error for an invocation whose code returned success. Its foreign `set-at` writes at the `conditional` level stay committed, as today.
- **Creation race below a deleted anchor** (restactd#2262) is closed for the verb delete as for the data plane: it
  takes the anchor's exclusive lock, which a newly governing write holds (ADR-0209).

## References

- restact/restact#341: `draft-byrd-restact-objects-00` §Object Data Access, "What a read sees", §Refusing a caller
  who may not read, the error table; `draft-byrd-restact-events-00` auto-publish; `registries/feature-tokens.md`.
- restactd#2234.
- ADR-0030, ADR-0046, ADR-0127, ADR-0157, ADR-0158, ADR-0199 (amended); ADR-0023, ADR-0116, ADR-0147, ADR-0161,
  ADR-0187 (related).
- restactd#2262.
