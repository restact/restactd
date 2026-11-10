# Engineering Expert — position (Phase 1)

Citation keys: **ADR** = `.claude/worktrees/fix-975/spec/decisions/0161-http-shaped-verbs-in-the-reference-host.md`
(6ea50f59); **plan** = `.superpowers/sdd/release-coord/975-plan.md`; **draft** =
`restact-specs-wt/975-http-verbs/draft-byrd-restact-http-verbs-00.md`; **CR** = `975-critical-review.md`. Code
lines are `origin/main` at a4f01255. The main checkout's local `main` (2782b37e) is 454 commits behind it, so line
numbers taken from it are stale (see F11).

## Verdict summary

ADR-0161 is buildable on this codebase. Its riskiest mechanisms rest on seams that already exist: ADR-0046's
per-frame buffered commit, the `WireRequest`/`WireResponse` hand-over, the `SharedState` claim pattern used by
idempotency, and `checkpoint_plan`. I found no structural blocker. I did find five gaps that neither the critical
review nor the architect raised, and each needs a small amendment before acceptance:

1. D9 silently removes `set-at-if` from every HTTP verb.
2. E12 billing moves only fuel and calls, so the other per-principal dimensions stay on `anonymous`.
3. A redeploy between the parent's and the worker's record lookups can let the worker commit writes while the parent
   answers 500.
4. A released build that does not know `HttpDecl.verify` runs a verify-gated verb **unverified**. That happens during
   a PostgreSQL rolling upgrade or an Fs binary rollback, and the scope fallback makes it likely.
5. The Fs guard's `fdatasync` sits on a synchronous trait called from async handlers.

The plan's critical path is misstated (T21 does not depend on T16). Corrected, it is shorter: about 930 sequential
implementer turns. The binding constraints are maintainer approvals, the shared heavy-gate locks and CI slots, and
merge churn in `wasm_exec.rs`. Agent throughput is not the constraint. The plan also has no CI wiring for its two
new suites, no secrets mount for conformance, and no `restact` CLI task.

## Proponent case

- **Reuse is real.** The commit predicate (D9) reuses ADR-0046's per-frame buffer. Main has seven
  `ctx.atomic_invocation` sites plus the setter (`host/src/wasm_exec.rs:1156,2178,2439,2492,2547,2638,3268,5115`),
  exactly the sites plan T6 lists (plan:268). So D9 is "replace one flag with a predicate", not new transaction
  machinery.
- **Isolation already carries what is needed.** `WireResponse` already returns events for the parent to republish,
  and `ran_produces` already handles one skew case. `worker_command` already hands switches over explicitly
  (`process_exec.rs:387` `RESTACT_DELEGATION`, `:393` `RESTACT_QUOTA_OBJECTS`) and strips `RESTACT_JWT_SECRET`
  (`:382`). D13 and D17 slot into that seam, and verification in the parent only (D17) means the worker never needs
  the secret.
- **The guard follows an existing pattern.** It copies the shape of `idem_claim` (`shared_state.rs:80`, single-flight
  then replay then release). D21's Fs record plus `checkpoint_plan` membership is a contained addition
  (`store.rs:4528` `STORE_ARTIFACTS`, `:4539` `checkpoint_plan`).
- **The pure-first sequencing works.** T3, T4 and T18 went from the plan commit (08:13) to review-approved in about
  45 minutes each (975-t3/t4/t18 logs: T4 08:31→09:01, T18 08:30→09:18, T3 09:04→09:51). The pure modules are
  well specified and TDD-able.
- **The release gate is cheap and correct.** Every black-box suite runs `target/debug`, while every shipped artefact
  is `--release` (`Makefile:43`, `Dockerfile:119`, `[profile.dist] inherits = "release"`). Keying it on
  `debug_assertions` costs no script changes and no extra clippy feature leg.
- **The test story is deterministic and needs no credentials.** HMAC fixtures are local, the key backend is the file
  secrets mount, `http-probe` scripts the setters, and every leg runs on both backends.

## Adversarial case

- **D9's blast radius is wider than the ADR says.** Making every HTTP frame atomic also imports ADR-0046's
  `set-at-if` refusal (`spec/decisions/0046-…md:50`; `wasm_exec.rs:2547-2549`; test
  `http_tests.rs:14201 atomic_invocation_refuses_set_at_if`). So no HTTP verb, a webhook receiver included, can do
  a compare-and-set at any server consistency level. The Consequences list mentions only foreign-write timing
  (ADR:551-552).
