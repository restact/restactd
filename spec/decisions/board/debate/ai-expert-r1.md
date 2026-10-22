# AI Expert — debate round 1

Member: `ai-expert`. Inputs: `charge.md`, ADR-0118, the six Phase-1 positions, research memos A, B
and C, and `debate/contested-points.md`. I re-checked code facts in this worktree (restact) and in
`/home/chris/code/stackumi` at the revision memo C used. Paths without a repo prefix are restact.

## Responses

### E1 / C1.1: does D1 survive stackumi's flows?

No Phase-1 paper analysed flow 1, mine included. I have now read the code memo C cites, plus the
seed script that stackumi's own plan calls its specification
(`stackumi/docs/plans/2026-10-12-born-with-agent-plan.md:312`).

**The strongest case against D1 as written.**
- Born-with-agent is a shipped feature. Under D1 it fails silently and never recovers. The owner's
  finisher writes the eight `${anchor}/…` children and returns `waiting`
  (`stackumi/client/src/builderSetup.ts:411-423`, pinned by `client/tests/builderSetup.test.ts:151-159`).
- The agent's watcher then PUTs the anchor and gets 409. It logs "PUT answered 409"
  (`agent/src/workspaceWatch.ts:184`) and tries again every 30 s (`:26`), indefinitely. The rail
  shows "joining" the whole time (memo C adjacent fact 2).
- Stock stackumi configures no operator (E2), so nothing in band can recover.
- No sampled system refuses a create because of who owns the descendants (E3).
- In flow 1 the guard buys ordering, not authority. In both orders the end state is the same: the
  agent owns the anchor, and the owner's restraint records sit beneath it. D1 admits that state in
  one order and refuses it in the other.

**The strongest case for D1 as written.**
- *The order is the consent.* Stackumi's own seed specification already uses the D1-compatible
  order:
  - step 1 refuses to run unless the agent has already created the anchor
    (`stackumi/scripts/seed-agent-ledger.sh:407-420`);
  - rule (c) then requires the restraint sub-anchors to exist before the anchor is *marked*, not
    before it is *created* (`:335-345`).
- So flow 1 is the client diverging from stackumi's own reviewed spec, not D1 breaking a model the
  spec endorses.
- In the client's current order, the owner commits its restraint records under a path whose owner
  is not settled yet. Only a client-side check stands between those records and whoever creates
  the anchor first (`builderSetup.ts:375-377`, "Builder's record was created by someone else").
  D1 moves that check into the host, where an injected agent or a buggy client cannot skip it.
- E3 cuts both ways. Every hierarchy in memo B (POSIX, WebDAV, ZooKeeper, GCP folders, DNS, HNC)
  requires the parent before the children. D1 imposes exactly that order. It does not invent a
  stricter one.
- Flow 2 (`threadPost`) is a reorder that leaves trust unchanged: create the root first, then claim
  the message. Whoever posts first already owns the root today.
- Flow 6 adds no capability, which I checked:
  - stackumi runs `RESTACT_GOVERNED_CREATION=1` (`stackumi/deploy/compose.yaml:60`);
  - its `ws` root is unmarked (memo C adjacent fact 4);
  - so any authenticated user may already create `ws/<name>` outright by including a `$policy` in
    the creating write (`host/src/wasm_exec/data.rs:2443-2450`).

  Taking a name outright is H2. Denying it through `ws/<name>/x` is the same attacker with the same
  reach. It belongs in the M12 follow-up, not as an argument against D1.
- Flows 3–5 are documentation and runbook order (A-dx-expert-7, A-dx-expert-9).

**On the options.**
- **(b), A-restact-expert-6.** The facilitator is right that it does not admit flow 1. It is sound
  on its own terms, though:
  - When P owns X's nearest existing ancestor A, P can already deploy `A/{id}/{id2}:…`. The
    coupled deploy gate checks only the leading literal prefix (`management.rs:349-371`), so those
    patterns already reach every object under `A/x`.
  - P could also already mark A, so creating X gives P no authority it lacked.
  - Q created under P's existing A, so under D1's own model Q consented to P's chain.
  - Its real value is in-band recovery on a host with no operator (E2): the workspace owner can
    create a stuck thread root (flow 2) or re-create a deleted intermediate (flow 3).

  I approve it, weighed lightly, and leave the verification to the Security Expert.
- **(c), bringing M12 into scope.** This does not fix flow 1 either: a parent-authority rule still
  needs the parent to exist first. M12 stays out.
- **A variant I considered and reject.** "Admit when every foreign descendant's owner owns X's
  governing anchor" would admit flow 1. It would also reopen the #292 pivot for any workspace member
  whom the workspace's creation rule admits: that member could create the agent anchor ahead of the
  agent. `builderSetup.ts:375` catches that only after the fact.

