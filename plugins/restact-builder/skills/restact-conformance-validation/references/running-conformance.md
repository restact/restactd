# Running the conformance suite

Verified against `conformance/README.md` and the header comment of `conformance/src/main.rs`.

## What it is

`restact-conformance` is a black-box runner. It (1) fetches `/.well-known/restact`, (2) asserts
the mandatory **core** for every conformant server, then each **optional feature the server
advertises** — unadvertised features are SKIPPED, (3) reports per-check `PASS`/`FAIL`/`WARN`
(a `SHOULD`)/`SKIP` with a draft reference, and exits non-zero on any failure. It doubles as the
reference host's integration tests.

## Two ways to run

### Against the reference host (both backends)

From a restactd checkout:

```sh
./scripts/conformance-test.sh
```

Builds the host + runner + fixtures and runs the suite against **both** executor backends — the
in-process executor and the process-isolation worker — proving identical observable behavior. Use
this when developing the host itself; a change must stay green on both.

### Against an arbitrary server

`scripts/run-conformance.sh` (this skill) wraps `cargo run -p restact-conformance` and locates the
repo for you:

```sh
RESTACT_BASE_URL=https://staging.example.com scripts/run-conformance.sh
```

## Environment variables

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_BASE_URL` | `http://127.0.0.1:8080` | The server under test. |
| `RESTACT_CONFORMANCE_TOKEN` | *(unset)* | The bearer the runner itself uses for SETUP (fixture deploys, prop declarations). Required once the target host has auth configured — anonymous deploys are `401` and setup aborts. |
| `RESTACT_TOKEN_ALICE` / `RESTACT_TOKEN_BOB` | *(unset)* | A pair of tokens for two DISTINCT subjects, enabling the **authorization** checks (owner `200`, anonymous `401`, non-owner `403`, invalid token `401`). Empty/unset → those checks SKIP with "no auth tokens". |
| `RESTACT_CONFORMANCE_REQUIRE_FEATURES` | *(unset)* | Comma-separated feature tokens (`a,b`). A named feature the server does not advertise FAILS instead of SKIPping. |
| `RESTACT_TOKEN_OPERATOR` | *(unset)* | The operator's bearer, enabling the admin-plane re-own checks. |
| `RESTACT_TOKEN_GROUPS` | *(unset)* | A third subject's bearer, enabling the group, delegation and subscription checks. |
| `RESTACT_TOKEN_CLIENT` | *(unset)* | A bearer whose subject begins `client:`, enabling the delegated client-actor checks. |
| `RESTACT_CONFORMANCE_SECRETS_PATH` | *(unset)* | A path under the secrets mount, used by the delegation secret-value check. |
| `RESTACT_CONFORMANCE_NO_SETUP` | *(unset)* | Set `1` to **skip fixture deployment** — assume the `conf:*` verbs are already deployed. Use when the runner's principal can't deploy, or fixtures are pre-seeded. |
| `RESTACT_FIX_DEMO` | *(unset)* | Path to the `demo` fixture component (used by some checks). |
| `RESTACT_FIX_WC` | *(unset)* | Path to the `word-count` fixture component. |
| `RESTACT_FIX_NET` | *(unset)* | Path to the capability-denial (`net`) fixture component. |

`run-conformance.sh` additionally reads `RESTACT_REPO` (an explicit repo path) and passes every
`RESTACT_*` var above through to the suite (they are inherited via the environment).

## Setup models

- **Runner deploys fixtures (default).** The suite deploys the `conf:*` verbs it needs via the
  management plane, using `RESTACT_CONFORMANCE_TOKEN` (or anonymously on an open host). The runner's
  principal must be allowed to deploy.
- **Pre-deployed fixtures.** Deploy the `conf:*` verbs yourself and set
  `RESTACT_CONFORMANCE_NO_SETUP=1`. The suite then only invokes them.

## Check-id scheme

Every check has an id mapping to a draft section: `CORE/<AREA>-NN` for the mandatory core (e.g.
`CORE/METH-03` = a GET on an action is `405`), `OPT/<AREA>-NN` for an optional feature (e.g.
`OPT/COMP-03` = a composition cycle is `508 composition-cycle`; `OPT/ASYNC-02` = `202` → poll →
`done`; `OPT/OPENAPI-01` = the `openapi-document` feature's `GET /openapi.json` parses and covers
every discovered verb route, ADR-0054). Internally each carries a `Level`: `Must`, `Should`, or
`Optional(featureToken)` — the `Optional` checks are the ones gated on the advertised feature set.

## Coverage (what it asserts)

- **Core:** addressing grammar + `404` resolution; verb resolution up the hierarchy, `{id}`
  bound-verb patterns, literal-entity-overrides-wildcard determinism, unbound `/:verb`; the
  function/action method taxonomy (`405` on mismatch); RFC 9457 Problem Details shape; the
  resource-limit triad (wall-clock `408`, compute `429`, memory `507`); discovery + `OPTIONS` +
  descriptor `kind`/`binding` vocabulary; discovery shape + a valid consistency level.
- **`SHOULD`:** Idempotency-Key replays the original result (a WARN if not).
- **Authorization** (with a token): owner `200`, anonymous `401`, non-owner `403`, invalid `401`.
- **Optional (feature-gated):** composition (declared-edge, undeclared `403`, cycle/depth/fan-out
  `508`, shared budget); capability denial (`403 disallowed-import`); the code/policy/meta
  management plane; per-property `OPTIONS` Allow sets, `415`, oversized-upload `413`, code DELETE
  round-trip; conditional requests (`If-None-Match` → `304`, `If-Match` → `412`); async operations
  (`202`/poll/cancel); the discovery-advertised OpenAPI document (`openapi-document`).

## Interpreting a run

- **Exit 0, a mix of PASS + SKIP** — conformant. The SKIPs are features this server doesn't
  advertise; they are not gaps.
- **Any FAIL** — a real violation (a MUST, or an advertised feature that misbehaves). Fix it.
- **A WARN** — a `SHOULD` not met; review, but the run still passes.
- **All-SKIP for a feature you expected** — the server isn't advertising it. Check
  `service.features` in discovery and the host's config/build (an env kill-switch, a missing Cargo
  feature). To get a feature *tested*, advertise it — then it must actually work.