- **"The parent re-validates" (D13) is a response control, not a commit control.** Under isolation the worker opens
  the store and commits (`process_exec.rs:1-9`). The parent cannot undo that.
- **D20 is narrower than its rationale.** It moves fuel and calls (ADR:374-378). Storage bytes are charged to the
  frame principal (`wasm_exec.rs:2622`), egress to `principal.label()` (`egress.rs:1398`), and the guest-log budget
  to the invoker (`wasm_exec.rs:2074`). All three stay on the shared `anonymous` tenant for a verified delivery.
- **Wrong total; the time cost is churn.** The sizing undercounts lines. T3 and T4 alone are about 2,900 lines
  (1,768 of them tests) for 230 of 2,900 turns (`git diff --stat 9176c21b..feat/975-t3`). The time cost is merge
  churn, not typing. Since 2782b37e, main has changed `wasm_exec.rs` by 569 lines, `store.rs` by 1,260 and
  `process_exec.rs` by 319, which are exactly T5, T6, T8 and T17's files.
- **Two CI artefacts are missing.** The plan adds `scripts/http-verbs-test.sh` and `scripts/webhook-test.sh`
  (plan:337, 640) but never wires them into `scripts/ci/lanes.txt`. Its webhook conformance checks would "skip with a
  reason" (plan:667), and in our CI they always would: `scripts/conformance-test.sh:118` starts hosts with no secrets
  mount.

## Findings

**F1 (high, new). D9 removes `set-at-if` from HTTP verbs, and nothing says so. (Q1)**
- **Evidence.**
  - ADR-0046's amendment refuses `set-at-if` in any atomic frame with `unsupported-consistency`
    (`spec/decisions/0046-atomic-invocation-consistency.md:50`; `wit/object.wit:128-135`; `wasm_exec.rs:2547-2549`).
  - T6 replaces that very site's flag with the per-frame predicate (plan:268).
  - The draft's commit section forbids keeping a frame's writes on an error return, so admitting a synchronous CAS
    would recreate ADR-0046's dangling-reference problem. The refusal is therefore correct, but it is an undocumented
    consequence.
  - I found no compare-at-commit in the atomic path. The "read set" in `wasm_exec/data.rs:15` is ADR-0083's
    cache-dependency collector, not a validation set. Two concurrent HTTP frames that both read "absent" and then write
    will both commit.
- **Impact.**
  - The draft's own advice, "a verb that must act once per event deduplicates on the event identifier", has no
    race-free primitive inside the HTTP verb.
  - The workable pattern is already half-stated (ADR:549-550): publish an event (D10), and dedupe with `set-at-if`
    in the subscriber, which is not atomic below `atomic-invocation`.
  - Discovery stays honest. `object-cas` remains advertised because non-HTTP verbs can use it.
- **Needs** A-engineer-1.

**F2 (high, new). E12 attribution covers only fuel and calls. (Q1, abuse economics)**
- The per-principal dimensions split into rates, which reset with the window, and levels, which do not.
  - **Rates.** Fuel and calls (moved by D20), egress calls, bytes and wall time (`egress.rs:1398`, subject to
    `RESTACT_QUOTA_WINDOW_SECS`, `docs/configuration.md:293`) and the guest-log token bucket (`wasm_exec.rs:2074`).
  - **Levels.** Storage bytes ("a level, not a rate", `docs/configuration.md:184-185`, charged to the frame
    principal at `wasm_exec.rs:2622`) and the object count, per `$owner` (`:186`).
- **The rates should follow the cost account.** Their purpose is the one D20 serves for compute. Without the move, one
  owner's busy sender exhausts the shared anonymous egress and log budgets for every other anonymous caller. That is
  the same cross-tenant starvation D20 fixes for fuel.
- **The levels cannot sensibly move.**
  - Objects that a verb running as anonymous creates are owned by `anonymous`, and a later delete credits
    `anonymous`. Moving the debit alone would break the ledger.
  - The ADR should state the residual: a receiver running as the caller fills the shared anonymous storage and object
    counts. A receiver that stores data should run as its owner (`runs_as=owner`), so the levels land on the owner.
- **One more quirk.** Under isolation with `RESTACT_QUOTA_STORAGE_BYTES` set, every verb binary write is refused
  (`wasm_exec.rs:2623`, `quota.rs` `worker_storage_unmetered`). This is pre-existing, but webhook receivers inherit
  it, and the webhook docs should say so.
- **Needs** A-engineer-2.

