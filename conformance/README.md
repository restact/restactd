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

- **Core:** addressing grammar + `404` resolution; the function/action method taxonomy (`405` on
  mismatch); RFC 9457 Problem Details shape; resource limits (memory `507`, compute `429`);
  discovery + `OPTIONS`.
- **`SHOULD`:** Idempotency-Key replays the original result.
- **Optional (feature-gated):** composition (declared-edge, undeclared `403`, cycle `508`, shared
  budget); capability denial (`403 disallowed-import`); the code/policy/meta management plane + `415`;
  conditional requests (`If-None-Match` → `304`, `If-Match` → `412`); async operations
  (`202`/poll/cancel).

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

This is the foundation: ~25 checks exercising the host's main surface across both backends.
Expanding it toward "every normative requirement → a test ID" — authorization with multiple
principals, the full consistency-level matrix, oversized-upload `413`, per-property `OPTIONS` Allow
sets, schema-validating the discovery document — is ongoing Phase 5 work.