**Verdict: option (a).**
- D1 stands.
- ADR-0118 records the downstream flows, their D1-compatible fixes and the order to ship them in
  (A-ai-expert-r1-1, merged with the Restact Expert's A-restact-expert-9).
- Stackumi's changes are stackumi's to make. The board recommends them; it does not enact them.

**What E1 means for agents.** Flow 1 is exactly my Phase-1 F5 failure: an automated client sends a
non-retryable 409 back on a timer, forever, behind a UI that reports progress. The watcher is not a
model, but a model-driven client would do the same with "409 Conflict" and no instruction otherwise:

- RFC 9110 calls 409 "resolve and resubmit" (memo C, C6).
- The one independent study that splits faults by permanence (ToolMaze, an arXiv preprint, not
  peer-reviewed) finds recovery of 38% on explicit-permanent faults against 81% on transient ones.
  It does not test 409.

So E1 is the strongest argument the board has that the refusal must say, in text, that it is
terminal, and that clients must treat it so (A-ai-expert-r1-2, A-ai-expert-r1-3).

### E2: no operator on stock stackumi

E2 makes `ancestor-claim` truly terminal in band on the main downstream deployment. That raises the
bar for the detail text. The next step it names must exist even when there is no operator:
- "create the object at a different path" always exists;
- "until those objects are removed" tells the caller that the descendants' owners can unblock it.

A-restact-expert-6 is the only proposal that adds an in-band remedy (see above).

### E4 / C3.1–C3.2: the PG predicate and the walk cap

- **I concede M3 is in my lens after all, on cost grounds.**
  - Agents create objects in loops (forge-and-seed, run records).
  - Memo A (A1.3, adjacent fact 4) shows escaped `LIKE $1` falls back to a sequential scan once
    sqlx moves to a generic plan after five executions. `~>=~ $1 AND ~<~ $2` keeps the
    `object_attrs_path_pattern` index.
  - A per-create sequential scan over `object_attrs` is a cost cliff that appears only under
    sustained use, which is exactly the agent case.
  - I therefore join the Engineer (A-engineer-1) and the Architect (A-architect-7) on
    `~>=~`/`~<~`.
  - I read A-security-expert-2 and A-restact-expert-4 as satisfied by that choice. Both list it as
    an equivalent alternative pending the research answer, and E4 is that answer.
- **A-security-expert-3(a) (probe error fails closed)** is a condition for me. A probe error read as
  "no foreign descendant" is the #205 fail-open class.
- **The cap (A-security-expert-3(c) against A-engineer-9).**
  - Against a cap: a low, fail-closed K misfires on a principal's own leaf-first subtrees. Agents
    often write leaves before their container, and the guide warns that intermediate segments are
    usually not objects (`mcp/src/guide/authoring-core.md:35-44`).
  - For a cap: E8 puts the timing channel within practical reach at 10^3 rows or more, and an
    unbounded walk is also a cost lever.
  - I prefer A-engineer-9's measure-first approach, and weigh this lightly.
  - If (c) passes, its exhaustion refusal must keep the same code and the same next step, so that
    agents' routing does not fork. A-ai-expert-r1-2 carries the variant text.

### E5 / C8.1: #370 reproduced, and the parent and worker diverge

E5 strengthens my F10, and it makes #370 an agent-observability bug today, not just a determinism
nicety.
- Under process isolation the parent resolves `resolve_kind`/`verb_policy` against its own registry
  (`host/src/process_exec.rs:575-610`). Its policy span is "observability-only … real enforcement
  still runs inside the worker" (`:870-905`).
- In the crossed deploy order, the parent's span, discovery's `kind` (`discovery.rs:538`) and the
  MCP facet's `resolve_kind` (`mcp_facet.rs:490`) can all describe a different verb from the one the
  worker runs.
- Enforcement is in the worker (`wasm_exec.rs:3240`, `:3297`), so execution is not bypassed. But
  the tool kind an agent was shown, the trace an evaluator reads and the incident replay can each
  name the wrong code.
- Any total order computed from the route set, rather than from deploy history, fixes this. D8 is
  one; the Engineer's step-4a tiebreak is another.

I support A-engineer-12's split as recommended, not a condition. Scheduling is outside the charge.
What I make a condition is the parity cell, in whichever step ships first (A-ai-expert-r1-9).

On C8.2 (refuse the overlap at deploy, the Go precedent): an explicit error at forge time would suit
agents. But it would refuse legitimate crossed pairs that already exist. I do not propose it.

### C4: the refusal

- **C4.1, reaching the verb.** I agree with the DX Expert (A-dx-expert-1, A-dx-expert-2), the
  Engineer (A-engineer-6) and the Restact Expert (A-restact-expert-3).
  - The bound `object.set` create is refused at the call.
  - `restact_status` maps `"ancestor-claim" => 409`.
  - Commit-time refusal is the race backstop only.
  - This is my F13. A commit-time discard that the caller sees as success, and that reaches an
    agent's log only as a `warning:` line, is the worst outcome for an agent: it believes it created
    X. Making the call-time refusal primary keeps that to races.
  - A-engineer-6's stated and tested `warning:` line, and A-restact-expert-3's draft sentence on
    commit-time discards, are both right. I approve both.
- **C4.2, one text.**
  - The DX Expert's copy (A-dx-expert-3) and my A-ai-expert-4 differ only in wording, and the
    Security Expert's A-security-expert-4 operator-log rule fits both.
  - Memo C, C3 changes where the guidance must live:
    - VS Code gives the model only `JSON.stringify(structuredContent)` whenever `structuredContent`
      is present, so it drops the bridge's first text line.
    - Claude Code, Cursor and both OpenAI SDKs drop `structuredContent` on errors.
    - Only text that appears in both channels reaches all four. That is the Problem `detail`,
      which sits in the first text line (`mcp/src/problem.rs:93-102`) and inside the raw JSON.
  - I therefore withdraw A-ai-expert-4's bridge-rendering requirement, and put all of the guidance
    into the host's detail (A-ai-expert-r1-2).
- **C4.3, 409 or something else.**
  - For 400: Google's taxonomy maps "do not retry until the state is fixed" (`rmdir` on a non-empty
    directory) to FAILED_PRECONDITION and HTTP 400 (memo B, B4). RFC 9110's 409 invites a resubmit.
  - For 409: `object-binding` already returns 409 in the same family, and 400 is `invalid-input`
    (`management.rs:204-210`). Memo C, C6 found no independent measurement that isolates the
    status number as a variable, and MCP has no retryable flag.
  - So the status number is a weak signal to a model, and the detail is the carrier either way.
    Keep 409. My vote does not change.
