# Engineering Expert — debate round 2

## Contested items

I checked the party map in `round2-ballot.md` §5. I am party to B2, B3(a), B3(b), B5, B6, B7(a),
B7(b) and B9(b). The two items the tally flagged for me (B27, and fact-check flag 3) come last.

### B2. The creation-predicate mechanism: concede to B2-A

**Ar's strongest point** (architect-r1:179-184): my B2-B reading assumes a single `was_created`
predicate, and no such predicate exists. In his words, "it is two".

**I checked, and he is right.** It is five local computations, not one function.
- `fresh.is_empty()` appears in `object_put` (`data.rs:1279`), the blob PUT (`data.rs:1462`), the
  bound `set` commit (`wasm_exec.rs:879`) and the atomic commit (`wasm_exec.rs:1160`).
- `secret_mount_put` uses `!fresh.contains_key("$owner")` instead (`data.rs:585`).
- Each site already passes its own local to `provenance::stamp(…, was_created)` explicitly
  (`data.rs:673`, `:1385`, `:1531`; `wasm_exec.rs:1027`, `:1247`). A per-site bool is therefore
  the house shape already.

**Why my drift objection falls.**
- In r1 I worried about a bool computed separately from the stamp (engineer-r1:202-203). A
  `creates` argument that *is* the local gating that site's `$owner` stamp is not a second source
  of truth. It is the one source, passed along.
- B2-B would need a new shared function, and every site would still call it on its own `fresh`.
  That buys nothing.
- The guard's definition and the stamp differ at only one site, `secret_mount_put`. arch-r1-2
  already handles it: the guard gets the no-stored-state definition, and the stamping defect is
  filed separately (architect-r1:345-346).

**A review note, not a condition.**
- At each site, `creates` must be the local that gates the stamp. The exception is
  `secret_mount_put`, which passes `is_empty()`.
- eng-3's cell runs on both backends: an update to an existing ownerless, populated object above a
  foreign descendant succeeds.
- B2-A meets my M1 condition "A-architect-2".

### B3(a). A bound in phase 1: hold B3a-yes

**DX's strongest point** (dx-r1:174-182) has two parts:
- A fail-closed K refuses P when P re-creates P's own deleted root above more than K of P's own
  rows. Nothing foreign was found, and on stock stackumi nobody can create the root for P (E2).
- The split predicate seq-scanned, so the board should measure first.

**Response.**
- **The planner half is settled.** Fact-check flag 1 found that `ORDER BY … USING ~<~` (form (c))
  and the bounded K-walk (form (d)) used the pattern index "in every plan mode and every case"
  (fact-check-r1:22-24). The seq-scan was form (a), which has no `ORDER BY`, and nobody proposes
  form (a) any more.
- **The cost half stands, as in r1** (engineer-r1:275-283). These are properties of the code, and
  no measurement removes them:
  - no object-count quota exists;
  - a refused create is unmetered;
  - the walk runs inside X's lock.

  Without a bound, P sets the walk's length. A loop of refused creates at X is then a free I/O
  amplifier that holds a lock.
- **"Measure first" survives inside B3a-yes.** The step-1b-i bench sets K's value per backend
  (A-engineer-r2-1). What a bench cannot decide is whether the walk ends.
- **Ar's point** (architect-r1:149-150): the bound belongs in the Store contract now, because adding
  it later changes the trait's return type on every backend.
- **DX's case is real but rare, and it is covered.**
  - arch-r1-4's Consequences sentence names it.
  - The operator log says which cause produced the refusal.
  - B9 has stackumi configure a dedicated REOWN subject, so E2's "nobody can create it" stops being
    true once stackumi follows its Downstream entry.

### B3(b). The caller-visible form at the bound: concede to B3b-1 (Form 1)

**Se's strongest point** (security-r1:174-216):
- My own SQL (eng-r1-1) reports exhaustion only when the first K rows in path order all belong to
  the creator.
- A distinct exhaustion refusal therefore tells the caller whether the first foreign path sorts
  before or after the creator's K-th row.
- An attacker plants K−1 low-sorting rows plus one movable boundary row, then bisects.
- That gives an exact, noiseless oracle on paths the caller cannot read.

**I checked this against my SQL, and it holds.**
- The outer `WHERE is_foreign OR n = $4 ORDER BY n LIMIT 1` (engineer-r1:510) returns exhaustion
  exactly when no foreign row is among the first K.
- Nothing in the setup is out of reach. There is no object-count quota, and the plants are ordinary
  creates.
