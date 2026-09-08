# ADR-0062 — Prefix-inherited object policy: tree-governed authorization

- Status: accepted
- Date: 2026-07-20
- Feature token: `object-policy-inheritance`
- Env flag: `RESTACT_POLICY_INHERITANCE=1` (off by default)

## Context

Object policy today is strictly **per-object** ([ADR-0031](0031-object-policy-inheritance-accessors.md)):
every enforcement site reads `object_policy_from_attrs(&attrs)` over the object's OWN stored attrs,
filling unset dimensions from the global defaults (`read=[public]`, `write=[owner]`,
`delete=[owner]`), never from a parent. A runtime-created object is therefore **world-readable from
birth**: first-writer-owns stamps `$owner`, `$policy` is unset, and the default is public-read. Verbs
cannot set `$policy` at all (`set-at` rejects `$`-names); only an authenticated client's own `PUT`
may. This forces "all private data on one seed-time object" workarounds and blocks private,
multi-user workspaces where every runtime-created page/block/row under a "private" root would be
world-readable.

The pre-existing per-property **value** inheritance (ADR-0031 §2, `ancestor_paths`/`inherited_value`)
is deliberately separate from `$policy` and does not help here.

Downstream driver: a consumer (tabularasa M8) needs "share a workspace" to be **one** policy write
on a workspace root that covers all present and future descendants, and runtime-created objects to
need no policy write at all.

## Decision

Introduce **prefix inheritance** of object policy, gated by env flag `RESTACT_POLICY_INHERITANCE=1`
(off by default) and advertised as the discovery feature token `object-policy-inheritance`. `$policy`
gains an OPTIONAL boolean marker `inherit`.

### Resolution (the single point every object-plane gate funnels through)

For an object at `path` with own attrs `A`, the **effective** policy is:

1. **Own policy wins.** If `A` holds `$policy` (even an explicit `{}`, or an unparseable one —
   fail-safe), it self-governs exactly as ADR-0031; `owner`/`prop:` matchers resolve against `A`'s
   own `$owner`/members. Inheritance is never consulted for an object that stated a policy of its own.
2. **Else the nearest marked ancestor governs.** Walk strict ancestors nearest-first; the first whose
   stored `$policy` carries `inherit:true` supplies the WHOLE effective record. Its `owner`/`prop:`
   matchers resolve against the **anchor's** `$owner`/members. An **unmarked** ancestor policy governs
   only its own object and is **skipped** — the walk continues past it (the marker's meaning is
   precisely "this policy governs my subtree"). *(Rejected alternative: stop at the nearest stored
   policy regardless of marker — it would make every pre-existing stored policy silently start
   governing descendants the moment the feature is enabled, destroying state-level additivity.)*
3. **Else the global default** — today's behavior, byte-identical, and the ONLY outcome when the
   feature is off (step 2 never fires).

The `owner`-resolves-against-the-anchor rule (2) is load-bearing: a block first-written by editor bob
(`$owner=bob`) inside alice's workspace still answers to alice's `delete=[owner]` **as alice** — the
workspace owner keeps authority over contributed content, and one root write covers the tree.

### DECIDE = (α) full governance (ruled 2026-07-20)

An inherited policy governs descendants **absolutely**; a descendant's own `$owner` gets no
exemption. **Revoke means revoke** — removing a subject from the root policy removes their access to
everything under it, including objects they authored (the behavior a trustworthy share dialog needs).
The rejected alternative (β, owner-override — an inherited policy never denies an object's own owner)
breaks revocation (a revoked editor keeps every block they created) and weakens the workspace-owner
authority story.

### Creation gate (rule 5)

A first write that would **create** a new object under a governing anchor MUST be admitted by the
anchor's `write` policy, evaluated **before** first-writer-owns assigns `$owner` (the creator still
becomes `$owner` of the new object). Without this, the ungated unowned first write would let strangers
plant objects inside a private tree. The denial is **absent-indistinguishable from the read side**: a
writer the anchor also denies READ gets not-found (404); a writer who may read but not write gets a
truthful forbidden (403). `$owner` transfer semantics (ADR-0034, current-owner-only) are unchanged —
an inherited `write` grant never confers ownership seizure.

### Manage-tightening (ruled 2026-07-20)

