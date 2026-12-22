---
status: accepted
amends: [53, 126]
summary: >-
  A compiled verb writes an object's binary value with set-bytes and set-bytes-at (feature
  object-binary-write). It is a binary PUT by the runs-as-caller principal: object write policy, no
  property ACL, JSON types refused, the data plane's size cap, and the ADR-0152 storage residency
  quota, charged to the row's owner. set-bytes commits with the bound object's writes, set-bytes-at as set-at does.
---
# ADR-0160 — Verb-tier binary write: set-bytes and set-bytes-at

Accepted 2026-11-10 by Chris Byrd; D7 to D9 record his rulings. It records the
behaviour the host ships under the `object-binary-write` token and the Objects draft's "Object Data
Access" and "Binary values" sections. Amends ADR-0053, which lists a
verb's binary write as out of scope, and ADR-0126, which covers only the script tiers' reads. What a
binary write fires is ADR-0157's and is not repeated here. **No `wit/`, x-restact schema or
discovery-shape change beyond the one token.**

Amended by [ADR-0152](0152-residency-storage-quota.md): the storage quota is the per-owner residency cap, charged to the row's `$owner`, and it replaces the per-node meter that D4 and D9 describe.

## Context

ADR-0053 stores a binary object value as a content-addressed blob behind a `$blob` reference and lets
a verb read it (`get-bytes`, `get-bytes-at`, feature `object-binary`). A verb could not write one, so a
verb that produces media, such as a thumbnailer or a renderer, had to hand its output to a client that
then made a `PUT`. The `object` interface now has `set-bytes(content-type, data)` and
`set-bytes-at(path, content-type, data)`. The host has to answer the questions a write raises: whose
authority, which media types, which refusals, when the write commits, and what it costs against a
quota. The decisions below restate the code (`set_bytes_value` in `host/src/wasm_exec.rs`,
`blob_write_gate` and `check_blob_input` in `host/src/wasm_exec/data.rs`) and the tests that pin it
(`host/src/tests/blob_write_tests.rs`).

## Decisions

- **D1 — Authority is a binary `PUT` by the runs-as-caller principal.** For `runs_as=owner` the
  principal is the owner. One decision core, `blob_write_gate`, serves the data-plane `PUT`, the
  embedding API and both verb calls:
  - the governed-creation gate, then the object's effective write policy with first writer owns;
  - never a property ACL, because a binary write carries no property;
  - the connector birth rule, which refuses a binary create under the declared connector prefix, since
    such a write cannot carry a `$policy`.

  `set-bytes-at` falls under the cross-object intersection `set-at` uses: it succeeds only where the
  caller could have made the same `PUT`, so a verb is never a confused deputy. A `set-bytes-at` of the
  verb's own bound object is `set-bytes`. An unbound verb has no object and `set-bytes` answers
  `forbidden`, as `set` does. A policy or owner the host cannot resolve answers `unavailable`, as the
  data plane answers 503, and writes nothing.
- **D2 — The media type is the data plane's, minus JSON.** `check_blob_input` applies the binary `PUT`
  rules: one media type (no comma, no inner whitespace, a slash present), no control character. An
  empty type stores `application/octet-stream`. A JSON type (`application/json`, `text/json`, any
  `+json`) is refused `invalid-input`: a `PUT` with that type is a property merge, so a verb-written
  JSON blob could never be overwritten by a client. A verb writes JSON through `set`.
- **D3 — Refusals, in the order the host makes them.** Each leaves the store untouched and makes no
  blob write.
  - `forbidden` without the `object` grant; `forbidden-side-effect` from a `function`, before anything
    else is checked.
  - `invalid-input` for a NUL in the path, a secrets-mount path (a binary value is never stored there,
    whoever asks) and a bad media type (D2).
  - `forbidden` for a path that does not address an object (empty, or in the reserved `@` namespace) and
    for the reserved delegation paths, at both consistency levels, whether or not a record exists there.
    This is the code the draft gives the first case.
  - `object-too-large` for a value over `RESTACT_MAX_BLOB_BYTES`, or when the object's own size cap
    would be exceeded, or past the foreign-write cap of `atomic-invocation` (D5).
  - `quota` when the storage quota would be exceeded (D4).
  - `forbidden` for a denial. A caller who may not read an existing object gets the answer the same call
    gets with nothing stored there, a creation refusal or `not-found`, so the call is no existence
    oracle.
  - A governed-creation, object-count or ancestor-claim refusal, as for a binary `PUT`.
- **D4 — The storage quota is charged to the frame principal, before the bytes are written.** The check
  and the debit use the principal the frame runs as, so a `runs_as=owner` verb spends the owner's
  allowance and not the caller's. The debit is the byte length, charged once per call, and a value the
  blob store already holds is still charged, as on the data plane. A refusal debits nothing. The debit
  is not returned if the invocation later traps; the trapped write's bytes are reclaimed (ADR-0151)
  but its debit stands.
  - ADR-0152's residency quota replaces this meter on every path, the verb tier included: it charges
    the bytes each object's `$owner` holds, durable and cluster-wide, and deletes the write meter.
    With it, the charge follows the object's `$owner` rather than the frame principal (the two
    differ for a write to an object someone else owns, and an object with no `$owner` is not
    charged), a trapped write holds no bytes, and the per-node residual below goes.