- **New, from memo C adjacent fact 9.**
  - restact-mcp sets `output_schema` on dynamic tools from route schemas (`mcp/src/tools.rs:558`).
  - Cursor fails an `isError` result whose `structuredContent` does not match that schema, before
    the model sees anything.
  - So a verb-tier `ancestor-claim` reached through a dynamic tool in Cursor never reaches the
    model.
  - This predates ADR-0118 and affects every error, so it is an out-of-motion proposal, not a
    condition.

### C6: the operator exemption

- **I concede the matcher** to the Security Expert (A-security-expert-5(b)), the Architect
  (A-architect-6) and the Restact Expert (A-restact-expert-1): use REOWN's `sub:`-only list.
  - RESET's grammar admits `public`, roles and claims. My A-ai-expert-1 only patched delegation on
    top of it.
  - The DX Expert's "never through `public`" (A-dx-expert-5) follows from that choice.
- **On how "direct" is signalled**, the edge-computed flag beside the `Principal`
  (A-security-expert-5(a), A-engineer-7(b)) is the right shape for agents: no verb frame, accessor
  or hook can ever carry it. A-architect-6's entry-point list says which handlers compute it, so the
  two are compatible.
- **#285 (E11).** It is fixed and approved on `sec/principal`, so A-ai-expert-1 reduces to "ship
  after #285, with refusal cells for a delegated operator". A-security-expert-5(c) and
  A-engineer-7(c) already say this. **I withdraw A-ai-expert-1.**
- **The residual H6 must name.** The agent holding an operator's own credential is the exempt case
  that remains. Memo C adjacent fact 6 makes it concrete: the Skylab steward is the maintainer's
  everyday account (`stackumi/docs/deploy.md:826`). An operator who lists that account for D1's
  exemption also exempts its browser and agent sessions on direct requests.
  - A restact-mcp `put_object` is a direct request.
  - This keeps A-ai-expert-2 as a condition, revised as A-ai-expert-r1-4.
- **The request signal (A-ai-expert-3), with E10 as precedent.**
  - E10 supports the shape: S3 governance bypass and GCS retention override need both a permission
    and a request signal. B6 also warns that a console which sends the signal by default reduces it
    to privilege-only.
  - Because the draft's exemption is a MAY, the reference host can require the signal with no
    standard change.
  - restact-mcp's closed header set (`mcp/src/host.rs:555-568`) means an agent cannot send it through
    the bridge.
  - I keep it recommended rather than required (A-ai-expert-r1-5). It is not a boundary against an
    agent with a shell and the operator's bearer, and with REOWN unset (stackumi's default, E2)
    nobody is exempt anyway.
- **C6.3.** The accessor-dispatch caveat (A-dx-expert-6, A-engineer-7(d)) is right, and I approve
  it. Note memo C adjacent fact 1: stackumi runs with accessor dispatch off, so on stackumi the
  caveat never applies.

### C1.2: the invariant's wording

The invariant is the sentence the cheat-sheets will teach agents, so it must be true as stated.
- The Restact Expert's second clause, "the chain of ancestors above an object is fixed at its birth"
  (A-restact-expert-5), is false under D1. D1 lets P create X above P's own existing objects, and
  operator acts extend chains too.
