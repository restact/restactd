---
status: accepted
amends: [62]
summary: >-
  With RESTACT_GOVERNED_CREATION=1 (requires policy inheritance; feature governed-creation), a write that
  creates an object is admitted only under a governing anchor or with its own explicit $policy; otherwise
  403. Verbs, being policy-blind, then create only under governed trees. RESTACT_CREATION_ALLOW lists who
  may create where no anchor governs. Existing objects are untouched.
---
# ADR-0085 — Governed creation: every new object is under a governing anchor or self-anchoring (`RESTACT_GOVERNED_CREATION`)

## Context

[ADR-0062](0062-prefix-inherited-object-policy.md)'s creation gate (rule 5,
`ExecCtx::check_creation_gate`) admits or refuses a first write **under a marked governing anchor**
and deliberately returns `Ok(())` when **no** anchor governs the path ("ungoverned → first-writer-owns"). First-writer-owns then stamps `$owner`, and the omitted-`$policy`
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

When on, a first write that would **create** an object (no stored data, or a stored
object with neither `$owner` nor a `$policy` of its own, decided under the object's write lock where `check_creation_gate` decides it) is admitted by a three-way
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
preconditions (compared after the gate, so a refused creation is never told whether its precondition held) and both manage-tightening checks (ADR-0062 Q3 and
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
The gate (`ExecCtx::creation_gate_anchor`; `check_creation_gate` is its form without the anchor) is asked on
**every write path on which a principal can create an object**. At a path with nothing stored it is one rule of
the ordered list `AUTHORITY` (`wasm_exec/creation.rs`), which the JSON core of the data plane and `set-at`, the
mount's `seal` ([ADR-0087](0087-secrets-backend-and-mediated-mount.md)), the binary write and a buffered `set-at`
all walk, and which also gives the answer for an object the caller may not read. The same paths ask it directly
for a stored object, where it concerns only one with neither `$owner` nor `$policy`. A bound `set` asks it at the call
(`creation_gate_at_call`), as does a buffered `remove-at`, and the commit of a bound `set` and `persist_atomic`
ask it again under the object's lock on the fresh record.

Each passes whether the write carries its own `$policy`. Only the data-plane JSON write can take one from a
client. Mediated creation (`budget::birth_row`, [ADR-0095](0095-typed-connectors-llm.md)) and a `seal` at an
absent slot, or at one with neither `$owner` nor `$policy`, carry one the host wrote. A binary write and every other verb write pass `false`.
`?meta=access` ([ADR-0201](0201-caller-own-object-access.md)) asks the same gate through `creation_admits` to
report `write` and `manage`, and writes nothing.

Out of scope by construction: host-internal store writes that are not principal-attributed
creation — checkpoint restore, `POST /admin/reset` state restore, coordinator replication,
deployment records, `@shared/<def>` keys. None routes through the gate, and none may grow a call
to it (restoring a backup must never re-litigate creation).

The startup seeder writes as the anonymous principal through the creation gate and the object-binding
gate, as any write does ([ADR-0193](0193-startup-seeding.md) D4); only the list of D8 is not asked.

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
  `?meta=policy`. The only new observables are the refusal of an ungoverned
  no-policy create and the discovery token.

### D7 — Migration: none

The gate governs **creation only**. Pre-existing ungoverned objects keep their attrs, `$owner`,
default effective policy and writability (`$owner` present → the gate skips them). Flipping the
flag needs no scan, rewrite or backfill, and unsetting it reverses it. It does not retroactively
govern what exists; an operator writes policies on strays deliberately, with `?meta=policy`'s
`source` field as the audit surface.

### D8 — Who may create where no anchor governs (`RESTACT_CREATION_ALLOW`)

`RESTACT_CREATION_ALLOW` is a comma-separated OR-list of the matchers `RESTACT_ADMIN_RESET` takes
(`sub:`, `role:`, `group:`, `scope:`, `claim:`, `public`). It needs neither
`RESTACT_GOVERNED_CREATION` nor policy inheritance. Unset, D1 alone decides.

When it is set, a write that would create an object at a path **no governing anchor reaches** is
admitted only if the list admits the principal the write runs as. Where an anchor governs, its `write`
policy decides as in D1 and the list is not asked: a listed principal makes the anchor, and the
anchor's policy says who creates below it. With policy inheritance off no anchor governs, so the list
decides every creation; the host says so in one line at boot.

- **Where it is asked.** In `creation_gate_anchor`, before branches 2 and 3 of D1. So every path of D3
  asks it, and an object the caller may not read gets the answer of a free path. It is asked only
  where nothing is stored: a write to a stored object, owned or not, is no creation here.
- **Who is judged.** The principal of the frame that writes. A verb that runs as its caller is judged as
  the caller, so an unlisted caller, signed in or not, cannot create through somebody else's public verb. A
  `runs_as=owner` verb, a lifecycle hook and a schedule or subscription firing carry a subject and no
  roles, groups, scopes or claims ([ADR-0044](0044-runs-as-owner.md)), so only a `sub:` entry or
  `public` admits them. A delegated write is judged as the person it acts for, within the bounds of the
  delegation. A native verb and an embedder's route are judged by the principal they pass.
- **What is exempt.** The server's own writes: the startup seeder and the objects it makes for seeded
  verbs, and the usage rows of an llm budget ([ADR-0095](0095-typed-connectors-llm.md)). They carry
  an origin that no request and no verb can have.
- **The answer.** `403` `forbidden`, `creating '<path>' is limited to the accounts the operator allows
  (RESTACT_CREATION_ALLOW)`. It does not show the list. A verb gets it as the `forbidden` of any
  refused object write. An anonymous data-plane write keeps its `401`.
- **A bad value refuses to start.** That is a value that is empty or not valid Unicode; one with an
  unknown matcher, `owner`, `prop:`, `readers:`, `sub:anonymous` or an empty `sub:`; or any value on a
  host with no authentication, where every caller is `anonymous`. An isolation worker reads the same
  variable and admits nobody if it cannot parse it.
- **No discovery token.** The list changes who is admitted and not how a request is made, and
  publishing it would name accounts. A caller learns of it from the refusal.
- **Verbs.** Under `strict` binding ([ADR-0030](0030-object-binding-modes.md)) a verb needs an
  existing object its deployer controls, so an unlisted principal cannot publish at a new path
  either. Under `implicit` binding they can.

## Not part of this decision

- **No change to manage-tightening** (ADR-0062 Q3, ADR-0064). A first write under a marked anchor
  that carries `$policy` stays governed by `authorize_policy_write`; carving creation out
  would let a write-admitted editor self-anchor a child inside someone's governed tree and break
  revoke-means-revoke (ADR-0062 DECIDE = alpha).
- **No principal-class gating in branch 3.** It never inspects the principal; anonymous and bearer
  callers are treated identically. Who may create at all is the list of D8.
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
- **A list for top-level objects only, or for objects with nothing stored above them:** anybody could
  still create, and own, an object below any stored one. The answer would also depend on whether a
  parent is stored, which tells a caller about a parent they may not read.
- **A list that also admits creating below an object one owns:** its owner can mark that object
  `inherit: true` and gets the same, visibly in its policy.
- **A bad list warned about and ignored, as the lists of the admin endpoints are:** those open an
  endpoint, so ignoring one leaves it closed. Ignoring this one would leave creation open.
- **The operators of `RESTACT_ADMIN_RESET` admitted without an entry:** two variables would then
  decide one question.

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
- With the list of D8 set, only a principal on it can pre-create a name no anchor governs.
- An application whose verbs create objects for their callers then needs an anchor above those
  objects, or those callers on the list. An owner whose `runs_as=owner` verbs, hooks or schedules
  create there needs a `sub:` entry, also when a role admits them in person.
- An unlisted owner of a stored object no anchor governs can still mark it `inherit: true` and create
  below it.
- On PostgreSQL each node reads its own environment, so an operator sets the list alike on every node.
- Surface: `check_creation_gate` (flag check, branch 2/3 split, the `incoming_has_policy`
  parameter), the boot check (D2), the discovery push (D4), `AppState.governed_creation`, and a
  `governed-creation` entry in the x-restact `feature` enum.
- Tests are the source of truth: unit tests on the executor in `wasm_exec/data.rs`, HTTP tests in
  `http_tests.rs` (HS256), and `scripts/cas-test.sh` (both executor backends and the
  boot-interlock refusal). For D8 the same three, on every store, with the seeds and each boot
  refusal.

## References

- [ADR-0062](0062-prefix-inherited-object-policy.md) — the anchor model, rule 5, R2 and the
  retroactivity residual this closes at birth; [ADR-0064](0064-manage-gated-anchor-policy-rewrite.md);
  [ADR-0031](0031-object-policy-inheritance-accessors.md); [ADR-0013](0013-consistency-and-transactions.md) /
  [ADR-0015](0015-conformance-minimal-core.md); [ADR-0087](0087-secrets-backend-and-mediated-mount.md);
  [ADR-0095](0095-typed-connectors-llm.md).
- `host/src/wasm_exec/data.rs` (`check_creation_gate`, `nearest_marked_anchor`), `host/src/server/serve.rs`
  (the D2 boot check), `host/src/discovery.rs` (the token), `host/src/wasm_exec/types.rs`
  (`governed_creation_from_env`).