- **D5 — Commit.** The bytes go to the blob store at the call. That is idempotent, and ADR-0151's pins
  keep them until the reference commits or the invocation ends.
  - `set-bytes` stages the reference (`$blob`, `$blob-type`, `$blob-size`) in the bound object's
    overlay. It commits with the verb's other bound-object writes, in one write with any `set`, and is
    discarded if the invocation fails.
  - `set-bytes-at` follows `set-at`. Under the default `conditional` level it commits at the call, as the
    caller's `PUT` would. Under `atomic-invocation` the reference joins the foreign-write buffer, counts
    toward its cap of 32 distinct objects, and commits with the rest of the write set or not at all.
    The gate runs against the invocation's snapshot at the call and again at commit.
  - A later `get-bytes` in the same invocation reads the staged value back, under the read gate.
  - A verb still cannot name a `$blob*` member through `set` or `set-at`; `set-bytes` is the only verb
    path to a reference, and the host derives the reference from the bytes.
- **D6 — The token.** `object-binary-write` is advertised at every consistency level. A component that
  imports the two functions cannot link on a host without them, so the token is separate from
  `object-binary`, as `object-binary` was from `binary-values`. A host that advertises it advertises
  `binary-values`.
- **D7 — Script verbs read binary values and do not write them.** The JavaScript and Python runners
  bind `get-bytes` and `get-bytes-at` (ADR-0126) and not the writes, and the public release ships
  that way; the script-verb contract says so and points at compiled verbs. ADR-0126 bounds a read at
  a quarter of the script heap because the runner copies the value into the heap. A write copies it
  out, and nothing bounds that copy. Restactd#1326 adds the script write after the release,
  with a heap-derived cap like the read's, checked before the copy, and a catchable `memory-limit`.
- **D8 — The SDK wraps both writes.** `restact-sdk`'s `object` module gains `object::set_bytes` and
  `object::set_bytes_at` beside the reads, with the error mapping of its other wrappers, so an SDK
  verb does not reach into `bindings`; an SDK example writes a binary value. The wrappers are
  additive: no WIT change, and the SDK's vendored WIT copy is unchanged.
- **D9 — Process isolation meters through the durable tally.** A worker meters a binary write
  against ADR-0152's durable per-owner tally: the parent hands it the resolved cap as it hands
  `RESTACT_QUOTA_OBJECTS`, and the worker's own store handle enforces the cap against the shared
  tally (the Fs file under its flock, the PostgreSQL table). No worker-protocol addition is needed.
  - On a host without that tally, a worker answers a binary write `unavailable` while
    `RESTACT_QUOTA_STORAGE_BYTES` is set (`worker_storage_unmetered`), since the parent owns the
    per-node meter and nothing carries it to the worker. Nothing is written unmetered. ADR-0152 D6
    removes the refusal.

## Alternatives considered

- **Authorize by property ACLs.** Rejected. A binary value is not a property, and the draft says
  property ACLs do not apply to it. The write policy is what protects a binary `PUT`, so it is what
  protects a verb's.
- **Accept JSON types and store them as blobs.** Rejected for the reason in D2.
- **Let a verb pass a blob hash.** Rejected. The host derives the reference from the bytes, so a verb
  cannot point an object at bytes it did not supply.
- **Hold the bytes in memory and write them at commit.** Rejected. Write-through keeps a large value out
  of the invocation's overlay, and content addressing makes the early write harmless.
- **Skip the storage quota for verbs.** Rejected: a loop of `set-bytes` would be the unmetered storage
  the quota exists to stop, from inside the sandbox.
- **A worker that asks the parent to check and debit the tally.** It would close the isolation gap
  over the channel hooks use, but it adds a worker-protocol message for a meter that ADR-0152
  deletes. The durable tally gives the worker the same answer from its own store handle (D9).
- **Let workers write unmetered under a storage cap.** Rejected: the two backends would differ in
  the unsafe direction.
- **Script writes at the public release, uncapped or with a fixed cap.** Rejected: an
  uncapped write lets a script exhaust its heap copying a value out, and a fixed cap would not
  follow the heap as the read's does (D7).

## Consequences

- A compiled verb can persist the media it produces without a client round trip, under no more authority
  than its caller already has.
- The write is checked twice under `atomic-invocation`, at the call for a fast refusal and at commit
  against the real locks.
- A verb that writes in a loop pays for each call in storage quota, and its fuel and wall time bound the
  loop.
- Tests: `host/src/tests/blob_write_tests.rs` pins the refusal matrix, the authorization table against the
  data plane's, both consistency levels, the debit, the trap reclaim and the advertised token, on both
  backends.
- Docs: the authoring guide, the object-data guide, the HTTP API reference, the features table and the
  WIT reference describe the calls. With D8, the Rust guide and the authoring guide name the SDK
  wrappers instead of the raw binding.

## Channel reach

Verbs only; the data plane is unchanged. Discovery lists the feature token. The `restact mcp` bridge
needs no change: it has no verb-tier write of its own, and the data plane's `put_blob` tool is the
existing binary `PUT`. In `plugins/`, the script-verb contract already says a script verb cannot write
a binary value (D7), and the SDK wrappers (D8) reach the cheat-sheets with the change that adds them.

## Residual risk

- On the per-node meter, a verb's `set-bytes` and `set-bytes-at` under
  `RESTACT_ISOLATION=process` with `RESTACT_QUOTA_STORAGE_BYTES` set answer `unavailable` (D9), while
  in-process the same call charges the quota. The backends differ in the safe direction. Data-plane
  binary `PUT`s run in the parent and are unaffected.
- The meter is per node, so on PostgreSQL the effective cap is the configured value times
  the node count, as ADR-0053 notes for the data plane, and a trapped invocation keeps its debit (D4).
- Script verbs cannot write a binary value (D7, restactd#1326); a script that produces media hands it
  to a compiled verb or a client.

## References

ADR-0023, ADR-0033, ADR-0036, ADR-0046, ADR-0053, ADR-0087, ADR-0126, ADR-0151, ADR-0152,
ADR-0157; the Objects draft's "Object Data Access" and "Binary values" sections;
`wit/object.wit`.