- The Architect's wording (A-architect-1) is accurate: a new ancestor only by the object's owner or
  the operator, extended later only by that object's owner.

I would accept a merge that keeps A-restact-expert-5's first clause, which teaches more easily, and
replaces the second with A-architect-1's: "No object is created above an existing object owned by
another principal, except by an operator act; above its own objects, only their owner may add
ancestors later." I vote for A-architect-1, and against A-restact-expert-5 as written.

### C1.3: definitions as descendants (A-security-expert-1)

Phase 1 I approved M7 without weighing this. The Security Expert's argument changes my vote.
- An orphan pattern definition `X/{id}:…` that survives X's deletion and re-creation runs code that
  neither the new owner nor the caller chose.
- That code runs with the caller's authority, including spend from any typed connector the caller
  may read (my F2b; ADR-0095 is principal-scoped).
- Its output is served as the object's representation to agents with no marker (F2a).
- That is the H5 class, without even the instance owner's consent.

M7 ("no dispatch-time consent") is sound only if definitions cannot outlive the ownership they were
checked against. A-security-expert-1 becomes a condition of my votes on M1 and M7.
- Part (a) changes the draft's DELETE parenthetical, which is a standard change routed to Chris.
- If Chris rejects (a), the stated fallback (a dispatch-time anchoring check) satisfies me equally.

### C1.4–C1.5: the creation predicate and ownerless counting

- **C1.4.** A-engineer-3 and A-architect-2 have the same outcome. I prefer A-engineer-3's explicit
  `creates: bool`, since a derived predicate hides which site decided. I approve both.
- **C1.5.** A-security-expert-6: approve, weighed lightly. With #276 reserving `anonymous`, the two
  SQL forms agree for authenticated writers, and `IS DISTINCT FROM` is correct by construction.

### C2: placement, the worker switch, auto-create

- **C2.2 (A-architect-4).** Phase 1 I approved M2 without conditions. E5 changes that.
  - E5 shows that a worker re-deriving state from its own source diverges from the parent.
  - If the guard's switch were re-derived in a worker, discovery could advertise
    `ancestor-creation-guard` while the worker's guard is off, or the reverse. An agent that
    trusts the token would then be misled, and that is exactly what D5's token exists to prevent.
  - A-architect-4 becomes my M2 condition.
- **C2.1** (last refusal, inside the lock): approve, weighed lightly.
- **C2.3** (auto-create rollback: A-engineer-8, A-architect-10, A-restact-expert-11): approve.
  - A `deploy_verb` that reports success while materialization failed with only a warning
    (`management.rs:1026-1046`) leaves the agent believing its verb is bound to an object it owns.
  - I take no position on whether #371 is a prerequisite or lands in the same change.

### C5: the token

- I agree with A-engineer-4, A-architect-5 and A-dx-expert-4 that the trigger is the resolved mode
  or the inheritance flag, never the always-advertised `object-binding` token.
- That also fixes my A-ai-expert-9, whose bridge warning keyed on `object-binding`. Revised as
  A-ai-expert-r1-7.
- C5.2 (A-engineer-11): approve, weighed lightly.

### C9.1: shadowing mitigation (A-ai-expert-6 with A-security-expert-8)

Reconciled as A-ai-expert-r1-6. While checking the claim, I found that the reference host's sub-token
is a better mitigation for *reads* than either paper said. It skips accessor dispatch entirely, so
a shadow accessor never runs for it (`host/src/sub_tokens.rs:11-40`, `host/src/lib.rs:3651`). The
merged text says so as a host fact. It keeps the draft text to what the draft guarantees.

Memo C, C4 confirms that MCP has no integrity mechanism, so S5 would be new surface, filed as an
issue (A-ai-expert-7 stands).

### C10: sealing deferred

I concede the form to the Restact Expert (A-restact-expert-10), the Engineer (A-engineer-15) and
the DX Expert (A-dx-expert-10). With D10 out of the phase-1 specs PR, my A-ai-expert-10 (a seal set
under delegation is a stamping write) stops being a condition on this ADR. It becomes a constraint
recorded for the phase-2 review, beside A-architect-12 and A-security-expert-9.

### C11 and C12

- **C11.**
  - Audit item 3 (orphan definitions, A-security-expert-10) follows from my C1.3 change and is now
    my M11 condition.
  - On timing I lean to run-then-exit (A-security-expert-7, A-architect-13): E9's precedent is
    subcommands, which run and exit. I weigh this lightly and abstain on A-engineer-13's
    after-bind run.
  - A-dx-expert-8's stable `ancestry-audit:` prefix also makes the output machine-readable for
    automation. Approve.