On a descendant under a governing anchor, writing the descendant's own `$policy` (including the `{}`
opt-out) is a **manage** act (the `Action::Manage` spirit of [ADR-0060](0060-verb-redeploy-write-acl.md)):
it requires the **anchor's owner**, not mere `write` access. Without this, any editor the anchor's
`write` admits could write `$policy:{}` on a child to make it world-readable — an escape hatch that
guts private workspaces. **Ungoverned** objects keep ADR-0031's write-gated `$policy` unchanged (an
asymmetry, justified by the compat guarantee: an ungoverned object is exactly today's object). The
anchor's OWN `$policy` is not manage-tightened by itself — the ancestor walk from the anchor's path
finds no marked ancestor above it, so it is gated by its own `write` policy exactly as ADR-0031.

### R2 — verbs stay policy-blind (ruled 2026-07-20)

No caller-parity relaxation, no object-policy-write token, no WIT/js-runner change. Verbs remain
forbidden to write `$policy` at any tier (`set-at`/`set` reject `$`-names, as before). All `$policy`
writes stay client-side authenticated `PUT`s. This ADR is host-side gate-evaluation + spec work only.
(Consequence for the consumer's M8 design: workspace create/share become authenticated
client-`PUT`-of-the-root-policy flows; the agent sidecar, being an ordinary HTTP caller, can still
`PUT` `$policy` with its bearer.)

### `?meta=policy` source

When the feature is enabled, `?meta=policy` gains an additive `source` member — `"self"`, `"default"`,
or the governing anchor's path — so governance is auditable. The manage gate for reading it follows the
effective (possibly inherited) write authority. The `raw=1` view is unchanged (the object's own stored
record, now surfacing an `inherit` marker when present). When the feature is off the `source` field is
omitted, so `?meta=policy` output is byte-identical.

### Unchanged, explicitly

Declared per-property ACLs remain authoritative for declared members (ADR-0023/0031 layering);
`$owner` transfer stays current-owner-only; and the **management plane** (verb definitions, verb
policies, deploy/redeploy ACLs — ADR-0007/0032/0060) is wholly untouched. Inheritance applies to the
**object plane only**: data-plane GET/PUT/DELETE, the listing/query row filter, the SSE subscribe gate,
and the object capability (`get`/`get-at`/`set-at`/`shape`/`shape-at`/`get-bytes`), i.e. the two shared
authorization cores (`object_read_allowed` / `check_object_write`).

## Retroactivity and the additive-only rule

A write to object A now changes enforcement on object B — the first feature in the model where that is
true. Additivity is rescued at three layers, honestly weaker at the third:

