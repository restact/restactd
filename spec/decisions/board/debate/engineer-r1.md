# Engineer — debate round 1

## Responses

### New evidence I gathered this round (code facts and one PG measurement)

- **PG plan shape (E4).** I ran a throwaway stock `postgres:16` (16.15, `datcollate` `en_US.utf8`,
  the same image as `ci.yml:450`) using the store's real schema: `object_attrs(object_path text
  PRIMARY KEY, attrs jsonb NOT NULL)` (`pg/migrations/0001_init.sql:27-30`) plus
  `object_attrs_path_pattern` on `object_path text_pattern_ops` (`0003_query_indexes.sql:24-25`).
  - **The data.** 211,104 rows:
    - 200,000 foreign rows under `c0/`…`c499/`;
    - 10,000 of alice's under `ws/`, then one row of bob's, `ws/zzz`;
    - 100 of alice's under `t/`;
    - one ownerless row, `v/legacy`.
  - **The scripts.**
    `/tmp/claude-1000/-home-chris-code-restact/996e25d7-ed0c-4562-8a1d-469065097941/scratchpad/eng-r1/setup.sql`,
    `.../eng-r1/probe.sql` and `.../eng-r1/bounded.sql`. The container has been removed.

  | Probe for alice at `ws`, `IS DISTINCT FROM 'alice'` | Plan | Rows filtered | Time |
  |---|---|---|---|
  | `~>=~ 'ws/' AND ~<~ 'ws0' … LIMIT 1`, literal (custom plan) | **Seq Scan** | 210,000 | 47.1 ms |
  | the same, prepared, 6th execution (generic plan) | Index Scan | 10,000 | 5.1 ms |
  | `… ORDER BY object_path USING ~<~ LIMIT 1`, literal | Index Scan | 10,000 | 4.6 ms |
  | the same, prepared, 6th execution, and under `plan_cache_mode=force_generic_plan` | Index Scan | 10,000 | 4.6–5.4 ms |
  | the same, forced generic, dense foreign prefix `c1/` | Index Scan | 0 | 0.07 ms |
  | `t/` (100 own rows, no foreign row), no `ORDER BY` | Index Scan | 100 | 0.08 ms |

  - **Reading it (my interpretation).**
    - Memo A (generic plan keeps the index) and memo C (a generic plan seq-scanned) are both right.
      Here the *custom* plan was the one that seq-scanned.
    - The predicate alone does not pin the plan. `LIMIT 1` with a filter invites "seq-scan and stop
      at the first match". The planner assumes that path range and owner are independent.
    - The probe's worst case is exactly where they are correlated: P's own rows fill the prefix,
      which is the planner's blind spot. So the bad plan is chosen precisely when it hurts.
    - `ORDER BY object_path USING ~<~` makes the index deliver the order, so the seq-scan
      alternative must sort every match. In every variant I ran, the planner then kept the index.
    - This is one dataset, not a proof, so A-engineer-r1-1 adds a plan-shape test.
  - **Ownerless rows.** `IS DISTINCT FROM 'alice'` returned `v/legacy`, so an ownerless row counts as
    foreign by construction, as A-security-expert-6 intends.
  - **A bounded walk costs one statement.** The inner query is
    `SELECT attrs … ORDER BY object_path USING ~<~ LIMIT $K`. The outer query applies
    `row_number()`, then `WHERE is_foreign OR n = $K ORDER BY n LIMIT 1`. It returns one of three
    results:
    - no row: clean;
    - `is_foreign`: claim;
    - `n = K` and not foreign: exhausted, so fail closed.

    It took 5.6 ms at K=5,000 and 10.5 ms for 10,001 rows under a forced generic plan, index-served
    in both cases.
- **The isolation worker cannot see whether auth is configured.** The worker env removes
  `RESTACT_JWT_SECRET` (`process_exec.rs:297`) and is handed the parent's computed
  `RESTACT_DELEGATION` (`:302`). The binding mode is resolved only in the server (`lib.rs:1314`,
  `policy.rs:109`). This bears on my own A-engineer-5; see the stance changes.
- **The orphan escape exists.**
  - Verb mutations, DELETE of code included, all pass `object_binding_gate`
    (`management.rs:1290-1323`).
  - With the anchor absent, that gate answers strict-mode 409 "create it"
    (`management.rs:343-393`). The only bypass is `operator_root_delete`, and it applies to root
    scope only (`management.rs:185-193`).
  - So an orphan definition anchored at an absent non-root X cannot be deleted by anyone while X is
    absent.
  - `admin_reown` selects definitions by `owner == from` and by the path part at or under `path`
    when `subtree: true` (`admin_reown.rs:155-158, 197`). It does not need the anchor to exist.
- **Registry facts for A-security-expert-1(b).**
  - Entries carry `is_native` (`registry.rs:157, 208`), and the definition owner is
    `dv.policy.owner`.
  - `verbs_on_exact_path` matches the exact pattern only (`registry.rs:390`, pinned by the test at
    `:826`). `concrete_ancestor` already exists (`:547`).
- **Conformance already configures an exempt operator.** `scripts/conformance-test.sh:138`
  boots with `RESTACT_ADMIN_REOWN=sub:conf-operator`, and both legs pin
  `RESTACT_OBJECT_BINDING=implicit` (`:138`, `:143`).
- **PG CI filter.** CI's PG lib step runs `cargo test … -- grants pg_a_ pg_an_ control_pg_`
  (`ci.yml:498`). cargo's filter is a substring match, so a test named `pg_ancestry_probe` would be
  silently skipped.
- **stackumi's builder already owner-checks present children.** `builderSetup.ts:349-358`
  `requireOwned`s every present sub-anchor, except the deliberately unmarked `wakes-dropped`.
  The M15 smoke, `seed-m22-rail.sh` and the Skylab recipe all create the agent anchor first
  (memo C flow 1). So the anchor-first order already runs green against today's host in
  stackumi's own suites.

### E1 / C1.1: does D1 survive the stackumi flows? Yes. Hold option (a).

**For weakening D1.**
- Flow 1, born-with-agent, is stackumi's flagship onboarding. Under D1 it degrades into a silent
  409 every 30 s and a rail stuck at "joining" (memo C adjacent fact 2).
- stackumi is the only real consumer, and a rule that breaks its main flow on day one is a signal
  about the rule.
- E3 says true hierarchies never meet this problem, because a parent must exist first.

**Against.**
- Flow 1 is precisely the structure D1 exists to stop. A second principal (the agent) creates an
  object above objects that another principal (the owner) already holds.
- The host cannot tell an invited agent from a squatter without a consent signal. stackumi itself
  treats the anchor's owner as a security fact ("Builder's record was created by someone else",
  `builderSetup.ts:376`).
- The facilitator showed that A-restact-expert-6 does not admit flow 1. An admission that did would
  need consent from the descendants' owner, which is M12's territory and a much bigger change.

**Verdict.** Keep D1. Fix the flows in stackumi. Put the sequencing in the ADR's Downstream section
(A-engineer-r1-7).

**Per flow, with what the fix costs.**

- **Flow 1.**
  - **The fix.** Move `if (!anchorPol) return { status: "waiting" }` (`builderSetup.ts:423`) above
    the write loop (`:413-422`). The owner then writes nothing until the agent's watcher has created
    the anchor, and the owner's setup completes on its next run (memo C: the finisher). This is
    one function in one file, and `builderSetup.test.ts:151-159` inverts to "anchor not created
    yet: creates nothing and reports waiting".
  - **The order is already proven.** Anchor-first is what the M15 smoke, `seed-m22-rail` and Skylab
    already exercise.
  - **The new window.** The agent could create a sub-anchor before the owner does. `requireOwned`
    already refuses that fail-closed (`:349-358`). The only exception is `wakes-dropped`, which is
    unmarked by design. stackumi should confirm that this is acceptable. **This is the one real
    cost of the reorder, and it lands on stackumi.**
  - **It is forward-compatible.** Under the M12/E3 end state (the parent must exist), the same
    order would be required.
  - **Recovering workspaces stuck at upgrade needs no operator.** The owner deletes her own
    pre-created sub-anchors, and the agent's next tick creates the anchor. While the rail is
    joining, those sub-anchors hold only their plan bodies. That last point is my inference;
    stackumi confirms it.
- **Flow 2 (threadPost).**
  - **The fix.** Create the root first, swallowing `precondition-failed` as the verb already does,
    then claim the message.
  - **It is no worse for H2.** The first poster owns the root today too.
  - **What it does not fix.** Threads already split at upgrade (messages from two principals, no
    root) need the operator. Audit item 1 finds them.
- **Flows 3 and 4** (delete then re-create, a late seed) need an operator act by design. E2 says
  stackumi configures no operator.
  - The Helm chart has no env passthrough (memo C: `values.yaml:181`), so stackumi must add one,
    and `check-deploy.sh` should check it.
  - Memo C adjacent fact 6 is a reason to mint a dedicated operator subject rather than naming
    the steward's everyday account. Without that, every everyday steward session is exempt. That
    is also why I now approve A-ai-expert-3.
- **Flow 5 (applyProposal).** This is a possibility, not an observed path (memo C). `set-at` is
  synchronous, so the refusal reaches the verb as an error inside its documented failure window.
  No change is needed.
- **Flow 6** (a squatter denies a workspace name). Today the squatter cannot deny the name, but can
  silently plant objects inside the victim's future subtree. D1 turns that silent planting into a
  visible refusal, which is the better failure for an engineer to debug. stackumi's remedy is to
  govern `ws` (memo C adjacent fact 4: `ws` is unmarked) or to use server-unique workspace ids.
  The H3 guidance applies (A-security-expert-11).
- **Sequencing is the real risk.** If restactd ships D1 before stackumi reorders flow 1, every new
  agent enrollment breaks silently. Both orders work on today's host, so stackumi lands the
  reorders first and bumps its restactd pin after.
- **A regression test on our side.** `scripts/object-binding-test.sh` gains flow 1 as the canonical
  refusal cell: the owner pre-creates children, and the other principal's anchor PUT gets 409
  `ancestor-claim`. Nobody can then ship the break unknowingly.

### C1.2: the invariant's wording (Architect against REST:ACT)

**For A-restact-expert-5.** It is shorter, and it names the operator act.

**Against.** "Fixed at its birth" is false as a test oracle: an owner may later create an
intermediate above her own objects, and D1 allows that.

**Verdict.** A-architect-1's "extended later only by that object's owner" is checkable per object:
every ancestor created after O was created by O's owner or by the operator. Audit item 1 can check
the same predicate. I prefer A-architect-1. Taking A-restact-expert-5's "except through an operator
act" into it costs nothing.

### C1.3 / C7.1: definitions as descendants (A-security-expert-1)

No one engaged this in Phase 1. Here is the engineering view.

**For.**
- The Security Expert reproduced the F2 orphan live (`zz/{id}:get` survives `DELETE zz`).
- The code facts above show that once D1 lands, an orphan anchored at an absent X is managed by
  nobody: it cannot be deleted while X is absent, and nobody else may create X.
- (b) is an in-memory registry walk, so it costs no store read.
- (d) is my A-engineer-8.
- (a) is about 30 lines: `verbs_anchored_at(X)` built on `concrete_ancestor`, plus the ADR-0030
  fail-closed precheck. It makes the class stop arising instead of only blocking it.

**Against.**
- (a) is a draft change (draft:546), so it waits on Chris.
- (b) must exclude natives (`is_native`). Ownerless native definitions would otherwise block
  creation above any native pattern for everyone.
- (b)+(c) make a pre-existing orphan unrecoverable except by reown.

**Verdict.** Approve (a)–(e), with the implementation notes in A-engineer-r1-8:
- (a) ships as its own step, after Chris approves the draft change;
- the runbook names the reown escape.

**The fallback.** I object to Security's fallback, a dispatch-time anchoring check.
- It adds a store read of the anchor owner to every pattern-route dispatch, on every backend. On
  PostgreSQL that is a network round trip per invocation, which makes it the most expensive
  option on the board.
- It changes the behavior of deployed verbs at runtime: a definition silently starts returning 404
  when its anchor is deleted. That is exactly what M7 rejects.
- (a)–(d) close the class at creation time for a fraction of the cost.
- My M7 vote therefore becomes conditional on A-security-expert-1 passing. If (a)–(d) pass, the
  fallback is never needed.

### C1.4: the creation predicate

**Concede.** A-architect-2's `was_created` ("no stored state before this write", the predicate that
stamps `$owner`) fixes the defect A-engineer-3 targeted: `check_creation_gate`'s "`$owner` absent"
test, which conflates "ownerless and existing" with "absent".

- A-engineer-3 had each site pass its own bool. That is a second source of truth that can drift from
  the stamping predicate.
- A-architect-3's single admission function with an explicit origin is the better shape.
- I withdraw A-engineer-3 and keep its test cell: an update to an existing ownerless, populated
  object that has a foreign descendant succeeds.

### C1.5: ownerless and anonymous descendants

**Concede to A-security-expert-6.** Use `(attrs->>'$owner') IS DISTINCT FROM $3`, with no
coalesce. I verified that it counts an ownerless row as foreign.

**The interaction.** Without A-engineer-r1-2's skip on open hosts, adopting this refuses every
creation above anything on an open host with inheritance on:
- with no auth, every writer and every stored owner is `anonymous`;
- `except_owner` is `None` for an anonymous P (A-architect-8), so every descendant would be foreign.

**On the token.** On an open host the guarantee is true trivially (there is only one principal), so
the token can still be advertised from the mode and flag. The skip is an implementation shortcut
that is consistent with the rule, and it needs no draft change.

**One consequence.** A host that later turns auth on finds every pre-auth `anonymous`-owned object
foreign to everyone. Audit item 1 should list these, which it does if it uses the same predicate.

### C2.1: placement inside the object lock

**For** (A-security-expert-4). It runs last, so another refusal is never masked. It runs inside X's
lock, so two creates at X are ordered.

**Against.** X's lock does not stop Q from creating `X/y` concurrently: that write takes a
different lock. H7 (A-engineer-10) stays as a named residual. Holding X's lock across an unbounded
walk is a hold-time hazard.

**Verdict.** Agree to "last, inside the lock", conditional on the walk bound (C3.2), which caps the
hold time.

### C2.2: the switch across the isolation worker (A-architect-4)

This is the most important uncontested amendment, and my code check makes it stronger. A worker
cannot re-derive either half:
- the coupled mode is resolved only in the server;
- auth configuration is hidden, because the JWT secret is stripped.

As I worded A-engineer-5 in Phase 1 ("skip when no auth is configured"), it would have read false
inside every HS256 isolation worker. The guard would then fail open on every verb-tier create under
`RESTACT_ISOLATION=process`. A-engineer-r1-2 replaces it.

### C2.3: auto-create

A-engineer-8 is unchanged. A failed materialization rolls the deploy back, keeping today's "a failed
deploy leaves nothing". A-restact-expert-11's materialize-first is an acceptable alternative.

- **#371.** I would close it in the same change, test-first, rather than as a hard prerequisite: the
  fix touches the same function (`management.rs:1017-1047`). A-architect-10's "prerequisite" is
  satisfied by that ordering of commits within the PR.

### C3.1: the predicate

Settle on `~>=~ $1 AND ~<~ $2`, with the bounds `X/` and `X0` computed in Rust, plus
`ORDER BY object_path USING ~<~` (A-engineer-r1-1).

- **Escaped `LIKE $1` loses.** It is bytewise, but memo A A1.3 shows it seq-scanning under a
  generic plan.
- **The others already allow this branch.** A-security-expert-2 lists `~>=~` as acceptable
  ("whichever research question 2 shows the index serves"), and so do A-restact-expert-4 and
  A-architect-7.
- **What is new.** My measurement shows that `~>=~` alone is not enough: without the `ORDER BY`, a
  custom plan seq-scanned the whole table. I ask the Security Expert and the REST:ACT Expert to
  confirm that the `~>=~` branch with the `ORDER BY` satisfies their blocking amendments.
- **Related.** The same generic-plan issue applies to `query`'s `LIKE` (#378). See the
  out-of-motion proposals.

### C3.2: bound on the walk

**Concede to A-security-expert-3(c).** In Phase 1 I recorded a visited count and proposed no cap.
What changed:
- there is no object-count quota (`docs/configuration.md` lists only fuel, calls, the window, blob
  storage bytes and egress), so P controls the walk length without limit;
- a refused create is unmetered, so a loop of refused creates at X is a free I/O amplifier that
  holds X's lock (C2.1);
- memo C's numbers: 9–13 µs per row once attrs are TOASTed (the probe reads `attrs->>'$owner'`, which
  detoasts), and 20–28 µs per file on Fs;
- the bounded form costs no extra round trip on PG (measured above).

**My refinements (A-engineer-r1-3):**
- K is a host constant (10,000, to be validated by the bench), not an env var, until a deployment
  shows a need;
- exhaustion gets its own detail;
- exhaustion writes the operator-log line;
- the visited count stays on the span.

With K bounded, E8's timing channel is also bounded: at memo C's roughly 1 ms per 10^3 rows, the
response-time range is about 10 ms at most (A-security-expert-3(d)'s H4b).

### C3.3: the Fs index

Approve A-security-expert-3(b): read the write path's fresh index, never a worker snapshot. Keep
A-engineer-2's choice: merge `objects.json` under the cross-process lock, or name the
interleave residual (`store.rs:2412-2416` already documents it). A-architect-8 agrees on naming it.

The "Fs should refresh its cached parse" note in D3 is still to be deleted, since `put_attrs`
already does that (`store.rs:2417-2431`).

### C4.1 / C4.2: reaching the verb, and the detail text

**On C4.1.** A-dx-expert-1, A-restact-expert-3 and A-engineer-6 merge into A-engineer-r1-4.
- The bound `set` that would create the bound object is pre-checked at the call, with the result
  cached in the frame.
- `set-at` and `buffer_foreign_set` already refuse synchronously.
- Commit time stays the backstop.
- A-restact-expert-3's draft sentence and my tested `warning:` line are not alternatives. The first
  states the standard; the second makes the host's discard visible to the operator. Take both.

**On C4.2.** One text, merged from A-dx-expert-3 and A-ai-expert-4, with A-security-expert-4's
operator log beside it (in A-engineer-r1-4). It costs one string constant asserted in
`object-binding-test.sh` and in the m7 bridge assertion (A-ai-expert-5).

### C4.3: 409

**Hold.**
- **For 400** (E7): Google's FAILED_PRECONDITION, and the risk of agents retry-looping on 409's
  "resolve and resubmit".
- **Against.**
  - The host already returns 409 for `object-binding` (strict and absent), idempotency and
    `conflict`. `restact_code` is the machine discriminator, and the client error tables are being
    split by it (A-ai-expert-5).
  - A lone 400 would make this condition the odd one out across the surface.
  - The retry risk is handled where agents actually read: the "not retryable" detail and the
    bridge's rendering (A-ai-expert-4).

### C5.1 / C5.2: the token and conformance

**On C5.1.** Agreed. The token and the guard read the same `AppState` field (A-architect-4/5,
A-dx-expert-4). File X4.

**On C5.2.** Hold A-engineer-11: inheritance on one existing leg, with no third leg.
- **For a third leg** (A-restact-expert-2's alternative): it isolates the guard from the other
  checks.
- **Against.**
  - `conformance-test.sh` already runs the suite twice per CI run (in-process and isolation,
    `ci.yml:272`) on `arc-restact`, which serializes with `arc-stackumi` on discovery's shared CPU
    budget.
  - A third leg adds a full host boot and a full suite run to the critical path. There is no
    filter knob to run only the guard checks (the runner has `REQUIRE_FEATURES`, `TOKEN`,
    `NO_SETUP` and `SECRETS_PATH` only).
  - Step 0 measures whether inheritance perturbs other checks before we pick the leg.
- Conformance already sets `RESTACT_ADMIN_REOWN=sub:conf-operator` (`:138`), so an exemption check
  runs there with no new configuration.

### C6: the operator exemption

- **C6.1: move to REOWN, `sub:`-only.** I argued in Phase 1 for parity with `is_operator`
  (RESET). E2 removes the deployed consumer that parity would protect: stackumi sets neither
  variable. REOWN's parser is already `sub:`-only, and our conformance legs already set it. I
  join A-architect-6, A-restact-expert-1 and A-security-expert-5(b). A-dx-expert-5's `public`
  question becomes moot for the exemption, but its RESET boot warning still earns its place for
  RESET's own powers.
- **C6.2: the edge flag and the entry point are one mechanism.**
  - Use A-architect-3's origin enum: `Request { operator_exempt: bool }` against `VerbFrame`, with
    no exempt field in the verb-frame variant. A verb-frame exemption is then unrepresentable,
    which is stronger than a review rule.
  - The bool is computed once at the HTTP edge, as `reown_match && sub_scope.is_none() &&
    delegation.is_none()` (A-security-expert-5(a)).
  - The embedder `RouteExecutor` passes it explicitly. Host bootstrap passes `false` and prints
    A-dx-expert-6's warning.
- **A-ai-expert-3: approve now** (recommended, not a condition). Memo C adjacent fact 6 (the steward
  is an everyday account) is the case for it. Requiring an explicit header on the reference host
  makes the exemption a deliberate act, which is E10's precedent of privilege plus a signal.
  - It costs one `&&` at the edge and one test cell.
  - It narrows a MAY, so it needs no draft change. The draft wording is Chris's call.
  - It is not a boundary against a shell that holds the bearer, as A-ai-expert-3 itself says.
- **C6.3.** Approve A-dx-expert-6 together with A-engineer-7(d). stackumi runs
  `RESTACT_ACCESSOR_DISPATCH=off` (memo C adjacent fact 1), so the accessor caveat does not bite
  it.
- **C6.4.** #285 is fixed on `sec/principal` (E11). It is a merge-order line in the plan, not a
  blocker on acceptance.

### C8: same-level precedence

**C8.1, sequencing.**
- **For one step** (the other five): D8 is total for today's grammar (memo B adjacent fact 2), and a
  separate tiebreak means two behavior changes for operators.
- **Against.** E5 makes #370 a correctness bug *today*: the parent and the worker disagree, and a
  redeploy flips the winner. The fix should not wait on a standard approval.
- **Revised in A-engineer-r1-5.**
  - If Chris approves D8's draft text before step 1a is scheduled, D8 itself ships as 1a and there
    is one flip.
  - Otherwise 1a ships the tiebreak.
  - The new argument: the tiebreak decides only pairs with equal literal counts, and on those it
    agrees with D8's left-to-right order. Every pair it changes is a pair D8 would change the same
    way, so no pair flips twice in opposite directions.
  - The key must be a pure function of the pattern strings. It must never use deploy order or
    `created_at_unix` (`store.rs:57`), which a redeploy rewrites.

**C8.2, refusing the overlap at deploy.** Reject it.
- **For** (E6's Go precedent): there is no runtime ambiguity and no audit.
- **Against.**
  - Already-stored crossed pairs still need a total order at boot. We cannot refuse deployed verbs
    retroactively.
  - Under coupled modes it creates a cross-owner denial vector. The owner of `a/b` deploys
    `a/b/{y}` first, and so blocks the owner of `a` from deploying `a/{x}/c` (their concrete
    ancestors differ, `a/b` against `a`). A lower owner gains a veto over a higher one.

### C10 / M10

A-engineer-15, A-restact-expert-10 and A-dx-expert-10 are equivalent for my purpose: no
`verb-sealing` standard text until phase 2 ships.

**On C10.2.** Recording A-architect-12, A-security-expert-9 and A-ai-expert-10 as *requirements for
the phase-2 review* costs nothing and saves that review from rediscovering them. They must not read
as decided design.

### C11: the audit

**C11.1: concede to A-security-expert-7 and A-architect-13.** I proposed a background run after bind
to avoid delaying boot. What changed:
- E9 (CLI subcommands dominate; there is no precedent for a boot env var that keeps serving);
- the binary's own shape: restactd has no argv (`main.rs:9-11`), and its one env mode switch,
  `RESTACT_WORKER`, returns before `serve()`;
- testability: an audit-and-exit mode is black-box testable by exit code and stdout. A background
  run needs log-scraping on a live host.
- **PG multi-node.** On PostgreSQL it runs as a one-off Job, or as a `docker run` against the same
  database, so replicas never duplicate it.

**C11.2.** Take A-dx-expert-8's name and prefix, and A-security-expert-10's item 3.
- I would drop A-dx-expert-8's "runs on every boot while set", which is a second mode with no
  consumer.
- Keep its cheap registry-only "N pairs resolve differently" boot line.
- All of this is A-engineer-r1-6.

### C12.1 / M12

**Keep it out of scope.**
- **For bringing M12 in** (E3): parent-must-exist ends the class.
- **Against.**
  - It needs a parent lookup on every creating write.
  - It breaks every synthetic collection segment stackumi relies on (`/pages`, `/agents`,
    `/threads/<tid>/m`; memo C "not affected"). That is a much larger downstream break than D1.
- Filing the issue first (A-ai-expert-11) is free, so I make it a condition.

### X1–X3

- **X1.** Revised in A-engineer-r1-10. I add A-restact-expert-8(b) (the specs PR merges with or
  after the host change).
- **X2.** Keep H7. Approve H4b (bounded, per C3.2) and H3 (A-security-expert-11).
- **X3.** A-restact-expert-9, extended with E1's content (A-engineer-r1-7).

**Effort, as an estimate.**
- Phase 1b alone is about the size of ADR-0085's implementation commit 55c9acf (+1,168/−43, 16
  files).
- The whole program is about twice that once A-security-expert-1, the audit mode and D8 are
  included.
- The new CI wall-clock time stays under a minute on the heavy runner. Everything goes into existing
  suites (`object-binding-test.sh`, one conformance leg, the PG lib filter), with no new job.

## Stance changes

1. **A-engineer-5 is replaced by A-engineer-r1-2.** My Phase-1 wording would have failed open in
   every HS256 isolation worker, because the worker cannot see the JWT secret
   (`process_exec.rs:297`). The parent computes the switch, as A-architect-4 says.
2. **The audit moves from a background run after bind to audit-and-exit.** E9, the `RESTACT_WORKER`
   precedent in this binary, and black-box testability. I concede to A-security-expert-7 and
   A-architect-13.
3. **The walk goes from no cap to a host-constant K.** No object-count quota exists, refused
   creates are unmetered, the walk holds X's lock, and I measured the bounded form at one
   statement. I concede to A-security-expert-3(c).
4. **The matcher moves from "REOWN or RESET plus a warning" to REOWN `sub:`-only.** E2 removes the
   parity argument, and conformance already configures REOWN.
5. **A-ai-expert-3 goes from unweighed to approve** (not a condition), because of memo C adjacent
   fact 6.
6. **A-engineer-3 is withdrawn into A-architect-2/3**, keeping its test cell.
7. **The owner comparison moves from `coalesce` to `IS DISTINCT FROM`** (A-security-expert-6),
   paired with r1-2's skip on open hosts.
8. **A-security-expert-1, unaddressed in Phase 1, is now approved for (a)–(e).** I object to its
   dispatch-time fallback. My M7 vote becomes conditional on A-security-expert-1.
9. **The PG predicate is now `~>=~` plus `ORDER BY USING ~<~`.** My own measurement showed `~>=~`
   alone seq-scanning under a custom plan.
10. **M12 goes from approve to approve-with-conditions** (A-ai-expert-11's issue filing).
11. **Unchanged:** D1 holds against E1; 409; no third conformance leg; A-engineer-15; the D8 split
    (now with a collapse path).

## Amendment revisions

**Withdrawn or replaced.**
- A-engineer-3 is withdrawn, into A-architect-2/3. Its test cell carries over.
- A-engineer-1 is replaced by r1-1.
- A-engineer-5 is replaced by r1-2.
- A-engineer-9 is replaced by r1-3.
- A-engineer-6 is replaced by r1-4.
- A-engineer-12 is replaced by r1-5.
- A-engineer-13 is replaced by r1-6.
- A-engineer-7 is replaced by r1-9.
- A-engineer-14 is replaced by r1-10.

**Standing.**
- A-engineer-2 (Fs: delete the stale note; lock the merge or name the residual), merged with
  A-architect-8 and A-security-expert-3(b).
- A-engineer-4, identical to A-architect-5 and A-dx-expert-4. Any one of the three satisfies me.
- A-engineer-8 (auto-create rollback; #371 closed in the same PR, test-first).
- A-engineer-10 (H7).
- A-engineer-11. Note that both legs pin `implicit` at `conformance-test.sh:138/143`, so
  `RESTACT_POLICY_INHERITANCE=1` goes on one of those env lines, and `ancestor-creation-guard`
  joins `RESTACT_CONFORMANCE_REQUIRE_FEATURES` there.
- A-engineer-15.

**New or revised.**

- **A-engineer-r1-1 (D3 PG; revises A-engineer-1).**
  - **The SQL.** Replace D3's PG SQL with the bounded form:
    `SELECT n, is_foreign FROM (SELECT row_number() OVER () AS n, (attrs->>'$owner') IS DISTINCT FROM $3 AS is_foreign FROM (SELECT attrs FROM object_attrs WHERE object_path ~>=~ $1 AND object_path ~<~ $2 ORDER BY object_path USING ~<~ LIMIT $4) s) w WHERE is_foreign OR n = $4 ORDER BY n LIMIT 1`.
    - `$1 = X + "/"` and `$2 = X + "0"` are computed in Rust.
    - `$3` is P's subject. When `except_owner` is `None`, the comparison is a literal `true`.
    - `$4 = K`.
  - **The rationale.** Replace "Use a range and never `LIKE`" with: "Use the bytewise pattern
    operators, ordered by the same operator class. A plain `>=`/`<` range compares under the
    database collation and fails open. An escaped `LIKE` seq-scans under a generic plan. Without
    the `ORDER BY`, the planner may seq-scan precisely when P's own rows fill the prefix."
  - **The tests.**
    - Collation cases on the stock `postgres:16` image: foreign descendants `1`, `A`, `-x`, ` x`,
      `.x`, `é`, `~`, `1/2`, `%`, `_`, `\`, plus A-architect-7's rows.
    - An ownerless row counts as foreign.
    - A plan-shape test: seed about 20k rows server-side (`INSERT … SELECT generate_series`), run
      `ANALYZE`, then assert an Index Scan on `object_attrs_path_pattern` through
      `EXPLAIN (FORMAT JSON)`, for both a literal and a `force_generic_plan` execution.
    - The tests are named `pg_a_ancestry_*`, so CI's substring filter at `ci.yml:498` runs them
      under `RESTACT_TEST_REQUIRE_PG=1`.
- **A-engineer-r1-2 (D2 switch; revises A-engineer-5, joins A-architect-4).**
  - Add to D2: "The server computes `ancestry_guard = auth_configured && (binding coupled ||
    inheritance on)` once, stores it on `AppState`, and passes it to every isolation worker
    explicitly, as `RESTACT_DELEGATION` is passed. A worker never derives either half. With no
    authentication configured, every writer is the same principal, so the rule is vacuous and the
    guard is skipped."
  - Discovery advertises the token from `coupled || inheritance` (A-architect-5).
  - The test cell: an HS256-only host, `RESTACT_ISOLATION=process`, with a verb-tier `set-at` and a
    bound `set` above a foreign object, each getting 409.
- **A-engineer-r1-3 (D3 bound; joins A-security-expert-3(c), revises A-engineer-9).**
  - The walk visits at most K rows, where K is a host constant (10,000, to be validated by a pinned
    Mem/Fs/PG bench at K).
  - On exhaustion the write is refused 409 `ancestor-claim` with its own detail: "cannot create
    'X': too many objects exist below it to verify; ask the host operator".
  - Exhaustion also writes the A-security-expert-4 operator-log line.
  - Record the visited count on the write span.
  - Promote K to an env var only on evidence.
- **A-engineer-r1-4 (D4 surfacing; merges A-engineer-6, A-dx-expert-1/2/3, A-restact-expert-3,
  A-ai-expert-4).**
  - Add a `restact_status` arm `"ancestor-claim" => 409`, with a unit test.
  - Add a call-time pre-check on the bound `set` when the bound object is absent (the
    `pending_create` branch), cached per frame.
  - D4's guest-visible sentence names only the synchronous sites.
  - Add A-restact-expert-3's draft sentence.
  - A commit-time refusal emits `warning: ancestry guard discarded …`, tested in
    `object-binding-test.sh`.
  - **The one detail text:** "cannot create 'X': objects owned by another principal already exist
    below it. This is not retryable: create a different path, or ask the host operator to create
    'X'."
  - The first foreign path and its owner go only to the operator log, as A-security-expert-4
    requires.
- **A-engineer-r1-5 (D8 sequencing; revises A-engineer-12).**
  - **Step 1a** is D8 itself if Chris approves its draft text before 1a is scheduled. Otherwise it
    is the deterministic tiebreak: literal count, then left-to-right literal-first, then
    is-uploaded.
    - The key is a pure function of the pattern strings, never deploy order or `created_at_unix`.
    - Correct `registry.rs` and ADR-0029's "no genuine ties".
    - The tests cover both deploy orders × {in-process, isolation, after restart}, asserting the
      same winner in all six cells.
  - **Step 4b** (left-to-right primary) follows the draft approval. Audit item 2 lists the pairs
    where 1a and 4b differ.
  - **The overlap stays legal.** Add to D8: "refusing an overlapping pattern at deploy was rejected:
    stored pairs still need an order, and under coupled modes a lower anchor's owner would gain a
    veto over a higher one's deploys".
- **A-engineer-r1-6 (D11 audit; replaces A-engineer-13; joins A-security-expert-7,
  A-architect-13, A-dx-expert-8, A-security-expert-10).**
  - `RESTACT_ANCESTRY_AUDIT=only` runs before the listener binds, prints `ancestry-audit:` lines,
    and exits:
    - 0: clean;
    - 3: findings;
    - 1: the audit itself failed.
  - The items:
    1. Claims, using the guard's own predicate, which also catches pre-auth `anonymous` owners.
    2. Precedence flips, reporting the deploy-order, route-order and D8 winners.
    3. Orphan definitions, whose remediation is reown with `subtree: true`.
  - The before/after classification is labeled advisory.
  - With the variable unset, print the registry-only "N pairs resolve differently" line, only when
    N > 0.
  - There is no serve-and-audit mode.
  - On PG it runs as a one-off Job or a `docker run` against the same database.
  - The black-box test is in `object-binding-test.sh`, asserting exit 3 on a seeded claim and exit 0
    on a clean store.
- **A-engineer-r1-7 (Downstream; extends A-restact-expert-9).** Add a "Downstream: stackumi" section:
  - **Flow 1.** Reorder `builderSetup.ts`: wait for the anchor before writing anything. Invert
    `builderSetup.test.ts:151-159`. Confirm that `wakes-dropped` is acceptable when the agent
    creates it.
  - **Flow 1, at upgrade.** The owner deletes her pre-created sub-anchors, with no operator needed.
  - **Flow 2.** threadPost creates the root before claiming the message.
  - **Flows 3 and 4.** Configure `RESTACT_ADMIN_REOWN` with a dedicated operator subject, not the
    steward's everyday account. Add a Helm value for it, and have `check-deploy.sh` check it.
  - **Flow 6.** Govern `ws`, or use server-unique workspace ids.
  - **Sequencing.** stackumi ships these before bumping its restactd pin. Both orders work on
    today's host.
  - **The regression cell.** `object-binding-test.sh` encodes flow 1 as the canonical refusal case.
- **A-engineer-r1-8 (implementation notes for A-security-expert-1).**
  - (b) walks the in-memory registry and excludes `is_native` entries. The owner comes from
    `dv.policy.owner`. It runs only when the guard is active, beside the store probe, and counts
    toward K.
  - (a) adds `Registry::verbs_anchored_at(X)` on `concrete_ancestor`, with the ADR-0030 fail-closed
    precheck. It ships as its own step after Chris approves the draft change.
  - The D11 runbook names the escape for an orphan anchored at an absent X: `POST /admin/reown`
    with `subtree: true` to the intended owner, then create X, then delete or keep the
    definitions.
  - Optional, not a condition: extend `operator_root_delete` to definitions whose anchor is absent
    or owned by someone else.
  - The F2 sequence runs on both backends in `object-binding-test.sh`.
- **A-engineer-r1-9 (M6 mechanism; replaces A-engineer-7).**
  - The matcher is `RESTACT_ADMIN_REOWN`, `sub:`-only. If it is unset, there is no exemption.
  - The admission function takes an origin enum, `Request { operator_exempt }` against
    `VerbFrame`, and the verb-frame variant carries no exempt field.
  - `operator_exempt` is computed at the edge as `reown_match && sub_scope.is_none() &&
    delegation.is_none()`. On the reference host it also requires A-ai-expert-3's explicit header.
  - Bootstrap passes `false` (A-dx-expert-6).
  - The test cells:
    - an operator's direct create fires an `onCreate` hook whose own creating write is refused;
    - a delegated operator is refused;
    - a sub-scoped operator is refused;
    - an accessor-dispatched operator write is refused;
    - one conformance check runs on the existing `conf-operator`.
- **A-engineer-r1-10 (plan; replaces A-engineer-14).**
  - **0:** measure the guard-active suites against a log-only prototype, and decide the conformance
    leg.
  - **1a:** #370, per r1-5.
  - **1b-i:** the `first_descendant` probe primitive and its PG override, with r1-1's tests. This
    step has no behavior change.
  - **1b-ii:** the switch, the admission function, the guard, the call-time pre-check and 409, the
    token and its conformance check, the exemption, the auto-create rollback with #371, and
    A-security-expert-1(b)–(d).
  - **1c:** the A-security-expert-1(a) cascade, after Chris.
  - **1d:** the audit mode.
  - #285 merges before 1b-ii. The specs PR merges with or after 1b-ii (A-restact-expert-8(b)).
    Each step gets its own review.

## Out-of-motion proposals

- **The same plan fix for `query` (#378).** `query_objects` uses `like_prefix`'s `LIKE $1`, which
  memo A shows seq-scanning under generic plans. Apply `~>=~`/`~<~` with `ORDER BY … USING ~<~`
  there, and reuse r1-1's plan-shape test helper.
- **An object-count quota per principal.** The walk bound K patches the gap that a missing
  object-count quota leaves. A quota would also bound H3 planting and the audit's worst case.
- **A restactd argv surface** (`restactd audit`, `restactd reown`), following E9's finding that CLI
  subcommands dominate. The audit-and-exit env mode is the minimum for now. A later CLI could
  absorb it, along with offline reown and reset.

## Final votes

**Motions.**

- **M1:** approve-with-conditions: A-architect-1, A-architect-2, A-security-expert-1 (a)–(e) without
  its dispatch-time fallback (with A-engineer-r1-8), A-security-expert-6 with A-engineer-r1-2, and
  A-restact-expert-9 as extended by A-engineer-r1-7.
- **M2:** approve-with-conditions: A-architect-3, A-architect-4 with A-engineer-r1-2, A-engineer-8
  (equal to A-architect-10 and A-restact-expert-11) and A-security-expert-4.
- **M3:** approve-with-conditions: A-engineer-r1-1, A-architect-8 with A-engineer-2, and
  A-security-expert-3 with A-engineer-r1-3.
- **M4:** approve-with-conditions: A-engineer-r1-4.
- **M5:** approve-with-conditions: A-architect-5 (equal to A-engineer-4 and A-dx-expert-4) and
  A-engineer-11.
- **M6:** approve-with-conditions: A-engineer-r1-9 and A-security-expert-5.
- **M7:** approve-with-conditions: A-security-expert-1 ((a)–(d) close the orphan class at creation
  time, so no dispatch-time check is needed).
- **M8:** approve-with-conditions: A-engineer-r1-5. I weigh the security rationale for
  deeper-owner-wins lightly; I judged determinism and sequencing.
- **M9:** approve. The mitigation text is in another lens; I weighed it lightly.
- **M10:** approve-with-conditions: A-engineer-15 (or the equivalent A-restact-expert-10 or
  A-dx-expert-10).
- **M11:** approve-with-conditions: A-engineer-r1-6 and A-security-expert-10.
- **M12:** approve-with-conditions: A-ai-expert-11.
- **M-final:** approve-with-conditions: A-engineer-r1-1, r1-2, r1-4, r1-5, r1-7, r1-8 and r1-9,
  A-security-expert-1 ((a)–(e), no fallback), A-architect-2 and -3, and A-engineer-r1-10's
  sequencing.

**Amendments.**

- **My own:** A-engineer-2, -4, -8, -10, -11, -15 and A-engineer-r1-1 to r1-10: approve.
- **Architect:**
  - A-architect-1 to -6: approve.
  - A-architect-7: approve-with-conditions: A-engineer-r1-1 (the `~>=~` branch, with `ORDER BY`).
  - A-architect-8 to -11: approve.
  - A-architect-12: approve, as requirements for the phase-2 review.
  - A-architect-13 and -14: approve.
- **Security Expert:**
  - A-security-expert-1 (a)–(e): approve. Its dispatch-time fallback, if voted separately: object.
    It puts a per-dispatch store read on the hot path on every backend, and it changes deployed
    verbs' behavior at runtime, which M7 rejects.
  - A-security-expert-2: approve-with-conditions: A-engineer-r1-1 (the `~>=~` branch; escaped
    `LIKE` seq-scans under generic plans, memo A A1.3).
  - A-security-expert-3: approve, with A-engineer-r1-3.
  - A-security-expert-4 and -5: approve.
  - A-security-expert-6: approve-with-conditions: A-engineer-r1-2.
  - A-security-expert-7: approve, with A-engineer-r1-6's exit codes and naming.
  - A-security-expert-8: approve.
  - A-security-expert-9: approve, as phase-2 requirements.
  - A-security-expert-10 and -11: approve.
- **REST:ACT Expert:**
  - A-restact-expert-1: approve.
  - A-restact-expert-2: approve-with-conditions: A-engineer-11 (an existing leg, no third leg).
  - A-restact-expert-3: approve.
  - A-restact-expert-4: approve-with-conditions: A-engineer-r1-1.
  - A-restact-expert-5: approve-with-conditions: A-architect-1 (merge in its owner-extension
    clause).
  - A-restact-expert-6: abstain. Security's verification decides; I have no engineering objection,
    since it adds one ancestor walk on the refusal path only.
  - A-restact-expert-7 and -8: approve.
  - A-restact-expert-9: approve-with-conditions: A-engineer-r1-7.
  - A-restact-expert-10 to -12: approve.
- **DX Expert:**
  - A-dx-expert-1 to -7: approve.
  - A-dx-expert-8: approve-with-conditions: A-engineer-r1-6 (audit-and-exit only).
  - A-dx-expert-9 and -10: approve.
  - A-dx-expert-11: abstain.
- **AI Expert:**
  - A-ai-expert-1 to -7: approve. A-ai-expert-3 is recommended, not a condition.
  - A-ai-expert-8: abstain.
  - A-ai-expert-9 to -11: approve.
