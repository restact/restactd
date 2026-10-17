# Security Expert — position (Phase 1)

## Verdict summary

ADR-0118 picks the right control. It is a structural, creation-time guard at one seam, with no kill
switch and no dispatch-time consent, and it is far better than documentation or a boot warning.
The invariant itself is sound. As written, though, the guard fails open in three ways I verified:
1. The PostgreSQL probe it specifies finds nothing on a default-collation database, so the
   guard is a no-op on PG.
2. Pattern definitions outlive the object that justified them, so D1's premise ("each consumer
   needs the prefix to exist") is false.
3. The operator exemption is keyed to a matcher that accepts `public`/`role:` and is computed
   from a `Principal` that does not carry delegation.

All three are fixable inside this ADR. I vote approve-with-conditions on M-final, with three
blocking amendments (A-1, A-2, A-5) and smaller conditions on most motions. I object to nothing.

## Proponent case

The ADR closes #292's whole class at creation instead of at each consumer.
- **One seam covers every consumer.** Accessors, inherited verbs, hooks, declared properties and
  anchors all read ancestor authority. This guard is one predicate placed beside the existing
  `$owner`-stamping "this write creates" decision (`wasm_exec/data.rs:1372-1378`). A per-consumer
  dispatch check would be several predicates, one per consumer.
- **Enforcement is structural, not procedural.** "Seed your roots" is recorded as an operator
  obligation in four places: ADR-0079 residual 2 (`0079:92-98`), ADR-0062 (`0062:115-118`),
  ADR-0113 D7 and `docs/configuration.md` "Who may define a verb where". The host enforces none of
  them. D1 turns that obligation into a refusal.
- **Every refusal and switch fails closed.**
  - The guard has no kill switch (D7). Re-opening #292 is therefore not a one-line environment
    change.
  - The exemption is limited to direct requests (D1). Uploaded code the operator runs never
    inherits it.
  - Ownerless descendants count as foreign.
  - At a verb-tier site, a refusal discards the whole ADR-0046 write set.
