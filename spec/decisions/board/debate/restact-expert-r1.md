# REST:ACT Expert — debate round 1

## Responses

### E1: stackumi's flows under D1 (C1.1)

**The case for keeping D1 as written.**
- **Flows 1 and 2 create a child before its container.** In flow 1 the owner writes
  `${anchor}/counters` and the rest before the agent's anchor exists (memo C, C1(c)1). In flow 2
  `threadPost` claims `threads/<tid>/m/<n>` before it creates the thread root (C1(c)2). No true
  hierarchy in memo B's sample admits that order: POSIX, WebDAV, ZooKeeper, GCP folders, DNS and
  HNC all require the parent first (B2, "Is 'the parent must exist…' dominant"). The M12 end state
  would forbid it as well. Stackumi's order conflicts with D1 and also with every successor rule
  the board has discussed.
- **The guard cannot tell a consented ancestor from a squatter, and should not try.** In flow 1 the
  agent ends up owning the anchor above the owner's `counters`, `consents`, `outbox` and
  `budget/*` objects. The born-with-agent plan forbids the agent from writing exactly those objects
  (stackumi `docs/plans/2026-10-12-born-with-agent-plan.md:498`, W5). Owning an ancestor still gives
  the agent hooks, inherited verbs and anchor governance over them. Accessor dispatch is off on
  stackumi (memo C, adjacent fact 1), but hooks, inherited verbs and anchors are not. That is the
  #292 authority, and D1 exists to require consent for it.
- **Nothing breaks until stackumi bumps.** Stackumi pins restact by rev and records each bump in
  `docs/host-changes.md`, so the remedies can land together with the bump.

**The case against.**
- **The order looks deliberate.** My inference from W5 (plan:498) is that the owner claims the
  ledger slots first so the agent cannot. With the anchor created first, the agent holds editor
  through the root grant (plan:274-276) and could create its own `${anchor}/counters` before the
  owner's finisher runs. Reordering therefore costs stackumi a new check. The finisher already
  refuses an anchor that is not agent-owned (plan:296, F6); it would also have to refuse when a
  ledger child is not owner-owned.
- **Workspaces already "joining" at bump time stay stuck after a reorder.** Their owner-owned
  children already exist, so the agent's anchor stays refused until those children are removed
  (inference).
- **A stock stackumi deploy has no in-band recovery** (E2). Its Helm chart hard-codes its
  environment with no passthrough (memo C, C2: `deployment-host.yaml:204-287`, `values.yaml:181`),
  so configuring any operator needs a chart change.
- **Flow 6 is a real availability regression.** Workspace names are human-chosen, public and
  enumerable (C1(b)). `ws` is deliberately unmarked (C1(a)), so a stranger can write
  `ws/<name>/x` with its own `$policy`, which ADR-0085 D1 rule 2 admits as self-anchoring. Under D1
  that plant denies the name, and nobody can clean it up.
- **D1 is novel.** No sampled system refuses a parent because of who owns its children (E3). Prior
  art therefore cannot vouch that a second implementation will read the rule the same way.

**Verdict: D1 survives E1.** I checked the one restact-side admission that would rescue flow 1:
- **The rule.** Admit P when every foreign descendant is owned by the owner O of X's nearest
  existing ancestor, and that ancestor's governing policy admits P's write.
- **Flow 1 passes it.** O is the workspace owner, and the root grant makes the agent an editor.
- **So does a squat inside a shared workspace.** An editor bob could create `ws/1/pages` above
  alice's existing pages and bind hooks and inherited verbs over them. That is the existing-object
  guarantee D1 exists to give, removed inside every shared workspace. A `write` grant is not
  consent to run code under the grantor's authority.
- **Keyed on a dedicated `create` grant instead, it is M12's design, not phase 1's** (see
  A-restact-expert-r1-10).

So the rule stays, and the cost is stated: A-restact-expert-r1-3 puts all six flows in the ADR, and
a stackumi issue is filed before the phase-1 PR merges. Flow 6 is the cost I weigh most. It is H3 in
concrete form, and it is the reason M12 needs a named trigger.

