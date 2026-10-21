# Board report — ADR-0118 ancestor claims and verb shadowing (2026-10-17)

Written by the facilitator, who does not vote. The vote-by-vote record is in `votes.md`, beside
this file.

**Citation forms.**
- `0118:N` is `spec/decisions/0118-ancestor-claims-and-verb-shadowing.md`.
- `architect-r1:N` is `debate/architect-r1.md`. The same pattern covers `engineer`, `ai`
  (ai-expert), `restact` (restact-expert), `dx` (dx-expert) and `security` (security-expert), and
  `-r2` for round 2.
- `pos/architect:N` is `positions/architect.md`, and likewise for the other members.
- `fc:N` is `debate/fact-check-r1.md`. `dm:N` is `debate/downstream-merged.md`.

**Members.** Ar = Architect, En = Engineer, AI = AI Expert, RA = REST:ACT Expert, DX = DX Expert,
Se = Security Expert.

## Verdict

**No consensus on the strict count, although every motion passes.**
- All thirteen motions carry, M1–M12 and M-final. Ten pass 6–0. M1 passes 4–2, M-final 5–1, and
  M7 6–0 (5–1 if Chris declines C1).
- Of the ballot lines, every item but B1 carries, and so do the refinements the winning options
  carry.
- **The objections that stop consensus all come from one failed item, B1**, the wording of D1's
  invariant. It split 3–3, and the two authors crossed sides in round 2.
  - RA conditioned M1 and M-final on his B1 text, A-ra-r2-1. That condition fails, so both votes
    count as objections.
  - AI's M1 line also says "B1 either option". Read strictly as a condition, it is unmet, and her
    M1 vote counts as an objection.
  - Neither member filed dissent text for that outcome.
- **AI's M7 vote turns into an objection only if Chris declines C1** (the ADR-0030 cascade).
- **The rest is pending Chris.** Every other condition on every vote is met, or met on both
  branches of a pending Chris ruling.
- **If Chris adopts A-ra-r2-1 as the invariant (new item C9):** M1 and M-final go to 6–0. The
  board would then reach consensus if he also approves C1, and consensus with AI's dissent if he
  declines C1.

## Vote table

Codes:
- A = approve.
- A\* = approve-with-conditions, all conditions met.
- A(C1) = met on both branches of Chris's C1 ruling.
- O† = approve-with-conditions with a failed condition, which counts as an objection.
- O/A = depends on Chris's ruling (see the notes).