- **C12.**
  - My condition stands: the issue is filed before acceptance.
  - It now names flow 6 (H2 name squatting) and born-with-agent's two-party tree as cases to
    evaluate (A-ai-expert-r1-8).
  - I agree with the Security Expert that orphan definitions stay in this ADR.

### X2–X4

- **A-security-expert-11 (H3)** is in my lens. A verb that writes to a path the caller chose is the
  confused-deputy pattern agents are most likely to author:
  - the forge guide shows `obj.setAt(path, …)` as "cross-object write, gated as the caller"
    (`plugins/restact-client/skills/restact-publish-verbs/references/script-verb-contract.md:51`);
  - under `runs_as=owner` it is the owner's authority.

  Its "validate against the caller's namespace" rule goes into the agent-facing authoring docs
  through A-ai-expert-r1-3.
- **A-engineer-10 (H7)**: approve.
- **X4 (file the `object-binding` divergence)**: approve.

## Stance changes

1. **M1: approve → approve-with-conditions.**
   - E1 shows the ADR is silent on a real downstream break (A-ai-expert-r1-1).
   - The Security Expert's C1.3 argument persuades me that orphan definitions are an
     injection-and-spend surface (A-security-expert-1).
   - The invariant must be true as taught (A-architect-1).
2. **M2: approve → approve-with-conditions A-architect-4.** E5 shows that a worker re-deriving state
   diverges from the parent. A guard switch that diverged would make the token lie to agents.
3. **M3: approve (weighed lightly) → approve-with-conditions.** E4 makes the predicate a cost
   question in my lens: a generic plan seq-scans on every create, and agents create in loops. I also
   now require the fail-closed probe error (A-security-expert-3(a)).
4. **M4: the bridge-rendering requirement withdrawn; the guidance moves into the host detail.**
   Memo C, C3 shows VS Code drops the bridge's first line whenever `structuredContent` is present.
5. **M6: A-ai-expert-1 withdrawn in favour of A-security-expert-5.** The REOWN `sub:`-only matcher
   and the edge flag are better than patching delegation onto RESET, and #285 is fixed (E11).
   A-ai-expert-3 stays recommended. It is strengthened by E10 and adjacent fact 6, but it is not
   promoted.
6. **M7: approve → approve-with-conditions A-security-expert-1.** See C1.3.
7. **M8: approve → approve-with-conditions A-ai-expert-r1-9** (the parity cell). E5 turns #370 into
   an observability bug that misleads agents and evaluators.
8. **M10: the condition moves from A-ai-expert-10 to A-dx-expert-10 + A-engineer-15.**
   A-ai-expert-10 becomes a phase-2 constraint.
9. **M11: approve → approve-with-conditions A-security-expert-10**, following from item 6.

My position on 409 (C4.3) is unchanged. I hold no objection to any motion.

## Amendment revisions

**Withdrawn.**
- **A-ai-expert-1** is carried by A-security-expert-5(a)–(c) and A-engineer-7(c).
- **A-ai-expert-4** is replaced by A-ai-expert-r1-2.

**Standing unchanged.**
- **A-ai-expert-7**: file S5 as an issue, cited in H5.
- **A-ai-expert-8**: the Context row on `llm` spend. It is not a condition.
- **A-ai-expert-10**: its status changes to a phase-2 constraint.

**Revised or new.**

- **A-ai-expert-r1-1 (M1; Consequences; a new "Downstream" section merged with A-restact-expert-9).**
  - Add to Consequences: "D1 fixes the order in which a tree with more than one owner may be built:
    the ancestor first, then other principals' objects beneath it. A client that creates objects
    under a path before the principal meant to own that path has created it causes that principal's
    later create to be refused (409 `ancestor-claim`). Every hierarchy sampled in memo B imposes
    the same parent-first order."
  - Add to Downstream a stackumi table. Each row is a recommendation to stackumi; the board has no
    authority there.

    | Flow | Under D1 | D1-compatible change |
    |---|---|---|
    | 1. Born-with-agent | The agent's anchor PUT is refused on every poll | Defer the eight `${anchor}/…` entries (`agentLedgerPlan.ts:187-202`) until the anchor exists (see notes) |
    | 2. `threadPost` | Concurrent first posts leave a root nobody can create | Create the root before claiming the message (see notes) |
    | 3. Delete, then re-create | Refused while foreign descendants remain | Document it (A-dx-expert-7). With A-restact-expert-6, the owner of a higher ancestor can re-create it |
    | 4. Late seed | Refused | Follow the runbook order, or seed as a REOWN subject (unset on stock stackumi, E2) |
    | 5. `ws_applyProposal` | Possible, not observed | None needed now. A refusal lands in the documented post-CAS window |
    | 6. Name squatting | No new capability: H2 already allows `ws/<name>` to be taken outright | Record it under H2 and in the M12 issue |

    - **Flow 1, the fix in full.**
      - Entries outside the anchor's subtree (`budget/state`, `budget/ledger`) are unaffected.
      - The order then matches `seed-agent-ledger.sh`: the anchor exists, then the sub-anchors, then
        the mark.
      - `builderSetup.test.ts:151-159` changes with it.
      - The existing `requireOwned` checks (`builderSetup.ts:343-377`) still refuse a pre-planted
        record.
      - A one-time repair handles workspaces already in "joining". The owner deletes the children
        it pre-created; they hold no agent data, because the agent never ran. The next pass then
        rebuilds them.
      - `workspaceWatch.ensureAnchor` (`:165-192`) treats 409 `ancestor-claim` as terminal and
        reports it, instead of retrying.
    - **Flow 2, the fix in full.** Create the root with `setAtIf`, absent precondition, swallowing
      `precondition-failed`, and only then claim the message. The first poster owns the root today
      too, so ownership does not change.
    - **Flow 6, why it adds nothing.** Governed creation is on (`compose.yaml:60`), and `data.rs`
      admits a self-anchoring create (`:2443-2450`).
  - Add a sequencing sentence: "Stackumi's changes for flows 1 and 2 ship before stackumi moves its
    restact pin to a host with the guard. The rev-bump checklist names them."

