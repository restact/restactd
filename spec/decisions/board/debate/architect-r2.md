# Architecture Expert — debate round 2

Citations follow the ballot: `architect-r1:N` is `debate/architect-r1.md` line N, and so on;
`fc` is `debate/fact-check-r1.md`. Code paths are in the `sec-binding-adr` worktree. I checked the
ballot's party map: I am party to B1, B2, B3(a), B4, B7(a), B7(b), B8 and B9(a), and B29 asks me to
confirm a predecessor vote.

One principle runs through my answers below, so I state it once. **Ship the strict form in
phase 1. Loosening later is additive, because a 409 becomes a 201 and no client breaks.
Tightening later is a behaviour break, because a write that succeeds today starts to refuse.** It
is why I concede B4 (the admission loosens, so it can wait) and hold B3(a) (the bound tightens, so
it cannot).

## Contested items

### B1. The invariant's wording: concede to B1-B

**RA's strongest point.** The invariant has to be a sentence a second implementation can test.
ra-r1-1 states a creation rule ("a new ancestor of it may be created only by that object's owner, or
by the operator on a direct request", restact-r1:323-324), and that is the test oracle the Engineer
asked for (engineer-r1:155-160). My heading, "fixed at birth", is the phrase that En, AI, DX and RA
all called false in ra-5. The tally's note (b) is also right: my rationale for the "authority set"
framing (architect-r1:207) existed only to survive the nearest-ancestor admission, which I now send
to M12 (B4).

**Concede.** With B4-B, ra-r1-1's first clause is true as written, apart from H7b. It is also more
robust than mine to Chris's pending rulings. My last sentence ("deletion and reown never leave a
definition holding authority its anchor no longer grants") is false if Chris declines C2 (the
arch-r1-3(f) reown amendment). ra-r1-1's definition clause stays true under either C2 ruling. I
withdraw arch-r1-1.

**Condition:** B24. The invariant names H7b, the concurrent window, as its one exception.

**Editorial note for RA (not a condition).** Clause 2, "changes, other than by deletion, only by
its own owner's act", leaves out the operator's direct request, which clause 1 allows. As written, a
conformance author would read the operator exemption as non-compliant. "…only by its own owner's
act or by the operator on a direct request" fixes it.

### B2. The creation predicate: hold B2-A, refined so that it meets the Engineer's condition

**En's strongest point** (engineer-r1:202-203): a bool passed by each site is a second source of
truth, and it can drift from the predicate that stamps `$owner`.

**Response.** The drift En fears exists today, and it comes from re-deriving the predicate, not from
passing it.
- `check_creation_gate` decides creation for itself, from `$owner` presence (`data.rs:2440-2442`).
- Four sites stamp from `fresh.is_empty()` (`data.rs:1279`, `:1462`; `wasm_exec.rs:879`, `:1160`).
- `secret_mount_put` stamps from `$owner` absence (`data.rs:585`).

Every site already computes one local under the object lock and uses it for `$owner`, provenance
and the lifecycle hook (`data.rs:1375`, `:1385`, `:1418`). If the guard takes that same local, then
each write has exactly one value. That gives En "the stamping predicate, with no second source",
and gives AI "explicit, so you can see which site decided" (ai-r1:255-256). The definition is
arch-2's own, so the refined text meets En's M1 condition "A-architect-2".

**A-architect-r2-1** (refines arch-r1-2; exact text):
> "A creating write is one where the object had no stored state before this write. Each creating
> site computes that value once, under the object lock, as `fresh.is_empty()`. That is the local
> it already uses to stamp `$owner` and provenance (`data.rs:1279`/`:1375`, `:1462`;
> `wasm_exec.rs:879`, `:1160`), and the site passes that same local to the creation-admission
> function as `creates`. The guard never derives creation for itself, whether from `$owner`
> absence or any other test. `secret_mount_put` is the one site whose own local is "`$owner`
> absent" (`data.rs:585`). It passes `fresh.is_empty()`, and its `$owner` stamping of a legacy
> ownerless slot (`:669`, against ADR-0111 D1) stays the separately filed issue. Test: A-engineer-3's
> cell, an update to an existing ownerless object that has a foreign descendant succeeds, at each
> of the five sites."

### B3(a). A bound in phase 1: hold B3a-yes

**DX's strongest point** (dx-r1:175-182). Under a cap K, P cannot re-create its own deleted root
above 10,000 of its own rows. On stock stackumi nobody can do it for P (E2). And measuring should
come before capping.

**Response.**
- **Cost per request has to be a constant.** The guard runs with the other creation gates inside
  X's object lock (`data.rs:1274`, and the comment at `:1354-1356`). A refused create is unmetered
  and holds that lock (security-r1:170-172). Without a bound, each refused attempt walks as many
  rows as the creator chose to plant, and a client loop multiplies it: flow 1 retries every 30 s
  (architect-r1:11-12). A bench can choose K, but it cannot remove the need for one.
