# Plan: ownership is fixed; operator-only `admin-reown` (restact#254, ADR-0111)

- Date: 2026-10-08
- Decision: [ADR-0111](../../spec/decisions/0111-ownership-is-fixed-admin-reown.md) (accepted).
  Read it first; this plan does not restate its rules, it schedules and pins them.
- Branch: `fix/remove-ownership-transfer`, one PR off `main`, `Closes #254`. The delegation stack
  (#260 U2, #265 U3, #267 U4) rebases onto it afterwards (ADR-0111 D8).
- Already in this branch's first commit: ADR-0111, the normative draft text, the `admin-reown`
  registry row and schema enum value, the ADR index row and the header amendments on ADR-0034,
  ADR-0044 and ADR-0060. The tasks below are code, tests, scripts and docs.

## Box hazard (read before running anything on pathfinder)

`scripts/conformance-test.sh`, `scripts/spike-smoke.sh` and `scripts/accessor-test.sh` bind
`:8080` and `pkill -f` the host **by binary path**. On pathfinder `:8080` belongs to k3d, and a
path-based pkill kills other agents' hosts. **Never run them as they are on pathfinder.** Either
let hosted CI run them, or run a scratch copy (in the session scratchpad) that replaces `8080` with
a free port in 28190-28199 and deletes the `pkill` line. `cargo test -p restact-host` and the
`host/tests/*.rs` integration tests bind ephemeral ports and are safe. Run upstream `make ci` under
`umask 022` (five secrets `file_backend` tests fail under `umask 002`).

## Channel reach (ADR-0052)

- **Removal (Tasks A, B):** server-enforced, so identical in the web UI, the sidecar agent and the
  plugin agent. No channel can give anything away. Stackumi's parity row for object-ownership
  transfer (stackumi/stackumi#566) closes as superseded.
- **`admin-reown` (Tasks C3, C4):** an operator surface outside every product channel, like
  `/admin/reset`. It is symmetric across all three, so no exception row is needed.
- **Resuming a paused hook (Tasks C1, C2):** a code redeploy, which all three channels already
  reach (web verb editor; verbsmith deploy tools for both agents). Showing `paused` in stackumi's
  Verbs panel is a stackumi follow-up, filed only if stackumi enables reown.

## Order and dependencies

```
A (tests) ──> B (impl)                         removal
C1 (tests) ─> C2 (impl) ─> C3 (tests) ─> C4 (impl)   paused, then reown
                                   └──────────────> D (docs, plugins, verbsmith)  after B and C4
```

A and C1 touch disjoint files and may run in parallel worktrees. B and C2 both touch
`host/src/management.rs` (B: the policy `PUT`; C2: `meta` and the `DeployOptions` callers) and
`host/src/wasm_exec/manage.rs`, so run them in sequence or rebase carefully. Each task is one
dispatch of about 150 turns or fewer. Each test task hands the implementer a red, compiling suite.

Shared conventions for every test task:

- Host tests run on every backend `crate::grants_tests::backends()` yields (in-memory, filesystem,
  and PostgreSQL when `RESTACT_DATABASE_URL` is set) and build state with
  `crate::grants_tests::state_on(store)`. Requests go through `grants_tests::call` (the full
  router). Use plain status asserts, not `grants_tests::expect`, which also asserts the grants-only
  `no-store` header.
- Tests that need a JavaScript verb copy U2's `have_runner()` pattern locally (skip with a note
  when the runner artifact is absent; panic when `RESTACT_REQUIRE_JS=1`). Do not import anything
  from the unmerged U2 branch.
- **Vacuity guard.** A test whose expected outcome already holds on `main` (for example "the hook
  fires after a code `PUT`") must first assert a precondition that is false on `main` (for example
  "the hook is paused and did not fire"). The test then fails on `main` for the right reason.
  Mark any test that is intentionally green on `main` as a regression pin in its doc comment.
- New test modules are registered in `host/src/lib.rs` as `#[cfg(test)] mod <name>;` beside
  `grants_tests`.
- Graft: `host/` is graft-indexed in stackumi only, not in restact. No graft step here.

---

## Task A: removal tests first (test-engineer)

**Goal.** Red tests for ADR-0111 D1 and the three #254 sequences, and every existing test or script
that asserts transfer moved to the new expectation.

**Files.**

- New `host/src/ownership_tests.rs`, registered in `host/src/lib.rs`.
- `host/src/http_tests.rs`: `object_ownership_transfer_owner_only` (~4609) and
  `object_binding_delete_cascade_is_fail_closed_on_foreign_verb` (~11513).
- `host/src/wasm_exec/manage.rs` test module: one executor-level test.
- `conformance/src/main.rs`: four `AUTHZ/OWNER-*` checks in `authz_checks`.
- `scripts/accessor-test.sh` (the ADR-0034 block, ~93-100) and `scripts/spike-smoke.sh` (~649-656).

**Tests in `host/src/ownership_tests.rs`** (each loops over `backends()`):

Object plane:

1. `own_object_owner_cannot_give_away`: Alice creates `o/1`. Her `PUT {"$owner":"bob"}` is `403`
   with `restact_code` `forbidden`. `?meta=policy` as Alice still says `"owner":"alice"`.
2. `own_object_refused_give_away_changes_nothing`: Alice's `PUT {"k":"changed","$owner":"bob"}` is
   `403`, and `k` keeps its old value.
3. `own_object_restating_current_owner_is_a_noop`: Alice's `PUT {"k":"v2","$owner":"alice"}` is
   `204`, `k` is `v2`, the owner is still Alice. Same with `" alice "` (the existing trim).
   Regression pin: this passes on `main` (D1 keeps it).
4. `own_object_non_owner_refused_whatever_value`: Alice grants Bob `write` through `$policy`. Bob's
   `PUT {"$owner":"bob"}` and `PUT {"$owner":"alice"}` are both `403`. Regression pin.
5. `own_object_empty_or_non_string_owner_is_400`: Alice's `""`, `"  "`, `1`, `null`, `[]` are each
   `400` `invalid-input`. Regression pin.
6. `own_object_authenticated_create_with_owner_is_403`: Alice's creating `PUT` of `o/new` carrying
   `"$owner":"alice"` is `403`, and nothing is created. Regression pin.
7. `own_object_anonymous_create_cannot_assign_owner`: on an auth-less state over the same backend
   (build it like `state_on` but with no JWT secret), a creating `PUT {"$owner":"alice"}` is `403`
   and creates nothing; `PUT {"k":"v","$owner":"anonymous"}` is `204`. **Red on `main`** (the
   first write is `204` today).
8. `own_object_client_subject_refused`: Alice's `PUT {"$owner":"client:abc123"}` on her object is
   `403`; the owner is still Alice. (#254 sequence 3, object half.)

Verb plane (demo wasm or a JS verb, deployed by Alice as `x/1:v`):

9. `own_verb_policy_owner_differs_is_403_and_nothing_applies`:
   `PUT x/1:v/policy {"owner":"bob","execute":"public"}` is `403` `forbidden`. `GET …/policy` still
   shows `owner` `alice` and the old `execute`.
10. `own_verb_policy_owner_equal_is_noop`: `{"owner":"alice","execute":"public"}` is `204` and
    `execute` changes. Then GET the policy and PUT the exact body back: `204`. Regression pin.
11. `own_verb_policy_owner_non_string_is_400`: `"owner": null`, `1`, `[]`, `{}` are each `400`
    `invalid-input`, and the policy is unchanged. **Red on `main`** (silently ignored today).
12. `own_verb_policy_owner_compare_is_exact`: `" alice"` and `"Alice"` are each `403`.
13. `own_verb_client_subject_refused`: `{"owner":"client:abc123"}` is `403`. (#254 sequence 3,
    verb half.)

The #254 sequences (JS runner required):

14. `own_254_variant_a_runs_as_owner_give_away_refused`: Bob deploys
    `bobw:act?runs_as=owner&exec=public&kind=action` whose body returns `caller.subject()`. Bob's
    `PUT bobw:act/policy {"owner":"alice"}` is `403`. Carol's invoke returns `bob`, never `alice`.
15. `own_254_variant_b_hook_give_away_refused`: Bob deploys `bobw/{id}:onCreate`. Bob's
    `PUT …/policy {"owner":"alice"}` is `403`. `GET …/policy` as Bob shows `owner` `bob`; Alice's
    `GET …/policy` is refused (she holds no `manage`).
16. `own_p2_core_owned_runs_as_verb_cannot_change_hands`: the stamp-free core of P2. Alice deploys a
    `runs_as=owner` action on her object `aw/1`. Her `PUT …/policy {"owner":"bob"}` is `403`.
    Bob's own `runs_as=owner` verb cannot be handed to Alice either (`403`). An unchanged re-save by
    each owner is `204`, and each verb still runs as its deployer. The full delegated P2 sequence
    is pinned by U2's two tests when they un-ignore (ADR-0111 D8 item 1).

**Executor-level test** in `host/src/wasm_exec/manage.rs`'s test module:

17. `set_policy_refuses_an_owner_change`: `exec.set_policy(route, Policy { owner: "bob", .. }, None)`
    on a verb owned by `anonymous` returns `Some(Err(DeployError::Conflict(_)))` and leaves the
    record's owner unchanged. This is defense in depth below the HTTP parse, so no future caller of
    `set_policy` can reassign. **Red on `main`.**

**Existing tests changed:**

- Rename `object_ownership_transfer_owner_only` to `object_ownership_is_fixed`. Keep Bob's and
  Carol's `403`s and the empty-value `400`. Alice's `{"$owner":"carol"}` becomes `403`; add Alice's
  `{"$owner":"alice"}` `204`; the owner read-back stays `alice`. Drop the "carol transfers back"
  step.
- `object_binding_delete_cascade_is_fail_closed_on_foreign_verb`: build the divergence (a verb on
  Alice's object owned by Bob) without a transfer. Preferred: Alice shares `write` on `proj` with
  Bob through `$policy`, and Bob deploys `proj:v` himself. If the AutoCreate object gate does not
  admit that, seed the divergence through the store (read the record, set `owner` to `bob`,
  `put_deployment`, `exec.reload_route`). The test must pass on `main` both before and after Task B.

**Conformance** (`conformance/src/main.rs`, in `authz_checks`, section `§Ownership is fixed`):

- `AUTHZ/OWNER-FIXED-OBJ` (`Must`): Bob's `PUT {"$owner":"alice"}` on his own object is `403`.
  When `object-policy-read` is advertised, `?meta=policy` still says `bob`.
- `AUTHZ/OWNER-FIXED-VERB` (`Must`): Bob's policy write naming `owner: alice` is `403`; his
  unchanged re-save is `204`; `"owner": 1` is `400`.
- `AUTHZ/OWNER-CLIENT-SUBJECT` (`Must`): `owner: "client:abc123"` and `$owner: "client:abc123"` are
  both `403`.
- `AUTHZ/OWNER-GIVER-CODE` (`Optional("runs-as-owner")`, inside the JS-gated block beside
  `AUTHZ/RUNS-AS-OWNER`; skip "needs a JS source tier" otherwise): #254 variant A end to end. The
  give-away is `403`, and a third party's invoke still reports `bob`. The runner has only Alice and
  Bob tokens, so the "third party" is Alice.

**Scripts:**

- `accessor-test.sh`: the "Ownership transfer" block becomes "Ownership is fixed (ADR-0111)". The
  owner's `{"$owner":"bob"}` expects `403`; `"owner is now bob"` becomes "owner is still
  anonymous"; add the owner restating itself (`204`); keep the empty-value `400`.
- `spike-smoke.sh`: update the comment above the reserved-name check (`$owner` may only restate the
  owner). `{"$owner":"newowner"}` expects `403`; add `{"$owner":"anonymous"}` by the anonymous
  owner (`204`).

**Acceptance.**

- `cargo test -p restact-host ownership_tests` compiles. Tests 7, 9, 11, 12, 13, 14, 15, 16 and 17
  fail on `main` for the stated reason. Every regression pin passes.
- `object_ownership_is_fixed` fails on `main` only at Alice's give-away.
- `object_binding_delete_cascade_is_fail_closed_on_foreign_verb` passes on `main`.
- `cargo clippy -p restact-host -p restact-conformance --all-targets -- -D warnings` is clean.
- The script edits are reviewed by reading, not run on pathfinder (box hazard).

---

## Task B: the removal (rust-host-engineer)

**Goal.** Make Task A green without weakening any of its assertions.

**Files.**

- `host/src/wasm_exec/data.rs`, `check_object_write` (~2484-2545): the `$owner` block gains
  condition 2 of D1, applied after the existing caller check. The refusal text is
  `'{caller}' may not change the owner of '{object_path}' (ownership is fixed)`, and the same
  text is used for a non-owner. That keeps a non-owner from learning who the owner is. Rewrite
  the doc comment at ~2467 and the comments at ~2500, ~2539 and ~5345 so none describes a transfer.
- `host/src/management.rs`:
  - `parse_policy_body` (~1798) reads `owner` per the D1 table. Absent keeps the owner. A
    non-string is `Err` mapped to `400` `invalid-input`. A different string is a distinct outcome
    that the handler (~1389) maps to `403` `forbidden` **before** `set_policy` runs.
  - The handler keeps its `manage` gate and `If-Match` handling as they are.
  - Reword the comment at ~757.
- `host/src/wasm_exec/manage.rs`, `set_policy` (~127): refuse with `DeployError::Conflict` when
  `policy.owner != dv.policy.owner` (Task A test 17). `ProcessExecutor` delegates, so it needs no
  change.
- Any other test that still relies on transfer, found by running the suite. Change its setup, never
  its assertion of the new rule.

**Acceptance.**

- All of Task A is green on mem and fs locally (PostgreSQL in hosted CI).
- `cargo test -p restact-host` and `cargo test --workspace` pass.
- clippy is clean.
- `rg -n 'transfer' host/src/wasm_exec/data.rs host/src/management.rs` shows no comment that
  describes a live transfer.
- Hosted CI's conformance job passes `AUTHZ/OWNER-*` on both executor backends, and its spike and
  accessor legs pass.
- `make ci` (under `umask 022`) is green, or every red leg is shown to be the box hazard and green
  in hosted CI.

---

## Task C1: `paused` tests first (test-engineer)

**Goal.** Red tests for ADR-0111 D4, independent of the reown route. Nothing sets `paused` on
`main`, so the tests **seed** it through the store. That needs no production scaffolding:

> Illustrative only: read the record with `st.store.deployment(route)`, serialize it to a
> `serde_json::Value`, set `"paused": true`, deserialize it back to `DeploymentRecord`,
> `put_deployment` it, then `st.exec.reload_route(route)`. `DeploymentRecord` has no
> `deny_unknown_fields`, so this compiles on `main`, where the member is silently dropped. Each
> test therefore fails at its paused precondition on `main`.

**Files.** New `host/src/paused_hook_tests.rs`, registered in `host/src/lib.rs`. JS runner
required; loop over `backends()`.

A **marker hook** is a hook whose body records that it ran and as whom, for example
`obj.set("hookedBy", caller.subject())` on the object it fires for. Use whatever the existing hook
tests prove observable on an auth-on state.

1. `paused_hook_is_not_fired`: Bob deploys a marker hook `pw/{id}:onCreate`, then seed paused.
   Creating `pw/1` is `204`, and the marker is absent.
2. `paused_hook_does_not_fall_through_to_an_ancestor_hook`: marker hooks at `pa:onCreate` and
   `pa/b/{id}:onCreate`. Precondition: creating `pa/b/1` runs only the nearer hook. Seed the nearer
   one paused. Creating `pa/b/2` runs neither.
3. `paused_hook_direct_invocation_runs_as_caller`: a paused hook whose `execute` admits Carol.
   Carol's `POST pw/9:onCreate` is `200` and reports `carol`.
4. `paused_hook_scheduled_invocation_unaffected`: a schedule targeting the paused hook verb fires,
   and runs as its registrant. Use the registrations test harness in `host/src/registrations.rs`'s
   tests to drive one sweep.
5. `paused_hook_composed_invocation_unaffected`: a verb deployed with `calls=*:onCreate` that
   composes the paused hook's route gets the hook's result.
6. `paused_hook_meta_shows_paused_and_discovery_does_not`: `GET …:onCreate/meta` has
   `verb.paused == true`. An unpaused verb's `meta` has no `paused` member. The discovery entry
   for the paused route has no `paused` member anywhere.
7. `paused_cleared_by_code_put`
8. `paused_cleared_by_rollback`
9. `paused_cleared_by_reregistration`

   Tests 7-9 each assert the precondition first: paused in `meta`, and a create does not fire. Then
   the owner performs the act: `PUT …/code`; `POST …/rollback` to a history entry; or
   `POST /v1/modules` with the unchanged source. Afterwards `meta` has no `paused` and a create
   fires.
10. `paused_carried_by_policy_write`
11. `paused_carried_by_unchanged_policy_resave`
12. `paused_carried_by_props_write`

    Tests 10-12 each start from the paused precondition, then perform: `PUT …/policy
    {"execute":"public"}`; a GET-then-PUT of the policy; or `PUT …/props`. Afterwards it is still
    paused, and a create does not fire.
13. `paused_survives_a_store_reload`: seed paused, then build a **new** state over the same store
    (`state_on(store.clone())`, a fresh executor that loads the registry from the store). `meta`
    still shows paused, and a create does not fire.
14. `paused_new_verb_is_never_paused`: a fresh deploy's `meta` has no `paused`. Regression pin.

**Acceptance.**

- The module compiles on `main` with no production change.
- Tests 1-13 fail on `main` at the paused precondition or the paused assertion. Test 14 passes.
- clippy is clean.

---

## Task C2: `paused` (rust-host-engineer)

**Goal.** Make Task C1 green.

**Files.**

- `host/src/store.rs`: `DeploymentRecord.paused: bool`, with `#[serde(default, skip_serializing_if
  = "std::ops::Not::not")]`, the house pattern, so old records load unpaused and unpaused records
  serialize byte-identically. PostgreSQL stores the record as JSONB, so it needs no migration.
- `host/src/registry.rs`: `DeployedVerb.paused: bool`. It must not go into `VerbInfo`.
- `host/src/wasm_exec/lifecycle.rs`: `index_record` maps `rec.paused` into `DeployedVerb`.
- `host/src/wasm_exec/types.rs`: `DeployOptions` gains the paused rule, as a field every caller
  states. **Clear** (`false`) on `upload_module` (`management.rs` ~668), `replace_code` and
  `replace_source` (`manage.rs` ~69, ~103), `rollback` (`manage.rs` ~253), the facet and bootstrap
  deploys, and test constructors. **Carry forward** the prior record's value on `set_policy`
  (`manage.rs` ~148, ~176). `set_properties` (~354) rewrites the stored record in place, so it
  carries `paused` with no change. `deploy`/`deploy_source` (`deploy.rs` ~187, ~398) write it into
  both the record and `DeployedVerb`.
- `host/src/wasm_exec.rs`: in `fire_hook` (~438), right after `resolve_def`, if `dv.paused`, log
  `[hook {object_path}:{hook}] not fired: paused by an operator reown; its owner resumes it by
  redeploying its code` on `TARGET_GUEST_WASM`, with `object_path` escaped through
  `crate::egress::escape_field` and scoped to the branch (the house pattern at ~456), then return.
  Do not resolve further.
- `host/src/management.rs`: the `meta` handler inserts `verb["paused"] = true` only when the
  resolved definition is paused. Read it from the registry entry for the defining route.
- Process isolation: the worker builds its registry through `index_record`, so it needs no extra
  code. Confirm it through the conformance check in C3.

**Acceptance.**

- All of Task C1 is green on mem and fs (PostgreSQL in CI).
- `cargo test --workspace` passes.
- The log-hygiene integration tests in `host/tests/adr0100_b6_sec_log_hygiene.rs` still pass. The
  new log line is pinned in C3's integration test.
- An fs-store record written before this change (no `paused` member) loads unpaused. Add one
  `store.rs` unit test, `deployment_record_without_paused_loads_unpaused`, in this task; it is the
  one test this task writes itself.

---

## Task C3: `admin-reown` tests first (test-engineer)

**Goal.** Red tests for ADR-0111 D3 and D5, the reown half of D4, and the D9 conformance checks.

**Allowed compile scaffolding**, the only production lines this task may add:

1. `AppState.reown_policy: Option<Vec<crate::policy::Subject>>`, set to `None` in `lib.rs` and in
   every test `AppState` constructor (`http_tests.rs` ~164, ~576, ~9690).
2. The test helper `with_reown_policy(state, &["sub:op"])`, beside `with_reset_policy`
   (`http_tests.rs` ~270).
3. `pub(crate) fn parse_reown_matchers(raw: Option<&str>, auth_configured: bool) ->
   Result<Vec<Subject>, String>` in `host/src/policy.rs`, with a stub body that returns
   `Err(String::new())`. Every refusal test asserts that the error **names its reason** (the
   offending token, `sub:anonymous`, or `authentication`), so the stub cannot pass any of them.

**Files.**

- New `host/src/admin_reown_tests.rs`, registered in `lib.rs`.
- New `host/tests/adr0111_reown_log_lines.rs`, which copies the `HostProc` harness pattern from
  `host/tests/adr0100_b6_sec_log_hygiene.rs`.
- `conformance/src/main.rs`.
- `scripts/conformance-test.sh`.

**Tests in `admin_reown_tests.rs`** (loop over `backends()` unless marked). The usual fixture: Bob
owns object `ws/acme`; a verb `ws/acme:v`; object `ws/acme/x`; a hook `ws/acme/{id}:onCreate`; and
a `runs_as=owner&invoker=1` action `ws/acme:elev`. Carol owns `ws/acme/carols`. The operator is
`sub:op`.

Gate:

1. `reown_off_is_404_including_options`: with no policy, `POST` and `OPTIONS /admin/reown` are both
   `404`, and discovery lacks `admin-reown`.
2. `reown_on_advertises_the_token`.
3. `reown_invalid_credential_is_401`.
4. `reown_anonymous_is_401`.
5. `reown_sub_token_is_403`: mint through `POST /v1/tokens/sub` (ADR-0092), then call reown.
6. `reown_non_operator_is_403`: Alice gets `403` `forbidden`.
7. `parse_reown_matchers_accepts_sub_only` (unit test, no backend loop): `"sub:op1, sub:op2"` with
   auth configured gives `Ok` with two subjects.
8. `parse_reown_matchers_refuses_each_non_sub_token` (unit test): `public`, `role:x`, `group:x`,
   `scope:x`, `claim:a=b`, `owner`, `prop:x`, an unparseable token, and `sub:op,public` are each
   `Err` naming the token.
9. `parse_reown_matchers_refuses_anonymous_and_authless` (unit test): `sub:anonymous` is `Err`
   naming it. A valid list with `auth_configured=false` is `Err` naming authentication. An unset
   value is `Err`; whether it carries a reason is up to the implementer, because "unset" prints its
   own boot line.

Body:

10. `reown_body_refusals_are_400_and_change_nothing`: table-driven. Covers a non-JSON content type
    and every ADR-0111 D3 refusal, including `path` values `/ws`, `v1/ws`, `ws:v`, `@x`, `ws/../x`,
    `ws//x`, `tokens/grants`, `tokens/grants/g1` and `tokens/exchange`. After every row, the fixture
    is unchanged.
11. `reown_from_anonymous_is_allowed`: an object created on an auth-less state, then reowned on an
    auth-on state over the **same store**, moves to Alice.

Selection:

12. `reown_exact_path_moves_object_and_verbs_on_it`: with `subtree:false`, only `ws/acme`,
    `ws/acme:v` and `ws/acme:elev` move.
13. `reown_subtree_moves_descendants_and_pattern_routes`: with `subtree:true`, `ws/acme/x` and
    `ws/acme/{id}:onCreate` move too. A sibling `ws/acmeX` and its verbs do not.
14. `reown_leaves_other_owners_untouched_and_unreported`: Carol's `ws/acme/carols` is unchanged and
    missing from the response.
15. `reown_never_selects_native_verbs`: register a native verb with `exec.register_native_verb`
    under `ws/acme` (the pattern `owner_shadow_of_native_keeps_native_policy` uses,
    `http_tests.rs` ~14450). It is absent from `verbs`, and its policy is unchanged.
16. `reown_skips_and_counts_secret_slots`: on a `with_secrets` state (`http_tests.rs` ~188), Bob's
    slot under the mount gives `skipped.secretSlots == 1`, and the slot is still Bob's. The loop
    over backends is not required.

Per-verb effects:

17. `reown_clears_runs_as_and_invoker_grant`: `ws/acme:elev`'s entry reads
    `runsAsCleared:true, invokerCleared:true, paused:false`. `meta` lacks `runsAs`. Carol's invoke
    reports `carol`, neither `alice` nor `bob`.
18. `reown_pauses_a_moved_hook`: the hook's entry has `paused:true`. `meta` has `paused:true`. A
    create under the pattern does not fire it.
19. `reown_keeps_actions_deployed_by_and_history`: the policy actions are unchanged. `GET …/history`
    has the same entries, and `deployedBy` is still `bob`.
20. `reown_new_owner_resumes_the_hook_and_it_runs_as_new_owner`: Alice `PUT`s the hook's code
    unchanged. `paused` is gone, and a create runs the hook as `alice`.
21. `reown_code_put_keeps_runs_as_off_until_reregistration`: Alice's code `PUT` on `ws/acme:elev`
    leaves `runsAs` absent. Her `POST /v1/modules?…&runs_as=owner` restores it.
22. `reown_policy_resave_does_not_resume`: Alice GETs then PUTs the hook's policy; it is still
    paused.
23. `reown_old_owner_loses_manage`: Bob's policy `PUT` and `DELETE …/code` on a moved verb are
    `403`.
24. `reown_unblocks_a_strict_binding_root`: on a `fresh_state_bound(Strict)`-style state over the
    backend, Alice's deploy under Bob's `ws/acme` is refused. After the reown it is `201`.

Per-object effects:

25. `reown_object_move_fires_no_hook_and_publishes_no_event`: Carol's `onChange` marker hook on
    `ws/acme/{id}` (not moved, since it is Carol's) does not run when the reown moves `ws/acme/x`.
    The object's event topic has no new event.

Whole call:

26. `reown_is_idempotent_on_retry`: the second identical call is `200`, with empty `verbs` and
    `objects: 0`.
27. `reown_response_is_sorted`: `verbs` are sorted by route.
28. `reown_dry_run_changes_nothing_and_matches_the_real_shape`: the `dryRun` response equals the
    real one except for `dryRun`. The store is unchanged after the dry run.
29. `reown_partial_failure_is_500_with_counts` (mem only): wrap the store in a fault-injecting double
    in the style of `grants_exchange_tests.rs`'s `HookStore` that fails the second object write.
    The response is `500` with the counts done so far; a retry completes the move.
30. `reown_is_visible_to_a_peer_after_reload_route`: two executors share one store (the pattern of
    `wasm_exec/data.rs`'s `rollback_on_one_node_is_visible_to_a_peer_after_reload_route`). After a
    reown on node A, node B's `reload_route` shows the new owner and `paused`.

**Integration tests in `host/tests/adr0111_reown_log_lines.rs`** (a real host process with
`RESTACT_JWT_SECRET` and `RESTACT_ADMIN_REOWN=sub:op`):

31. `reown_boot_line_on`: stdout has `admin reown: on for [sub:op] (POST /admin/reown, ADR-0111)`.
32. `reown_boot_line_off_for_public`: with `RESTACT_ADMIN_REOWN=public`, stdout has the `off` line
    and stderr has one boot `warning:` naming `public`.
33. `reown_audit_line_is_one_escaped_record`: reown with a `path` containing a percent-decoded
    newline (the `FORGED_PATH_WIRE` technique) produces exactly one escaped `warning: admin reown
    by 'op': …` record.
34. `paused_skip_line_is_one_escaped_record`: a reowned hook on a forged path logs exactly one
    escaped `not fired: paused by an operator reown` record.

**Conformance** (`conformance/src/main.rs`; the runner reads `RESTACT_TOKEN_OPERATOR`):

- `OPT/ADMIN-REOWN-01` (`Level::Optional("admin-reown")`): advertised implies `POST /admin/reown`
  is not `404`. Alice's call is `403`. The operator's `dryRun` over a fixture is `200` and changes
  nothing.
- `OPT/ADMIN-REOWN-02` (`Optional("admin-reown")`, JS tier, skipped otherwise): the operator moves
  Bob's `runs_as=owner` verb and his `onCreate` hook to Alice. `meta` shows no `runsAs` and
  `paused: true`. A create under the hook's pattern does not run it. Alice redeploying the hook's
  code clears `paused`.
- Both check that `RESTACT_TOKEN_OPERATOR` is set, and skip with a reason when it is not.

**Script** (`scripts/conformance-test.sh`): mint `OPERATOR` (sub `conf-operator`) beside
`ALICE`/`BOB`, pass `RESTACT_TOKEN_OPERATOR="$OPERATOR"` to the runner, and add
`RESTACT_ADMIN_REOWN=sub:conf-operator` to **both** backend `env` lines.

**Acceptance.**

- Everything compiles with only the three scaffolding items.
- Unit tests 7-9 fail against the stub. Every HTTP test fails on `main` plus C2, where the route
  answers `404`. The integration tests fail for the missing route and lines.
- clippy is clean.

---

## Task C4: `admin-reown` (rust-host-engineer)

**Goal.** Make Task C3 green.

**Files.**

- `host/src/policy.rs`: `parse_reown_matchers` per ADR-0111 D3.
- `host/src/lib.rs`:
  - The boot block after the reset and checkpoint lines (~1310-1340). Read the env, call the
    parser, and print `admin reown: on for [...]` or `admin reown: off (<reason>)`. A non-empty but
    refused value emits one `warning:` on `TARGET_BOOT`.
  - Set `AppState.reown_policy`.
  - Mount the route beside `/admin/reset` (~1680): `POST` plus `OPTIONS`, both `404` when off.
- `host/tests/adr0100_b6_c7b_print_allowlist.rs`: add the new boot `println!`(s) to the allowlist.
- `host/src/discovery.rs` (~218): push `admin-reown` when `reown_policy.is_some()`.
- New `host/src/admin_reown.rs`: the handler.
  - Gate order exactly as `admin::admin_reset`: `not_configured`, `authenticate_in_span`,
    `sub_tokens::deny_unscoped`, `deny_anonymous_mutation`, then the matcher.
  - Then the body parse (strict: unknown members refused), `spawn_blocking` for the store work, and
    the response.
  - Authenticate only through `authenticate_in_span`; `spans_tests.rs` refuses a raw
    `authenticate_request` call anywhere else.
- `host/src/executors.rs`: `fn reown(&self, route: &str, from: &str, to: &str) ->
  Option<Result<ReownVerbOutcome, DeployError>>`.
  - Implemented in `host/src/wasm_exec/manage.rs` in the shape of `set_properties`, not
    `set_policy`. The handler holds the ADR-0108 D11 `verb_key_locks` entry for the route around
    the call (`management.rs` ~315; make it `pub(crate)`). Read the record and
    re-check `owner == from` (skip if not). Set `owner`, `runs_as_owner=false`,
    `invoker_grant=false`, and `paused=true` iff `crate::wasm_exec::is_lifecycle_hook(verb name)`.
    `put_deployment`, `index_record`, `notify_registry_change(route)`. No `apply_history`.
  - `host/src/process_exec.rs` delegates to `inner`, as `set_properties` does.
- Objects: enumerate with `store.list_objects()`. For each selected path: skip and count it if
  `exec.is_secret_mount_path`; otherwise, under `coordinator.with_locks`, reload the attributes,
  re-check `$owner` (absent means `anonymous`) equals `from`, set `$owner := to`, and `put_attrs`.
  Fire no hook and publish no event. Verbs come from the stored deployments (`store.deployments()`),
  never the registry, so natives are never seen.
- The audit line on `TARGET_MGMT`, every caller-supplied field through `crate::egress::escape_field`.

**Acceptance.**

- All of Task C3 is green on mem and fs locally (PostgreSQL in CI).
- `cargo test --workspace` passes, including every `host/tests/*.rs`.
- Hosted CI's conformance job passes `OPT/ADMIN-REOWN-01/02` on **both** executor backends. The
  process-isolation backend is the proof that a worker reads `paused` from the store.
- `make ci` (under `umask 022`) is green, or the box-hazard legs are green in hosted CI.

---

## Task D: docs, plugins and verbsmith wording (docs-keeper, or rust-host-engineer for `mcp/`)

**Files.**

- `docs/http-api.md`:
  - the `$owner` bullet (~97-111): ownership is fixed; restating is a no-op; anything else `403`;
  - the policy section (~326): the `owner` member table from ADR-0111 D1;
  - the admin sections (~497-530): `POST /admin/reown` with gate, body, refusals, response,
    `dryRun`, and what it does not move.
- `docs/configuration.md` (~381-384): a `RESTACT_ADMIN_REOWN` row (`sub:` only, off unless auth
  is configured, the boot lines).
- Plugin cheat-sheets:
  - `plugins/restact-client/skills/restact-data-plane/SKILL.md` (~57);
  - `…/restact-data-plane/references/objects.md` (~35);
  - `…/restact-auth-tokens/references/policy-matchers.md` (~57);
  - `…/restact-http-basics/references/http-cheatsheet.md` (~56).

  Each says `$owner` is fixed and may only restate the owner. None mentions `/admin/reown`
  (operator-only, not for agents). Then run `make plugins-sync`, review, and run
  `./plugins/tools/sync-vendored.sh --update-lock`.
- `mcp/src/verb_admin.rs` (~241): the `owner` hint becomes "a verb's owner is fixed (ownership
  never changes hands, ADR-0111), so it stays whoever deployed it". It keeps the words `owner` and
  `transfer`, or `mcp/src/bridge.rs`'s pin (~5486-5507) is updated in the same change.
  `mcp/src/admin_tools.rs` (~288) and `mcp/scripts/m1-resources.sh` (~129): wording only.
- `docs/deferred-issue-map.md` needs no change (historical).

**Acceptance.**

- `make plugins-check` is green.
- `rg -n -i 'ownership transfer|transfers? ownership' docs plugins mcp` returns only historical or
  "no transfer" text.
- `cargo test -p verbsmith` (bridge pins) passes.
- `make ci` is green.

---

## Whole-PR gate

- `make ci` under `umask 022`, plus hosted CI (PostgreSQL legs, conformance on both backends, spike
  and accessor scripts).
- A code-reviewer pass on the whole branch, not only per task. In particular, check that no
  `DeployOptions` caller was left to default `paused` the wrong way, and that every reown effect
  is in the one record write.
- The PR body says `Closes #254` and lists the ADR-0109 rebase items (ADR-0111 D8) for the stack.

## Follow-ups (GitHub issues, not rows)

- [restact#271](https://github.com/stackumi/restact/issues/271): an operator path to remove a
  departed principal's registrations and secret slots (filed with ADR-0111, sub-issue of #254).
- stackumi (orchestrator, at the pin bump that carries this): the `docs/spec-changes.md` and
  `docs/host-changes.md` rows; close stackumi/stackumi#566 as superseded; file a Verbs-panel
  `paused` follow-up only if stackumi enables reown.