- **The ADR rejects the tempting shortcut (a').** "P owns an ancestor, so skip the scan" would let
  P out-rank Q's deeper definitions under D8. Dropping it is correct.
- **The oracle (D4) is acceptable.**
  - The guard probes `X/` on a whole-segment boundary, so it cannot be used to search partial ids.
  - A negative answer has a visible side effect: it creates X, owned by the prober.
  - The bit it reveals is "a hidden subtree exists under an absent X". That is weaker than the
    201/403 existence oracle a data-plane PUT already gives.
- **D8 helps security.** Under literal counting, a shallower owner (`ws`) can out-rank a deeper
  owner's `ws/1/{id}/{id}` with `ws/{id}/pages/c1`. That is a precedence-hijack primitive.
  Comparing literals left to right removes it. It also removes registry-order nondeterminism.
  - The registry's "no tie" comment is false (`registry.rs:588`).
  - `most_specific` breaks ties with `max_by_key`, which returns the last maximum
    (`registry.rs:611`).
  - `deployments()` returns its list sorted by route (`store.rs:1558`, `store.rs:2168`), while
    a live process keeps deploy order.

  I confirmed the mechanism by reading the code; I did not reproduce the tie live.
- **The token design is right for clients.** A REQUIRED companion token (the ADR-0110 precedent)
  lets a client tell a claimable server from a guarded one.

## Adversarial case

The guard is only as strong as its predicate, its probe and its exemption, and each one has a hole.

1. **The PG probe as specified fails open on the default image** (F1). I measured this. The
   ADR's rationale, "never LIKE, so `%`/`_` cannot widen it", has the risk backwards: the
   escaped-LIKE helper already exists, and the byte-range comparison is the part that breaks.
2. **The guard's premise is false: definitions outlive their prefix** (F2). I reproduced this on
   the current host.
   - bob owns `zz`, deploys `zz/{id}:get` and deletes `zz`.
   - A legitimate seeder then creates `zz`.
   - alice creates `zz/1`, and alice's GET of her own object runs bob's code.
   - The new owner of `zz` cannot delete bob's verb (403).

   The D1 guard never fires anywhere in that sequence. The same orphan state comes from a failed
   auto-create materialization (#371). D6 then rejects the dispatch-time check that would have
   caught it.
3. **The exemption is wider than the ADR thinks** (F3).
   - `is_operator` never sees delegation (#285).
   - `RESTACT_ADMIN_RESET` accepts `public`, `role:` and `claim:`.
   - Hooks and budget births run as a synthesized `registrant_principal`. A matcher evaluated
     against that synthesized principal would admit them.
4. **The new probe is an amplification and timing surface** (F4), and nothing says it must fail
   closed when the store errors (F5).
5. **The ADR misstates or omits several details.**
   - The guard's position among the existing refusals is not what D2 claims (F6).
   - Planting needs no authentication on an authenticated host (F7).
   - The visitor-side mitigation in D9 and in the draft names a token type that cannot invoke
     verbs (F8).
6. **Phase 2 sealing would turn every hole above into a claim nobody can override** (F10).

## Findings

**F1 (High; fail-open, verified). The PostgreSQL byte-range probe matches nothing under the
database's default collation.**
- **The query.** D3 specifies
  `object_path >= $1 AND object_path < $2` over `['X/','X0')`
  (`0118-ancestor-claims-and-verb-shadowing.md:113-116`).
- **The column.** `object_path` is `text PRIMARY KEY` with the default collation
  (`host/src/pg/migrations/0001_init.sql`). The `text_pattern_ops` index's own comment says that
  default is non-C (`0003_query_indexes.sql`).
- **The order.** Under libc `en_US`, `/` is ignored at the primary level. A local `strcoll` test
  (glibc 2.41, en_US.UTF-8) sorted the paths as
  `ws, ws/, ws/0, ws0, ws/1, ws1, wsa, ws/alice`.
- **Measured on PG.** I ran `postgres:16`, the image CI uses (`.github/workflows/ci.yml:450`,
  `scripts/postgres-test.sh:76`), with `datcollate=en_US.utf8`, provider `c`. I seeded `ws/1`,
  `ws/alice` and `ws/0x` (all owned by alice) plus `ws0` and `ws1` (owned by carol).

  | Probe, run as bob creating `ws` | Rows found |
  |---|---|
  | ADR's range predicate | **nothing** |
  | Escaped `LIKE 'ws/%'` | `ws/0x`, `ws/1`, `ws/alice` |
  | `COLLATE "C"` range | `ws/0x`, `ws/1`, `ws/alice` |

- **The index does not help.** `text_pattern_ops` serves `LIKE` prefixes and the `~>=~`/`~<~`
  operators, not plain `>=`/`<`. The range would not use it either.
- **Prize.** The guard is a silent no-op on every PG deployment with a non-C database collation,
  and #292 stays open there.
- **The fix exists in the repo.** `like_prefix` in `host/src/pg/store.rs` already escapes `\`, `%`
  and `_` for exactly this query shape (`object_path LIKE $1`). The ADR's "never `LIKE`" is the
  opposite of the safe choice.
- **Detection.** The planned PG probe tests would catch this only if their fixtures run on the
  default-collation image. CI's image is that, so A-2 makes the requirement explicit.

**F2 (High; verified live). Orphan pattern definitions survive their anchor, and the guard never
sees them.**
- **The cascade is exact-path only.** Under a coupled mode, `DELETE /v1/X` cascades only to
  verbs bound exactly at X:
  - `registry.rs:390-398` (`verbs_on_exact_path`), used at `wasm_exec/data.rs:433`;
  - the registry test at `registry.rs:826` asserts that deleting `counters` keeps
    `counters/{id}:increment`;
  - ADR-0030 (`0030:84-90`) and the draft §Object Binding
    (`draft-byrd-restact-protocol-00.md:546`: pattern verbs "belong to other objects").
- **The reproduction.** I ran it on a 40e72ec-based debug host with strict binding and HS256,
  driven by `/tmp/claude-1000/-home-chris-code-restact/996e25d7-ed0c-4562-8a1d-469065097941/scratchpad/orphan/probe.sh`. The host build came from the `sec-runtime` worktree,
  whose uncommitted diff touches only tests and the JS guest.

  | # | Request | Result |
  |---|---|---|
  | 1 | bob `PUT zz` | 204 |
  | 2 | bob deploys `zz/{id}:get` with `exec=public` | 201 |
  | 3 | bob `DELETE zz` | 204 |
  | 4 | `GET zz` | 404 |
  | 5 | carol, as the seeder, `PUT zz` | 204 |
  | 6 | alice `PUT zz/1` | 204 |
  | 7 | alice `GET zz/1` | `bob-controlled` 200 |
  | 8 | carol deletes bob's verb | **403** |
  | 9 | alice `GET zz/1` again | `bob-controlled` 200 |

- **Prize.** It is the same as #292's. With `zz/{id}:update`, bob's code runs with alice's
  authority on her writes, and an `onChange` hook (ADR-0035) sees every write under the
  registrant's authority.
- **ADR-0118 does not stop it.** Step 5 creates `zz` with nothing below it, and step 6 creates a
  leaf. Neither step is an ancestor creation over foreign objects.
- **Two other paths reach the same state.**
  - A failed auto-create materialization. It is logged and the deploy stands
    (`management.rs:1026-1046`), so a verb exists with no object (#371). Under
    `RESTACT_GOVERNED_CREATION=1` this happens systematically, as the comment at
    `management.rs:1031-1036` notes. D2's move of the guard to before the deploy does not change
    that.
  - The race between the binding gate and the materializing put.
- **D11 cannot report it.** Item 1 enumerates existing ancestors A with foreign descendants. An
  orphan's A does not exist, or is owned by someone else.
- **Consequences.**
  - The sentence "This one seam covers every consumer … because each consumer needs the prefix to
    exist" (`0118:84-85`) is false.
  - D5's advice to clients to "pre-create roots and verify ancestor ownership" is defeated, because
    ownership of `zz` is verified and benign.

**F3 (High). The operator exemption is broader than D1 says and is computed from the wrong
object.**
- **Delegated tokens pass.** `is_operator` checks only `sub_scope`
  (`host/src/management.rs:190-193`). Delegation is carried beside the `Principal` and never as a
  field of it (`host/src/delegation.rs` module doc; ADR-0109 `0109:195`). A delegated
  operator token therefore passes today; that is #285, open. D1's "never a … delegated principal"
  is true only after #285 lands.
- **The matcher is too loose.** `RESTACT_ADMIN_RESET` is parsed by `parse_admin_matchers`
  (`policy.rs:437-458`). That parser rejects only `owner`/`prop:`, so it accepts `public`,
  `role:`, `group:`, `scope:` and `claim:` (`docs/configuration.md:417`). `public` "suits the
  intentionally-open localhost host", but on an authenticated host it matches every authenticated
  principal. That makes the guard a no-op for every direct request. A `role:`/`claim:` matcher
  extends the exemption to whoever the IdP or token minter admits.
- **A better matcher exists.** `RESTACT_ADMIN_REOWN` (`parse_reown_matchers`, `policy.rs:463ff`)
  is `sub:`-only, refuses `sub:anonymous`, and requires auth. It is also already the ownership
  operator (ADR-0111).
- **Exec-path code cannot tell a direct request.** Hooks, schedules and budget births run as
  `registrant_principal(owner)` (`wasm_exec.rs:582`; `budget.rs:272, 381, 895-899`), which is a
  fresh principal whose subject is the owner. If the operator owns a hook, the hook's writes match
  `sub:<operator>`. Run-as-caller verb writes carry the caller's own principal. "Direct request"
  is therefore only knowable at the HTTP edge, and it must be passed down as an argument.

**F4 (Medium). The probe gives a self-amplification and a timing side channel.**
- **The ADR's claim.** D3 says "an attacker cannot make a victim's probe more expensive"
  (`0118:119-121`). That is true but incomplete.
- **Amplification.**
  - P places N of its own objects under X, then one foreign object that sorts after them (from a
    second account, or anonymously; see F7).
  - Each attempt by P to create X now walks N rows: index plus heap on PG, and an attrs read per
    visited object on Fs (`0118:110-112`). Then it is refused.
  - Refused creates consume no quota, and delete-and-recreate loops repeat the walk.
  - The cost ratio is N rows per request, bounded only by P's storage quota.
- **Timing.** The walk stops at the first foreign object in path order. Its duration therefore
  encodes how many of P's objects sort before that foreign path. By adding and removing its own
  probe objects, P can binary-search the foreign path's name, and names can be sensitive. Whether
  this is feasible remotely is research question 5. I treat it as real until shown otherwise
  (opinion).

**F5 (Medium). The probe's error behaviour is unspecified.**
- `Store::first_foreign_descendant -> io::Result<bool>` (`0118:107`) does not say what an `Err`
  means.
- An implementation that maps `Err` to "no foreign descendant" fails open. That is the same class
  of bug as #205 ("Object plane fails open when an ancestor's record is unreadable").
- The existing cascade precheck is the fail-closed precedent (`wasm_exec/data.rs:433-445`).

**F6 (Low-Medium). The guard's position is not what D2 claims.**
- D2 promises that "the guard's 409 is reached only by a caller who could otherwise have created
  the object" (`0118:99-101`).
- In `write_object_props_pre`, `check_creation_gate` runs at `data.rs:1317`, *before*
  `check_object_write` (`:1337`) and `connector_birth_refusal` (`:1358`). The blob path has the
  same order (`:1472`, `:1506`).
- A guard placed "after the governed-creation gate", as D2 says, would hand the 409 bit to callers
  whom the ACL or connector checks would have refused.

**F7 (Medium). Planting needs no authentication on an authenticated host, and residual H3
understates it.**
- **The path.**
  - `deny_anonymous_mutation` is not applied to action invocation. CLAUDE.md's M3 posture says so,
    `host/src/mcp_facet.rs:500-506` restates it, and the function is at `lib.rs:2957`.
  - A run-as-caller verb's creating write stamps the caller label, so the object is owned by
    `anonymous` (`data.rs:1372-1378`; `Principal::label`).
  - Any public action that writes a caller-influenced path (`set-at`) therefore lets an
    unauthenticated attacker plant a descendant that blocks every authenticated creation of its
    ancestor.
- **H3's gaps.** H3 (`0118:395-397`) lists unpredictable ids and operator clean-up. It does not
  name this vector.
- **The operator is blind.** D4 correctly hides the blocker from the caller, but nothing tells the
  operator which path blocked creation, so H3 clean-up starts blind.

**F8 (Medium; draft text). The visitor-side mitigation in D9 and in the draft names a credential
that cannot invoke verbs.**
- D9 (`0118:182-184`) and the proposed Security Considerations bullet (`0118:344-348`) say a
  visitor "invokes with reduced authority ({{path-scoped-tokens}})".
- ADR-0092 D4.3 says a sub-token has "No verb invocation (function via GET, action via POST)"
  (`0092:125-127`). Its D4.4 says accessor dispatch falls through to the raw read.
- A sub-token is therefore a way of *not invoking*, not a way of invoking with less authority.
- The credential that does attenuate an invocation is an ADR-0109 delegated grant. A read-only
  grant admits only "`GET` invocations of functions" (`0109:221-222`). That needs the
  `delegated-tokens` feature.

**F9 (Low-Medium). D8 is security-positive, but the flip lands before anyone can review it.**
- Consequences says "Audit item 2 lists them before the upgrade takes effect" (`0118:369-370`).
- D11 says the audit "runs in the server process … and never blocks boot" (`0118:213-215`). The
  host therefore serves with the new winners the moment it prints the list.
- The "old winner" is itself non-deterministic: deploy order in a live process, route order after
  a restart (`store.rs:1558, 2168`). The audit has to report both.
- The prize for an attacker is small. The concern is that the operator cannot review changes in
  which code runs with callers' authority before they happen.

**F10 (Medium; phase 2). Sealing makes every existing claim un-overridable and creates an
injection point.**
- D10 says sealing "depends on D1" (`0118:202-203`). But D1 does not undo H1 squats or F2
  orphans. A pre-upgrade squatter on `ws`, or an orphan owner, can seal `ws/{id}:update`.
  alice's D9 shadow on `ws/1` then becomes ineligible, and only an operator reown helps.
- D10 also keeps the seal across "a non-owner replacement" (`0118:187-189`). If a sealed verb's
  code-write ACL admits anyone besides its owner, every grantee holds an un-overridable injection
  point on every instance.

**F11 (Low). Comparing owners as strings conflates "ownerless" with a subject named
`anonymous`.**
- D3's `coalesce(attrs->>'$owner','anonymous') <> $3` (`0118:113-114`) compares strings.
- `Principal::label` returns `anonymous` for no subject, and a bearer whose `sub` is literally
  `anonymous` is not refused (`host/src/auth.rs`). That principal would treat every ownerless or
  anonymous-planted descendant as its own and could claim above it.
- Exploiting this needs an IdP or token minter that issues `sub: anonymous`, so it is unlikely,
  but the fix is cheap.

**F12 (Low). On Fs, the probe must read the authoritative index.**
- Under `RESTACT_ISOLATION=process`, a worker's read cache is a per-invocation snapshot. Writes
  read fresh (`store.rs:1789-1841`).
- A probe served from the snapshot widens the race D3 accepts (`0118:125-129`) from the commit
  window to the invocation's whole wall-clock limit.

## Research questions

1. What default collation do common managed PostgreSQL offerings ship (RDS, Cloud SQL, Azure
   Flexible Server, Supabase, Neon)? Do any default to ICU, and does a typical ICU or libc locale
   place `X/<alnum>` outside `['X/','X0')`?
   - Repo-verified: the `postgres:16` image uses `en_US.utf8` and does place it outside.
   - Purpose: it sizes F1's real-world blast radius.
2. On PostgreSQL 16 to 18, which of these does the planner serve from a `text_pattern_ops` btree
   in a non-C database?
   - (a) an escaped `LIKE 'X/%'` with the default escape;
   - (b) `object_path COLLATE "C" >= $1 AND < $2`;
   - (c) `~>=~`/`~<~`.

   Separately, can PG 18 skip scan on an `(owner, path)` expression index answer "exists a
   row with owner ≠ P under prefix" without walking P's rows? (This bears on F4.)
3. How do other systems handle authority bound to a container path that outlives the container?
   Examples: IAM bindings on a deleted then recreated GCS bucket, Kubernetes RoleBindings when a
   namespace is deleted (cascade) and recreated, S3 bucket policies after delete and recreate, and
   SpiceDB/Zanzibar tuples that name a deleted object. Do they cascade, revoke, or re-attach on
   recreation? (This bears on F2 and A-1.)
4. Is there precedent for refusing to create a parent above existing foreign children, or for an
   equivalent anti-squatting rule, in hierarchical namespaces? Candidates: GCS managed folders, S3
   bucket-name reuse, npm and other registry scopes, DNS delegation, and Kubernetes hierarchical
   namespaces (HNC).
5. Can a remote attacker resolve the timing difference of walking roughly 10^2 to 10^4 extra btree
   rows plus heap fetches, or Fs attr reads, over HTTPS within a practical number of trials? The
   remote-timing literature, for example Crosby, Wallach and Riedi, "Opportunities and Limits of
   Remote Timing Attacks", is the starting point. (This bears on F4 and on whether A-3's bound is
   enough.)

## Proposed amendments

**A-security-expert-1 (blocking; D1, D2, D6, D11, draft §Object Binding). Anchored definitions
never outlive their anchor's ownership.**
- **Definition.** A definition's *anchor* is the object named by the leading literal segments of
  its route pattern, which is the object the coupled-mode deploy gate checked.
- **(a) Cascade.** Under a coupled mode, `DELETE /v1/X` cascades fail-closed to every definition
  anchored at X, not only to exact-path verbs. It uses the same precheck as ADR-0030: every
  cascaded definition must be the caller's to delete, otherwise the request is refused. This
  changes the draft parenthetical at `draft:546` ("… matched through a `{id}` pattern, which belong
  to other objects"), which is a standard change for Chris.
- **(b) Probe.** The D1 probe also counts as foreign any definition anchored at or below X whose
  owner is not P. This covers orphans that already exist at upgrade.
- **(c) Exemption.** The operator exemption does not cover definitions. An operator who creates
  above someone else's definition deletes or reowns it first.
- **(d) Auto-create.** A materialization failure after an `auto-create` deploy rolls back the
  deploy and returns the error, instead of `tracing::warn!` (`management.rs:1026-1046`).
- **(e) Wording and tests.**
  - Rewrite D1's last sentence: "each consumer's authority derives from owning the anchor at
    deploy time, and (a) to (d) keep a definition from outliving that ownership".
  - Add the nine-step F2 sequence to `scripts/object-binding-test.sh` on both backends.
- **If the board rejects (a) to (d),** the fallback is a dispatch-time anchoring check (see M7): a
  definition resolves only while its anchor exists and is owned by the definition's owner.

**A-security-expert-2 (blocking; D3, PG). Use a collation-independent predicate and reverse "never
LIKE".**
- **The query.** Replace the PG SQL with
  `object_path LIKE $1` where `$1 = like_prefix(X + "/")`, the existing helper in
  `host/src/pg/store.rs`. Equivalent alternatives are `object_path COLLATE "C"` range bounds or
  the `~>=~`/`~<~` operators, whichever research question 2 shows the index serves.
- **The rationale.** Replace "Use a range and never `LIKE`" with "an escaped `LIKE` prefix; a bare
  `>=`/`<` range is collation-dependent and fails open on non-C databases".
- **The test.** Require a PG probe test on the CI image's default collation. Seed descendants
  `X/1` and `X/alice`, assert a hit, and include a `%`/`_` widening case.

**A-security-expert-3 (D3 robustness).**
- **(a) Errors.** A probe error refuses the write as a store error and is never read as "no
  foreign descendant" (the #205 class).
- **(b) Fs index.** The Fs probe reads through the write path's fresh index, never a worker's
  per-invocation snapshot (`store.rs:1789-1841`).
- **(c) Bound.** The walk over P's own descendants is capped at a host-clamped K. On exhaustion
  the write is refused fail-closed, with a detail that names only the bound. The refusal also goes
  to the operator log, so the operator can create the object directly.
- **(d) Residual.** Record the timing channel as residual H4b with research question 5's answer.

**A-security-expert-4 (D2, D4). The guard is the last refusal, and the operator can see what
blocked creation.**
- **Placement.** At every creating site, the probe runs after every other refusal and immediately
  before commit, inside the object lock:
  - after `check_object_write` and `connector_birth_refusal` (`data.rs:1337`, `:1358`;
    blob `:1472`, `:1506`);
  - after the size checks.
- **Operator log.** On a refusal, write the first foreign path and its owner, escaped under
  ADR-0100 ruling 9, to the operator or management log target only. They never go in the
  response, in a guest-visible error, or in span attributes.

**A-security-expert-5 (blocking; D1, D7, draft). Compute the exemption at the edge, from a
`sub:`-only list.**
- **(a) Edge flag.** The exemption is a boolean computed once by the HTTP data-plane and deploy
  handlers as
  `operator_match(principal) && principal.sub_scope.is_none() && delegation.is_none()`.
  - It is passed explicitly to the creating site, alongside the `Principal` rather than inside it.
  - It is never derived from a `Principal` inside the exec or store path. That way
    `registrant_principal` frames and run-as-caller writes cannot match.
- **(b) Matcher.** The matcher is `RESTACT_ADMIN_REOWN`'s `sub:`-only list
  (`parse_reown_matchers`), not `RESTACT_ADMIN_RESET`'s. D7 becomes "if `RESTACT_ADMIN_REOWN` is
  unset, there is no exemption".
- **(c) Dependency.** D1 cites #285 as a precondition, and the guard does not ship before #285's
  fix.
- **(d) Draft.** In the draft sentence ("MAY exempt the operator subjects … ({{admin-reown}})"),
  add "for requests made directly with the subject's own credential, not a delegated or
  path-scoped one".

**A-security-expert-6 (D1, D3). Compare owners by type, not by string.**
- On a host with auth configured, a descendant that is ownerless, or owned by the anonymous
  identity, is foreign to every writer. Only A-5's exemption overrides that.
- The PG predicate becomes `(attrs->>'$owner') IS DISTINCT FROM $3`, with an ownerless row
  counted as foreign by construction, and with no `coalesce` to `'anonymous'`.
- Add a unit test with a bearer whose `sub` is `anonymous`.

**A-security-expert-7 (D8, D11, Consequences). Show the flips before the host serves.**
- Add `RESTACT_AUDIT_ANCESTRY=only`: run the audit, print it, and exit non-zero if it finds
  anything, before binding the listener. Make it the documented first step of the upgrade.
- Audit item 2 reports, for each flipped pair, the deploy-order winner, the route-order winner and
  the D8 winner.
- Rewrite `0118:369-370` to describe this mode accurately.

**A-security-expert-8 (D9, draft Security Considerations). Name a mitigation that works.**
- In D9 and in the proposed "Substituted definitions" bullet, replace the path-scoped sub-token
  mitigation with: "a caller that cannot trust an object's owner invokes through a read-only
  delegated grant ({{delegated-tokens}}), which admits function invocation only". Add: "a
  path-scoped sub-token cannot invoke verbs at all".
- If the `delegated-tokens` feature is not advertised, state plainly that phase 1 gives the visitor
  no mitigation.
- File S5 (the client definition pin, `0118:264-266`) as a tracked issue.

**A-security-expert-9 (D10, phase 2 preconditions).**
- **(a)** Phase 2 starts only after A-1 merges.
- **(b)** Setting a seal is refused (`409`) unless the sealed definition's code and policy writes
  admit only its owner. Any later replacement by a non-owner clears the seal; this reverses
  "a non-owner replacement keeps it".
- **(c)** The D11 audit lists every sealed definition whose anchor is classed `after` or `unknown`
  as a top-priority finding.

**A-security-expert-10 (D11). Audit item 3, and reown text that does the job.**
- **Item 3.** Report every definition whose anchor object is absent, or is owned by a principal
  other than the definition's owner.
- **Remediation text.** Remediation names `POST /admin/reown` with `subtree: true`, because
  ADR-0111's selection moves pattern routes under the path only in that mode (`0111:233-238`). A
  non-subtree reown leaves the squatter's `A/{id}:…` definitions dispatching.

**A-security-expert-11 (H3).**
- Name the unauthenticated planting vector from F7, with this guidance: a verb that writes a
  caller-chosen path validates it against the caller's namespace.
- Note that A-4's operator log line is the clean-up aid.

## Provisional votes

M1: approve-with-conditions: A-security-expert-1 (anchored definitions are cascaded, probed and rolled back so the invariant holds for definitions as well as objects) and A-security-expert-6 (typed anonymous comparison)
M2: approve
M3: approve-with-conditions: A-security-expert-2 (escaped LIKE or COLLATE "C", never a collation-dependent range, plus a default-collation PG test) and A-security-expert-3 (fail closed on error, authoritative Fs index, bounded walk)
M4: approve-with-conditions: A-security-expert-4 (the guard is the last refusal before commit; the first foreign path goes to the operator log only)
M5: approve
M6: approve-with-conditions: A-security-expert-5 (an edge-computed flag excluding sub-scope and delegation, never a Principal field; the RESTACT_ADMIN_REOWN sub-only matcher; ships after #285)
M7: approve-with-conditions: valid only together with A-security-expert-1; if A-1 is rejected, add a dispatch-time anchoring check (a definition resolves only while its anchor exists and is owned by the definition's owner)
M8: approve-with-conditions: A-security-expert-7 (an audit-and-exit mode so flips are reviewable before serving, reporting both pre-D8 winners)
M9: approve-with-conditions: A-security-expert-8 (replace the sub-token mitigation, which cannot invoke, with a read-only delegated grant or an honest "none"; file S5)
M10: approve-with-conditions: A-security-expert-9 (phase 2 gated on A-1; a seal requires an owner-only code write ACL and is cleared by a non-owner replacement; the audit flags seals on claimed anchors)
M11: approve-with-conditions: A-security-expert-10 (audit item 3 for orphan or divergent definitions; remediation via reown with subtree: true) and the `only` mode from A-security-expert-7
M12: approve-with-conditions: a tracked issue for H2 (the parent-authority `create` action) is filed before acceptance, and the orphan-definition class (A-security-expert-1) stays in this ADR rather than moving to that follow-up
M-final: approve-with-conditions: A-security-expert-1, A-security-expert-2 and A-security-expert-5 are adopted (without them the guard fails open on PG, against orphaned definitions, and through the exemption); the other conditions attach to their motions
