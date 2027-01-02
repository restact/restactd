---
status: accepted
amends: [22, 221]
summary: >-
  Prefer: restact-compute-units asks for the measured fuel of a call tree. Only its owner or a direct
  operator can receive Restact-Compute-Units. A delegate must also be able to replace every definition
  and no frame may run on lent authority. A report replaces cache directives with no-store.
---
# ADR-0235 — Compute units for one invocation (restactd#2902)

**Status.** Accepted. **Feature token** `invocation-compute-units`. See
[the maintainer's decision](https://github.com/restact/restactd/pull/2928#issuecomment-8284364493)
and [the specification work](https://github.com/restact/restact/issues/450).

## Context

An author sizing a verb's fuel limit and an operator setting a quota need the cost of a representative
call. The cost can also reveal which branch ran or how many private records it read.

## Decisions

1. A host with authentication advertises the feature. A bare `restact-compute-units` preference in
   `Prefer` asks for one decimal `Restact-Compute-Units` field. CORS already permits `Prefer` and exposes
   the answer field with the feature. An absent answer gives no information about the number.
2. Use the request tree's measured Wasmtime fuel, including composed calls. Hooks spend separate budgets.
   This changes no quota charge. Counts are local to the server and runtime. Withhold the total if any
   frame traps, even when caught or charged zero forfeit (ADR-0022), if a site replaces input (ADR-0221),
   or if a frame has no measurement.
3. Compare the original caller to the owner of each actual definition before switching authority.
   Only a direct, unscoped operator named by `RESTACT_ADMIN_REOWN` may see a mixed tree. A delegated
   owner also needs the ADR-0214 right to replace the code of every definition that ran. A read-only
   grant or any owner-authority switch rules that out. A request write scope does not change credentials.
4. Keep up to 256 defining routes and code hashes (64 KiB together) for a delegated request. The worker
   sends this evidence to the parent. Check it on the blocking pool after execution and idempotency
   settlement, outside every verb's wall budget. Take a per-principal slot and a blocking-read permit
   and hold both until the read ends. Wait at most two seconds and leave 250 ms for the response.
   Missing evidence, a changed hash, a busy limiter, a fault or too
   little time to complete the checks leaves the ordinary answer intact without a report.
5. Report only on fresh synchronous successes, including accessors, HEAD, redirects and a 304 after
   revalidation. Replace all cache directives with `Cache-Control: no-store` to keep the figure out
   of caches. Errors, asynchronous starts, replays and verified webhook deliveries get no report.

## Consequences

Asking grants no execution rights. A client comparing versions should use the same runtime and inputs.
Reporting only the caller's part of a mixed tree would misstate the cost against the shared limit.
