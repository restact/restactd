# ADR-0118 board — merged Downstream text (tally item 9)

Facilitator's draft for one round-2 vote (ballot B9). It merges the six Downstream texts:
ra-r1-3, eng-r1-7, dx-r1-4, ai-r1-1, the Downstream half of arch-r1-11, and sec-r1-6. It adds
nothing of its own. An HTML comment after each element names its sources. Where the texts diverge,
both readings appear as labelled variants, and round 2 picks one of each (B9(a), B9(b)).
arch-r1-11's M12-issue half is not part of this text; it keeps its own ballot line.

Fact-check (researcher, settled; see fact-check-r1.md).
- **Flag 3:** any authenticated principal can already create `ws/<name>` outright, with a `$policy`
  (`data.rs:2444-2453`, ADR-0085:177-179).
- **Flag 4:** in the reordered flow, `requireOwned` (builderSetup.ts:343-361) and `checkLedgerChildren`
  already refuse foreign children for 7 of 8 names. Three gaps remain unguarded, and all exist today
  with or without the reorder:
  - `wakes-dropped`;
  - the create GET/PUT window;
  - unprobed names under the anchor.

---

## Downstream

### stackumi

These are recommendations to stackumi. The board has no authority there.
<!-- ai-r1-1, sec-r1-6 -->

**Sequencing.** Stackumi ships these changes before it moves its restactd pin to a host with the
guard. Both orders work on today's host. The `rev-bump-restact` checklist names them.
<!-- eng-r1-7; ai-r1-1 (names flows 1 and 2); dx-r1-4 (the checklist) -->

**The stackumi issue.** One stackumi issue lists the items below. It is filed before the phase-1
PR merges, and the ADR links it.
<!-- ra-r1-3 -->

**Client handling.** The stackumi client handles `409 ancestor-claim` as terminal, not retryable.
<!-- ra-r1-3, arch-r1-11, dx-r1-4, ai-r1-1 -->

- **Flow 1, born-with-agent.**
  - Write nothing under an absent anchor. Move the `waiting` return (`builderSetup.ts:423`) above
    the write loop (`:411`), so the eight `${anchor}/…` entries (`agentLedgerPlan.ts:187-202`) wait
    until the anchor exists. Invert `builderSetup.test.ts:151-159`.
    <!-- ra-r1-3, eng-r1-7, dx-r1-4, ai-r1-1, arch-r1-11 -->
  - Entries outside the anchor's subtree (`budget/state`, `budget/ledger`) are unaffected. The order
    then matches `seed-agent-ledger.sh`: the anchor, then the sub-anchors, then the mark.
    <!-- ai-r1-1 -->
  - The existing `requireOwned` checks (`builderSetup.ts:343-377`) stay in the reordered flow.
    <!-- sec-r1-6, ai-r1-1 -->
  - Stackumi confirms that `wakes-dropped`, which is unmarked, is acceptable when the agent creates
    it. <!-- eng-r1-7 -->
  - **The reorder's squat window** (once the anchor exists, the agent could create a child under it
    before the owner does):
    - *Variant A.* Stackumi's finisher refuses to promote when an existing ledger child is not
      owned by the workspace owner. That is a new check and stackumi's design call; the ADR states
      the need. <!-- ra-r1-3; restact-r1:28-31 -->
    - *Variant B.* No new check is needed. `requireOwned` (`builderSetup.ts:343-377`) and
      `createGuarded` (`:262-267`) already refuse a child that someone else pre-planted, except
      `wakes-dropped`. <!-- engineer-r1:113-115; security-r1:44-48; ai-r1-1 (ai-r1:391-392); dx-r1:40-41 -->
  - **At upgrade.** A workspace stuck in "joining" needs a one-time repair, with no operator. The
    owner deletes the children she created under the absent anchor, then re-runs. They hold no
    agent data, because the agent never ran. <!-- ra-r1-3, eng-r1-7, dx-r1-4, ai-r1-1; the last
    sentence is ai-r1-1's, and En calls the same point "my inference; stackumi confirms it"
    (engineer-r1:120-122) -->
  - `workspaceWatch.ensureAnchor` (`:165-192`) logs `restact_code` and `detail`, and treats
    `409 ancestor-claim` as terminal instead of retrying. The rail then shows "couldn't finish
    joining: <detail>" (`railState.ts:370-373`), not `joiningLate`. <!-- dx-r1-4, ai-r1-1 -->
