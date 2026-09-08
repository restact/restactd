# ADR-0085 — Governed creation: every new object is under a governing anchor or self-anchoring (`RESTACT_GOVERNED_CREATION`)

- Status: accepted
- Date: 2026-08-08
- Env flag: `RESTACT_GOVERNED_CREATION=1` (off by default; requires
  `RESTACT_POLICY_INHERITANCE=1`)
- Feature token: `governed-creation`

## Context

This is an incoming ask from the downstream consumer (tabularasa), filing its own deferred
residual ("Object creation at any path no governed anchor covers is open to every authenticated
principal", its `DEFERRED.md`) with a concrete shape its owner ruled on 2026-08-08 (its ADR-0024
decision 8 and the corresponding dated amendment).

The residual, measured live downstream in the auth-on posture: `PUT tables/views/<x>` and —
decisively — `PUT zzz/never/seen`, a prefix that has never existed in that repo, both return
**204 for any authenticated principal**. The mechanics are all this host's, and all working as
designed, which is exactly why the fix belongs here:

- [ADR-0062](0062-prefix-inherited-object-policy.md)'s creation gate (rule 5,
  `ExecCtx::check_creation_gate`) admits or refuses a first write **under a marked governing
  anchor** — and deliberately returns `Ok(())` when **no** anchor governs the path ("ungoverned
  → today's first-writer-owns, unchanged", `host/src/wasm_exec/data.rs`).
- First-writer-owns then stamps `$owner`, and the omitted-`$policy` default is
  `read=[public]` ([ADR-0031](0031-object-policy-inheritance-accessors.md)).

So on an inheritance-enabled host, an object created where no anchor reaches is **born
world-readable and owned by whoever got there first** — squatting any never-seen prefix, with
default-public content, as a side effect of a single PUT. ADR-0062 itself named this residual
plainly ("Retroactivity" §3: prefix squatting; "operators/apps should seed and own their
top-level prefixes"), and priced it as acceptable *for the inheritance feature*. The consumer's
next milestone (multiuser contention) is the moment "should seed and own" stops being advice a
single-operator deployment can rely on: with multiple authenticated principals, every candidate
downstream fix was measured worse than the residual (seeding governed roots at known prefixes
closes two names of an unbounded set; anchoring the `ws` engine parent with `inherit:true`
blocks every legitimate workspace creation via the manage-tightening 403). The fix has to govern
**creation itself**, which only the host can do.

Downstream consumer facts, cited so the shape is grounded: tabularasa runs auth-on demo login
with `RESTACT_POLICY_INHERITANCE=1` and governed prefix roots (its ADR-0011/ADR-0017 anchor
discipline — every app's prefix root carries a marked `$policy` with `inherit:true`, so nothing
under a workspace is born ungoverned). Its task T16.15 turns this gate on and asserts the
ungoverned-create refusal in a committed smoke leg.

## The ask (Decision)

### D1 — The rule

One env flag, **`RESTACT_GOVERNED_CREATION`** (trimmed value `1` or `true`, exactly the
`policy_inheritance_from_env` parsing convention in `host/src/wasm_exec/types.rs`; off by
default; read once into `ExecCtx` and reaching the `RESTACT_ISOLATION=process` worker the same
way `ExecCtx::policy_inheritance` does — the same env var is not stripped at spawn
(`process_exec.rs` strips only `RESTACT_ISOLATION` itself), and both the parent and the worker
build their `ExecCtx` through the SAME `WasmtimeExecutor::with_backends` constructor
(`host/src/wasm_exec/lifecycle.rs`), so parent and worker resolve the flag identically with no
separate mirroring code needed).

When the flag is on, a first write that would **create** an object (the existing notion:
no stored data / no `$owner` yet, decided under the object's write lock exactly where
`check_creation_gate` decides it today) is admitted by a three-way rule:

1. **Governed:** a marked anchor governs the path (`nearest_marked_anchor` returns one) →
   ADR-0062 rule 5 applies, **byte-identical to today** (anchor's `write` policy admits, or the
   existing 403/404 oracle-avoidance denial).
2. **Self-anchoring:** no anchor governs the path, and the creating write itself establishes an
   explicit `$policy` on the object (the incoming attrs of that same write contain the `$policy`
   key) → admitted; first-writer-owns stamps `$owner` as today; the object self-governs from
   birth (ADR-0062 resolution step 1 — own policy wins, even `{}`, even unparseable-fail-safe).
   A **marked** record (`inherit:true`) additionally makes it a governing anchor for its
   subtree; an **unmarked** record self-governs only. **Both satisfy the gate — this is
   DECIDED, not merely argued** (see "Marked vs. any explicit `$policy`" below).
3. **Neither → refused**: `403 Forbidden`, message
   `creating '<path>' requires a governing anchor or a '$policy' in the creating write`
   (the exact string implemented and pinned by its unit tests,
   `host/src/wasm_exec/data.rs::check_creation_gate`).

Nothing else changes. Writes to **existing** objects (however they were born, including
pre-existing ungoverned ones), deletes, reads, listing, `$owner` transfer, CAS preconditions
(which run before the gate, per the existing ordering comment in `write_object_props_pre`), and
both manage-tightening checks (ADR-0062 Q3 and [ADR-0064](0064-manage-gated-anchor-policy-rewrite.md))
are untouched.

**Marked vs. any explicit `$policy` — decided as the loose reading.** The consumer's ADR-0024
decision 8 words the shape as "…unless the write itself establishes a **marked** `$policy`".
This ADR admits any explicit `$policy`, marked or not — confirmed with the consumer's owner
(Chris, 2026-08-08) as a deliberate refinement of that wording, not a silent substitution. The
strict-marked variant is internally inconsistent with the consumer's own flows: its plain engine
parents (the `ws` parent, the `apps` index parent) must satisfy the gate at seed time, but
**marking** them makes them governing anchors — and an anchored `ws` parent blocks every
legitimate workspace creation (the child's own root-policy write becomes a manage act requiring
the anchor's owner — the measured 403 in the consumer's DEFERRED record, now universal). An
**unmarked** explicit policy threads the needle exactly: the parent self-governs (no longer
born-public, no longer ownerless-by-accident), is skipped by the anchor walk (an unmarked
ancestor governs only itself — ADR-0062's own rule), and workspace roots created beneath it
satisfy the gate by self-anchoring with their **marked** root policy in the creating write. The
security delta of admitting unmarked records is nil against a determined squatter (they would
write `inherit:true` as easily as omit it); what the gate exists to remove is the *accidental*
ungoverned-public birth, and any explicit record removes it.

### D2 — Misconfiguration refuses to boot

`RESTACT_GOVERNED_CREATION=1` without `RESTACT_POLICY_INHERITANCE=1` is a **startup error**
(stderr + non-zero exit — the fail-safe posture of the OIDC partial-config refusal,
`host/src/lib.rs`: "a partial config is refused (fail-safe — never half-on)"). Reasoning: with
inheritance off, `nearest_marked_anchor` never returns (the walk is feature-gated), so *every*
create is "ungoverned" — and since verbs can never write `$policy` (ADR-0062 R2: `set`/`set-at`
reject `$`-names at every tier), every verb-driven create on the host would refuse. That is not
a posture anyone configures on purpose; it is a flag that looks like protection and behaves like
an outage.

Implemented at the top of `serve()` (`host/src/lib.rs`), reading both env vars directly and
calling `std::process::exit(1)` on the misconfigured combination — mirroring the existing
fatal-exit precedents just below it in the same function (`open_backends`'s bad
`RESTACT_DATABASE_URL`, `select_fs_coordinator`'s lock-establishment failure). This placement is
**never reached on the `RESTACT_WORKER` re-exec path**: `run()` checks `RESTACT_WORKER` first and
returns via `run_worker()` before `serve()` is ever called (`host/src/lib.rs`), so the worker
child — which inherits both env vars from the parent — never re-runs (and never needs to re-run)
this check; it simply resolves the same `ExecCtx.governed_creation` flag the parent already
validated.

### D3 — What verbs can and cannot do under the gate

Verbs stay policy-blind (R2 untouched — this ADR asks for **no** WIT, js-runner, or capability
change). Consequently, when the gate is on, **a verb can never create an object at an ungoverned
path** — the self-anchoring branch is structurally unavailable to it, so branch 3 refuses. This
is the intended semantics, not a side effect: runtime content creation belongs under governed
trees, which is precisely the consumer's anchor discipline (every one of its verb-created
objects lives under a marked `ws/<id>` root, so its verbs never hit the refusal). The gate rides
**every existing `check_creation_gate` call site, and only those** — five in total, each now
passing an `incoming_has_policy: bool` parameter alongside the existing arguments:

1. `write_object_props_pre` (`wasm_exec/data.rs`) — the shared data-plane PUT / `object.set-at`
   core. Passes `incoming.contains_key("$policy")`: the ONLY site where this can ever be `true`,
   since this is the one call site a real client PUT reaches directly.
2. The binary blob write (`object_put_blob`, `wasm_exec/data.rs`) — passes a literal `false`: a
   blob PUT has no JSON attrs of its own to carry `$policy` in, so the self-anchoring branch is
   structurally unavailable here regardless of the flag.
3. The buffered bound `object.set` commit (`wasm_exec.rs`, non-atomic/`conditional` level) —
   passes a literal `false`: a verb can never write `$policy` (R2).
4. The atomic-invocation foreign-write commit (`wasm_exec.rs`, `persist_atomic`) — passes
   `incoming.contains_key("$policy")` for uniformity with site 1, though for a verb-authored
   write this is always `false` by construction (same R2 reason as site 3). **Implementation
   note, resolving what the design draft flagged as open:** at this call site the local variable
   named `merged` is, AT THE POINT `check_creation_gate` IS CALLED, still exactly the
   pre-write reload (`fresh`) — the `incoming` map is only folded into `merged` a few lines
   *after* the gate check succeeds. So `merged` here carries precisely the same `current`/
   pre-write semantics `check_creation_gate` expects everywhere else; no special-casing was
   needed at this site.
5. The buffered bound-`set` EARLY buffer-time check (`HostState::buffer_foreign_set`,
   `wasm_exec.rs`) — passes `incoming.contains_key("$policy")` (the local `incoming` there holds
   exactly the one property this call is buffering); always `false` for the same R2 reason. This
   is the early rejection; site 4 re-validates authoritatively under the real lock at commit.

Out of scope by construction: host-internal store writes that are not principal-attributed
creation — checkpoint restore, `POST /admin/reset` state restore, coordinator replication,
deployment records, `@shared/<def>` component-private keys — none of which route through
`check_creation_gate`, and none of which may grow a call to it as part of this change (restoring
a backup must never re-litigate creation).

**A resolved implementation detail beyond the five call sites: this host's OWN startup
bootstrap also routes through the gate.** `bootstrap_demo`'s `ensure_backing_object` and
`bootstrap_docs`'s per-file doc seeding (`host/src/bootstrap.rs`) both create objects via
`Executor::object_put`, which is call site 1 above — they are not a "writes the store directly"
exception. Both are already best-effort and gracefully degrading (`let _ = …` / an `eprintln!`
warning on failure — `bootstrap.rs`'s own header: "Every step degrades gracefully"), so under a
gated host with `RESTACT_DEMO_WASM`/the docs renderer enabled and no anchor over `docs/` or
`demo:run`, these seeds simply join the existing "artifact absent" degrade path rather than
seeding those paths — no code change, since the existing best-effort posture already covers it,
and no CI configuration exercises the gate alongside these demo bootstraps at this pin (both
flags are independently opt-in). Recorded here as an operator-facing fact, not a defect: **a
deployment that wants this host's own demo/docs bootstrap to keep seeding under the gate must
give `docs/` (or wherever `RESTACT_DOCS_DIR` points) and `demo:run`'s concrete ancestor a
governing anchor**, the same discipline the gate asks of every other creator.

### D4 — Discovery token: `governed-creation`

Pushed when the gate is on (which implies inheritance is on), mirroring the
`object-policy-inheritance` push in `host/src/discovery.rs`. Shipped — decided, not left open —
because this flag changes what a **client** must do to succeed: a client that creates an object
and then PUTs its `$policy` as a second step (a natural two-step today) must merge the two into
one write on a gated host, or its step 1 refuses. That is a client-observable contract change,
which is exactly what discovery tokens exist to advertise
([ADR-0013](0013-consistency-and-transactions.md) advertise-don't-mandate; [ADR-0015](0015-conformance-minimal-core.md));
the ADR-0083 precedent (a behavior-changing token advertised when live) applies here the same
way. The consumer treats it as optional-forever per its compliance rule and gates its smoke
assertion on the token.

### D5 — Refusal semantics and the disclosure oracle, priced

The branch-3 refusal is a plain `403`, never `404`: there is no anchor read-policy to mirror
(the whole point of the branch is that no anchor exists), so the existing
absent-indistinguishable rule has nothing to key on. Honest oracle accounting: a prober can now
distinguish "no marked anchor above this path" (the branch-3 403) from "a marked anchor governs
and denies me read" (rule 5's 404) — but the gate-off host already disclosed strictly more
through the same probe (**204 created** vs 404), so the gate narrows this channel, never widens
it. Governed-tree denials keep their existing 403/404 split byte-identically.

### D6 — Byte-identical surfaces, stated both ways

- **Gate off (the default): everything is byte-identical.** `check_creation_gate` short-circuits
  on the flag before any new logic; no new store reads, no new branches taken, discovery output
  unchanged. Existing suites pass with zero edits — verified: `cargo test -p restact-host --lib`
  is 466/466 green with this change applied, and none of the 454 pre-existing tests needed a
  single edit.
- **Gate on: everything except branch 3 is byte-identical.** Rule-5 admission and its denials,
  every write to every existing object, deletes, `$owner` stamping, CAS ordering, both
  manage-tightening checks, `?meta=policy` output — unchanged. The only new observables are the
  refusal of a formerly-admitted ungoverned no-policy create, and the discovery token (D4).

### D7 — Migration: none needed, explicitly

The gate governs **creation only**. Pre-existing ungoverned objects are untouched: they keep
their stored attrs, their `$owner`, their default effective policy, and their writability under
the existing gates (`$owner` present → the creation gate skips them entirely, today and after).
Flipping the flag on an existing store requires no scan, no rewrite, no backfill, and is
reversible by unsetting it. What the flip does *not* do is retroactively govern what already
exists — an operator who wants pre-existing strays governed writes policies on them (or their
new anchors) deliberately, with `?meta=policy`'s `source` field as the audit surface. This ADR
recommends documenting that in the ops notes and doing nothing further.

### The consumer's end of the contract (its side, not this repo's)

Recorded so the shape is testable end-to-end: tabularasa's T16.15 flips the gate on in its dev
and CI posture; updates its seeds so the plain parents they create (`ws`, the `apps` index
parent, `templates`) carry an explicit **unmarked** `$policy` in the creating write
(self-anchoring, without becoming subtree anchors); merges its `createWorkspace` root
create+policy into a single PUT if it is not one already; and asserts the `zzz/never/seen`-class
refusal (branch 3's 403) in a committed smoke leg. Its `ws/<name>` collision behavior is
**unchanged and stays fail-closed**: a hostile principal can still pre-create `ws/notes` — now
only as an explicit, attributable, self-anchored act — and the victim's `createWorkspace` still
fails exactly as measured today (the ADR-0064 anchor-owner 403; the name is denied, the content
never lands under the attacker's anchor). This gate neither fixes nor worsens name-squatting; it
removes the *silent, default-public, unowned-prefix* class.

## What is NOT asked

- **No change to manage-tightening** (ADR-0062 Q3, ADR-0064) — in particular, a first write
  under a *marked anchor* that carries `$policy` remains governed by the existing checks
  (`authorize_governed_policy_write` fires whenever incoming contains `$policy`, creation
  included); this ADR does not carve creation out of them, because doing so would let a
  write-admitted editor self-anchor a child inside someone's governed tree and break
  revoke-means-revoke (ADR-0062 DECIDE = α).
- **No principal-class gating.** The gate does not distinguish anonymous from authenticated
  callers; on an anonymous-open host it applies to anonymous creates identically (verified: the
  branch-3 check in `check_creation_gate` never inspects `principal` at all — only
  `incoming_has_policy` and the anchor lookup — so the refusal/admission is identical whether the
  caller is anonymous or a bearer subject). Operator posture stays orthogonal.
- **No quota.** The consumer's docket pairs this ask with per-principal storage quota; that is
  deliberately not part of this ADR — and may already be config rather than code:
  `RESTACT_QUOTA_STORAGE_BYTES` ([ADR-0022](0022-review-hardening-decisions.md) C-3;
  [ADR-0057](0057-windowed-quota.md) notes storage meters a level and is not windowed) exists at
  this pin. Whether its per-tenant grain matches the consumer's per-principal need is for that
  conversation, not this one.
- **No retro-enforcement, no migration step, no store-format change** (D7).
- **No WIT / js-runner / capability change** — verbs stay policy-blind (R2).
- **No change to the events plane, payloads, or ADR-0083's surfaces.**

## Alternatives considered

- **Seed governed roots at the known bare prefixes** (`docs/`, `tables/`, …). Closes two names
  of an unbounded set and reads as a fix while `ws/<name>` and `zzz/*` stay open — the
  consumer's DEFERRED record rejected it on measurement, and this repo concurs.
- **Anchor the top-level parents with `inherit:true`.** Measured downstream: the manage-
  tightening that makes anchors trustworthy also makes an anchored `ws` parent refuse every
  legitimate workspace root-policy write (403, now universal). Correct behavior, wrong tool.
- **An operator allowlist of creation roots** (env-enumerated prefixes under which creation is
  permitted). Genuinely stronger against a determined authenticated squatter — and rejected:
  it pushes application namespace knowledge into host deployment config, drifts as apps grow,
  does nothing to govern *depth* (an allowlisted prefix's interior is exactly as ungoverned as
  before unless anchors exist anyway), and recreates the remember-to-configure failure mode the
  marker idiom exists to avoid. The residual it beats self-anchoring on (explicit hostile
  squats) is bounded by attribution + audit + quota, and on the consumer's threat model (every
  principal a hand-configured demo user) that bound holds.
- **Require the creating write's `$policy` to be marked** (`inherit:true`) — the consumer
  ruling's literal wording. Rejected as internally inconsistent for plain parents (see the
  "Marked vs. any explicit `$policy`" note under D1); confirmed with the consumer's owner rather
  than decided silently.
- **Always-on, no env flag.** Breaks every existing deployment's seeds and scripts on upgrade;
  violates the additive-only discipline ADR-0062 established for exactly this feature family
  (deployment gate off by default, opt in deliberately).

## Consequences if accepted

- On gated hosts, no object is ever again *born* ungoverned: everything created is under a
  marked anchor or carries its own policy from its first committed write. The
  world-readable-by-accident birth (ADR-0031's default meeting first-writer-owns at an
  ungoverned path) is eliminated as a class. Hostile prefix squatting survives only as an
  explicit, attributable, policy-stating act — auditable via `?meta=policy` `source`, bounded by
  quota and operator principal control, and honestly stated as a residual, not a fix.
- Clients and seeds that create governed roots must state the policy **in the creating write**
  (one PUT, not create-then-policy). The data plane already supports this shape today (a PUT's
  body may carry `$policy`; the consumer's own seed does it for the `apps` index), so the change
  is calling-convention, not capability.
- Verb-driven creation is confined to governed trees on gated hosts (D3) — a real constraint,
  accepted deliberately, and already the consumer's own discipline. This host's own demo/docs
  bootstrap is likewise confined (D3's resolved note) — an operational fact for anyone who
  enables both `RESTACT_GOVERNED_CREATION` and the demo/docs seeding together.
- Implementation surface (this repo): `check_creation_gate` grows the flag check and the
  branch-2/3 split, plus an `incoming_has_policy: bool` parameter threaded through its five call
  sites (D3). Plus the boot check (D2, `serve()`), the discovery push (D4,
  `host/src/discovery.rs`), an `AppState.governed_creation` field mirroring
  `ExecCtx.governed_creation` (both read from `governed_creation_from_env()`,
  `host/src/wasm_exec/types.rs`), a `governed-creation` entry in the `feature` enum
  (`openapi/x-restact-extension.schema.json` + its two vendored `plugins/` copies), and docs.
- Test surface, all delivered with this ADR: flag-off byte-identity (466/466 pre-existing +
  new tests green, zero edits to any pre-existing test); flag-on unit coverage of all three
  branches directly on the executor (`wasm_exec/data.rs`: bare-ungoverned-refuses,
  marked-self-anchor-admits-and-becomes-an-anchor, unmarked-self-anchor-admits-but-does-not,
  rule-5-unaffected, blob-create-refuses, existing-object-write-unaffected); the same matrix
  over real HTTP with HS256 auth (`http_tests.rs`); the discovery-token gate; and both the
  atomic-invocation foreign-commit path and the non-atomic buffered bound-`set` path exercised
  through real deployed JavaScript verbs (both executor "backends" in the sense of consistency
  level — conditional and atomic-invocation; the in-process vs. process-isolation `Coordinator`
  backend split is unaffected by this change since the flag reaches both identically through the
  shared `with_backends` constructor, so no separate process-isolation leg was needed at the
  unit-test tier — the black-box script below covers it end-to-end regardless, matching the
  house convention for prefix-inherited-policy coverage).

## Consequences if declined

Also fine, and stated so the record is honest: the residual stays exactly as ADR-0062 priced it
— acceptable while operators seed-and-own their prefixes and every principal is hand-configured
— and the consumer's DEFERRED row stays open carrying this ADR as the recorded shape, with its
milestone asserting the *measured* behavior (the 204) instead of the refusal. The moment either
repo supports untrusted principals, this conversation reopens with the same shape.

## References

- [ADR-0062](0062-prefix-inherited-object-policy.md) — the anchor model, resolution ladder,
  rule 5, R2 (verbs policy-blind), the retroactivity §3 residual this ADR closes at birth;
  [ADR-0064](0064-manage-gated-anchor-policy-rewrite.md) — the anchor-self manage check the
  `ws/<name>` fail-closed story rides; [ADR-0031](0031-object-policy-inheritance-accessors.md) —
  the default-public omitted-policy baseline; [ADR-0013](0013-consistency-and-transactions.md) /
  [ADR-0015](0015-conformance-minimal-core.md) — advertise-don't-mandate; ADR-0083 — the
  behavior-changing-token-advertised-when-live precedent D4 follows; [ADR-0022](0022-review-hardening-decisions.md)
  + [ADR-0057](0057-windowed-quota.md) — the existing quota knobs the declined-companion note cites.
- `host/src/wasm_exec/data.rs` (`check_creation_gate`, `nearest_marked_anchor`,
  `write_object_props_pre` and its gate/manage ordering, the blob write, the ADR-0085 unit
  tests); `host/src/wasm_exec.rs` (the buffered/atomic commit call sites, `set_governed_creation`,
  the ADR-0085 HTTP tests in `http_tests.rs`); `host/src/wasm_exec/types.rs`
  (`governed_creation_from_env`, the parsing convention shared with `policy_inheritance_from_env`);
  `host/src/wasm_exec/lifecycle.rs` (`ExecCtx` construction, shared by parent and worker);
  `host/src/discovery.rs` (the token push); `host/src/lib.rs` (the D2 boot check, the fail-safe
  precedent it mirrors); `host/src/bootstrap.rs` (the resolved demo/docs-seeding note, D3);
  `host/src/app_state.rs` (the `governed_creation` field); `scripts/governed-creation-test.sh`
  (the black-box suite, both executor backends + the boot-interlock refusal).
- Consumer records (tabularasa): `DEFERRED.md`'s ungoverned-path residual row (all
  measurements); `spec/decisions/0024-m16-multiuser-contention.md` decision 8 and its 2026-08-08
  amendment (the ruling this ADR files); ADR-0011/ADR-0017 (the anchor discipline that makes D3
  a no-op for its verbs).

## Amendment (2026-09-08) — D3 narrowed by ADR-0099: one templated creation function, and the ungoverned refusal survives it

**Conditional on [ADR-0099](0099-object-create-private.md)'s acceptance; inert while that record
is `proposed`.** D3 above opens *"Verbs stay policy-blind (R2 untouched — this ADR asks for **no**
WIT, js-runner, or capability change)."* ADR-0099 is the WIT, js-runner and capability change
that sentence said this ADR did not ask for; D3's opening is amended to read:

> Verbs cannot write `$policy` text (ADR-0062 R2 as amended 2026-09-08); this ADR itself asked for
> no WIT, js-runner, or capability change. ADR-0099 later added one host-templated creation
> function, `object.create-private`, under its own token.

The sentence that carries D3's weight is **unchanged and is made true by the new function's own
gate**: *"a verb can never create an object at an ungoverned path — the self-anchoring branch is
structurally unavailable to it, so branch 3 refuses."* `create-private` refuses whenever no marked
anchor governs the path (`authorize_governed_policy_write` → `Ok(false)`) **before**
`check_creation_gate` runs, so it never reaches branch 2. The five call sites enumerated in D3 keep
their `incoming_has_policy` values: the function is a sixth caller of the shared write core that
passes a host-built record, exactly as `budget::birth_row` does today — not a sixth site where a
*verb-authored* `$policy` could be `true`. Site 1's rationale — *"the ONLY site where this can
ever be `true`, since this is the one call site a real client PUT reaches directly"* — is refreshed
accordingly: it is the only site where a **client-authored** `$policy` can make the flag `true`;
the host's own templated writers (`budget::birth_row` since ADR-0095, `create-private` under
ADR-0099) also reach site 1 with a host-built record, so a `true` there no longer implies a client
PUT — it implies a client PUT *or* a host template, and never a verb-authored string. The D2 boot
interlock's reasoning (with inheritance
off, every verb-driven create refuses) is untouched: on such a host the new function is not
advertised and refuses `unsupported-feature`.