1. **Deployment gate.** Off by default; servers without the token behave and advertise exactly as
   today (ADR-0013 advertise-don't-mandate).
2. **State gate.** Even on an enabled host, **no existing stored `$policy` governs anything new**:
   only a policy rewritten with the explicit `inherit:true` marker becomes an anchor. Enabling the
   flag flips zero existing objects.
3. **The residual, stated plainly.** Once a marked anchor exists, policy-less descendants — including
   pre-existing objects owned by other principals under that prefix — change meaning. On an
   open first-writer-owns host this admits **prefix squatting** (claim an unowned prefix object, mark
   a policy, govern the existing subtree). Bounds: the deployment gate is off by default; operators/
   apps should seed and own their top-level prefixes; and `?meta=policy.source` makes governance
   auditable. There is no migration step — hosts upgrade with the flag off and opt in deliberately.

### Round-trip compat (mixed-version fleets)

`ObjectPolicyRecord` has no `deny_unknown_fields`, so an **older** host parsing a marked policy
ignores the `inherit` member on deserialize (governance stays per-object) — verified by
`store::tests::inherit_marker_parse_and_round_trip_compat`. The marker survives storage because
`$policy` is a client-`PUT` opaque string the host stores verbatim and never re-serializes on read
(`from_policy` is used only for the `?meta=policy` read-back, never for persistence). The `inherit`
field is `#[serde(skip_serializing_if)]` when false, so an unmarked policy serializes byte-identically
to the pre-ADR-0062 shape.

## Cost model

- The ancestor walk runs only when (a) the feature is enabled and (b) the object's own `$policy` is
  unset. Cost is O(path-depth) extra lock-free `get_attrs` point lookups per **gate evaluation**
  (not per property — unlike value inheritance). Depth is bounded by the host's path caps; workspace
  trees are 3–5 deep.
- Single-object GET/PUT/DELETE gain ≤depth lookups — negligible. The listing/query row filter is the
  real cost, but a **per-request anchor memo** (path-prefix → resolved anchor) is a viable
  optimization left to future work; cross-request caching is out of scope.
- Ancestor reads are lock-free snapshots (no store lock held across the walk — the same discipline as
  `inherited_value`), preserving the deadlock-safety rule. An anchor changing concurrently with a
  descendant gate read is a benign point-in-time TOCTOU, identical in kind to today's single-object
  policy read.
- No WIT signature change, no js-runner change, no store migration, no wire-format change.

## Implementation

- `store::ObjectPolicyRecord` gains `inherit: bool` (`#[serde(default, skip_serializing_if)]`);
  `store::object_policy_marked_inherit(raw)` is the anchor predicate.
- `ExecCtx::policy_inheritance` (from `policy_inheritance_from_env()`, read once — reaches the
  isolation worker via env, so parent and worker resolve identically). Mirrored on `AppState` for the
  discovery advert (same env source, can't drift).
- `ExecCtx::nearest_marked_anchor` / `effective_object_policy` (returns policy + owner + ctx-attrs +
  `PolicySource`, borrowing the object's own attrs in the common case) / `object_read_allowed` /
  `check_creation_gate` / `authorize_governed_policy_write`. Every object-level read/write/delete gate
  routes through these. `check_object_write` takes the resolved effective policy + a
  `policy_write_authorized` flag.
- Discovery pushes `object-policy-inheritance` when `state.policy_inheritance`.

## Acceptance criteria (all met)

Upstream, both executor backends + `RESTACT_ISOLATION=process`:

1. Flag off → discovery + behavior byte-identical; full existing suites green (362 → 375 unit/HTTP
   tests, existing ones unchanged).
2. Flag on, no marked anchor (incl. unmarked ancestor policies present) → enforcement identical;
   unmarked ancestors govern only themselves.
3. Inheritance matrix: marked anchor `read=[owner]` → stranger GET on a policy-less child =
   404-indistinguishable, anchor owner = 200; holds at depth ≥3; nearest-of-two-marked wins;
   policy-less sibling tree unaffected.
4. Override matrix: child's own `$policy` beats the anchor both directions; `{}` opt-out restores
   defaults; descendant `$policy` writes require the anchor owner (manage-tightening denial for a
   write-admitted editor).
5. Creation-gate admit/deny (editor creates + owns; stranger 404).
6. Un-marking the anchor reverts the subtree.
7. `owner` resolves to the anchor owner; revoke revokes editor-authored objects.
8. `?meta=policy` `source` field.

Coverage: `wasm_exec::data::tests::*` (resolver, creation gate, manage-tightening, owner-resolution,
override, un-marking, source), `http_tests::policy_inheritance_*` (discovery gating + end-to-end grant
matrix over the real router), `store::tests::inherit_marker_parse_and_round_trip_compat`, and the
black-box `scripts/policy-inheritance-test.sh` (49 assertions, both backends + process isolation +
flag-off leg; wired into `make suites` / CI).

[ADR-0031]: 0031-object-policy-inheritance-accessors.md
[ADR-0034]: 0034-object-ownership-transfer-and-raw-policy.md
[ADR-0060]: 0060-verb-redeploy-write-acl.md

## Amendment (2026-09-08) — R2 narrowed by ADR-0099: verbs cannot write policy *text*; one host-templated creation function is proposed

**Conditional on [ADR-0099](0099-object-create-private.md)'s acceptance; inert while that record
is `proposed`.** R2 above says *"Verbs remain forbidden to write `$policy` at any tier (`set-at`/
`set` reject `$`-names, as before). All `$policy` writes stay client-side authenticated `PUT`s."*
ADR-0099 proposes the first guest-visible policy-writing surface, and R2's sentence is amended to
read:

> Verbs remain forbidden to write `$policy` **text** at any tier — `set`/`set-at`/`set-at-if`
> reject `$`-names byte-identically, as before. One host-templated creation function,
> `object.create-private` (feature `object-create-private`, ADR-0099), lets a verb whose
> runs-as-caller principal **owns the governing anchor** create a non-existent object born with a
> **host-authored**, marked record admitting `owner` and at most one subject the anchor itself
> already admits for that grant. The verb supplies no policy text, an ungoverned path refuses, and
> an existing object is never re-policied. Every other `$policy` write stays a client-side
> authenticated `PUT`.

What does not move: the manage-tightening rule (the function is admitted only to the anchor's
owner — an instance of the rule, not an exception), DECIDE = α, rule 5, the resolution ladder,
and the retroactivity residual. The consumer consequence recorded under R2 (workspace create/share
as client-`PUT` flows) is unchanged; the function adds a run-time path for *per-subject subtrees
under an owned anchor*, nothing else. The measured baseline this amendment starts from — every
verb-API entry refusing `$policy` identically at pin `76734ec5` — is reproduced in ADR-0099's
Context.