- **Flow 2, `threadPost`.** Create the thread root first (create-if-absent `setAtIf`, absent
  precondition, `precondition-failed` swallowed; `:288`, `:586`), then claim the message. The first
  poster owns the root today too, so ownership does not change.
  <!-- ra-r1-3, eng-r1-7, dx-r1-4, ai-r1-1, arch-r1-11 -->
- **Flows 3 and 4 need an operator.** Stock stackumi configures none (E2). Stackumi sets
  `RESTACT_ADMIN_REOWN` to a dedicated operator subject, not the steward's everyday account (#603).
  The Helm chart has no env passthrough, so this needs a new Helm value, which `check-deploy.sh`
  checks. <!-- ra-r1-3, eng-r1-7, arch-r1-11 -->
  - **Flow 3, delete then re-create.** The objects screen (`objectsScreen.ts:546`) warns before it
    deletes an object that has other principals' descendants: that path cannot be re-created while
    they exist. The ADR's F5 record documents it. <!-- dx-r1-4; ai-r1-1 (via dx-7, now dx-r1-9) -->
    If B4 adopts the nearest-ancestor admission, the owner of X's nearest existing ancestor can
    also re-create X without the operator. <!-- ai-r1-1 (via ra-6); depends on B4 -->
  - **Flow 4, a late seed.** Seeds run before users exist (`deploy.md:251-266`). Follow the runbook
    order, or seed as the REOWN subject. A seed refused with `ancestor-claim` stops and says to use
    the operator credential. <!-- dx-r1-4, ai-r1-1 -->
- **Flow 5, `ws_applyProposal`.** Possible, not observed. No code change: a refusal lands in the
  documented post-CAS window. Proposal templates create containers before children, and that
  window's documentation names `ancestor-claim`.
  <!-- ra-r1-3; ai-r1-1 ("None needed now"); dx-r1-4 (the template order and the doc line) -->
- **Flow 6, a squatter denying a workspace name** by writing `ws/<name>/x` first.
  - *Variant A.* An unmitigated H3 on public, predictable names until M12 lands.
    <!-- ra-r1-3; restact-r1:38-42 -->
  - *Variant B.* No new capability: H2 already allows `ws/<name>` to be taken outright. Governed
    creation is on (`compose.yaml:60`), and `data.rs:2443-2450` admits a self-anchoring create.
    Record it under H2. <!-- ai-r1-1; architect-r1:38-42; security-r1:74-82 (Se: "under H2/H3") -->
  - It is a named trigger of the M12 issue. <!-- ra-r1-10(ii), arch-r1-11, ai-r1-1, security-r1:82 -->
  - `createWorkspace` renders `409 ancestor-claim` on `ws/<name>` as "this name is not available".
    <!-- dx-r1-4 -->
  - Stackumi's remedy is to govern `ws`, or to use server-unique workspace ids. <!-- eng-r1-7 -->

**Security note.** <!-- sec-r1-6 -->
- **The current exposure.** In both orders, the agent owns the ancestor of its own restraint
  objects. Under strict binding it can deploy `<anchor>/{id}:…` patterns and hooks covering them
  (`management.rs:350-368`). A verb of that name, invoked on a restraint path by the workspace
  owner or the steward, runs the agent's code with the invoker's authority.
- **The structural remedy.** Keep restraints outside the agent-owned subtree, or make the anchor
  owner-owned and grant the agent through `prop:principal`.
- **Until then.** Stackumi invokes no verb by name under an agent anchor except the ones it
  deployed itself, and uses a read-only delegated grant for any read there.

**The step-0 canary** (only if dx-r1-8 passes, ballot B21). The would-refuse lines that the
log-only prototype logs on stackumi's `e2e-m21-agent` leg and `smoke-m15-agents.sh` are recorded
here before the guard merges. <!-- dx-r1-8 -->

### Independent implementations and tools

- Independent implementations now need an ordered descendant probe on the object store.
  <!-- ra-r1-3, dx-r1-4 (keeps ra-9's requirement) -->
- restact-mcp: an optional hint only. <!-- ra-r1-3 -->
- This repo: `scripts/object-binding-test.sh` encodes flow 1 as the canonical refusal cell.
  <!-- eng-r1-7 -->

### Companion edits elsewhere in the ADR

- Consequences: delete "Stackumi already pre-creates its roots." (`0118:363`). <!-- dx-r1-4 -->
- Consequences: add "D1 fixes the order in which a tree with more than one owner may be built: the
  ancestor first, then other principals' objects beneath it. A client that creates objects under a
  path before the principal meant to own that path has created it causes that principal's later
  create to be refused (409 `ancestor-claim`). Every hierarchy sampled in memo B imposes the same
  parent-first order." <!-- ai-r1-1 -->
