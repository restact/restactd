# Architecture Expert — debate round 1

Citations are to the `sec-binding-adr` worktree unless prefixed. Colleagues' items are cited as in
`contested-points.md` (`member:A-n`, `member:Fn`). The "E" items are the facilitator's new evidence.

## Responses

### E1: stackumi's flows under D1 (C1.1)

**For changing D1 because of E1.**
- Flow 1 is a real production flow, pinned by a test (`builderSetup.test.ts:151-159`). Under D1 it
  fails every 30 s, indefinitely.
- E3 says no sampled system refuses a parent because of who owns its children. Breaking a working
  application looks like a sign the rule is novel in the wrong way.
- E2 says stock stackumi has no operator to recover with.

**Against changing D1.**
- Flow 1 is #292 with a friendly principal, and D1 is right to refuse it. The agent creates
  `ws/<w>/agents/<slug>` above eight objects owned by the workspace owner and the steward. The
  agent then becomes their class owner: it can bind `{id}` verbs and lifecycle hooks there, and,
  once the anchor is marked, it governs them. Stackumi expresses consent after the fact, in the
  client (`client/src/builderSetup.ts:375-377`, "created by someone else" refuses). The host cannot
  see that check, so it cannot tell this agent from bob in #292.
- D1 encodes consent as creation order. The fix that fits is to put the order right, not to weaken
  the rule. In `builderSetup.ts` the loop writes the children (`:411-421`) and only then returns
  `waiting` when the anchor is absent (`:423`). Moving that check above the loop makes the owner wait
  for the agent's anchor, and then create the children under it. Creating them is the owner's
  consent, which D1 recognises.