- I withdraw "its own detail".

**Why Form 1 over Form 2, on cost.**
- **Form 1 costs one string.** The outer query keeps its `n = $4` branch, which now only chooses
  the operator-log line.
- **Form 2 needs an owner-keyed index on every backend,** because its decision has to be made
  without visiting other principals' rows.
  - **PG.** A new migration with an expression index on `((attrs->>'$owner'), object_path
    text_pattern_ops)` (security-r1:569-571). No index or statistics on `$owner` exist today
    (fact-check-r1:35-41).
    - *My understanding of PostgreSQL, not measured here:* an index over an expression of `attrs`
      makes every `attrs` update ineligible for HOT. Both of today's indexes are on `object_path`,
      which an update never changes. The new index would therefore tax every object write, not
      only creations.
  - **Fs.** `objects.json` is a set of paths with no owners (`store.rs:1751-1770`). Form 2 needs
    either a store-format change, which `admin_reown` must also maintain, or a walk over foreign
    rows. The walk would be unbounded again.
  - **Mem.** A new per-owner index.
  - **In total,** roughly a second step 1b-i, to improve the message in a rare case.
- **AI's condition is met exactly by Form 1.** AI requires the same code and the same next step, so
  that agents' routing does not fork (ai-r1:124-125).
- **RA's interoperability point is met by Security's draft sentence.** RA's concern is two servers
  refusing differently (restact-r1:128-131). Security's sentence (security-r1:489-491) makes the
  bound's behaviour normative. That draft text is Chris's (C5).
- **What Form 1 does not close.** It turns the noiseless oracle into H4b's timing channel.
  - A claim found after j own rows costs about j row visits, so planted rows still shift latency,
    by up to K rows' worth.
  - Security accepts this as H4b, the same class as the listing's `MAX_QUERY_SCAN`
    (security-r1:218-224).
  - I record it so that nobody reads Form 1 as closing the channel.

**A-engineer-r2-1** refines A-engineer-r1-3. It settles B3(b) with Se and the "measure first" half
of B3(a) with DX. The exact text:
> - The walk visits at most K rows, and registry definitions count toward K (A-engineer-r1-8).
> - K is a host constant. The step-1b-i bench sets its value on Mem, Fs and PG, starting at
>   10,000, and the ADR records the result. K becomes an env var only on evidence.
> - At the bound, the write is refused exactly as a found claim is: 409, `ancestor-claim`, and the
>   one detail text (B5). Nothing visible to the caller distinguishes the two.
> - The operator-log line, in A-dx-expert-r1-5's format, names the cause:
>   `ancestor-claim: refused create of 'X' by <principal> at <site>: bound reached (K=<K>, visited <n>)`.
> - The visited count goes on the write span.
> - CI asserts only deterministic quantities, on each backend:
>   - the plan shape (A-engineer-r1-1);
>   - rows visited ≤ K, on a seeded prefix of K+1 own rows.
>
>   It asserts no latency (fact-check adjacent fact 2).

### B5. The refusal detail text: concede the copy to DX (B5-C)

