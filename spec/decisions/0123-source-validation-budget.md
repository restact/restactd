---
status: accepted
amends: [24, 25]
summary: >-
  Deploy-time source validation gets fuel derived from the source cap (256 KiB x 5500 fuel/byte), an
  operator-only wall window (RESTACT_SOURCE_VALIDATE_WALL_MS, default 5000, 100..=RESTACT_MAX_VERB_WALL_MS,
  bad value refuses boot) and an in-flight wasm permit. A validation timeout is 503 unavailable with
  Retry-After and stores nothing; parse errors, fuel, memory and traps stay 422 invalid-source.
---
# ADR-0123 — Source validation budget and timeout status (restact#491)

Amended by [ADR-0193](0193-startup-seeding.md) (D9): a seeded script is validated under the fixed seed backstop, not the upload window.

Accepted 2026-10-21. Amends [ADR-0024](0024-js-scripting-embed-interpret.md) and
[ADR-0025](0025-python-scripting-tier-monty.md).

## Context

Both script tiers check a source at upload in a compile-only mode under a tight budget. The budget
was a fixed 50M fuel and a fixed 1000 ms wall, while the source cap is 256 KiB. Valid JavaScript above
about 50 KiB and valid Python above about 18 KiB were always rejected with 422 "CPU budget
exhausted", and a valid 32 KiB source could be rejected under load by the 1 s wall. Both are
verdicts on the host's budget, not on the source.

## Decision

1. **Fuel derives from the cap.** Validation fuel is `MAX_SOURCE_BYTES x 5500` (about 1.44 billion,
   twice Python's measured fuel per byte, roughly 1.3 s of CPU). A valid source within the cap is
   never rejected for CPU.
2. **The wall window is operator-only.** `RESTACT_SOURCE_VALIDATE_WALL_MS`, default 5000, valid range
   `100..=` the effective `RESTACT_MAX_VERB_WALL_MS`. A bad value (non-numeric, below 100, above the
   effective max wall) refuses boot. Unset, the default is clamped to the max wall so lowering the
   max alone never refuses boot. It is never uploader-set: scaling it from the verb's own `wall_ms`
   would let the uploader size the bound on unmetered work.
3. **Validation holds a permit** from `RESTACT_MAX_WASM_INFLIGHT` like an invocation, on `POST
   /v1/modules`, `PUT :verb/code`, `PUT :verb/policy` (a source verb is re-validated) and rollback,
   and runs off the async reactor. The permit is taken before the per-verb lock (a bounded wait for
   the management writes, then 503 + Retry-After). *Amended by ADR-0144: validation also takes a
   per-principal slot, refused at once with 429 before the permit wait.*
4. **A validation timeout is 503, not 422.** The window elapsing says nothing about the source, so
   the response is problem type `unavailable` (the host's existing capacity code) with
   `Retry-After`, and nothing is stored. A parse error, fuel exhaustion, memory limit or trap
   stays 422 `invalid-source`.
5. **The MCP bridge** does not append its "rewrite your code" authoring-guide hint to a 503; it
   tells the agent to retry.

## Consequences

- The standard is unchanged: the draft's `invalid-source` stays 422 and 408 stays scoped to a
  terminated verb. `unavailable` is already minted under the errors table's extension point.
- A client that retries a 503 deploy needs no change to the source.
- Fuel is a ceiling, not a cost: a small source consumes only what it parses. An accepted source
  deploy debits the larger of the flat deploy cost and the fuel its validation consumed. A request
  that ran validation is debited the same way whether it is accepted or refused, and a request
  refused before validation runs (no credential, over quota, malformed, unsupported language, over
  the size cap) debits nothing. *Amended 2026-10-27 (restact#541):* this replaces "a refused deploy
  debits nothing", which left that validation work unmetered.
- Running a source verb re-parses the source on every invoke under the verb's own run fuel (200M by
  default), so a large source needs an explicit `fuel=` at upload to run. That cost is out of scope here.

## Amendment (2026-11-10, restact/restact#74, restactd#1149): a server-ended deadline is 504

The core draft answers a request the server ends at its own deadline with `504` `timeout`, and `408` only for a request whose content was still arriving. The validation window is a capacity bound on unmetered work, not the request's deadline, so a window timeout stays 503 `unavailable` (Chris Byrd, 2026-11-10), the code the draft registers for a server at capacity. Read this record's "408 stays scoped to a terminated verb" as: a verb's wall clock, and any other request the server ends at its own deadline, is 504.

## Amendment (2026-12-05, restactd#1957): built-in examples are outside the window

The wall window bounds untrusted uploads. The built-in JavaScript and Python examples the host seeds at boot and on reset are operator files, so they are validated under a fixed 60 s backstop instead. On a slow node the 5 s window could elapse for a built-in, and the seed, which only logs a validation failure, left the verb undeployed (`404 verb-not-deployed`). A failure that is not a timeout still skips the example with its warning. Uploads, code replacement, policy rewrites and rollback keep the operator's window.