- The reorder keeps stackumi's own invariant ("every child of the ledger is owned by the creating
  owner or the steward, never an agent", `:432-436`), and D1 strengthens it. Suppose an agent plants
  a ledger child before the ledger exists. The owner's ledger create is then refused with `409
  ancestor-claim`. That fails closed, which is the outcome `checkLedgerChildren` reaches today by
  reading.
- **Flow 2 (`threadPost`):** create the thread root first.
- **Flows 3 and 4 (re-create, late seed):** recorded consequences (A-dx-expert-7, A-dx-expert-9).
  A-architect-r1-10 recovers flow 3 without an operator whenever the deleter owns the parent.
- **Flow 5:** a visible 409 that the proposal applier must order around.
- **Flow 6 is not a new capability.** Under ADR-0085 a squatter can already self-anchor
  `ws/<name>` itself (`0085:43-53`), and that ADR records name-squatting as "neither fixed nor
  worsened" (`0085:175-179`). D1 moves the squat point from X to anything under X, and the symptom
  from 403 to 409. It is still M12's problem.

**Verdict on C1.1: option (a), D1 as written.**
- **A-restact-expert-6 (option b).** I support it on its own merits (A-architect-r1-10). The
  facilitator's fact check is right that it does not admit flow 1, because the nearest existing
  ancestor there is the workspace owner's.
- **Option (c), bringing M12 into scope.** I oppose it. A parent-required hierarchy (E3) is a
  model change to the standard. Today paths are names and parents are optional (ADR-0030
  `implicit`, the flat data plane). D1 is the smallest rule that gives restact's flat namespace the
  hierarchy property "your ancestors are fixed when you are born". Moving to parent-required would
  break every client that writes deep paths.
- **D1 and M12 compose.** Both are admission rules in the one creation-admission function
  (A-architect-3). Under a future parent-required posture, D1 becomes the backstop for legacy data,
  not a second kernel.
- **Must not count as consent.** A governed-creation `write` grant on an ancestor must never count
  as consent to a new ancestor. If it did, every collaborator on a shared workspace could claim
  ancestors above the owner's objects, which is #292 inside each workspace. The consent M12 needs is
  a specific `create` grant from the owners already above (A-architect-r1-11).
- **E2 is a downstream configuration fact, not a design defect.** Stackumi needs
  `RESTACT_ADMIN_REOWN` set to recover flows 3 and 4. It belongs in A-restact-expert-9's Downstream
  section (A-architect-r1-11).

### E4: the PostgreSQL predicate (C3.1)

- **Concession (stance change c).** The escaped-`LIKE` alternative in my A-architect-7 is wrong
  under sqlx's persistent named statements. After five executions they switch to a generic plan,
  and `LIKE $1` then sequentially scans every database (memo A, A1.3). Only
  `object_path ~>=~ $1 AND object_path ~<~ $2` keeps the `object_attrs_path_pattern` index.
- **To the Security Expert (A-security-expert-2) and the REST:ACT Expert (A-restact-expert-4).**
  Your first choice is the escaped `LIKE`. Both of you listed the operator pair as an equivalent
  alternative "whichever the index serves", and E4 settles which one that is. I ask you to take the
  operator branch (A-architect-r1-5).
- **To the Engineer (A-engineer-1).** The SQL is right, except for
  `coalesce(attrs->>'$owner','anonymous') <> $3`. I side with A-security-expert-6: use
  `IS DISTINCT FROM`, which counts an ownerless row as foreign by construction. #276 now reserves
  the `anonymous` subject, so the coalesce is no longer wrong today. It is still a string pun the
  next refactor can break.
- **On `query()`.** The same generic-plan defect hits `query()`'s escaped `LIKE`. It is filed as
  #378, so I withdraw my plan to propose a separate issue.

### E5: #370 reproduced, and the parent/worker split (C8.1)

- **Concession (stance change a).** My Phase-1 F11, and the part of A-restact-expert-7 that
  followed it, blamed PostgreSQL's `ORDER BY route` collation for cross-node divergence. That is
  wrong. A rebuild goes through `canonicalise_records`, a BTreeMap in byte order (memo A, A3), so
  PostgreSQL's collation never reaches the registry.
- **The real defect is structural.** `most_specific` ranks by `max_by_key((specificity,
  is_uploaded))` (`host/src/registry.rs:601-611`). `Iterator::max_by_key` returns the last of
  equal maxima, so a crossed pair resolves by iteration order. In the parent, that order is
  insertion order (last deploy wins). In a rebuilt registry, it is byte order. This is one
  resolution function giving two answers depending on how the registry was built.
- **The code comments are false.** The comment at `registry.rs:585-592` says a genuine tie is
  impossible, and the one at `:597-600` claims determinism. E5's parent/worker divergence means one
  request can be authorized in the parent against one verb and run in the worker as another.
- **This changes my M8 vote (stance change h).** I now support A-engineer-12's split.
  - 4a adds a total order (literal count, then left-to-right literal-first, then is-uploaded). It
    changes only pairs that are tied today, and those are nondeterministic now, so no deployment
    can depend on their current winner. It needs no draft change and should ship as soon as it can.
  - 4b changes the winner for crossed pairs whose literal counts differ, so it waits for Chris's
    draft approval and for the audit (A-architect-r1-9).
- **The split also resolves C11.1.** See A-architect-r1-9.

### Security Expert

- **F2 and A-security-expert-1 (C1.3, C7.1). I concede the premise (stance change b).**
  - My Phase-1 proponent case said every consumer needs the prefix to exist. That is false at
    dispatch. The live sequence in your F2 (bob's `zz/{id}:get` outlives `zz`; carol re-creates
    `zz`; alice's `zz/1` runs bob's code) shows a definition can outlive its anchor's ownership.
  - M7's argument ("creating an object under an existing ancestor is the consent") holds only while
    every resolving definition's anchor exists and is owned by the definition's owner. Without that
    invariant M7 is unsound, so I now condition M7 on your amendment (stance change b).
  - **(a) Cascade:** support. It is a draft change for Chris (`draft:546`).
  - **(d) Rollback on auto-create:** support.
  - **(b) Probe counts foreign definitions:** support. Under strict binding, a non-orphan
    definition anchored below X implies its anchor object exists, so the object probe already
    covers it, and (b) only adds orphans. A registry scan per creating write is cheap next to the
    store probe.
  - **(c) Exemption excludes definitions:** support, but narrowed (A-architect-r1-3). As written,
    the operator re-creating a deleted `ws` above users' live `ws/1` (flow 3, the very recovery
    the exemption exists for) is refused by every user's `ws/1/{id}:…` verb. Those definitions sit
    on their owner's existing object and lose nothing when the operator becomes an ancestor. Only
    orphans should block the operator.
- **A mutation point A-security-expert-1 does not list: a non-subtree reown.**
  - The anchor-ownership invariant has a finite set of mutation points. ADR-0111 fixes ownership
    otherwise, and no other path changes an anchor's owner. The points are:
    - anchor DELETE, covered by (a);
    - failed materialization, covered by (d);
    - legacy state, covered by (b) and audit item 3;
    - **an ADR-0111 reown of X without `subtree`.** Its selection takes only deployments whose
      object part *equals* `path` (`0111:236-239`). It moves X to the new owner and leaves
      `X/{id}:…` with the old one. That reown manufactures exactly the orphan F2 exploits.
  - I add it as A-architect-r1-3(f). It changes an accepted ADR, so it is Chris's call.
- **The dispatch-time fallback: I hold my objection.**
  - The case for it is strong. It is self-healing, it needs no list of mutation points, and it
    covers legacy without a migration.
  - The case against is stronger in my lens. Resolution is a pure in-memory registry function
    today, in the parent and in every worker. The fallback makes it read the store per candidate,
    which is a second resolution kernel.
  - Every surface that enumerates verbs from the same registry (discovery, `/openapi.json`, the
    `:verb` listings, MCP `tools/list`) would then disagree with dispatch unless each grew the same
    filter.
  - The mutation points are few and named above. (a)-(d) plus (f) close them where they happen.
    I would vote `object` if the fallback were ever put to a vote.
- **A-security-expert-3 (C3.2 to C3.4).**
  - **(a) Fail closed:** agree.
  - **(b) Fresh index:** agree. I would fix the Fs `objects.json` interleave in the store, under the
    coordinator's cross-process lock, because `GET /v1` listings have the same defect. Until then,
    name it as a residual, as A-engineer-2 says.
  - **(c) The bound:** I move toward you (stance change m). The bound belongs in the Store
    contract from phase 1. Adding it later changes the trait's return type and every backend.
    A-engineer-9's bench sets K's default, so the two amendments are compatible.
  - **What a refusal at the bound costs.** Fail-closed exhaustion refuses a principal creating a
    parent above more than K of its *own* children. A-architect-r1-10 removes most of that cost:
    when the writer owns X's nearest existing ancestor, the admission needs no walk at all.
  - **(d) H4b:** agree. E8's numbers make it practical.
- **A-security-expert-4 (C2.1).** I agree, and the probe should also run inside X's lock.
  - It is the most expensive check and the one that discloses most, so running it last is both
    the cheapest and the least revealing order.
  - The lock serializes concurrent creations of X itself. It does not serialize a concurrent
    creation of `X/q`, which takes `X/q`'s lock. A descendant committed between P's probe and P's
    commit ends up below X.
  - The invariant must say so. I add it as residual H7b (A-architect-r1-8), next to A-engineer-10's
    H7.
- **A-security-expert-5 (C6.1, C6.2).**
  - **(b), the matcher:** agree with `RESTACT_ADMIN_REOWN` `sub:`-only.
  - **(a), how "direct" is computed:** I merge it with my entry-point definition
    (A-architect-r1-6). The two describe one thing at two levels. The entry point is the semantic
    rule: the request's own write, performed by the server at the data-plane or deploy entry,
    never inside a verb frame. Your boolean, computed at the edge and passed beside the
    `Principal`, is the mechanism.
  - **(c), shipping after #285:** satisfied by E11.
- **A-security-expert-6 (C1.5):** agree, as above.
- **A-security-expert-7:** see A-architect-r1-9.
- **A-security-expert-10:** agree. Its remediation text depends on whether Chris accepts r1-3(f).

### Engineer

- **F4 and A-engineer-3 (C1.4). I concede the mechanism (stance change e).**
  - My A-architect-2 named `was_created` as if it were one predicate. It is two: `fresh.is_empty()`
    at `data.rs:1279`, and `!fresh.contains_key("$owner")` in `secret_mount_put` at `data.rs:585`.
  - The definition stands: "no stored state before this write", the predicate four of the five
    sites already use and the one that stamps `$owner` at `data.rs:1375`.
  - Your mechanism is better: an explicit `creates: bool` from each site, never the "`$owner`
    absent" test. A-architect-r1-2 merges the two.
- **A-engineer-4:** this is my A-architect-5 in other words, and I agree.
- **A-architect-4 (C2.2) holds, with new evidence.**
  - The worker is spawned with `env_remove("RESTACT_JWT_SECRET")`
    (`host/src/process_exec.rs:297`). If a worker re-derived ADR-0113's "an authenticated host
    defaults to `strict`", it would see no auth and resolve `implicit`. The guard would then be off
    for every verb-tier create on an HS256 host that sets no binding mode.
  - The precedent for passing a computed value instead is beside it: `RESTACT_DELEGATION` (`:302`).
- **A-engineer-11 (C5.2):** agree. I prefer the process-isolation leg, so conformance also covers
  the switch handoff. `scripts/conformance-test.sh:136-143` pins `implicit` on both legs today.
  `RESTACT_POLICY_INHERITANCE=1` plus the token in `RESTACT_CONFORMANCE_REQUIRE_FEATURES` on that
  leg makes the check unskippable without a third leg.
- **A-engineer-12 and A-engineer-14 (C8.1, X1):** support. See E5.
- **A-engineer-13 against my A-architect-13 (C11.1):** partly persuaded. See A-architect-r1-9. The
  repo's convention for alternate run modes is an env switch on the same binary (`RESTACT_WORKER`,
  `process_exec.rs:293`). So `RESTACT_AUDIT_ANCESTRY=only` is the house shape, and E9's CLI
  subcommand would be a new surface.
- **A-engineer-8 against my A-architect-10 (C2.3):** I concede "in the same change" over "a
  prerequisite". The rollback and #371's existence predicate fix are one unit, and splitting them
  buys nothing.

### REST:ACT Expert

- **A-restact-expert-5 against A-architect-1 (C1.2).** Neither wording survives A-restact-expert-6.
  If P owns X's nearest existing ancestor, P creates X above Q's object, and P is neither Q nor the
  operator.
  - The true property is about **authority**, not object positions. Creating an object never adds
    a principal to the set holding ancestor authority over an existing object.
  - Stated that way, it also covers definitions, so A-security-expert-1 becomes required by the
    invariant rather than a bolt-on. A-architect-r1-1 merges the two wordings.
- **A-restact-expert-6. I now support it (stance change k), with an evaluation rule
  (A-architect-r1-10).** The argument, which the Security Expert should check:
  - If P owns N, the nearest existing ancestor of X, P is already class owner of everything under
    X.
  - **Definitions.** Strict binding lets P deploy any pattern anchored at N, including literals
    after the first wildcard (`registry.rs:547-561` stops the anchor at the first `{…}`). So
    `N/{y}/q/c` is P's to deploy without X.
  - **Precedence.** Against a third principal's definition anchored deeper, P's pattern ranks the
    same whether it is anchored at N or at X. That holds under literal count and under D8 alike,
    so the argument does not rest on D8.
  - **Policy.** ADR-0064 lets N's owner mark N, which retroactively governs the same descendants a
    marked X would.
  - **Existing claims.** Nothing exists between N and X, so nothing is anchored there for X to
    outrank.
  - **Not a former-owner exemption.** E3 finds no system with one, and this admits P for owning N
    *now*. It also recovers DX's F5 flow 3 without the operator whenever the deleter owns the
    parent.
- **A-restact-expert-8(f):** support. A normative evaluation order makes the status a client sees
  the same across hosts. It is a draft change for Chris.
- **A-restact-expert-10 (C10.1):** support splitting D10 into its own proposed ADR. An accepted
  ADR carrying an unaccepted phase is a status that misleads. My A-architect-12, A-security-expert-9
  and A-ai-expert-10 become that ADR's review inputs, not conditions here (C10.2).
- **A-restact-expert-9 (X3):** support, with the E1 content in A-architect-r1-11.

### DX Expert

- **A-dx-expert-6 (C6.3).** You asked for the bootstrap outcome to be named. I withdraw "host
  bootstrap" from my list of exempt entry points (stance change f).
  - ADR-0085 D3 already sends the demo and docs bootstrap through the creation gate on its degrade
    path (`0085:79-109`) rather than exempting it. The guard should match: bootstrap is guarded, a
    refusal degrades, and boot prints the `warning:` you propose.
  - Host-internal writes (ADR-0085's list) never reach the guard.
- **A-dx-expert-7:** support. It is where my withdrawn A-architect-9 lands.
- **A-dx-expert-1 and A-dx-expert-2 (C4.1).** These change my M4 vote (stance change g).
  - A commit-time refusal at `persist_object_data`/`persist_atomic` that the caller sees as success
    is a layering defect. The same rule gives different outcomes at the data plane and at the verb
    tier.
  - The call-time refusal, with commit-time as the backstop and a `restact_status` arm, makes one
    rule produce one outcome.

### AI Expert

- **A-ai-expert-3 (C6.2, recommended).** E10 cuts both ways (S3 governance against
  `BYPASSRLS`).
  - In my lens the cost is small: one more input to the same edge-computed flag. It adds no new
    path through the engine.
  - It makes the operator act explicit at the only layer that can see it. I approve it as a
    recommendation.
- **A-ai-expert-11 (C12.1).** This changes my M12 vote to a condition (stance change i). E1 now
  gives the issue concrete triggers.

### Other contested points

- **C4.3: 409 or 400.**
  - The case for 400 FAILED_PRECONDITION (E7) is that it stops agents treating "resolve and
    resubmit" as "retry".
  - Against it: the refusal is a state conflict cured by changing state (delete, reown, choose
    another path), and `restact_code` already separates it from other 409s.
  - I hold 409, with the "not retryable" detail (A-ai-expert-4, A-dx-expert-3). I weigh the agent
    side lightly.
- **C8.2: refuse the overlap at deploy (Go ServeMux).**
  - For it: it needs no precedence rule at all.
  - Against it: a shadow *is* an overlap, so it contradicts D9. In a multi-principal namespace it
    is also a land-grab: whoever deploys first blocks the other's verbs on the other's own object.
  - I reject it.

## Stance changes

- **(a) Retracted: my F11's PostgreSQL `ORDER BY` collation cause for #370.** Rebuilds are
  byte-ordered (memo A, A3). The real defect is order-dependence in `most_specific`. **Why:** E5.
- **(b) M7: from approve to approve-with-conditions on A-security-expert-1** (as narrowed by
  A-architect-r1-3). **Why:** Security F2 shows M7's consent argument is unsound while definitions
  can outlive their anchors.
- **(c) Withdrawn: the escaped-`LIKE` alternative in A-architect-7.** **Why:** E4, generic plans.
- **(d) Withdrawn: the "refuse a coupled DELETE" option in A-architect-9.** **Why:** restact has no
  rule letting a parent delete others' children, so refusing the DELETE traps the owner with no way
  out. The cascade is A-security-expert-1(a).
- **(e) A-architect-2's mechanism conceded to A-engineer-3.** **Why:** `was_created` names two
  predicates (`data.rs:585` against `:1279`).
- **(f) Host bootstrap is no longer an exempt entry point.** **Why:** consistency with ADR-0085 D3.
- **(g) M4: from approve to approve-with-conditions.** **Why:** the verb tier treats a refusal as
  silent success (A-engineer-6, A-dx-expert-1, restact-expert F3).
- **(h) M8: now support A-engineer-12's split.** **Why:** E5 makes 4a urgent and it needs no
  draft change.
- **(i) M12: from approve to approve-with-conditions.** **Why:** E1 supplies the issue's triggers.
- **(j) The audit's pre-serve requirement is now one of two options.** **Why:** A-engineer-12's
  split plus E9.
- **(k) A-restact-expert-6: now support.** **Why:** the authority argument above.
- **(l) #371: "a prerequisite" becomes "the same change".** **Why:** A-engineer-8.
- **(m) The probe bound: from no cap to a bound in the Store contract from phase 1.** **Why:**
  A-security-expert-3(c), and the cost of changing a trait later.

Positions I hold:
- **D1 against E1:** I keep D1 as written.
- **The dispatch-time fallback:** I object to it.
- **M12:** out of scope.
- **The status:** 409.
- **A-architect-3, -4, -5, -11 and -14:** unchanged, except that -4 now carries new evidence.

## Amendment revisions

**Withdrawn**
- **A-architect-9.** Folded into A-security-expert-1(a) and A-dx-expert-7.
- **A-architect-10.** Superseded by A-engineer-8, A-restact-expert-11 and A-security-expert-1(d).
- **A-architect-12.** No longer a condition on this ADR. It is carried as a review input to the
  split D10 ADR (A-restact-expert-10).
- **Replaced by r1 items:** A-architect-1 by r1-1, -2 by r1-2, -6 by r1-6, -7 by r1-5, -8 by r1-4,
  -13 by r1-9.

**Kept unchanged:** A-architect-3, A-architect-5, A-architect-11, A-architect-14 (which duplicates
A-restact-expert-8(c)).

**A-architect-r1-1 (D1 invariant; replaces A-architect-1 and merges A-restact-expert-5).**
- Replace D1's invariant and the charge wording with:

  > "**Ancestor authority is fixed at birth.** The principals holding ancestor authority over an
  > object are fixed when the object is created. Ancestor authority means owning an object above it,
  > or a definition anchored above it. Only these change that set: the object's own owner, and an
  > operator act. Creating an object never adds a principal to that set for another principal's
  > existing object. Deletion and reown never leave a definition holding authority its anchor no
  > longer grants."

- Re-argue Q1(a') (`0118:233-236`) from this sentence.
- Name the one exception: the concurrent window, H7b (r1-8).

**A-architect-r1-2 (D2 creation predicate; replaces A-architect-2 and merges A-engineer-3).**
- **Definition.** A creating write is one where the object had no stored state before this write
  (`fresh.is_empty()`, `data.rs:1279`; `wasm_exec.rs:879`/`:1160`; blob `data.rs:1462`).
- **Mechanism.** Each site passes an explicit `creates: bool` to the guard, never derived from
  `check_creation_gate`'s "`$owner` absent". `secret_mount_put` passes the same no-stored-state
  definition.
- **Separate issue.** Its own `$owner` stamping on a legacy ownerless slot (`data.rs:585`/`:669`,
  against ADR-0111 D1) is filed separately.
- **Text and test.** Keep "an update to an existing ownerless object is never refused", with
  A-engineer-3's test.

**A-architect-r1-3 (refines A-security-expert-1).**
- **(c), new text:** "The operator exemption does not cover an *orphan* definition, one whose
  anchor object is absent or owned by someone other than the definition's owner. A definition
  whose anchor exists and is owned by its owner is covered as its anchor object is."
- **New (f) (an ADR-0111 amendment, for Chris):** "A reown without `subtree` also selects stored
  deployments anchored at `path` (`registry::concrete_ancestor(route) == path`). If Chris declines,
  the reown response (and `dryRun`) lists the anchored definitions left with the old owner, and the
  ADR names the reown as a mutation point that audit item 3 covers."
- **New (g):** "Every consumer of 'anchor' uses `registry::concrete_ancestor`
  (`registry.rs:547`): the binding gate, (a), (b), (f) and audit item 3. There is no second
  anchor definition."
- **Fallback:** strike the dispatch-time fallback clause.

**A-architect-r1-4 (D3 Store contract; replaces A-architect-8 and absorbs A-security-expert-3(a)/(c),
A-security-expert-6, A-engineer-2 and A-engineer-9).**
- **The method:** `probe_foreign_descendant(prefix, owner, bound) -> Result<Probe, StoreError>`,
  where `Probe = Foreign{path} | None | BoundReached`.
- **Results:**
  - `Err` refuses as a store error.
  - `BoundReached` refuses fail-closed, unless r1-10 admits.
  - `Foreign`'s path goes to the operator log only (A-security-expert-4).
- **Owners:** ownerless counts as foreign by type.
- **Implementations:**
  - The default is paged `query(X/)` with early exit, which Mem and Fs use.
  - PostgreSQL overrides it (r1-5).
- **Fs:** the Fs probe reads the write path's fresh index. The `objects.json` cross-process
  interleave is fixed in the store or named as a residual.
- **K:** host-clamped, with its default set by A-engineer-9's bench. The visited count goes on the
  write span.
- **Consequences:** "A principal with more than K own descendants under an absent X, and no
  ownership of X's nearest existing ancestor, needs the operator to create X."

**A-architect-r1-5 (D3 PostgreSQL; replaces A-architect-7).**
- **SQL:** `SELECT object_path FROM object_attrs WHERE object_path ~>=~ $1 AND object_path ~<~ $2
  AND (attrs->>'$owner') IS DISTINCT FROM $3 ORDER BY object_path LIMIT 1`, with `$1 = X/` and
  `$2 = X0`. Bound `$4` caps the visited rows.
- **Rationale:** "Plain `>=`/`<` compare under the database collation and fail open. Escaped
  `LIKE` loses the index under generic plans. Only the pattern operators are both bytewise and
  index-served for prepared statements."
- **Tests:** A-engineer-1's rows on the stock image, wired into CI's PostgreSQL filter (`ci.yml:498`).

**A-architect-r1-6 (M6 exemption; replaces A-architect-6 and merges A-security-expert-5(a)/(b)/(d),
A-restact-expert-1, A-engineer-7(b) and A-dx-expert-5).**
- **"Direct":** the request's own write performed by the server at a data-plane write or a
  deploy/auto-create entry.
- **Not direct:** never a verb frame of any kind, whether wasm, script, native verb, embedder
  route or hook. An operator write that accessor dispatch turns into a verb call is therefore not
  exempt.
- **Mechanism:** a boolean computed once at that edge as `reown_sub_match && sub_scope.is_none()
  && delegation.is_none()`, plus the request signal if A-ai-expert-3 passes. It is passed beside
  the `Principal` and never derived inside the exec or store path.
- **Not exempt either:** host bootstrap follows ADR-0085 D3's degrade path with a boot warning,
  and ADR-0085's host-internal writes never reach the guard.

**A-architect-r1-7 (M2 worker switch; A-architect-4 with evidence).**
- A-architect-4's text is unchanged.
- Add the rationale: the worker is spawned without `RESTACT_JWT_SECRET` (`process_exec.rs:297`).
  If it re-derived ADR-0113's default, it would resolve `implicit` and the guard would be off.
- The switch is passed like `RESTACT_DELEGATION` (`:302`).
- The conformance check runs on the process-isolation leg (A-engineer-11).

**A-architect-r1-8 (Residual, new H7b).** "The probe runs under X's lock, but a concurrent creation
of `X/q` takes only `X/q`'s lock. A descendant committed between X's probe and X's commit ends up
below X. The window is one write's duration. Audit item 1 reports such objects. Closing it needs an
ancestor intention lock, which phase 1 does not take."

**A-architect-r1-9 (D11 and D8 audit; replaces A-architect-13; reconciles A-security-expert-7 and
A-engineer-13).**
- **The rule:** operators can see D8's flips before 4b's precedence serves traffic.
- **Either of two routes satisfies it:**
  - (i) audit item 2 ("pairs where 4a and 4b differ") ships at least one release before 4b, run in
    A-engineer-13's background mode on a host still serving 4a;
  - (ii) `RESTACT_AUDIT_ANCESTRY=only` (A-security-expert-7) exits before `serve()`, non-zero on
    findings.
- **Both may ship.** `=1` runs in the background after bind, and `=only` runs before bind and
  exits.
- **Other requirements:** audit item 1 uses r1-4's primitive. Before/after classification is
  labeled advisory.

**A-architect-r1-10 (D1, admission order for A-restact-expert-6).**
- **The rule:** inside the one creation-admission function (A-architect-3), when the probe returns
  `Foreign` or `BoundReached`, admit if the writer owns X's nearest existing ancestor (typed: an
  ownerless ancestor is owned by no one). Otherwise refuse.
- **Where the creation gate already walks:** an implementation MAY evaluate the admission first
  when ADR-0085's ancestor walk has already produced that ancestor. The outcome is identical, and
  a skipped probe also skips its timing channel.
- **Not a former-owner exemption:** state this in D1.

**A-architect-r1-11 (Downstream and M12 issue content; supports A-restact-expert-9 and
A-ai-expert-11).**
- **The Downstream section lists for stackumi:**
  - move `builderSetup.ts:423`'s `waiting` return above the write loop (`:411`), and re-pin
    `builderSetup.test.ts:151-159`;
  - `threadPost` creates the thread root first;
  - set `RESTACT_ADMIN_REOWN` (E2);
  - the client handles `409 ancestor-claim`.
- **The M12 issue names as triggers** E1 flows 1, 2 and 6. It states the consent requirement: only
  a `create` grant from the owners already above may admit a new ancestor, and a governed-creation
  `write` grant never does.

## Out-of-motion proposals

- **The M12 end state.** A parent-required posture: an opt-in, hierarchy-mode deployment where
  creation needs an existing parent's `create` grant (E3). It would make D1 a legacy backstop. That
  should be a future ADR with its own board, not this one.
- **An anchor index in the registry.** Five consumers now ask "which definitions are anchored at or
  below X": the binding gate, the cascade, the reown, the probe's (b) and audit item 3. A
  `Registry::anchored_under(prefix)` built on `concrete_ancestor` keeps them one function. A
  `BTreeMap` keyed by anchor makes them logarithmic if registries grow.
- **#378** already tracks `query()`'s generic-plan sequential scan. Its fix should reuse r1-5's
  operator pair.

## Final votes

**Motions**
- **M1:** approve-with-conditions: A-architect-r1-1, A-architect-r1-2, A-security-expert-1 (as
  amended by A-architect-r1-3), A-security-expert-6.
- **M2:** approve-with-conditions: A-architect-3, A-architect-r1-7, A-security-expert-4,
  A-engineer-8.
- **M3:** approve-with-conditions: A-architect-r1-4, A-architect-r1-5, A-engineer-1 (as amended by
  A-security-expert-6).
- **M4:** approve-with-conditions: A-engineer-6, A-dx-expert-2. I weigh the detail wording lightly.
- **M5:** approve-with-conditions: A-architect-5 (with A-engineer-4/A-dx-expert-4), A-engineer-11,
  A-architect-14.
- **M6:** approve-with-conditions: A-architect-r1-6, A-engineer-7.
- **M7:** approve-with-conditions: A-security-expert-1 (as amended by A-architect-r1-3).
- **M8:** approve-with-conditions: A-engineer-12, A-architect-11, A-restact-expert-7,
  A-architect-r1-9.
- **M9:** approve.
- **M10:** approve-with-conditions: A-restact-expert-10, A-engineer-15.
- **M11:** approve-with-conditions: A-architect-r1-9, A-security-expert-10.
- **M12:** approve-with-conditions: A-ai-expert-11 (with A-architect-r1-11's triggers).
- **M-final:** approve-with-conditions: A-architect-r1-1, r1-2, r1-3, r1-4, r1-5, r1-6, r1-7, r1-9;
  A-architect-3, A-architect-5; A-security-expert-1; A-engineer-6; A-engineer-12;
  A-restact-expert-10.

**My amendments:** A-architect-3, -5, -11, -14 and A-architect-r1-1 through r1-11: approve.

**Security Expert**
- A-security-expert-1: approve-with-conditions: A-architect-r1-3. I would object to the
  dispatch-time fallback if it came to a vote.
- A-security-expert-2: approve-with-conditions: A-architect-r1-5.
- A-security-expert-3: approve-with-conditions: A-architect-r1-4.
- A-security-expert-4: approve
- A-security-expert-5: approve
- A-security-expert-6: approve
- A-security-expert-7: approve
- A-security-expert-8: approve
- A-security-expert-9: approve, as input to the split ADR
- A-security-expert-10: approve
- A-security-expert-11: approve

**REST:ACT Expert**
- A-restact-expert-1: approve
- A-restact-expert-2: approve (its existing-leg branch)
- A-restact-expert-3: approve
- A-restact-expert-4: approve-with-conditions: A-architect-r1-5.
- A-restact-expert-5: approve-with-conditions: A-architect-r1-1.
- A-restact-expert-6: approve-with-conditions: A-architect-r1-10.
- A-restact-expert-7: approve
- A-restact-expert-8: approve
- A-restact-expert-9: approve-with-conditions: A-architect-r1-11.
- A-restact-expert-10: approve
- A-restact-expert-11: approve
- A-restact-expert-12: approve

**Engineer**
- A-engineer-1: approve-with-conditions: A-security-expert-6.
- A-engineer-2: approve
- A-engineer-3: approve
- A-engineer-4: approve
- A-engineer-5: approve
- A-engineer-6: approve
- A-engineer-7: approve
- A-engineer-8: approve
- A-engineer-9: approve-with-conditions: A-architect-r1-4.
- A-engineer-10: approve
- A-engineer-11: approve
- A-engineer-12: approve
- A-engineer-13: approve
- A-engineer-14: approve
- A-engineer-15: approve

**DX Expert**
- A-dx-expert-1: approve
- A-dx-expert-2: approve
- A-dx-expert-3: approve
- A-dx-expert-4: approve
- A-dx-expert-5: approve
- A-dx-expert-6: approve-with-conditions: A-architect-r1-6.
- A-dx-expert-7: approve
- A-dx-expert-8: approve
- A-dx-expert-9: approve
- A-dx-expert-10: approve
- A-dx-expert-11: abstain

**AI Expert**
- A-ai-expert-1: approve
- A-ai-expert-2: approve
- A-ai-expert-3: approve
- A-ai-expert-4: approve
- A-ai-expert-5: approve
- A-ai-expert-6: approve
- A-ai-expert-7: approve
- A-ai-expert-8: abstain
- A-ai-expert-9: approve
- A-ai-expert-10: approve, as input to the split ADR
- A-ai-expert-11: approve-with-conditions: A-architect-r1-11.