**F3 (high, new). TCB under process isolation: commit integrity lives in the worker, and record skew can persist
writes under a 500. (Q1, TCB)**
- **Where the commit happens.** The worker is a fresh process that "opens the same durable store, loads the verbs,
  and runs the whole composition tree locally" (`process_exec.rs:1-9`). It also inherits `RESTACT_DATABASE_URL` on
  PostgreSQL.
  - The D9 commit and discard, the D18 entry gate and the D3 off switch therefore all run in the worker.
  - D13's "the parent never takes the status as given" (ADR:266-268) protects the wire response only.
  - That is fine, because the worker is the same trusted binary. But the ADR should say plainly that commit integrity
    under isolation rests on the worker's host code, and that a wasmtime escape in the worker already reaches the store
    (true today, not new).
- **The skew bug.**
  - `WireRequest` carries no record identity (`process_exec.rs:29-80`: `root`, principal fields,
    `advertised_features`, `blob_scope`, and no deployment hash). The parent validates against its record; the worker
    runs and commits against its own.
  - A redeploy between the two lookups can produce a worker that commits under a new record while the parent, judging
    by the old record (redirect grant, `http_produces`, or "not an HTTP verb"), answers `500 invalid-verb-response`.
    That breaks the draft's "never tell its caller a request failed while writes persist".
  - It also lets a delivery verified against record A run record B's code under A's verified mark and A's cost
    account.
- **The fix.**
  - Pin the record in `WireRequest`: the deployment's content hash plus a digest of the `HttpDecl`.
  - The worker refuses a mismatch **before running**, with a retryable `503 unavailable`. Nothing has committed, and
    the parent releases the replay claim.
  - Hand over the two switch values explicitly, as `RESTACT_DELEGATION` is (`process_exec.rs:387`), or through the
    existing `advertised_features` field, rather than re-parsing env in the worker. That way the parent and the worker
    cannot disagree.
- **Needs** A-engineer-3.

**F4 (high, new). Version skew lets a verify-gated verb run unverified. (Q1, multi-node)**
- `DeploymentRecord` (`store.rs:74-75`) has no `deny_unknown_fields`. Plan T20 explicitly rejects it for `HttpDecl`
  (plan:607), on the grounds that "no main build writes `verify` before this task merges, and T26 keeps an unfinished
  token out of releases". That reasoning covers one build, not two released builds sharing one store.
- **Path 1: PostgreSQL rolling upgrade.**
  1. Under the scope fallback (plan:33-36), release N ships `HttpDecl` without `verify`, and N+1 adds it.
  2. A running N node gets the peer `NOTIFY` (`coordinator.rs:42`, `pg/events.rs` `restact_deployments`) and
     reloads the record that an N+1 node wrote.
  3. serde drops `verify`, and the N node serves a plain HTTP verb to any anonymous sender.
  - `MIGRATOR.run` (`pg/mod.rs:216`) stops a *restarting* N node once N+1 has migrated, but not an already-running
    one.
- **Path 2: Fs binary rollback, on a single node.** `STORE_FORMAT` stays `restact-fsstore/1` (`store.rs:4521`). An N
  binary started on an N+1 data directory opens it and serves the verify-gated record unverified.
- **This defeats D3's "it never runs unverified" (ADR:123-124).**
- **The cheapest fix.** Put `verify` (the scheme and reference shape) into `HttpDecl` in PR 2, and have T7a refuse a
  verify-gated record with 501 whenever `webhook-verification` is not live. Every build that can ever be released
  then knows the field and fails closed.
- **Needs** A-engineer-5.

**F5 (medium). Other multi-node behaviour the documents leave implicit. (Q1)**
- **Per-node switches.** Each node reads its own environment, so mixed settings produce per-node discovery and
  per-node 501s. The docs should say all nodes need identical `RESTACT_VERB_HTTP_*` and `RESTACT_WEBHOOK_*` values.
  Treat this as an operator rule; enforcing it costs more than it saves.
- **Per-node in-flight caps.** `PrincipalInflight` is an in-process map (`principal_inflight.rs:53-87`), so the D20
  webhook slot is per node, and an owner's effective concurrency is N × cap. This is the same documented degradation
  as the per-node storage tally (`docs/configuration.md:185`). State it.
- **The PostgreSQL claim's cost and thread use.** It runs `backend.block` (`pg/mod.rs:680` `run_blocking`, which
  blocks the calling thread on `recv_timeout`). `webhook_claim`, `webhook_accept` and `webhook_release` must be
  called from the blocking pool, never from the reactor, as the existing `spawn_blocking` store calls are
  (`lib.rs:2400`).
