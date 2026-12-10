---
status: accepted
amends: [62]
summary: >-
  With RESTACT_GOVERNED_CREATION=1 (requires policy inheritance; boot refuses otherwise; feature
  governed-creation), a write that creates an object is admitted only under a governing anchor or
  when the creating write carries its own explicit $policy; otherwise 403. Existing objects are
  untouched and verbs, being policy-blind, can create only under governed trees.
---
# ADR-0085 — Governed creation: every new object is under a governing anchor or self-anchoring (`RESTACT_GOVERNED_CREATION`)

Amended by [ADR-0193](0193-startup-seeding.md) (D4): the startup seeder writes as the anonymous principal through the creation gate and the object-binding gate, as any write does.

## Context

[ADR-0062](0062-prefix-inherited-object-policy.md)'s creation gate (rule 5,
`ExecCtx::check_creation_gate`) admits or refuses a first write **under a marked governing anchor**
and deliberately returns `Ok(())` when **no** anchor governs the path ("ungoverned → today's
first-writer-owns, unchanged"). First-writer-owns then stamps `$owner`, and the omitted-`$policy`
default is `read=[public]` ([ADR-0031](0031-object-policy-inheritance-accessors.md)).

So on an inheritance-enabled host, an object created where no anchor reaches is **born
world-readable and owned by whoever got there first**: `PUT zzz/never/seen`, a prefix that has
never existed, returns `204` for any authenticated principal. ADR-0062 named this residual (prefix
squatting; "operators/apps should seed and own their top-level prefixes") and priced it as
acceptable for the inheritance feature. With multiple authenticated principals that advice stops
being enough, and every client-side fix is worse than the residual: seeding governed roots closes
a few names of an unbounded set, and anchoring an engine parent with `inherit:true` blocks every
legitimate child creation via the manage-tightening 403. The fix has to govern **creation itself**,
which only the host can do.

## Decision

### D1 — The rule

One env flag, **`RESTACT_GOVERNED_CREATION`** (trimmed `1` or `true`, the
`policy_inheritance_from_env` convention in `wasm_exec/types.rs`; off by default; read once into
`ExecCtx`, reaching the `RESTACT_ISOLATION=process` worker identically because both build their
`ExecCtx` through the same `WasmtimeExecutor::with_backends` constructor).

When on, a first write that would **create** an object (no stored data / no `$owner` yet, decided
under the object's write lock where `check_creation_gate` decides it) is admitted by a three-way
rule:

1. **Governed:** a marked anchor governs the path (`nearest_marked_anchor`) → ADR-0062 rule 5
   applies **byte-identically** (the anchor's `write` policy admits, or the existing 403/404
   oracle-avoidance denial).
2. **Self-anchoring:** no anchor governs the path, and the creating write itself establishes an
   explicit `$policy` (its incoming attrs contain the `$policy` key) → admitted; first-writer-owns
   stamps `$owner`; the object self-governs from birth (ADR-0062 resolution step 1: own policy
   wins). A **marked** record (`inherit:true`) additionally makes it a governing anchor for its
   subtree; an **unmarked** record self-governs only. Both satisfy the gate.
3. **Neither → refused:** `403 Forbidden`, `creating '<path>' requires a governing anchor or a
   '$policy' in the creating write`.

Nothing else changes: writes to **existing** objects (however born), deletes, reads, listing, CAS
preconditions (which run before the gate) and both manage-tightening checks (ADR-0062 Q3 and
[ADR-0064](0064-manage-gated-anchor-policy-rewrite.md)) are untouched.

**Marked vs. any explicit `$policy` — the loose reading.** Admitting any explicit `$policy`, not
only a marked one, is deliberate. Requiring a marked record is internally inconsistent for plain
engine parents (a `ws` parent, an index parent): they must satisfy the gate at seed time, but
*marking* them makes them governing anchors, and an anchored `ws` parent blocks every legitimate
child creation (the child's own root-policy write becomes a manage act requiring the anchor's
owner). An **unmarked** explicit policy threads it: the parent self-governs (no longer born
public), is skipped by the anchor walk (an unmarked ancestor governs only itself), and children
satisfy the gate by self-anchoring with their own **marked** root policy in the creating write. The
security delta against a determined squatter is nil (they would write `inherit:true` as easily as
omit it); the gate exists to remove the *accidental* ungoverned-public birth, and any explicit
record removes it.

### D2 — Misconfiguration refuses to boot

`RESTACT_GOVERNED_CREATION=1` without `RESTACT_POLICY_INHERITANCE=1` is a **startup error** (stderr,
non-zero exit; the fail-safe "never half-on" posture of the OIDC partial-config refusal). With
inheritance off the anchor walk never returns, so *every* create is ungoverned, and since verbs can
never write `$policy` (ADR-0062 R2), every verb-driven create would refuse — a flag that looks like
protection and behaves like an outage. The check is at the top of `serve()` (`server/serve.rs`), never
reached on the `RESTACT_WORKER` re-exec path, which resolves the same flag the parent validated.

### D3 — What verbs can and cannot do under the gate

Verbs stay policy-blind (R2): no WIT, js-runner or capability change. A verb therefore **cannot
create an object at an ungoverned path**: the self-anchoring branch is structurally unavailable to
it, so branch 3 refuses. This is intended: runtime content creation belongs under governed trees. (ADR-0099, proposed, would amend D3 on acceptance.)
The gate rides **every `check_creation_gate` call site, and only those — six**, each passing an
`incoming_has_policy: bool`:

1. `write_object_props_pre` (`wasm_exec/data.rs`) — the shared data-plane PUT / `object.set-at`
   core; passes `incoming.contains_key("$policy")`. The site a real client PUT reaches directly,
   and the only one where `true` can come from a client. It also receives a **host-built**
   `$policy` from mediated creation (`budget::birth_row`, [ADR-0095](0095-typed-connectors-llm.md)).
2. The binary blob write (`object_put_blob`) — literal `false` (no JSON attrs to carry `$policy`).
3. The buffered bound `object.set` commit (`wasm_exec.rs`, non-atomic level) — literal `false`.
4. The atomic-invocation foreign-write commit (`persist_atomic`) — passes
   `incoming.contains_key("$policy")` for uniformity; always `false` for verb-authored writes (R2).
   At this call `merged` is still the pre-write reload, matching what the gate expects elsewhere.
5. The buffered bound-`set` early check (`HostState::buffer_foreign_set`) — same, always `false`
   for verbs; site 4 re-validates authoritatively under the real lock at commit.
6. `secret_mount_put` ([ADR-0087](0087-secrets-backend-and-mediated-mount.md)) — passes `was_created`.

Out of scope by construction: host-internal store writes that are not principal-attributed
creation — checkpoint restore, `POST /admin/reset` state restore, coordinator replication,
deployment records, `@shared/<def>` keys. None routes through the gate, and none may grow a call
to it (restoring a backup must never re-litigate creation).

The host's **own startup bootstrap** also routes through site 1 (`bootstrap_demo`'s
`ensure_backing_object`, `bootstrap_docs` seeding). Both are best-effort, so on a gated host they
join the existing "artifact absent" degrade path unless the seeded paths have a governing anchor.
A deployment that wants the demo/docs bootstrap to keep seeding under the gate must give `docs/`
(or `RESTACT_DOCS_DIR`) and `demo:run`'s concrete ancestor an anchor.

### D4 — Discovery token: `governed-creation`

Pushed when the gate is on (which implies inheritance is on), because the flag changes what a
**client** must do: creating an object and then PUTting its `$policy` as a second step must become
one write on a gated host, or step 1 refuses. That is a client-observable contract change, which
is what discovery tokens advertise ([ADR-0013](0013-consistency-and-transactions.md),
[ADR-0015](0015-conformance-minimal-core.md)).

### D5 — Refusal semantics and the disclosure oracle

The branch-3 refusal is a plain `403`, never `404`: with no anchor there is no read policy to
mirror. A prober can now tell "no marked anchor above this path" (403) from "a marked anchor
governs and denies me read" (404), but a gate-off host disclosed strictly more through the same
probe (`204 created` vs `404`), so the gate narrows the channel. Governed-tree denials keep their
existing 403/404 split byte-identically.

### D6 — Byte-identical surfaces

- **Gate off (default): everything is byte-identical.** `check_creation_gate` short-circuits on
  the flag; no new store reads or branches; discovery unchanged.
- **Gate on: everything except branch 3 is byte-identical** — rule-5 admission and denials, writes
  to existing objects, deletes, `$owner` stamping, CAS ordering, both manage-tightening checks,
  `?meta=policy`. The only new observables are the refusal of a formerly-admitted ungoverned
  no-policy create and the discovery token.

### D7 — Migration: none

The gate governs **creation only**. Pre-existing ungoverned objects keep their attrs, `$owner`,
default effective policy and writability (`$owner` present → the gate skips them). Flipping the
flag needs no scan, rewrite or backfill, and unsetting it reverses it. It does not retroactively
govern what exists; an operator writes policies on strays deliberately, with `?meta=policy`'s
`source` field as the audit surface.

## Not part of this decision

- **No change to manage-tightening** (ADR-0062 Q3, ADR-0064). A first write under a marked anchor
  that carries `$policy` stays governed by `authorize_policy_write`; carving creation out
  would let a write-admitted editor self-anchor a child inside someone's governed tree and break
  revoke-means-revoke (ADR-0062 DECIDE = alpha).
- **No principal-class gating.** The branch-3 check never inspects the principal; anonymous and
  bearer callers are treated identically.
- **No quota**, no retro-enforcement, no store-format change, no WIT/js-runner/capability change,
  no change to the events plane.

## Alternatives considered

- **Seed governed roots at known bare prefixes:** closes a few names of an unbounded set.
- **Anchor top-level parents with `inherit:true`:** the manage-tightening that makes anchors
  trustworthy makes an anchored parent refuse every legitimate child root-policy write.
- **An operator allowlist of creation roots:** stronger against a determined authenticated squatter,
  but it pushes application namespace knowledge into deployment config, does nothing for *depth*
  (an allowlisted prefix's interior is as ungoverned as before), and recreates the
  remember-to-configure failure the marker idiom avoids.
- **Require the creating write's `$policy` to be marked:** inconsistent for plain parents (D1).
- **Always-on, no flag:** breaks every existing deployment's seeds on upgrade; violates ADR-0062's
  additive-only discipline for this feature family.

## Consequences

- On gated hosts no object is *born* ungoverned: everything created is under a marked anchor or
  carries its own policy from its first committed write. Hostile prefix squatting survives only as
  an explicit, attributable, policy-stating act, auditable via `?meta=policy` `source`.
- Clients and seeds that create governed roots must state the policy **in the creating write** (one
  PUT). The data plane already supports this shape, so the change is calling convention.
- Verb-driven creation is confined to governed trees (D3), and so is the host's own demo/docs
  bootstrap.
- Name-squatting is neither fixed nor worsened: a hostile principal can still pre-create `ws/notes`
  — now only as an explicit, attributable, self-anchored act — and the victim's creation still
  fails closed (the ADR-0064 anchor-owner 403). The gate removes the *silent, default-public,
  unowned-prefix* class.
- Surface: `check_creation_gate` (flag check, branch 2/3 split, the `incoming_has_policy`
  parameter), the boot check (D2), the discovery push (D4), `AppState.governed_creation`, and a
  `governed-creation` entry in the x-restact `feature` enum.
- Tests are the source of truth: unit tests on the executor in `wasm_exec/data.rs`, HTTP tests in
  `http_tests.rs` (HS256), and `scripts/governed-creation-test.sh` (both executor backends and the
  boot-interlock refusal).

## References

- [ADR-0062](0062-prefix-inherited-object-policy.md) — the anchor model, rule 5, R2 and the
  retroactivity residual this closes at birth; [ADR-0064](0064-manage-gated-anchor-policy-rewrite.md);
  [ADR-0031](0031-object-policy-inheritance-accessors.md); [ADR-0013](0013-consistency-and-transactions.md) /
  [ADR-0015](0015-conformance-minimal-core.md); [ADR-0087](0087-secrets-backend-and-mediated-mount.md);
  [ADR-0095](0095-typed-connectors-llm.md).
- `host/src/wasm_exec/data.rs` (`check_creation_gate`, `nearest_marked_anchor`), `host/src/server/serve.rs`
  (the D2 boot check), `host/src/discovery.rs` (the token), `host/src/wasm_exec/types.rs`
  (`governed_creation_from_env`).
