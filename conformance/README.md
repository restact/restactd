# Conformance suite

`restact-conformance` — a black-box runner that drives *any* REST/ACT server over HTTP and asserts
spec behavior. It is the executable definition of "compliant" and doubles as the reference host's
integration tests.

## How it works

1. Fetches the server's `/.well-known/restact` discovery document.
2. Asserts the **mandatory core** (every conformant server), then each **optional feature the server
   advertises** — unadvertised features are SKIPPED, not failed. This is the draft's "small core +
   advertised optional features" model ([ADR-0015](../spec/decisions/0015-conformance-minimal-core.md)).
3. Reports per-check `PASS`/`FAIL`/`WARN` (a `SHOULD`)/`SKIP` with a draft reference, and exits
   non-zero on any failure.

Each check has an id mapped to a draft section, e.g. `CORE/METH-03` (§HTTP Method Semantics — a GET
on an action is `405`), `OPT/COMP-03` (§Composition — a cycle is `508 composition-cycle`),
`OPT/ASYNC-02` (§Async Operations — `202` → poll → `done`).

## Coverage

- **Core:** addressing grammar + `404` resolution; **verb resolution** up the hierarchy, `{id}`
  bound-verb patterns, and unbound `/:verb` at the root; the function/action method taxonomy (`405`
  on mismatch); RFC 9457 Problem Details shape; the resource-limit triad (wall-clock `408`, compute
  `429`, memory `507`); discovery + `OPTIONS` + descriptor `kind`/`binding` vocabulary.
- **Core:** discovery document shape + a valid consistency level.
- **`SHOULD`:** Idempotency-Key replays the original result.
- **Authorization** (when test tokens are configured): an owner-only verb admits its owner (`200`),
  refuses an anonymous caller (`401`) and a non-owner (`403`), and rejects an invalid token (`401`).
- **Optional (feature-gated):** composition (declared-edge, undeclared `403`, cycle `508`, depth
  `508`, shared budget); capability denial (`403 disallowed-import`); the code/policy/meta management
  plane (read/replace code, read/replace policy), per-property `OPTIONS` Allow sets, `415`,
  oversized-upload `413`, and the code DELETE round-trip; conditional requests (`If-None-Match` →
  `304`, `If-Match` → `412`); async operations (`202`/poll/cancel).

## Run

```sh
./scripts/conformance-test.sh
```

builds the host + runner + fixtures and runs the suite against **both** Executor backends — the
in-process executor and the process-isolation worker ([ADR-0019](../spec/decisions/0019-process-isolation-backend.md))
— proving identical observable behavior.

Against an arbitrary server: set `RESTACT_BASE_URL`, optionally `RESTACT_CONFORMANCE_TOKEN` (bearer),
and either let the runner deploy fixtures via the management plane or pre-deploy the `conf:*` verbs
and pass `RESTACT_CONFORMANCE_NO_SETUP=1`.

## Status / next

43 checks across the core, the `SHOULD`s, authorization, and every advertised optional feature —
green on both the in-process and process-isolation backends. Remaining toward "every normative
requirement → a test ID": schema-validating the discovery document inside the runner (today
`openapi/scripts/check_discovery.py` does it separately), composition **fan-out** bounds (needs a
fan-out fixture verb), the higher consistency levels (`atomic-invocation` / `transactional`), and
the JSON:API / collections / active-property / events features once a server advertises them. The
non-testable-black-box MUSTs (e.g. "a `GET` MUST NOT mutate", TLS transport) are out of scope for an
HTTP black-box suite.