- **The key cache's 30 s cross-node staleness** is already stated. It is acceptable.

**F6 (medium). Abuse economics for anonymous senders. (Q1)**

| Sender | What it costs the host | Bound |
|---|---|---|
| Forged delivery, malformed or stale headers | Body buffered, then steps 1–4 | `RESTACT_MAX_INFLIGHT` (256) and the 60 s body deadline, as on every `/v1` route; the 12 MiB router limit (`lib.rs:2907-2909`) predates this ADR |
| Forged delivery, well-formed headers | Step 5's uncached store reads (mount, `verifiers` listing, owner `read`; ADR:325-327), a cached key, one HMAC | HMAC is bandwidth-bound for the attacker: at roughly 1–2 GB/s per core, 12 MiB is a few ms, and saturating `max(2, cores/2)` permits takes multi-GB/s ingress (my estimate, research R2). Store reads cost about the same as an anonymous `GET /v1/<obj>` today: 2–3 PostgreSQL queries with no per-sender bound |
| Key-backend pressure | — | One resolve per reference per 5 s, through the negative cache plus the `try_acquire` refresh. Sound |
| Verified flood from a compromised sender | Bills the owner's webhook account | Fuel and calls are bounded only when quotas are configured; the reference default configures none, so only the in-flight slot bounds it (plan §7 item 7). Guard exhaustion is fixed by the per-owner cap (CR F1) |

- **Verdict.** No new amplification class exists. The residual new cost is step 5's store reads on forged
  well-formed traffic. A server that checked the MAC with a cached key *before* the revocation reads would remove
  them, but the draft fixes the step order (draft:768-806). Only the answer to a forged delivery for a revoked key
  would change (403 versus 503). This is a post-release optimisation, not a blocker; file it as an issue if a load
  test shows PostgreSQL pool contention.
- **F2's rate dimensions are the real economic gap.**

**F7 (medium). Fs and PostgreSQL guard mechanics. (M6)**
- **(a) fdatasync on a synchronous trait.** `SharedState` is a synchronous trait (`shared_state.rs:74`), and Fs
  `webhook_accept` must `fdatasync` before the response (ADR:421).
  - Called inline from the async `:verb` arm, it stalls a reactor thread for the fsync's duration.
  - Run it on the blocking pool. Append under the mutex and `fdatasync` *outside* it, so concurrent accepts share one
    flush (group commit).
  - Without that, Fs throughput is about 1/fsync-latency deliveries per second per node (research R3).
- **(b) The worker opens the store too.** Every isolation worker opens the store per invocation (`process_exec.rs:8`).
  - The guard file's load, compaction and `.tmp` cleanup must live only in the parent's `SharedState` construction,
    never in `FsStore::open`. Otherwise every worker would compact, or race the parent's rename.
  - T17's brief does not say this.
- **(c) The admin reset.** `wipe_all` iterates `STORE_ARTIFACTS` (`store.rs:4398`). The ADR's skip (ADR:433-437) is
  right, and T17 needs a test that a reset leaves the file and its open handle intact.
- **(d) The migration number.** It is not 0012 or 0013. `origin/main` has `0012_registration_outcomes.sql` and
  `0014_blob_refs.sql`, and `feat/1004-run-at` holds `0013_schedule_run_at.sql`. Plan:507's "0013 is absent on main"
  is a trap: the next free number today is **0015**. Fix the brief to say "one above the highest on `origin/main` at
  filing, never a gap" (research R1 covers sqlx's ordering rules).
- **(e) Two copies of the same counting rule.** The PostgreSQL count refreshes every 10 s (ADR:442-444), while Mem and
  Fs count exactly. Two implementations of "count pending plus accepted, unexpired" need one shared test table run
  against all three stores. T17's split, Mem with the shared tests first (plan:491), already allows for that.

**F8 (high, for Q2). The critical path as stated is wrong; corrected, it is shorter and realistic, and the risk is
elsewhere.**
- **Stated** (plan:762): item 1, then T1 → T5 → T6 → T8 → T15 → T16 → T21 → T22.
  - The dependency lists disagree: T21 depends on T15, T17, T18, T19 and T20 (plan:612), not on T16. T22 depends on
    T21, T16 and T26 (plan:665).
- **Real webhook path:** T1(120) → T5(150) → T6(120) → T8(110) → T15(120) → T21a+b(190) → T22(120) = **930
  implementer turns**, in eight dispatch cycles.
  - T16 (140) runs beside T21 and joins at T22.
  - At the plan's own ratio (4,800–6,300 total over 2,900 implementer turns, plan:759-760), this is about 1,550 to
    2,050 sequential agent turns.
