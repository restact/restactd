# Developer Experience Expert — debate round 2

Member slug `dx-expert`. Inputs: `round2-brief.md`, `round2-ballot.md`, `r1-tally.md`,
`fact-check-r1.md` (settled; I argue from it), `downstream-merged.md`, and the round-1 papers of the
members I contest with, read at the cited lines. Code facts are from this worktree at `c5aca4e`.

My party items, as the ballot's party map gives them: B3(a), B3(b), B5, B7(a), B7(b), B9(b). Checked.

**In short.**
- I concede B3(a): a bound in phase 1. I withdraw A-dx-expert-r1-6.
- I concede B3b-3: a distinct refusal at the bound is an oracle. I vote Form 1.
- I concede B7(a): `=only` alone.
- I hold B7(b) (`RESTACT_ANCESTRY_AUDIT`) and B9(b) (Variant B).
- For B5 I give one text that is true for both a claim and the bound, A-dx-expert-r2-1. Form 1
  needs such a text before it can be built, and the copy is mine to write.

## Contested items

### B3(a). A walk bound in phase 1: concede (B3a-yes)

**The opposing case at its strongest.** Security's objection to A-dx-expert-r1-6 (security-r1:698)
and the Engineer's concession (engineer-r1:273-293) make the same argument. Restact has no
object-count quota. A refused create is unmetered, and the walk runs inside X's lock. So a writer
can plant as many rows under an absent X as it likes, then repeat `PUT /v1/X`. Every refusal
re-walks all of those rows while X stays locked.

**Checked against the documents.**
- **No quota counts objects.** The quotas cover fuel, calls, the accounting window, storage and
  egress (`docs/configuration.md:159-162`, `:228-230`). `RESTACT_QUOTA_STORAGE_BYTES` covers binary
  object values only (`:162`).
- **The bounded statement adds no plan risk.** In fact-check flag 1's (d) rows, the K-walk used the
  pattern index in every plan mode and every case, and never visited more than K rows
  (`fact-check-r1.md:112-117`). The unbounded `LIMIT 1` form seq-scanned the whole table under
  custom plans (`:94-95`).
- **What I asked for survives inside the bound.** K is "validated by A-engineer-9's bench", and the
  visited count goes on the write span (security-r1:481-483; engineer-r1:537-542). The bench now
  sets K. It no longer decides whether a bound exists.

**My round-1 harm case, re-checked.** I had argued that P, re-creating its own deleted root above
more than K of its own rows, is refused and has nobody to turn to on stock stackumi
(dx-r1:174-176). Two things changed:
- The merged Downstream has stackumi configure `RESTACT_ADMIN_REOWN` with a dedicated subject for
  flows 3 and 4 (`downstream-merged.md:71-74`), so an operator exists after the bump.
- Under Form 1 the bound becomes a rule a writer can predict (B3(b) below).

The case is also rare: it needs 10,000 of P's own rows under one absent X.

**From my own lens.** An unbounded walk under X's lock is also a legibility failure. Another writer
to X sees a stall with no cause in any response or log line. A fixed K with a log line is the
better experience on day thirty.

**Verdict: concede.** I vote B3a-yes and withdraw A-dx-expert-r1-6. Its two other terms are already
carried elsewhere:
- K is a host constant, promoted to an env var only on evidence (engineer-r1:286-287, :543);
- exhaustion writes the operator-log line naming the bound (security-r1:483-484).

### B3(b). What the caller sees at the bound: concede B3b-3, vote B3b-1

**The opposing case at its strongest.** Security (security-r1:174-227): any refusal at the bound
that reads differently from a claim is an exact, noiseless oracle on other principals' paths.

**I checked the mechanism, and it holds.**
- eng-r1-1's statement numbers the first K rows under `X/` in path order, all owners together. It
  returns the first foreign row, or else the K-th row (engineer-r1:41-47).
- Suppose the attacker plants K−1 own rows that sort first, plus one boundary row b. The K-th row
  is then whichever of b and the first foreign path f1 sorts lower.