**Option (b), my A-restact-expert-6.** The facilitator's fact check is correct. Flow 1's nearest
existing ancestor is `ws/<w>`, owned by the workspace owner, so my admission does not apply. It
rescues none of E1's six flows:
- flows 2, 5 and 6 have a nearest ancestor owned by someone else;
- flows 3 and 4 are roots or agent anchors.

Its safety argument also depends on D8, and Security has not verified it. I withdraw the admission
clause from phase 1 and send it to the M12 issue as a design input, where it is the special case of
an owner granting `create` to itself.

**Option (c), moving M12 into scope.** This would not rescue flows 1 and 2, because a
parent-must-exist rule refuses their order as well. It would close flow 6, but it would also break
every leaf-first client (ADR Q1(d)). Keep M12 out of scope and give it a trigger.

### C1.2: the invariant
- **I concede to the Architecture Expert's A-architect-1.** My wording, "the chain … fixed at its
  birth", is too strong: D1 lets an object's own owner create ancestors above it later.
- **Security's F2 shows a gap in both wordings.** Definitions can outlive the object that
  justified them.
- **The fix.** A-restact-expert-r1-1 merges the two wordings and adds the definition clause.

### C1.3: A-security-expert-1, anchored definitions
I support it. My lens adds three standard-side reasons.
- **The draft already ties a pattern verb to its anchor at deploy.** Deploy authority for
  `counters/{id}:verb` is tested against `counters` (draft:525-529). Deletion, though, treats
  pattern verbs as belonging "to other objects" (draft:545-546). The two rules contradict each
  other.
- **The ownership section is broken by the same gap.** Draft:1319-1320 says a re-created resource
  "inherits nothing of the old one's ownership or code". Security's live sequence (F2, steps 5-9)
  falsifies this for pattern definitions.
- **The alternative is worse.** The other route to M7 is Security's dispatch-time anchoring check:
  a lookup on every resolution, plus a second rule at dispatch. That contradicts M7/D6's "dispatch
  untouched". Fixing it at DELETE time keeps one creation/deletion seam.

Part (a) reverses ADR-0030's `verbs_on_exact_path` choice (`0030:83-90`, pinned by
`registry.rs:826`). That reverses an accepted ADR, so Chris rules on it.
A-restact-expert-r1-7 supplies the exact draft edit. It gates the new cascade on
`ancestor-creation-guard`, so an older coupled server stays compliant with the old text.

On (b), the probe also counting orphaned definitions: it protects a would-be creator of the anchor
(carol), but not a leaf creator under an absent anchor (alice). That remaining case is an H1-class
residual that only the audit finds (A-security-expert-10, item 3).

### C1.4 and C1.5: the creation predicate and ownerless descendants
- **A-architect-2 and A-engineer-3 are complementary.** The architect gives the definition (no
  stored state before this write), and the engineer gives the mechanism (an explicit
  `creates: bool`). Adopt both.
- **A-security-expert-6's typed comparison.** Reserving `anonymous` (#276) already closes the
  collision, but `IS DISTINCT FROM` with no coalesce makes "ownerless counts as foreign" true by
  construction. Adopt it.

### C2: placement, the worker switch and auto-create
- **Placement.** A-architect-3 and A-security-expert-4 (last refusal, inside the object lock) are
  the host-side counterpart of the ordering sentence I proposed for the draft (A-8(f), now
  r1-6(f)). Without a stated order, two compliant servers can disagree on whether an unauthorized
  caller sees 403 or 409.
- **The worker switch (A-architect-4).** This is a backend-parity requirement, and I make it a
  condition. The isolation worker cannot derive the binding mode (`process_exec.rs:297`), so a
  guard that fails open only on `RESTACT_ISOLATION=process` breaks the both-backends rule.
- **Auto-create.** A-engineer-8, A-architect-10 and A-security-expert-1(d) subsume my A-11, which
  I withdraw. Whether #371 is fixed first or in the same change makes no normative difference.

