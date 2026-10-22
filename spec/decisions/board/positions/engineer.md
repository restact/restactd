# Engineering Expert — position (Phase 1)

## Verdict summary

The guard can be built on the current code, and its common path is cheap: creating a leaf costs one
empty index seek. In size it is roughly 1.5 times the ADR-0085 governed-creation gate, which landed
as one commit (55c9acf, 16 files, +1168/−43). But D3's PostgreSQL probe, as written, **fails open
on the stock `postgres:16` image that CI and `scripts/postgres-test.sh` use**. I measured it: the
range missed 8 of 9 foreign descendants. That must be corrected before any implementation brief is
written.

Several "one seam" claims are less uniform than the ADR says:
- The seven creating sites use four different creation predicates.
- Two of those sites refuse silently.
- The operator exemption has no "direct request" signal to hang on.
- The auto-create ordering needs a rollback that does not exist today.

Phase 1 is really three phases: (1a) a deterministic tiebreak for #370, which needs no spec change;
(1b) the guard, the probe and the token; (1c) the audit. The fixture sweep across about 15
guard-active suites is unbudgeted, so measure it first.

I vote conditional approval on most motions, approve M7, M9 and M12, and object to none.

## Proponent case

- **One rule at the creation seam closes every consumer in the Context table.** It puts no check on
  the dispatch hot path (D6). Accessor, hook, inherited-verb and declaration resolution stay
  byte-unchanged. Only creating writes pay.
- **It reuses an existing pattern.** ADR-0085 already threads a creation gate through these exact
  sites (`check_creation_gate` at `host/src/wasm_exec/data.rs:604,1317,1472` and
  `host/src/wasm_exec.rs:906,1194,1672`). The guard is a sibling check at known call sites, not a
  new architecture.
- **The indexes already exist on every backend.**
  - Mem and Fs keep a sorted `BTreeSet<String>` path index, and Rust `String` ordering is
    byte-wise, so an `X/`..`X0` range is exact (`host/src/store.rs:880-907`).
  - PG already has the `text_pattern_ops` index (`host/src/pg/migrations/0003_query_indexes.sql`).
  - So there is no schema migration, no WIT change, and no x-restact change for phase 1 beyond the
    `featureToken` enum.
- **The cost is bounded where it matters.** The scan walks only the writer's own objects before the
  first foreign hit, so a victim's probe cannot be made more expensive by an attacker.
- **No new environment knob.** That is one less thing to get wrong at 2 a.m. (D7).
- **Forward-only.** There is no data migration and no rewrite of stored owners (D11).
- **D8 fixes a real, measurable non-determinism** (F2) in about 10 lines, at a single function that
  all five resolution paths share (`host/src/registry.rs:601-612`, called at 229/244/271/310/460).
- **Deterministic, credential-free tests.** The test story is black-box with minted HS256 tokens,
  which the suites already do (`scripts/conformance-test.sh:35-62`). Both executor backends are
  covered by existing harness functions (`scripts/object-binding-test.sh:54-61`, `start_host`).

## Adversarial case

- **The probe is the load-bearing mechanism, and the PG SQL in D3 is wrong** (F1). The rationale
  for "never `LIKE`" ignores the escaper the store already has (`host/src/pg/store.rs:74-86`). A
  security fix whose core query silently returns nothing on the default database collation is
  worse than no fix, because it advertises a token (`ancestor-creation-guard`) that it does not
  honour.
- **"One seam" is seven sites with four creation predicates** (F4). Two sites refuse by dropping
  the write with a `warning:` line while the caller sees success (F5). Hanging the guard on
  `check_creation_gate`, the obvious seam, would refuse ordinary updates of legacy ownerless
  objects. That breaks D11's promise that nothing existing is refused.
- **The operator exemption has no carrier** (F6).
  - The code does not represent "direct" versus "caused by the operator".
  - `is_operator` does not exclude delegation (`host/src/management.rs:189-193`).
  - The `RESTACT_ADMIN_RESET` matcher it uses admits `public`.
  - The repo's existing pattern for request-scoped context is a thread-local
    (`delegation::with_request_actor`, `host/src/lib.rs:3712`, `host/src/delegation.rs:170`). That
    pattern would leak the exemption into hooks in-process but not under isolation, so the two
    backends would diverge.
