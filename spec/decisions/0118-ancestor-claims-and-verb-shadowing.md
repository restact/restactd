---
status: accepted
amends: [29, 30, 31, 62, 79, 111, 113]
summary: >-
  Under a coupled binding mode or policy inheritance, a create above another principal's stored
  objects is refused 409 ancestor-claim: once an object exists, only its owner, or the operator on
  a direct request, can create above it (restact#292). An owner may shadow inherited verbs on its
  own object (restact#213); a class owner may opt in to seal a verb.
---
# ADR-0118 — Ancestor claims and verb shadowing (restact#292, restact#213)

Amended by [ADR-0189](0189-remove-auto-create-binding.md): the `auto-create` mode is removed, so "coupled" means `strict` and a deploy is never a creating write (D1, D2, D4 to D6). Also amended by [ADR-0193](0193-startup-seeding.md) (D7): the audit's `host-bootstrap` seeds are the `RESTACT_SEED_DIRS` plan, and the audit reads them with the server's variable.

Proposed 2026-10-17; accepted 2026-10-21, restact#373 shipping first. Revised 2026-10-17 to apply the expert board's
adopted amendments ([board/board-report.md](board/board-report.md); votes in
[board/votes.md](board/votes.md)) and the rulings of the same day, C1 to C9 (C9:
[board/c9-review.md](board/c9-review.md)).

**Implementation (2026-10-26).** Steps 1a (restact#370), 1b-i (the probe), 1b-ii (the guard, restact#292
and #371) and 1c (restact#373) are implemented. Steps 1d and restact#213 are not.

Driven by restact#292 (strict binding does not protect an ancestor nobody has created yet),
restact#213 (may an entity owner shadow an inherited verb?) and a downstream report of the same
family, measured in a production consumer. D8 fixes restact#370 (same-level precedence depends on deploy order).
Amends ADR-0113 D7 and its `implicit` boot warning, ADR-0079 residuals 2 and 4, ADR-0062's
prefix-squatting residual, ADR-0031 §4 "Not covered", ADR-0030 (coupled `DELETE`, D6), ADR-0111
(the reown selection, D6) and ADR-0029.

Feature token: `ancestor-creation-guard` (provisional name), advertised exactly when the guard is
on (D5). Command: `restactd audit ancestry` (D11, amended by ADR-0124). The operator exemption reuses
`RESTACT_ADMIN_REOWN` (D1). Sealing (D10, token `verb-sealing`) is not accepted by this ADR and
moves to its own proposed ADR.

## Context

**The hijack (#292).** Under `strict`, the binding gate (`management::object_binding_gate_decide`)
tests the owner of a route's deepest concrete ancestor only when that ancestor exists. Measured:
alice `PUT /v1/ws/1` (204); bob `PUT /v1/ws` (204), so bob owns the ancestor; bob deploys `ws:get`
with `exec=public` (201); alice's `GET /v1/ws/1` returns bob's output. Accessor dispatch
(`server/dispatch.rs`, `accessor_for_method`; ADR-0031/0037) walks the ancestry and invokes the
resolved verb as the caller, so alice's own PUT/PATCH/DELETE on `ws/1` runs bob's code with alice's
authority.

Accessors are one consumer of ancestor authority. Every one of these reaches a descendant from a
path prefix, and all of them are open to whoever creates the prefix first:

| Consumer | What the ancestor's owner gets over a descendant |
|---|---|
| Inherited verbs and accessors (ADR-0029, ADR-0031/0037) | Their code runs on the descendant with the caller's authority, including the owner's own requests. |
| Lifecycle hooks (ADR-0035/0039; `resolve_def`, `wasm_exec.rs` ~458) | They see every write to the descendant and run under the hook owner's authority (the restact#307 metadata leak). |
| Declared data properties (ADR-0112, ADR-0031 `inherit`) | They can narrow, hide, mark `final` or inject inherited values across the declaration's reach. |
| Governing anchors (ADR-0062) | `inherit:true` governs policy-less descendants absolutely, and under `governed-creation` a squatter's creating write may carry that anchor. |
| Typed connectors (`llm`, ADR-0095) | An inherited action runs as the caller, so it may spend from any connector the caller may read. |

ADR-0031 §4 makes root-scope accessors and hooks operator-only. ADR-0113 D7, ADR-0079 residual 2,
ADR-0062 and ADR-0085 each record the non-root case as open and say "seed your roots". The host
does not enforce that.

**The shadow (#213).** An entity owner may deploy a more specific definition over an inherited one
on their own object (`ws/1:pageView` over `ws/{id}:pageView`). On a shared object, a visitor who
invokes `pageView` runs the owner's substitute with the visitor's authority. ADR-0079 left open
whether shadowing should need the ancestor definition's authority. ADR-0060 had already rejected
ancestor-resolved gating of new keys because it breaks override-on-your-own-object.

**A precedence defect found while designing this (restact#370).** `registry::specificity` counts
literal segments, and its comment claims that a same-level tie is impossible. It is possible:
`ws/1/{id}/{id}` and `ws/{id}/pages/{id}` both match `ws/1/pages/c1`, both have two literals, and
they are different patterns. `most_specific` uses `max_by_key`, which returns the last maximum, so
the winner is the later entry in the registry's `Vec`: deploy order inside a running process, and
route-sorted order after a restart or an isolation-worker rebuild (`deployments()` sorts by route;
PostgreSQL sorts under the database collation, `pg/store.rs:173`, while Mem and Fs sort bytewise).
Under `RESTACT_ISOLATION=process` the parent and the worker can therefore resolve different verbs
for one request. The parent authorizes nothing: the worker decides existence, kind, policy,
run-as, limits and the delegation pause. When the two disagree, the worker's verb runs, while the
response headers and CSP (`invoke.rs:546-591`), telemetry, OPTIONS `Allow` and discovery's `kind`
describe the parent's verb. Over MCP, a kind mismatch returns 405. Hooks triggered from the data
plane resolve and run in the parent (`wasm_exec.rs:531-543`). This was found by reading the code
and has not been reproduced. The draft's own wording disagrees with itself ("segment by segment"
vs. "the most literal segments wins"). It matters here because literal counting also lets a
shallower owner outrank a deeper owner's multi-wildcard definition, which is a shadowing question.

**Threat model.** The attacker is an authenticated principal who can create objects, deploy verbs
and choose path names, possibly through a verb that someone else invokes. The goal is to put the
attacker's code, policy or declarations into the resolution path of objects owned by someone else.
The defender is the owner of an existing object, plus every visitor who acts on that object.

## Decisions

### Phase 1: the ancestor-creation guard

- **D1 — The rule.** When the guard applies (D2), a write by principal P that would create object
  X is refused if any stored object strictly below X (path prefix `X/`) is owned by a principal
  other than P, or, under a coupled mode, if a definition anchored at X or below is (D3). On a host
  with auth configured, a descendant that is ownerless, or owned by the anonymous identity, is
  foreign to every writer. Only the operator exemption overrides that. Owners are compared by type,
  never by string, and nothing is coalesced to `'anonymous'`.

  The only exemption is the operator, and only on a direct request. A write made by a verb or hook
  the operator caused, including a run-as-caller verb the operator invoked, gets no exemption.
  Without that limit, any uploaded verb the operator runs could use the exemption.
  - **Who the operator is.** The subjects named by `RESTACT_ADMIN_REOWN`'s `sub:`-only matchers
    (`parse_reown_matchers`). If the variable is unset, nothing is exempt. The exemption never
    comes from a role, group, scope, claim, `public` or `owner` matcher.
  - **What "direct" means.** A direct request is the request's own write, performed by the server
    at a data-plane write or at a deploy/auto-create entry. No verb frame is ever direct: not wasm,
    script, native verb, embedder route or hook. An operator write that accessor dispatch turns
    into a verb call is therefore not exempt.
  - **The predicate.** `operator_exempt = reown_sub_match && sub_scope.is_none() &&
    delegation.is_none()`. It is computed once, at the data-plane write and deploy/auto-create edges.
  - **The request signal.** The reference host also requires an explicit request signal on the
    operator's request: the header `X-Restact-Operator-Exempt: ancestor-claim`, together with a
    `RESTACT_ADMIN_REOWN` subject. A delegated or sub-scoped token, the bridge, and any verb,
    accessor or hook write are never exempt, signal or not. Without it, an operator's create is refused like anyone else's, and the
    operator-log line says the REOWN subject was refused because the signal was absent. The signal
    is a reference-host mechanism: not a draft requirement (the draft's exemption is a MAY, and a
    host that exempts in fewer cases stays conformant) and not registered. It is named so that no
    bridge or SDK sends it by default, is kept out of restact-mcp's forwarded header set
    (`mcp/src/host.rs:555-568`), and is documented beside `RESTACT_ADMIN_REOWN`.
  - **How the result travels.** It reaches the one creation-admission function (D2) as the origin
    enum `Request { operator_exempt }` versus `VerbFrame`, and `VerbFrame` carries no exempt field.
    Every verb frame passes `VerbFrame`. The result is never a `Principal` field and never
    thread-local, and it is never derived in the exec, store or worker path.
  - **Bootstrap** passes `false` and follows ADR-0085 D3's degrade path. `ensure_backing_object`
    prints a boot `warning:` instead of discarding the result.
  - **An accessor-bound path.** Accessor dispatch makes the operator's write a verb write, so
    create the intermediate object before binding the accessor, or seed with
    `RESTACT_ACCESSOR_DISPATCH=off`.
  - **Orphan definitions.** The operator exemption does not cover an *orphan* definition, one whose
    anchor object is absent or owned by someone other than the definition's owner. A definition
    whose anchor exists and is owned by its owner is covered as its anchor object is.
  - **Logged.** Each exempted create goes to the operator log with its path and subject, escaped per
    ADR-0100 ruling 9: `ancestor-claim: exempt create of 'X' by sub:ops-1`.
  - **Ordering.** The exemption ships after restact#285's fix (the root-scope operator gate refuses delegated tokens).
  - **Tests.** In `scripts/object-binding-test.sh`, on both backends: an operator's direct create
    fires an `onCreate` hook whose own creating write is refused; a delegated, a sub-scoped and an
    accessor-dispatched operator write are each refused; an operator's bearer invokes an action
    whose `set-at` creates above a foreign object, and gets `ancestor-claim`; with the signal, a
    direct operator create is admitted and logs `exempt create`, and without it the same create is
    refused. A unit test uses a bearer whose `sub` is `anonymous`: ownerless and anonymous-owned
    descendants stay foreign to it. The conformance check on `conf-operator` asserts only the MUST
    NOT side: a delegated, sub-scoped or verb-frame operator write is refused.

  The invariant holds wherever the guard applies (D2). **No object may be created above an
  existing object owned by another principal, except by an operator act on a direct request.** An
  ownerless or anonymous-owned object counts as another principal's. Ancestor authority over an
  object means owning an object above it or, under a coupled mode, a definition anchored above it.
  Once an object exists, the set of principals with ancestor authority over it grows only by that
  object's owner's own act, or by an operator act on a direct request. The only exceptions are
  H7b, a descendant committed between X's probe and X's commit, and H8 on Fs while it stands.
  Under a coupled mode, deletion and reown never leave a definition holding authority its anchor
  no longer grants (D6). Creating an object under an existing ancestor accepts that ancestor's
  owner as a class owner, the class/instance model of ADR-0029 and ADR-0079.

- **D2 — Scope.** The guard applies when the resolved binding mode is coupled (`auto-create` or
  `strict`) or when policy inheritance (`object-policy-inheritance`) is on, because only then does
  owning an ancestor carry authority over descendants. Under `implicit` with inheritance off, anyone
  may already deploy anywhere, so the guard would close nothing.
  - **The switch.** The server computes `ancestry_guard = auth_configured && (binding coupled ||
    inheritance on)` once, stores it on `AppState`, and passes it to every isolation worker
    explicitly, as `RESTACT_DELEGATION` is passed. A worker never derives either half. With no
    authentication configured, every writer is the same principal, so the rule is vacuous and the guard is skipped.
    - The worker is spawned without `RESTACT_JWT_SECRET` (`process_exec.rs:297`). If it re-derived
      ADR-0113's default, it would resolve `implicit` and switch the guard off. The flag is passed
      like `RESTACT_DELEGATION` (`:302`).
    - The two halves are the resolved mode and the flag (`object_binding.is_coupled() ||
      policy_inheritance`), never the advertised `object-binding` token.
    - Test cells on an HS256-only host with the binding mode unset, under
      `RESTACT_ISOLATION=process`: a verb-tier `set-at` and a bound `set` above a foreign object
      each return 409, at both consistency levels.
  - **Sites.** It applies at every creating site: the six `check_creation_gate` sites listed in
    ADR-0085 D3 (`write_object_props_pre`, `object_put_blob`, the buffered bound `object.set`
    commit, `persist_atomic`, `buffer_foreign_set`, `secret_mount_put`) and the `auto-create`
    binding gate.
  - **What counts as creating.** A creating write is one where the object had no stored state
    before this write. Each creating site computes that value once, under the object lock, as
    `fresh.is_empty()`. That is the local it already uses to stamp `$owner` and provenance
    (`data.rs:1279`/`:1375`, `:1462`; `wasm_exec.rs:879`, `:1160`), and the site passes that same
    local to the creation-admission function as `creates`. The guard never derives creation for
    itself, whether from `$owner` absence or any other test. `secret_mount_put` is the one site
    whose own local is "`$owner` absent" (`data.rs:585`). It passes `fresh.is_empty()`, and its
    `$owner` stamping of a legacy ownerless slot (`:669`, against ADR-0111 D1) stays the
    separately filed issue. Test: A-engineer-3's cell, an update to an existing ownerless object
    that has a foreign descendant succeeds, at each of the five sites.
  - **Auto-create.** Checked before the deploy, and a materialization failure after the deploy
    rolls the deploy back and returns that error. This replaces the warn-only path at
    `management.rs:1026`, which would let a verb exist above foreign objects without its object,
    and closes restact#371 in the same change.
  - **One admission function.** Every creating site calls one engine creation-admission function
    with an explicit origin (D1). A later parent-authority rule (H2) plugs into the same function.
  - **Placement.** The function runs after the site's complete write authorization, immediately
    before commit and inside the object lock: after authentication, M3 and the governed-creation
    gate; after `check_object_write`; after `connector_birth_refusal` (`data.rs:1337`, `:1358`;
    blob `:1472`, `:1506`); and after the size checks. A caller that the anchor refuses still sees
    the anchor's 403/404 (ADR-0085), and the guard's 409 is reached only by a caller who could
    otherwise have created the object.
  - **Verb-tier refusals.**
    - A bound `object.set` that would create the bound object runs the guard at the call, in the
      `pending_create` branch: once per invocation, with the result cached in the frame's buffer.
      It fails with the guest-visible `invocation-error` `ancestor-claim`.
    - `set-at` and `buffer_foreign_set` already refuse at the call.
    - Commit-time re-checks are a race backstop only (ADR-0087 R1). A commit-time refusal discards
      the invocation's writes (ADR-0046) and emits `warning: ancestry guard discarded …`, which is
      tested in `object-binding-test.sh`.
    - Test cell: a JS verb's uncaught `obj.set` refusal produces a caller-visible
      `409 ancestor-claim`. The same cell also runs through accessor dispatch.

- **D3 — The probe.** One `Store` method:
  `probe_foreign_descendant(prefix, owner, bound) -> io::Result<Probe>`, where
  `Probe = None | Foreign { path, owner } | BoundReached`. `Err` (an `io::Error`) refuses as a store error. `Foreign`
  and `BoundReached` both refuse, in the one caller-visible form of D4, and the operator log names
  the cause: the foreign path and its owner, or K and the prefix. Ownerless counts as foreign by
  type. Every store overrides it (the trait has no default walk, so a new store fails closed); Mem and Fs implement it as a paged `query(X/)` walk with early exit. PostgreSQL overrides
  it with the bounded statement below, whose results map one to one: no row is `None`, an
  `is_foreign` row is `Foreign`, and the `n = $4` row is `BoundReached`. The override also returns
  the foreign row's path and owner for the log line. Fs reads the write path's fresh index, and an
  unreadable or corrupt `objects.json` is an error, never an empty index; the remaining gap is residual H8. K is a host constant
  (10,000), validated by the bench, and the visited count goes on the write span.
  - **Errors.** A probe error refuses the write as a store error (503, as restact#205 renders store
    errors). It is never read as "no foreign descendant".
  - **What it reads.** The store, never a worker's per-invocation snapshot. `@`-prefixed internal
    keys are outside the user namespace and never match.
  - **Owners by type.** On every backend, a row with no `$owner`, or owned by the anonymous
    identity, is foreign, including to a writer whose `sub` is the string `anonymous`. D1's
    `sub = anonymous` unit test runs against every backend, the PostgreSQL statement's `$3`
    binding included.
  - **Definitions, coupled modes only.** Under a coupled mode, the probe also counts as foreign
    every non-native definition anchored at X or below X whose owner (`dv.policy.owner`) is not P.
    It lists them from the store beside the store probe (see the 2026-10-27 amendment) and
    excludes `is_native` entries. It runs only while the guard is active, and it counts toward K.
    Test cells: a foreign orphan below X refuses creation; under `implicit` plus inheritance, a foreign pattern does not refuse it.
  - **One anchor function.** Every consumer of "anchor" uses `registry::concrete_ancestor`
    (`registry.rs:547`): the binding gate, the coupled-`DELETE` cascade (D6), this probe, the reown
    selection (D6) and audit item 3. There is no second anchor definition. (A
    `Registry::anchored_under(prefix)` built on it is a suggested shape, not a decision.)
  - **PostgreSQL.** The statement is the board's bounded form (A-engineer-r1-1), with the foreign
    row's path and owner added to the select list for the log line:

    ```sql
    SELECT n, is_foreign, object_path, owner FROM (SELECT row_number() OVER () AS n, object_path, attrs->>'$owner' AS owner, (attrs->>'$owner') IS DISTINCT FROM $3 AS is_foreign FROM (SELECT object_path, attrs FROM object_attrs WHERE object_path ~>=~ $1 AND object_path ~<~ $2 ORDER BY object_path USING ~<~ LIMIT $4) s) w WHERE is_foreign OR n = $4 ORDER BY n LIMIT 1
    ```

    The two added columns are carried through the subqueries and change nothing else; the
    plan-shape test pins the statement the store actually issues, and checks the bounded index walk
    against a literal-parameter plan as well as a generic one. `$1 = X + "/"` and
    `$2 = X + "0"` (`0` follows `/`), both computed in Rust. `$3` is P's subject; when the probe's
    `owner` argument is `None`, the comparison is a literal `true`. `$4 = K`.

    Use the bytewise pattern operators, ordered by the same operator class. A plain `>=`/`<` range
    compares under the database collation and fails open. An escaped `LIKE` seq-scans under a
    generic plan. Without the `ORDER BY`, the planner may seq-scan precisely when P's own rows fill
    the prefix. The `object_attrs_path_pattern` (`text_pattern_ops`) index serves the range.

    Tests, named `pg_a_ancestry_*` so that CI's filter (`ci.yml:498`) runs them under
    `RESTACT_TEST_REQUIRE_PG=1`:
    - collation rows on the stock `postgres:16` image: the foreign descendants `1`, `A`, `-x`,
      ` x`, `.x`, `é`, `~`, `1/2`, `%`, `_` and `\`, plus `WS/a`, `ws-a` and `ws/zeta`;
    - an ownerless row counts as foreign;
    - plan shape: seed about 20k rows server-side (`INSERT … SELECT generate_series`), run
      `ANALYZE`, then run the issued statement through `EXPLAIN (FORMAT JSON)`, once as a literal
      execution and once under `plan_cache_mode = force_generic_plan`. Assert both an Index Scan
      with the range in `Index Cond` and the index name `object_attrs_path_pattern`. A primary-key
      walk is also an "Index Scan", so a test that checks only the node type would pass it.
    - Any latency assertion pins `synchronize_seqscans = off`.
  - **The bound.** The walk visits at most K rows, and registry definitions count toward K. The
    step-1b-i bench sets K's value on Mem, Fs and PG, starting at 10,000, and this ADR records the
    result. K becomes an env var only on evidence. At the bound the write is refused exactly as a
    found claim is: 409, `ancestor-claim` and the one detail text (D4). Nothing the caller can see
    distinguishes the two outcomes; the operator log names the cause. The write span carries the
    visited count. CI asserts only deterministic quantities on each backend: the plan shape, and
    rows visited ≤ K on a seeded prefix of K+1 of the writer's own rows. It asserts no latency.
    The two `#[ignore]` benches (`probe_bench_ten_thousand_own_rows`, `pg_a_ancestry_bench_*`) time
    one probe over a prefix of exactly K = 10,000 own rows, so the walk runs to the bound. Measured
    2026-10-26: Mem 97 ms, Fs 342 ms, PostgreSQL 41 ms. K stays 10,000 and is not an env var.
    The bound's form is not mixed with a distinct refusal for some bounds (Q7), so the covering
    index on `((attrs->>'$owner'), object_path text_pattern_ops)` is not needed.
  - **Cost.** Creating a leaf, the common case, costs one empty seek. Otherwise the walk visits P's
    own descendants of X in path order until the first foreign row or definition, or until K. A
    principal with K or more own descendants under an absent X needs the operator to create X
    (Consequences). Another principal cannot make P's probe more expensive, because only P's own
    rows are walked before the first foreign one. P can make its own probe slower, up to K, and the
    timing of that walk is residual H4b. The walk also ends by the writing caller's deadline (a verb
    frame's wall, the tree's, a worker's or the request's): a read that runs past it refuses the write as
    `timeout` (504), not as a store error or a claim, and a verb's guest cannot catch it. The depth concern raised on #292 (`/a/r/e/a/l/l/y/...`)
    applies to option (b) below, not to this probe.
  - **No ancestor locking.** A race in which P's probe of `X` passes while Q creates `X/d` lets
    Q's object land under P's new `X`. The result is the same as if P had created X a moment
    earlier and Q had then created under it. P gains nothing beyond the prospective claim in
    residual H2, so no subtree lock is taken. This holds for both executor backends and across
    PostgreSQL nodes. The window is residual H7b.

- **D4 — The refusal.** `409` with the new `restact_code` `ancestor-claim`. The detail of every
  `ancestor-claim` refusal is exactly:

  > cannot create 'X': objects or verb definitions at or below it might belong to another
  > principal, and an object cannot be created above anything another principal owns. This is not
  > retryable: resubmitting the request unchanged will not succeed. Create the object at a different
  > path, or ask the host operator to create 'X'.

  - One text serves every site, every caller, both causes (something foreign found, or the bound
    reached) and every binding mode. X is escaped per ADR-0100 ruling 9. The detail never names a
    descendant, a definition or an owner.
  - At the verb tier, the same text is the `invocation-error` message and the code is the same
    string, so WIT does not change (`invocation-error` is a `{code, message}` record). A verb sees
    the code at the sites that refuse at call time: `set-at`, `buffer_foreign_set` and the bound
    `object.set` pre-check (D2).
  - The strict `object-binding` detail (`management.rs:385`) adds that creating the object may
    itself be refused with `ancestor-claim`.
  - `restact_status` (`host/src/http_util.rs:111-211`) gains `"ancestor-claim" => 409`, with a
    unit test, so the data plane, a verb's propagated error, an isolation worker and the
    auto-create deploy all render the same status and code. Tested on both backends.
  - **Operator log.** One stable target, prefix `ancestor-claim:`, every field escaped per ADR-0100
    ruling 9. The lines go to the operator log only, never to a response, a guest-visible error or
    a span attribute.
    - A claim: `ancestor-claim: refused create of 'ws/1/agents/b' by agent:1:b at <site>: first foreign object 'ws/1/agents/b/counters' owned by user:alice`
      (the kind is `object` or `definition`).
    - The bound: `ancestor-claim: refused create of 'X' by <sub> at <site>: check limit reached (<K> own objects and definitions visited, none foreign)`.
    - An exemption as in D1. An ownerless owner logs as `(none)`. One test pins all of these lines.
  - The refusal is a one-bit oracle (something at or below X may belong to someone else; H4). It
    is weaker than oracles that already exist: a data-plane PUT returns 201 or 403 depending on
    whether the target exists, and strict deploy returns 409 or 403 for the same reason.

- **D5 — Discovery.** The host advertises `ancestor-creation-guard` from the same `ancestry_guard`
  field that switches the guard on (D2). It is never keyed on the `object-binding` token, and it is
  not advertised where the guard is skipped, which includes a host with no authentication. The
  draft makes it REQUIRED, on a server with authentication configured, whenever the advertised
  object-binding mode is `auto-create` or `strict` or the server advertises
  `object-policy-inheritance` (the ADR-0110 `verb-subscriptions-read-gate` precedent).
  - **The `object-binding` advertisement.** The reference host advertises `object-binding`
    unconditionally (`discovery.rs:96`), while its registry row (`feature-tokens.md:57`) says a
    coupled mode is in force. That divergence is tracked as a separate issue, #388, and is resolved
    toward the registry outside the phase-1 diff. Until it is, the companion sentence on the
    `object-binding` row does not hold on an authenticated `implicit` host without inheritance.
  - **Older servers.** A client that needs the guarantee from a server that does not advertise
    `ancestor-creation-guard` can check each ancestor's creator through `?meta=provenance` where
    `object-provenance` is advertised. This is advice, not a requirement. restact-mcp's
    `host_features` result and its startup log flag a host that lacks the token while its
    `service.objectBinding` is `auto-create` or `strict`, or while it advertises
    `object-policy-inheritance`. The flag is never keyed on the `object-binding` token. There is no
    501 path, because a client never asks for the guard.
  - **Conformance.** A two-principal check gated on the token and on `RESTACT_TOKEN_ALICE`/`BOB`,
    which the runner already reads for `authz_checks`, plus the exemption's MUST NOT side with
    `RESTACT_TOKEN_OPERATOR` (D1). After step 0, the process-isolation leg of
    `scripts/conformance-test.sh` sets `RESTACT_POLICY_INHERITANCE=1` and adds
    `ancestor-creation-guard` to `RESTACT_CONFORMANCE_REQUIRE_FEATURES`, so the check cannot
    silently skip. The in-process leg keeps the baseline posture. There is no third conformance
    leg.
  - **Worker switch.** A process-isolation worker refuses to start without `RESTACT_ANCESTRY_GUARD`.
  - **Boot posture line.** One line beside `object binding:` (`server/serve.rs`), in one of these forms:
    - `ancestor-creation guard: on (strict binding, policy inheritance on); operator exemption: [sub:ops-1] (RESTACT_ADMIN_REOWN)`
    - `…; operator exemption: none (RESTACT_ADMIN_REOWN unset)`
    - `ancestor-creation guard: off (no authentication configured)`
    - `ancestor-creation guard: off (implicit binding, policy inheritance off)`

    The REOWN boot line (`server/serve.rs`) and its `docs/configuration.md` row say that REOWN also
    carries this ADR's direct-create exemption. ADR-0113's `implicit` warning adds that the guard
    is off.

- **D6 — Dispatch needs no consent check.** Accessor, inherited-verb and hook dispatch from an
  ancestor stay as they are. They do not have to be owned by, or consented to by, the
  descendant's owner at dispatch time. Consent is given at creation (D1). This keeps the
  collection owner's validator (`notes:update` over users' `notes/*`) working, which is the main
  reason accessors exist.

  Its companion rule: **definitions never outlive their anchor's ownership.** A definition's
  anchor is `registry::concrete_ancestor(route)`, the function the coupled deploy gate already uses
  (`management.rs:350`).
  - **Deleting the anchor (amends ADR-0030).** A coupled `DELETE /v1/X` also removes every
    definition anchored at X, store-listed, under ADR-0030's fail-closed precheck (step 1c,
    restact#373, implemented). The cascade is the plain rule, not gated on a token.
  - **Creating above a definition.** The probe counts foreign definitions (D3).
  - **The exemption.** It does not cover an orphan definition (D1).
  - **Auto-create.** A failed materialization rolls the deploy back (D2).
  - **Reowning the anchor (amends ADR-0111).** A reown without `subtree` also selects stored
    deployments anchored at `path` (`registry::concrete_ancestor(route) == path`).
  - **Orphans from before the upgrade** are residual H1b.
  - **The escape for an orphan anchored at an absent X:** `POST /admin/reown` with `subtree: true`
    to the intended owner, then create X, then delete or keep the definitions. Extending
    `operator_root_delete` to orphans is optional.
  - **Tests.** The nine-step F2 sequence (security-r1) in `object-binding-test.sh`, on both
    backends, in-process and under `RESTACT_ISOLATION=process`, plus D3's two definition cells.

- **D7 — Off-switch.** No dedicated environment variable. The guard is off exactly when its
  premise is gone (D2): no authentication configured, or an explicit
  `RESTACT_OBJECT_BINDING=implicit` with inheritance off, which already boots with ADR-0113's
  warning. To create an ancestor above other principals' objects on purpose, use the operator
  (D1). If `RESTACT_ADMIN_REOWN` is unset, there is no operator and only the descendants' owner can
  create above them.

### Precedence and shadowing

- **D8 — Same-level precedence follows the literal prefix (amends ADR-0029).** Among same-level
  candidates, compare the patterns segment by segment from the left. At the first segment where one
  pattern has a literal and the other a wildcard, the literal wins. ADR-0052's "uploaded beats a
  native default" still breaks ties at the same pattern. For the two segment kinds that exist, a
  literal and a single-segment wildcard, this order is total: two distinct same-length patterns
  that match one path differ in that way somewhere, so the result never depends on registry order.
  A new kind of wildcard would need the rule revisited. In both executor backends it removes the
  defect described in Context.

  Under a coupled mode, a pattern's leading literals are the path of its concrete ancestor, so
  **at any level the definition bound to the deeper owner's object wins**. A shallower owner can
  still reach deeper levels with wildcards, and depth still dominates across levels. That much is
  the class model. What a shallower owner can no longer do is outrank a deeper owner's definition
  at the same level by adding literals after a wildcard. Applies to verb, accessor, hook and
  declared-property resolution (`registry.rs` lines 229, 244, 271, 310, 460).

  This holds per verb name. Accessor dispatch first applies the method's name preference
  (ADR-0037), so a preferred-name candidate at any depth precedes it; and a principal who creates
  inside another's subtree (H2) can become the deeper owner. D8 does not depend on D1. D10 depends
  on D8.
  - **No token.** Precedence is core, this is a -00 draft, the old text contradicted itself, and
    the audit (D11) lists the pairs that change.
  - **Overlaps stay legal.** Refusing an overlapping pattern at deploy was rejected: stored pairs
    still need an order, and under coupled modes a lower anchor's owner would gain a veto over a
    higher one's deploys.
  - **Sequencing.** Step 1a (restact#370) is D8 itself, so operators meet one precedence change
    and one audit. Its tests cover both deploy orders × {in-process, isolation, after restart},
    with the same, left-to-right winner in all six cells.
  - **Conformance.** Step 1a adds CORE/RES-05: a crossed pair deployed in both orders, and after a
    redeploy, resolves to the same winner, the left-to-right one.
  - **Parity cell.** For a crossed same-level pair deployed in both orders, the in-process host, a
    rebuilt node (`reload_all`), a `RESTACT_ISOLATION=process` worker, discovery's `kind` and the
    facet's `resolve_kind` all name the same verb. It lands with step 1a. The "after restart"
    cells also run on PostgreSQL, which orders `deployments` under the database collation, and a
    hook is part of the cell, because data-plane hooks resolve in the parent.
  - **Corrections in the same change.** ADR-0029's "No genuine ties" paragraph, the
    `registry.rs:585-592` and `:597-600` comments, and restact-specs `concepts.md:91`. Natives
    registered through `HostBuilder` are included in the audit. restact-mcp's `kind_for_route` adopts
    the D8 order.

- **D9 — The shadowing rule (answers #213).** An object's owner may shadow an inherited
  definition on their own object without the ancestor definition's authority. Customization is
  the class/instance model, and ADR-0060 already rejected the alternative. The ADR records the
  hazard honestly: a visitor who invokes a verb on someone else's object runs code chosen by that
  object's owner, with the visitor's authority. A shadow makes that substitution invisible. ADR-0079
  pointed to `runs_as=owner` on the engine verb as the mitigation, but that does not touch the
  shadow, which is a different definition. The visitor's mitigation is to invoke through a
  read-only delegated grant (ADR-0109), which admits only function invocations, so a shadow it
  reaches can return false output but cannot change state or spend from a typed connector. On the
  reference host a path-scoped sub-token runs no verb at all, accessors included, and reads only
  the stored representation (`sub_tokens.rs:11-40`, `server/dispatch.rs`). So for a reader it bypasses a
  shadow accessor entirely.

### Phase 2: sealing (not accepted by this ADR)

- **D10 — Opt-in sealing (`verb-sealing`).** Not accepted by this ADR. It moves to its own proposed
  ADR, and none of its text goes into the phase-1 restact-specs PR. The draft text below, with
  these points, is the intent that ADR starts from:
  - **Interface.** A seal (reference profile `sealed=1`) is set and cleared through the deployment
    declaration on the owner's deploy or replacement, as `runs_as=owner` is.
  - **Rule.** Taking the matching candidates from lowest precedence to highest, the first sealed
    one fixes its owner S. Every higher-precedence candidate owned by anyone other than S is
    ineligible, and the highest eligible one wins, so the class owner can still specialize its own
    definitions. The check at resolution is authoritative, because a seal may be added after a
    shadow exists; the deploy-time `409 verb-sealed` tells the deployer why.
  - **Cost.** A per-verb-name count of sealed entries keeps today's early-return walk when none
    exist.
  - **Interactions.** Sealing applies to verbs, accessors and hooks: it is how a class owner makes
    a validator or an audit hook impossible to bypass on its instances. Declared-property
    resolution is unchanged, since ADR-0112 already allows only narrowing. Sealing lets a class
    owner withdraw instance customization after the fact; that is the consent given by creating
    under the ancestor.
  - **Order.** It depends on D1, because without the guard a squatter's seal would make the hijack
    impossible to override, and on D8's order.
  - **Off-switch.** `RESTACT_VERB_SEALING=off` withdraws the token, refuses new `sealed`
    declarations (`501 unsupported-feature`), ignores stored seals, and boots with a warning that
    gives the number of seals it is ignoring.
  - **Older servers.** An older server would deploy a sealed verb unsealed and say nothing, which is
    why the client MUST NOT below exists.
  - **Registry.** `verb-sealing` is registered as `reserved`, if it is registered at all, until
    phase 2 is implemented and tested.
  - **Review inputs:** the Architect's accessor-preference and guard-only conditions (arch-12),
    Security's phase-2 preconditions (sec-9), the AI Expert's delegated-stamping rule (ai-10), and
    the DX Expert's question whether `RESTACT_VERB_SEALING=off` earns its place.

  > **Sealed definitions (OPTIONAL, feature `verb-sealing`).** A definition's owner MAY declare it
  > sealed. When a sealed definition matches, every definition that would otherwise take precedence
  > over it and is owned by a different principal is ineligible, and resolution proceeds among the
  > eligible definitions. Only the definition's owner may set or clear the seal; a replacement by
  > anyone else, a replacement of the code alone and a rollback preserve it. A server MUST apply the
  > rule at resolution and SHOULD also refuse at deployment a definition the rule would make
  > ineligible (`409`, `verb-sealed`). A server that implements sealing but does not advertise the
  > token MUST refuse a sealed declaration (`501`). A client MUST NOT request a seal from a server
  > that does not advertise the token.

  It also adds a `verb-sealed` §Errors row (409, "a sealed definition makes the deployed
  definition ineligible"), `sealed` in the §deployment declaration list and the verb's `meta`, and
  an x-restact descriptor field (`sealed: boolean`, a `$defs` addition). No verb-property-name row
  is needed, because the seal is a declaration and not a property.

### Migration

- **D11 — Forward-only, with an audit.** No existing object, verb or owner is refused, removed or
  re-owned at upgrade. A read-only audit lists what the upgrade would leave in place.
  - **How it runs** (amended by ADR-0124 D1). `restactd audit ancestry` audits
    the store and exits, with no listener and no serve-and-audit mode, and prints `ancestry-audit:`
    lines. It never creates or stamps a store.
  - **Exit codes.** 0, no findings; 3, findings; 1, the audit could not complete, including a data
    directory that holds `RESTORE-IN-PROGRESS.json`; 2, usage, or a data directory that is missing,
    empty or without a `format.json` naming a format the binary reads.
  - **Beside a live server.** It opens the store as the isolation worker does (on PG without
    migrations, `pg::connect_worker`; on Fs with no data-directory lock, ADR-0125 D1) and writes no
    object, so it can run as a one-off container, Job or `docker run` while the previous binary
    still serves. That gives operators D8's flips before D8's order serves traffic: run the new
    binary's audit before that binary serves. On PG, run it from one node or one Job.
  - **Items.**
    1. Claims: each ancestor A that has at least one descendant owned by someone else, found with
       the guard's own probe (D3), which also catches pre-auth `anonymous` owners. Operator-matched
       owners are marked exempt. A is classed `after` when its `$provenance.created.at` is later
       than the descendant's, `before` when earlier, or `unknown` when either side has no
       provenance or both fall in the same second. The classification is advisory, since it rests
       on wall-clock times.
    2. Precedence flips: each same-level pattern pair whose winner changes, reporting the
       deploy-order, route-order and D8 winners. Natives are included.
    3. Orphan definitions: every definition whose anchor object is absent or owned by someone other
       than the definition's owner.
  - **Counting rules** (restact#392). An operator-exempt ancestor is listed as `exempt` and left out of the claim count and the exit code, since an operator-owned ancestor is by design no squat. The class compares the ancestor's stamp with every foreign descendant's: `after` when later than all, `before` when earlier than all, else `unknown` (a mix, the same second, a missing stamp). A pair is listed when the replaced rule (literal count, ties left to registry order) does not fix the D8 winner; the route-order winner is the later route in the sorted manifest. Claims and orphans are in scope only when the audit's own environment turns the guard on (D2: authentication configured, and a coupled binding mode or `RESTACT_POLICY_INHERITANCE`, computed with the server's own parsing); orphans only under a coupled mode (D3); with the guard off one `ancestry-audit:` note says so and neither is listed or counted. Precedence changes are always listed and counted. State that this host's startup bootstrap writes (the backing objects, `docs/<stem>` with exactly `{document, title}`, and the bootstrap verbs whose stored record equals what the bootstrap deploy writes: route, file hash, kind, limits, allowed calls, policy, grants, produces, runs-as and paused flags, with no declared data property; read from the same environment the server reads) is listed as class `host-bootstrap` and not counted; the match is exact, so an extra anonymous object, an edited doc, a verb bootstrap did not deploy or deployed differently, a different hash or an unreadable file is counted. The audit mints and checks no page token and creates nothing. The boot line is a stderr `warning:` event printed after serving starts, once the count finishes.
  - **Line format.** A finding names the ancestor and its owner, its class, the descendant count,
    the number of other owners, what it hosts (bound verbs, hooks, declarations or an anchor) and
    the remediation call. The run ends with
    `ancestry-audit: done (<claims> claimed ancestors, <pairs> precedence changes, <orphans> orphan definitions)`.
  - **When serving,** the host prints one boot line, counted off the serving path after the listener is bound, from the registry alone and only when N > 0: `warning: N same-level pattern pairs resolve differently since ADR-0118; run restactd audit ancestry to list them`.
  - **Remediation** uses existing tools: `POST /admin/reown` on A (ADR-0111 pauses hooks and
    withdraws runs-as-owner), deleting the reaching verbs, or accepting the pair. An orphan
    definition is reowned with `subtree: true`, or with a plain reown of its anchor path, which
    also selects the deployments anchored there (D6).
  - **Test.** In `object-binding-test.sh`: exit 3 on a seeded claim, exit 0 on a clean store.
  - **Runbook.** `docs/configuration.md` gains "Recovering from `ancestor-claim`". It covers reading
    the operator-log line (D4); the three remedies (use a different path; the descendants' owners
    delete first; or the operator creates X directly, then reowns X, not `subtree`, to the intended
    owner); reowning with `subtree: true` for orphan definitions, and D6's escape for an orphan at
    an absent X; re-creating a deleted root (Consequences); that REOWN is the only exemption
    source; and the check limit: "A writer who owns 10,000 or more objects or verb definitions at
    or below an absent X is always refused at X, whatever else is there. The refusal reads the same
    as a claim; the operator log line says `check limit reached`. The remedy is the same: the
    operator creates X, then reowns X (not `subtree`) to the writer."

## Alternatives considered

**Q1. Who may create an ancestor above an existing object?**
- **(a) The guard (D1). Chosen.** One rule at one seam, closing every consumer. Costs: a probe on
  every creating write (one seek in the common case, at most K rows, one extra query on PG); the
  new 409 and token; the DoS-by-plant and oracle residuals; it does not undo existing squats.
- **(a') The guard plus an "owns any ancestor" fast path.** P could create X without the scan if P
  already owns some ancestor of X. Lost because it is unsafe. If P owns `ws` and Q owns `ws/1`,
  then P creating `ws/1/pages` adds a deeper literal prefix that beats Q's `ws/1/{id}/…`
  defences under D8. Owning an ancestor is not the same as having precedence. This rationale is
  re-argued, without relying on D8, from D1's invariant: when Q also owns `ws/1/pages/c1`, P's
  `ws/1/pages` would sit above Q's object, and D1 refuses it.
- **(b) Auto-create ancestors on every create (#292 option b).** Lost on cost and on meaning. It
  changes storage, listing and existence semantics. It needs a backfill. Deep paths create one
  object per level, the bound concern on #292. Whoever owns the placeholders decides everything: if
  they are caller-owned, the first creator owns everyone's class.
- **(c) Document it, or warn at boot when a strict host has no roots (#292 option c).** Closes
  nothing. The obligation already sits in four ADRs and `docs/configuration.md`.
- **(d) Parent must exist, as in WebDAV (RFC 4918 §9.7.1: PUT or MKCOL under a missing parent is
  409).** It would also close H2, but every client that creates leaves first would break. The
  parent's authority would then be needed to create a child, which needs a `create` policy action
  (H2 below).
- **(e) An allowlist of operator-configured creation roots.** It is coarse and was already weighed
  and set aside in ADR-0085.
- **(f) Admit a writer who owns X's nearest existing ancestor**, even above foreign objects. Left
  out of phase 1 (ballot B4-B, 5–1) and recorded as a design input to the parent-authority issue
  (H2), where consent from the owners below can be designed with the `create` action.

**Q2. Must ancestor dispatch be owned or consented to at dispatch time?**
- **Consent at creation (D1/D6). Chosen.** No cost per request.
- **Owner equality at dispatch.** An ancestor's accessor would run only for objects its owner also
  owns. Lost because it breaks collection validators, the reason accessors exist.
- **A per-object trust marker** (`$accessors: own|inherit`). It must default to `inherit` for
  compatibility, so it protects nobody by default. It adds a reserved attribute, a read on every
  dispatch and a spec change.

**Q3. Shadowing (#213).**
- **S1, owner may shadow (D9). Chosen.** S3, an opt-in seal (D10), goes to its own ADR.
- **S2, shadowing needs the ancestor's authority.** Ends customization, and ADR-0060 already
  rejected it.
- **S4, a server-wide no-overrides mode.** The operator would make one choice for every class, and
  it is too coarse: the class author is the one who knows.
- **S5, a client definition pin** (a request header naming the expected defining pattern, 412 on
  mismatch). Complementary and client-side, and it protects only clients that send it. It becomes
  a follow-up issue (H5).
- **S6, shadows run as their owner automatically.** It would turn every override into setuid code
  and overrides ADR-0044's explicit opt-in.
- **S7, a shadow runs with the intersection of caller and shadow-owner authority.** Principled,
  but it is new authority machinery on every override path.
- **Literal counting with a deterministic tiebreak** (the minimal fix for the D8 defect: literal
  count, then left-to-right literal-first, then is-uploaded). It removes the nondeterminism but
  keeps a shallower owner's ability to outrank a deeper owner's multi-wildcard definition. D8 costs
  a behaviour change for overlapping patterns, which audit item 2 lists.

**Q4. Discovery.** No token (the ADR-0111/0112 tightening precedent) would save a registry row,
but clients could not tell an old, claimable server from a new one, and a new 409 on data-plane
PUT is client-observable (the ADR-0085 precedent). An independent optional token would let a
coupled server skip the guard. The required companion token avoids both problems. Advertising it on
a host with no authentication, where the guard is skipped, was rejected (ballot B6-B): the token
would then promise a refusal the host never makes.

**Q5. Migration.** Refusing at boot when a claimed ancestor exists, or re-owning it automatically,
would be retroactive and destructive. An operator admin route
(`GET /v1/admin/ancestry-audit`, operator-only, delegated tokens refused) would avoid a restart,
at the cost of a new HTTP surface, a new auth path, OpenAPI entries and tests. A background audit
after the listener binds would add a second run mode, a full-store scan on a serving node and
duplicate runs across PostgreSQL replicas, and its test would have to scrape logs on a live host.
A one-shot run of the new binary, `restactd audit ancestry` (ADR-0124), is the smaller change: it
runs against the store, beside a live server, and reports by exit code. The route can follow if
operators ask for it.

**Q6. Off-switch.** A dedicated guard kill switch would make reopening #292 a one-line change, so
the guard has none beyond its premise (D7). A seeder allowlist (`RESTACT_ANCESTOR_CREATORS`) would
be narrower than making the seeder an operator, but it adds a second trusted-principal list, and
`RESTACT_ADMIN_REOWN`'s `sub:` matchers already name the operator (D1).

**Q7. What the caller sees at the probe's bound.** A distinct refusal at the bound (its own code or
detail) was rejected: the walk mixes the writer's rows with other principals', so where the bound
falls would reveal where foreign paths sort. Deciding the bound on the writer's own rows alone would
allow a distinct refusal, but it needs a covering index on PostgreSQL. Mixing the two forms is not
allowed. The bound's refusal is therefore the same as a claim's (D3, D4), and the timing difference
that remains is H4b.

## Proposed draft and registry text

This text is approved (C3 to C5). The restact-specs PR carries it; the x-restact
`featureToken` enum already lists the token. Phase-2 text is held out (D10).

**§Object Binding**, a new paragraph after "Under a coupled mode, because the object owns its verbs…":

> **Ancestor creation.** Under a coupled mode, or on a server that advertises
> `object-policy-inheritance`, an object's ancestors carry authority over it: definitions bound on
> an ancestor resolve for it ({{resolution}}), lifecycle hooks bound there observe its writes
> ({{events}}), and a governing anchor governs its policy ({{object-policy-inheritance}}). Such a
> server, when it has authentication configured, MUST refuse a write that would create an object
> while any object stored below the new object's path is owned by a principal other than the
> principal the write would record as the new object's owner, with `409` (`ancestor-claim`). An
> object with no recorded owner is owned by no principal, and so is foreign to every writer, as is
> an object owned by the anonymous identity. The refusal MUST NOT identify the object below or its
> owner, and SHOULD state that resubmitting the request unchanged will not succeed. A server
> evaluates this rule after every other check that would refuse the write (authentication, the
> creation rule of a governing anchor, and write authorization); a write refused for another
> reason receives that refusal. A server MAY bound the work it spends on this check. A creating
> write whose check reaches the bound is refused as if such an object existed, and the refusal's
> status, code and detail MUST NOT reveal which of the two occurred. The rule applies to every
> interface that can create an object, including a verb's object writes and the object an
> `auto-create` deployment would create; a deployment whose object creation the rule refuses MUST
> itself be refused. For a write a verb performs, a server reports the refusal to the verb as that
> write's error with this code where it can decide it at the write; a refusal it can decide only
> when the invocation's writes commit discards them as {{consistency-txn}} specifies. A server MAY
> exempt the operator subjects named in its configuration, under the restrictions of
> {{admin-reown}} (never a role, group, scope, claim, `public` or `owner` matcher, never the
> anonymous identity, a path-scoped sub-token or a delegated request), for requests whose write the
> server performs itself rather than through a verb (including an accessor) or hook, and MUST NOT
> extend that exemption to a write performed by a verb or hook. The rule governs creation only: it
> does not remove, re-own or refuse objects or verbs that already exist, and does not restrict
> creating an object below an existing one. A server with authentication configured that enforces
> it advertises the `ancestor-creation-guard` feature token, and MUST do so whenever its advertised
> object-binding mode is `auto-create` or `strict`, or it advertises `object-policy-inheritance`.

**§Object Binding**, the deletion paragraph (draft:544-551) keeps its exclusion of inherited verbs
and adds: "A coupled `DELETE` also removes every definition whose binding path's deepest concrete
ancestor is the deleted object, under the same fail-closed precheck."

**§Prefix-inherited object policy**, after "Two rules protect the tree…", a cross-reference:
"Creating an object is also subject to the ancestor-creation rule ({{object-binding}})."

**§Ownership** (draft:1319-1320) becomes: "Deleting a resource lets anyone create a new one at its
path, subject to the ancestor-creation rule ({{object-binding}}), which inherits nothing of the old
one's ownership or code." The current text is false once a pattern definition outlives its anchor.

**§Verb Resolution**, replacing "comparing the candidate patterns segment by segment, a literal
segment is more specific than a wildcard, so the candidate with the most literal segments wins
(`counters/2` overrides `counters/{id}`)":

> comparing the candidate patterns segment by segment from the left: at the first segment where
> one candidate has a literal and the other a wildcard, the candidate with the literal is more
> specific (`counters/2` overrides `counters/{id}`, and `ws/1/{id}/{id}` overrides
> `ws/{id}/pages/{id}`). Two distinct patterns of one length that match the same path always differ
> in this way at some segment, so the order is total. This holds for the two segment kinds defined
> here, a literal and a single-segment wildcard; a new kind of wildcard would need the rule
> revisited.

The same change corrects restact-specs `concepts.md:91`.

**§Errors**, a new row, worded to hold at the bound too:

> | `ancestor-claim` | 409 | the object was not created because objects stored below its path might be owned by another principal ({{object-binding}}) |

If the reference host ever emits `restact_grpc_code` (draft:2245-2247), `ancestor-claim` maps to
`FAILED_PRECONDITION`.

**§Security Considerations**, the bullet "Binding under authentication" ends instead with: "Coupled
modes tie each binding to ownership of the bound object, and the ancestor-creation rule
({{object-binding}}) prevents a principal from creating an ancestor above objects it does not own.
Creating an object below an existing one still accepts that ancestor's owner as an authority over
it." Then a new bullet:

> * **Substituted definitions.** Verbs run as the caller, so invoking a verb on another principal's
>   object runs code chosen by whoever may bind verbs there (the object's owner under a coupled
>   mode, any deployer under `implicit`) with the caller's authority, including a definition that
>   shadows an inherited one. A caller that cannot trust an object's owner invokes through a
>   read-only delegated grant ({{delegated-tokens}}). It admits only function invocations, so a
>   substituted definition it reaches can return false output but cannot change state or spend from
>   a typed connector. Where `delegated-tokens` is not advertised, this specification gives such a
>   caller no mitigation.

**registries/feature-tokens.md**, one new row, mirrored in the x-restact `featureToken` enum (this
repo, and also a schema change):

> | `ancestor-creation-guard` | A write that would create an object above objects owned by another principal, or whose check for them reaches the server's bound, is refused `409` (`ancestor-claim`); the operator may be exempt for direct requests only. REQUIRED on a server with authentication configured whose advertised object-binding mode is `auto-create` or `strict`, or that advertises `object-policy-inheritance`. | provisional | draft §Object Binding; ADR-0118 |

The `object-binding` and `object-policy-inheritance` rows each gain the companion sentence, scoped
like the REQUIRED clause: "A server with authentication configured that advertises it MUST also
advertise `ancestor-creation-guard`; without that companion the server predates the guard."

## Consequences

- Seeds that create a collection root after users have written under it now get a 409 unless the
  seed runs as the operator.
- D1 fixes the order in which a tree with more than one owner may be built: the ancestor first,
  then other principals' objects beneath it. A client that creates objects under a path before the
  principal meant to own that path has created it causes that principal's later create to be
  refused (409 `ancestor-claim`). Every hierarchy sampled in memo B
  ([board/research-memo-B.md](board/research-memo-B.md)) imposes the same parent-first order.
- The #631 plant becomes a denial instead of a hijack: the real owner's creation of
  `ws/<id>` is refused instead of silently admitting bob. That is visible and leaks nothing, but it
  is still a denial (residual H3).
- On a host that turned auth on later, objects without an owner block authenticated creation above
  them. Only the operator can create there. In the same transition, ancestors the anonymous
  principal created while the host was open persist, and objects created below them later accept
  them as ancestors; the audit lists them and the operator reowns them.
- Deleting an object that has other principals' descendants cannot be undone without the operator:
  its path cannot be re-created while they exist. `docs/configuration.md` (beside the coupled-DELETE
  text) and the client `objects.md` say so. The same paragraph says that a coupled DELETE also
  removes every verb bound under the object's patterns, and that the deployer redeploys them after
  re-creating the object.
- Host-internal restore, reset and replication writes are not principal creations and are not
  probed (the ADR-0085 D3 precedent).
- A principal with K or more own objects and definitions at or below an absent X needs the operator
  to create X.
- D8 can change the winner for overlapping same-level patterns. Running the new binary's
  `restactd audit ancestry` against the store lists them before that binary serves, and a serving
  host prints one line when such pairs exist.
- Every creating write on a host with the guard on gains a probe bounded by K: one empty seek for a
  leaf, at most K of the writer's own rows and definitions otherwise. Fs creation is already O(n) in
  the index, and PG gains one indexed query per creating write.

## Channel reach

Host-side, and the same refusal on every channel: the HTTP API, the restact-mcp bridge (Problem
Details pass through) and the `plugins/` skills all see the same 409 and detail. Edits:
- `docs/http-api.md`: split the 409 row by `restact_code`.
- `docs/configuration.md`: the "Who may define a verb where" section (its "create every collection
  root" mitigation becomes an enforced rule), the `RESTACT_ADMIN_REOWN` row with the operator
  signal beside it, the "Recovering from `ancestor-claim`" runbook (D11, which runs
  `restactd audit ancestry`) and the deletion note (Consequences).
- `mcp/src/guide/authoring-core.md`: "What fails when" rows for `object-binding` and
  `ancestor-claim`, plus "bind a forged verb to an object you own".
- The 409 row split by `restact_code` in the client
  `plugins/restact-client/skills/restact-http-basics/references/error-codes.md`,
  `restact-publish-verbs/SKILL.md`, `restact-publish-verbs/references/publish-options.md` and the
  builder `seeding-playbook.md`. The client `error-codes.md` `ancestor-claim` row reads "not
  retryable. An automated client never retries it on a timer or poll; surface it with the path."
  and names the next step.
- The token row in `discovery.md`, and the client `objects.md` deletion note.
- `authoring-core.md` and the `obj.setAt` row of `script-verb-contract.md:51` gain "a verb that
  writes a path its caller supplies validates the path against the caller's own namespace first."
- The DX list: the builder `app-architecture.md`, `config-cheatsheet.md`, `docs/authoring-verbs.md`,
  `script-verb-contract.md` and `sdk-cheatsheet.md`. `docs/authoring-verbs.md`, the builder
  `app-architecture.md` and `seeding-playbook.md`, and the client `restact-data-plane` skill gain:
  "When more than one principal will write inside a subtree, create the container object first, as
  the principal who should own it. The host refuses a container created after another principal's
  children (409 `ancestor-claim`), and only the operator can override that."
- The agent-facing `restact-data-plane` skill also says to create container objects before their
  children and to prefer server-unique ids for children.
- H6's sentence goes in `plugins/restact-client/skills/restact-auth-tokens/SKILL.md` and
  `plugins/README.md`.
- restact-mcp: the `host_features` flag (D5), `kind_for_route` in D8 order, the operator signal kept
  out of its forwarded header set (D1), and an error hint for `ancestor-claim` if the bridge maps
  codes to hints. One assertion in `mcp/scripts/m7-data-tools.sh`: `put_object` above a foreign
  object returns a tool result with `isError: true`, never a JSON-RPC error, and both its first
  text line and `structuredContent.detail` contain "not retryable".

## Residual risk

- **H1, existing squats.** Not undone. The audit (D11) finds them and the operator remediates.
- **H1b, orphans from before the upgrade.** Definitions orphaned before the upgrade, anchored at an
  absent ancestor, are not caught when a leaf is created below their anchor. Audit item 3 lists
  them. The runbook removes them with a `subtree: true` reown, or with the plain reown of their
  anchor (D6).
- **H2, prospective claims and insertion inside a subtree.** Anyone may still create an absent
  root, or a child under someone else's object (bob creates `ws/1/pages` before alice does), and
  then hold authority over whatever is created under it later. Stackumi's flow 6 (Downstream) is
  one case. Closing H2 needs authority from the parent at creation, meaning a `create` policy
  action and a follow-up ADR. Until then, use ADR-0062 anchors with `governed-creation`, ids that
  cannot be predicted, and container objects created before their children.

  The parent-authority issue on restact/restactd is filed before this ADR is accepted (#389), with one type label, an `area:*` label and the Program field. It records
  the triggers (stackumi flows 1, 2 and 6; the first deployment that needs a non-owner to create
  beneath another principal's object without the operator; the first reported squat); the `create`
  policy action and its two consent sources, a `create` grant on the existing ancestor from its
  owner and a `create` grant on the absent X from the owner of the objects below, which is the only
  delegation the invariant permits (a governed-creation `write` grant counts as neither); the cases
  to evaluate (workspace-name squatting, born-with-agent's two-party tree); the creation-admission
  function (D2) as the point where it plugs in; and, as design inputs, the nearest-ancestor
  admission (Q1(f)) with Security's conditions, DX's designated-owner creation and a link to a
  future parent-required hierarchy-mode ADR. Orphan definitions stay in this ADR.
- **H3, denial by planting.** A foreign object planted under a predictable path blocks creation of
  its ancestor. Planting needs no authentication: action invocation stays open to anonymous callers
  under M3, and a run-as-caller verb's creating write stamps the anonymous owner, so any public
  action that writes a caller-influenced path (`set-at`) lets an unauthenticated caller plant a
  descendant that blocks every authenticated creation of its ancestor. A verb that writes a
  caller-chosen path validates it against the caller's namespace. The other mitigations are
  unpredictable ids, the operator exemption, and operator clean-up through reown or delete, for
  which the operator-log line (D4) names the blocking path. Stackumi's flow 6 is H3 on public,
  predictable names (Downstream).
- **H4, the oracle.** One bit of "something at or below X may belong to someone else" (D4).
- **H4b, the probe's timing.** The probe's latency grows with the creator's own descendants that
  sort before the first foreign one, and a creator can plant rows to amplify that difference and
  locate foreign paths by bisection. K bounds the amplification. The class is the same as the
  listing's ACL post-filter (`data.rs:845`, `:976-987`) and is tracked beside restact#291.
- **H5, the confused deputy through shadows (D9).** Phase 1 leaves it open. A shadow action can
  spend a visitor's model budget; a read-only delegated grant prevents it, and is the visitor's
  mitigation (D9). The client definition pin (S5) is a follow-up issue (#390); it names the
  restact-mcp dynamic tools and the facet's `invoke_verb` as first consumers, and the draft's
  defining-object header on `:verb/code` as the read-side precedent. Sealing, if its own ADR is
  accepted, would let class owners close it per verb.
- **H5b, service-root verbs.** Any authenticated principal may deploy an unbound root verb
  (ADR-0031 §4 reserves only root accessors, hooks and properties). It runs by name on any
  object with no nearer definition. It has no anchor, so D1 does not cover it; unchanged here.
- **H6, operator acts.** The operator may create above anyone and may reown an ancestor (ADR-0111).
  Both are trusted, audited acts. An agent holding a REOWN operator subject's own credential, for
  example a bridge configured with the operator's everyday bearer, is the operator for D1's
  exemption on direct requests. Give agents a delegated grant (ADR-0109) or a non-operator
  principal.
- **H7, concurrent creation under anchor governance.** Q's creating write can pass the anchor gate
  before P's concurrent creation installs an anchor at X; no ancestor lock is taken by design.
- **H7b, the probe window.** The probe runs under X's lock, but a concurrent creation of `X/q`
  takes only `X/q`'s lock. A descendant committed between X's probe and X's commit ends up below X.
  The window is one write's duration. Audit item 1 reports such objects. Closing it needs an
  ancestor intention lock, which phase 1 does not take. The window gives a creator nothing beyond
  H2, because creating X earlier, which D1 always allows, reaches the same state; no ancestor lock
  is taken. D1's invariant names H7b, with H8, as its exceptions.
- **H8, the Fs crash window.** On Fs an object's state file is written before its index entry, so a crash or a killed
  isolation worker between the two leaves a committed object unindexed; the probe and `GET /v1` miss it until that
  path's next write. The lock-free fast path of a repeat write has a similar window: a DELETE between its `stored_owner`
  read and its state write. A damaged `objects.json` is not part of H8: it is an error. Tracked as restact#731.

## Downstream

### stackumi

These are recommendations to stackumi; this ADR has no authority there.

**Sequencing.** Stackumi ships these changes before it moves its restactd pin to a host with the
guard. Both orders work on today's host. The `rev-bump-restact` checklist names them.

**The stackumi issue.** One stackumi issue lists the items below, including the
`RESTACT_ADMIN_REOWN` Helm value and the explicit signal, and Security's point that an agent's
restraints stay out of agent-owned subtrees. It lists the three gaps in the security note as
pre-existing items, not as consequences of this ADR. It is filed before the phase-1 PR merges.

**Client handling.** The stackumi client handles `409 ancestor-claim` as terminal, not retryable.

- **Flow 1, born-with-agent.**
  - Write nothing under an absent anchor. Move the `waiting` return (`builderSetup.ts:423`) above
    the write loop (`:411`), so the eight `${anchor}/…` entries (`agentLedgerPlan.ts:187-202`) wait
    until the anchor exists. Invert `builderSetup.test.ts:151-159`.
  - Entries outside the anchor's subtree (`budget/state`, `budget/ledger`) are unaffected. The order
    then matches `seed-agent-ledger.sh`: the anchor, then the sub-anchors, then the mark.
  - The existing `requireOwned` checks (`builderSetup.ts:343-346`, applied at `:353-361`) stay in
    the reordered flow.
  - Stackumi confirms that `wakes-dropped`, which is unmarked, is acceptable when the agent creates
    it.
  - **The reorder's squat window** (once the anchor exists, the agent could create a child under it
    before the owner does). No new check is needed for it. The finisher already refuses a
    sub-anchor someone else created, for 7 of its 8 names (`requireOwned`,
    `builderSetup.ts:343-346`, applied at `:353-361`; pinned by `builderSetup.test.ts:484-493`). It
    also refuses a foreign budget-ledger child (`checkLedgerChildren`, `:438-465`, re-run before
    promotion at `:426-427`). Three gaps remain, and all three exist in today's code with or
    without the reorder: `${anchor}/wakes-dropped`, which is unmarked by design; a plant between
    `createGuarded`'s GET and PUT (`:261-266`), since only ledger children are re-checked before
    promotion and the host has no create-if-absent precondition; and names under the anchor
    outside the eight probed. Whether to close them is stackumi's design call.
  - **At upgrade.** A workspace stuck in "joining" needs a one-time repair, with no operator. The
    owner deletes the children she created under the absent anchor, then re-runs. They hold no
    agent data, because the agent never ran.
  - `workspaceWatch.ensureAnchor` (`:165-192`) logs `restact_code` and `detail`, and treats
    `409 ancestor-claim` as terminal instead of retrying. The rail then shows "couldn't finish
    joining: <detail>" (`railState.ts:370-373`), not `joiningLate`.
- **Flow 2, `threadPost`.** Create the thread root first (create-if-absent `setAtIf`, absent
  precondition, `precondition-failed` swallowed; `:288`, `:586`), then claim the message. The first
  poster owns the root today too, so ownership does not change.
- **Flows 3 and 4 need an operator.** Stock stackumi configures none. Stackumi sets
  `RESTACT_ADMIN_REOWN` to a dedicated operator subject, not the steward's everyday account, and its operator requests carry the reference host's explicit signal
  (D1). The Helm chart has no env passthrough, so this needs a new Helm value, which
  `check-deploy.sh` checks.
  - **Flow 3, delete then re-create.** The objects screen (`objectsScreen.ts:546`) warns before it
    deletes an object that has other principals' descendants: that path cannot be re-created while
    they exist (Consequences).
  - **Flow 4, a late seed.** Seeds run before users exist (`deploy.md:251-266`). Follow the runbook
    order, or seed as the REOWN subject. A seed refused with `ancestor-claim` stops and says to use
    the operator credential.
- **Flow 5, `ws_applyProposal`.** Possible, not observed. No code change: a refusal lands in the
  documented post-CAS window. Proposal templates create containers before children, and that
  window's documentation names `ancestor-claim`.
- **Flow 6, a squatter denying a workspace name** by writing `ws/<name>/x` first.
  - This is H3, denial by planting, on public, predictable names. It adds no capability: the same
    principal can already take `ws/<name>` outright under H2 (governed creation is on,
    `compose.yaml:60`, and `data.rs:2444-2453` admits a self-anchoring create). It is a second,
    less visible route to the same denial: a client that probes only `ws/<name>` sees nothing
    (security-r1:80). D1 also removes the silent plant inside a future workspace that today's host
    admits. On stock stackumi none of H3's mitigations applies (the names are human-chosen, and no
    operator is configured), so both routes stay unmitigated until one of the remedies below ships
    or the parent-authority work (H2) lands.
  - It is a named trigger of the parent-authority issue (H2).
  - `createWorkspace` renders `409 ancestor-claim` on `ws/<name>` as "this name is not available".
  - Stackumi's remedy is to govern `ws`, or to use server-unique workspace ids.

**Security note.**
- **The current exposure.** In both orders, the agent owns the ancestor of its own restraint
  objects. Under strict binding it can deploy `<anchor>/{id}:…` patterns and hooks covering them
  (`management.rs:350-368`). A verb of that name, invoked on a restraint path by the workspace
  owner or the steward, runs the agent's code with the invoker's authority.
- **The structural remedy.** Keep restraints outside the agent-owned subtree, or make the anchor
  owner-owned and grant the agent through `prop:principal`.
- **Until then.** Stackumi invokes no verb by name under an agent anchor except the ones it
  deployed itself, and uses a read-only delegated grant for any read there.
- **Keep the existing checks, and know their gaps.**
  - `requireOwned` (`builderSetup.ts:343-346`, applied at `:353-361`) and `checkLedgerChildren`
    (`:438-465`, run again before promotion at `:426-427`) stay in the reordered flow.
  - They already refuse a pre-planted child for seven of the eight sub-anchor names, and every
    foreign budget-ledger child.
  - Three gaps exist today in either order, and the reorder does not widen them:
    - `wakes-dropped`, which is unmarked by design (`seed-agent-ledger.sh:115-117`);
    - a plant between `createGuarded`'s GET and its PUT (`:261-266`), because the host has no
      create-if-absent precondition (`data.rs:2551-2563`);
    - any name under the anchor outside the eight that are probed.
  - Whether to close them is stackumi's call.

**The stackumi canary.** Stackumi's `m21-born-with-agent` e2e sends a chat before anchor promotion
and expects it held, not refused 409. That check lives in stackumi, not here.

### Independent implementations and tools

- Independent implementations now need an ordered descendant probe on the object store.
- restact-mcp: an optional hint only.
- This repo: `scripts/object-binding-test.sh` encodes flow 1 as the canonical refusal cell.

## Implementation plan (dispatchable briefs; each starts with a failing-tests step)

Each step is its own brief: test-engineer writes the failing tests first, an implementer makes them
pass, and code-reviewer reviews the diff. Each step runs both executor backends, and every step
that touches storage runs Mem, Fs and PostgreSQL.

0. **Measure** (test-engineer, host-engineer). A log-only guard prototype run over the guard-active
   suites, the coupled/inheritance `http_tests`, stackumi's `e2e-m21-agent` leg and
   `scripts/smoke-m15-agents.sh` finds which fixtures create ancestors after their children and
   decides the conformance leg (D5).
1. **Step 1a, D8** (registry; restact#370). Tests: both deploy orders on both backends, after a
   restart and on PG, with the left-to-right winner; CORE/RES-05; a hook parity cell.
2. **Step 1b-i, the probe** (`store.rs`, `pg/`). `probe_foreign_descendant` with the Mem and Fs
   overrides and the PG override, and the bench that sets K. No behaviour change.
3. **Step 1b-ii, the guard** (`wasm_exec/data.rs`, `wasm_exec.rs`, `management.rs`, `server/dispatch.rs`,
   `discovery.rs`, `openapi_doc.rs`, `http_util.rs`, `process_exec.rs`). The switch, the admission
   function, the guard at every site, the call-time pre-check and the 409, the token and its
   conformance check, the exemption and its request signal (after restact#285), the auto-create
   rollback (closes restact#371), the definition walk, the orphan rule, the boot posture line and
   the operator-log lines. Tests: unit tests per creating site; `object-binding-test.sh` on both
   backends (accessors, hooks, declarations on a claimed ancestor, ownerless descendants, `%`/`_`
   names, D1 to D4 cells); `policy-inheritance` and `governed-creation` anchor-squat cells; a
   discovery token test; the conformance check; and `m7-data-tools.sh`'s assertion.
4. **Step 1c, the anchored definitions** (D6): the coupled-`DELETE` cascade
   (store-listed definitions anchored at X) and the plain reown's selection of deployments anchored
   at its path. Tests: the F2 sequence. Closes restact#373.
5. **Step 1d, the audit** (D11): the `restactd audit ancestry` command (ADR-0124), exit codes, the
   three items, the serving boot line. Tests: exit 3 on a seeded claim, exit 0 on a clean store.
6. **Docs and the standard** (docs-keeper). The configuration, runbook, `host/CLAUDE.md` text and
   the Channel reach edits. The restact-specs PR and the schema enum carry the approved text, with
   or after step 1b-ii.

Phase 2 (sealing) belongs to D10's own ADR.

**Follow-up issues:** the stackumi issue (before the phase-1 PR merges; Downstream), the parent-authority issue (#389, before acceptance; H2), the client definition pin (#390;
S5, H5). `secret_mount_put` no longer stamps `$owner` on a legacy ownerless slot (#275). The
`object-binding` advertisement is #388.

## Amendment (2026-10-27, restact#549, restact#592): definitions come from the store

The D6 cascade and the D3 probe list definitions from the store (`Store::deployments_where`,
`Store::deployments_anchored_under`, refined by `registry::anchored_at`) and hook registrants from
`Store::lifecycle_hook_owners`, so a definition another node deployed counts before this node has
loaded it. A store read error refuses the operation.

## References

restact#292, restact#213, restact#285, restact#291, restact#205, restact#307, restact#370,
restact#371, restact#373, restact#378, restact#380, restact#388. ADR-0029, ADR-0030, ADR-0031, ADR-0035, ADR-0037, ADR-0044, ADR-0046,
ADR-0052, ADR-0060, ADR-0062, ADR-0079, ADR-0085, ADR-0087, ADR-0095, ADR-0100, ADR-0109, ADR-0110,
ADR-0111, ADR-0112, ADR-0113. RFC 4918 §9.7.1. Expert-board record:
[board/board-report.md](board/board-report.md), [board/votes.md](board/votes.md) and the papers
under [board/](board/).
