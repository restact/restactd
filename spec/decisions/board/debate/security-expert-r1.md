# Security Expert — debate round 1

Read for this round: the charge, ADR-0118, all six positions, memos A, B and C by heading,
contested-points.md, and the other five round-1 papers (they landed before I finished; I answer the
amendments in them that touch my lens). Code facts below were checked in this worktree at c5aca4e
and in stackumi at bf2dfdad. Anything marked "inference" was not executed.

## Responses

### E1 / C1.1: stackumi's flows under D1

**The case for changing D1 because of flow 1.** The workspace owner and the agent trust each
other. The owner gives the agent editor rights and expects it to create its own anchor
(born-with-agent plan, Layer D and W10). D1 cannot tell that consent from a squat. Stock stackumi
has no operator (E2) and D7 removes any switch, so a rev bump would stop enrollment until the
client ships. The refusal costs real users, and the board would be enforcing a rule no sampled
system has (E3).

**The case against, which I find stronger.**
- **What the refusal protects is concrete.** The objects the owner creates under
  `ws/<w>/agents/<slug>` before the anchor exists are the restraints on the agent: `counters`,
  `consents`, `outbox` and `outbox-dropped` with owner-only write, plus the record collections
  (`client/src/agentLedgerPlan.ts:169-205`). If the agent's anchor is created above them, the
  agent becomes the ancestor owner of the objects meant to restrain it. Under strict binding the
  deploy gate keys on `registry::concrete_ancestor` (`management.rs:350`, `registry.rs:547-561`).
  So the agent can deploy `ws/<w>/agents/<slug>/{id}:v` and hooks that cover every restraint
  (`management.rs:367-368`: the anchor's owner proceeds). Such a pattern beats any steward
  pattern of the same name both by literal count (four literals) and under D8 (a literal at
  segment 2). If a workspace owner or steward ever invokes a verb by that name on a restraint
  path, the agent's code runs with the invoker's authority (run-as-caller, D9/H5), and that
  authority can write the restraints.
  - Stackumi already accepts agent-authored code on the anchor itself: `compactSweep` is bound
    at the anchor and only the agent may deploy it (`scripts/seed-m15-agents.sh:107-111`;
    `docs/notes/m18-strict-adoption-memo-2026-08-10.md:378-383`).
  - Accessor dispatch is off on every stackumi target (`deploy/compose.yaml:52`,
    `docs/deploy.md:324-326`), which removes the worst prize, a shadow `:get`/`:update` answering
    bare reads and writes.
- **D1 does not decide whether the agent owns that ancestor. It decides the order.** Anchor-first
  reaches the same end state, and stackumi's own suites already use it (the Engineering Expert's
  r1, citing M15 smoke and `seed-m22-rail.sh`). So D1 refuses only the order in which the
  restraints existed first and the agent was inserted above them. That is the #292 shape exactly,
  between parties who trust each other this time. A rule that waved it through would wave
  through the hostile case too.
- **The reorder costs stackumi little.** I checked the Engineering Expert's claim:
  `builderSetup.ts:343-377` `requireOwned`s every present sub-anchor (except `wakes-dropped`)
  and refuses one that someone else created. The squat window that the REST:ACT Expert's "case
  against" worried about, the agent pre-planting its own ledger children once its anchor exists,
  is therefore already refused. The cost is a stuck enrollment, not a captured restraint. The
  reorder is to move the `waiting` return (`:423`) above the write loop (`:411`).

**Verdict on E1: D1 stays as written, and I support no restact-side carve-out for flow 1.**
- **The variants that admit flow 1 are unsafe.** The REST:ACT and DX Experts both examined
  "admit when every foreign descendant is owned by the owner of X's nearest existing ancestor".
  It admits flow 1, and it also lets any editor of a shared workspace insert itself above
  another member's objects. A `write` grant is not consent to run code under the grantor's
  authority. I concur with both, for the reason above: the prize is run-as-caller code over the
  descendants.
- **Only in-band consent from the descendants' owner can admit flow 1 safely.** That is a new
  primitive and belongs in M12's follow-up (Out-of-motion 1).
- **Flow 1 is a stackumi fix.** Stackumi should reorder flow 1 before its rev bump, and record the
  security property it actually holds today: an agent-owned ancestor over the agent's restraints
  (A-security-expert-r1-6). The structural fix on stackumi's side is to keep restraints out of
  the agent-owned subtree, or to make the anchor owner-owned with `prop:principal` grants.

**The other flows.**
- **Flow 2 (`threadPost`).** The refusal is correct. Create the root first (`setAtIf`, absent
  precondition, tolerate `precondition-failed`), then claim the message. The DX Expert's finding
  that it is worse than memo C states does not change the remedy.
- **Flow 3 (delete, then re-create).** The refusal is correct: re-creating a parent above
  another's surviving children is the move no sampled system allows (memo B, B3). Recovery goes
  through the operator.
- **Flow 4 (late seed).** Runbook order, or seed as the REOWN subject.
- **Flow 5 (`ws_applyProposal`).** Possible but not observed. The refusal lands in a documented
  window.
- **Flow 6 (name denial).** I confirmed it from `check_creation_gate` (`data.rs:2431-2470`).
  - With `ws` unmarked and governed creation on, the gate admits any authenticated writer whose
    creating write carries its own `$policy` (`:2446`).
  - I agree with the Architect and the AI Expert that this adds no new capability: a squatter can
    already take `ws/<name>` outright (H2).
  - It is stealthier: a client that probes only `ws/<name>` sees nothing.
  - The prize is smaller, though: denial only, with no root ownership.
  - Record it under H2/H3 and as the M12 trigger.

