---
name: verify-green
description: Use to decide which gate to run and to triage a red leg — before claiming a task is done, after a leg fails, or when deciding whether a failure is a real break or a load-induced flake. Covers the make ci / make suites / per-suite ladder, what can and cannot run locally on pathfinder (k3d owns :8080), and the flake-binning rule.
---

# verify-green

Every task ends here. This is the ladder and the triage — not a description of what each leg
contains (`make help` lists the targets; CLAUDE.md §"Build / run / test" describes them;
`.github/workflows/ci.yml` is what CI actually runs).

## Pick the tier

| Tier | Command | Mirrors CI job | Runs locally? |
|---|---|---|---|
| Unit + lint | `make clippy` + `cargo test -p <pkg> [filter]` | part of `lint-test` | yes |
| Full static gate | `make ci` (toolchain pin, clippy + clippy-otel, tests, runner tests, openapi-validate, js-test, sdk-wit, bindings, `cargo deny`, `secrets-scan`, plugins-check) | `lint-test` + `supply-chain` + `plugins-static` | yes |
| One black-box suite | `make <suite>` (`smoke`, `conformance`, `auth-test`, `egress-test`, …) | one step of `suites` | see the port caveat below |
| All black-box suites | `make suites` (builds both runners; spike-smoke + conformance + ~20 suites + `mcp-black-box`) | `suites` | see the port caveat below |
| otel leg | `make ci-otel` | `otel` | yes |
| PostgreSQL leg | `make postgres-test` (needs docker; builds `--features postgres`) | `postgres` | yes |

Run the **smallest tier that covers the change** while iterating, then the tiers CI will run on
the PR. A host change that alters observable behaviour needs its black-box suite on **both
backends** (the suites run in-process and `RESTACT_ISOLATION=process` themselves) and, if storage
is touched, `make postgres-test`. Rust bumps also need the postgres and openbao clippy legs.

## The pathfinder port caveat (read before running a black-box suite)

On pathfinder the k3d `dev` cluster's load balancer owns `0.0.0.0:8080`. About 35 scripts under
`scripts/` and `mcp/scripts/` hard-code `:8080`, so a suite that starts its own host there fails
at bind time (or, worse, its health poll hits k3d's Traefik and gets a 404). Options, in order:

1. Use the suite's port override where it has one: `RESTACT_CONFORMANCE_PORT=9180 make conformance`.
2. Push the branch and let CI run `suites` on `arc-restact` — that is the authoritative run.
3. Only with Chris's OK: `k3d cluster stop dev` (it holds the local registry and app-run deploy
   targets, so leaving it up is the default).

**Also: a dozen scripts `pkill -f` the host binary path** (spike-smoke, demo, `mcp/scripts/m0`–`m8`), which kills
*every* restact-host on the machine — including other sessions' hosts. Before running one locally,
check `pgrep -af restact-host` for hosts you don't own, and if any exist, don't run it locally —
ask, or let CI run it.

## When a leg goes red

1. **Check machine load before concluding anything** — `uptime`. Timing-sensitive legs
   (schedule firing, SSE, quota windows, worker kill deadlines, PostgreSQL failover) fail at high
   load for reasons unrelated to the change. If load is high, wait or run the single leg alone.
2. **Re-run the smallest thing that covers it** — the single suite or the single cargo test
   (`cargo test -p restact-host <name> -- --exact`), not all of `make suites`.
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
you did **not** run locally (e.g. "suites left to CI: :8080 held by k3d"). Never describe a suite
as passing without having seen it exit 0.