| Motion | Ar | En | AI | RA | DX | Se | Result |
|---|---|---|---|---|---|---|---|
| M1 guard rule (D1) | A\* | A\* | O† (strict) | O† | A\* | A\* | passes 4–2 (5–1 if AI's B1 phrase is a note) |
| M2 scope (D2) | A | A | A | A | A | A | passes 6–0 |
| M3 probe (D3) | A\* | A\* | A\* | A\* | A\* | A\* | passes 6–0 |
| M4 refusal (D4) | A\* | A\* | A\* | A\* | A\* | A\* | passes 6–0 |
| M5 discovery, off-switch (D5, D7) | A\* | A | A | A\* | A | A\* | passes 6–0 |
| M6 operator exemption | A | A\* | A | A | A | A\* | passes 6–0 |
| M7 no dispatch-time consent (D6) | A(C1) | A(C1) | O/A | A(C1) | A(C1) | A(C1) | passes: 6–0 if C1 approved, 5–1 if declined |
| M8 precedence (D8) | A\* | A | A\* | A\* | A | A\* | passes 6–0 |
| M9 shadowing (D9) | A | A | A | A | A | A | passes 6–0 |
| M10 sealing deferred (D10) | A\* | A | A | A | A | A | passes 6–0 |
| M11 migration (D11) | A | A | A | A | A\* | A | passes 6–0 |
| M12 parent authority out of scope | A\* | A | A | A\* | A | A\* | passes 6–0 |
| M-final adopt as amended | A(C1) | A\* | A\* | O† | A(C1) | A(C1) | passes 5–1 |

Notes on the O/A and O† cells:
- **AI on M7.** Her one condition is B17, the cascade text. She is A if Chris approves C1 and O if
  he declines it (ai-r2:279-280).
- **RA on M-final.** Beyond the failed B1 condition, his C1 and C5 parts wait on Chris.

Ballot outcomes:
- **B1 fails 3–3.**
- These carry by majority: B2-A 6–0, B3a-yes 6–0, B3b-1 6–0, B4-B 5–1, B5-C 6–0, B6-B 6–0,
  B7a-1 4–2, B7b-1 5–1, B8-A 6–0, B9-text 6–0, and B9(a) and B9(b) Variant B 6–0 each.
- B10–B25 pass 6–0 each. B23 passes but has no effect, because B4-B won.
- B26 passes 5–1; AI objects.
- B27 passes 6–0, B28 is resolved, and B29 passes 6–0.

## Adopted amendments

This is the work order. Unless an item says otherwise, each edit is to `0118:N`. Each item gives:
- the edit;
- its sources, at their defining lines;
- who moved it;
- the final tally.

Tally forms:
- "r1 n" is the round-1 ledger count, which includes votes cast on a predecessor the author named
  (r1-tally §2).
- "Bn x–y" is the final round-2 ballot.
- An amendment that a member made a condition of a motion also carries that motion's tally.

Draft and registry text (the restact-specs change) is collected in item 14 for Chris's approval
(C5). This board does not apply it. Nothing under C1, C2 or C9 is adopted. Those items are in the
next sections.

### 1. Frontmatter, header and Context

1.1 **Frontmatter summary** (0118:6-7, "fixing an object's ancestor owners at its birth"). No
adopted change, because B1 failed. Leave it until C9 is ruled. Ar called "fixed at birth" the
phrase that En, AI, DX and RA all called false (architect-r2:21-23). The charge's M1 wording,
"fixed at the object's creation", belongs to the same family.

1.2 **Context consumer table** (0118:31-39). Add the row:
- "Typed connectors (`llm`, ADR-0095): an inherited action runs as the caller, so it may spend from
  any connector the caller may read."
- Source: ai-8 (pos/ai-expert:244-247). Moved by AI.
- Tally: r1 4 (Ar and En abstained). Its H5 half is item 13.5.

1.3 **#370 paragraph** (0118:51-61). No amendment changes it.
- Fact-check flag 5 settled the code fact (fc:375-395):
  - the parent authorizes nothing;
  - the worker decides existence, kind, policy, run-as, limits and the delegation pause;
  - when the two disagree, the worker's verb V_w runs;
  - the response headers and CSP (`invoke.rs:546-591`), telemetry, OPTIONS `Allow` and
    discovery's kind describe the parent's verb V_p;
  - over MCP, a kind mismatch returns 405.
- Wherever the ADR characterizes the defect, it uses this fact.

### 2. D1, the rule (0118:72-85)

2.1 **The exemption's source** (0118:75, and D7 at 0118:157).
- Replace "`management::is_operator`: the `RESTACT_ADMIN_RESET` matcher" with
  `RESTACT_ADMIN_REOWN`'s `sub:`-only matchers (`parse_reown_matchers`).
- If the variable is unset, nothing is exempt.
- Never a role, group, scope, claim, `public` or `owner` matcher.
- Sources:
  - sec-r1-4 (security-r1:506-527), moved by Se;
  - eng-r1-9 (engineer-r1:613-625), moved by En;
  - arch-r1-6 (architect-r1:391-402), moved by Ar.
- Tally: r1 6 each. Chris confirms it as C8; all six recommend it.

2.2 **"Direct" and its mechanism.** Add to D1:
- **What "direct" means.** A direct request is the request's own write, performed by the server at
  a data-plane write or at a deploy/auto-create entry. No verb frame is ever direct: not wasm,
  script, native verb, embedder route or hook. An operator write that accessor dispatch turns into
  a verb call is therefore not exempt.
- **The predicate.** `operator_exempt = reown_sub_match && sub_scope.is_none() &&
  delegation.is_none()`. It is computed once, at the data-plane write and deploy/auto-create edges.
- **The reference host also requires the explicit request signal** (B27). Its name is Chris's (C7).
  It is not a draft requirement.
- **How the result travels.** It reaches the one creation-admission function (item 3.4) as the
  origin enum `Request { operator_exempt }` versus `VerbFrame`, and `VerbFrame` carries no exempt
  field. Every verb frame passes `VerbFrame`. The result is never a `Principal` field and never
  thread-local, and it is never derived in the exec, store or worker path.
- **Bootstrap** passes `false` and follows ADR-0085 D3's degrade path. `ensure_backing_object`
  prints a boot `warning:` instead of discarding the result (dx-6).
- **The documented workaround for an accessor-bound path** (dx-6): create the intermediate object
  before binding the accessor, or seed with `RESTACT_ACCESSOR_DISPATCH=off`.
- **Ordering.** Ships after #285's fix.
- **Tests.** In `object-binding-test.sh`, on both backends:
  - an operator's direct create fires an `onCreate` hook whose own creating write is refused;
  - a delegated operator write is refused;
  - a sub-scoped operator write is refused;
  - an accessor-dispatched operator write is refused;
  - AI's verb-frame cell: an operator's bearer invokes an action whose `set-at` creates above a
    foreign object, and gets `ancestor-claim`;
  - A-eng-r2-4's two signal cells: with the signal, a direct operator create is admitted and logs
    `exempt create`; without it, the same create is refused.
- **The conformance check on `conf-operator`** asserts only the MUST NOT side: a delegated,
  sub-scoped or verb-frame operator write is refused (A-eng-r2-4, engineer-r2:270-277).
- Sources:
  - arch-r1-6; sec-r1-4; eng-r1-9, with A-eng-r2-4 as its refinement;
  - ai-r1-4 (ai-r1:444-455); ai-r1-5 (ai-r1:457-464);
  - dx-6 (pos/dx-expert:241-247).
- Moved by Ar, Se, En, AI and DX.
- Tally: r1 6 each, except dx-6 at 5 plus one condition met. B27 6–0.

2.3 **The exempt-create log.** D1 states that each exempted create is written to the operator log
with its path and subject, escaped per ADR-0100 ruling 9:
- the line is `ancestor-claim: exempt create of 'X' by sub:ops-1`;
- sources: ai-r1-4 and dx-r1-5 (dx-r1:428-433), refined by A-dx-r2-2 (dx-r2:179-189);
- moved by AI and DX;
- tally: r1 6; B20 6–0.

2.4 **Orphan definitions are not exempt.** Add:
- "The operator exemption does not cover an *orphan* definition, one whose anchor object is absent
  or owned by someone other than the definition's owner. A definition whose anchor exists and is
  owned by its owner is covered as its anchor object is."
- Sources: arch-r1-3(c) (architect-r1:350-361) and sec-r1-1(c) (security-r1:431-461).
- Moved by Ar and Se.
- Tally: B10 6–0.

2.5 **Ownerless counts as foreign.** Replace 0118:74 ("An object with no `$owner` counts as owned by
`anonymous`"):
- **The rule.** "On a host with auth configured, a descendant that is ownerless, or owned by the
  anonymous identity, is foreign to every writer. Only the operator exemption overrides that."
- **How it is compared.** Owners are compared by type, never by string. Nothing is coalesced to
  `'anonymous'`.
- **The test.** A unit test with a bearer whose `sub` is `anonymous`.
- Source: sec-6 (pos/security-expert:381-386). Moved by Se.
- Tally: r1 5 plus 1 condition (eng-r1-2), now met.
- The draft sentence that matches it is item 14.3.

2.6 **The invariant** (0118:81-85). **Not adopted. B1 failed 3–3.**
- Keep the proposed text until Chris rules C9.
- The Q1(a') re-argument (item 12.1) follows C9.

### 3. D2, scope (0118:87-104)

3.1 **The switch.** Replace "On a host without auth, every object is anonymous-owned and the guard
never fires" (0118:90-91) with:
- "The server computes `ancestry_guard = auth_configured && (binding coupled || inheritance on)`
  once, stores it on `AppState`, and passes it to every isolation worker explicitly, as
  `RESTACT_DELEGATION` is passed. A worker never derives either half. With no authentication
  configured, every writer is the same principal, so the rule is vacuous and the guard is
  skipped."
- Add the rationale: the worker is spawned without `RESTACT_JWT_SECRET`
  (`process_exec.rs:297`). If it re-derived ADR-0113's default, it would resolve `implicit` and
  switch the guard off. The flag is passed like `RESTACT_DELEGATION` (`:302`).
- The two halves are the resolved mode and the flag (`object_binding.is_coupled() ||
  policy_inheritance`), never the advertised `object-binding` token.
- Test cells on an HS256-only host with the binding mode unset, under `RESTACT_ISOLATION=process`:
  verb-tier `set-at` and bound `set` above a foreign object each return 409, at both consistency
  levels.
- **Superseded:** eng-r1-2's discovery bullet ("advertises from `coupled || inheritance`") is
  replaced by B6-B (item 6.1).
- Sources:
  - eng-r1-2 (engineer-r1:527-535);
  - arch-4 (pos/architect:304-309) with arch-r1-7 (architect-r1:404-409);
  - eng-4 (pos/engineer:366-372).
- Moved by En and Ar.
- Tally: eng-r1-2 r1 5, with its open part settled by B6-B 6–0. arch-r1-7 r1 6. eng-4 r1 6.

3.2 **The creation predicate.** Replace "The guard uses the same 'this write creates the object'
predicate that stamps `$owner`" (0118:95) with A-ar-r2-1 verbatim (architect-r2:56-66):

> A creating write is one where the object had no stored state before this write. Each creating
> site computes that value once, under the object lock, as `fresh.is_empty()`. That is the local
> it already uses to stamp `$owner` and provenance (`data.rs:1279`/`:1375`, `:1462`;
> `wasm_exec.rs:879`, `:1160`), and the site passes that same local to the creation-admission
> function as `creates`. The guard never derives creation for itself, whether from `$owner`
> absence or any other test. `secret_mount_put` is the one site whose own local is "`$owner`
> absent" (`data.rs:585`). It passes `fresh.is_empty()`, and its `$owner` stamping of a legacy
> ownerless slot (`:669`, against ADR-0111 D1) stays the separately filed issue. Test: A-engineer-3's
> cell, an update to an existing ownerless object that has a foreign descendant succeeds, at each
> of the five sites.

- Moved by Ar, refining arch-r1-2 (architect-r1:339-348).
- Tally: B2-A 6–0. Four members voted on the arch-r1-2 wording, and En conceded.

3.3 **Auto-create.** Replace "checked … before the deploy" (0118:96-98) with:
- "checked before the deploy, and a materialization failure after the deploy rolls the deploy
  back and returns that error";
- this replaces the warn-only path at `management.rs:1026` and closes #371 in the same change;
- sources: eng-8 (pos/engineer:396-399) and sec-r1-1(d);
- moved by En and Se;
- tally: r1 6.

3.4 **Placement and the one admission function.** Replace 0118:99-101:
- **One function.** Every creating site calls one engine creation-admission function with an
  explicit origin (item 2.2). M12's parent-authority rule will plug into that same function
  (arch-3).
- **Placement.** The function runs after the site's complete write authorization, immediately
  before commit and inside the object lock (sec-4):
  - after `check_object_write`;
  - after `connector_birth_refusal` (`data.rs:1337`, `:1358`; blob `:1472`, `:1506`);
  - after the size checks.
- **Anchor refusals win.** A caller that the anchor refuses still sees the anchor's 403/404 (as
  0118:99-101 says now).
- **Sources:** arch-3 (pos/architect:298-303) and sec-4 (pos/security-expert:353-362).
- **Moved by** Ar and Se.
- **Tally:** r1 6 each.
- **The draft's evaluation-order sentence** is item 14.2(f).

3.5 **Verb-tier refusals.** Replace "a refusal behaves exactly like a creation-gate refusal at that
site, including ADR-0046's discard of the whole write set" (0118:103-104) with:
- **Bound `object.set`.** A bound `object.set` that would create the bound object runs the guard
  at the call:
  - once per invocation, with the result cached in the frame's buffer;
  - this is the `pending_create` branch;
  - it fails with the guest-visible `invocation-error` `ancestor-claim`.
- **Other synchronous sites.** `set-at` and `buffer_foreign_set` already refuse at the call.
- **Commit-time re-checks** are a race backstop only (ADR-0087 R1). A commit-time refusal emits
  `warning: ancestry guard discarded …`, which is tested in `object-binding-test.sh`.
- **Test cell.** A JS verb's uncaught `obj.set` refusal produces a caller-visible
  `409 ancestor-claim`. The same cell also runs through accessor dispatch.
- **Sources:** dx-1 (pos/dx-expert:211-218) and eng-r1-4 (engineer-r1:544-557).
- **Moved by** DX and En.
- **Tally:** dx-1 r1 6. eng-r1-4 r1 5; its open part, the detail text, was settled by B5-C.

3.6 **Definitions in the probe, coupled modes only.**
- **The rule.** Under a coupled mode, the probe counts as foreign every non-native definition
  anchored at X or below X whose owner (`dv.policy.owner`) is not P.
- **How it walks.** It walks the in-memory registry beside the store probe and excludes
  `is_native` entries. It runs only while the guard is active, and it counts toward K.
- **Sources:** sec-r1-1(b) and eng-r1-8(b) (engineer-r1:601-612).
- **Moved by** Se and En.
- **Tally:** B13 6–0; sec-r1-1 passes.
- **Test cells** (sec-r1-1(f)):
  - a foreign orphan below X refuses creation;
  - under `implicit` plus inheritance, a foreign pattern does not refuse it.

3.7 **One anchor function.** Add:
- "Every consumer of 'anchor' uses `registry::concrete_ancestor` (`registry.rs:547`): the binding
  gate, (a), (b), (f) and audit item 3. There is no second anchor definition."
- Implementation note, not voted: `Registry::anchored_under(prefix)` (architect-r1:455-458).
- Sources: arch-r1-3(g) and sec-r1-1.
- Moved by Ar and Se.
- Tally: B10 6–0.

### 4. D3, the probe (0118:106-129)

4.1 **The contract.** Replace 0118:106-112 (`first_foreign_descendant` and the Mem and Fs bullets)
with A-ar-r2-2 verbatim (architect-r2:96-108):

> `probe_foreign_descendant(prefix, owner, bound) -> Result<Probe, StoreError>`, where
> `Probe = None | Foreign { path, owner } | BoundReached`. `Err` refuses as a store error.
> `Foreign` and `BoundReached` both refuse, in the caller-visible form B3(b) adopts, and the
> operator log names the cause: the foreign path and its owner, or K and the prefix. Ownerless
> counts as foreign by type. Mem and Fs implement it as a paged `query(X/)` walk with early exit.
> PostgreSQL overrides it with A-engineer-r1-1's bounded statement, whose results map one to one:
> no row is `None`, an `is_foreign` row is `Foreign`, and the `n = $4` row is `BoundReached`. The
> override also returns the foreign row's path and owner for the log line. Fs reads the write
> path's fresh index, and the `objects.json` interleave is fixed in the store or named as a
> residual. K is a host constant (10,000, A-engineer-r1-3), validated by the bench, and the visited
> count goes on the write span. Consequences: "A principal with more than K own descendants under
> an absent X needs the operator to create X."

Also:
- **Fs.** Delete the Fs "should refresh its cached parse" note, because `put_attrs` already does
  it. Either merge `objects.json` under the coordinator's cross-process lock, or add this residual
  (item 13.8): "on Fs with process isolation, a concurrent first write can be missing from the
  index (`store.rs:2412`); the probe misses it until that path's next write." (eng-2,
  pos/engineer:353-358.)
- **A probe error** refuses the write as a store error (503, per the #205 work). It is never read as
  "no foreign descendant" (sec-r1-3(a)).
- **The probe never reads a worker's per-invocation snapshot** (sec-r1-3(b)).
- **Moved by** Ar, refining arch-r1-4 (architect-r1:363-380); En (eng-2); Se (sec-r1-3,
  security-r1:475-504).
- **Tally:** arch-r1-4 r1 4 plus 1 condition, refined in round 2. B3 and B4-B settle its open parts.
  eng-2 r1 5. sec-r1-3(a)(b) r1 6. M3 6–0.

4.2 **The PostgreSQL statement (settled).** Replace 0118:113-116 (the `SELECT 1 … coalesce(…) <> $3
LIMIT 1` text and "Use a range and never `LIKE`").

The statement is eng-r1-1's (engineer-r1:510), verbatim:

```sql
SELECT n, is_foreign FROM (SELECT row_number() OVER () AS n, (attrs->>'$owner') IS DISTINCT FROM $3 AS is_foreign FROM (SELECT attrs FROM object_attrs WHERE object_path ~>=~ $1 AND object_path ~<~ $2 ORDER BY object_path USING ~<~ LIMIT $4) s) w WHERE is_foreign OR n = $4 ORDER BY n LIMIT 1
```

**Parameters.**
- `$1 = X + "/"` and `$2 = X + "0"`, both computed in Rust.
- `$3` is P's subject. When `except_owner` is `None`, the comparison is a literal `true`.
- `$4 = K`.

**Rationale.** It replaces "never `LIKE`" (engineer-r1:514-517), verbatim: "Use the bytewise
pattern operators, ordered by the same operator class. A plain `>=`/`<` range compares under the
database collation and fails open. An escaped `LIKE` seq-scans under a generic plan. Without the
`ORDER BY`, the planner may seq-scan precisely when P's own rows fill the prefix."

**The gap in the select list.** A-ar-r2-2 requires the override to return the foreign row's path
and owner for the log line, but the statement selects only `n, is_foreign` (architect-r2:110-112).
The board adopted no SQL text for that addition. The implementer extends the select list. The
plan-shape test then pins the extended statement, because A-se-r2-2 tests the statement the store
actually issues.

**Tests** (eng-r1-1 at engineer-r1:518-526, plus A-se-r2-2 at security-r2:55-66).

Collation rows, on the stock `postgres:16` image:
- the foreign descendants `1`, `A`, `-x`, ` x`, `.x`, `é`, `~`, `1/2`, `%`, `_` and `\`;
- arch-7's rows `WS/a`, `ws-a` and `ws/zeta` (pos/architect:323-326).

Other cells:
- An ownerless row counts as foreign.

Plan shape:
- Seed about 20k rows server-side (`INSERT … SELECT generate_series`), then run `ANALYZE`.
- Run the statement the store actually issues through `EXPLAIN (FORMAT JSON)`, once under a literal
  execution and once under `plan_cache_mode = force_generic_plan`.
- Assert **both** of these:
  - an Index Scan with the range in `Index Cond`;
  - the index name `object_attrs_path_pattern`.

  A primary-key walk is also an "Index Scan", so a test that checks only the node type would pass
  it.

Latency and naming:
- Any latency assertion pins `synchronize_seqscans = off` (fc adjacent fact 2).
- Name the tests `pg_a_ancestry_*`, so that CI's filter at `ci.yml:498` runs them under
  `RESTACT_TEST_REQUIRE_PG=1`.

**arch-r1-5's SQL is withdrawn** (architect-r2:114-122).
- Its `SELECT object_path … ORDER BY object_path LIMIT 1` is fact-check form (b).
- Form (b) walks the whole primary key: 211,104 rows for any prefix of 1,000 rows or more, and,
  under a generic plan, even for an empty prefix (fc:14-30, fc:601-606).
- Its prose cited a `$4` that its SQL lacks.
- Do not use it.
- Ar's M3 condition "arch-r1-5" maps to eng-r1-1. Se's "equivalent" (security-r1:464-465) falls
  with the withdrawal.

**Moved by** En (eng-r1-1) and Se (sec-r1-2, security-r1:463-473, refined by A-se-r2-2).

**Tally:**
- eng-r1-1 passes r1 on predecessor votes, and both open conditions are now met.
- sec-r1-2 r1 6.
- M3 6–0. Ar, En, AI and DX each restated the eng-r1-1 form in their M3 lines.

4.3 **The bound.** Add A-eng-r2-1 (engineer-r2:114-128), with its log-line example replaced by
item 5.4:
- **The rule.** The walk visits at most K rows, and registry definitions count toward K.
- **K.** K is a host constant. The step-1b-i bench sets its value on Mem, Fs and PG, starting at
  10,000, and the ADR records the result. K becomes an env var only on evidence.
- **At the bound (Form 1).** The write is refused exactly as a found claim is: 409,
  `ancestor-claim`, and the one detail text (item 5.1). Nothing the caller can see distinguishes the
  two outcomes. The operator log names the cause.
- **The write span** carries the visited count.
- **CI** asserts only deterministic quantities on each backend:
  - the plan shape;
  - rows visited ≤ K, on a seeded prefix of K+1 of the writer's own rows.

  It asserts no latency.
- **Form 2 was not adopted**, so the covering index `((attrs->>'$owner'), object_path
  text_pattern_ops)` is not needed. Mixing the two forms is not allowed (sec-r1-3(c)).
- **Sources:** A-eng-r2-1, refining eng-r1-3 (engineer-r1:536-543); sec-r1-3(c)
  (security-r1:475-498).
- **Moved by** En and Se.
- **Tally:** B3a-yes 6–0, B3b-1 6–0.

4.4 **The cost paragraph** (0118:118-123). Rewrite it.
- **The current claim.** "An attacker cannot make a victim's probe more expensive" (0118:120-121) is
  true but incomplete (Se's phase-1 F4, pos/security-expert:187-199). It leaves out
  self-amplification and the timing channel.
- **What the rewrite states:**
  - the walk is bounded by K (item 4.3);
  - the K consequence (item 4.1);
  - the timing residual H4b (item 13.4).
- **Not adopted.** eng-9's "name the create/delete churn amplification … No cap in phase 1"
  (pos/engineer:400-404) was revised away by eng-r1-3.

4.5 **No ancestor locking** (0118:125-129). Keep the text. Add a pointer to H7b (item 13.7).

### 5. D4, the refusal (0118:131-137)

5.1 **The one detail text.**
- **Replace the sentence that asserts existence.** 0118:131-132 ("The detail says only that
  objects owned by another principal exist under the path") must no longer assert existence
  (B3b-1). Replace it with A-dx-r2-1 (dx-r2:143-164).
- **The detail of every `ancestor-claim` refusal is exactly:**

  > cannot create 'X': objects or verb definitions at or below it might belong to another
  > principal, and an object cannot be created above anything another principal owns. This is not
  > retryable: resubmitting the request unchanged will not succeed. Create the object at a different
  > path, or ask the host operator to create 'X'.

- **Scope.** The same text serves every site, every caller, both causes (a found claim, or the
  bound) and every binding mode.
- **Escaping.** X is escaped per ADR-0100 ruling 9.
- **Never names** a descendant, a definition or an owner.
- **At the verb tier**, the same text is the `invocation-error` message.
- **The strict `object-binding` detail** (`management.rs:385`) adds that creating the object may
  itself be refused with `ancestor-claim`.
- **It contains B16's sentence word for word.**
- **Moved by** DX, refining dx-r1-1 (dx-r1:353-367). It supersedes A-eng-r2-2, A-ai-r2-1, A-se-r2-3
  and ai-r1-2's text.
- **Tally:** B5-C 6–0 and B16 6–0. For how AI's and Se's lines were read, see `votes.md` §6.

5.2 **Status mapping.**
- Add `"ancestor-claim" => 409` to `restact_status` (`host/src/http_util.rs:111-211`), with a unit
  test.
- The data plane, a verb's propagated error, an isolation worker and the auto-create deploy then all
  render the same status and code.
- Test on both backends.
- Sources: dx-2 (pos/dx-expert:219-222) and eng-r1-4.
- Moved by DX and En.
- Tally: r1 6.

5.3 **The guest-visible-code sentence** names only the sites that refuse at call time.
- Sources: arch-3, eng-r1-4, ra-r1-5 (restact-r1:361-368).
- The matching draft sentence is item 14.4.
- Tally: r1 6.

5.4 **Operator-log lines.** One stable target, prefix `ancestor-claim:`, every field escaped per
ADR-0100 ruling 9.
- **Who sees them.** The operator log only. They never reach a response, a guest-visible error or a
  span attribute (sec-4).
- **The claim form:**

  `ancestor-claim: refused create of 'ws/1/agents/b' by agent:1:b at <site>: first foreign object 'ws/1/agents/b/counters' owned by user:alice`

  The kind is `object` or `definition`.
- **The bound form** (A-dx-r2-2):

  `ancestor-claim: refused create of 'X' by <sub> at <site>: check limit reached (<K> own objects and definitions visited, none foreign)`
- **The exempt form** (item 2.3).
- **An ownerless owner** logs as `(none)`.
- **One test pins all of them.**
- **Superseded.** A-eng-r2-1's `bound reached (K=<K>, visited <n>)` example is replaced by the bound
  form above.
- **Sources:** dx-r1-5 (dx-r1:428-433), A-dx-r2-2 (dx-r2:179-189), sec-4.
- **Moved by** DX and Se.
- **Tally:** B20 6–0.

### 6. D5, discovery (0118:139-146)

6.1 **Token trigger.** Replace "exactly when it advertises `object-binding` … or
`object-policy-inheritance`" (0118:139-141):
- **What to say.** The host advertises `ancestor-creation-guard` from the same `ancestry_guard`
  field that switches the guard on (item 3.1). It is never keyed on the `object-binding` token.
- **What follows.** The token is not advertised where the guard is skipped, which includes a host
  with no authentication.
- **Draft wording** is item 14.2(g) and (j).
- **Sources:** B6-B; arch-5 (pos/architect:310-314); eng-4; dx-r1-2 (dx-r1:369-379).
- **Moved by** RA (ra-r1-6(j)), Ar, En and DX.
- **Tally:** B6-B 6–0.

6.2 **The client sentence** (0118:142-144). Replace it with ai-r1-7 (ai-r1:477-486), which is
non-normative:
- "A client that needs the guarantee from a server that does not advertise
  `ancestor-creation-guard` can check each ancestor's creator through `?meta=provenance` where
  `object-provenance` is advertised."
- restact-mcp's `host_features` result and its startup log flag a host that lacks the token while
  either:
  - its `service.objectBinding` is `auto-create` or `strict`; or
  - it advertises `object-policy-inheritance`.

  It is never keyed on the `object-binding` token.
- Moved by AI.
- Tally: r1 6.

6.3 **Where conformance runs.** Replace "Conformance gets a two-principal check …" (0118:145-146).
- **The process-isolation leg** of `scripts/conformance-test.sh`, after step 0:
  - sets `RESTACT_POLICY_INHERITANCE=1`;
  - adds `ancestor-creation-guard` to `RESTACT_CONFORMANCE_REQUIRE_FEATURES`.
- **The in-process leg** keeps the baseline posture.
- **No third full conformance leg.**
- **The check** keeps its `RESTACT_TOKEN_ALICE`/`BOB` gating. It adds the exemption's MUST NOT side
  with `RESTACT_TOKEN_OPERATOR`, in the narrowed form of item 2.2.
- **Sources:** ra-r1-4 (restact-r1:354-360); eng-11 (pos/engineer:408-415); A-eng-r2-4.
- **Moved by** RA and En.
- **Tally:** ra-r1-4 r1 5 plus 1 condition met; eng-11 r1 6.

6.4 **The boot posture line and REOWN surfaces** (dx-r1-2).
- **The line.** Print one line beside `object binding:` (`lib.rs:1339`), in one of these forms:
  - `ancestor-creation guard: on (strict binding, policy inheritance on); operator exemption: [sub:ops-1] (RESTACT_ADMIN_REOWN)`
  - `…; operator exemption: none (RESTACT_ADMIN_REOWN unset)`
  - `ancestor-creation guard: off (no authentication configured)`
  - `ancestor-creation guard: off (implicit binding, policy inheritance off)`
- **REOWN surfaces.** The REOWN boot line (`lib.rs:1394`) and its `docs/configuration.md` row say
  that REOWN also carries ADR-0118's direct-create exemption.
- **ADR-0113.** Its `implicit` warning adds that the guard is off.
- **Moved by** DX.
- **Tally:** r1 6.

### 7. D6, dispatch (0118:148-152)

7.1 **Definitions never outlive their anchor's ownership.** Add sec-r1-1 (security-r1:431-461) as
D6's companion rule.
- **The anchor** is `registry::concrete_ancestor(route)`.
- **(a) The cascade.** This is C1, so the text depends on Chris's ruling:
  - **If Chris approves C1:** a coupled `DELETE /v1/X` also removes every definition anchored at X,
    under ADR-0030's fail-closed precheck. The draft text is ra-r1-7 (B17). The implementation is
    `Registry::verbs_anchored_at(X)` as step 1c (eng-r1-8). Until it ships, the docs state the gap.
  - **If he declines:** use B26 as corrected by A-se-r2-5 (item 7.3).
- **(b)–(d)** are items 3.6, 2.4 and 3.3.
- **(e)** is H1b (item 13.1).
- **(f) Tests.** Phase 1's F2 nine-step sequence in `object-binding-test.sh`, on both backends,
  in-process and under `RESTACT_ISOLATION=process`, plus item 3.6's two cells.
- **Moved by** Se.
- **Tally:** sec-r1-1 r1 4, plus 1 condition met and 1 open; the open condition (dx-r1-1) was
  settled by B5-C. B10, B13 and B17 are each 6–0. M7 is 6–0, or 5–1 if C1 is declined.

7.2 **Strike the dispatch-time fallback** wherever it appears.
- Sources: arch-r1-3 and AI's withdrawal (ai-r2:180-181).
- Tally: B10 6–0; B28 resolved.

7.3 **If C1 is declined, the delete-time refusal.** Apply only on that branch. Use A-se-r2-5
(security-r2:297-307):
- **The rule.** A coupled `DELETE /v1/X` is refused (409) while any non-native definition is
  anchored at X (`registry::concrete_ancestor(route) == X`), whoever owns it.
- **What is excluded.** Definitions that ADR-0030's exact-path cascade already removes do not count.
- **The deleter's own definitions.** The deleter removes them first; the binding gate admits that.
- **A foreign definition** (legacy, or made by a reown; audit item 3 lists it) needs its owner, a
  `subtree: true` reown, or the operator.
- **DX's note on the detail:** the 409 says what blocks the delete and who can remove it, without
  naming the other principal (dx-r2:355-356).
- **Status.** This is a draft change, for Chris.
- **Moved by** Se.
- **Tally:** B26 5–1 (AI objects; see the C1 item).

7.4 **The runbook escape** for an orphan anchored at an absent X (eng-r1-8):
1. `POST /admin/reown` with `subtree: true` to the intended owner.
2. Create X.
3. Delete or keep the definitions.

Extending `operator_root_delete` to orphans is optional, not a condition. Tally: B13 6–0.

### 8. D7, the off-switch (0118:154-158)

8.1 **REOWN, not RESET.** Replace `RESTACT_ADMIN_RESET` at 0118:157 with `RESTACT_ADMIN_REOWN`.
- If it is unset, there is no operator, and only the descendants' owner can create above them.
- No dedicated kill switch, as M5 states.
- Same sources and tally as item 2.1.

### 9. D8, precedence (0118:162-174)

9.1 **Per verb name** (arch-11, pos/architect:338-341). Add:
- "This holds per verb name. Accessor dispatch first applies the method's name preference
  (ADR-0037), so a preferred-name candidate at any depth precedes it; and a principal who creates
  inside another's subtree (H2) can become the deeper owner."
- State that D8 does not depend on D1, and that D10 depends on D8.
- Moved by Ar.
- Tally: r1 6.

9.2 **Rationale, conformance and corrections** (ra-r1-8, restact-r1:393-401). Add:
- **The no-token rationale:** precedence is core; this is a -00 draft; the old text contradicted
  itself; the audit lists the changes.
- **Step 4a:** add CORE/RES-05. A crossed pair deployed in both orders, and after a redeploy,
  resolves to the same winner.
- **Step 4b:** the same check also asserts the left-to-right winner.
- **Corrections:**
  - `concepts.md:91` (restact-specs; C4);
  - ADR-0029's "No genuine ties" paragraph;
  - the `registry.rs:585-592` comment;
  - per fc adjacent fact 4, also the `:597-600` comment.
- **Natives** registered through `HostBuilder` are included in the audit.
- **Moved by** RA.
- **Tally:** r1 6.

9.3 **Sequencing** (eng-r1-5, engineer-r1:558-570).
- **Step 1a** is D8 itself if Chris approves its draft text before 1a is scheduled (C4).
- **Otherwise 1a is a deterministic tiebreak:** literal count, then left-to-right literal-first,
  then is-uploaded.
  - It is a pure function of the pattern strings, never of deploy order or `created_at_unix`.
  - Its tests cover both deploy orders × {in-process, isolation, after restart}, with the same
    winner in all six cells.
- **Step 4b** (left-to-right first) follows the draft approval.
- **Audit item 2** lists the pairs where 1a and 4b differ.
- **Add to D8:** "refusing an overlapping pattern at deploy was rejected: stored pairs still need
  an order, and under coupled modes a lower anchor's owner would gain a veto over a higher one's
  deploys".
- **Moved by** En.
- **Tally:** r1 5, plus 1 condition. That condition, sec-r1-7, is moot under B4-B.

9.4 **Parity cell** (ai-r1-9, ai-r1:500-508). For a crossed same-level pair deployed in both orders,
all of these name the same verb:
- the in-process host;
- a rebuilt node (`reload_all`);
- a `RESTACT_ISOLATION=process` worker;
- discovery's `kind`;
- the facet's `resolve_kind`.

The cell lands with whichever ordering step ships first. Moved by AI. Tally: B15 6–0.

The fact-check adds two notes that were not voted:
- PG sorts `deployments` under the database collation (`pg/store.rs:173`). The "after restart"
  cells should therefore also run on PG.
- Data-plane-triggered hooks are resolved and run in the parent (`wasm_exec.rs:531-543`). A hook
  belongs in the parity cell.

9.5 **restact-mcp `kind_for_route`** adopts the D8 order, as part of the D8 plan step
(ai-r1:525-526; out of motion, with no objection on record).

### 10. D9, shadowing (0118:176-184)

10.1 **Replace the sub-token mitigation** in 0118:182-184 with the reference-host fact:
- "a path-scoped sub-token runs no verb at all, accessors included, and reads only the stored
  representation (`sub_tokens.rs:11-40`, `lib.rs:3651`). So for a reader it bypasses a shadow
  accessor entirely."
- Name the read-only delegated grant as the visitor's mitigation.
- The draft bullet is item 14.6.
- Sources: ai-r1-6 (ai-r1:466-475) and ra-r1-9 (restact-r1:402-408).
- Moved by AI and RA.
- Tally: ai-r1-6 r1 5 plus 1 condition met; ra-r1-9 r1 6.

### 11. D10, sealing (0118:186-208)

11.1 **Split D10 out.**
- Move D10 to its own `proposed` ADR, or mark it "not accepted by this ADR". RA's M-final
  condition, "D10 is not accepted by this adoption", is met either way.
- Keep its draft text out of the phase-1 restact-specs PR: the `verb-sealing` and `verb-sealed`
  rows, the §Verb Resolution sealed paragraph and the `sealed` schema field. They wait until
  phase 2 is implemented and tested.
- If `verb-sealing` is registered at all, register it as `reserved`.
- Reword the 501 clause to "a server that implements sealing but does not advertise the token MUST
  refuse a sealed declaration (501)".
- Specify the interface that sets and clears a seal.
- The split ADR takes these review inputs:
  - arch-12 (pos/architect:342-348);
  - sec-9 (pos/security-expert:404-410);
  - ai-10 (pos/ai-expert:252-254);
  - DX's question whether `RESTACT_VERB_SEALING=off` earns its place.
- Sources: ra-10 (pos/restact-expert:340-347) and eng-15 (pos/engineer:435-438).
- Moved by RA and En.
- Tally: ra-10 r1 6; eng-15 r1 6; B8-A 6–0; ai-10 r1 5; sec-9 r1 5.

### 12. D11, migration (0118:212-225), and the Alternatives

12.1 **Q1(a')** (0118:233-236). Re-argue it from whatever invariant C9 adopts, without relying on
D8 (the ra-r1-1 and A-ra-r2-1 instruction). Pending C9.

12.2 **The audit, rewritten.**
- **What it replaces.** `RESTACT_AUDIT_ANCESTRY=1` (0118:213) and "never blocks boot" (0118:214).
- **Name and modes.** `RESTACT_ANCESTRY_AUDIT` has one value, `only`, and there is no
  serve-and-audit mode.
- **Unknown values.** Any other non-empty value refuses to start, with exit 1:

  `error: RESTACT_ANCESTRY_AUDIT='<v>' is not recognized (expected 'only'); unset it to serve`
- **When it runs.** With the new binary, against the store, before the listener binds. It prints
  `ancestry-audit:` lines and exits before `serve()`.
- **Exit codes:**
  - 0: no findings;
  - 3: findings;
  - 1: the audit itself could not complete.
- **How it opens the store.** As the isolation worker does: on PG it connects without migrations
  (`PgStore::connect_worker`), and on Fs it shares the data directory with a live server. It
  performs no object write. It can therefore run beside a live server, as a one-off container, Job
  or `docker run`, while step 4a still serves. That meets the rule that operators see D8's flips
  before 4b's precedence serves traffic.
- **Items:**
  1. Claims. These use the guard's own primitive (item 4.1), which also catches pre-auth
     `anonymous` owners.
  2. Precedence flips. Each reports the deploy-order, route-order and D8 winners, and natives are
     included.
  3. Orphan definitions: every definition whose anchor object is absent or owned by someone other
     than the definition's owner. Remediation: `POST /admin/reown` with `subtree: true` (sec-10).
- **The before/after classification** is labeled advisory.
- **Line format.** A finding names:
  - the ancestor and its owner;
  - its class (`after`/`before`/`unknown`);
  - the descendant count and the number of other owners;
  - what it hosts;
  - the remediation call.
- **The run ends with:**

  `ancestry-audit: done (<claims> claimed ancestors, <pairs> precedence changes, <orphans> orphan definitions)`
- **With the variable unset,** print one boot line, built from the registry alone and only when
  N > 0:

  `N same-level pattern pairs resolve differently since ADR-0118; set RESTACT_ANCESTRY_AUDIT=only to list them`
- **On PG**, run it from one node or one Job.
- **Black-box test** in `object-binding-test.sh`: exit 3 on a seeded claim, exit 0 on a clean store.
- **Sources:**
  - eng-r1-6 (engineer-r1:571-588) with A-eng-r2-3 (engineer-r2:206-212);
  - dx-r1-3 (dx-r1:381-403) with A-dx-r2-3 (dx-r2:240-257);
  - arch-r1-9 (architect-r1:416-427) with A-ar-r2-4 (architect-r2:170-175);
  - sec-10 (pos/security-expert:412-417).
- **Moved by** En, DX, Ar and Se.
- **Tally:** B7a-1 4–2 (RA and Se preferred two modes, both weighing it lightly); B7b-1 5–1 (RA, also
  lightly); M11 6–0.

12.3 **The runbook "Recovering from `ancestor-claim`"** in `docs/configuration.md` (dx-r1-3,
A-dx-r2-3, eng-r1-8). It covers:
- reading the operator-log line;
- the three remedies:
  - use a different path;
  - the descendants' owners delete first;
  - the operator creates X directly, then reowns X (not `subtree`) to the intended owner;
- reowning with `subtree: true` for orphan definitions, and item 7.4's escape for an orphan at an
  absent X;
- re-creating a deleted root (F5);
- that REOWN is the only exemption source;
- **the check limit:** "A writer who owns 10,000 or more objects or verb definitions at or below an
  absent X is always refused at X, whatever else is there. The refusal reads the same as a claim;
  the operator log line says `check limit reached`. The remedy is the same: the operator creates
  X, then reowns X (not `subtree`) to the writer."

Tally: as item 12.2.

12.4 **Q5** (0118:281-285). Align it with the single `=only` mode. This is a consequential edit of
B7a-1.

### 13. Consequences, Channel reach and Residual risk (0118:360-403)

13.1 **Consequences.**
- **Delete** "Stackumi already pre-creates its roots." (0118:363; dx-r1-4, B19 6–0).
- **Add ai-r1-1's sentence** (ai-r1:369-373, B14 6–0): "D1 fixes the order in which a tree with more
  than one owner may be built: the ancestor first, then other principals' objects beneath it. A
  client that creates objects under a path before the principal meant to own that path has created
  it causes that principal's later create to be refused (409 `ancestor-claim`). Every hierarchy
  sampled in memo B imposes the same parent-first order."
- **Add ra-r1-2** (restact-r1:329-336; r1 4; B29 6–0):
  - deleting an object that has foreign descendants cannot be undone without the operator (F5);
  - host-internal restore, reset and replication writes are not principal creations and are not
    probed (the ADR-0085 D3 precedent).
- **Record F5 in the docs** (dx-r1-9, dx-r1:462-468; r1 6). Put it beside the coupled-DELETE text in
  `docs/configuration.md` and in the client `objects.md`. If C1 is approved, the same paragraph says
  that a coupled DELETE also removes every verb bound under the object's patterns, and that the
  deployer redeploys them after re-creating the object.
- **Add the K sentence** from item 4.1.
- **Rewrite 0118:369-370** (the D8 audit sentence) to describe the `=only` mode.
- **Rewrite the probe-cost bullet** (0118:373-374) to name the bound.

13.2 **Channel reach** (0118:376-385). Make these edits:
- **ai-r1-3** (ai-r1:425-442; r1 6):
  - `docs/http-api.md`: split the 409 row by `restact_code`;
  - `mcp/src/guide/authoring-core.md`: add "What fails when" rows for `object-binding` and
    `ancestor-claim`, plus "bind a forged verb to an object you own";
  - split the 409 row by `restact_code` in the client `error-codes.md`,
    `restact-publish-verbs/SKILL.md`, `publish-options.md` and `seeding-playbook.md`;
  - the client `error-codes.md` `ancestor-claim` row reads "not retryable. An automated client never
    retries it on a timer or poll; surface it with the path.";
  - `authoring-core.md` and the `obj.setAt` row of `script-verb-contract.md:51` gain "a verb that
    writes a path its caller supplies validates the path against the caller's own namespace
    first.";
  - one assertion in `mcp/scripts/m7-data-tools.sh`: `put_object` above a foreign object returns
    a tool result with `isError: true`, never a JSON-RPC error, and both its first text line and
    `structuredContent.detail` contain "not retryable".
- **dx-r1-7** (dx-r1:443-451; r1 6):
  - keep dx-9's list (pos/dx-expert:262-267): the builder `seeding-playbook.md` 409 row,
    `app-architecture.md`, `config-cheatsheet.md`, `docs/authoring-verbs.md`,
    `script-verb-contract.md`, `sdk-cheatsheet.md`, and the client `error-codes.md` row with the
    next step;
  - add to `docs/authoring-verbs.md`, the builder `app-architecture.md` and `seeding-playbook.md`,
    and the client `restact-data-plane` skill: "When more than one principal will write inside a
    subtree, create the container object first, as the principal who should own it. The host
    refuses a container created after another principal's children (409 `ancestor-claim`), and
    only the operator can override that."
- **ai-r1-4's H6 sentence** (item 13.6) also goes in
  `plugins/restact-client/skills/restact-auth-tokens/SKILL.md` and `plugins/README.md`.
- **ai-r1-8's interim guidance** goes in the agent-facing `restact-data-plane` skill: create
  container objects before their children, and prefer server-unique ids for children.

13.3 **H1.** Add H1b (sec-r1-1(e)):
- Definitions orphaned before the upgrade, anchored at an absent ancestor, are not caught when a
  leaf is created below their anchor.
- Audit item 3 lists them.
- The runbook removes them by a reown with `subtree: true`, or by arch-r1-3(f) if Chris approves
  C2.
- Tally: sec-r1-1.

13.4 **H4.** Add H4b (sec-r1-3(d), security-r1:499-504):
- "The probe's latency grows with the creator's own descendants that sort before the first foreign
  one, and a creator can plant rows to amplify that difference and locate foreign paths by
  bisection."
- "K bounds the amplification. The class is the same as the listing's ACL post-filter (`data.rs:845`,
  `:976-987`) and is tracked beside #291."
- Moved by Se. Tally: r1 6.

13.5 **H5.**
- Add "a shadow action can spend a visitor's model budget; a read-only delegated grant prevents it"
  (ai-8).
- Cite the S5 issue, the client definition pin (ai-7, pos/ai-expert:240-243; r1 6). The issue
  names the restact-mcp dynamic tools and the facet's `invoke_verb` as first consumers, and notes the
  draft's defining-object header on `:verb/code` as the read-side precedent.
- Replace the path-scoped-token mitigation with the delegated grant (item 10.1).

13.6 **H6.** Add ai-r1-4's sentence (r1 6): "An agent holding a REOWN operator subject's own
credential, for example a bridge configured with the operator's everyday bearer, is the operator
for D1's exemption on direct requests. Give agents a delegated grant (ADR-0109) or a non-operator
principal."

13.7 **H7 and H7b.**
- **H7** (eng-10, pos/engineer:405-407; r1 6): "Concurrent creation under anchor governance: Q's
  creating write can pass the anchor gate before P's concurrent creation installs an anchor at X;
  no ancestor lock is taken by design."
- **H7b** (arch-r1-8, architect-r1:411-414; B24 6–0): "The probe runs under X's lock, but a
  concurrent creation of `X/q` takes only `X/q`'s lock. A descendant committed between X's probe
  and X's commit ends up below X. The window is one write's duration. Audit item 1 reports such
  objects. Closing it needs an ancestor intention lock, which phase 1 does not take."
- **Se's H7b sentence** (sec-r1-5, security-r1:529-531; B25 6–0): "the window gives a creator
  nothing beyond H2, because creating X earlier, which D1 always allows, reaches the same state; no
  ancestor lock is taken."
- Ar's B1 condition makes H7b the invariant's one exception. That wording waits for C9.

13.8 **The Fs interleave**, if it is not fixed in the store: eng-2's residual (item 4.1).

13.9 **H2 and H3.**
- Add sec-11 (pos/security-expert:419-423; r1 6): name the unauthenticated planting vector (F7),
  with the guidance that a verb which writes a caller-chosen path validates it against the caller's
  namespace. Note that the operator-log line is the clean-up aid.
- Record flow 6 under H2 and H3 (RA's drafting note, restact-r2:204-206).
- The flow-6 text itself is in item 13.10.

13.10 **New "Downstream" section** (after Residual risk). Use the merged text in
`debate/downstream-merged.md` §Downstream (dm:21-118) as voted (B9-text 6–0), with these changes:
- **Flow 6** (dm:87-97). Replace both variant bullets (dm:88-92) with A-ai-r2-2 (ai-r2:130-137;
  B9(a) Variant B 6–0):

  > This is H3, denial by planting, on public, predictable names. It adds no capability: the same
  > principal can already take `ws/<name>` outright under H2 (governed creation is on,
  > `compose.yaml:60`, and `data.rs:2444-2453` admits a self-anchoring create). It is a second,
  > less visible route to the same denial: a client that probes only `ws/<name>` sees nothing
  > (security-r1:80). D1 also removes the silent plant inside a future workspace that today's host
  > admits. On stock stackumi none of H3's mitigations applies (the names are human-chosen, and no
  > operator is configured), so both routes stay unmitigated until one of the remedies below ships
  > or M12 lands.

  The other flow-6 bullets stay: the M12 trigger, `createWorkspace`'s "this name is not available",
  and governing `ws` or using server-unique ids. En's corrected sentence (engineer-r2:286-288) says
  the same.
- **Flow 1.** Replace the reorder's squat-window variants (dm:50-58) with A-ai-r2-3 (ai-r2:162-174;
  B9(b) Variant B 6–0):

  > **The reorder's squat window** (once the anchor exists, the agent could create a child under it
  > before the owner does). No new check is needed for it. The finisher already refuses a
  > sub-anchor someone else created, for 7 of its 8 names (`requireOwned`, `builderSetup.ts:343-346`,
  > applied at `:353-361`; pinned by `builderSetup.test.ts:484-493`). It also refuses a foreign
  > budget-ledger child (`checkLedgerChildren`, `:438-465`, re-run before promotion at
  > `:426-427`). Three gaps remain, and all three exist in today's code with or without the
  > reorder: `${anchor}/wakes-dropped`, which is unmarked by design; a plant between
  > `createGuarded`'s GET and PUT (`:261-266`), since only ledger children are re-checked before
  > promotion and the host has no create-if-absent precondition; and names under the anchor
  > outside the eight probed. Whether to close them is stackumi's design call.

  Correct the `requireOwned` bullet's citation at dm:47 from `:343-377` to `:343-346`, applied at
  `:353-361`.
- **Flow 3.** Drop the B4-dependent sentence (dm:79-80, "If B4 adopts the nearest-ancestor
  admission …"), because B4-B won.
- **Security note** (dm:98-106). Add A-se-r2-4 (security-r2:263-276; B22 6–0) as its last bullet:

  > **Keep the existing checks, and know their gaps.**
  > - `requireOwned` (`builderSetup.ts:343-346`, applied at `:353-361`) and `checkLedgerChildren`
  >   (`:438-465`, run again before promotion at `:426-427`) stay in the reordered flow.
  > - They already refuse a pre-planted child for seven of the eight sub-anchor names, and every
  >   foreign budget-ledger child.
  > - Three gaps exist today in either order, and the reorder does not widen them:
  >   - `wakes-dropped`, which is unmarked by design (`seed-agent-ledger.sh:115-117`);
  >   - a plant between `createGuarded`'s GET and its PUT (`:261-266`), because the host has no
  >     create-if-absent precondition (`data.rs:2551-2563`);
  >   - any name under the anchor outside the eight that are probed.
  > - Whether to close them is stackumi's call.
- **The step-0 canary** (dm:108-110). Drop "(only if dx-r1-8 passes, ballot B21)", because B21
  passed 6–0.
- **Remaining citations.** Correct any remaining `data.rs:2443-2450` to `:2444-2453` (fc flag 3) and
  `builderSetup.ts:262-267` to `:261-266` (fc flag 4).
- **Flows 3 and 4.** Note that stackumi's operator requests must carry the reference host's
  explicit signal (B27; RA's drafting note, restact-r2:226-227).
- **The stackumi issue** lists the three pre-existing gaps as pre-existing items, not as
  consequences of ADR-0118 (RA's drafting note, restact-r2:223-225).
- **The companion edits** at dm:120-127 are item 13.1.
- **Sources:** ra-r1-3, eng-r1-7, dx-r1-4, ai-r1-1, arch-r1-11 and sec-r1-6.
- **Tally:** B9-text, B12, B14, B19 and B22, each 6–0. Five of the six movers made it a condition
  of M1: RA, En, DX, AI and Se.

### 14. Proposed draft and registry text (0118:291-358), for Chris's approval (C5)

Assemble this text for C5. The board recommends it but does not apply it.

14.1 **"and on a server" → "or on a server"** (0118:295). Sources: arch-14 (pos/architect:353-355)
and ra-r1-6(c). Tally: r1 6.

14.2 **ra-r1-6** (restact-r1:369-386). For (a)–(f), the full wording is in ra-8
(pos/restact-expert:323-334).
- (a) Companion sentences on the `object-binding` and `object-policy-inheritance` registry rows.
- (b) The specs PR and the x-restact `featureToken` enum merge with or after step 1b-ii.
- (c) Item 14.1.
- (d) A cross-reference in §Prefix-inherited object policy.
- (e) "the writer" becomes "the principal the write would record as the new object's owner".
- (f) "A server evaluates this rule after every other check that would refuse the write
  (authentication, the creation rule of a governing anchor, and write authorization); a write
  refused for another reason receives that refusal."
- (g) The REQUIRED clause becomes arch-5's wording: "…and MUST do so whenever its advertised
  object-binding mode is `auto-create` or `strict`, or it advertises
  `object-policy-inheritance`."
- (h) "The refusal SHOULD state that resubmitting the request unchanged will not succeed." (B16
  6–0.)
- (i) Withdrawn by RA (restact-r2:92). Se's Form 1 sentence replaces it (security-r1:489-491):
  "A server MAY bound the work it spends on this check. A creating write whose check reaches the
  bound is refused as if such an object existed, and the refusal MUST NOT reveal which of the two
  occurred." RA recommends scoping the MUST NOT to the response's status, code and detail.
- (j) The scope sentence and the REQUIRED clause both gain "on a server with authentication
  configured" (B6-B 6–0).

Tally: r1 5 plus 1 condition (Se's sec-r1-3, now met by B3b-1).

14.3 **The ownerless sentence** (0118:300-301, "counts as owned by the anonymous identity").
- Conform it to item 2.5: an object with no recorded owner is owned by no principal, so it is
  foreign to every writer.
- No member moved draft text for this. It follows from sec-6, and the editor should flag it to
  Chris with the rest of C5.

14.4 **ra-r1-5's verb-tier sentence** (restact-r1:361-368; r1 6). After "a verb's object writes",
add:
- "For a write a verb performs, a server reports the refusal to the verb as that write's error with
  this code where it can decide it at the write; a refusal it can decide only when the invocation's
  writes commit discards them as {{consistency-txn}} specifies."

14.5 **The exemption sentence** (0118:304-306). Use sec-r1-4's restriction text (security-r1:523-524),
which is RA's from ra-1:
- "…the operator subjects named in its configuration, under the restrictions of {{admin-reown}}
  (never a role, group, scope, claim, `public` or `owner` matcher, never the anonymous identity, a
  path-scoped sub-token or a delegated request), for requests whose write the server performs itself
  rather than through a verb (including an accessor) or hook…".

14.6 **The Security Considerations bullet "Substituted definitions"** (0118:344-348). Merge ai-r1-6
and ra-r1-9:
- "…runs code chosen by whoever may bind verbs there (the object's owner under a coupled mode, any
  deployer under `implicit`)…".
- "A caller that cannot trust an object's owner invokes through a read-only delegated grant
  ({{delegated-tokens}}). It admits only function invocations, so a substituted definition it
  reaches can return false output but cannot change state or spend from a typed connector. Where
  `delegated-tokens` is not advertised, this specification gives such a caller no mitigation."
- Make no statement about {{path-scoped-tokens}} beyond that section's own rules.
- Drop the phase-2 seal sentence from the phase-1 text (item 11.1).

14.7 **The §Object Binding deletion paragraph.**
- If C1 is approved, ra-r1-7's text (B17 6–0): on a server advertising `ancestor-creation-guard`, a
  coupled `DELETE` also removes every definition whose binding path's deepest concrete ancestor is
  the deleted object, under the same fail-closed precheck. The companion token's registry row says
  so too.
- If C1 is declined, item 7.3's refusal.

14.8 **draft:1319-1320.** "…lets anyone create a new one at its path, subject to the
ancestor-creation rule ({{object-binding}}), which inherits nothing…" (ra-r1-2; C3).

14.9 **D8's §Verb Resolution text** stays as proposed, plus RA's totality sentence (C4).

14.10 **Phase-2 text is held out**: the sealed paragraph, the `verb-sealed` row, the `verb-sealing`
row and the `sealed` schema field (item 11.1).

14.11 **Registry and errors rows.** AI and RA recommend that the `ancestor-claim` registry and
§Errors rows read true at the bound as well. As proposed, both assert that a foreign object exists.
These are recommendations under C5. No member moved text for them.

### 15. Implementation plan (0118:405-432)

Replace the plan with eng-r1-10's steps (engineer-r1:626-638; r1 5, plus 1 condition, B21, now met).
Keep the current step 1's test inventory and every test cell named above.

- **Step 0.** Measure the guard-active suites against a log-only prototype, and decide the
  conformance leg (item 6.3). The prototype also runs:
  - stackumi's `e2e-m21-agent` leg (`client/e2e/m21-born-with-agent.spec.ts`);
  - `scripts/smoke-m15-agents.sh`.

  Its would-refuse lines go into the Downstream section before the guard merges (dx-r1-8,
  dx-r1:453-460; B21 6–0).
- **Step 1a.** #370, per item 9.3.
- **Step 1b-i.** The probe primitive and its PG override, with item 4.2's tests and item 4.3's
  bench, which sets K. No behavior change.
- **Step 1b-ii.** The switch, the admission function, the guard, the call-time pre-check and the
  409, the token and its conformance check, the exemption, the auto-create rollback with #371, and
  sec-r1-1(b)–(d).
- **Step 1c.** The cascade, after Chris approves C1. If he declines it, item 7.3 instead.
- **Step 1d.** The `=only` audit mode.
- **Ordering.** #285 merges before 1b-ii. The specs PR merges with or after 1b-ii.
- **Review.** Each step is reviewed on its own and runs both executor backends.
- **Phase 2** (the current step 7) belongs to the split D10 ADR.

## Sustained dissents

- **Ar.** Conditional dissent, not triggered: it applied only if B3(a) resolved "no", and B3a-yes
  carried 6–0.
- **En.** Conditional dissent, not triggered: void if B3 landed on B3a-yes with B3b-1 or B3b-2 and
  D3 took eng-r1-1's SQL. Both happened.
- **AI.**
  - **On M7:** conditional dissent, not triggered. It applies only if Chris declines C1, which is
    pending. The text is quoted under C1 below, so that Chris sees it when he rules.
  - **On M1, the strict-count objection:** no dissent text was filed. Her recorded line (ai-r2:268)
    is: "approve-with-conditions: B2, B9, B14. B1 either option. sec-r1-1, sec-6 and dx-r1-9 already
    pass."
- **RA.**
  - His written dissent was conditional on B6-A or B4-A carrying. Neither did, so it is not
    triggered.
  - His objections to M1 and M-final are sustained through B1's failure, but he filed no dissent text
    for that outcome. His recorded M1 condition (restact-r2:269-270) is: "B1 as merged in
    A-restact-expert-r2-1 (B1-A's framing with B1-B's three qualifiers); B9-text with B9(b) Variant B;
    B29; B23 if B4-A carries."
- **DX.** "None."
- **Se.** Conditional dissent, not triggered: it applied only if B3(a) resolved "no" or B3(b) resolved
  B3b-3. Her conditional M7 objection would have needed both C1 declined and her B26 correction ruled
  out of order. The correction is in order, because it is to her own amendment.

## What the board could not settle

Each item lists the options and each member's one-line recommendation. Members recommend; they do not
vote on these.

**C1. The cascade, which reverses ADR-0030's exact-path choice.**
- **Approve:** a coupled `DELETE /v1/X` removes every definition anchored at X (sec-r1-1(a); draft text
  ra-r1-7, B17 6–0; tracked as stackumi/restactd#373). It ships as step 1c.
- **Decline:** B26 as corrected by A-se-r2-5 (item 7.3), which is also a draft change. B26 passed 5–1,
  and AI objects.
- **Recommendations.** All six recommend approving.
  - Ar: "B26 is the only acceptable fallback."
  - En: about 30 lines, as step 1c; B26 is cheap if you decline.
  - AI: B26 leaves the deleter's own anchored definitions as orphans.
  - RA: ra-r1-7 gates it on the companion token, so an older coupled server stays compliant.
  - DX: one rule a developer can predict; if you decline, B26's refusal says what blocks the delete.
  - Se: if you decline, every coupled DELETE leaves live orphans (H1b), and the minimum replacement is
    B26 as corrected.
- **AI's conditional dissent, which triggers if you decline C1** (ai-r2:297-301, verbatim):

  > If Chris declines the ADR-0030 cascade (C1), B26 is not a safe substitute. It lets the deleter's
  > own `X/{id}:…` patterns, accessors included, outlive X. They then run, with the caller's
  > authority, on any object another principal later creates below the absent X, with no ancestor
  > there to consent to. Both B1 invariants and M7's premise are then false. Approve C1, or have B26
  > refuse while any definition is anchored at X, the deleter's own included.

- **Facilitator's note.** AI wrote this against the ballot's B26 wording. Se's correction,
  A-se-r2-5, refuses "while any non-native definition is anchored at X …, whoever owns it", so the
  deleter removes its own definitions first. That is the second remedy AI names. AI did not see the
  correction, because the papers were written in parallel, so her vote and dissent stand as cast.

**C2. arch-r1-3(f), an amendment to ADR-0111.**
- **Approve:** "A reown without `subtree` also selects stored deployments anchored at `path`
  (`registry::concrete_ancestor(route) == path`)."
- **Decline:** the reown response and `dryRun` list the anchored definitions left with the old owner,
  and the remediation says `subtree: true`. Declining also makes the last sentence of arch-r1-1 and of
  A-ra-r2-1 ("Deletion and reown never leave a definition holding authority its anchor no longer
  grants") false (architect-r2:26-29).
- **Recommendations.** All six recommend approving.
  - En: one more selection predicate in `admin_reown`.
  - AI and DX: otherwise the old owner's code sits over the new owner's object.
  - Se: listing them in `dryRun` "is documentation, not a guarantee".

**C3. draft:1319-1320.** Approve ra-r1-2's amendment (item 14.8). All six recommend approving, because
F2 makes the current text false.

**C4. D8's draft text, and whether step 1a is D8 itself.**
- All six approve.
- Ar, En and DX: approve early, so that 1a is D8 and operators meet one precedence change and one
  audit.
- RA: also add the sentence that D8's totality holds only for today's two segment kinds, and correct
  `concepts.md:91`.
- AI (weighed lightly): the parity cell ships with whichever ordering step lands first.
- Se: the nearest-ancestor admission no longer waits for 4b. That admission is moot in phase 1 under
  B4-B.

**C5. Draft and registry text.** The items are listed in section 14 of the work order.
- All six approve Se's Form 1 sentence in place of ra-r1-6(i), and (j) per B6-B.
- RA: scope the MUST NOT to the response's status, code and detail; make the `ancestor-claim`
  registry row cover the bound.
- AI: make the registry row read true of the bound. The texts that matter most for agents are the
  Security Considerations bullet, D5's client sentence and (h).
- Se: add sec-r1-4's restriction text.
- Facilitator: the anonymous-identity sentence (item 14.3) needs conforming, and no member moved text
  for it.

**C6. X4, the `discovery.rs:96` versus `feature-tokens.md:57` divergence.**
- **Options:** file it as its own issue, and/or resolve it toward the registry.
- **Recommendations:**
  - Ar and En: file it, and resolve it toward the registry there, outside the phase-1 diff.
  - DX: file it and resolve it toward the registry ("that satisfies both camps").
  - AI (weighed lightly): file it.
  - RA: resolve it toward the registry, because otherwise the draft follows the implementation.
  - Se: resolve it toward the registry, because an unconditional `object-binding` promises a coupled
    mode the host may not enforce.

**C7. The operator signal (B27 makes it required on the reference host).**
- **Undecided:** its name, and whether it is registered beside {{admin-reown}}, which would be a
  registry change.
- **Recommendations:**
  - Ar: keep it a reference-host mechanism, and register it only if interoperability needs it.
  - En: no preference.
  - AI: name it so that no bridge or SDK sends it by default, and keep restact-mcp's header set closed
    to it.
  - RA: if it is a header, register it beside {{admin-reown}}.
  - DX: document it beside `RESTACT_ADMIN_REOWN`, and have the operator log say when a REOWN subject
    is refused because it lacks the signal.
  - Se: keep it out of restact-mcp's forwarded header set (`mcp/src/host.rs:555-568`).

**C8. REOWN `sub:`-only as the exemption source.** All six confirm it.

**C9 (new). The text of D1's invariant (0118:81-85; ballot B1, which failed 3–3).**
- **Options:**
  - (a) A-ra-r2-1 (restact-r2:40-52), the nearest passable variant, quoted below.
  - (b) Keep the proposed text: "the set of principals who own an ancestor of an existing object
    never grows, except through an operator act."
  - (c) Ask the board for a one-line confirmation round on (a).
- **A-ra-r2-1:**

  > "**No creation adds ancestor authority over another principal's object.** Ancestor authority
  > over an object means owning an object above it or, under a coupled mode, a definition anchored
  > above it (under `implicit`, any deployer may bind verbs anywhere; D9). Once an object exists,
  > the set of principals holding ancestor authority over it grows only by that object's owner's own
  > act, or by an operator act on a direct request; no other creation adds a principal to it.
  > Deletion and reown never leave a definition holding authority its anchor no longer grants."
  >
  > Plain-language summary (DX's modifier), kept only if B4-B carries: "No object is created above
  > an existing object owned by another principal, except through an operator act."

- **What each member's record says about (a).**
  - **Se's modifiers are already in (a):** "on a direct request", and "grows".
  - **AI's objection is met:** the definition clause is scoped to coupled modes.
  - **DX's objection is met:** there is no "fixed at birth". DX asked for his lead to be the bold
    lead, not a summary: "No object may be created above an existing object owned by another
    principal, except by an operator act on a direct request." (dx-r2:319-320, :296-300).
  - **En's objection is met:** there is no "fixed when the object is created".
  - **Ar's B1 condition is not in (a):** he asks that the invariant name H7b as its one exception
    (B24).
  - **Ar also notes** that (a)'s last sentence is false if Chris declines C2. ra-r1-1's original last
    sentence, "Under a coupled mode, no definition outlives the object whose ownership admitted its
    deployment", stays true under either C2 ruling (architect-r2:26-29).
- **Effect of adopting (a):**
  - RA's B1 condition is met.
  - AI's "B1 either option" is met.
  - M1 and M-final go to 6–0. RA's C1 and C5 parts are still pending.
- **What follows C9:**
  - Q1(a') is re-argued from the adopted text (item 12.1).
  - The frontmatter summary (0118:6-7) is conformed to it.

## Downstream and follow-ups

**Required before the phase-1 PR merges: the stackumi issue** (ra-r1-3, inside B9-text).
- One issue on stackumi/stackumi lists the adopted Downstream items (item 13.10):
  - flows 1–6 with their changes;
  - the at-upgrade repair;
  - the client handling of `409 ancestor-claim`;
  - the `RESTACT_ADMIN_REOWN` Helm value and the explicit signal;
  - the security note;
  - the three pre-existing gaps;
  - Security's out-of-motion point: keep an agent's restraints out of agent-owned subtrees.
- The ADR links the issue.
- Status: **not filed.** A search of stackumi/stackumi on 2026-10-17 found no ADR-0118 or
  `ancestor-claim` issue. The related stackumi/stackumi#631 (the plant/hijack issue the ADR cites) is
  open.

**Required before acceptance: the M12 parent-authority issue** on stackumi/restactd (B18, ai-r1-8,
A-ar-r2-3). It contains:
- **Labels:** one type label, an `area:*` label and the Program field.
- **Triggers:**
  - E1 flows 1, 2 and 6;
  - the first deployment that needs a non-owner to create beneath another principal's object
    without the operator, or the first reported squat.
- **The `create` policy action.**
- **The two consent sources:**
  - a `create` grant on the existing ancestor from its owner;
  - a `create` grant on the absent X from the owner of the objects below. That is the only
    delegation the invariant permits.
  - A governed-creation `write` grant counts as neither.
- **Cases to evaluate:** H2 workspace-name squatting, and born-with-agent's two-party tree.
- **The plug-in point:** the creation-admission function.
- **Design inputs:**
  - the withdrawn nearest-ancestor admission (arch-r1-10's rule, with A-se-r2-1's conditions (b)–(d)
    and fact-check flag 2);
  - DX's designated-owner creation;
  - a link to Ar's future parent-required hierarchy-mode ADR.
- **What stays in ADR-0118:** orphan definitions.
- **Status: not filed** (searched 2026-10-17).

**Existing issues the work touches:**
- #292 and #213: this ADR.
- #370: step 1a (D8).
- #371: closed by eng-8 in the same PR (item 3.3).
- #373 ("pattern verb definitions survive their anchor's DELETE"): C1's subject. The step-1c PR names
  it.
- #285: merges before 1b-ii.
- #205: the 503 for store errors.
- #291: H4b is tracked beside it.
- #378: the query plan. Reuse item 4.2's operator pair and plan-shape helper. fc adjacent fact 1 shows
  that the existing `PgStore::query` shape walks the primary key.
- #380: the `nextPageToken` finding, already filed.

**Out-of-motion findings** (r1-tally §6, updated by round 2). The facilitator proposes each
disposition; none was voted.

| Finding (source) | Proposed disposition |
|---|---|
| S5, the client definition pin (ai-7) | File; cite it in H5. Adopted (r1 6); not found filed |
| X4 divergence (C6) | File, per Chris's C6 ruling |
| `secret_mount_put` `$owner` stamping of a legacy ownerless slot, against ADR-0111 D1 (`data.rs:585`/`:669`; arch-r1-2, A-ar-r2-1) | File separately, as A-ar-r2-1 says. Not found filed |
| restact-mcp: omit `structuredContent` on `isError` results; mark `ancestor-claim`, `object-binding` and `delegation-bound` non-retryable when MCP gains the field (SEP-2643) (ai-r1:512-524) | One bridge issue. Not found filed |
| restact-mcp `kind_for_route` adopts the D8 order (ai-r1:525-526) | D8 plan step (item 9.5) |
| Optional agent-behaviour eval (ai-r1:527-531) | File as an enhancement, or drop |
| Per-principal object-count quota (engineer-r1:645-646) | File. It bears on Se's amplification case, which the bound now caps |
| restactd argv surface: `restactd audit`, `restactd reown` (engineer-r1:647-649) | File as an enhancement |
| Extend `operator_root_delete` to orphans (engineer-r1:610-611) | Optional; implementation note (item 7.4) |
| Parent-required hierarchy-mode ADR (architect-r1:452-454) | A future ADR, linked from the M12 issue |
| `Registry::anchored_under(prefix)` (architect-r1:455-458) | Implementation note (item 3.7) |
| Refuse a coupled DELETE of an object with foreign descendants (restact-r1:419-425) | File its own issue. It is distinct from A-se-r2-5, which keys on definitions anchored at X, not on descendant objects. Se: it "hands a squatter a veto" (security-r1:374); DX leans toward refusing |
| `restact_grpc_code` → `FAILED_PRECONDITION` for `ancestor-claim` (restact-r1:426-429) | Registry note for Chris, with C5 |
| D8 totality holds only for today's two segment kinds (restact-r1:430-432) | Inside C4 |
| M12 consent primitive (security-r1:560-568) versus arch-r1-11's wording | Reconciled by A-ar-r2-3; goes into the M12 issue |
| Covering index `((attrs->>'$owner'), object_path text_pattern_ops)` (security-r1:569-573) | Not needed under Form 1. Bench note only |
| GET /v1 scan-cap `nextPageToken` names unreadable paths (security-r1:574-585) | Already filed: #380 |
| Same pattern-operator fix for `query` (engineer-r1:642-644) | Already filed: #378 |
| stackumi: keep an agent's restraints out of agent-owned subtrees (security-r1:586-587) | In the stackumi issue |
| Designated-owner creation (dx-r1:472-475) | M12 issue |
| A pre-announced objection to any warn-only mode (dx-r1:476-478) | Recorded. Nothing proposed; none adopted |
| Does `RESTACT_VERB_SEALING=off` earn its place (dx-r1:283-286) | Review input to the split D10 ADR |

**New in round 2 and the fact-check** (not voted):
- **Flag 5, settled.** The parent authorizes nothing (item 1.3).
- **PG and restart.** PG orders `deployments` under the database collation (`pg/store.rs:173`), while
  Mem and Fs sort bytewise. After a restart, a tie may resolve differently on PG. This goes into the
  #370 work (item 9.4).
- **Hooks under isolation.** Data-plane-triggered hooks resolve and run in the parent under
  `RESTACT_ISOLATION=process` (`wasm_exec.rs:531-543`). This goes into the #370 parity cell.
- **Stale comments.** The `registry.rs:588-592` and `:597-600` comments are contradicted by #370 (item
  9.2).
- **No create-if-absent precondition.** The data plane has none (`WritePrecondition` has only
  `IfMatch` and `Cas`, `data.rs:2551-2563`). That is the root of stackumi's GET-then-PUT gap.
  Proposed: file an enhancement if stackumi asks for one; nobody moved it.
- **H4b remains** under Form 1: the bound hides the cause, not the timing.
- **RA's open-to-auth case was not moved** (restact-r2:171-173). Ancestors the anonymous principal
  creates while a host is open persist after authentication is turned on, and the ADR records only
  the reverse transition (0118:367-368). Proposed: a Consequences sentence, raised with Chris under
  C5.

## Process notes

**Rounds run:**
1. **Phase 1.** `phase1-brief.md`, then six position papers (`positions/*.md`).
2. **Research.** `research-questions.md`, research memos A, B and C, and `debate/contested-points.md`.
3. **Debate round 1.** `debate/round1-brief.md`, six round-1 papers, then `debate/r1-tally.md`.
   Members wrote in parallel. Only Se read the other round-1 papers, so most votes were counted on
   predecessor ids.
4. **Fact-check.** `debate/fact-check-r1.md`, by the researcher, covering flags 1, 4, 5, 3 and 2.
   Sources: restact at `c5aca4e`, stackumi at `bf2dfdad`, and one PostgreSQL 16 run on one 211,104-row
   dataset.
5. **Merged Downstream text.** `debate/downstream-merged.md`.
6. **Debate round 2, the final round.** `debate/round2-brief.md`, `debate/round2-ballot.md` (B1–B29,
   C1–C8), and six round-2 papers.

**Fact-check corrections that changed votes:**
- **Flag 1 (the PG plan).**
  - Form (a), `LIMIT 1` with no ORDER BY, seq-scans 10k-row prefixes under literal plans.
  - Form (b), arch-r1-5's plain `ORDER BY`, walks the primary key.
  - Forms (c) and (d), with `USING ~<~`, use the index in every mode.
  - Effects: Ar withdrew arch-r1-5. Se's "equivalent" fell. AI and DX moved to B3a-yes. Se added the
    index-name assertion (A-se-r2-2).
- **Flag 2 (the admission under literal count).** Se withdrew sec-r1-7(a), and RA withdrew his safety
  concern. B4 went to M12 anyway.
- **Flag 3 (flow 6).** A squatter can already take `ws/<name>` outright. En retracted his sentence,
  RA conceded B9(a), and AI refined the flow-6 text.
- **Flag 4 (the squat window).** `requireOwned` and `checkLedgerChildren` already cover 7 of 8 names,
  leaving three pre-existing gaps. RA conceded B9(b), and AI and Se corrected the citations.
- **Flag 5 (#370).** It settled the wording: the parent authorizes nothing.

**Crossings and how they resolved:**
- **B1.** The two authors crossed sides, and the item failed 3–3. It is C9.
- **B5.** Four Form-1 detail texts were offered in parallel: A-eng-r2-2, A-ai-r2-1, A-se-r2-3 and
  A-dx-r2-1. En, AI and Se each deferred final copy to DX, so DX's carries.
- **B20.** DX's bound log line supersedes En's example.
- **B26.** Se corrected it in the same round in which AI objected to the earlier wording.
- **B9(a) and B9(b).** AI's refinements carry Variant B.
- **B11.** The consent-model conflict dissolved in A-ar-r2-3.
- **B23.** Moot under B4-B.

**Limits on confidence:**
- **Parallel writing in the final round.** Every round-2 refinement was voted on, in its exact
  wording, by its author alone. Each narrows or clarifies the text the others voted on, and none
  reverses another member's vote, so the tally counts it under the line it refines. The full list is
  in `votes.md` §2.1.
- **Two votes are read with judgment** (`votes.md` §6):
  - AI's "B1 either option" on M1, which makes the count 4–2 or 5–1;
  - Se's B5 condition, read as met.

  Neither reading changes any motion's outcome.
- **Not measured or reproduced:**
  - K has not been benched on any backend; step 1b-i sets it.
  - The PG plan evidence comes from one PostgreSQL 16 run on one dataset, and its timings are
    indicative only.
  - #370's divergence is established by reading the code, not reproduced.
  - The wording's effect on agents is unmeasured (AI's optional eval).
- **Phase 5 is not done.** The amendments are not applied to ADR-0118. The facilitator was
  instructed to write only `votes.md` and this report, and to edit no other file. The ADR still reads
  as proposed.