- **Verb-only path (the fallback):** T1 → T5 → T6 → T8 → T15 → T16 = **760**.
- **Calendar.**
  - Observed velocity (F-proponent) says agent time is not the bottleneck. Pure 100–130-turn tasks closed in about
    45 minutes with review.
  - Engine tasks will be slower, because each needs black-box suites on both backends under the two shared heavy-gate
    locks (CLAUDE.local.md).
  - Realistic critical-path wall time once approvals land is 3 to 5 days. The plan's 8–12 days (plan:763) is
    achievable and mostly slack, **provided** item 1, the `wit/` approval and the schema approval land first. They
    gate T1, and T1 gates everything on lane A (plan:23-31).
- **The three real schedule risks, in order:**
  1. **Approval latency** on item 1, `wit/`, the schema and ADR acceptance.
  2. **Merge churn in T5, T6 and T8's files.** See the adversarial case. PR 3 (T5–T8) would be a long-lived branch
     against the busiest files in the repository.
  3. **Heavy CI slots.** The seven PRs need seven-plus authoritative heavy runs (`suites` has a 75-minute timeout,
     `ci.yml:446`), with re-merges whenever main moves.
- **Sizing corrections.**
  - T5 at 150 turns is at the dispatch ceiling, and it bundles the engine, `invoke_http` on **three** `Executor`
    implementations (`executor_impl.rs:12`, `process_exec.rs:895`, and the test `ConflictExec` at
    `admin_reown_tests.rs:1441`; the plan names only one, plan:238), the setters and a new example. Split it.
  - Lines: T3 and T4 alone give about 2,900, so expect ADR-0109 scale (+19k), not 9–12k. That matters for the review
    budget, not the path.
- **Needs** A-engineer-6.

**F9 (for Q2). What to cut first.**
1. **Make the scope-fallback trigger concrete now** (not re-litigating scope, only the trigger).
   - Proposed trigger: if T16 has merged and T21b has not, N days before the flip, invoke the fallback.
   - The webhook half carries most of the new infrastructure: the first durable shared state on Fs, a PostgreSQL
     migration, a key cache, a conformance crypto dependency and a secrets-mount CI leg. Cutting it removes 310 turns
     from the critical path (930 → 760) and the riskiest PR (PR 6).
   - Condition: A-engineer-5 lands regardless, or the fallback ships F4's fail-open.
2. **Then trim things off the critical path, but only if lanes are starved.**
   - First, T23's `_meta` carriage. The bridge must still hide verify-gated verbs.
   - Then T12 and T13 (180 turns), which change both runner TCBs and force a runner re-pin
     (`RESTACT_BUILD_{JS,PY}_RUNNER_SHA`). Wasm-only HTTP verbs at the flip is a DX loss, not a correctness one.
   - Neither cut shortens the path.
3. **Never cut:** T7a, T8 (isolation parity), T26, A-engineer-3 and A-engineer-5, and the CI wiring (F10). Each
   protects a fail-closed property.

**F10 (high). CI and test wiring is missing from the plan. (M10)**
- **(a) Suite lanes.** `scripts/http-verbs-test.sh` and `scripts/webhook-test.sh` are absent from
  `scripts/ci/lanes.txt` and from any task's Files list.
  - Without them the `suites` job never runs them, and the black-box suites pass only locally.
  - The job's budget comment is "~29 min serial; ~13 at 3 lanes" against a 55-minute step and a 75-minute job
    (`ci.yml:444-446`). Each new suite needs a lane assignment and a measured duration, checked by
    `scripts/ci/test-lanes.sh`.
- **(b) PostgreSQL legs.** They go in `scripts/postgres-test.sh` under the 25-minute `postgres` job
  (`ci.yml:626`). Measure them; T17, T21 and T22 add PostgreSQL cells.
- **(c) Conformance.**
  - `scripts/conformance-test.sh:118` sets `RESTACT_CONFORMANCE_REQUIRE_FEATURES` with no secrets mount, so T22's
    checks would skip vacuously in our own CI.
  - Add a secrets-mount leg with a seeded test key, and put both tokens in the required list once switched on.
    "Skip with a reason" stays right for third-party servers only.
