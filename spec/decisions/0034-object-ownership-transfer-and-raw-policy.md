# ADR-0034 — Object ownership transfer (`$owner`) + raw `$policy` read

- Status: accepted
- Date: 2026-06-07
- Amended: 2026-10-08 — **decision 1 is withdrawn** by [ADR-0111](0111-ownership-is-fixed-admin-reown.md):
  ownership is fixed, so a `$owner` member may only restate the current owner (a no-op) and any
  other value is `403`; only the operator's `POST /admin/reown` reassigns it. Decision 2 (the raw
  `$policy` view) stands. The text below records the decision as it was taken.

## Context

[ADR-0031] gave objects a baseline authorization policy (`$policy`, a client-writable reserved field
gated by the object's `write` policy) and a manage-gated read-back (`GET /v1/<obj>?meta=policy`,
feature `object-policy-read`, returning the **effective** policy + `$owner`). Two gaps remained,
deferred there and in `DEFERRED.md`:

1. **No ownership transfer.** `$owner` is set first-writer-owns and was an immutable, host-managed
   reserved field — the data plane refused to write it. So an object's owner could never hand it off,
   and an auto-created (ADR-0030) or mis-attributed object was stuck with its original owner.
   *Granting* management already worked (an owner widens `$policy.write` to include a `role:`/`sub:`/…
   manager), but transferring the **owner identity** itself — what the `owner` matcher resolves
   against across `$policy`, per-property ACLs, and `DELETE` — had no mechanism.
2. **The policy read-back only exposed the EFFECTIVE policy.** A dimension left unset (defaulted) was
   indistinguishable from one an owner explicitly set to its default value — a manager couldn't tell
   "I never set `write`" from "I set `write:[owner]` on purpose."

## Decision

**1. `$owner` becomes a client-writable reserved field — the second exception after `$policy` —
carrying ownership TRANSFER.** A `PUT /v1/<obj>` body may include `"$owner": "<subject>"`. The value
is a non-empty subject string (validated `400` otherwise). Authority is **owner-only**: the write is
permitted iff the caller is the object's current **effective owner** — the stored `$owner`, or
`"anonymous"` for an unowned object (the default the `owner` matcher already resolves to, so the
anonymous principal is the de-facto owner of an object it created under the open default). A mere
write-**manager** (a subject admitted by `$policy.write`) **cannot** seize ownership — transfer is
strictly tighter than the `$policy`-write gate. This is the conservative default: losing ownership is
the one thing a delegated manager must not be able to force on the owner. A verb cannot transfer
ownership — `object.set-at` rejects all reserved names ([ADR-0033]), so this is a client/data-plane
operation only. The write runs under the target object's lock (atomic with any data in the same PUT;
the data writes are still authorized as the caller).

**2. A raw policy view: `GET /v1/<obj>?meta=policy&raw=1`** returns the **stored** `$policy` —only the
dimensions explicitly set, unset ones empty — instead of the effective (defaults-filled) policy. The
manage-authority gate (the object's `write` policy) is identical for both views; `raw` only changes
the rendering. An absent/unparseable `$policy` yields an all-empty record (everything defaulted).

`$owner` is the existing manager-readable field — `?meta=policy` already echoes `owner`, so reading
ownership back was never the gap; *changing* it was.

## Rationale

- Making `$owner` a writable reserved field mirrors how `$policy` already works (a `$`-field written
  through the data-plane body with its own gate), so the surface is symmetric and minimal — no new
  endpoint, no new verb.
- Gating transfer on the **current owner** (not the `$policy.write` set) keeps the security property
  that a delegated manager — who may legitimately edit data and the policy — still cannot take the
  object. "Grant" (share authority) and "transfer" (hand over ownership) are deliberately different
  privileges: grant is `$policy.write`; transfer is owner-only.
- The unowned→`anonymous` effective-owner rule reuses the exact semantics the `owner` matcher already
  uses, so "who may transfer" matches "who the object treats as its owner" with no new concept.
- `raw=1` reuses the existing read-back endpoint + gate; distinguishing set-vs-default is a rendering
  choice, not a new authorization surface.

## Consequences

- `host/src/wasm_exec/data.rs` (`write_object_props`) gains the owner-only `$owner` transfer gate;
  `data_plane.rs` (`data_plane_op`) lets `$owner` through validation (non-empty subject) alongside
  `$policy`; `object_policy` + the `Executor` trait + `meta_op` gain a `raw` flag, threaded from the
  `?raw=` query param in `main.rs`. `object.set-at` is unaffected (still rejects all reserved names).
- Covered by `http_tests.rs` (`object_ownership_transfer_owner_only`, `object_policy_raw_vs_effective_read`)
  and `accessor-test.sh` on **both** executor backends.
- **Alternative considered, rejected:** gating transfer on `$policy.write` (manage authority) instead
  of owner-only — rejected because it would let a delegated write-manager seize ownership. A
  deployment that *wants* a manager to be able to transfer can model it by making that manager a
  co-owner — but co-ownership / a multi-owner `$owners` list is out of scope here.
- **Transfer is irreversible by the prior owner, and the new subject is not validated to be a real
  principal** — like POSIX `chown`, transferring to a mistyped or never-authenticating subject leaves
  the object unmanageable (no one satisfies the `owner` matcher for `$policy`/ACL/`DELETE`, and
  transfer is owner-only). Under the **anonymous-open default** this is sharper: every caller is
  `anonymous`, which owns every object it creates, so any client can transfer an anonymous-owned
  object away to lock the operator out (a denial-of-control, not a disclosure). This is the standing
  reason to run with auth enabled when exposed (`RESTACT_JWT_SECRET`/trusted header); a future
  co-owner (`$owners`) model could soften the irreversibility.
- Verb (`:verb/policy`) ownership reassignment via the management plane `owner` field is a separate,
  pre-existing mechanism ([ADR-0017]); this ADR concerns OBJECT `$owner` only.

[ADR-0017]: 0017-auth-depth-reference-host.md
[ADR-0031]: 0031-object-policy-inheritance-accessors.md
[ADR-0033]: 0033-object-capability-shape-and-set-at.md