- **The auto-create pre-deploy check is a time-of-check/time-of-use (TOCTOU) race.** Materialization
  stays warn-only after the deploy, so the state D2 says it prevents can still arise (F7).
- **Unmeasured fixture churn.** About 15 auth-on suites now run strict or with inheritance (F12).
  The ADR's plan has a single bullet for it: "find which existing fixtures rely on creating
  ancestors later".
- **The conformance check would SKIP in this repo's CI.** Both legs pin `implicit` with inheritance
  off (`scripts/conformance-test.sh:137-144`), so the token is never advertised there (F3).
- **No kill switch.** The only rollback for a bad interaction in production is
  `RESTACT_OBJECT_BINDING=implicit`, which removes far more protection than the guard adds.
- **D8 bundles a spec-free bug fix (#370) with a spec-changing precedence change.** The two can
  ship separately, and should.
- **The audit is a new mechanism with no precedent and an unspecified execution model** (F13).

## Findings

**F1 — Measured: D3's PG probe fails open on the default collation (critical).**
- **Setup.** A throwaway `postgres:16` container (database collation `en_US.utf8`, the image's
  default) with the `object_attrs` schema (`host/src/pg/migrations/0001_init.sql:27-30`) and the
  `object_attrs_path_pattern` `text_pattern_ops` index (`0003_query_indexes.sql`).
- **Rows.** Descendants `ws/1`, `ws/-x`, `ws/ x`, `ws/A`, `ws/~`, `ws/é`, `ws/.x`, `ws/1/2`,
  `ws/z`, plus `ws` and some non-descendants.
- **D3's predicate.** `object_path >= 'ws/' AND object_path < 'ws0'` returned **only `ws/~`**, and
  the plan used `object_attrs_pkey`.
- **Working alternatives.** `object_path ~>=~ 'ws/' AND object_path ~<~ 'ws0'` and
  `object_path LIKE 'ws/%'` each returned all 9 descendants. Both used `object_attrs_path_pattern`,
  and EXPLAIN showed the LIKE rewritten to `~>=~`/`~<~` index conditions.
- **Why.** Plain `>=`/`<` compare under the column's collation, not bytes, and cannot use a
  `text_pattern_ops` opclass. Only the `~…~` pattern operators are byte-wise. (The exact
  collation mechanism, punctuation ignored at the first level, is my reading; see RQ1. The
  measured result is the fact.)
- **Where this hits.** CI's postgres job uses the same image with no locale override
  (`.github/workflows/ci.yml:450`, `services.postgres.image: postgres:16`). So does
  `scripts/postgres-test.sh:75-76`.
- **"Never `LIKE`" is unnecessary.** `like_prefix` already escapes `\`, `%` and `_`
  (`host/src/pg/store.rs:74-86`), and `query()` already relies on it.
- **Good news for testing.** A PG probe test with an ordinary foreign descendant such as `ws/1`
  would catch the bug in CI. That holds only if the test runs against real PG, which needs the
  name-filter wiring in F12.

**F2 — The D8 tie is real, and it is a live violation of a draft MUST, verified by reading.**
- **Tie-breaking today.** `specificity` counts literals (`host/src/registry.rs:593-595`).
  `most_specific` takes `max_by_key((specificity, is_uploaded))` (`:601-612`). Rust's `max_by_key`
  returns the *last* maximal element, so ties fall to `Vec` order.
- **That order moves.** `insert` does `retain` then `push` (`:205-215`), so a redeploy moves an
  entry to the end.
- **After a rebuild the order is route-sorted.** This holds on Mem, Fs and PG
  (`host/src/store.rs:1558,2168`; `host/src/pg/store.rs:173`), and PG reconnect and `reload_all`
  rebuild the same way (`host/src/wasm_exec/lifecycle.rs:226-248,369-397`).
- **Example.** `ws/1/{id}/{id}` and `ws/{id}/pages/{id}` both have 2 literals and both match
  `ws/1/pages/x`. In a live process the last deployed wins. After a restart `ws/{id}/pages/{id}`
  wins, because `'{'` sorts after `'1'`.
- **The isolation backend disagrees with itself.** Its parent answers `resolve_kind`/`verb_policy`
  from its live-order registry (`host/src/process_exec.rs:587-600`). Each per-invocation worker
  rebuilds in route order (`:680-700`). So the parent and the worker can pick different winners in
  the same request, and PG nodes can disagree with each other.
- **The draft forbids this.** "This selection MUST NOT depend on the order in which definitions
  were created or stored" (`restact-specs/draft-byrd-restact-protocol-00.md:478`). The comment at
  `registry.rs:585-592` and ADR-0029's "no genuine ties" argument are both false.
- **The draft already allows a fix.** It leaves the tiebreak unspecified, so any deterministic
  tiebreak conforms today. Literal count first, then left-to-right literal-first, ships as the #370
  bug fix with no spec change.
- **D8 proper changes non-tie winners.** Example: `ws/1/{id}/{id}` (2 literals) against
  `ws/{id}/pages/x` (3 literals) on `ws/1/pages/x`. Today the 3-literal pattern wins; under D8,
  `ws/1/…` wins. That needs the draft amendment.
- **The two steps compose cleanly.** They agree on every tie, so going from the tiebreak fix to
  D8 is monotone, and audit item 2 reduces to "pairs whose literal counts differ".

**F3 — D5's trigger cannot be "advertises `object-binding`".**
- **The host advertises `object-binding` unconditionally**, in the static features `vec!`
  (`host/src/discovery.rs:96`), including under `implicit`. Conformance accepts that: OBJBIND-01
  admits `implicit` (`conformance/src/main.rs:993-1001`).
- **The registry says otherwise.** It defines the token as "a coupled object-binding mode
  (auto-create / strict) is in effect" (`restact-specs/registries/feature-tokens.md:57`). One of
  the two is wrong (out of scope; for Chris).
- **The consequence.** If the guard's token is keyed on the sibling token, the host advertises
  `ancestor-creation-guard` under `implicit` with inheritance off, where D2 turns the guard off. The
  token would then promise protection the host does not give.
- **The trigger must be the resolved mode** (`ObjectBinding::is_coupled`,
  `host/src/policy.rs:73`) or `state.policy_inheritance` (the flag already gating
  `object-policy-inheritance` at `discovery.rs:243`).
- **Separately, CI never runs the check.** Both conformance legs pin `RESTACT_OBJECT_BINDING=implicit`
  with inheritance off (`scripts/conformance-test.sh:137-144`, ADR-0113 D6), so D5's two-principal
  conformance check SKIPs in this repo's CI.

**F4 — The "creates the object" predicate differs per site, and the obvious seam would break D11.**

| Site | Predicate | Location |
|---|---|---|
| `write_object_props_pre` | `fresh.is_empty()` | `data.rs:1279`, stamps `$owner` at `:1375` |
| `object_put_blob` | `attrs.is_empty()` | `data.rs:1462` |
| `persist_object_data` | `fresh.is_empty()` | `wasm_exec.rs:879` |
| `persist_atomic` | `fresh.is_empty()` | `wasm_exec.rs:1160` |
| `secret_mount_put` | `!contains_key("$owner")` | `data.rs:585`, stamps at `:669` |
| `check_creation_gate` itself | "`$owner` absent" | `data.rs:2439-2442` |

- **Why it matters.** If the guard lives inside `check_creation_gate`, which is the natural single
  seam and how D2's "the six `check_creation_gate` sites" reads, an *update* to an existing
  ownerless, populated legacy object counts as a creation. If that object has foreign descendants,
  the update is refused 409.
- **On a host that turned auth on later,** that is most legacy roots. It contradicts D11 ("no
  existing object … is refused").
- **D2's bullet is correct on its own.** "The guard uses the same predicate that stamps `$owner`"
  is right, but it conflicts with placement in `check_creation_gate`.
- **Side finding (not this ADR).** `secret_mount_put` records the writer as `$owner` on a legacy
  ownerless slot (`data.rs:669`). ADR-0111 D1, as `data.rs:1372-1374` restates it, says such a
  write never records an owner.

**F5 — D4's "the guest sees the same code" holds only at the synchronous sites.**
- **Synchronous sites** (the caller or guest gets the error):
  - `write_object_props_pre`, which covers the data plane and non-atomic `set-at`;
  - `object_put_blob`;
  - `secret_mount_put`;
  - the buffer-time gate in `buffer_foreign_set` (`wasm_exec.rs:1672`).
- **Silent sites.** At the commit-time sites, `persist_object_data` (`wasm_exec.rs:900-930`) and
  `persist_atomic` (which returns `()`, `wasm_exec.rs:1091`), a refusal drops the write, or the
  whole set under ADR-0046, and prints a `warning:` line. The verb and its HTTP caller see
  **success**.
- **The bound `object.set` creating its own object is the silent case.** That is typical of a
  `:create` accessor. There is no buffer-time creation check on the bound path today.
  `buffered_prop_write_check` takes `pending_create` (`data.rs:1913-1921`), but no creation gate
  runs there. The governed-creation gate has the same silent shape (`wasm_exec.rs:900-905`), so
  this is inherited, not new.
- **At 2 a.m.** a user reports "my create returned 200 and nothing was saved", and the only trace
  is a `warning:` line on `restact.guest.wasm`.
- **The status mapping is missing.** `restact_status` defaults an unknown code to 422
  (`host/src/http_util.rs:112-211`), so `ancestor-claim` needs an explicit `=> 409` arm.

**F6 — The operator exemption needs plumbing that does not exist, and three details are wrong or
unspecified.**
- **(a) Delegation is not excluded.** `is_operator` checks only `sub_scope.is_none()` plus the
  matcher (`management.rs:189-193`), while D1 says "never … delegated". Delegation travels beside
  the principal, not inside it (`host/src/delegation.rs:1-70`), so the exemption predicate must
  also require no delegation.
- **(b) The matcher is inconsistent and can be too broad.**
  - D1 and D7 name `RESTACT_ADMIN_RESET`, which is what `is_operator` reads (`management.rs:250,1298`).
  - The proposed draft text names `{{admin-reown}}`.
  - RESET accepts `public`, `role:`, `group:`, `scope:` and `claim:` (`policy.rs:437-457`;
    `docs/configuration.md:417`), and `Subject::Public` matches every principal (`policy.rs:376`).
    `RESTACT_ADMIN_RESET=public` on an auth host would silently exempt every authenticated direct
    write from the guard.
  - REOWN is `sub:`-only, refuses `sub:anonymous`, and needs auth on (`policy.rs:463-475`).
- **(c) "Direct" has no carrier.** Hooks fire synchronously on the writer's thread inside the same
  call (`data.rs:1418` → `on_object_write`). A `with_request_actor`-style thread-local scope would
  therefore extend the exemption to hook writes in-process. Under isolation, the hook runs in a
  worker without it. That would be a backend divergence in a security exemption. The exemption has
  to be an explicit parameter on the direct data-plane and deploy paths.
- **(d) Accessor dispatch removes the exemption.** Accessor dispatch runs for any full token
  (`lib.rs:3651`, `principal.sub_scope.is_none()`), so an operator's direct PUT on a path where an
  `:update`/`:create` accessor resolves becomes a verb-tier write and loses the exemption. The
  operator can create above foreign objects only where no accessor resolves. That needs stating,
  with REOWN or delete as the remedy.

**F7 — The auto-create ordering still leaves the bad state reachable.**
- `object_binding_gate_decide` runs before the deploy (`management.rs:298-393`).
- Materialization runs after it and is warn-only on failure (`management.rs:1018-1040`:
  `exec.deploy(...)` then `exec.object_put(&obj, …)`, `if let Err(e) = put { … warning … }`).
- **The race.** A probe at the gate plus the guard at the materializing write still leaves a
  window. A foreign descendant created between the two makes the materializing write refuse 409,
  but the verb stays deployed without its object. That is precisely the state D2's bullet says the
  ordering prevents.
- **Fix.** Roll back on materialization failure: undeploy and return the materialization error.
  That also folds in #371, the ownerless existing object counted as absent (`wasm_exec.rs:290-292`).

**F8 — Fs-specific notes.**
- **D3's Fs note is already done.** `put_attrs` installs the merged index into the read cache
  (`store.rs:2397-2430`), and the probe runs before the write, so its read primes that cache.
  Drop the note.
- **But the Fs index is lossy across processes.** "A rare cross-process interleave can still drop
  a concurrent first-write from the index; it self-heals on that path's next write"
  (`store.rs:2412-2414`).
- **Under `RESTACT_ISOLATION=process` on Fs, the probe can fail open.** A descendant missing from
  `objects.json` is invisible to it. An attacker who can race their own first-writes against a
  victim's first write can try to induce the drop, then create the ancestor.
- **The race is narrow, and the remedy is cheap.** Merge under the coordinator's existing
  cross-process lock on a fixed index key, or name it as a residual.

**F9 — Probe cost: the ADR's claims hold for the victim, with three gaps.**
- **(a) Self-amplification.** A principal holding k objects under X can make the host do O(k)
  work per request: create X, delete X (DELETE does not cascade to data), repeat. On Fs that is k
  state-file reads under the per-object lock; on PG it is k heap fetches.
  - This is bounded and self-inflicted, but it is unmetered for data-plane writes.
  - It needs a visited-count span field and a pinned bench, not a cap (a fail-closed cap would deny
    legitimate owners of large subtrees).
- **(b) The default implementation.** "A correct default built on the ordered index" can't be the
  trait default, which today is a `list_objects` scan (`store.rs:1052-1066`). Build it by paging
  `query(prefix = "X/")` with early exit, which every backend overrides efficiently. The five test
  wrapper stores then inherit a correct version.
- **(c) Open hosts.** On a host with no auth and an explicit coupled mode, every owner and writer
  is `anonymous`, so every creating write walks the whole subtree to find nothing.
  - D2's "on a host without auth … the guard never fires" is a factual claim, not a short-circuit.
    It is also false for data written while auth was on.
  - An explicit "skip when no authentication is configured" makes the zero-cost path real. It
    loses nothing, because an anonymous writer on an open host is unconstrained anyway.

**F10 — D3's "no ancestor locking" equivalence is only partial (opinion, from reading).**
- **Where it holds.** The equivalence "P created X a moment earlier" holds when Q's write does not
  read ancestor state.
- **Where it fails.** Under ADR-0062 anchors, Q's creating write evaluates `nearest_marked_anchor`
  (`data.rs:2443`). If P's creating write installs `$policy` at X between Q's gate and Q's commit,
  Q's object lands in P's governed tree without passing P's anchor gate. No serial order produces
  that.
- **Verdict.** It is narrow and hard to aim. Locking the ancestor chain would serialize every write
  under a hot root. Document it; don't lock.

**F11 — Test and CI cost is the real budget item.**
- **Guard-active suites.** By reading the scripts, the auth-on suites that run strict, auto-create
  or with inheritance number about 15:
  - `auth-test` (strict leg), `checkpoint`, `egress`, `governed-creation`, `native`;
  - `object-binding` (strict and auto-create legs), `plugins-e2e`, `policy-inheritance`, `reset`;
  - `spike-smoke`, and `mcp/scripts/m0`, `m1`, `m4`, `m9`, `m10`.
- **Implicit-pinned suites, untouched:** `conformance`, `oidc`, `postgres`, `query`,
  `schedule`, `self-path`.
- **Unit tests.** `host/src/http_tests.rs` has 33 `ObjectBinding::Strict|AutoCreate` and 20
  inheritance-on references. Any of these that seed a parent after a child as a different
  principal turns red.
- **PG probe tests need wiring to run at all.** CI runs PG-backed unit tests only by name filter
  (`ci.yml:498`, `-- grants pg_a_ pg_an_ control_pg_`, under `RESTACT_TEST_REQUIRE_PG=1`). A new
  probe test must join that filter or it never meets a real database.
- **A third conformance leg costs about +50% of the conformance step** on the single heavy
  `arc-restact` runner, inside the interlocking ARC CPU budget. Measuring whether an existing leg
  passes with `RESTACT_POLICY_INHERITANCE=1` costs nothing at runtime.
- **Calibration.** ADR-0085's single gate at six sites took 16 files and +1168 lines (55c9acf). It
  had no store-trait change and no conformance check. Phase 1b adds a `Store` method with three
  overrides, a PG leg, the token, a conformance check, the exemption plumbing and an auto-create
  rollback: bigger than ADR-0085, about 1.5×. 1a (D8 tiebreak) is about 10 lines plus tests. 1c
  (audit) is a new mechanism, about half of ADR-0085.

**F12 — The D11 audit is underspecified for build and test.**
- **Execution model.** "One-shot, never blocks boot, never on the worker path" implies a
  background task after bind. A test then needs a terminal "done" line to wait on, and nothing in
  the ADR names one.
- **Multi-node PG.** Every node with the variable set runs a full scan.
- **Algorithm.** The natural shape is one O(n) walk over the sorted path list with an ancestor
  stack. On Fs that means reading every state file at boot. Fine for an opt-in one-shot, but it
  should be stated.
- **Provenance.** `$provenance` is absent on pre-ADR-0109 objects and has one-second resolution
  (`host/src/provenance.rs`, `rfc3339_utc(now_unix())`). On the stores that most need the audit,
  `unknown` will dominate, which makes the before/after classification decoration.
- **Log target.** The lines need a dedicated tracing target, so that the guest-log filter spellings
  in `docs/configuration.md` (the `RESTACT_LOG` row) neither swallow nor flood them.
- **Precedent.** There is no existing `RESTACT_AUDIT_*` knob or CLI subcommand to copy (the host
  has no argv parsing).

**F13 — restact-mcp needs no change.** `mcp/src/problem.rs` passes `restact_code` through and
special-cases only `delegation-bound` (`:17-18,111-121`). An `ancestor-claim` hint is optional
polish, not a requirement.

**F14 — The `@` exclusion is free.** Addressable paths cannot contain an `@` segment, and internal
keys start with `@`, so an `X/` range never reaches them. Keep a test; no code is needed.

## Research questions

1. **PostgreSQL `text` comparison semantics.** Confirm that, under a non-C database collation,
   `>=`/`<` compare by collation (not bytes) and cannot use a `text_pattern_ops` index, and that
   `~>=~`/`~<~` are memcmp-ordered.
   - Does the planner use the pattern index for `~>=~ $1 AND ~<~ $2` with bound parameters under a
     *generic* plan (sqlx prepared statements, `plan_cache_mode=auto` after 5 executions)?
   - Does `LIKE $1` lose index use under a generic plan? This affects the existing `query()` too.
2. **Collation exposure on managed PostgreSQL.** Do the default database collations on RDS, Cloud
   SQL, Azure Flexible Server and Neon (glibc `en_US.UTF-8`, `C.UTF-8`, ICU) make a `>=`/`<` prefix
   range wrong? In other words, how many real deployments would a plain-operator probe fail open on?
3. **Stackumi creation order.** In stackumi (repo, deploy manifests, seed scripts), which principal
   creates collection roots (`ws`, `ws/<id>`, …) and when, relative to user writes beneath them? Do
   any seeds or migrations create an ancestor after another principal's objects exist? Those would
   start returning 409.
4. **Operator matchers in deployed configs.** Do any stackumi or infra deploy configs set
   `RESTACT_ADMIN_RESET` to `public` or to a `role:`/`group:` matcher? Do they set
   `RESTACT_ADMIN_REOWN` at all? The answer decides whether the RESET-or-REOWN choice in F6(b) is
   theoretical or live.
5. **Precedent for this kind of guard.** Do other hierarchical stores refuse creating a node
   above existing nodes owned by others, and with what status and error vocabulary? Candidates are
   WebDAV ACL (RFC 3744), Firebase/Firestore security rules and Zanzibar-style systems. The answer
   informs 409 versus 403 and whether `ancestor-claim` reads naturally to client authors.

## Proposed amendments

- **A-engineer-1 (D3, PG probe, required).** Replace the SQL with
  `SELECT 1 FROM object_attrs WHERE object_path ~>=~ $1 AND object_path ~<~ $2 AND coalesce(attrs->>'$owner','anonymous') <> $3 LIMIT 1`,
  binding `$1 = X/` and `$2 = X0`.
  - Replace "Use a range and never `LIKE` …" with: "Use the byte-wise pattern operators (or `LIKE`
    through the existing `like_prefix` escaper); the plain `>=`/`<` operators compare under the
    database collation and miss descendants on the default `en_US.utf8` collation."
  - Add to the test plan: a PG probe test on the stock `postgres:16` image with foreign descendants
    named `1`, `A`, `-x`, ` x`, `.x`, `é`, `~` and a nested `1/2`, plus a `%`/`_` path. Its name
    must be added to CI's PG unit-test filter (`ci.yml:498`) under `RESTACT_TEST_REQUIRE_PG=1`.
- **A-engineer-2 (D3, default and Fs).**
  - Make the trait default page `query(prefix = "X/")` with early exit, not the ordered index.
  - Delete the Fs "should refresh its cached parse" note, because `put_attrs` already does it.
  - Either merge `objects.json` under the coordinator's cross-process lock, or add a residual:
    "on Fs with process isolation, a concurrent first write can be missing from the index
    (`store.rs:2412`); the probe misses it until that path's next write."
- **A-engineer-3 (D2, creation predicate).** Replace "the six `check_creation_gate` sites … uses
  the same predicate that stamps `$owner`" with an explicit per-site list of the predicate each
  site uses (F4's table).
  - The guard takes a `creates: bool` from its caller. It is never derived from
    `check_creation_gate`'s "`$owner` absent" test.
  - Add a test: an update to an existing ownerless, populated object that has a foreign
    descendant succeeds.
- **A-engineer-4 (D2/D5, trigger).**
  - Define the guard's activation and the token's advertisement on the resolved mode and flag
    (`object_binding.is_coupled() || policy_inheritance`), never on the advertised `object-binding`
    token, which the host advertises unconditionally.
  - Reword the draft sentence to "MUST do so whenever its advertised `objectBinding` is
    `auto-create` or `strict`, or it advertises `object-policy-inheritance`".
  - Record the `discovery.rs:96` versus `feature-tokens.md:57` mismatch as a finding for Chris.
- **A-engineer-5 (D2, open hosts).** Replace "on a host without auth … the guard never fires" with
  "the guard is skipped when no authentication is configured".
- **A-engineer-6 (D4, refusal surfacing).**
  - Add `"ancestor-claim" => 409` to `restact_status`, with a unit test.
  - Narrow "the guest-facing `invocation-error.code` is the same string" to the synchronous sites.
  - Add a buffer-time pre-check on the bound `set` path when the bound object is absent, the
    `pending_create` branch of `buffered_prop_write_check`, so a verb that creates its object
    receives `ancestor-claim` synchronously. The commit-time check stays authoritative.
  - State that a commit-time refusal at `persist_object_data`/`persist_atomic` is a `warning:` line
    and the caller sees success, and test that line.
- **A-engineer-7 (D1, operator exemption).**
  - (a) Use one matcher set in D1, D7 and the draft. I prefer `RESTACT_ADMIN_REOWN`'s `sub:`-only
    set. If RESET is kept for parity with `is_operator`, add a boot `warning:` whenever the guard is
    active and RESET holds a non-`sub:` matcher.
  - (b) The exemption predicate is `is_operator && delegation.is_none()`. It is passed as an
    explicit argument on the direct data-plane and deploy call paths, never through a thread-local
    scope.
  - (c) Add test cells:
    - an operator's direct create fires an `onCreate` hook whose own creating write is refused, on
      both backends;
    - a delegated token whose subject is the operator is refused.
  - (d) Add to D1: "accessor dispatch turns an operator's direct write into a verb write; where an
    accessor resolves, the remedy is reown or delete."
- **A-engineer-8 (D2, auto-create).** Replace "checked … before the deploy" with "checked before the
  deploy, and a materialization failure after the deploy rolls the deploy back and returns that
  error". This replaces the warn-only path at `management.rs:1026`, and it closes #371 in the same
  change.
- **A-engineer-9 (D3, observability).**
  - Record the probe's visited count on the write span.
  - Add a pinned bench (Mem/Fs/PG) for creating an object above 10k of the writer's own
    descendants.
  - Name the create/delete churn amplification in Consequences. No cap in phase 1.
- **A-engineer-10 (Residual risk).** Add H7: "Concurrent creation under anchor governance: Q's
  creating write can pass the anchor gate before P's concurrent creation installs an anchor at X; no
  ancestor lock is taken by design."
- **A-engineer-11 (D5, conformance in CI).** The ADR must say where the check runs in this repo's
  CI.
  - Preferred: measure, then set `RESTACT_POLICY_INHERITANCE=1` on one existing conformance leg and
    add `ancestor-creation-guard` to `RESTACT_CONFORMANCE_REQUIRE_FEATURES` there, so the check
    cannot silently skip.
  - Otherwise: state that the guard's CI coverage is `object-binding-test.sh` and the conformance
    check exists for other hosts.
  - Either way, no third full conformance leg.
- **A-engineer-12 (D8, split).** Split implementation step 4 into two steps.
  - 4a (#370, now, no spec change): rank by (literal count, then left-to-right literal-first, then
    is-uploaded). Correct the `registry.rs:585-592` comment and ADR-0029. Test both deploy orders, a
    rebuild, and in-process versus isolation parity.
  - 4b (after Chris approves the draft text): make left-to-right primary.
  - Audit item 2 becomes "pairs where 4a and 4b differ".
- **A-engineer-13 (D11, audit).**
  - Execution: a single background run after the listener binds. It emits on a dedicated target
    (`restact.audit.ancestry`), is capped and escaped, and ends with
    `ancestry audit: done (<claims> claims, <pairs> precedence changes)`.
  - Algorithm: one sorted O(n) walk with an ancestor stack.
  - On PG, state that every node with the variable set runs it, and recommend setting it on one
    node.
  - Mark the before/after classification best-effort (expect `unknown` before ADR-0109).
- **A-engineer-14 (Implementation plan).**
  - Add step 0: before scheduling, measure the fixture sweep by running the 15 guard-active suites
    and the coupled/inheritance `http_tests` against a log-only guard prototype.
  - Re-sequence as 1a (D8 tiebreak, #370), 1b (probe, guard, token, conformance, exemption,
    auto-create rollback), 1c (audit). Each is reviewed and merged separately.
- **A-engineer-15 (D10, standard text).** Keep D10 in the ADR as intent. Hold the `verb-sealing`
  and `verb-sealed` registry rows, the §Verb Resolution sealed paragraph and the `sealed` schema
  field out of the restact-specs PR until phase 2 is implemented and tested.

## Provisional votes

M1: approve-with-conditions: A-engineer-3 (an explicit per-site creation predicate passed to the guard; an update to a legacy ownerless object is never refused)
M2: approve-with-conditions: A-engineer-4 (activation keyed on `is_coupled() || policy_inheritance`, never on the unconditionally advertised `object-binding` token)
M3: approve-with-conditions: A-engineer-1 (byte-wise `~>=~`/`~<~` or escaped `LIKE`, never plain `>=`/`<`, which fails open on the default collation as measured; a PG test wired into CI's filter) and A-engineer-2 (a `query`-based default; Fs index loss fixed or named)
M4: approve-with-conditions: A-engineer-6 (`restact_status` 409 arm; the guest-visible claim narrowed to the synchronous sites, plus a buffer-time pre-check on the bound create)
M5: approve-with-conditions: A-engineer-4 (the token tracks the guard's real activation) and A-engineer-11 (the conformance check provably runs in our CI, or the ADR says where coverage lives)
M6: approve-with-conditions: A-engineer-7 (one `sub:`-only matcher or a boot warning; delegation excluded; explicit parameter, not a thread-local; hook test cell; accessor-dispatch caveat)
M7: approve
M8: approve-with-conditions: A-engineer-12 (ship the deterministic tiebreak for #370 first, with no spec change; make left-to-right primary only after Chris approves the draft text) (I weigh the security rationale for deeper-owner-wins lightly; I judged buildability and determinism)
M9: approve
M10: approve-with-conditions: A-engineer-15 (no `verb-sealing`/`verb-sealed` standard or schema text until phase 2 ships)
M11: approve-with-conditions: A-engineer-13 (a specified execution model, terminal line, dedicated target, PG multi-node note, best-effort provenance)
M12: approve
M-final: approve-with-conditions: A-engineer-1, -3, -4, -6, -7, -8 and -12 are adopted, and the implementation plan is re-sequenced per A-engineer-14
