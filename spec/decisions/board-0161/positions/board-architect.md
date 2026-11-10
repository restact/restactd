# Architecture Expert — position (Phase 1)

Code citations are to `origin/main` at `a4f01255` (host/src), unless they name a worktree. The local
checkout's line numbers are older. ADR = `.claude/worktrees/fix-975/spec/decisions/0161-http-shaped-verbs-in-the-reference-host.md`;
plan = `.superpowers/sdd/release-coord/975-plan.md`; draft = `restact-specs-wt/975-http-verbs/draft-byrd-restact-http-verbs-00.md`.

## Verdict summary

The decomposition is sound. There is one switch per token, a per-frame HTTP state, the commit predicate folded into the
existing ADR-0046 buffer, verification in the parent, and the replay guard on the existing
`SharedState` seam. Most of it reuses machinery the engine already has rather than growing a second
kernel. Two structural defects need fixing before adoption:

- **Forward compatibility.** A binary that does not know `HttpDecl.verify` silently drops it and
  runs a verify-gated verb unverified. The scope fallback makes that a v1.0 to v1.1 rollback hazard.
  `main` already has the cure: #1159's record-level `requires`, enforced in `invoke_core` on every
  path, the isolation worker included (F1).
- **Isolation.** The worker commits before the parent re-validates, so D13's re-validation guards
  the response edge, not the commit, and parent/worker record skew can serve a failure over
  persisted writes (F2).

The rest are conditions, not objections: the CAS refusal in HTTP frames, request provenance, the
cost of reactions, idempotency, guard capacity, and the world set. The critical path can be cut
from 8 cycles to 7 by not blocking T5 on item 1. 8–12 days is optimistic for both tokens.

## Proponent case