- **A-ai-expert-r1-2 (M4, D4; replaces A-ai-expert-4, merges A-dx-expert-3, consistent with
  A-security-expert-4).**
  - The detail of every `ancestor-claim` refusal, at every site and for every caller, is exactly:

    > cannot create '<X>': objects owned by another principal already exist below it, and no
    > principal may create an object above another principal's objects. This is not retryable: the
    > same request is refused until those objects are removed. Create the object at a different
    > path, or ask the host operator to create '<X>'.

  - It names only X and never a descendant or an owner. The first foreign path and its owner go to
    the operator log only (A-security-expert-4).
  - At the verb tier, the same text is the `invocation-error` message.
  - If A-security-expert-3(c) passes, its exhaustion refusal keeps the code, the status and the last
    two sentences. Only the first sentence changes, to: "cannot create '<X>': the server could not
    confirm within its limit that no other principal's objects exist below it."
  - The strict `object-binding` detail (`management.rs:385-386`) appends: "creating it may itself be
    refused (ancestor-claim) if other principals' objects already exist below it."
  - The bridge needs no special rendering. A bridge-side "ask the user" suffix is optional.

- **A-ai-expert-r1-3 (M4, Channel reach; revises A-ai-expert-5, absorbs A-dx-expert-9's list and
  the agent-facing half of A-security-expert-11).**
  - Make A-ai-expert-5's edits:
    - the `docs/http-api.md` 409 row, split by `restact_code`;
    - `mcp/src/guide/authoring-core.md`: "What fails when" rows for `object-binding` and
      `ancestor-claim`, plus "bind a forged verb to an object you own";
    - split the 409 row by `restact_code` in the client `error-codes.md`,
      `restact-publish-verbs/SKILL.md`, `publish-options.md` and `seeding-playbook.md`.
  - Make A-dx-expert-9's list of edits.
  - The `ancestor-claim` row in the client `error-codes.md` reads: "not retryable. An automated
    client never retries it on a timer or poll; surface it with the path."
  - `authoring-core.md` and the `obj.setAt` row of `script-verb-contract.md:51` gain: "a verb that
    writes a path its caller supplies validates the path against the caller's own namespace first."
  - Add one assertion to `mcp/scripts/m7-data-tools.sh`. `put_object` above a foreign object
    returns a tool result with `isError: true`, never a JSON-RPC error, and both its first text line
    and `structuredContent.detail` contain "not retryable".
    - It must not be a JSON-RPC error because the OpenAI Agents SDK turns protocol errors into
      "Please try again" (memo C, C6).

- **A-ai-expert-r1-4 (M6, H6 and D1; revises A-ai-expert-2).**
  - H6 gains: "An agent holding a REOWN operator subject's own credential, for example a bridge
    configured with the operator's everyday bearer, is the operator for D1's exemption on direct
    requests. Give agents a delegated grant (ADR-0109) or a non-operator principal."
    - The same sentence goes in `plugins/restact-client/skills/restact-auth-tokens/SKILL.md` and
      `plugins/README.md`.
  - D1 states that each exempted create is written to the operator log target with its path and
    subject, escaped per ADR-0100 ruling 9.
  - Add two test cells:
    - an operator's bearer invoking an action whose `set-at` creates above a foreign object is
      refused `ancestor-claim`, because there is no exemption in a verb frame;
    - an exempted direct create emits the log line.

- **A-ai-expert-r1-5 (M6, recommended, not a condition; revises A-ai-expert-3).**
  - The reference host's edge flag (A-security-expert-5(a)) also requires an explicit request
    header. Chris chooses its name.
  - No draft change is needed. The draft's exemption is a MAY, and a host that exempts in fewer
    cases stays conformant.
  - restact-mcp never sends the header (`mcp/src/host.rs:555-568`).
  - An operator request without the header gets the ordinary 409.
  - Precedent is memo B, B6. Its caveat applies: no reference client sends the header by default.