- **(d) A crypto dependency for conformance.** The conformance crate depends only on `ureq` and `serde_json`
  (`conformance/Cargo.toml`), and it must now sign deliveries.
  - Use `hmac` and `sha2`, already locked through `host/Cargo.toml:108,113`. That adds nothing new to the supply
    chain, but it is a new dependency of the conformance crate, which cargo-deny must clear.
- **(e) The release gate on the real artefact.** `scripts/ci/image-boot-smoke.sh --release` already boots the release
  image. Add a cell that sets each unfinished token's switch and expects a boot refusal naming the variable. That
  tests F6's mechanism on the artefact that ships, with no credentials.

**F11 (medium). Smaller plan defects.**
- **(a) No task for the `restact` CLI.**
  - `DeployArgs` has no `--http`, `--request-headers`, `--http-produces`, `--redirects`, `--verify` or
    `--verify-secret`. `RunsAsArg` has only `Owner` (`cli/src/commands.rs:48-50,97`; `--runs-as` sends only
    `runs_as=owner`, `:444-446`). `--query` belongs to `CallArgs` (`:124`), not to deploy.
  - So F5's ruling, "an explicit `runs_as` of either value", cannot be expressed through the project's own CLI, and
    plugins-e2e cannot drive an HTTP deploy.
  - The task is about 60 turns, plus `scripts/cli-test.sh` cells, `docs/cli.md`, the cheat-sheets, and the next pinned
    release for `restact-pins.env`.
- **(b) The idempotency envelope has no format tag.** `encode_replay` writes a 4-byte length, then the content type,
  then the bytes, with no version tag (`invoke.rs:647-662`). T7 extends it with the status and headers. With no
  deployments a format change is fine (no back-compat), but add a leading version byte now so later changes stay
  cheap.
- **(c) A stale checkout.** Plan T6's line numbers match `origin/main`. Any brief written from the main checkout's
  local `main` (454 commits behind) will cite stale lines. Tell implementers to branch from `origin/main`.
- **(d) The bench script.** `scripts/bench-invoke.sh:49` builds with `--release`, so HTTP verbs cannot be benchmarked
  until switch-on. The ADR accepts this cost (ADR:115-116). Fine.

**F12 (for Q3). Draft sentences for PR #90.**
- **Endorse from plan §7:**
  - 1 (MAY refuse an action call graph)
  - 2 (events)
  - 3 (`Location` origin)
  - 4 (preconditions on non-200; one sentence, cheap)
  - 5 (a credential on a signed delivery)
  - 6 (concurrency follows the cost account)
  - 7 (bound "whenever the owner's account is bounded")
  - 8 (scheme fields versus the ceiling)
  - 12 (MAY refuse clearing `verify` without `runs_as`; makes F5 conformant on paper)
  - 13 (default ceiling names on the fixed deny)
  - 14 (`rate-limited` wording)
- **Keep in host docs, not the draft:** 9 and 10 are informative.
- **Not a draft item:** 11 is issue text.
- **Add:**
  - **N1.** "A server MAY refuse `set-at-if` in an HTTP verb's frame or beneath it, with `unsupported-consistency`."
    This is the corollary of the commit section (F1). The Anti-replay paragraph should also point to deduplicating in
    a subscriber.
  - **N2.** Under E12, say which costs are "compute cost". Recommended: windowed rates (fuel, calls, egress) follow
    the webhook account; standing levels (storage, object counts) stay with the object owner (F2).
  - **N3.** The T18 reading: a bare standard-webhooks `v1` entry.
  - **N4.** The T4 reading: the 8,192-byte raw and stored header totals.

## Research questions

- **R1.** For the sqlx version pinned in `Cargo.lock`:
  - does `Migrator::run` refuse a database holding an applied version that is absent from the binary (`VersionMissing`
    unless `ignore_missing`)?
  - does it apply a lower-numbered migration added after a higher one was applied (0013 after 0014)?

  This decides F4's restart behaviour and F7(d)'s numbering rule.
