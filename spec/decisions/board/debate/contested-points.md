# Contested points: ADR-0118 board, before debate round 1

Compiled by the facilitator from the six Phase-1 position papers (`positions/*.md`) and the three
research memos (`research-memo-A.md` PostgreSQL, `-B.md` prior art, `-C.md` stackumi and agents).
Citations are `member:A-n` (an amendment) or `member:Fn` (a finding). This file reports what was
said and found; it takes no side.

## Phase-1 tally

No member objected to any motion. Every member voted approve or approve-with-conditions on every
motion. The conditions are the substance, and several conflict.

| Motion | approve | approve-with-conditions |
|---|---|---|
| M1 guard rule | ai | architect, dx, engineer, restact, security |
| M2 scope | ai, dx, restact, security | architect, engineer |
| M3 probe | ai, dx | architect, engineer, restact, security |
| M4 409 `ancestor-claim` | architect | ai, dx, engineer, restact, security |
| M5 token, no kill switch | security | ai, architect, dx, engineer, restact |
| M6 operator exemption | — | all six |
| M7 no dispatch-time consent | ai, architect, dx, engineer, restact | security (only with A-security-expert-1) |
| M8 left-to-right precedence | ai, dx | architect, engineer, restact, security |
| M9 shadowing allowed | architect, dx, engineer, restact | ai, security |
| M10 sealing deferred | — | all six |
| M11 forward-only + audit | ai, restact | architect, dx, engineer, security |
| M12 parent-authority out of scope | architect, dx, engineer | ai, restact, security |

## New evidence since Phase 1 (read the memos; summaries only)

- **E1, stackumi breaks under D1 (memo C, C1(c)).** Stackumi runs auth plus strict binding plus
  `RESTACT_POLICY_INHERITANCE=1`, so the guard applies. Six flows meet a foreign descendant:
  1. **Born-with-agent.** The workspace owner creates eight children under
     `ws/<w>/agents/<slug>` before the agent creates that anchor (`builderSetup.ts:391-430`, pinned
     by `builderSetup.test.ts:151-159`). Under D1 the agent's anchor PUT is refused with 409 on every
     30 s poll, forever.
  2. **`threadPost`.** Two principals' concurrent first posts into a new thread leave a thread root
     that only the operator could create.
  3. **Delete then re-create** of an object with foreign descendants.
  4. **A late seed** that skipped the runbook order.
  5. **`ws_applyProposal`** creating an absent target (possible, not observed).
  6. **A squatter denying a workspace name** by writing `ws/<name>/x` first. Whether strict mode
     lets an arbitrary user do that was not checked.

  No position paper analysed flow 1. The relevant prior amendments are A-restact-expert-6 (admit
  when P owns the nearest existing ancestor), A-dx-expert-7 (F5 delete is irreversible) and
  A-dx-expert-9 (seeding guidance).
- **E2, no operator on stock stackumi (memo C, C2).** No stackumi config, chart or infra file sets
  `RESTACT_ADMIN_RESET` or `RESTACT_ADMIN_REOWN`. Under every M6 variant, a stock stackumi deploy
  therefore has no exempt principal to recover the flows in E1.
- **E3, prior art for D1 (memo B, B2/B3).** No sampled system refuses creating a parent because of
  who owns its descendants. True hierarchies (POSIX, WebDAV, ZooKeeper, GCP folders, DNS, HNC)
  require the parent to exist and to grant creation, so D1's situation cannot arise there; that is
  M12's deferred rule. No system lets a former owner re-create a parent while others' children
  remain.
- **E4, the PG predicate (memo A, A1).**
  - Escaped `LIKE`, `~>=~`/`~<~` and `starts_with` are all bytewise and use the
    `object_attrs_path_pattern` index with literal values.
  - `COLLATE "C"` is bytewise but needs a new index; the pkey never serves it.
  - **Under a generic plan** (sqlx prepared statements after 5 executions), `LIKE $1` falls back to
    a sequential scan in every database, while `~>=~ $1 AND ~<~ $2` keeps the index (A1.3, adjacent
    fact 4).
  - ICU with `ka-shifted` fails open like glibc (A2).
  - A one-predicate `<>` owner filter cannot avoid walking P's own rows on any version; splitting
    into `< P`, `> P` and `IS NULL` can, but the planner does not pick it unprompted (A4).
