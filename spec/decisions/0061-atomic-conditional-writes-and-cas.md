# ADR-0061 — Atomic conditional writes (`If-Match`) + a verb-tier per-property compare-and-swap

- Status: accepted
- Date: 2026-07-20
- **Amended 2026-07-28 — the retry snippet below was wrong, and wrong in the silent direction.**
  It tested `e.code !== "precondition-failed"`, but **neither scripting tier exposes a `.code`
  property on a thrown host error.** Both runners encode the structured code *inside the message*,
  SOH-delimited (`examples/js-runner/src/lib.rs`'s `HOST_ERR_TAG`; `examples/py-runner/src/lib.rs`
  mirrors it exactly). `e.code` is therefore always `undefined`, `undefined !== "precondition-failed"`
  is always true, and the loop **rethrows on the very first contention instead of retrying** — a
  lost-update-free pattern that silently never retries. Nothing caught it because the failure only
  appears under real contention: this repo's own `scripts/cas-test.sh` carried the same bug in its
  fixture, and it was found in 2026-07-28's ADR-0072 work only when a concurrency leg was added and
  went red *in-process* for the wrong reason. The snippet below is corrected in place (rather than
  left standing with a note) so nobody copies the broken form; see the new "Distinguishing host
  errors" section in [`docs/authoring-verbs.md`](../../docs/authoring-verbs.md) for the contract.