### C3: the probe
- **I concede the predicate to the Engineering Expert and the Architect.** Under a generic plan,
  `LIKE $1` falls back to a sequential scan, while `~>=~ $1 AND ~<~ $2` keeps the index (memo A,
  A1.3; adjacent fact 4). sqlx statements are persistent and named, so generic plans do happen
  (A1.3). Adopt A-engineer-1. I withdraw A-4.
- **The bound on the walk (C3.2).** I weigh it lightly, but it has a normative edge. A fail-closed
  cap (A-security-expert-3(c)) would refuse a creation where no foreign descendant may exist. That
  refusal must not carry `ancestor-claim`, and the draft must allow it, or two servers will refuse
  differently with no way to tell why. A-restact-expert-r1-6(i) states this. With that, I accept
  either the cap or A-engineer-9's measure-first approach.
- **The Fs index loss (C3.3).** The loss happens only on Fs under process isolation, so the
  guarantee differs between backends. I prefer merging under the cross-process lock (A-engineer-2,
  first option) and accept a named residual as the fallback.

### C4: the refusal

**Keep 409, despite E7. The case for 400 or FAILED_PRECONDITION:**
- Google maps "rmdir on a non-empty directory" to FAILED_PRECONDITION, which is HTTP 400 (memo C,
  C6).
- RFC 9110 §15.5.10 describes 409 as "might be able to resolve … and resubmit", and the caller
  cannot resolve this alone.

**The case against, which I find stronger:**
- **The draft already uses 409 for this kind of state.** `property-final` is a 409 the caller can
  never resolve (draft:2228), and `object-binding` is a 409 that means "create it first"
  (draft:2236). WebDAV uses 409 for namespace state (RFC 4918 §9.7.1, ADR Q1(d)).
- **400 means malformed input in the draft** (`invalid-input`, `invalid-filter`,
  `invalid-component`). It would misclassify a well-formed request.
- **Retryability belongs in the `restact_code` and the detail.** The draft also already has a slot
  for Google's class, the optional `restact_grpc_code` (draft:2245-2247).

**Reaching the verb (C4.1).** A-dx-expert-1, A-dx-expert-2 and A-engineer-6 cover the host side
of my A-3. What remains is the draft sentence. As written, the proposed MUST ("refuse … with 409")
cannot be met at a commit-time drop, where the 2xx response is already built. I keep that sentence
as A-restact-expert-r1-5.

**The detail text (C4.2).**
- A-dx-expert-3 and A-ai-expert-4 are compatible. The DX Expert should own the copy.
- The draft needs only a SHOULD, which RFC 9110 §15.5.10 itself asks for: say that resubmitting
  unchanged will not succeed. That is A-restact-expert-r1-6(h).

### C5: the token
- **The trigger (C5.1).** I accept A-architect-5's draft wording ("whenever its advertised
  object-binding mode is `auto-create` or `strict`, or it advertises
  `object-policy-inheritance`"). Under the registry's own definition of `object-binding` ("a
  coupled object-binding mode … is in effect", `feature-tokens.md:57`), it means the same as the
  ADR's text. It is more robust, because `objectBinding` is a MUST member of discovery
  (draft:2252-2254), while the token is optional.
- **The registry is right and the host is wrong.** Restact advertises the token in every mode
  (`discovery.rs:96`), and OBJBIND-01 accepts that (`conformance/src/main.rs:993`). The divergence
  issue (X4) should be resolved toward the registry unless Chris rules otherwise. Changing the
  registry to fit `discovery.rs:96` would be the draft following the implementation.
- **Conformance in CI (C5.2).** I accept the Engineering Expert's cost argument against a third leg
  (A-engineer-11). But "one existing leg" has to name which one. If it is the in-process leg, the
  check never runs on the backend where A-architect-4's fail-open would show.
  A-restact-expert-r1-4 puts inheritance on the process-isolation leg, adds
  `RESTACT_CONFORMANCE_REQUIRE_FEATURES`, and leaves the in-process leg as the baseline posture.
  `conformance-test.sh` already pins `implicit` because the suite deploys onto absent objects
  (`:135`, restact#282), so inheritance is the only way to turn the guard on there.

### C6: the operator exemption
- **The matcher (C6.1).** The REOWN `sub:`-only list now has five of six members' support
  (A-architect-6, A-security-expert-5, A-engineer-7(a), my A-1). The DX Expert's "never through
  `public`" holds automatically under it.
- **New evidence for REOWN: both conformance legs already set it.** Each sets
  `RESTACT_ADMIN_REOWN=sub:conf-operator` and passes `RESTACT_TOKEN_OPERATOR`
  (`scripts/conformance-test.sh:128,138,143`). So the exemption's MUST NOT (no exemption for
  verb-tier writes the operator causes) can be conformance-tested with no new plumbing. RESET is
  configured on neither leg.