- **E5, #370 reproduced (memo A, A5).** For the crossed pair, the live node picks the last-deployed
  route, a rebuilt node or `reload_all` picks the byte-order-last route, and a redeploy flips the
  winner. **Adjacent fact 1:** a process-isolation worker rebuilds its registry from the store, so
  in one deploy order the parent and its worker resolve the same request to different verbs.
- **E6, route precedence prior art (memo B, B1).**
  - Left-to-right, literal before parameter (D8): matchit/axum and ASP.NET Core.
  - Literal count, tie on the crossed pair: JAX-RS and Spring.
  - Refuse the overlap at registration: Go 1.22 ServeMux and httprouter.
  - Registration order: Express, Rails and Envoy.
- **E7, agent channels (memo C, C3/C6).**
  - Only the text channel reaches all of Claude Code, the OpenAI Agents SDK, Cursor and VS Code, so
    the Problem `detail` is the one carrier for guidance.
  - MCP has no retryable flag yet.
  - RFC 9110 says 403 SHOULD NOT be repeated with the same credentials, and calls 409
    "resolve and resubmit".
  - Google maps a state conflict that needs a fix first to FAILED_PRECONDITION (HTTP 400) (memo B,
    B4).
- **E8, timing channel (memo C, C7).** Rough local numbers put the probe's extra walk at about 1 ms
  per 10^3 rows. Published work needs a few hundred to a few thousand remote requests to resolve
  50 µs, so the channel looks practical at 10^3 rows and up.
- **E9, audit precedent (memo B, B5).** CLI subcommands dominate. No sampled system runs a
  cluster-wide audit from a boot env var. Multi-node systems run such work once via a single deploy
  node, an advisory lock (restact's PG prune already uses one) or a Helm-hook Job.
- **E10, break-glass precedent (memo B, B6).**
  - S3 governance bypass and GCS retention override need both a permission and a request signal.
  - Kubernetes audit records both `user` and `impersonatedUser`.
  - PostgreSQL `BYPASSRLS` is privilege-only, the same shape as D1 as written.
- **E11, a dependency is now in flight.** restact#285 (a delegated operator treated as the
  operator) is fixed on branch `sec/principal`, reviewed and approved, and is going into the
  security batch-1 PR. So `is_operator(.., delegated)` exists.

## Contested points by motion

### M1, the guard rule
- **C1.1, does D1 survive E1?** The board has not yet weighed the stackumi breaks. Live options
  raised so far:
  - (a) D1 as written, with stackumi changing its flows (create the anchor first);
  - (b) A-restact-expert-6, which admits a create when P owns X's nearest existing ancestor. It is
    pending Security's verification. **Facilitator's fact check, not a position:** in flow 1 the
    nearest existing ancestor of the agent anchor is owned by the workspace owner, not the agent,
    so (b) as worded does not admit it.
  - (c) M12's parent-authority rule, the E3 end state, brought into scope. Members may move an
    amendment to M12 if they think so.
- **C1.2, the invariant's wording.** A-architect-1 ("a new ancestor … only by its owner or the
  operator; the chain … extended later only by that object's owner") and A-restact-expert-5 ("no
  object is ever created above an existing object owned by another principal, except through an
  operator act; the chain … fixed at its birth") differ. Which one, or a merge?
- **C1.3, should definitions count as descendants?** A-security-expert-1 (blocking for Security) has
  four parts:
  - (a) a coupled DELETE cascades to every definition anchored at X, a draft change;
  - (b) the probe counts foreign anchored definitions;
  - (c) the exemption does not cover definitions;
  - (d) an auto-create rollback.

  No other member addressed it. Its fallback, a dispatch-time anchoring check, conflicts with M7 as
  written.