**My verification of A-restact-expert-6, which the board asked for.** It is withdrawn now, and the
Architect has revived it as A-architect-r1-10.
- **It is safe only under D8's left-to-right precedence.**
  - Owning A already lets P anchor patterns at A. It also lets P mark A, set inherited properties
    on A, and bind hooks covering A's subtree. Under D8, creating X = `A/x` gives P nothing new
    over Q's objects at `A/x/d/...`. Every pattern P can anchor at `A/x` has `{id}` at segment
    3, and every pattern Q anchors at `A/x/d` has the literal `d` there, so Q wins every same-name
    pair.
  - Under literal-count-first ranking (A-engineer-12's tiebreak, or the A-engineer-r1-5 step 1a
    fallback), owning X gives P new wins. P's `A/x/{id}/lit/lit` has |A|+3 literals against Q's
    `A/x/d/{id}/{id}` with |A|+2. Owning A alone gives P only `A/{id}/{id}/lit/lit` (|A|+2), which
    ties and loses on the left-to-right tiebreak.
- **It must not admit over a foreign definition.** Suppose A-security-expert-r1-1(b)'s probe finds
  an orphan definition M deployed, anchored at `A/x/sub`. If P's ownership of A admits the create
  anyway, P (or anyone P's policy admits) can then create `A/x/sub`, and M's code is live over P's
  subtree. That is my Phase-1 F2, now aimed at P.
- **Both conditions are in A-security-expert-r1-7.** With them, A-architect-r1-10 is sound, and
  its "evaluate the admission first" clause also skips the probe and its timing channel.

### E2: no operator on stock stackumi
- Every M6 variant leaves stock stackumi without an exempt principal. So stackumi has to fix flows
  1 and 2 before its rev bump, not after, and add a Helm value for `RESTACT_ADMIN_REOWN`. Both the
  REST:ACT and Engineering Experts say this.
- Memo C adjacent fact 6 is a caution: the Skylab steward is Chris's everyday account. REOWN should
  name a dedicated operator subject. I support A-engineer-r1-7's `check-deploy.sh` check.

### E3 and E10: prior art
- **E3 (B2/B3) supports D1 as an interim rule.** It also supports A-security-expert-1(a) and (c):
  B3 found no system that lets a former owner re-create a parent above others' surviving children,
  and no former-owner exemption. Every system there either requires the container to be empty or
  cascades.
- **E10 (B6): D1 as written is privilege-only, the `BYPASSRLS` shape.**
  - S3 governance bypass and GCS's retention override require both a permission and a request
    signal, and Kubernetes audits both identities.
  - I move from "recommended" to "required on the reference host" for the explicit signal, as
    A-engineer-r1-9 already writes it.
    - It is cheap.
    - restact-mcp's closed header set (`mcp/src/host.rs:555-568`) means an agent bridged with an
      operator bearer cannot invoke the exemption by accident.
    - It turns the Skylab everyday-account case into an explicit act.
    - It is not a boundary against an agent with a shell and the bearer, and I do not claim it
      is.
  - It stays out of the draft, because the draft's exemption is a MAY (A-ai-expert-r1-5).

### E4 / C3.1: the PostgreSQL predicate
**I concede to the Engineering Expert (A-engineer-1) and the Architect (A-architect-7).**
- Under a generic plan, `LIKE $1` seq-scans while `~>=~ $1 AND ~<~ $2` keeps
  `object_attrs_path_pattern` (memo A, A1.3; adjacent fact 4). sqlx statements are persistent and
  named, so generic plans are real.
- A per-creating-write sequential scan is an availability lever that any authenticated writer
  can pull. My escaped-`LIKE` first choice was wrong.
- I withdraw A-security-expert-2 for A-security-expert-r1-2.
- I endorse A-engineer-r1-1's plan-shape test (`EXPLAIN (FORMAT JSON)` under both literal and
  `force_generic_plan`) and its `pg_a_ancestry_*` naming. cargo's substring filter at `ci.yml:498`
  would otherwise skip the test silently.

### E5 / C8: #370 and the parent/worker divergence
I traced what the divergence reaches.
- **Enforcement fails safe.**
  - The parent's `resolve_kind`/`verb_policy` read its own live registry
    (`process_exec.rs:587-598`), and its policy pre-check is "observability-only"
    (`process_exec.rs:882`).
  - The worker resolves again, enforces the verb it actually runs, and refuses a kind mismatch
    (`wasm_exec.rs:3297`).
  - So a caller cannot run a verb whose own policy refuses them, and a `GET` cannot reach an
    action.
- **The parent describes the wrong verb.** Telemetry, the access log and every parent-side
  decision name the parent's choice while the worker runs another.
- **This makes #370 a correctness bug today, independent of this board.**
  - I support the split, in its A-engineer-r1-5 form: D8 itself if Chris has approved the text
    by then, otherwise the deterministic tiebreak, as a pure function of the pattern strings.
  - I support A-ai-expert-r1-9's parity cell (in-process, reload, worker, discovery, facet).
  - The split makes my A-security-expert-r1-7 sequencing condition matter: a nearest-ancestor
    admission must not ship while the tiebreak, not D8, is the primary order.
- **C8.2, refusing an overlap at deploy: no.** The REST:ACT and Engineering Experts are right.
  It is order-dependent, and it gives the owner of one anchor a veto over another owner's deploys.
- **A-architect-11 is a security fact, not only documentation.** Accessor name preference beats
  depth (ADR-0037), so "the deeper owner wins" does not hold for accessors. It must be stated
  wherever D8 is offered as the mitigation.

### E7 / C4.3: the status
- **409 stays.**
  - The draft already uses 409 for state the caller cannot resolve (`property-final`) and for
    "create it first" (`object-binding`), as the REST:ACT Expert showed.
  - Retryability belongs in the detail and `restact_code`.
- **From my lens, what matters is the cost of a retry loop.** Stackumi's `ensureAnchor` retries
  every 30 s, and the Engineering Expert notes that a refused create is unmetered and holds X's
  lock. Each refused attempt costs one probe, so the probe's cost must be bounded (C3.2), whatever
  the client does.

### E8 / C3.2: the bound on the walk, and a new finding against the proposed exhaustion refusals