- A distinct exhaustion refusal therefore answers "does f1 sort after b?", and moving b bisects f1.

Every B3b-3 variant leaks this, my own included. RA's changes the code, the Engineer's and mine
change the detail, and AI's changes the first sentence.

**Form 1 is predictable as well as safe.** If the two refusals are the same, the outcome depends on
only two facts: whether a foreign row exists, and whether P owns K or more rows below X.
- Fewer than K rows and none foreign: admitted.
- A foreign row among the first K: a claim.
- The first K rows all P's own: the bound.

Since the two refusals look the same:
- the create is refused if, and only if, a foreign object or definition exists at or below X, or P
  owns K or more objects and verb definitions there. Definitions count because the registry walk
  counts toward K (eng-r1-8, engineer-r1:602-604);
- sort order plays no part;
- P knows its own count, so P learns nothing beyond D1's existence bit, which every form gives.

That gives the honest writer a rule we can publish: "If you own 10,000 or more objects or verb
definitions at or below X, creating X is always refused; the operator creates it." This is
arch-r1-4's Consequences sentence (architect-r1:379-380) in a form a reader can test.
A-dx-expert-r2-3 puts it in the runbook.

**Form 1 against Form 2, from my lens.**
- *For Form 2.* The writer at the bound gets an exact message, and the claim copy can assert
  existence outright.
- *Against Form 2.*
  - It needs an expression index on `attrs->>'$owner'` (security-r1:492-494, :569-571). That is a
    migration on the busiest table of every PostgreSQL deployment, plus a second index write on
    every object write.
  - It needs a second refusal that agents must route, and its code is itself contested. AI requires
    `ancestor-claim` (ai-r1:124-125). RA forbids it (restact-r1:381-383).
  - The precise message serves a writer who is rare by construction.
- *For Form 1.*
  - No new code, index, header or env var.
  - One refusal with one next step, which is what AI asked for (ai-r1:124-125).
  - The AI/RA code fork disappears.
- *Against Form 1.* The single text must hedge, so the common case (a real claim) reads weaker.
  A-dx-expert-r2-1 below is my answer:
  - the hedge is one word, "might";
  - the rule clause carries the certainty;
  - the operator log names the cause (security-r1:210; A-dx-expert-r2-2).

**RA's strongest point** (restact-r1:128-131): two servers would "refuse differently with no way to
tell why". Under Form 1, Security's draft sentence answers that in the standard itself: "A server
MAY bound the work it spends on this check. A creating write whose check reaches the bound is
refused as if such an object existed, and the refusal MUST NOT reveal which of the two occurred"
(security-r1:489-491). The client's next step is the same either way, and this host documents K.
Servers then differ only on which writers with K or more own rows get refused, and the runbook rule
covers exactly that writer.

**Verdict.** I concede B3b-3 and vote B3b-1. B3b-2 is acceptable to me if the Engineer prices its
index as worth paying, so my M3 condition accepts either form.

### B5. The detail text: my own, refined to a Form 1 text (A-dx-expert-r2-1)

The ballot notes that under Form 1 all three texts fail, because each asserts that a foreign object
exists (round2-ballot B5). Security and RA give the copy to me (security-r1:301-302;
restact-r1:159). The contest dissolves only if one text is true in both cases.

**The Engineer's strongest point (B5-A).** It is the shortest text: one cause, one action
(engineer-r1:553-555).
- *Answer.* Under Form 1 the cause clause has to hedge, and a hedge alone teaches nothing.
- The rule clause carries the certainty, and it is what lets a developer predict the next refusal.
- It is also what a human reads: stackumi's rail will show "couldn't finish joining: <detail>"
  (`downstream-merged.md:65-66`).
- I take the Engineer's "This is not retryable:" colon form.

**The AI Expert's strongest point (B5-B).** It tells a client when a retry would work: "the same
request is refused until those objects are removed" (ai-r1:410-413).
- *Answer.* Under Form 1 that clause asserts existence.
- At the bound it is also false: there may be no foreign objects to remove.
- It points the caller at an act they cannot take, because the objects belong to someone else.
- I keep its rule clause and its "same request" idea, in the wording of the draft SHOULD in B16
  (ra-r1-6(h), restact-r1:380).