- **C1.4, the creation predicate.** A-architect-2 (`was_created`, the predicate that stamps
  `$owner`) and A-engineer-3 (an explicit per-site `creates: bool`, never derived from "`$owner`
  absent") agree on the outcome: an update to an existing ownerless object is never refused. They
  differ on mechanism.
- **C1.5, how ownerless and anonymous descendants count.** A-engineer-1's SQL uses
  `coalesce(attrs->>'$owner','anonymous') <> $3`. A-security-expert-6 requires a typed comparison
  (`IS DISTINCT FROM`, ownerless counted foreign by construction, no coalesce to `anonymous`). Note
  that #276 (on `sec/principal`) now reserves the subject `anonymous`, so no authenticated writer can
  be `anonymous`.

### M2, scope and placement
- **C2.1, placement order.** A-architect-3, A-security-expert-4 and A-restact-expert-8(f) all put the
  guard after full write authorization. Security adds "last, inside the object lock, after the size
  checks". Is "inside the object lock" agreed?
- **C2.2, the switch across the isolation worker** (A-architect-4): computed once in the parent and
  passed to the worker. Nobody contested it, but no one else addressed it either.
- **C2.3, auto-create.** A-architect-10, A-engineer-8, A-restact-expert-11 and A-security-expert-1(d)
  all ask for a rollback, or materializing under the lock, plus the #371 fix. They differ on whether
  #371 is a prerequisite or is closed in the same change.

### M3, the probe
- **C3.1, which bytewise predicate.** Proposed: `~>=~`/`~<~` (A-engineer-1, A-architect-7, the
  first choice) and escaped `LIKE` (A-restact-expert-4, A-security-expert-2, the first choice). E4:
  under generic plans only `~>=~`/`~<~` keeps the index.
- **C3.2, bound on the walk.**
  - A-security-expert-3(c): cap the walk over P's own descendants at a host-clamped K and refuse
    fail-closed on exhaustion.
  - A-engineer-9: record the visited count and bench it, with no cap in phase 1.
  - E4 bears on this, as does E8 (timing grows with the rows walked).
- **C3.3, the Fs index.**
  - A-security-expert-3(b): read the write path's fresh index.
  - A-engineer-2 and A-architect-8: merge under the cross-process lock, or name the residual.
- **C3.4, probe errors fail closed** (A-security-expert-3(a)). No one contested it.

### M4, the refusal
- **C4.1, reaching the verb.** A-dx-expert-1, A-engineer-6 and A-restact-expert-3 all want a
  call-time refusal at the bound `object.set`, with commit-time kept as the backstop, plus
  `restact_status` mapping it to 409. They broadly agree. They differ on whether the draft gets a
  sentence for commit-time discards (A-restact-expert-3) or a `warning:` line is stated and tested
  (A-engineer-6).
- **C4.2, the detail text.**
  - A-ai-expert-4: non-identifying, actionable, says "this is not retryable", and the bridge renders
    it.
  - A-dx-expert-3: proposed copy with the same constraints.
  - A-security-expert-4: the first foreign path goes to the operator log only.
  - The proposals are compatible; settle one text.
- **C4.3, 409, or something else?** Nobody proposed a different status. E7 is new input: RFC 9110's
  409 "resolve and resubmit" against agents retry-looping, and Google's 400 FAILED_PRECONDITION.
  Does it change anyone's vote?

### M5, the token
- **C5.1, the trigger.** A-architect-5, A-dx-expert-4 and A-engineer-4 agree it is keyed on the
  resolved mode (coupled) or the inheritance flag, never on the always-advertised `object-binding`
  token. No one disagreed.
- **C5.2, conformance in CI.**
  - A-engineer-11: turn on inheritance on one existing leg, and no third leg.
  - A-restact-expert-2: one existing leg or a third leg in a coupled mode.
- **C5.3, the client-side rule** (A-ai-expert-9): make it non-normative and accurate, and the bridge
  warns when the token is absent.

### M6, the operator exemption
- **C6.1, the matcher.**
  - `RESTACT_ADMIN_REOWN` with `sub:`-only matchers: A-architect-6, A-restact-expert-1 and
    A-security-expert-5(b) (blocking).
  - A-engineer-7(a): either REOWN, or RESET plus a boot warning.
  - A-dx-expert-5: whichever is chosen, never through `public`.
  - E2: stackumi sets neither variable, so either choice leaves stock stackumi with no exempt
    principal.
- **C6.2, how "direct" is signalled.**
  - An edge-computed flag passed beside the `Principal`: A-security-expert-5(a), A-engineer-7(b).
  - An `Executor` entry-point definition: A-architect-6.
  - An explicit request header (recommended, not a condition): A-ai-expert-3, with E10 as
    precedent on both sides.
- **C6.3, the accessor-dispatch caveat and bootstrap** (A-dx-expert-6, A-engineer-7(d)).
- **C6.4, #285 as a precondition** (A-ai-expert-1, A-security-expert-5(c)). E11: it is fixed in the
  pending batch-1 PR.

### M7, no dispatch-time consent
- **C7.1** Security's approval depends on A-security-expert-1 passing, with a dispatch-time
  anchoring check as the fallback. The other five approve M7 without conditions and did not weigh
  A-security-expert-1.

### M8, same-level precedence
- **C8.1, sequencing.** A-engineer-12 would first ship a deterministic tiebreak (literal count, then
  left-to-right, then is-uploaded) for #370 with no spec change, and make left-to-right primary only
  after Chris approves the draft text. The other members would adopt D8 as one step. E5 (the
  parent/worker divergence) makes #370 a correctness bug today.
- **C8.2, whether to refuse the overlap at deploy instead** (E6, the Go precedent). No member
  proposed it, and the charge lists it among the candidate rules.
- **C8.3, audit before serving** (A-security-expert-7, A-architect-13). See C11.1.
- **C8.4, documentation and conformance** (A-architect-11 per name; A-restact-expert-7 CORE/RES-05
  plus doc corrections). Nobody contested these.

### M9, shadowing
- **C9.1** A-ai-expert-6 and A-security-expert-8 both replace the sub-token mitigation with a
  read-only delegated grant, and both say to file S5. The wording needs reconciling. Nobody
  contested it.

### M10, sealing deferred
- **C10.1, the form of the deferral.**
  - A-restact-expert-10: a separate proposed ADR, or "not accepted by this ADR".
  - A-dx-expert-10: a sketch that returns for review.
  - A-engineer-15: keep the standard text out until it ships.
- **C10.2, specifying more now.** A-architect-12, A-security-expert-9 and A-ai-expert-10 add design
  constraints now: method-wide seals, owner-only code ACL, a non-owner replacement clears the seal,
  and a seal set under delegation is a stamping write. Do these belong in this ADR if D10 is
  deferred or split out?

### M11, migration and audit
- **C11.1, when the audit runs.**
  - Before the listener binds, then exit: A-security-expert-7 (`only` mode, non-zero exit on
    findings) and A-architect-13 (a mode that exits without `serve()`).
  - A single background run after bind, on a dedicated log target: A-engineer-13.
  - E9: CLI subcommands dominate, and there is no boot-env-var precedent.
- **C11.2, naming and output.** A-dx-expert-8 (`RESTACT_ANCESTRY_AUDIT`, stable prefix, runbook) and
  A-security-expert-10 (item 3, orphan definitions; reown with `subtree: true`).

### M12, the parent-authority rule out of scope
- **C12.1** The ai, restact and security experts make filing an issue before acceptance a
  condition. Security also says the orphan-definition class stays in this ADR. E1 and E3 bear on
  whether M12 should stay out of scope (see C1.1(c)).

### Cross-cutting
- **X1, sequencing the implementation.** A-engineer-14 (step 0: measure the fixture sweep; then
  phases 1a/1b/1c) and A-restact-expert-8(b) (the specs PR merges with or after the host change).
- **X2, new residual risks.** A-engineer-10 (H7, concurrent creation under anchor governance),
  A-security-expert-3(d) (H4b timing, with E8) and A-security-expert-11 (H3 unauthenticated
  planting).
- **X3, downstream section** (A-restact-expert-9). E1 gives it concrete content.
- **X4, the `object-binding` advertisement divergence** (`discovery.rs:96` against the registry):
  A-architect-5, A-dx-expert-4 and A-engineer-4 each say to file it as an issue.
