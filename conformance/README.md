# Conformance suite

Black-box tests that drive *any* compliant REST/ACT server and assert spec behavior (Phase 5).
Doubles as the reference host's integration tests and as the executable definition of
"compliant."

Coverage:

- URL grammar (the `:verb` form) and `GET`-function / `POST`-action method semantics.
- RFC 9457 Problem Details error shape.
- Idempotency (`Idempotency-Key`).
- Async / operations lifecycle (`202` → poll → `DELETE` cancel).
- Limit enforcement: timeout, memory, oversized upload, capability denial.
- Composition rules: undeclared-edge refusal, shared-budget exhaustion, depth/fan-out/cycle.

Every normative requirement in the Internet-Draft maps to a conformance test ID. The suite runs
against the in-process executor *and* each cloud executor adapter to prove identical observable
behavior.