**A-dx-expert-r2-1 (refines A-dx-expert-r1-1; B5).** The detail of every `ancestor-claim` refusal is
exactly the text below. It is the same for every site, every caller and both causes (a found claim,
or the B3 bound). X is escaped per ADR-0100 ruling 9:

> cannot create 'X': objects or verb definitions at or below it might belong to another principal,
> and an object cannot be created above anything another principal owns. This is not retryable:
> resubmitting the request unchanged will not succeed. Create the object at a different path, or
> ask the host operator to create 'X'.

- It never names a descendant, a definition or an owner. Those go to the operator log
  (A-dx-expert-r2-2).
- At the verb tier it is the `invocation-error` message, as in ai-r1-2.
- One text serves every binding mode. Where definitions are not probed (inheritance on, binding not
  coupled), "might" keeps it true.
- "Might", not "may": "another principal may own" can be read as permission.
- "Above", not "over": "created over" can be read as "overwrite".
- If B4-A passes, the last sentence becomes "…or ask the owner of the enclosing object or the host
  operator to create 'X'." I vote B4-B.
- Kept from dx-r1-1: the strict `object-binding` detail (`management.rs:385`) adds that creating the
  object may itself be refused with `ancestor-claim`.
- If B3b-2 wins instead, this stays the claim text, and the bound gets eng-r1-3's distinct text
  (engineer-r1:539-540), which I accept under Form 2.

The text meets every constraint:
- it is true when a claim is found, and true at the bound, where P's own K rows exist below X;
- it asserts no foreign existence;
- it carries B16's sentence word for word;
- it gives two next steps;
- it leaks no oracle.

### B20, supporting B3(b): the operator log at the bound (A-dx-expert-r2-2)

Form 1 is livable only because the operator log says which cause it was (security-r1:210), and
sec-r1-3(c) requires a log line at the bound (security-r1:483-484). dx-r1-5 fixes the line's format
but has no form for the bound.

**A-dx-expert-r2-2 (refines A-dx-expert-r1-5; B20).** Add a third refusal form to dx-r1-5
(dx-r1:428-433):

`ancestor-claim: refused create of 'X' by <sub> at <site>: check limit reached (<K> own objects and definitions visited, none foreign)`

- The two claim forms stay as written: `first foreign object '<path>' owned by <owner>`, and the
  definition kind.
- An ownerless row logs its owner as `(none)`.
- The test that pins the claim and exempt lines also pins this one.
- All three lines go to the operator log only. They never reach a response, a guest-visible error
  or a span attribute (security-r1:303-304).

### B7(a). Run modes: concede (B7a-1)

**The Engineer's strongest point** (engineer-r1:413-427).
- restactd has no argv.
- Its one mode switch, `RESTACT_WORKER`, returns before `serve()`.
- An audit-and-exit mode can be tested black-box, by exit code and stdout. A background run needs
  log-scraping on a live host and has no consumer.
- The norm in E9 is a one-shot.

**My round-1 case was weak.** I called `=on` "acceptable" and the one-shot "the documented upgrade
step" (dx-r1:298-299). Every value has to justify itself, and `=on` does not:
- **On a single node** the host is already down during an upgrade, so
  `docker run --rm … RESTACT_ANCESTRY_AUDIT=only` costs no extra downtime.
- **On PostgreSQL** the audit runs as a one-off Job (engineer-r1:423-424).
- **The registry-only boot line** already prompts the operator on every boot, with no store scan
  (dx-r1:394-395).
- **`=on` serves traffic while the audit runs.** 4b's precedence would serve requests before the
  audit finishes, and arch-r1-9's rule exists to prevent exactly that (architect-r1:418).

arch-r1-9 passes on its route (ii) alone (round2-ballot B7).

**Verdict: concede.** I drop `=on` from A-dx-expert-r1-3; see A-dx-expert-r2-3.

