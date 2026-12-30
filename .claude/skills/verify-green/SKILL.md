---
name: verify-green
description: Use to decide which gate to run and to triage a red leg — before claiming a task is done, after a leg fails, or when deciding whether a failure is a real break or a load-induced flake. Covers the make ci / make suites / per-suite ladder, what can and cannot run locally (port conflicts), and the flake-binning rule.
---

# verify-green

Every task ends here. This is the ladder and the triage — not a description of what each leg
contains (`make help` lists the targets; CLAUDE.md §"Build / run / test" describes them;
`.github/workflows/ci.yml` is what CI actually runs).

## Pick the tier

| Tier | Command | Mirrors CI job | Runs locally? |
|---|---|---|---|
| Static guards | `make ci-static` (toolchain pin, old-name, bin-name, sdk-wit, bindings, openapi-validate, js-test, classify self-test, workflow lint (actionlint + zizmor), check-c4 (the C4 model against the source tree), adr-check; compiles no crate) | `static` (runs on every PR, docs-only included) | yes |
| Unit + lint | `make clippy` + `cargo test -p <pkg> [filter]` | part of `lint-test` (workspace minus restactd) | yes |
| restactd's whole suite | `make host-tests` (builds both runners + examples; JS/PY/DEMO/SDK required; ~10 min) | the `suites-host` job (`host-tests.sh`) | yes |
| Full gate | `make ci` (`ci-static`, `check-unsafe`, clippy + clippy-features + clippy-guests, workspace tests minus restactd, `host-tests`, runner tests, `cargo deny`, `secrets-scan`, plugins-check) | `static` + `lint-test` + the `suites-host` job + `supply-chain` + `plugins-static` | yes |
| One black-box suite | `make <suite>` (`smoke`, `conformance`, `auth-test`, `egress-test`, …) | one step of `suites-lanes` | see the port caveat below |
| All black-box suites | `make suites` (`host-tests.sh`, then `scripts/ci/lanes.sh` over `scripts/ci/lanes.txt`: warmup builds + spike-smoke, then lanes A/B/C; serial by default, `RESTACT_LANES=3` runs the three lanes in parallel) | `suites-host` + `suites-lanes` | see the port caveat below |
| One lane entry, or the plan | `RESTACT_LANES_ONLY=<label> scripts/ci/lanes.sh` runs just that entry (labels are in `scripts/ci/lanes.txt`); `RESTACT_LANES_DRY_RUN=1 scripts/ci/lanes.sh` prints the plan and runs nothing | one entry of the `suites-lanes` lanes step | see the port caveat below |
| otel leg | `make ci-otel` | `otel` (path-gated on a ready PR) | yes |
| Library tests with a database | `cargo test -p restactd --features postgres --lib [filter]` with the env of the `postgres-lib` job in `ci.yml` (needs a PostgreSQL server, both runners and the example verbs) | `postgres-lib` (nightly and manual runs only) | yes, filtered |
| Conformance suite on PostgreSQL | `RESTACT_CONFORMANCE_LEGS=postgres RESTACT_DATABASE_URL=<admin URL> ./scripts/conformance-test.sh` (needs a PostgreSQL server and both runners) | `postgres-conformance` (nightly and manual runs only) | yes |
| PostgreSQL leg | `make postgres-test` (needs docker; builds `--features postgres`) | `postgres` (path-gated on a ready PR) | yes |
| wasm-runner leg | `make test-wasm-runner` (builds the pair and three example verbs; needs cargo-component) | `wasm-runner` (path-gated on a ready PR) | yes |

Run the **smallest tier that covers the change** while iterating, then the tiers CI will run on the
PR. PRs open as drafts (`gh pr create --draft`), and a draft runs only the light jobs (`classify`,
`static`, `plugins-static`, `supply-chain`, and the final `suites` check) and, unless every changed path is on the docs skip-list, the compile
gate `gate` (about 3 minutes; a red one also fails `suites`), so the local tiers carry the iteration. The heavy jobs
(`lint-test`, `suites-host`, `suites-lanes`, `postgres`, `otel`, `wasm-runner`; the final `suites` check follows them) start at `gh pr ready` unless every
changed path is on `classify-changes.sh`'s docs skip-list; a ready PR whose base is not `main` (a stacked PR) runs everything; on a ready PR into `main`, `otel`, `postgres`, `wasm-runner`,
and the `suites-lanes` job's `plugins-e2e` and `mcp` entries run only when the changed paths need them
(`scripts/ci/classify-jobs.sh`), and manual runs run everything. A push to main runs everything unless every path changed since the last successful main run is on the docs skip-list (a docs-only push is light; no successful run to diff against means heavy). A host change
that alters observable behaviour needs its black-box suite on **both backends** (the suites run
in-process and `RESTACT_ISOLATION=process` themselves) and, if storage is touched,
`make postgres-test`. Rust bumps also need `make clippy-features` and `make clippy-guests`.