- **One engine.** `invoke_http` is a thin entry over the same `invoke_core`. The HTTP frame's
  atomicity reuses the ADR-0046 buffered write set through one per-frame predicate ("the flag, or an
  HTTP frame", ADR:176-187) instead of a new transaction mechanism. Events reuse the existing
  `WireResponse.events` republish (ADR:188-194; process_exec.rs:735).
- **Layering is right.**
  - The response rules are one pure module (D11; T4 approved after one round, 975-t4-review.md:243).
  - Verification lives in a module that "knows neither executor" (ADR:313-316). It runs only in the
    parent, so the two backends verify identically by construction (ADR:270-271).
  - The replay guard is three methods on the existing cross-node `SharedState` seam, beside
    idempotency and operations (shared_state.rs:74-115; ADR:382-383). It does not add a parallel
    store abstraction.
- **D7 scopes the hard problem honestly.** A function can neither write nor publish (C2). So
  "functions only" makes D9's frame discard equal the draft's "the frame and the frames beneath it"
  without buffering a subtree (ADR:151-159). That is exactly the right v1 cut: a narrowing that is
  checked at deploy and at run time, and can be widened later without changing the wire.
- **The off switch is complete and fail-closed.** It covers every entry (ADR:117-124). It ships
  early (T7a, plan:309-327), so a host with the switch off never runs a stored HTTP record as a plain
  verb.
- **The webhook account is outside the principal namespace by construction.** Its U+0001 prefix
  cannot come from any identity path (ADR:371-373). It is billed through the same quota machinery,
  so the draft's E12 needs no new billing kernel.
- **Every store has a guard.** Mem, Fs and PG each carry one (D21). The plan sequences store work
  so that T17 depends on nothing and runs in parallel (plan:489-491).

## Adversarial case

- **The ADR reasons about a record format it does not own.**
  - `DeploymentRecord` and T3's `HttpDecl` deserialize leniently. There is no `deny_unknown_fields`
    (store.rs:74-75; `.claude/worktrees/975-t3/host/src/http_verb/mod.rs:30-42`).
  - The plan declines the strict form on the grounds that "No main build writes `verify` before this
    task merges, and T26 keeps an unfinished token out of releases" (plan:607).
  - The pre-agreed fallback breaks that reasoning (plan:33, 754-755). v1.0 ships without `verify`
    and v1.1 writes it. An operator who rolls back, or a PG node mid-upgrade, then reads a
    verify-gated, possibly `runs_as=owner`, public route as a plain HTTP verb. The draft's headline
    guarantee, "A verify-gated verb therefore never runs unverified" (draft:215-221), then fails.
- **The isolation story overstates the parent's role.**
  - The worker opens the store itself and commits (lib.rs:3630-3650).
  - D13's "the parent never takes the status as given" (ADR:266-268) runs after the writes are
    durable and after hooks have fired in the worker (process_exec.rs:707-720).
- **The ADR adds a second request carrier instead of fixing the first.**
  - `RequestContext` already carries the method, the lowercased headers and a response content-type
    channel (request.rs:48-56). It is installed by `with_request`/`current()` (request.rs:168-177)
    and read as the root by `call_stack.is_empty()` (wasm_exec.rs:4382-4388).
  - D8 adds `HttpFrame` beside it (ADR:163-175). After #975 there are two root-request carriers and
    two content-type override channels.
  - The hooks-see-the-root flaw that the ADR itself names (ADR:54-55) survives for every non-HTTP
    verb.
- **The atomic frame silently changes an advertised capability.**
  - Under the atomic level the engine refuses `set-at-if` with `unsupported-consistency`
    (wasm_exec.rs:2539-2556).
  - Discovery withdraws `object-cas` only for the global level.
  - D9 makes every HTTP frame atomic, so CAS is dead in every HTTP verb while `object-cas` stays
    advertised. The ADR never says so.
- **Abuse economics leak around the webhook account.**
  - A delivery's committed writes and events fire hooks and subscriptions billed to their
    registrants (wasm_exec.rs:770-775, 799; process_exec.rs:707-720). That is usually the owner's own
    account, which the draft forbids a delivery to drain (draft:905-912).
  - The replay guard's defaults give a sustained ceiling of about 15 github deliveries per minute
    per owner (ADR:403-404; draft:858). The ADR states the count but not the rate.
- **The world set grows the frozen surface fast.**
  - Ten new worlds at the WIT freeze (ADR-0116) double the set, and the ADR concedes each later
    gated interface doubles it again (ADR:560-564).
  - Option B's stated cost, that discovery "has to invent a name or report the superset"
    (plan:789), is contradicted by the repo's own llm precedent: three curated worlds, with
    discovery reporting the base world and naming the interface in `interfaces`
    (x-restact schema:127; ADR-0095:13-20; discovery.rs:567-575).
- **The calendar ignores the base rate.**
  - Every #975 task reviewed so far came back CHANGES on its first round: T3 twice
    (975-t3-review.md:10, :255), T4 (975-t4-review.md:6) and T18 (975-t18-review.md:6).
  - Eight sequential cycles at that rate is not 8–12 working days (plan:764).

**Verdict after both:** adopt, with F1 and F2 fixed as conditions and the rest as stated
amendments. None of the defects needs a redesign. Each is a small change that reuses something the
engine already has.

## Findings

**F1 — Forward compatibility: a verify-gated record must fail closed on a binary that doesn't know it. Use #1159's `requires`. (High; M9, M4, M10.)**

Evidence for the problem:
- `DeploymentRecord` has no `deny_unknown_fields` (store.rs:74-75). Only `ObjectPolicyRecord` is
  strict (store.rs:561).
- T3's `HttpDecl` is lenient, and its comment says "Webhook verification adds `verify` later"
  (`975-t3/host/src/http_verb/mod.rs:30-42`).
- Under the fallback, PR 6 (T17 and T19–T22) waits until after the release (plan:754-755). T20
  carries the verify half of T7a (plan:326, 606).
- So a v1.0 binary reading a v1.1 record drops `http.verify` and runs the verb as a plain HTTP verb.
  It can be public and `runs_as=owner`, a setuid route with no signature check.
- The same hole recurs for any future HttpDecl member that restricts rather than widens.

The cure already exists on `main` (#1159, merged in #1276):
- `DeploymentRecord.requires: Vec<String>` (store.rs:146-148).
- A refusal in `invoke_core` "on this one path every invocation takes: a root, a composed call, a
  lifecycle hook and a schedule or subscription firing" (wasm_exec.rs:4422-4431), with
  `unadvertised_required` (wasm_exec.rs:357-361).
- The parent ships its advertised set to the worker (process_exec.rs:68-71, 492; lib.rs:3753-3754).
  The worker refuses the same way, as the test
  `worker_refuses_a_verb_requiring_an_unadvertised_feature` shows (process_exec.rs:2117).
- Unset counts as advertising nothing, so it fails closed (wasm_exec.rs:269-271).

What stamping the record would change:
- If the host stamps `verb-http-handler` into `requires` for any record that declares `http`, and
  `webhook-verification` for a verify-gated one, then:
  - T7a's run-time half becomes the existing check;
  - a v1.0 binary refuses a v1.1 verify-gated record `501` naming `webhook-verification`;
  - every future restrictive member gets the same guarantee by adding a token.
- It also fixes T7a's placement. T7a lists seven call sites (plan:317). The existing check sits in
  one place, which is the lesson of T3's C1, where an enumerated list missed a member
  (975-t3-review.md:38).
- T7a keeps only its discovery and OpenAPI hiding half. Discovery today reflects `requires`
  (discovery.rs:727-729) but does not hide unadvertised ones.
- For the REST:ACT Expert: stamped tokens appear in `requiresFeatures`, which is truthful. A sibling
  member would work only if the v1.0 binary enforces it.

**F2 — Isolation: the worker commits before the parent re-validates. Pin the declaration across the IPC, and state what re-validation protects. (High; M4.)**

The facts:
- The worker builds its own store handle (`FsStore::open_for_worker`, `pg::connect_worker`;
  lib.rs:3630-3650), commits the frame, and runs hooks. Its hook usage comes back for the parent to
  debit (process_exec.rs:707-720).
- D13 has the worker re-filter request headers against its own record "so a redeploy between the
  two resolutions can't widen what the verb reads". The parent then re-validates the response
  against *its* record (ADR:263-268).
- `WireRequest` carries no definition identity (process_exec.rs:29-75).

Two consequences:
- **(a) A trust overstatement.** If the worker is subverted, it holds the store handle. The parent's
  check bounds what reaches the HTTP client, not what persisted. That is fine, but the ADR should
  say so. The worker is in the TCB for state; the parent is the TCB for the response edge.
- **(b) A draft violation on skew.** A redeploy between the two resolutions can make the parent
  answer `500 invalid-verb-response` while the worker's writes persist. D10 then drops the events
  of those persisted writes (ADR:192-194). The draft says "A verb can therefore never tell its
  caller that a request failed while the request's writes persist" (draft:562-563).

Pinning the parent's resolved definition in `WireRequest` (code sha plus `HttpDecl`, or a record
generation), with the worker refusing before it runs on a mismatch, removes (b) and D13's double
filter. Both sides then validate one declaration.

One more rule: the parent must take the cost account and the verified mark from its own state,
never echoed back from `WireResponse`.

**F3 — `set-at-if` is refused in every HTTP frame, and the ADR is silent. (Important; M3, PR #90.)**
- The refusal is at wasm_exec.rs:2539-2556. Its comment says discovery withdraws `object-cas` only
  at the global level.
- D9 makes HTTP frames atomic (ADR:176-187). The ADR has no CAS text (`rg set-at-if|object-cas` on
  the ADR is empty).
- The refusal is not optional. A synchronously committed CAS in an HTTP frame would persist through
  a later status ≥ 400, which breaks draft:562-563.
- So the ADR should state it, docs and conformance should pin it, and the draft should say how CAS
  meets the commit predicate. `py-parity-test.sh` already exercises `obj.set_at_if()` and is the
  natural place for a cell.

**F4 — Request provenance: one root-request source, not two. (Important; M3.)**
- Today the root frame's request is whatever the thread-local holds when the call stack is empty
  (wasm_exec.rs:4382-4388).
- A hook started by `run_tree` begins with an empty stack. So a native or non-HTTP hook fired
  inside a call reads the root's headers. The ADR names this flaw (ADR:54-55) but fixes it only for
  HTTP frames (ADR:169-172).
- D8 adds `HostState.http` beside the existing root-only `HostState.request` (wasm_exec.rs:1043).
  It also adds a second content-type override channel beside `RequestContext.response_content_type`
  (request.rs:56, 104-109), which native verbs use (ADR-0053).
- The structural fix:
  - the explicit entry populates the root frame's request for every verb kind, replacing
    `current()` at :4385;
  - the thread-local stays only for the tree-wide collectors (read set, ran `produces`;
    wasm_exec.rs:5372);
  - the ADR states how `HttpFrame`'s response state and `RequestContext`'s channel relate.
- Also: `invoke_http` must be `invoke_core` plus the entry plus outcome extraction. The cost account
  must parameterize the existing `tenant` quota check and debit (wasm_exec.rs:5359), not a parallel
  path.

**F5 — Abuse economics (maintainer Q1): reactions leak cost onto the owner's own account, and forged traffic has no per-owner fairness. (Important; M5, M7.)**
- **(a) Reactions.**
  - Hooks are "charged to the registrant" (wasm_exec.rs:770-775, 799), in the worker too
    (process_exec.rs:707-720). Subscriptions likewise fire under their owner (ADR-0045).
  - D20 bills only "the tree" (ADR:374-375). The draft bills "the invocation, and … the call tree
    beneath it" (draft:899-900), so reactions are unaddressed by both.
  - The case: a third party who can make a provider send signed deliveries, such as anyone
    commenting on a public repo, drives writes that fire the owner's own hooks. That drains the
    account the draft says deliveries "cannot exhaust" (draft:909-911).
  - Hook usage is already a (registrant, fuel) list, so mapping the owner's entry to the webhook
    account is a small change. The other option is to state the rule and the residual risk.
- **(b) Pre-verification work.**
  - Steps 1–4 "filter only careless traffic" (ADR:317-319). Step 5's three store reads run on every
    delivery (ADR:325-327), and the MAC runs under a host-wide `max(2, cores/2)` semaphore
    (ADR:321-323).
  - None of it is billed or partitioned. A forged flood at one owner's route delays every owner's
    genuine deliveries.
  - This is bandwidth-symmetric, so it is not blocking. It belongs in Residual risk, ideally with
    a per-owner-tag share of the permits.
- **(c) Volume DoS.** A third party can trigger enough genuine deliveries to fill one owner's
  replay quarter. That gives `503` for that owner for up to 72 h on github. The per-owner sub-cap
  correctly confines it to that owner (see F7).

**F6 — Two deduplication systems on one request. (Moderate; M3, M6, PR #90.)**
- M4 idempotency ignores an anonymous caller's key and keys on `principal.label()`
  (invoke.rs:285-300).
- D19 runs a delivery as anonymous "even when the request also carries a credential", which is
  still authenticated (ADR:366-369).
- The ADR does not say which principal keys a delivery's `Idempotency-Key`. With the credential's,
  the request holds both an idempotency claim and a replay claim, with different retention and
  release rules (D14, ADR:283-284; D21).
- Rule: a verify-gated verb ignores `Idempotency-Key`, as D14 ignores `Prefer: respond-async`. The
  replay guard is its single deduplication.

**F7 — State the replay guard's capacity as a rate. (Moderate; M6.)**
- With the defaults, github's 72 h retention allows a sustained 262144 / 259200 s ≈ 1.0
  delivery/s host-wide, and 65536 / 259200 s ≈ 0.25/s ≈ 15/min per owner (ADR:403-404;
  draft:858).
- A busy org-level GitHub hook can plausibly exceed that (a research question).
- Required: the ADR and `docs/configuration.md` state the rate, and the guard-full detail names the
  variable to raise.
- Optional: a larger PG default, where the bound is a table, not memory.

**F8 — M1: follow the llm precedent rather than doubling the world set at the freeze. (Moderate, long-horizon; M1.)**
- ADR-0095 added three `-llm` worlds and reports the base world with `rest-act:plugin/llm` in
  `interfaces` (ADR-0095:13-20; schema:127, "the reference host does").
- Discovery already emits `interfaces` (discovery.rs:567-575).
- Ten `-http-handler` worlds plus D24's suffix rule (ADR:481-482) instead make the world name the
  capability signal. That is the opposite of #1302's direction, and it is frozen at the first public
  release (ADR-0116; ADR:560-564).
- A curated set keeps every guest generatable, which answers option C's real objection:
  `plugin-http-handler`, `plugin-object-http-handler`, `plugin-object-compose-event-http-handler`
  (http-probe's world, plan:246) and the superset.
- With that set, discovery reports base world plus interfaces. That removes ten enum values and
  halves the SDK feature table.
- If the maintainer keeps ten, the minimum is a recorded rule: no further gated interface adds a
  world family until #1302 lands.

**F9 — Multi-node behaviour (maintainer Q1).**
- Fs is single-node by construction (ADR-0125 D1's `flock`), so multi-node means PostgreSQL.
- Gaps beyond F1:
  - **Per-node bounds.** The delivery concurrency slot (ADR:379-380) and the MAC semaphore are per
    node, so the cluster bound is N× the stated one. That matches the existing per-principal caps,
    but the ADR should say so.
  - **Cap overshoot.** Per-owner counts refresh at most every 10 s (charge, M6), so the per-owner
    cap overshoots by up to N nodes × 10 s of arrivals. Bounded, but unstated.
  - **Switch disagreement.** Nodes whose switches disagree serve a verb on one node and `501` on
    another behind one load balancer. That fails safe with F1, but it is an availability flap. The
    ADR should require uniform switches and log a boot line that names them.
  - **Key cache.** Invalidation on other nodes (ADR:345-347) and clock skew (ADR:559) are already
    covered.

**F10 — The TCB boundary under process isolation (maintainer Q1).**

As implemented:
- The parent is the TCB for:
  - verification, the replay claim, accept and release;
  - the cost account and the verified mark;
  - the final status and headers.
- The worker is the TCB for:
  - the commit and the hooks;
  - request-header filtering against its record.

Two gaps:
- F2's pin closes the gap between those two halves.
- The guard's Fs journal must never be opened by a worker. `STORE_ARTIFACTS` (store.rs:4528) and
  `open_for_worker` should exclude it, so a worker cannot be a second writer. The ADR should state
  that claim, accept and release run only in the parent.

**F11 — The critical path and what to cut first (maintainer Q2).**
- The plan's path is item 1 → T1 → T5 → T6 → T8 → T15 → T16 → T21 → T22. That is 1070 implementer
  turns in eight cycles (plan:763-764).
- **Remove item 1 from the head.** The interfaces are the draft's word for word (plan:897). Only the
  world list is in question, and the superset world T5 binds exists under every option. So T1 can
  be built now on a branch, with item 1 gating PR 1's merge, not T5's start.
- **Calendar.** At the observed first-round CHANGES rate (all three tasks reviewed so far), a cycle
  is about two days with review and CI. That puts both tokens at roughly 12–16 working days, and
  `verb-http-handler` alone (path ending at T16, 760 turns) at roughly 8–11. Opinion, from
  that base rate.
- **Cut order:**
  1. **T14** (Rust SDK, 70). It is a convenience over cargo-component bindings and additive later.
     Drop it from T16's "T6 to T15" dependency (plan:466).
  2. **T23** (bridge, 120). It is client-side and degrades gracefully. It saves capacity, not
     calendar.
  3. **The webhook token**, through the fallback. That saves 770 turns, and T21 and T22 leave the
     path. Invoke it only with F1's stamping merged.
- **Never cut:** T7a, T26, T8, T10. They carry invariants.

**F12 — Draft sentences for PR #90 (maintainer Q3).**
- Support §7 items 1–8 and 12–14 (plan:946-1013) as written. No strong view on 9–11 from this lens.
- **New item 15 (F3).** "A server that cannot include a conditional write in the commit of an
  HTTP verb's frame MUST refuse it in that frame, rather than commit it before the frame returns."
- **New item 16 (F5a).** State whether lifecycle hooks and subscriptions that a delivery's
  committed writes or events trigger are attributed to the webhook account. They are not part of
  "the call tree beneath it" today.
- **New item 17 (F6).** "A server ignores `Idempotency-Key` on a request to a verify-gated verb;
  the replay guard is its deduplication."
- **Item 1's companion.** If F8 is adopted, the guest-contract text (draft:225-299) should allow
  the llm-style report: base world plus the interfaces named.

**F13 — Minor structural points.**
- **(a) A typed account.** Make the account a `CostAccount { Principal(label), Webhook(owner) }` in
  code, encoded as U+0001 only at the quota-key and storage boundary. A stringly sentinel beside
  principal labels invites a future path, such as logs, `registrant_principal` or the idempotency
  key, to treat it as a principal.
- **(b) Delete the gate.** The change that sets the last readiness constant should also delete
  T26's gate function and constants (plan:728-742), or dead scaffolding outlives its purpose.
- **(c) Native verbs.** Say native verbs are never HTTP verbs; an embedder uses custom routes
  (ADR-0052). `NativeCtx::compose` goes through `invoke_core` (native.rs:106), so D15's table, D18's
  gate and F1's refusal apply to it if they live there. The ADR mentions native verbs nowhere.
- **(d) Asymmetric stickiness.** `verify` is sticky across a profile redeploy (ADR:134-136), but
  `runs_as=owner` is not (ADR:457-458). A redeploy that omits both keeps the gate and silently
  demotes the verb to anonymous authority. That fails closed, but it is asymmetric, so document it.

## Research questions

1. **(Web)** Does GitHub automatically retry a webhook delivery answered `503` or `501`, and on what
   schedule? What sustained delivery rate does a large organization-level GitHub webhook see
   (deliveries/minute over 72 h)? This sizes F7's per-owner ceiling. The same question for
   Stripe's retry window against the 300 s timestamp retention.
2. **(Repo)** Does any CI leg, script or Makefile target build restactd without `debug_assertions`
   and then set `RESTACT_VERB_HTTP_HANDLERS` or `RESTACT_WEBHOOK_VERIFICATION`? Does any profile
   override `debug-assertions`? Either would hit or defeat T26's gate.
3. **(Web/repo)** Can a cargo-component or wit-bindgen guest, and `restact-sdk`'s `build.rs`
   (`generate_to_out_dir`), generate against a world that `include`s a published base world plus
   `import request; import response;` without that world being declared in the package? This
   prices F8's curated set for Rust authors.
4. **(Repo)** Under `RESTACT_ISOLATION=process`, how wide is the window between the parent's
   resolution and the worker's, and does anything already pin the record rather than only the code
   sha? This settles whether F2(b) is practical or theoretical.
5. **(Repo/ADR)** How do ADR-0035, ADR-0039 and ADR-0045 justify registrant billing for hooks and
   subscriptions triggered by another principal's writes? Is there a precedent for attributing a
   reaction to the triggering account (F5a)?

## Proposed amendments

- **A-architect-1 (F1; ADR D3, D4, T3, T7a, plan:607).**
  - The host derives and stores the record's `requires` on every deploy, replace and rollback:
    `verb-http-handler` whenever `http` is present, and `webhook-verification` whenever `verify` is.
    The tokens are recomputed from the record's shape and are not removable by the deployer.
  - T7a's run-time refusal is the existing `invoke_core` and worker check (wasm_exec.rs:4422-4431).
    T7a keeps only the discovery and OpenAPI hiding, keyed on the same predicate.
  - It lands in PR 2, whether or not the fallback is invoked.
  - Replace plan:607's reasoning with this rule.
- **A-architect-2 (F2, F10; ADR D13, D21, T8).**
  - `WireRequest` carries the parent's resolved definition identity and `HttpDecl`. The worker
    refuses `500` before it runs on a mismatch, and validates against the pinned declaration. Drop
    the double filter.
  - D13 states that under isolation the worker commits. The parent's re-validation guards the
    response edge, and the parent never takes the cost account or the verified mark from
    `WireResponse`.
  - D21 states that claim, accept and release run only in the parent. The Fs journal is excluded
    from the worker's open path, and a test pins it.
- **A-architect-3 (F3; ADR D9, conformance, docs).**
  - D9 states that `set-at-if` is refused `unsupported-consistency` in an HTTP frame, with the
    draft:562-563 reason. `object-cas` stays advertised.
  - A cell is added to atomic-test and py-parity.
  - Add §7 item 15.
- **A-architect-4 (F4; ADR D8, T5).**
  - The explicit entry sets the root frame's request for every verb kind, so no hook sees a root
    request whatever its kind. The thread-local remains only for tree-wide collectors.
  - D8 states the relation between `HttpFrame` and `RequestContext`, and that there is one
    content-type override channel.
  - `invoke_http` is a wrapper over `invoke_core`, and the cost account parameterizes the existing
    tenant check and debit.
- **A-architect-5 (F5a; ADR D20, T19).**
  - Decide and state reaction billing. Recommended: hook and subscription usage whose registrant is
    the delivery's owner is debited to the webhook account. Otherwise, add the drain to Residual
    risk explicitly.
  - Add §7 item 16.
- **A-architect-6 (F6; ADR D14, D19).** A verify-gated verb ignores `Idempotency-Key`. Add §7
  item 17.
- **A-architect-7 (F7; ADR D21, docs/configuration.md).** State the sustained-rate ceilings for
  github retention with the defaults. The guard-full detail names
  `RESTACT_WEBHOOK_REPLAY_MAX_PER_OWNER`.
- **A-architect-8 (F8; plan item 1, D24, schema:127).**
  - Recommend the curated set, `plugin-http-handler`, `plugin-object-http-handler`,
    `plugin-object-compose-event-http-handler` and the superset, with discovery reporting base
    world plus `request` and `response` in `interfaces`, by extending the schema's llm MAY sentence.
  - Failing that, record in ADR-0161 and #1302 that no further gated interface adds a world family
    before #1302 lands.
  - Standard change; it routes to a maintainer.
- **A-architect-9 (F11; plan §5, T1, T5, T16).**
  - T1 starts now on a branch against the proposed text, and item 1 gates PR 1's merge only.
  - T16 no longer depends on T14.
  - Restate the calendar: about 12–16 working days for both tokens, and about 8–11 for
    `verb-http-handler` alone.
  - The fallback is invocable only once A-architect-1 has merged.
- **A-architect-10 (F5b, F9; ADR Residual risk, D17, D20).**
  - State that the cluster bounds are N× the per-node ones, the PG per-owner overshoot, and that
    the switches must be uniform across nodes.
  - Optionally, cap one owner tag at half the MAC permits.
- **A-architect-11 (F13; ADR D2, D15, D20, D22).**
  - Use a typed `CostAccount`.
  - Delete the T26 gate with the last constant.
  - Add a native-verbs sentence to D15.
  - Document the `verify` and `runs_as` stickiness asymmetry.

## Provisional votes

- M1: approve-with-conditions: adopt the llm-precedent curated world set with base-world-plus-`interfaces` reporting (A-architect-8), or, if ten worlds are kept, record that no further gated interface adds a world family before #1302 lands.
- M2: approve
- M3: approve-with-conditions: ADR states and tests the `set-at-if` refusal in HTTP frames (A-architect-3), one root-request source for every verb kind with `invoke_http` a wrapper over `invoke_core` (A-architect-4), and `Idempotency-Key` ignored on verify-gated verbs (A-architect-6).
- M4: approve-with-conditions: pin the parent's resolved declaration across the worker IPC, and state that re-validation guards the response edge, not the commit, with replay claim, accept and release parent-only (A-architect-2).
- M5: approve-with-conditions: ADR decides and states how hooks and subscriptions triggered by a delivery are billed (A-architect-5).
- M6: approve-with-conditions: ADR and docs state the sustained-rate ceiling, and the guard-full detail names the variable (A-architect-7). The worker never opens the journal (A-architect-2).
- M7: approve
- M8: approve
- M9: approve-with-conditions: HTTP and verify tokens are stamped into the record's `requires` in PR 2, so any binary without them fails closed through the existing `invoke_core` and worker check (A-architect-1). The gate is deleted with the last constant.
- M10: approve-with-conditions: T1 does not block T5's start, T16 does not depend on T14, the calendar is restated (A-architect-9), and the fallback is invocable only after A-architect-1.
- M11: approve
- M-final: approve-with-conditions: A-architect-1 and A-architect-2 adopted, plus the conditions of the motions as passed.