- **E2 cuts both ways.** Whichever matcher is chosen, stock stackumi has no exempt principal. The
  ADR must say stackumi needs `RESTACT_ADMIN_REOWN` set to a dedicated steward (stackumi #603), and
  that its chart must change to carry it (r1-3).
- **"Direct" (C6.2).** The proposals fit together:
  - A-architect-6 defines which entry points are direct.
  - A-security-expert-5(a) and A-engineer-7(b) define how the fact travels: an explicit parameter
    computed at the HTTP edge.
  - The draft states only "a write the server performs on the operator's own request, not through
    any verb or hook".
- **An explicit request signal (A-ai-expert-3).** Memo C's adjacent fact 6 strengthens it: on
  Skylab the steward is Chris's everyday account, so every browser and agent session of that
  account would be exempt. I support it as a recommendation. A host that also requires a signal
  still meets the draft's MAY. If that signal is a request header, it should be registered beside
  {{admin-reown}}, not left as a host-private header that clients must learn from the reference
  host's documentation.
- **#285 (C6.4, E11).** The fix in batch 1 satisfies A-security-expert-5(c) by ordering. Keep it as
  a sequencing condition.

### C7: dispatch-time consent
**Stance change.** I approved M7 unconditionally in Phase 1. Security's F2 is a live repro: an
orphaned `zz/{id}:get` runs on alice's object after the anchor was deleted and re-created. It shows
that D6's premise, that each consumer needs the prefix to exist, is false for pattern definitions.
Consent at creation is sound only if no definition outlives its anchor. M7 is now conditional on
A-security-expert-1(a) and (d), with r1-7 as the draft text.

### C8: precedence
- **The split (C8.1).** I now support A-engineer-12. Step 4a ranks by literal count, then
  left-to-right, then uploaded. That complies with the current draft: the draft counts, leaves the
  tiebreak open, and requires it to be order-independent (draft:476-479). So 4a needs no approval
  from Chris and does not wait on this board.
- **Why 4a is urgent.** Memo A's adjacent fact 1 shows a process-isolation parent authorizing one
  verb while its worker runs another. That is a correctness and authorization bug today.
- **Step 4b** (left-to-right primary) carries the draft change and the security benefit that
  Security F-proponent describes.
- **Refusing the overlap at deploy (C8.2): no.**
  - Go's `ServeMux` and httprouter (E6) are single-author route tables. Restact's registry spans
    principals, and D9 needs overlaps (class against instance).
  - Refusing the second of a crossed pair would let whoever deploys first block another owner's
    deploy on its own object.
  - Deploy success would then depend on deploy order, the property draft:478-479 forbids for
    resolution. This is my opinion, grounded in B1 and D9.
- **Docs and conformance (C8.4).** A-restact-expert-r1-8 revises my A-7 for the split.

### C9: shadowing and the visitor's mitigation
- **I accept A-security-expert-8 and A-ai-expert-6,** with one refinement from my lens. The
  rewritten bullet must be true of the draft, not only of the host.
- **What the draft says about sub-tokens.** §path-scoped-tokens forbids writes, deletes, manage
  and deploy (draft:1460-1466). It does not forbid a sub-token from invoking a function. The ban on
  invocation is the reference host's own choice (ADR-0092 D4.3).
- **So the bullet should** cite the {{delegated-tokens}} read-only grant and make no claim about
  sub-tokens beyond §path-scoped-tokens. That is A-restact-expert-r1-9, which also absorbs my A-12.

### C10: sealing
- **The three positions agree on the form of the deferral.** A-restact-expert-10, A-dx-expert-10
  and A-engineer-15 all say:
  - D10 is a sketch;
  - it is not accepted with phase 1;
  - its text stays out of the phase-1 specs PR;
  - it comes back for review.
- **The added constraints (C10.2).** A-architect-12, A-security-expert-9 and A-ai-expert-10 belong
  in that sketch as requirements for the phase-2 review. A-architect-12(b) matters most to my lens:
  offer sealing only where the guard is active, and answer 501 elsewhere.

### C11: the audit (weighed lightly)
- **No normative footprint.** The audit is a reference-host convenience and touches no standard
  text.
- **The split makes it smaller.** After A-engineer-12, item 2 shrinks to the pairs whose literal
  counts differ (Engineering F2).
- **Run modes.** Both run modes can coexist:
  - an `only` mode that audits and exits before bind (A-security-expert-7, A-architect-13), which
    is the nearest thing to E9's CLI precedent on a host with no argv parsing;
  - a background mode after bind, guarded by an advisory lock on PostgreSQL (A-engineer-13; E9
    mechanism 3).
- **Item 3 is now a condition.** A-security-expert-10's orphaned-definition item is the only way to
  find the legacy residual that A-security-expert-1 leaves behind.

### C12 and X1–X4
- **M12.** E1 flow 6 is the trigger the AI Expert's A-ai-expert-11 asks for. Flow 1 is the consent
  case the follow-up must serve. A-restact-expert-r1-10 adds both to the issue.
- **X1, sequencing.** I support A-engineer-14. The specs PR still merges with or after the
  phase-1 host change (r1-6(b)).
- **X2, residual risks.** I support H7 (A-engineer-10), H4b (A-security-expert-3(d)) and the
  unauthenticated planting vector (A-security-expert-11).
- **X3, the downstream section.** This is r1-3.
- **X4, the `object-binding` divergence.** File the issue and resolve it toward the registry, as
  argued under C5.

## Stance changes

1. **M7: approve → approve-with-conditions** (A-security-expert-1(a)(d), A-restact-expert-r1-7).
   Security's F2 repro, together with the contradiction at draft:1319-1320, shows that consent at
   creation fails for orphaned pattern definitions.
2. **M2: approve → approve-with-conditions** (A-architect-3, A-architect-4, A-engineer-4).
   Architecture F4 shows the guard fails open on the isolation worker. Engineering F3 and
   Architecture F5 show the token is keyed on an advertisement that is unconditional on this host.
3. **M3: escaped `LIKE` → `~>=~`/`~<~`.** Memo A, A1.3: generic plans lose the index for `LIKE $1`.
4. **M8: one step → the A-engineer-12 split.** Step 4a complies with the current draft. E5's
   parent/worker divergence makes it urgent and independent of this board.
5. **M9: approve → approve-with-conditions** (A-restact-expert-r1-9). Security F8 and AI F7 show
   the proposed draft bullet names a credential that does not do what the bullet says.
6. **M11: approve → approve-with-conditions** (A-security-expert-10). Orphaned definitions left
   from before the upgrade are invisible to item 1.
7. **The invariant's wording: mine → the Architect's, merged** (r1-1). "Fixed at birth" was too
   strong.
8. **Conformance: a leg or a third leg → one named leg** (r1-4), conceding the Engineering
   Expert's cost argument.
9. **The A-6 admission is withdrawn** (the facilitator's fact check). It rescues none of E1's
   flows, and its safety depends on D8.

Not changed:
- M1: D1 survives E1.
- M4: the status stays 409.
- M5: the required companion token, with no kill switch.
- M6: the exemption is keyed to REOWN.
- M10: D10 is not accepted with phase 1.

## Amendment revisions

**Withdrawn:**
- A-restact-expert-1, in favour of A-security-expert-5 plus A-architect-6;
- A-restact-expert-2, replaced by r1-4;
- A-restact-expert-4, in favour of A-engineer-1;
- A-restact-expert-5, replaced by r1-1;
- A-restact-expert-11, in favour of A-engineer-8 and A-architect-10.

**Kept unchanged:** A-restact-expert-10.

**Revised or new:**

- **A-restact-expert-r1-1** (D1 invariant; replaces A-5, merges A-architect-1). Replace
  ADR:81-85's invariant with:

  > "Once an object exists, a new ancestor of it may be created only by that object's owner, or by
  > the operator on a direct request; the chain of ancestor objects above an object therefore
  > changes, other than by deletion, only by its own owner's act. Under a coupled mode, no definition
  > outlives the object whose ownership admitted its deployment (A-security-expert-1)."

  Re-argue Q1(a') from this invariant, without relying on D8.
- **A-restact-expert-r1-2** (Consequences and draft; revises A-6, with the admission clause
  removed).
  - Add to Consequences: deleting an object that has foreign descendants cannot be undone without
    the operator. This is the same content as A-dx-expert-7.
  - Add that host-internal restore, reset and replication writes are not principal creations and
    are not probed (the ADR-0085 D3 precedent).
  - Amend draft:1319-1320 to read "…lets anyone create a new one at its path, subject to the
    ancestor-creation rule ({{object-binding}}), which inherits nothing…".
- **A-restact-expert-r1-3** (a new "Downstream" section; revises A-9).
  - **Stackumi flows 1 and 2:** create the container first (the anchor before the ledger, the
    thread root before the message).
  - **The reorder's squat window:** stackumi's finisher refuses to promote when an existing ledger
    child is not owned by the workspace owner. This is stackumi's design call; the ADR states the
    need.
  - **Workspaces stuck in "joining":** they need a one-time repair at the bump.
  - **Flows 3 and 4:** they need an operator. Stackumi sets `RESTACT_ADMIN_REOWN` to a dedicated
    steward subject (#603), which requires a Helm chart change, because the chart has no env
    passthrough.
  - **Flow 5:** possible, not observed.
  - **Flow 6:** an unmitigated H3 on public, predictable names until M12 lands.
  - **Client handling:** handle `409 ancestor-claim` in the client.
  - **The stackumi issue:** file one listing the above before the phase-1 PR merges, and link it
    from the ADR.
  - **Independent implementations:** they now need an ordered descendant probe on the object store.
  - **restact-mcp:** an optional hint only.
- **A-restact-expert-r1-4** (D5 and plan step 1; replaces A-2, refines A-engineer-11).
  - After A-engineer-14's step-0 measurement, set `RESTACT_POLICY_INHERITANCE=1` on the
    process-isolation leg of `scripts/conformance-test.sh`, and add `ancestor-creation-guard` to
    `RESTACT_CONFORMANCE_REQUIRE_FEATURES` there.
  - The in-process leg keeps the baseline posture.
  - The conformance check includes the MUST NOT of the operator exemption, using the existing
    `RESTACT_TOKEN_OPERATOR`.
- **A-restact-expert-r1-5** (proposed draft text; revises A-3, keeping only the draft part; the host
  parts are A-dx-expert-1, A-dx-expert-2 and A-engineer-6). After "a verb's object writes", add:

  > "For a write a verb performs, a server reports the refusal to the verb as that write's error
  > with this code where it can decide it at the write; a refusal it can decide only when the
  > invocation's writes commit discards them as {{consistency-txn}} specifies."

  Correct D4's sentence about the guest-visible code to name the call-time sites.
- **A-restact-expert-r1-6** (registry and draft hygiene; revises A-8). Parts (a) to (f) are kept
  as in Phase 1:
  - (a) companion sentences on the parent registry rows;
  - (b) the specs PR and the enum merge with or after the phase-1 host merge;
  - (c) "and" becomes "or";
  - (d) a cross-reference in §Prefix-inherited object policy;
  - (e) "the writer" becomes "the principal the write would record as the new object's owner";
  - (f) a stated evaluation order, last among the refusals.

  New parts:
  - (g) The REQUIRED clause uses A-architect-5's mode-keyed wording.
  - (h) Add: "The refusal SHOULD state that resubmitting the request unchanged will not succeed."
  - (i) If a probe bound (A-security-expert-3(c)) is adopted, the draft adds: "A server MAY refuse
    a creating write whose ancestry check exceeds a server limit; such a refusal MUST NOT use
    `ancestor-claim`." The host uses an existing code for it.
  - (j) If A-engineer-5 (skip without auth) is adopted, the draft's scope sentence and the REQUIRED
    clause both gain "on a server with authentication configured". The token is then never
    advertised where the guard is skipped.
- **A-restact-expert-r1-7** (new; the draft text for A-security-expert-1(a)). In draft §Object
  Binding's deletion paragraph (draft:544-551), keep the exclusion of inherited verbs. Add that on a
  server advertising `ancestor-creation-guard`, a coupled `DELETE` also removes every definition
  whose binding path's deepest concrete ancestor is the deleted object, under the same fail-closed
  precheck. The registry row for the companion token says so too. The ADR records the reversal of
  ADR-0030's exact-path choice (`registry.rs:826`) for Chris's ruling.
- **A-restact-expert-r1-8** (D8; revises A-7).
  - Add a no-token rationale to D8: precedence is core; this is a -00 draft; the old text
    contradicted itself; the audit lists the changes.
  - Add CORE/RES-05 now, under step 4a: a crossed pair deployed in both orders, and after a
    redeploy, resolves to the same winner.
  - Under step 4b, the check also asserts the left-to-right winner.
  - Correct `concepts.md:91`, ADR-0029's "No genuine ties" paragraph and the comment at
    `registry.rs:585-592` in step 4a.
  - Natives registered through `HostBuilder` are included in the audit.
- **A-restact-expert-r1-9** (D9 and the Security Considerations bullet; revises A-12, reconciles
  A-security-expert-8 and A-ai-expert-6).
  - The bullet reads "…runs code chosen by whoever may bind verbs there (the object's owner under a
    coupled mode, any deployer under `implicit`)…".
  - The visitor's mitigation is a read-only {{delegated-tokens}} grant.
  - The bullet makes no statement about {{path-scoped-tokens}} beyond that section's own
    enforcement rules.
- **A-restact-expert-r1-10** (M12; formalizes my Phase-1 condition). Before acceptance, file the
  parent-authority issue with:
  - (i) the `create` policy action;
  - (ii) the trigger: H3 on stackumi's public, predictable workspace names (E1 flow 6);
  - (iii) design inputs: the consent case of E1 flow 1, and the withdrawn nearest-ancestor
    admission, as an owner's grant of `create` to itself;
  - (iv) the creation-admission function from A-architect-3 as the point where it plugs in.

## Out-of-motion proposals

1. **Refuse a coupled `DELETE` of an object that has foreign descendants**, using the same probe.
   This is the alternative for A-architect-9's issue.
   - Prior art makes "parent gone, others' children remain" unreachable: deleting a parent either
     requires it to be empty or cascades (memo B, B3).
   - Refusing the delete would make flow 3 and DX's F5 a refusal up front instead of an
     irreversible loss.
   - It changes the draft, so it needs its own issue.
2. **`restact_grpc_code` for this refusal.** If the host ever emits `restact_grpc_code`
   (draft:2245-2247), `ancestor-claim` maps to `FAILED_PRECONDITION`. That gives agents E7's
   "do not retry until state is fixed" class without moving off 409. Today the host emits it
   nowhere.
3. **A future note for D8.** Its totality claim holds only for today's two segment kinds (memo B,
   adjacent fact 2). A catch-all or partial-segment wildcard would need the rule revisited.
   D8's text should say so.

## Final votes

Motions:
- M1: approve-with-conditions: A-restact-expert-r1-1, A-architect-2, A-engineer-3, A-security-expert-1, A-security-expert-6, A-restact-expert-r1-2, A-restact-expert-r1-3
- M2: approve-with-conditions: A-architect-3, A-architect-4, A-engineer-4
- M3: approve-with-conditions: A-engineer-1, A-engineer-2, A-security-expert-3(a)(b) (I weigh cost lightly)
- M4: approve-with-conditions: A-dx-expert-1, A-dx-expert-2, A-restact-expert-r1-5, A-restact-expert-r1-6(f)(h) (status stays 409)
- M5: approve-with-conditions: A-architect-5, A-restact-expert-r1-4, A-restact-expert-r1-6(a)(b)(c)(d)(g)
- M6: approve-with-conditions: A-security-expert-5, A-architect-6, A-engineer-7(c)(d), A-ai-expert-2
- M7: approve-with-conditions: A-security-expert-1(a)(d), A-restact-expert-r1-7
- M8: approve-with-conditions: A-engineer-12, A-restact-expert-r1-8, A-architect-11
- M9: approve-with-conditions: A-restact-expert-r1-9, A-ai-expert-7
- M10: approve-with-conditions: A-restact-expert-10
- M11: approve-with-conditions: A-security-expert-10 (other audit mechanics weighed lightly)
- M12: approve-with-conditions: A-restact-expert-r1-10
- M-final: approve-with-conditions: the conditions on M1–M12 above pass; Chris rules on A-restact-expert-r1-7's reversal of ADR-0030; Chris approves the draft, registry and x-restact enum text, which merges with or after the phase-1 host change (r1-6(b)); D10 is not accepted by this adoption

My amendments:
- A-restact-expert-10: approve
- A-restact-expert-r1-1 through r1-10: approve

Architect:
- A-architect-1: approve (merged into r1-1)
- A-architect-2: approve
- A-architect-3: approve
- A-architect-4: approve
- A-architect-5: approve
- A-architect-6: approve
- A-architect-7: approve-with-conditions: A-engineer-1 (pick `~>=~`/`~<~` per memo A, A1.3)
- A-architect-8: approve
- A-architect-9: approve (see out-of-motion 1)
- A-architect-10: approve
- A-architect-11: approve
- A-architect-12: approve (as phase-2 sketch constraints)
- A-architect-13: approve
- A-architect-14: approve

Security Expert:
- A-security-expert-1: approve
- A-security-expert-2: approve-with-conditions: A-engineer-1 (the predicate is `~>=~`/`~<~`, not escaped `LIKE`)
- A-security-expert-3: approve-with-conditions: A-restact-expert-r1-6(i)
- A-security-expert-4: approve
- A-security-expert-5: approve
- A-security-expert-6: approve
- A-security-expert-7: approve
- A-security-expert-8: approve-with-conditions: A-restact-expert-r1-9
- A-security-expert-9: approve (as phase-2 sketch constraints)
- A-security-expert-10: approve
- A-security-expert-11: approve

Engineering Expert:
- A-engineer-1: approve
- A-engineer-2: approve
- A-engineer-3: approve
- A-engineer-4: approve
- A-engineer-5: approve-with-conditions: A-restact-expert-r1-6(j)
- A-engineer-6: approve
- A-engineer-7: approve
- A-engineer-8: approve
- A-engineer-9: approve
- A-engineer-10: approve
- A-engineer-11: approve-with-conditions: A-restact-expert-r1-4
- A-engineer-12: approve
- A-engineer-13: approve
- A-engineer-14: approve
- A-engineer-15: approve

DX Expert:
- A-dx-expert-1: approve
- A-dx-expert-2: approve
- A-dx-expert-3: approve
- A-dx-expert-4: approve
- A-dx-expert-5: approve
- A-dx-expert-6: approve
- A-dx-expert-7: approve
- A-dx-expert-8: approve
- A-dx-expert-9: approve
- A-dx-expert-10: approve
- A-dx-expert-11: approve

AI Expert:
- A-ai-expert-1: approve (subsumed by A-security-expert-5)
- A-ai-expert-2: approve
- A-ai-expert-3: approve (a recommendation; a header, if adopted, is registered beside {{admin-reown}})
- A-ai-expert-4: approve
- A-ai-expert-5: approve
- A-ai-expert-6: approve-with-conditions: A-restact-expert-r1-9
- A-ai-expert-7: approve
- A-ai-expert-8: approve
- A-ai-expert-9: approve
- A-ai-expert-10: approve (as a phase-2 sketch constraint)
- A-ai-expert-11: approve