- **Amended 2026-08-07 — downstream field note on the synchronous-commit divergence (observation
  only; this ADR's contract is unchanged).** The "not rolled back if the invocation later traps"
  clause interacts with [ADR-0046](0046-atomic-invocation-consistency.md)'s foreign-write
  buffering: under `atomic-invocation`, the create-then-CAS-append pattern — this ADR's own
  motivating example — durably commits the *reference* (the CAS'd membership list) before its
  still-buffered *referent* (the created child), so a trap or crash in the window manufactures a
  dangling membership id on Fs/Mem, a failure class `conditional` mode cannot produce for the same
  shape. Downstream evidence, repro pointers, and a suggested (partial) commit-order hardening are
  recorded in ADR-0046's Amendment (2026-08-07).
- **Amended 2026-08-08 — the `atomic-invocation` interaction is now ruled, normatively
  (resolving the 2026-08-07 field note).** The "always commits synchronously … even under the
  `atomic-invocation` level" clause of decision 3 is narrowed: under `atomic-invocation` a host
  MUST refuse `set-at-if` (guest-visible code `unsupported-consistency`) and MUST NOT advertise
  `object-cas`, rather than commit a CAS reference ahead of its buffered referent. At every
  level where the method is admitted — including `conditional`, the reference host's default —
  this ADR's contract is unchanged, verbatim. Ruling of record: ADR-0046's Amendment
  (2026-08-08); re-admission path (the write-intent journal) recorded there.

## Context

Every collection in a REST/ACT application built on the string-only attribute model
([ADR-0033](0033-object-data-access-set-at-shape.md): attrs are `BTreeMap<String, String>`) is a
JSON-array-encoded-in-a-string: an app registry's `prefixes`/`names`, a habit tracker's indexes, a
page's block order. Mutating one is a read-modify-write — `getAt` the string, `JSON.parse`, splice,
`JSON.stringify`, `setAt` — and that read→write span is unprotected. Two concurrent writers
interleave and one update is silently lost. The downstream driver (tabularasa's M6) makes this
routine: block-order lists edited on every insert/move, multiple users mutating the same lists, row
and tree collections stacking on the same pattern. Its exit criterion is explicit: *the lost-update
demo fails before this change and passes after it.*

What the host already had (a read-only investigation, 2026-07-20):

1. **The JSON object plane already computes ETags and honors `If-Match`.** `data_plane.rs` computes a
   weak ETag over the sha256 of the object's canonical *caller-readable* representation
   (`object_etag`), serves it on `GET` (with `If-None-Match`/304), and honors `If-Match` (including
   `*`) on object `PUT` and `DELETE`, failing `412 precondition-failed`.
2. **But the precondition was deliberately best-effort.** The check ran in the HTTP handler, BEFORE
   `object_put`/`object_delete` took the object's write lock — a code comment said so, and the spec's
   consistency section ([draft §Consistency](../draft-byrd-restact-protocol-00.md)) says normatively
   that at the `conditional` level *"two concurrent writers MAY both pass `If-Match` and the later
   write wins … a guaranteed atomic CAS … requires the transactional level."*
3. **The verb tier had no conditional write at all.** The `object` capability was
   `get`/`getAt`/`set`/`setAt`/`shape`/`shapeAt`/`getBytes` — no compare-and-swap. Each individual
   `set-at` is atomic under the target's per-key lock, but the read→modify→write *span* across `getAt`
   and `setAt` is where the update is lost, and tabularasa's writers are verbs — an HTTP-only fix
   would not reach the racing code.
4. **The locking machinery to fix this already existed.** The host has per-object write locks (a
   striped in-process array, [ADR-0053](0053-data-plane-enablers-query-negotiation-binary.md); a
   `pg_advisory_lock` on PostgreSQL, [ADR-0050](0050-postgres-active-active-backend.md)), and
   `object_delete` already ran its whole gate+mutate inside `with_locks`. Making `If-Match` atomic is
   a relocation of an existing check into an existing critical section, not new machinery.

This ADR is the accepted "option (b)" of the tabularasa-side upstream proposal: guaranteed
conditional writes plus a verb-tier binding, chosen over "option (a)" (a native list value type with
per-element ops) because it is a fraction of the delta, is additive on every surface (no frozen-WIT
break, no store migration, no representation change), is general (it covers map-shaped schema docs
and counters, not just lists), and directly satisfies the exit criterion. Option (a) remains the
better *end state* and is left for a future measurement-driven decision.

## Decision

Three small, additive deltas.

### 1. Make `If-Match` atomic with the write (feature `atomic-conditional`)

The `If-Match` evaluation moves from the HTTP handler (`data_plane.rs`) INTO the executor's write
path, evaluated against the freshly-reloaded committed state under the object's existing per-key
lock:

- `Executor::object_put` and `object_delete` gain an `if_match: Option<&str>` parameter. The
  `WasmtimeExecutor` impls thread it into the lock: `write_object_props_pre` evaluates the
  precondition inside `with_locks` before `check_object_write`, and `object_delete` evaluates it
  inside its own `with_locks` before the existence/policy gate (an `If-Match` on an absent object is
  still a `412`, preserving the prior 412-over-404 ordering).
- The precondition is a small `WritePrecondition` enum with two arms — `IfMatch(String)` (the ETag is
  computed over the caller-readable representation via `read_object_from_attrs`, so the meaning is
  byte-identical to the old handler check, just under the lock) and `Cas { name, expected }` (below).
  Its ancestor reads (ETag inheritance) are lock-free `get_attrs` snapshots — the same discipline
  value inheritance already uses — so the deadlock-safety rule (never a nested lock,
  [ADR-0023](0023-object-data-access.md)) holds.
- A new `InvokeError::PreconditionFailed(String)` maps to `412 precondition-failed` (an existing code
  in the error vocabulary and the `restact_status` table — no new plumbing).

Result: two concurrent conditional `PUT`s with the same ETag resolve to exactly one `204` and one
`412`, on all three backends and under `RESTACT_ISOLATION=process` (the data plane runs in the
parent, so the parent's per-key lock — or the Pg advisory lock — serializes the compare+write). The
reference host now always locks, so the guarantee is unconditional and advertised as the discovery
feature token **`atomic-conditional`**.

### 2. Advertise the guarantee as a feature token, not a level change (spec)

The `conditional` level's best-effort wording stays (other implementations remain conformant). A
server that provides the guarantee advertises `atomic-conditional`; the consistency section is
amended with one clause ("…requires the transactional level, *unless the server advertises
`atomic-conditional`*"). This is ADR-0013's advertise-don't-mandate philosophy and follows the
paired-token precedent (`binary-values`/`object-binary`).

### 3. A per-property compare-and-swap for verbs (feature `object-cas`)

One additive WIT function on the `object` interface (additive-method precedent:
[ADR-0033](0033-object-data-access-set-at-shape.md)'s `set-at`/`shape`, ADR-0053's `get-bytes`):

```wit
set-at-if: func(path: string, name: string, value: string,
                expected: option<string>) -> result<_, invocation-error>;
```

Semantics: write property `name` on the object at `path` to `value` iff its current committed value
(exactly what `get-at` returns for this runs-as-caller) equals `expected` — `none` meaning "iff the
property is absent" (create-if-absent). The compare + write are one atomic step under the target's
write lock (`ExecCtx::object_set_at_if` → `write_object_props_pre` with a `Cas` precondition), so two
racing CAS writers can never both succeed; the loser gets `precondition-failed`, its retry signal.

Design decisions (all revisable):

- **Value-compare, not version tokens.** The verb compares against the exact string it read — no new
  version/ETag concept crosses the WIT boundary, and the comparison is property-granular (writers
  touching *different* properties of one object never conflict, unlike the whole-object HTTP ETag).
  ABA is benign for this use (identical bytes ⇒ applying the mutation is equally valid).
- **Always a synchronous commit,** even for the verb's OWN bound object and even under the
  `atomic-invocation` level. Unlike `set-at` (which reroutes a bound-object write to the buffered
  `set`, and buffers foreign writes under `atomic-invocation`), `set-at-if` never buffers — a CAS
  against *committed* state is meaningless if buffered. It is therefore an explicit external effect
  that is **not** part of the invocation's atomic write set and is **not** rolled back if the
  invocation later traps. This one divergence is documented on the WIT method.
- **Bound-object `set` is unchanged** — no `set-if`. The buffered path keeps its semantics.
- **Same authorization core as `set-at`** (the cross-object write-policy intersection, the target
  property's write ACL + `final`, the object `$policy.write`, first-writer-owns, per-object size
  caps) — it never writes what the caller could not. Reserved `@`/`$` names and `shared`-scoped
  properties are rejected exactly as `set-at`.

A separate token **`object-cas`** (not folded into `atomic-conditional`) because a component
importing `set-at-if` cannot link on an older host — the `object-binary` precedent.

### Scripting / SDK surface

- **js-runner** (`obj.setAtIf(path, name, value, expected)`): required, shipped. `expected` binds as
  `Option<String>` (NOT rquickjs `Opt`) so a caller-passed `null`/`undefined` — what a `getAt` of an
  absent property yields in the retry loop — maps to `none`; `Opt` only elides a *missing* trailing
  arg and rejects an explicit `undefined`.
- **Rust guest SDK** (`object::set_at_if`): shipped, matching the additive-method convention
  (`get_bytes`/`set_at` are SDK wrappers).
- **Python (monty) runner**: **deliberately lagged in this PR**, matching the repo's own precedent —
  `get_bytes` (ADR-0053) went to the js-runner + SDK but not the py-runner. The py-runner obj bridge
  can add `set_at_if` in a later increment with no protocol change.

The verb-side retry pattern (to be captured in the pattern library downstream):

```js
// A host error carries its structured code INSIDE the message, SOH-delimited:
//   "\u0001restact-host-error\u0001<code>\u0001<message>"   (\u0001 = SOH, 0x01)
// There is no `e.code` property on either scripting tier — see the 2026-07-28
// amendment above, and "Distinguishing host errors" in docs/authoring-verbs.md.
function hostCode(e) {
  const m = String((e && e.message) || "");
  return m.startsWith("\u0001restact-host-error\u0001") ? m.split("\u0001")[2] : null;
}

for (let i = 0; i < 5; i++) {
  const prev = obj.getAt(path, key);                       // committed snapshot
  const list = JSON.parse(prev ?? "[]");
  list.push(newId);
  try { obj.setAtIf(path, key, JSON.stringify(list), prev); return; }
  catch (e) {
    if (hostCode(e) !== "precondition-failed") throw e;    // rethrow the ORIGINAL
    /* else: another writer won the race — re-read and retry */
  }
}
throw new Error("setAtIf: contention did not clear in 5 attempts");
```

Two things that bite here. **Rethrow the original `e`**, never a replacement: both runners inspect
only the *final propagating* exception, so wrapping it in a new error downgrades a structured code
(`forbidden` → 403) to a generic `script-error` (deliberate — review H1 — so a swallowed host error
cannot leak its detail). And **bound the loop**: exhausting the attempts must throw, or the verb
returns as if it had committed.

## Consequences

- **Additive everywhere.** Unconditional `PUT`s behave exactly as before; existing verbs/components
  link and behave unchanged (the new WIT function is opt-in by import; the js-runner globals are a
  superset); the `conditional` level's meaning is unchanged for servers that omit the tokens. The WIT
  world `world.wit` is byte-unchanged (the addition is on the separately-gated `object` interface).
- **Honest costs.** Verbs still parse/serialize JSON strings (this fixes correctness, not the O(size)
  rewrite cost); retry loops add tail latency under real contention (bounded at workspace scale); and
  every collection-mutating verb must be *rewritten to use the pattern* — a verb that still calls
  plain `setAt` still races. The discipline is convention, guarded by code review + the pattern
  library, not enforcement.
- **Tabularasa-side landing** requires a pinned-rev bump **plus** the vendored js-runner resync (the
  js-runner changed, so `js_runner.wasm` + its sha256 must be rebuilt — a real resync, not a no-op).

## Alternatives considered

- **A native list value type with per-element ops (proposal option (a)).** The cleaner end state
  (collections stop being encoded strings; element ops are inherently lost-update-free), but a
  multi-week change across three store backends + the process-isolation wire format + the data-plane
  representation + a family of additive WIT methods + both scripting tiers, and it still doesn't cover
  non-list RMW (map-shaped schema docs, counters). Deferred to a future measurement-driven decision,
  not rejected as an end state.
- **An `expected-etag` CAS variant** (compare a per-property ETag instead of the value): strictly more
  machinery for less granularity than value-compare. Rejected.
- **A level bump instead of a feature token**: would make existing `conditional`-only servers
  non-conformant. Rejected in favor of advertise-don't-mandate.

## Testing

- Host unit tests (`wasm_exec/data.rs`): atomic `If-Match` match/stale/`*`; `set-at-if` CAS match,
  mismatch, create-if-absent, conflict, reserved-name rejection; and two threaded concurrency tests —
  N writers × M appends via the CAS retry loop and via the `If-Match` retry loop — asserting zero
  lost updates.
- Black-box `scripts/cas-test.sh` (both backends, folded into `make suites`): discovery advertises
  both tokens (level string still `conditional`); data-plane atomic `If-Match` (match/stale/`*` +
  conditional `DELETE`); **two writers racing one ETag resolve to exactly one `204` + one `412`**; and
  the js `obj.setAtIf` (create-if-absent, matching swap, stale → `412`, conflict, and a retry-loop
  appender that never loses an element).
- Conformance `OPT/ATOMICCOND-01/02` (gated on `atomic-conditional`): the discoverable single-request
  guarantees.