- **The measured plans agree** (fc flag 1). The bounded statement (form (d)) visits at most K rows
  in every plan mode. The unbounded forms visit every own row (form (c): 10,001 for `ws/`), or, in
  form (a)'s custom plan, the whole table (210,001). The bound also caps the cost of the planner's
  misestimates.
- **Correction to my round-1 reason.** I said that adding the bound later "changes the trait's
  return type and every backend" (architect-r1:149-151). `Store` is crate-internal (`lib.rs:37`
  re-exports only `Cursor` and `QueryObject`), so that cost is three in-tree backends, not an
  ecosystem break. My stronger reason is the principle above. A bound added after release refuses
  creates that succeed today. A bound shipped now and raised later is additive.
- **Measure-first is kept.** K's value comes from eng-r1-3's bench, and dx-r1-6's "a documented
  constant, not a new env var" (dx-r1:440) stands. DX's cost case is real but narrow: re-creating
  one's own deleted root above K of one's own rows. Stackumi configures `RESTACT_ADMIN_REOWN` for
  flows 3 and 4 in any case (B9), so the operator path exists wherever the guard ships.
- **DX's copy objection** ("nothing foreign was found", dx-r1:177) is a B3(b) question. Form 1's
  text, which is true in both cases, answers it (security-r1:205-209). I vote B3b-1.

**A-architect-r2-2** (refines arch-r1-4 for B3 and B4; exact text):
> "`probe_foreign_descendant(prefix, owner, bound) -> Result<Probe, StoreError>`, where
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
> an absent X needs the operator to create X.""

The text strikes "unless r1-10 admits" (B4). The line about returning the path and owner records
a gap in the merge, not new scope. eng-r1-1's select list returns only `n, is_foreign`
(engineer-r1:510), but sec-4 and dx-r1-5 (B20) both log the foreign path and its owner.

### Fact-check flag 1: arch-r1-5's SQL, withdrawn (not a ballot line, but it bears on M3)

The researcher measured my form. Plain `ORDER BY object_path` sorts under the database collation,
which the pattern index cannot deliver, so it walks the whole primary key (211,104 rows) for any
prefix of 1,000 rows or more, and under a generic plan even for an empty prefix (fc form (b),
fc:100-105). The flag also notes that my SQL never included the `$4` my prose cited. **I withdraw
arch-r1-5 in favour of eng-r1-1's bounded statement**, which is fc form (d) and was index-served in
every cell. My M3 condition "arch-r1-5" maps to eng-r1-1. Security's "equivalent" (security-r1:464-465)
falls with my form (fc:259-264).

### B4. The nearest-ancestor admission: concede to B4-B

**RA's strongest point** (restact-r1:59-68). It rescues none of E1's six flows, and its safety
argument was unverified. **Security's** (security-r1:86-100). It is safe only under D8, and it must
never admit over a foreign definition.

**What flag 2 settles in my favour.** Under literal count, P's best rank is |A|+3 whether or not it
owns X. Security's sentence "Owning A alone gives P only `A/{id}/{id}/lit/lit`" (security-r1:94)
missed `A/{id}/d/lit/lit`, which is anchored at A and also scores |A|+3 (fc:543-597). So my claim
at architect-r1:222-223 stands as computed.

**Why I concede anyway.**
- **Security found a real hole in my rule.** arch-r1-10 admits when the probe returns `Foreign`
  (architect-r1:430-432), and once sec-r1-1(b) counts orphan definitions, `Foreign` includes them.
  My rule as written would admit over a foreign orphan, which is Security's F2 aimed at P
  (security-r1:96-99).
- **It rescues nothing today.** Flow 1's nearest ancestor belongs to the workspace owner. Flows 2, 5
  and 6 have a nearest ancestor owned by someone else, and flows 3 and 4 are roots or agent anchors
  (restact-r1:59-64).
  My round-1 claim that it "recovers flow 3" (architect-r1:228-230) holds only where the deleter
  owns the parent, and no stackumi flow has that shape.
- **Sequencing.** Under sec-r1-7's "D8-primary only", a phase-1 admission could not switch on until
  4b. 4b waits on Chris's draft text and on the audit. Phase 1 would then carry a mechanism that
  needs phase 4b's machinery, which is the dependency my lens exists to refuse.
- **Hidden coupling.** The admission is safe only while the pattern grammar lets P put literals
  after a wildcard (`registry.rs:547-561`), and while today's two segment kinds hold (restact-r1:430-432).
  Any future grammar change would have to re-prove it.
- **The principle.** The admission is a loosening, so adding it later breaks no one. Removing it
  later would.