**The strongest opposing point.** AI's and DX's texts state the rule ("an object may not be
created above another principal's objects"), and mine leaves it out. RA and Se also say the DX
Expert owns the copy (restact-r1:159; security-r1:301).

**I concede.** The three texts differ by one clause, and the engineering cost is one string
constant either way. I take B5-C.

**The crossing with B3(b).**
- Under B3b-1, no B5 text can stand as written, because each one asserts that a foreign object
  exists (ballot B5).
- So that the board has a Form-1 text on the record, I refine my own B5-A onto B5-C's structure. I
  change only the first clause.

**A-engineer-r2-2** refines the detail text in A-engineer-r1-4. It applies only if B3b-1 passes.
It includes dx-r1-1's own variant for sec-r1-1(b) ("verb definitions … at or below"), because
sec-r1-1(b) passes. The exact text:
> cannot create 'X': the server cannot rule out objects or verb definitions owned by another
> principal at or below it, and an object may not be created above another principal's objects.
> This is not retryable. Create the object at a different path, or ask the host operator to create
> 'X'.

- "Cannot rule out" is true in both cases: the server either found such an object or stopped at K.
- If the DX Expert's round-2 paper offers a Form-1 refinement of B5-C, that text replaces mine, and
  I approve it now.
- Under any other B3(b) outcome, B5-C stands verbatim.

### B6. The token on a host with no authentication: concede to B6-B

**Se's and RA's strongest point** (security-r1:313-314; restact-r1:384-386). A token advertised
where the guard is skipped makes D5's client fallback trust a signal that means nothing.

**I concede, for an engineering reason I should have weighed in r1.**
- Under B6-A, the token and the guard use two different expressions:
  - the token: `coupled || inheritance`;
  - the guard: `auth && (coupled || inheritance)`.
- That is the same split between the advertised feature and the enforcing code that I argued
  against in B2.
- Under B6-B, one `AppState` field drives both. That is A-architect-4/5's own principle.

**B6-B also removes two observable mismatches.**
- An open host would print `ancestor-creation guard: off (no authentication configured)`
  (dx-r1:375) while its discovery document advertised the guard.
- The conformance check needs two principals (`RESTACT_TOKEN_ALICE`/`_BOB`,
  `conformance-test.sh:125`), and an open host cannot supply them. A token-gated check could never
  pass there.

**The host half is safe whatever Chris rules on the draft clause (C5).** Leaving an optional token
unadvertised is always conformant. Both conformance legs configure HS256 (`conformance-test.sh:138`,
`:143`), so ra-r1-4's `REQUIRE_FEATURES` entry still applies on the isolation leg.

### B7(a). Audit run modes: hold B7a-1 (my M11 vote does not depend on it)

**DX's and Ar's strongest point** (dx-r1:388; architect-r1:416-426). Operators should see D8's flips
while a host still serves 4a, without a maintenance step, and a background run after bind does that
passively.

**`=only` does not need the server stopped.**
- The isolation worker already opens the same data directory from a second process
  (`process_exec.rs:8-9`, `:163`).
- The PostgreSQL worker already connects without running migrations (`pg/mod.rs:118-128`).
- So a one-off `=only` run beside the live server follows an existing pattern, and route (ii)
  delivers what route (i) was for.

**What `=on` adds, all of it cost.**
- A store scan in every replica on every boot while the variable is set. On PG, N replicas means N
  scans during a rolling restart, unless RA's advisory lock is added, which is more code
  (restact-r1:261-263).
- A second lifecycle: spawn after bind, cancel on shutdown, and no exit code.
- A black-box test that has to wait on and scrape logs. That is a source of flakes on the shared
  `arc-restact` runner, where `=only` is checked by its exit code instead.

**The passive nudge already exists at no cost.** The registry-only boot line reports "N pairs
resolve differently" (dx-r1:395; engineer-r1:583-584).

**A-engineer-r2-3** refines A-engineer-r1-6. It settles B7(a) by making route (ii) cover the "while
serving" case. Add to eng-r1-6:
> `=only` opens the store as the isolation worker does: on PG it connects without migrations
> (`PgStore::connect_worker`), and on Fs it shares the data directory with a live server. It
> performs no object write. It can therefore run beside a live server, as a one-off container, Job
> or `docker run`. That lets operators see audit item 2 while 4a still serves, which is the purpose
> of A-architect-r1-9's route (i), met through route (ii).

If the board picks B7a-2 anyway, I accept it. It adds cost but no defect, and my M11 vote is a plain
approve.

### B7(b). The variable's name: hold B7b-1, weighed lightly

- **The house pattern is subsystem-first** (`docs/configuration.md`): `RESTACT_EGRESS_*`,
  `RESTACT_PG_*`, `RESTACT_QUOTA_*`, `RESTACT_OIDC_*`, `RESTACT_GUEST_LOG_*` and `RESTACT_ADMIN_*`.
  The only verb-first names are `RESTACT_DISABLE_EVENTS` and `RESTACT_DISABLE_SCHEDULES`.
- **Ar's argument** (architect-r1:197-200) is for an env switch over argv. Both names are env
  switches, so it does not choose between the two orders.
- `ANCESTRY_AUDIT` also shares its stem with the `ancestry-audit:` line prefix.
- Either name costs the same, and I put no condition on it.

### B9(b). The reorder's squat window: hold Variant B

**RA's strongest point** (restact-r1:26-31). Once the anchor exists first, the agent could create
`${anchor}/counters` before the owner's finisher runs, so the reorder would cost stackumi a new
check.

**Fact-check flag 4 settles it: the check exists today.**
- `requireOwned` (`builderSetup.ts:343-346`) is applied by the sub-anchor loop (`:353-361`). It
  refuses every present sub-anchor the owner does not own, for 7 of the 8 names.
- `checkLedgerChildren` (`:438-465`) refuses foreign budget-ledger children at probe time, and
  again before promotion (`:426-427`).
- The test fixture already seeds the reordered state (`builderSetup.test.ts:76-90`), and
  `:484-493` pins the refusal of an agent-created `counters` (fact-check-r1:273-279, :369-371).
- The three remaining gaps exist "in today's code as it stands. They do not depend on the reorder"
  (fact-check-r1:361):
  - `wakes-dropped`, which is unguarded by design;
  - the GET-then-PUT window;
  - names the finisher does not probe.

**Editorial notes, not conditions.**
- Variant B's citations should read `:343-361` and `:261-266` (fact-check-r1:365-366).
- In r1 I called confirming `wakes-dropped` "the one real cost of the reorder" (engineer-r1:115-116).
  That cost reduces to stackumi confirming something it has already recorded:
  `seed-agent-ledger.sh:115-117` describes it as deliberate self-harm with no authority gain.

### Flagged for me: B27, required or recommended

**I hold "required on the reference host". My vote line was wrong.**
- The annotation "recommended, not a condition" (engineer-r1:366, :719) carried over ai-3's
  Phase-1 framing.
- My own M6 condition, eng-r1-9, says "also requires" (engineer-r1:617-618). sec-r1-4 says the same
  (security-r1:518-519).

**Why "required" is right in my lens.**
- A recommendation has no test. A requirement has two deterministic cells.
- Forgetting the signal fails closed with the ordinary 409, and a retry that carries the signal
  succeeds.
- Without the signal, every write by the REOWN subject silently bypasses D1. That is memo C
  adjacent fact 6's case of the steward's everyday account.
- It costs one `&&` at the edge.

It is not a draft requirement. Its name and its registration are Chris's (C7).

**A-engineer-r2-4** refines A-engineer-r1-9's test cells and removes the contradiction. Replace
"one conformance check runs on the existing `conf-operator`" with:
> The conformance check on `conf-operator` asserts only the MUST NOT side: a delegated, sub-scoped
> or verb-frame operator write is refused. It checks nothing more, because the signal is not a
> draft requirement. Two cells live in `object-binding-test.sh`, on both backends:
> - the positive cell: a direct operator create that carries the signal is admitted and logs
>   `exempt create`;
> - the refusal cell: the same create without the signal is refused.

### Flagged for me: fact-check flag 3, my flow-6 sentence

**I retract it.** "Today the squatter cannot deny the name" (engineer-r1:139) is false.
- Under stackumi's configuration, any authenticated principal can create `ws/<name>` outright with
  a `$policy` and then own it (`data.rs:2444-2453`; ADR-0085:177-179; fact-check-r1:485-494).
- That configuration is `RESTACT_GOVERNED_CREATION` defaulting to 1, with `ws` unmarked.

**The corrected sentence:** "A squatter can already deny `ws/<name>` today by creating it (H2).
Planting `ws/<name>/x` does not deny the name today; under D1 it does. That is a second route to a
denial H2 already allows, not a new capability."

This is why I vote Variant B on B9(a). The flow-6 remedy in my amendment eng-r1-7 is unchanged:
govern `ws`, or use server-unique ids.

## Ballot

- **B1:** B1-B if B4-B passes; B1-A with Se's "on a direct request" modifier if B4-A passes.
  (I am not party.)
  - B1-B carries verbatim the first clause of arch-1, which I voted for (positions/architect.md:291-293).
    It is the per-object test oracle that audit item 1 checks.
  - B1-A's first sentence, "fixed when the object is created", contradicts its own third sentence.
  - B1-A's authority framing exists to survive the admission (architect-r1:207-211), so it is the
    right text only under B4-A.
- **B2:** B2-A (conceded).
- **B3(a):** B3a-yes.
- **B3(b):** B3b-1.
- **B4:** B4-B, weighed lightly.
  - sec-r1-7(a) ties the admission to D8-primary precedence, which may not ship before step 4b.
    Adopting it now couples step 1b-ii to the approval of D8's text.
  - Adding it later is additive at arch-3's admission function (ra-r1-10(iv)). That function
    already receives `Foreign` and `BoundReached` (arch-r1-4), so a later addition changes neither
    the Store contract nor the wire.
- **B5:** B5-C. If B3b-1 passes, A-engineer-r2-2's Form-1 text, or DX's own Form-1 refinement of
  B5-C if DX offers one.
- **B6:** B6-B (conceded).
- **B7(a):** B7a-1.
- **B7(b):** B7b-1.
- **B8:** B8-A.
- **B9-text:** approve. **B9(a):** Variant B. **B9(b):** Variant B.
- **B10:** approve. (f) adds one selection predicate in `admin_reown`; it is Chris's (C2).
- **B11:** approve, with both consent positions recorded in the M12 issue (tally §6).
- **B12:** approve.
- **B13:** approve.
- **B14:** approve.
- **B15:** approve. Note: the reload cell should also run on the PG lib leg, named `pg_a_…` so that
  `ci.yml:498` picks it up. PG sorts `deployments` under the database collation (fact-check adjacent
  fact 5).
- **B16:** approve.
- **B17:** approve.
- **B18:** approve.
- **B19:** approve.
- **B20:** approve.
- **B21:** approve. It is a one-time canary, not a restact CI leg on `arc-restact`.
- **B22:** approve.
- **B23:** approve. It applies only if B4-A passes.
- **B24:** approve.
- **B25:** approve.
- **B26:** approve. It applies only if Chris declines C1. It is an in-memory registry lookup on
  DELETE alone, with no dispatch cost.
- **B27:** approve. The signal is required on the reference host (see above, A-engineer-r2-4).
- **B28:** approve the tally's reading (it reduces to sec-r1-1). This is AI's to confirm.
- **B29:** I replace my abstention on ra-6 with **approve** on ra-r1-2. The abstention was about the
  admission clause, which ra-r1-2 no longer contains. Not probing host-internal restore, reset and
  replication writes is right on cost grounds (the ADR-0085 D3 precedent).

## Final motion votes

- **M1:** approve-with-conditions: B9-text (with B9(b) Variant B), B13.
- **M2:** approve.
- **M3:** approve-with-conditions: B3a-yes; B3b-1 or B3b-2.
  - B3b-2 would roughly double step 1b-i (see B3(b)).
  - Not a ballot item, but settled by fact-check flag 1: D3's PG SQL must be eng-r1-1's
    `ORDER BY object_path USING ~<~` form. arch-r1-5's plain `ORDER BY` walks the whole primary key
    (fact-check rows (b) and (d2)), and its `$4` is absent from its SQL.
- **M4:** approve-with-conditions: B5 resolves to one text that meets B3(b)'s outcome.
- **M5:** approve.
- **M6:** approve-with-conditions: B27.
- **M7:** approve-with-conditions: B13; B26 if Chris declines C1.
- **M8:** approve.
- **M9:** approve.
- **M10:** approve.
- **M11:** approve.
- **M12:** approve.
- **M-final:** approve-with-conditions: B3a-yes; B3b-1 or B3b-2; B5 (one text that meets B3(b));
  B9-text; B13; B27.

## Dissent (verbatim)

Conditional: void if B3 lands on B3a-yes with B3b-1 or B3b-2 and D3 takes eng-r1-1's SQL. An
unbounded probe is a free amplifier: no object-count quota, refused creates unmetered, X's lock held.
A distinct refusal at the bound over a mixed walk is the noiseless path oracle Security showed on my
own SQL. And D3 must order `USING ~<~`: fact-check flag 1 measured plain `ORDER BY object_path`
walking the whole primary key, even for an empty prefix.

## Recommendations to Chris

- **C1:** Approve the cascade (ra-r1-7). It closes the orphan class where it arises, in about 30
  lines, as step 1c. If you decline, B26's refusal is cheap.
- **C2:** Approve (f). It is one more selection predicate in `admin_reown`
  (`concrete_ancestor(route) == path`), and it saves the operator a second reown call.
- **C3:** Approve ra-r1-2's amendment to draft:1319-1320. F2 makes the current text false.
- **C4:** Approve D8's text before step 1a is scheduled. Step 1a is then D8 itself, and operators
  see one precedence change instead of two (eng-r1-5).
- **C5:** Take Security's Form-1 sentence in place of ra-r1-6(i) (B3b-1), and B6-B's "on a server
  with authentication configured".
- **C6:** File X4 as its own issue and resolve it toward the registry there. The change is one line
  in discovery, but it changes what `implicit` hosts advertise, so it should not ride inside the
  ADR-0118 PR.
- **C7:** No engineering preference on the name. The edge reads it once, and `object-binding-test.sh`
  pins it.
- **C8:** Confirm REOWN `sub:`-only. Conformance already sets `sub:conf-operator`
  (`conformance-test.sh:138`).