The Architect (A-architect-r1-4) and the Engineering Expert (A-engineer-r1-3) now accept a bound,
and I thank them. Every proposal for what the caller sees at the bound, however, creates an
**exact, noiseless oracle on other principals' paths**:
- A-engineer-r1-3: its own detail, "too many objects exist below it to verify".
- A-dx-expert-r1-6: "does not reuse the `ancestor-claim` detail".
- A-ai-expert-r1-2: a different first sentence.
- A-restact-expert-r1-6(i): "MUST NOT use `ancestor-claim`".

**The attack path.**
- **Attacker and capability.** Any authenticated writer that can create leaves under an absent X,
  which `check_creation_gate` admits wherever no marked anchor governs (`data.rs:2446`). Stackumi
  has such prefixes: flow 6, and flow 2's absent thread roots.
- **Why the walk position matters.** A-engineer-r1-1's SQL numbers the first K rows under `X/` in
  path order, all owners included. It reports exhaustion only when all K are the creator's own,
  so exhaustion means the first foreign path f1 sorts after the creator's K-th own row.
- **Setup.** The attacker plants K−1 own rows whose names sort below everything else (`X/!…`),
  plus one boundary row b.
- **The probe.** Each `PUT /v1/X` then answers one question: whether f1 sorts after b. The two
  answers come back as different, readable refusals.
- **The search.** Move b (one delete plus one create) and bisect. Recovering a 20-byte name takes
  about 160 steps, roughly 500 requests after a one-time plant of K rows. There is no
  object-count quota (the Engineering Expert, citing `docs/configuration.md`).
- **The prize.** The exact paths of objects the attacker cannot read, by recursive descent.
  Unpredictable child ids are the H2/H3 mitigation that the DX and AI Experts recommend
  (A-dx-expert-r1-7, A-ai-expert-r1-8), and some applications treat paths as capability-like
  secrets. This defeats both.

**What closes it.** The decision the caller reads must not depend on where foreign rows sit. There
are two satisfiable forms, in A-security-expert-r1-3(c):
- **Form 1 (no new index): the refusal at the bound is indistinguishable from the claim** (the
  same status, code and detail).
  - The DX and AI Experts' objection, that nothing foreign was found so the copy would lie, is
    met by a text that is true in both cases: the server could not confirm that no other
    principal's objects exist below X.
  - The operator log still says which cause it was.
- **Form 2: decide the bound on the creator's own rows only.**
  - Refuse when P owns at least K descendants under `X/`, counted without reference to other
    principals' rows. On PostgreSQL this needs memo A's `((attrs->>'$owner'), object_path
    text_pattern_ops)` index with equality on the owner.
  - The walk then needs no cap, because it visits at most K own rows before the first foreign one.
  - A distinct code and detail are then safe, which satisfies A-restact-expert-r1-6(i) as written.

**The timing residual (H4b) remains in both forms, bounded by K.**
- A planted block of own rows amplifies the latency difference. That residual is the same class as
  the listing's ACL post-filter, which today walks up to `MAX_QUERY_SCAN = 10_000` hidden rows
  (`data.rs:845`, `:976-987`).
- So K = 10,000 (A-engineer-r1-3) matches a risk the host already carries, and I accept it,
  validated by the bench.
- Shrinking K to suppress timing would cost honest leaf-first writers more than it buys.

**Related out-of-scope finding (Out-of-motion 3).** The listing already has the exact form of this
oracle. #291 does not cover it, and the ADR-0118 probe must not add a third instance.

### C1.2: the invariant
- **Either merged text satisfies me.** Both the Architect's A-architect-r1-1 ("ancestor authority
  is fixed at birth … owning an object above it, or a definition anchored above it … deletion and
  reown never leave a definition holding authority its anchor no longer grants") and A-restact-
  expert-r1-1 now include the definition clause.
- **I prefer the Architect's.** It names reown as well as deletion, which matches A-architect-r1-3(f).
- **Keep the REST:ACT Expert's "on a direct request" qualifier** for the operator act.