- **R2.** On a 4c/8t x86-64 (discovery's class), what is the single-core throughput of HMAC-SHA256 for
  `ring` 0.17 versus RustCrypto `hmac` 0.13 plus `sha2` 0.11, for 1 KiB and 12 MiB inputs? This sizes the
  forged-flood economics in F6 and the MAC semaphore.
- **R3.** For small appends followed by `fdatasync`, what are typical p50 and p99 latencies on local NVMe ext4 and
  btrfs, on cloud block volumes (EBS gp3, a PD-balanced class), and on a common k8s CSI volume (Longhorn)? This
  decides whether F7(a)'s group commit is needed for plausible delivery rates.
- **R4.** Sender retry semantics:
  - Is a GitHub manual or automatic redelivery byte-identical, giving the same MAC and so a `200` replay?
  - Do Stripe and Standard Webhooks (Svix) re-sign retries with a new timestamp?
  - Do major senders treat `409` as retryable, and with what backoff?

  This decides whether D21's `InFlight 409` interacts well with real retry loops.
- **R5.** What are the maximum webhook payload sizes for GitHub, Stripe, Slack, Shopify and Standard Webhooks, set
  against the 12 MiB default of `RESTACT_WEBHOOK_MAX_BODY_BYTES`?

## Proposed amendments

- **A-engineer-1 (D9 Consequences, T6, T24/T25; M3).**
  - Add to ADR Consequences: "An HTTP frame is atomic at every level, so `set-at-if` in it or beneath it fails with
    `unsupported-consistency` (ADR-0046's amendment). `object-cas` stays advertised for other verbs. A receiver that
    must act once per event publishes an event and deduplicates with `set-at-if` in the subscriber."
  - T6 adds a cell, on both backends and in Wasm, JS and Python, showing that `set-at-if` from an HTTP frame is
    refused at `eventual`.
  - T25's webhook guide documents the subscriber dedupe pattern.
  - PR #90 candidate N1.
- **A-engineer-2 (D20; M5).**
  - Replace "Billing" with a table of every per-principal dimension and its key for a verified delivery.
    - **Cost account:** fuel, calls, egress calls, bytes and wall time (`egress.rs:1398`), the guest-log bucket
      (`wasm_exec.rs:2074`), and the in-flight slot.
    - **Frame principal or `$owner`, stated as residual:** storage bytes (`wasm_exec.rs:2622`) and object count.
  - Add the residual: a receiver that runs as the caller fills the shared anonymous storage and object counts. Use
    `runs_as=owner` for receivers that store data.
  - T19 extends its tests to egress and the log bucket. PR #90 candidate N2.
- **A-engineer-3 (D13, T8; M4).**
  - **(a)** D13 gains: "`WireRequest` pins the record: the deployment's content hash and a digest of `HttpDecl`. The
    worker refuses a mismatch before running, with `503 unavailable`, and the parent releases any replay claim. The
    verified mark and the cost account are bound to that pin."
  - **(b)** D13 states that under isolation the worker's host code performs the commit, the entry gate and the off
    switch, and that the parent's re-validation governs the response only.
  - **(c)** The switch values reach the worker as an explicit hand-over (`worker_command`, as `RESTACT_DELEGATION`),
    never through a re-parse.
  - **(d)** T8 adds a cell: a redeploy between the parent's lookup and the worker's start yields the `503` and no
    persisted write. A test seam delays the worker's start.
- **A-engineer-4 (D21, T17; M6).**
  - **(a)** Fs `webhook_accept` runs on the blocking pool. It appends under the mutex and calls `fdatasync` outside
    it, coalescing concurrent accepts. PostgreSQL claim, accept and release are likewise called only from blocking
    context.
  - **(b)** The guard file's load, compaction and `.tmp` cleanup run only in the parent's `SharedState`
    construction, never in `FsStore::open`, which every worker calls. Add a test that a worker open leaves the file
    untouched.
  - **(c)** T17's migration is "one above the highest on `origin/main` at filing" (0015 today), never a gap.
  - **(d)** One shared cap-semantics test table runs against Mem, Fs and PostgreSQL.
- **A-engineer-5 (D4, D3, PR 2; M9).**
  - `HttpDecl.verify` (scheme, reference, `accepted_by`) enters the record in **PR 2**, with T3 and T7a, and T7a's
    501 covers "verify present while `webhook-verification` is not live". This holds whether or not the fallback is
    invoked.
  - Add a T7a test: a stored record JSON carrying `http.verify`, loaded by a build with webhook verification off,
    answers 501 at every entry (the `:verb` route, the facet and accessor dispatch).
  - T20 then adds only the deploy-side parameters and rules.
  - The alternative, equivalent in safety, is `deny_unknown_fields` on `HttpDecl` with a fail-closed
    skip-and-log on record load.
- **A-engineer-6 (plan §5, §2; M10).**
  - **(a)** Correct the critical path to T1 → T5 → T6 → T8 → T15 → T21a → T21b → T22 (about 930 implementer turns),
    with T16 in parallel from T15 and joining at T22. The verb-only path is T1 → … → T15 → T16 (about 760).
  - **(b)** Split T5 into two dispatches:
    - T5a: `HttpEntry`, `HttpOutcome`, `invoke_http` on all three `Executor` impls, `HostState.http`, and the
      sticky refusal;
    - T5b: the setters' host impls, assembled validation, and `examples/http-probe`.
  - **(c)** Land T6's flag-to-predicate refactor first, as a no-behaviour-change commit merged to main early, to
    shrink the conflict surface in `wasm_exec.rs`.
  - **(d)** Re-estimate code size at 15–25k lines, which sizes the review budget.
  - **(e)** Give the fallback a concrete trigger checkpoint (F9.1).
- **A-engineer-7 (plan T8, T21, T22, T26; M10).**
  - Add `scripts/ci/lanes.txt` entries, with lane and measured duration, for `http-verbs` and `webhook` to the T8
    and T21 Files lists.
  - Add the PostgreSQL cells to `scripts/postgres-test.sh` within the job budget.
  - Add a secrets-mount conformance leg in `scripts/conformance-test.sh`, with both tokens in
    `RESTACT_CONFORMANCE_REQUIRE_FEATURES` once switched on.
  - Add `hmac` and `sha2` to `conformance/Cargo.toml`, cleared by cargo-deny.
  - Add an `image-boot-smoke.sh --release` cell asserting the release-gate refusal (T26).
- **A-engineer-8 (plan, new task T27; M5, M10).**
  - Owner: host-engineer. About 60 turns. Depends on T3, T20.
  - Scope: `restact deploy` gains `--http`, `--request-headers`, `--http-produces`, `--redirects`, `--verify` and
    `--verify-secret`, and `RunsAsArg` gains `Caller`.
  - Also: `scripts/cli-test.sh` cells, `docs/cli.md`, the cheat-sheet rows and a `restact-pins.env` bump at the
    release ritual.
- **A-engineer-9 (plan T7; minor).** The idempotency replay envelope gains a leading format byte (`invoke.rs:647`).
- **A-engineer-10 (docs, T24/T25; M5/M6).** Document four things:
  - identical `RESTACT_VERB_HTTP_*` and `RESTACT_WEBHOOK_*` values across nodes;
  - the per-node in-flight slot (N × cap);
  - NTP (already planned);
  - the isolation and `RESTACT_QUOTA_STORAGE_BYTES` binary-write refusal for receivers.

## Provisional votes

- M1: approve. Weighed for build cost only; the WIT text is a maintainer's standard change. The change is mechanical:
  two `HOST_INTERFACES` entries (`wasm_exec/types.rs:495`) and six to twelve SDK world mappings. ADR-0116 still
  admits additive worlds after adoption, so a wrong text, not lateness, is the risk.
- M2: approve
- M3: approve-with-conditions: A-engineer-1. The ADR and the T6 tests state and pin that `set-at-if` is refused in
  every HTTP frame, and the docs give the subscriber-dedupe pattern.
- M4: approve-with-conditions: A-engineer-3. A record pin in `WireRequest` refuses a skewed worker before it runs;
  D13 states that commit integrity rests on the worker's host code; the switches are handed over explicitly.
- M5: approve-with-conditions: A-engineer-2, the dimension table with egress and the guest-log bucket on the cost
  account and the storage and object residual stated, and A-engineer-8, the CLI able to state `runs_as=caller` so
  F5's wording is usable. The F5 wording itself: approve.
- M6: approve-with-conditions: A-engineer-4. Fs `fdatasync` runs off the reactor with group commit; guard file
  maintenance happens in the parent only; the migration number is fixed against `origin/main`; one shared
  cap-semantics test table covers all three stores.
- M7: approve
- M8: approve
- M9: approve-with-conditions: A-engineer-5, so `HttpDecl.verify` and its 501 land in PR 2 and no released build can
  run a verify-gated record unverified, plus the A-engineer-7 release-image boot cell. The `debug_assertions`
  mechanism itself: approve.
- M10: approve-with-conditions: A-engineer-6 (the corrected critical path, the T5 split, the early predicate
  refactor, the re-estimate and the fallback trigger), A-engineer-7 (CI lanes, the PostgreSQL legs, the conformance
  secrets leg and dependency, the release-gate cell) and A-engineer-8 (the CLI task).
- M11: approve. Weighed lightly; names are outside my lens beyond confirming that the env names parse under
  `parse_switch` and do not collide.
- M-final: approve-with-conditions: A-engineer-1 to A-engineer-5 are written into ADR-0161 before acceptance, and
  A-engineer-6 to A-engineer-10 into the plan before T5 is dispatched.