### B7(b). The name: hold (B7b-1, `RESTACT_ANCESTRY_AUDIT`)

**The Architect's strongest point.** `RESTACT_AUDIT_ANCESTRY` is the ADR's own name
(`0118-ancestor-claims-and-verb-shadowing.md:213`) and Security's (positions/security-expert.md:389),
so keeping it avoids churn.

**Answer.**
- **Renaming costs nothing yet.** No release carries the name, and no deployment sets it.
- **The Architect argues the shape, not the order.** His case is for an env switch over a CLI
  (architect-r1:197-200). Nothing in it bears on the word order.
- **The order should follow the lines the variable prints.**
  - The host already prints three `<subject>-audit:` prefixes: `egress-audit:`
    (`host/src/egress.rs:1752`), and `llm-audit:` and `secrets-audit:`
    (`docs/configuration.md:192`).
  - Both texts that define this audit's output use `ancestry-audit:` (engineer-r1:573;
    dx-r1:389).
  - An operator who sees an `ancestry-audit:` line and searches the docs for "ancestry audit" finds
    `RESTACT_ANCESTRY_AUDIT`.
  - `RESTACT_AUDIT_ANCESTRY` reads in the opposite order to its own lines. It would also be the
    first `RESTACT_AUDIT_*` variable in `docs/configuration.md`.
- **It also matches the noun-phrase family:** `RESTACT_POLICY_INHERITANCE`,
  `RESTACT_OBJECT_BINDING`, `RESTACT_LIFECYCLE_HOOKS`, `RESTACT_ACCESS_LOG`.

**Hold.** This is minor. If B7b-2 wins, A-dx-expert-r2-3 takes that name unchanged, and I do not
object.

**A-dx-expert-r2-3 (refines A-dx-expert-r1-3; B7).** The exact changes to dx-r1-3
(dx-r1:381-403):
- **Values.** Replace the `=on (optional)` bullet with: "**One value.** `only` is the only value.
  Any other non-empty value refuses to start, with
  `error: RESTACT_ANCESTRY_AUDIT='<v>' is not recognized (expected 'only'); unset it to serve`,
  exit 1. A mistyped audit Job must fail, not start serving and never exit." The ADR's D11 text
  says `=1` (`0118:213`), so operators will try it.
- **Runbook.** Add to the runbook's list: "**The check limit.** A writer who owns 10,000 or more
  objects or verb definitions at or below an absent X is always refused at X, whatever else is
  there. The refusal reads the same as a claim; the operator log line says `check limit reached`.
  The remedy is the same: the operator creates X, then reowns X (not `subtree`) to the writer."
- **Name.** It follows B7(b).
- **Unchanged.** The rest of dx-r1-3 stands:
  - exit codes 0/3/1;
  - the `ancestry-audit:` line format and the `done` line;
  - the registry-only boot line;
  - one node, or one Job, on PostgreSQL;
  - the rest of the runbook.

### B9(b). The reorder's squat window: hold (Variant B)

**RA's strongest point** (restact-r1:26-31). The owner-first order looks deliberate: the owner
claims the ledger slots before the agent can. With the anchor created first, the agent gets a
window to plant its own `${anchor}/counters`, so stackumi would need a new check.

**Settled by fact-check flag 4** (`fact-check-r1.md:273-373`). The checks RA asks for already exist,
and they already run in the reordered state:
- **The reordered state is the tests' default** (`builderSetup.test.ts:76-90`).
- **`requireOwned`** (`builderSetup.ts:343-346`, applied at `:353-361`) refuses a pre-planted
  sub-anchor owned by anyone else, for 7 of the 8 names.
- **`checkLedgerChildren`** (`:438-465`) refuses a foreign budget-ledger child, and runs again
  before promotion (`:426-427`).
- **Tests pin both** (`:484-500`).