- **A-ai-expert-r1-6 (M9; merges A-ai-expert-6 and A-security-expert-8).**
  - In the proposed draft bullet "Substituted definitions", replace the sub-token mitigation with:
    "A caller that cannot trust an object's owner invokes through a read-only delegated grant
    ({{delegated-tokens}}). It admits only function invocations, so a substituted definition it
    reaches can return false output but cannot change state or spend from a typed connector. Where
    `delegated-tokens` is not advertised, this specification gives such a caller no mitigation."
  - D9 adds as a reference-host fact: "a path-scoped sub-token runs no verb at all, accessors
    included, and reads only the stored representation (`sub_tokens.rs:11-40`, `lib.rs:3651`). So
    for a reader it bypasses a shadow accessor entirely."
  - File S5 (A-ai-expert-7).

- **A-ai-expert-r1-7 (M5; revises A-ai-expert-9).**
  - D5's client sentence becomes non-normative: "A client that needs the guarantee from a server
    that does not advertise `ancestor-creation-guard` can check each ancestor's creator through
    `?meta=provenance` where `object-provenance` is advertised."
  - restact-mcp's `host_features` result and its startup log flag a host that lacks
    `ancestor-creation-guard` while either:
    - its `service.objectBinding` is `auto-create` or `strict`; or
    - it advertises `object-policy-inheritance`.

    This is A-engineer-4's predicate. It is never keyed on the `object-binding` token.

- **A-ai-expert-r1-8 (M12; revises A-ai-expert-11).**
  - Before acceptance, file the parent-authority follow-up as an issue: one type label, `area:*`,
    and the Program field.
  - It names a trigger: the first deployment that needs a non-owner to create beneath another
    principal's object without the operator, or the first reported squat.
  - It lists as cases to evaluate:
    - H2 workspace-name squatting (memo C, flow 6);
    - born-with-agent's two-party tree.
  - It records that orphan definitions stay in ADR-0118.
  - H2's interim mitigations add agent-facing `restact-data-plane` guidance: create container
    objects before their children, and prefer server-unique ids for children.

- **A-ai-expert-r1-9 (M8, D8 test plan; new).**
  - Add a parity cell. For a crossed same-level pair, deployed in both orders, these all name the
    same verb:
    - the in-process host;
    - a rebuilt node (`reload_all`);
    - a `RESTACT_ISOLATION=process` worker;
    - discovery's `kind`;
    - the facet's `resolve_kind`.
  - The cell lands with whichever ordering step ships first (A-engineer-12's 4a, or D8 as one step).

## Out-of-motion proposals

1. **restact-mcp error results (file a bridge issue; this predates ADR-0118).**
   - Omit `structuredContent` on `isError` results, at least for tools that declare an
     `outputSchema` (`mcp/src/tools.rs:558`). rmcp already keeps the raw Problem JSON as a second
     text block.
   - Evidence:
     - VS Code then falls back to the text blocks, which carry the guidance line;
     - Cursor's `outputSchema` validation bug stops failing the call (memo C, C3 and adjacent
       fact 9);
     - every client sees the same text.
   - The cost: a programmatic MCP client that reads structured errors loses them. The JSON stays
     available as text.