### C1.3: anchored definitions (my A-security-expert-1)
- **Thanks to the REST:ACT and Engineering Experts.**
  - The REST:ACT Expert found that draft:1319-1320 ("inherits nothing of the old one's ownership
    or code") is falsified by F2. That is a standard-side reason.
  - The Engineering Expert found the orphan escape: an orphan anchored at an absent non-root X
    cannot be deleted by anyone while X is absent (`management.rs:343-393`, `:185-193`), and
    `admin_reown` does not need the anchor (`admin_reown.rs:155-158`).
- **The Architect's A-architect-r1-3 improves (c), and I accept it.** The exemption refuses only
  over an orphan, meaning a definition whose anchor is absent or owned by someone other than the
  definition's owner. A definition whose anchor exists and is owned by its owner adds no authority
  beyond its anchor object, so it is covered as that object is. (f), a non-subtree reown that also
  moves definitions anchored at the path, and (g), one anchor definition (`concrete_ancestor`)
  everywhere, are both right.
- **I drop the dispatch-time fallback.** The Architect would object to it, and his reason holds:
  listings, discovery and `tools/list` would disagree with dispatch.
  - If Chris declines (a)'s reversal of ADR-0030, the fallback becomes a delete-time refusal
    instead: a coupled `DELETE /v1/X` is refused while any definition owned by someone other than
    the deleter is anchored at X. That is also a draft change for Chris.
- **(b) applies under coupled modes only.** Under `implicit` (with inheritance on), any deployer
  may bind patterns anywhere by design (A-restact-expert-r1-9's wording). Counting their
  definitions as foreign there would give every deployer a lever to block creation, for no
  authority gain.
- **The REST:ACT Expert is right that (b) protects the anchor's creator but not a leaf creator.**
  That is my H1b. After (a) ships, new orphans cannot arise, so H1b is legacy-only, found by audit
  item 3 and removed through `subtree: true` reown or delete (A-engineer-r1-8's runbook).
- **A-engineer-r1-8's sequencing is acceptable**, with (a) as its own step after Chris approves
  the draft change. Until (a) ships, the docs state that deleting an anchor leaves its pattern
  definitions behind, and audit item 3 is available.

### C1.4 / C1.5: the creation predicate and ownerless descendants
- **I concede to A-architect-r1-2,** which merges A-architect-2 and A-engineer-3. An update to an
  existing ownerless object is never refused.
- **A-security-expert-6 is now a construction rule, not a live collision.** #276 reserves the
  subject `anonymous`. `IS DISTINCT FROM` with no `coalesce` is in A-architect-r1-4/-r1-5 and
  A-engineer-r1-1 already.

### C2: placement, the worker switch and auto-create
- **"Inside the object lock" means X's own lock, after every other refusal and the size checks.**
  That serializes concurrent creators of X.
- **On the Architect's H7b (A-architect-r1-8):** a descendant committed between X's probe and X's
  commit ends up below X. I agree it is real.
  - It gives an attacker nothing beyond H2. Creating X a moment earlier, which D1 always allows,
    reaches the same state.
  - So no ancestor intention lock is needed in phase 1. Record H7b as dominated by H2.
- **The worker switch is a fail-open on one backend.** Without it the worker resolves `implicit`
  (`process_exec.rs:297`), so A-architect-r1-7 and A-engineer-r1-2 are conditions for me.
  A-restact-expert-r1-4 puts the conformance check on the process-isolation leg, which is exactly
  where that fail-open would show.
- **On #371 and auto-create:** I am indifferent to whether #371 is a prerequisite or lands in
  the same change, provided no release ships the guard with #371 open.

### C3.3 / C3.4: the Fs index and probe errors
- **I accept A-architect-r1-4's Fs text,** and drop my Phase-1 bullet about refreshing the cache,
  since the cache already exists.
- **I prefer the store fix under the cross-process lock.** The Architect notes that `GET /v1`
  shares the defect.
- **The named residual is acceptable as the fallback.**
- **No one contests that a probe error fails closed.** It is the #205 class, and the AI Expert
  makes it a condition too.

### C4.1 / C4.2: surfacing and the detail
- **I support A-engineer-r1-4 and A-restact-expert-r1-5.**
- **A commit-time discard reported as success is an integrity surprise to the caller**, not an
  authority leak. The tested `warning:` line suffices.
- **One detail text, owned by the DX Expert** (A-dx-expert-r1-1 / A-ai-expert-r1-2), with one
  constraint from me: if Form 1 of the bound is adopted, the same text covers both causes.
- **The operator-log format in A-dx-expert-r1-5 meets A-security-expert-4,** provided the target
  is the operator's log and never reaches responses, guest-visible errors or span attributes.

### C5: the token
- **A token advertised unconditionally makes D5's client fallback trust a signal that means
  nothing.** So the trigger on the resolved mode (A-architect-5, A-engineer-4, A-dx-expert-r1-2)
  is a security condition, not just accuracy.
- **On X4, the `object-binding` divergence:** I agree with the REST:ACT Expert that it should be
  resolved toward the registry.
- **A-engineer-5 / A-engineer-r1-2 are sound.** With no authentication configured, every writer
  is `anonymous`, so the guard is vacuous. Skipping it is honest only with A-restact-expert-r1-6(j)
  in the draft, so that the token is never advertised where the guard is skipped.

### C6: the operator exemption
Five of six members now converge on one text: A-architect-r1-6, A-engineer-r1-9, A-ai-expert-r1-4,
and A-dx-expert-5 subsumed. I restate it as A-security-expert-r1-4 so that the tally has one item.
E11 (#285 fixed in batch 1) satisfies its ordering condition.
- **Bootstrap.** I accept A-architect-r1-6 and A-dx-expert-6: host bootstrap is not exempt and
  takes ADR-0085 D3's degrade path, with a boot warning.
- **Host-internal restore, reset and replication writes never reach the guard**
  (A-restact-expert-r1-2). That is safe because they reproduce state that a principal-level check
  already admitted.

### C7: no dispatch-time consent
- **M7 stays conditional on A-security-expert-r1-1.** The REST:ACT Expert reached the same place
  from F2 and draft:1319-1320.
- **With (a) to (d) in force, dispatch stays untouched**, which is what the other five wanted.

### C9: shadowing
**The REST:ACT Expert is right on scope.** The draft's §path-scoped-tokens does not forbid
invocation, so "a sub-token cannot invoke verbs" is a reference-host fact (ADR-0092 D4.3), not
draft text.
- A-ai-expert-r1-6 already carries everything my A-security-expert-8 asked for:
  - the read-only delegated grant as the mitigation;
  - the honest "no mitigation where `delegated-tokens` is not advertised";
  - the sub-token fact placed in D9 as a host fact.
- I withdraw A-security-expert-8 in its favour, together with A-restact-expert-r1-9 and
  A-ai-expert-7 (file S5).
- **A-ai-expert-8's connector-spend point is a denial-of-wallet path.** It belongs in H5.

### C10: sealing
- **The deferral form is agreed:** A-restact-expert-10, A-dx-expert-10 and A-engineer-15.
- **My A-security-expert-9 survives as phase-2 review requirements,** together with
  A-architect-12 and A-ai-expert-10.
  - Phase 2 must not start before A-security-expert-r1-1 merges.
  - A seal requires an owner-only code ACL.
  - A non-owner replacement clears the seal.
- **A-architect-12(b) is the most important of these.** A seal offered where the guard is
  inactive protects nothing.

### C11: the audit
- **The Architect's A-architect-r1-9 states my requirement as a rule,** so I withdraw
  A-security-expert-7 in its favour: operators can see D8's flips before 4b serves.
  - Either route satisfies the rule: a background run one release ahead, or `=only` before bind.
  - A-engineer-r1-6's exit codes (0 clean, 3 findings, 1 failed) and A-dx-expert-r1-3's name and
    line format are both fine.
- **Item 3 (A-security-expert-10) is now a condition for three members.** With A-architect-r1-3(f),
  a non-subtree reown also moves anchored definitions. Until Chris rules on that amendment to
  ADR-0111, the remediation text must say `subtree: true`.

### C12: the parent-authority rule
- **A-restact-expert-r1-10, A-ai-expert-r1-8 and A-architect-r1-11 converge on the issue's content:**
  - flow 6 as the trigger;
  - flow 1 as the consent case;
  - the creation-admission function as the plug-in point;
  - "a `write` grant never admits a new ancestor".
- **My one addition is in Out-of-motion 1:** consent has to come from the descendants' owner, and
  the issue must list what that consent hands over.

### Restact-expert out-of-motion 1: refusing a coupled DELETE that has foreign descendants
- **It fails closed for authority, so it is acceptable.**
- **But it hands a squatter a veto.** A leaf planted under an unmarked X pins X against its own
  owner's delete.
- **It does not replace A-security-expert-r1-1(a).** An anchor deleted with no foreign objects
  below it still leaves its pattern definitions behind.
- **I prefer cascade plus operator recovery.** If it is pursued, it needs an operator override.

## Stance changes

1. **The PG predicate: escaped `LIKE` becomes `~>=~`/`~<~`.** Memo A, A1.3 and adjacent fact 4:
   `LIKE $1` loses the index under generic plans, so it is an availability lever.
   A-security-expert-2 is withdrawn.
2. **The bound's refusal (new).** In Phase 1 I let the bound carry "a detail that names only the
   bound". With a walk cap, that is an exact position oracle (E8/C3.2 above). I was wrong, and
   every colleague's variant inherited the flaw. A-security-expert-r1-3(c) replaces it.
3. **K: I accept the Engineering Expert's 10,000 host constant**, validated by the bench, because
   the listing already carries the same timing class at the same scale. In Phase 1 I implied K
   should be small.
4. **The exemption over definitions: I narrow (c) to orphans** (A-architect-r1-3). A definition
   whose anchor its owner holds adds no authority beyond the anchor object.
5. **The A-1 fallback: the dispatch-time anchoring check is withdrawn** (the Architect's
   coherence argument). The fallback, if Chris declines the ADR-0030 reversal, is a delete-time
   refusal.
6. **A-1(b) is scoped to coupled modes.** Under `implicit`, counting definitions would give every
   deployer a creation veto for no gain.
7. **The explicit operator signal moves from recommended to required on the reference host,**
   following A-engineer-r1-9 and the E10 precedent. It stays out of the draft.
8. **The creation predicate: I concede A-architect-r1-2** (`was_created` plus an explicit
   `creates: bool`).
9. **The audit: either route of A-architect-r1-9 satisfies me.** A-security-expert-7 is withdrawn
   in its favour.
10. **The shadowing mitigation: A-security-expert-8 is withdrawn** in favour of A-ai-expert-r1-6
    and A-restact-expert-r1-9. The sub-token sentence is host fact, not draft.
11. **The nearest-ancestor admission is now verified,** where in Phase 1 it was untested. It is safe
    only under D8-primary and only over foreign objects, not definitions (A-security-expert-r1-7).
12. **E1 is a new position, not in Phase 1.** D1 stays, with no carve-out, and a stackumi
    downstream note (A-security-expert-r1-6).

Not changed:
- D1 as written;
- no kill switch (D7);
- REOWN `sub:`-only as the exemption source;
- M7 conditional on the anchored-definition closure;
- opposition to refusing overlaps at deploy;
- 409.

## Amendment revisions

**Withdrawn:**
- A-security-expert-1, replaced by r1-1;
- A-security-expert-2, replaced by r1-2;
- A-security-expert-3, replaced by r1-3;
- A-security-expert-5, replaced by r1-4;
- A-security-expert-7, in favour of A-architect-r1-9;
- A-security-expert-8, in favour of A-ai-expert-r1-6, A-restact-expert-r1-9 and A-ai-expert-7.

**Kept unchanged:** A-security-expert-4, -6, -9 (as phase-2 review requirements), -10 and -11.

**A-security-expert-r1-1 (replaces A-1; blocking; D1, D2, D6, D11, draft §Object Binding).
Definitions never outlive their anchor's ownership.**
- **Anchor.** A definition's anchor is `registry::concrete_ancestor(route)` (`registry.rs:547`),
  the function the coupled deploy gate already uses (`management.rs:350`). The gate, (a), (b), the
  reown selection and audit item 3 use only this function (A-architect-r1-3(g)).
- **(a) Cascade.** Under a coupled mode, `DELETE /v1/X` also removes every definition anchored at
  X, under ADR-0030's fail-closed precheck.
  - The draft text is A-restact-expert-r1-7.
  - The ADR records the reversal of ADR-0030's exact-path choice for Chris's ruling.
  - Its implementation is A-engineer-r1-8 (`Registry::verbs_anchored_at`), which may ship as its
    own step after that ruling. Until then the docs state the gap.
  - If Chris declines: a coupled `DELETE /v1/X` is refused (409) while any definition anchored at X
    is owned by someone other than the deleter. That is also a draft change.
- **(b) Probe.** Under a coupled mode, the D1 probe counts as foreign every non-native definition
  anchored at X or below it whose owner (`dv.policy.owner`) is not P. It walks the in-memory
  registry beside the store probe and counts toward K (A-engineer-r1-8).
- **(c) Exemption.** The operator exemption does not cover an orphan definition, meaning one whose
  anchor is absent or owned by someone other than the definition's owner. A definition whose anchor
  exists and is owned by its owner is covered as its anchor object is (A-architect-r1-3(c)).
- **(d) Auto-create.** A failed materialization rolls the deploy back and returns the error
  (A-engineer-8 text, replacing `management.rs:1026-1046`'s warn).
- **(e) Residual H1b.** Definitions orphaned before the upgrade, anchored at an absent ancestor,
  are not caught when a leaf is created below their anchor.
  - Audit item 3 lists them.
  - The runbook removes them through reown with `subtree: true`, or through A-architect-r1-3(f)
    if Chris approves it.
- **(f) Tests.**
  - The Phase-1 F2 nine-step sequence in `scripts/object-binding-test.sh`, on both backends, and
    in-process and under `RESTACT_ISOLATION=process`.
  - A probe cell in which a foreign orphan below X refuses creation.
  - An `implicit`-plus-inheritance cell in which a foreign pattern does not refuse it.

**A-security-expert-r1-2 (replaces A-2; blocking; D3 PostgreSQL).**
- **SQL and test plan.** Adopt A-engineer-r1-1's bytewise pattern-operator SQL and test plan, or
  A-architect-r1-5's equivalent, with the owner predicate `(attrs->>'$owner') IS DISTINCT FROM $3`
  (A-security-expert-6).
- **Rationale.** Delete "never `LIKE`" and state the generic-plan reason.
- **Required tests.**
  - The collation rows on the stock image.
  - The `EXPLAIN (FORMAT JSON)` plan-shape assertion, under both literal and
    `plan_cache_mode = force_generic_plan`.
  - Names under `pg_a_ancestry_*`, so that `ci.yml:498`'s filter runs them under
    `RESTACT_TEST_REQUIRE_PG=1`.

**A-security-expert-r1-3 (replaces A-3; D3 robustness; (a) and (c) blocking).**
- **(a)** A probe error refuses the write as a store error (503 per the #205 work). It is never
  read as "no foreign descendant".
- **(b)** The probe never reads a worker's per-invocation snapshot. The Fs `objects.json`
  interleave is fixed under the cross-process lock, or named as a residual (A-architect-r1-4,
  A-engineer-2).
- **(c) Bound.** The walk is bounded by K: a host constant of 10,000, validated by A-engineer-9's
  bench, with the visited count on the write span (A-engineer-r1-3). Exhaustion refuses fail-closed
  and writes the operator-log line naming the bound. **What the caller observes at the bound must
  not depend on where other principals' rows sort.** One of two forms:
  - **Form 1:** the refusal is identical to a found claim: the same status, `restact_code` and
    detail. The single detail does not assert existence, for example "cannot create 'X': the
    server cannot confirm that no other principal's objects exist below it …". The DX Expert owns
    the final copy.
    - The draft replaces A-restact-expert-r1-6(i) with: "A server MAY bound the work it spends on
      this check. A creating write whose check reaches the bound is refused as if such an object
      existed, and the refusal MUST NOT reveal which of the two occurred."
  - **Form 2:** the bound is decided on P's own descendants only. Refuse when P owns at least K
    objects under `X/`, counted without reference to other principals' rows. On PG this uses an
    `((attrs->>'$owner'), object_path text_pattern_ops)` index with equality on the owner.
    - A distinct code and detail are then permitted, and A-restact-expert-r1-6(i) stands as
      written.
  - Mixing the forms is not allowed: a walk cap whose exhaustion reads differently from a claim
    is the oracle.
- **(d) Residual H4b.**
  - "The probe's latency grows with the creator's own descendants that sort before the first
    foreign one, and a creator can plant rows to amplify that difference and locate foreign paths
    by bisection."
  - "K bounds the amplification. The class is the same as the listing's ACL post-filter
    (`data.rs:845`, `:976-987`) and is tracked beside #291."

**A-security-expert-r1-4 (replaces A-5; blocking; M6). One exemption text, reconciling
A-architect-r1-6, A-engineer-r1-9, A-restact-expert-1 and A-ai-expert-r1-4.**
- **Source.** `RESTACT_ADMIN_REOWN`'s `sub:`-only matchers (`parse_reown_matchers`). If it is
  unset, there is no exemption. This is D7's last sentence.
- **Predicate.** `reown_sub_match && sub_scope.is_none() && delegation.is_none()`, computed once
  at the data-plane write and deploy/auto-create edges.
  - It is passed as an explicit argument to the creation-admission function (A-architect-3), as
    the origin enum `Request { operator_exempt }` against `VerbFrame`.
  - It is never a `Principal` field and never thread-local, and it is never derived in the exec,
    store or worker path.
  - Every verb frame passes the `VerbFrame` variant: wasm, script, native, embedder route, hook,
    and an accessor-dispatched operator write.
- **Signal.** On the reference host the predicate also requires the explicit request signal
  (A-engineer-r1-9, A-ai-expert-r1-5); Chris names it. It is not a draft requirement.
- **Audit.** Each exempted create writes `ancestor-claim: exempt create …` to the operator log
  (A-dx-expert-r1-5, A-ai-expert-r1-4).
- **Ordering.** It ships after #285's fix (E11: batch 1).
- **Draft.** Use A-restact-expert-1's restriction text: never a role, group, scope, claim,
  `public` or `owner` matcher; never anonymous, path-scoped or delegated; direct requests only.
- **Tests.** The A-engineer-r1-9 cells: an `onCreate` hook's own creating write is refused, and a
  delegated, sub-scoped or accessor-dispatched operator is refused. Plus A-ai-expert-r1-4's
  verb-frame cell, and one conformance check on `conf-operator`.

**A-security-expert-r1-5 (new; replaces nothing; Residual).** Record H7b (A-architect-r1-8) with
this sentence: "the window gives a creator nothing beyond H2, because creating X earlier, which
D1 always allows, reaches the same state; no ancestor lock is taken."

**A-security-expert-r1-6 (new; the Downstream section; extends A-restact-expert-r1-3,
A-engineer-r1-7, A-dx-expert-r1-4 and A-ai-expert-r1-1).** The stackumi entry adds a security note.
These are recommendations to stackumi:
- **The current exposure.** In both orders, the agent owns the ancestor of its own restraint
  objects. Under strict binding that lets it deploy `<anchor>/{id}:…` patterns and hooks covering
  them (`management.rs:350-368`). A verb of that name invoked on a restraint path by the
  workspace owner or the steward runs the agent's code with the invoker's authority.
- **The structural remedy.** Keep restraints outside the agent-owned subtree, or make the anchor
  owner-owned and grant the agent through `prop:principal`.
- **Until then.** Stackumi invokes no verb by name under an agent anchor except the ones it
  deployed itself, and uses a read-only delegated grant for any read there.
- **Keep the existing check.** The `requireOwned` checks (`builderSetup.ts:343-377`) stay in the
  reordered flow.

**A-security-expert-r1-7 (new; D1; conditions on A-architect-r1-10 or any nearest-existing-
ancestor admission).**
- **(a)** It takes effect only where D8's left-to-right order is the primary precedence (step 4b,
  or A-engineer-r1-5's step 1a when 1a is D8 itself). Under literal-count-first ranking it gives P
  new wins over Q's definitions (E1 response above).
- **(b)** It admits over foreign objects only. A foreign definition found by
  A-security-expert-r1-1(b) refuses regardless.
- **(c)** The ancestor's ownership is compared by type: an ownerless ancestor is owned by no one
  (as A-architect-r1-10 says).
- **(d)** The clause permitting an implementation to evaluate it before the probe is kept.

## Out-of-motion proposals

1. **For the M12 issue: an in-band consent primitive.** Flow 1 is its test case.
   - **The mechanism.** The descendants' owner records a pre-authorization naming P and the absent
     path X: a `create` grant on X. The creation-admission function honours it in place of the
     probe's refusal.
   - **Disclosure.** The grant's documentation must list what it hands over: pattern definitions
     and hooks over the grantor's objects under a coupled mode, anchor governance, and inherited
     properties.
   - **Scope.** It should be revocable before use and consumed by the creation.
   - **What never counts as consent.** A governed-creation `write` grant.
2. **A covering index, for the Engineering Expert to bench.** An expression index
   `((attrs->>'$owner'), object_path text_pattern_ops)` makes Form 2's own-row count an index
   range scan. It would also let a later phase take the probe's per-row cost off detoasting
   `attrs`, which memo C puts at 9–13 µs per row. Memo A, A4 shows the split `< P`/`> P` predicate
   is not a general answer, because the planner picks a sequential scan.
3. **An HTTP sibling of #291 that #291's text does not name.** File it, or append it to #291.
   - **The mechanism.** On the candidate-scan cap, `query_objects_capped` sets the continuation
     cursor to the last *examined* row, readable or not (`data.rs:976-987`, `:1047`).
     `list_objects_op` returns that path verbatim as `nextPageToken` (`object_list.rs:129`).
   - **The attack.** Any authenticated caller pages `GET /v1?pageSize=1&pageToken=<s>`. Whenever
     fewer than two readable rows sit among the next 10,000 examined after `<s>`, the response
     carries the path of the 10,000th examined row, which in that case is almost always one the
     caller cannot read. Bisecting `<s>` enumerates hidden paths. The prize is the names of the
     objects the caller cannot read, in any store with runs that long.
   - **The fix.** #291's sealed-cursor option fixes it on both surfaces. The HTTP token is not
     part of the WIT, so it can be sealed or resumed opaquely without waiting on the WIT decision.
     (I read the code; I did not run it.)
4. **Stackumi layout (non-voting, restated from E1).** Keep an agent's restraints out of any
   subtree the agent owns. ADR-0118 makes this visible, but did not cause it.

## Final votes

Motions:
- M1: approve-with-conditions: A-security-expert-r1-1, A-architect-r1-1 (or A-restact-expert-r1-1), A-architect-r1-2, A-security-expert-6, A-restact-expert-r1-3, A-security-expert-r1-6, A-security-expert-r1-7 (if any nearest-ancestor admission is adopted)
- M2: approve-with-conditions: A-architect-3, A-security-expert-4, A-architect-r1-7, A-engineer-r1-2
- M3: approve-with-conditions: A-security-expert-r1-2, A-security-expert-r1-3
- M4: approve-with-conditions: A-engineer-r1-4, A-dx-expert-r1-1, A-security-expert-4, A-security-expert-r1-3 (the bound's caller-visible form), A-restact-expert-r1-5
- M5: approve-with-conditions: A-architect-5, A-engineer-r1-2, A-restact-expert-r1-4, A-restact-expert-r1-6 (parts (g) and (j))
- M6: approve-with-conditions: A-security-expert-r1-4
- M7: approve-with-conditions: A-security-expert-r1-1, A-restact-expert-r1-7
- M8: approve-with-conditions: A-engineer-r1-5, A-architect-r1-9, A-architect-11, A-restact-expert-r1-8, A-ai-expert-r1-9
- M9: approve-with-conditions: A-ai-expert-r1-6, A-restact-expert-r1-9, A-ai-expert-7
- M10: approve-with-conditions: A-restact-expert-10, A-security-expert-9, A-architect-12
- M11: approve-with-conditions: A-security-expert-10, A-architect-r1-9
- M12: approve-with-conditions: A-restact-expert-r1-10
- M-final: approve-with-conditions: A-security-expert-r1-1, A-security-expert-r1-2, A-security-expert-r1-3 (parts (a) and (c)), A-security-expert-r1-4, A-architect-r1-7 (without these the guard fails open against orphaned definitions, on PG, through the exemption, on the isolation worker, or leaks foreign paths at its bound); A-security-expert-r1-7 if any nearest-ancestor admission is adopted

My amendments:
- A-security-expert-4: approve
- A-security-expert-6: approve
- A-security-expert-9: approve (as phase-2 review requirements)
- A-security-expert-10: approve
- A-security-expert-11: approve
- A-security-expert-r1-1 through A-security-expert-r1-7: approve

Architect:
- A-architect-1: approve (superseded by A-architect-r1-1)
- A-architect-2: approve (superseded by A-architect-r1-2)
- A-architect-3: approve
- A-architect-4: approve
- A-architect-5: approve
- A-architect-6: approve (superseded by A-security-expert-r1-4)
- A-architect-7: approve (superseded by A-architect-r1-5)
- A-architect-8: approve (superseded by A-architect-r1-4)
- A-architect-9: approve
- A-architect-10: approve
- A-architect-11: approve
- A-architect-12: approve
- A-architect-13: approve (superseded by A-architect-r1-9)
- A-architect-14: approve
- A-architect-r1-1: approve
- A-architect-r1-2: approve
- A-architect-r1-3: approve
- A-architect-r1-4: approve-with-conditions: A-security-expert-r1-3
- A-architect-r1-5: approve-with-conditions: A-security-expert-r1-3
- A-architect-r1-6: approve
- A-architect-r1-7: approve
- A-architect-r1-8: approve-with-conditions: A-security-expert-r1-5
- A-architect-r1-9: approve
- A-architect-r1-10: approve-with-conditions: A-security-expert-r1-7
- A-architect-r1-11: approve-with-conditions: A-security-expert-r1-6

Engineering Expert:
- A-engineer-1: approve (superseded by A-engineer-r1-1)
- A-engineer-2: approve
- A-engineer-3: approve
- A-engineer-4: approve
- A-engineer-5: approve-with-conditions: A-restact-expert-r1-6
- A-engineer-6: approve
- A-engineer-7: approve (superseded by A-security-expert-r1-4)
- A-engineer-8: approve
- A-engineer-9: approve-with-conditions: A-security-expert-r1-3 (its span and bench stand; "no cap" does not)
- A-engineer-10: approve
- A-engineer-11: approve-with-conditions: A-restact-expert-r1-4
- A-engineer-12: approve (superseded by A-engineer-r1-5)
- A-engineer-13: approve (superseded by A-engineer-r1-6)
- A-engineer-14: approve
- A-engineer-15: approve
- A-engineer-r1-1: approve-with-conditions: A-security-expert-r1-3 (its exhaustion row is for the operator log only)
- A-engineer-r1-2: approve
- A-engineer-r1-3: approve-with-conditions: A-security-expert-r1-3 (replace "its own detail" with Form 1, or use Form 2)
- A-engineer-r1-4: approve-with-conditions: A-security-expert-r1-3
- A-engineer-r1-5: approve-with-conditions: A-security-expert-r1-7
- A-engineer-r1-6: approve
- A-engineer-r1-7: approve-with-conditions: A-security-expert-r1-6
- A-engineer-r1-8: approve
- A-engineer-r1-9: approve
- A-engineer-r1-10: approve (weighed lightly)

REST:ACT Expert:
- A-restact-expert-10: approve
- A-restact-expert-r1-1: approve
- A-restact-expert-r1-2: approve
- A-restact-expert-r1-3: approve-with-conditions: A-security-expert-r1-6
- A-restact-expert-r1-4: approve
- A-restact-expert-r1-5: approve
- A-restact-expert-r1-6: approve-with-conditions: A-security-expert-r1-3 (part (i) holds only with Form 2)
- A-restact-expert-r1-7: approve
- A-restact-expert-r1-8: approve
- A-restact-expert-r1-9: approve
- A-restact-expert-r1-10: approve

DX Expert:
- A-dx-expert-1: approve
- A-dx-expert-2: approve
- A-dx-expert-3: approve (superseded by A-dx-expert-r1-1)
- A-dx-expert-4: approve
- A-dx-expert-5: approve (subsumed by A-security-expert-r1-4)
- A-dx-expert-6: approve
- A-dx-expert-7: approve
- A-dx-expert-8: approve
- A-dx-expert-9: approve
- A-dx-expert-10: approve
- A-dx-expert-11: abstain
- A-dx-expert-r1-1: approve-with-conditions: A-security-expert-r1-3
- A-dx-expert-r1-2: approve
- A-dx-expert-r1-3: approve
- A-dx-expert-r1-4: approve-with-conditions: A-security-expert-r1-6
- A-dx-expert-r1-5: approve
- A-dx-expert-r1-6: object: there is no object-count quota and a refused create is unmetered while it holds X's lock (A-engineer-r1-3's evidence), so an unbounded walk is a free amplifier; and its "if a cap" branch, a refusal distinct from the claim, is the exact position oracle described under E8/C3.2
- A-dx-expert-r1-7: approve
- A-dx-expert-r1-8: approve
- A-dx-expert-r1-9: approve

AI Expert:
- A-ai-expert-1: approve (subsumed by A-security-expert-r1-4)
- A-ai-expert-2: approve (superseded by A-ai-expert-r1-4)
- A-ai-expert-3: approve (superseded by A-ai-expert-r1-5)
- A-ai-expert-4: approve (superseded by A-ai-expert-r1-2)
- A-ai-expert-5: approve
- A-ai-expert-6: approve (superseded by A-ai-expert-r1-6)
- A-ai-expert-7: approve
- A-ai-expert-8: approve
- A-ai-expert-9: approve (superseded by A-ai-expert-r1-7)
- A-ai-expert-10: approve
- A-ai-expert-11: approve (superseded by A-ai-expert-r1-8)
- A-ai-expert-r1-1: approve-with-conditions: A-security-expert-r1-6
- A-ai-expert-r1-2: approve-with-conditions: A-security-expert-r1-3 (the exhaustion variant must be Form 1's shared text)
- A-ai-expert-r1-3: approve
- A-ai-expert-r1-4: approve
- A-ai-expert-r1-5: approve (required on the reference host via A-security-expert-r1-4)
- A-ai-expert-r1-6: approve
- A-ai-expert-r1-7: approve
- A-ai-expert-r1-8: approve
- A-ai-expert-r1-9: approve