**My own correction.** My round-1 citation of `createGuarded` (dx-r1:40-41) holds only for a plant
made before its GET (`fact-check-r1.md:367-368`). Three gaps remain, and each exists today in
either order:
- **`wakes-dropped`.** It is unmarked on purpose (`seed-agent-ledger.sh:115-117`).
- **The GET/PUT window.** Something can be planted between `createGuarded`'s GET and its PUT. The
  data plane has no create-if-absent precondition (`data.rs:2551-2563`; fact-check adjacent
  fact 6).
- **Unprobed names.** Nothing checks names outside the eight.

**Hold Variant B.** The reorder needs no new check. I ask the facilitator to apply flag 4's settled
citations to Variant B. These are corrections from the settled record, not an amendment:
- `:343-346`/`:353-361` in place of `:343-377`;
- `createGuarded` at `:261-266`, "for a plant made before its GET";
- the three gaps go into the stackumi issue as existing items, for stackumi to decide.

### On-record items (B1, B4, B29)

- **B1 (I voted for arch-1).** Tally note (a) asks the four of us about arch-r1-1's own heading.
  - **"Ancestor authority is fixed at birth."** (architect-r1:329) has the defect I objected to in
    ra-5 (dx-r1:124-126). Read alone, it says the set never changes, and two sentences later the
    text names who changes it. Headings get quoted without their bodies, in docs, in the ADR index
    and in plugin cheat-sheets.
  - **My vote.** B1-A, with both listed modifiers. Mine, made concrete: the bold lead is the
    plain-language rule, not "Ancestor authority is fixed at birth.":
    "**No object may be created above an existing object owned by another principal, except by an
    operator act on a direct request.**" That is ra-5's first clause (dx-r1:122-123) with
    Security's qualifier (security-r1:235). The rest of arch-r1-1 stands.
  - **Not B1-B.** Its "therefore changes … only by its own owner's act" drops the operator act that
    its own first clause allows (restact-r1:323-325).
- **B4 (I approved ra-6, weighed lightly).** I move to B4-B.
  - Its author withdrew it (restact-r1:66-68).
  - It rescues none of stackumi's six flows (restact-r1:60-64).
  - Its safety needs D8-first precedence (sec-r1-7, security-r1:547-556), and D8's draft text still
    waits on Chris (C4). So the admission would change behaviour again when 4b lands: a second rule
    change to teach, for a rare flow (re-creating under a parent you own).
  - The M12 issue is its right home, as an owner granting `create` to itself (ra-r1-10(iii)).
- **B29.** I confirm my earlier ra-6 vote as a vote for ra-r1-2, on ra-r1-2's own text:
  - its F5 Consequences sentence is my dx-7's content;
  - "host-internal writes are not probed" follows ADR-0085 D3;
  - the draft:1319-1320 fix corrects a sentence readers would otherwise predict wrongly from.

  My lean toward the admission now sits on B4, where I vote B4-B.

## Ballot

- **B1:** B1-A, with Se's "on a direct request" qualifier and my plain-language lead in place of the
  "fixed at birth" heading (above).
- **B2:** B2-A, weighed lightly. There is no single `was_created` today. `secret_mount_put` sets it
  as `!fresh.contains_key("$owner")` (`data.rs:585`), and `object_put` as `fresh.is_empty()`
  (`:1279`). Read literally, B2-B would probe an update to an existing ownerless secrets slot as a
  creation. That breaks the clause both options share: such an update is never refused.
- **B3(a):** B3a-yes (conceded).
- **B3(b):** B3b-1. B3b-2 is acceptable; B3b-3 is the oracle (conceded).
- **B4:** B4-B.
- **B5:** B5-C, as refined by A-dx-expert-r2-1.
- **B6:** B6-B. Discovery should agree with the boot posture line, "ancestor-creation guard: off (no
  authentication configured)" (dx-r1:375). A token advertised where the guard is skipped tells a
  client or conformance runner to expect a refusal it can never see.
- **B7(a):** B7a-1 (conceded).
- **B7(b):** B7b-1.
- **B8:** B8-A, weighed lightly (I abstained on arch-12; D10 is its own ADR).
- **B9-text:** approve.
- **B9(a):** Variant B. Flag 3 is settled: `ws/<name>` can already be taken outright.
- **B9(b):** Variant B, with flag 4's citations applied (above).
- **B10:** approve. An object's anchored definitions follow its ownership: one rule. If Chris
  declines C2, the `dryRun` listing and the `subtree: true` remedy have to ship.