## Merge check

Merge only when every check is green on the PR's CURRENT head SHA, from a run made while the PR was
ready: `lint-test` (job "clippy + unit tests") and `suites` (job "spike-smoke + conformance (JS + Python
required)", the verdict over `gate`, `suites-host` and `suites-lanes`) are `success`, or `classify` gave
`heavy=false` (docs-only). Read the job itself (`gh run view <id> --json jobs`), not the run's conclusion: right
after `gh pr ready` the draft run on the same SHA still shows success with `lint-test` skipped, and
`gh pr checks` can exit 0 on it before the new run registers. Never re-run an old run to pick up a
CI change: a re-run reuses that commit's `ci.yml`, so push or merge main instead.
After a push, wait until that push's run appears (`gh run list --commit "$(git rev-parse HEAD)"`)
before `gh pr ready`, and push nothing between the last commit and ready: if `ready` is processed
before the push reaches the PR, its run builds the old SHA.

## The port caveat (read before running a black-box suite)

When another process holds `:8080`, a suite left on its
default port fails its preflight (exit 2, naming the process that holds the port). Options, in order:

1. Point the suite at a free port: `RESTACT_TEST_PORT=9181 make <suite>` (every script under
   `scripts/` and `cli/scripts/mcp/` honours it; `RESTACT_CONFORMANCE_PORT` still wins for
   conformance). Use 9181 or higher: 9180 is the `run-host` skill's port, and a suite reaps a
   restactd it finds on its own port. Some suites also use port+1 (postgres node B, m4's
   second host, spike-smoke's delegation host) or fixed ports (m4's HTTP bridge on 18080), so
   check those are free too.
   `scripts/ci/lanes.sh` sets ports itself: warmup on 9171 and lanes A/B/C on 9181/9191/9201 (each plus the +1 neighbour), overridable with `RESTACT_LANES_PORTS="warmup=… A=… B=… C=…"` (every lane needs a numeric port, or it exits 2). Don't run it while a suite or `run-host` holds one of those ports.
2. Mark the draft ready (`gh pr ready`) and let CI run `suites-host` and `suites-lanes` on the GitHub-hosted runner — that is the
   authoritative run.

Suite cleanup is port-scoped (`scripts/lib/test-host.sh`): a suite kills only a restactd
(or, for m4, a `restact mcp` bridge) listening on a port it owns, never a host elsewhere on the machine, and
never anything that is not a restactd (restact#300). Two sessions still must not run suites on
the same port at the same time.

## When a leg goes red

1. **Check machine load before concluding anything** — `uptime`. Timing-sensitive legs
   (schedule firing, SSE, quota windows, worker kill deadlines, PostgreSQL failover) fail at high
   load for reasons unrelated to the change. If load is high, wait or run the single leg alone.
2. **Re-run the smallest thing that covers it** — the single suite or the single cargo test
   (`cargo test -p restactd <name> -- --exact`), not all of `make suites`.
3. **Passes standalone, fails in the batch → suspect interference** (a leftover host on the port,
   a shared `RESTACT_DATA_DIR`, a sibling session's host) before touching code.
4. **Fails standalone, repeatedly → it is a real break.** Don't retry a third time hoping; debug it.
5. **"Load flake" is a hypothesis, not a verdict (Chris's standing instruction, 2026-08-08).** The
   product must work on constrained machines and at high load, so a failure that only fires under
   load can be a defect load *reveals*. Before a failure may rest as a documented flake, bin its
   **mechanism**, with evidence, into one of three:
   - **Harness artifact** — the right thing happened, too slowly for a fixed assertion window. The
     only bin that is actually noise.
   - **Product race** — the wrong thing happened; load widened a real window. A finding.
   - **Test defect** — the assertion no longer tests what it claims (stale pin, dead intercept,
     vacuous hold). A finding.
   A flake whose mechanism is unknown is an open question — file it as a `flake` issue, don't wave
   it through.

## Report

State the tier(s) you ran, the exit status of each, and — if anything was rerun — which leg, why
you judged it a flake, and the evidence (load average, standalone pass). Say plainly which tiers
you did **not** run locally (e.g. "suites left to CI: port held"). Never describe a suite
as passing without having seen it exit 0.