B18's design input (iii) should carry arch-r1-10's rule, sec-r1-7's conditions and flag 2's
computation together. The M12 design can then see that the D8-only clause may be stronger than the
objects case needs, and that the definitions clause is not optional. A-architect-r2-3 says so.

### B7(a). Audit run modes: concede to B7a-1

**En's strongest point** (engineer-r1:416-427). `restactd` has no argv, and its one mode switch,
`RESTACT_WORKER`, returns before `serve()`. A mode that audits and exits can be black-box tested by
exit code. A background mode needs log scraping on a live host, and nothing consumes it.

**Concede.** My rule, that operators can see D8's flips before 4b serves (architect-r1:418), is met
by `=only` alone. Run with the 4b binary against the production store before that binary serves
(on PostgreSQL, eng-r1-6's one-off Job), it lists exactly the flips. A serve-and-audit mode would add
a second run mode, with a full-store scan on a serving node and duplicate runs across PostgreSQL
replicas, and it buys nothing `=only` does not.

**A-architect-r2-4** (refines arch-r1-9; exact text):
> "The rule: operators can see D8's flips before 4b's precedence serves traffic.
> `RESTACT_ANCESTRY_AUDIT=only` (A-engineer-r1-6) meets it: run with the new binary against the
> store before that binary serves, it exits before `serve()`, non-zero on findings. There is no
> serve-and-audit mode. Audit item 1 uses A-architect-r2-2's primitive. The before/after
> classification is labeled advisory."

### B7(b). The variable's name: concede to B7b-1

I took `RESTACT_AUDIT_ANCESTRY` from the ADR itself (`0118:213`). It is not an architectural point.
`RESTACT_ANCESTRY_AUDIT` matches the `ancestry-audit:` line prefix that eng-r1-6 and dx-r1-3 both
use, so the variable and its output read in the same word order. I concede, and M11's text changes
with it.

### B8. Security's M10 condition naming arch-12: hold B8-A

**Security's strongest point** (security-r1:350-351). arch-12(b) is the most important phase-2
constraint, since "a seal offered where the guard is inactive protects nothing". A "review input"
could be dropped.

**Response.** I agree on its weight. But this ADR accepts no D10 text (ra-10, 6-0), so a condition
here would bind nothing that this acceptance ships, and the condition would dangle. That status
misleads in the same way that made me support the split. Security gives its own sec-9 exactly the
standing I ask for arch-12: "phase-2 review requirements", carried with arch-12 and ai-10
(security-r1:345-346). B8-A means M10's text names arch-12, sec-9 and ai-10 as requirements the split
ADR's review must answer explicitly. That keeps their force without a condition that can never be
checked. **Hold.**

### B9(a). Flow 6: hold Variant B

**RA's strongest point** (restact-r1:38-42). Workspace names are public and predictable. Under D1
a plant at `ws/<name>/x` denies the name, and "nobody can clean it up".

**Response.** Flag 3 settles the capability. Any authenticated principal can already create
`ws/<name>` outright, and taking a name denies it (`data.rs:2444-2453`; ADR-0085:177-179; fc:485-494).
D1 adds a second route to the same denial. Security's two qualifiers are fair: the route is
stealthier, and its prize is smaller, denial without root ownership (security-r1:75-81). The
operator can clear either route, and stackumi configures one under B9. What RA most needs is in the
merged text already: "It is a named trigger of the M12 issue". **Hold.**

### B29. My predecessor vote on ra-6, carried to ra-r1-2

**Confirm, and drop the condition.** My vote was AwC(arch-r1-10) on ra-6, and the condition
concerned only the admission clause that ra-r1-2 removes. Everything else in ra-r1-2 I already
support: the F5 consequence (= dx-7), host-internal writes not probed (my arch-r1-6), and the
draft:1319-1320 amendment (C3). So it is approve.

## Ballot

- **B1:** B1-B, condition B24 (H7b named as the invariant's one exception).
- **B2:** B2-A, as refined by A-architect-r2-1.
- **B3(a):** B3a-yes.
- **B3(b):** B3b-1. One refusal, no new index or migration, and it closes Security's oracle
  (security-r1:174-227). Form 2 would also be sound. I weigh the copy lightly.
- **B4:** B4-B.
- **B5:** B5-C. DX owns the copy. Under B3b-1, DX rewords it so that it does not assert existence.
  I weigh it lightly.
- **B6:** B6-B. arch-5's own words were "advertise the token from the same predicate"
  (positions/architect.md:310-311). Once the guard's switch includes `auth_configured`
  (eng-r1-2), an advertisement from `coupled || inheritance` alone is a second predicate. One
  inference of mine also counts against "trivially true": a host that once ran with
  authentication keeps its stored owners after a restart without it.
- **B7(a):** B7a-1.
- **B7(b):** B7b-1.
- **B8:** B8-A.
- **B9-text:** approve.
- **B9(a):** Variant B.
- **B9(b):** Variant B (fc flag 4, fc:273-279).
- **B10:** approve (my arch-r1-3; (f) is Chris's, C2).
- **B11:** approve, as refined by A-architect-r2-3 (below).
- **B12:** approve.
- **B13:** approve. Its `verbs_anchored_at` should share one anchor index with the cascade, the
  reown, (b) and audit item 3 (architect-r1:455-458).
- **B14:** approve.
- **B15:** approve. The cells should include a PostgreSQL restart, because PG orders `deployments`
  under the database collation, which gives a third registry order (fc:620-623). They should also
  include a data-plane-triggered hook, which resolves in the parent (fc:611-614). These are notes,
  not conditions.
- **B16:** approve.
- **B17:** approve.
- **B18:** approve. (iii) carries arch-r1-10, sec-r1-7 and flag 2 (see B4).
- **B19:** approve.
- **B20:** approve.
- **B21:** approve.
- **B22:** approve.
- **B23:** approve, as M12 design input under B4-B.
- **B24:** approve (mine).
- **B25:** approve. It complements B24.
- **B26:** approve. If Chris declines C1, it is the one fallback that keeps M7 sound without
  touching dispatch.
- **B27:** approve, required on the reference host. It is one more input to the one edge-computed
  exemption boolean (arch-r1-6), and it adds no new path.
- **B28:** approve (the condition reduces to sec-r1-1).
- **B29:** confirm, approve ra-r1-2 unconditionally.

**A-architect-r2-3** (refines arch-r1-11's M12 half; dissolves the conflict noted in tally §6;
exact text):
> "The M12 issue names E1 flows 1, 2 and 6 as triggers. It records one consent source for each half
> of M12. (1) To create a child below an existing ancestor (the child-squat half), the consent is a
> `create` grant on that ancestor from its owner. (2) To create a new ancestor X above existing
> objects (flow 1), the consent is a `create` grant on the absent X from the owner of those objects
> (security-r1:560-568). That is the only delegation B1's invariant permits. A governed-creation
> `write` grant counts as neither. The withdrawn nearest-ancestor admission is recorded under
> B18(iii) with arch-r1-10's rule, sec-r1-7's conditions and fact-check flag 2."

In round 1 I named only (1) (architect-r1:446-447) and merged the two questions. Security's
primitive answers (2), and the invariant I now accept names the descendants' owner, so the two
texts no longer conflict.

## Final motion votes

- **M1:** approve-with-conditions: B2-A, B10, B24.
- **M2:** approve.
- **M3:** approve-with-conditions: B3a-yes, with B3(b) as Form 1 or Form 2.
- **M4:** approve-with-conditions: B3(b) as Form 1 or Form 2 (the refusal stays one bit, as M4
  states).
- **M5:** approve-with-conditions: B6-B.
- **M6:** approve.
- **M7:** approve-with-conditions: B10; B17, or B26 if Chris declines C1.
- **M8:** approve-with-conditions: B15.
- **M9:** approve.
- **M10:** approve-with-conditions: B8-A.
- **M11:** approve (B7 as decided; arch-r1-9's rule is met by `=only`).
- **M12:** approve-with-conditions: B11, B18.
- **M-final:** approve-with-conditions: B2-A; B3a-yes, with B3(b) as Form 1 or Form 2; B6-B; B10;
  B17, or B26 if Chris declines C1.

## Dissent (verbatim)

None on the ballot as I expect it to resolve. One conditional dissent, if B3(a) resolves "no":

> Phase 1 would ship a probe that walks, inside X's object lock and unmetered on refusal, as many
> rows as the creator chooses to plant. Adding the bound later refuses creates that succeed
> today, so it breaks clients. Shipping it now and raising K later is additive. On that outcome my
> M3 and M-final conditions are unmet.

## Recommendations to Chris

- **C1:** Accept the cascade, so that an object owns what is anchored to it and there is one
  lifecycle. B26 is the only acceptable fallback.
- **C2:** Accept arch-r1-3(f). It closes the last anchor mutation point with the same anchor
  function. If you decline, the reown response and the audit must name the orphans.
- **C3:** Accept ra-r1-2's draft:1319-1320 amendment. F2 falsifies the current text.
- **C4:** Approve D8's text early, so that step 1a can be D8 itself, with one precedence change and
  one audit instead of two. Approve the `concepts.md:91` correction too.
- **C5:** Approve. Under B3b-1, take Security's Form 1 sentence in place of ra-r1-6(i).
- **C6:** File it as its own issue and resolve it toward the registry there, outside phase 1's diff
  (arch-5's original disposition).
- **C7:** Keep the signal a reference-host mechanism, and register it only if the draft comes to
  require it for interoperability. One operator talks to one host.
- **C8:** Confirm REOWN.