- **B11:** approve. The M12 issue records both consent models, as tally §6 proposes.
- **B12:** approve.
- **B13:** approve.
- **B14:** approve.
- **B15:** approve.
- **B16:** approve. A-dx-expert-r2-1 carries it word for word.
- **B17:** approve.
- **B18:** approve.
- **B19:** approve.
- **B20:** approve, as refined by A-dx-expert-r2-2.
- **B21:** approve.
- **B22:** approve.
- **B23:** approve (it applies only if B4-A).
- **B24:** approve.
- **B25:** approve.
- **B26:** approve, as the fallback only. Its 409 detail must say what blocks the delete and who can
  remove it, without naming the other principal.
- **B27:** approve. In round 1 I called the signal a recommendation. Required is better. Without
  it, an operator's everyday account is exempt on every direct request, which produces a "works for
  the operator" bug that nobody can reproduce from a test account. The signal costs one header,
  and the bridge never forwards it.
- **B28:** approve (no objection; AI's condition reduces to sec-r1-1).
- **B29:** confirm (above).

## Final motion votes

- **M1:** approve-with-conditions: B9-text with B19.
- **M2:** approve (weighed lightly beyond the auto-create rollback, eng-8, which passes).
- **M3:** approve-with-conditions: B3a-yes; B3b-1 or B3b-2.
  - A settled fact for whoever merges the SQL, not a condition: fact-check flag 1 shows that
    arch-r1-5's plain `ORDER BY object_path` walks the whole primary key (`fact-check-r1.md:100-105`,
    :259-266). The merged probe has to be eng-r1-1's `ORDER BY … USING ~<~` form.
- **M4:** approve-with-conditions:
  - B5 settled on a text that meets the B3(b) outcome: A-dx-expert-r2-1 under B3b-1;
  - B20 as refined by A-dx-expert-r2-2.
- **M5:** approve. I prefer B6-B, but it is not a condition.
- **M6:** approve.
- **M7:** approve-with-conditions: B17, or B26 if Chris declines C1.
- **M8:** approve.
- **M9:** approve.
- **M10:** approve (weighed lightly).
- **M11:** approve-with-conditions: A-dx-expert-r2-3, with its name following B7(b).
- **M12:** approve.
- **M-final:** approve-with-conditions:
  - B3a-yes, with B3b-1 or B3b-2;
  - B5 and B20, as in M4;
  - B9-text with B19;
  - B21;
  - B17, or B26 per C1.

## Dissent (verbatim)

None.

## Recommendations to Chris

- **C1.** Approve the cascade (B17). It gives one rule a developer can predict: deleting an object
  removes what is bound to it. If you decline, B26's refusal must say what blocks the delete.
- **C2.** Approve arch-r1-3(f). It is the same rule, that definitions follow ownership. If you
  decline, the reown response and `dryRun` must list the anchored definitions and say
  `subtree: true`.
- **C3.** Approve ra-r1-2's correction. The current sentence is false under F2, and readers predict
  host behaviour from it.
- **C4.** Approve D8's draft text in time for 4a and 4b to ship in one release, so operators meet
  one precedence change and one audit instead of two (dx-r1:259-264). Correct `concepts.md:91`.
- **C5.** For ra-r1-6(i), take Security's Form 1 sentence (security-r1:489-491) if B3b-1 passes. For
  (j), take B6-B.
- **C6.** File X4 as an issue and resolve it toward the registry there; that satisfies both camps.
- **C7.** Whatever the signal is called, document it beside `RESTACT_ADMIN_REOWN`. When a REOWN
  subject is refused without it, the operator-log line should say so. Otherwise the operator who
  forgot the header is told to "ask the host operator".
- **C8.** Confirm REOWN `sub:`-only (dx-r1:228-233).