2. **When MCP gains a retryable field** (the `toolFailure` prototype, PR #3312; SEP-2643), restact-mcp
   marks `ancestor-claim`, `object-binding` and `delegation-bound` non-retryable.
3. **restact-mcp's `kind_for_route` adopts the D8 order** once it ships, so same-shape templates stop
   being refused (`mcp/src/tools.rs:219-237`; my F10).
4. **An optional agent-behaviour eval, not a CI gate.** A scripted session drives a model into
   `ancestor-claim` through `put_object` and a dynamic tool, and records whether it stops, renames
   or retries. It would test this board's main untested assumption: that the detail text changes
   what models do. That assumption is opinion until measured, and vendor claims should be
   discounted.

## Final votes

**Motions**
- M1: approve-with-conditions: A-architect-1, A-engineer-3, A-security-expert-1, A-security-expert-6, A-dx-expert-7, A-ai-expert-r1-1
- M2: approve-with-conditions: A-architect-4
- M3: approve-with-conditions: A-engineer-1 (in its `~>=~`/`~<~` form, per E4), A-security-expert-3 (part (a))
- M4: approve-with-conditions: A-ai-expert-r1-2, A-ai-expert-r1-3, A-dx-expert-1, A-dx-expert-2 (A-engineer-6 or A-restact-expert-3 satisfy the same content)
- M5: approve-with-conditions: A-engineer-4 (A-architect-5 and A-dx-expert-4 state the same predicate), A-ai-expert-r1-7
- M6: approve-with-conditions: A-security-expert-5, A-ai-expert-r1-4
- M7: approve-with-conditions: A-security-expert-1 (or its stated fallback, a dispatch-time anchoring check)
- M8: approve-with-conditions: A-ai-expert-r1-9 (A-engineer-12 recommended, not required)
- M9: approve-with-conditions: A-ai-expert-r1-6, A-ai-expert-7
- M10: approve-with-conditions: A-dx-expert-10, A-engineer-15
- M11: approve-with-conditions: A-security-expert-10 (the rest weighed lightly)
- M12: approve-with-conditions: A-ai-expert-r1-8
- M-final: approve-with-conditions: the motion conditions above. For agents the load-bearing ones are A-ai-expert-r1-1, A-ai-expert-r1-2, A-ai-expert-r1-3, A-security-expert-1, A-security-expert-5 and A-ai-expert-r1-6

**My amendments**
- A-ai-expert-1: withdrawn
- A-ai-expert-4: withdrawn (replaced by A-ai-expert-r1-2)
- A-ai-expert-2, A-ai-expert-3, A-ai-expert-5, A-ai-expert-6, A-ai-expert-9, A-ai-expert-11: superseded by A-ai-expert-r1-4, A-ai-expert-r1-5, A-ai-expert-r1-3, A-ai-expert-r1-6, A-ai-expert-r1-7 and A-ai-expert-r1-8 respectively
- A-ai-expert-7: approve
- A-ai-expert-8: approve
- A-ai-expert-10: approve (as a phase-2 constraint)
- A-ai-expert-r1-1: approve
- A-ai-expert-r1-2: approve
- A-ai-expert-r1-3: approve
- A-ai-expert-r1-4: approve
- A-ai-expert-r1-5: approve (recommended, not a condition)
- A-ai-expert-r1-6: approve
- A-ai-expert-r1-7: approve
- A-ai-expert-r1-8: approve
- A-ai-expert-r1-9: approve

**Architect**
- A-architect-1: approve
- A-architect-2: approve
- A-architect-3: approve
- A-architect-4: approve
- A-architect-5: approve
- A-architect-6: approve
- A-architect-7: approve
- A-architect-8: abstain
- A-architect-9: approve
- A-architect-10: approve
- A-architect-11: approve
- A-architect-12: approve (as a phase-2 constraint)
- A-architect-13: approve (weighed lightly)
- A-architect-14: approve

**Engineer**
- A-engineer-1: approve
- A-engineer-2: abstain
- A-engineer-3: approve
- A-engineer-4: approve
- A-engineer-5: approve
- A-engineer-6: approve
- A-engineer-7: approve
- A-engineer-8: approve
- A-engineer-9: approve
- A-engineer-10: approve
- A-engineer-11: approve (weighed lightly)
- A-engineer-12: approve
- A-engineer-13: abstain
- A-engineer-14: approve (weighed lightly)
- A-engineer-15: approve

**Restact Expert**
- A-restact-expert-1: approve
- A-restact-expert-2: approve (weighed lightly)
- A-restact-expert-3: approve
- A-restact-expert-4: approve (read with E4: `~>=~`/`~<~`)
- A-restact-expert-5: object: its second clause ("the chain … is fixed at its birth") is false under D1, which lets an owner add ancestors above its own objects later. I approve the merged wording in my C1.2 response.
- A-restact-expert-6: approve (weighed lightly; subject to the Security Expert's verification)
- A-restact-expert-7: approve
- A-restact-expert-8: approve
- A-restact-expert-9: approve (merged with A-ai-expert-r1-1)
- A-restact-expert-10: approve
- A-restact-expert-11: approve
- A-restact-expert-12: approve

**DX Expert**
- A-dx-expert-1: approve
- A-dx-expert-2: approve
- A-dx-expert-3: approve (merged into A-ai-expert-r1-2)
- A-dx-expert-4: approve
- A-dx-expert-5: approve
- A-dx-expert-6: approve
- A-dx-expert-7: approve
- A-dx-expert-8: approve
- A-dx-expert-9: approve
- A-dx-expert-10: approve
- A-dx-expert-11: abstain

**Security Expert**
- A-security-expert-1: approve
- A-security-expert-2: approve (satisfied by `~>=~`/`~<~`, per E4)
- A-security-expert-3: approve (I prefer A-engineer-9's measure-first approach on (c); if (c) passes, A-ai-expert-r1-2's variant text applies)
- A-security-expert-4: approve
- A-security-expert-5: approve
- A-security-expert-6: approve (weighed lightly)
- A-security-expert-7: approve (weighed lightly)
- A-security-expert-8: approve (merged into A-ai-expert-r1-6)
- A-security-expert-9: approve (as a phase-2 constraint)
- A-security-expert-10: approve
- A-security-expert-11: approve
