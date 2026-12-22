---
status: accepted
amends: [52, 138]
summary: >-
  A verb's call list may include one pattern, *:<verbName> (actions only; feature compose-patterns). Each edge's kind
  is recorded when the verb's code or declarations are written, and a call over an edge recorded as a function call
  whose target is now an action is refused 403 forbidden-side-effect until the caller is written again. The list is
  split on commas before decoding.
---
# ADR-0043 — `*:<verbName>` compose-call patterns (dynamic dispatch targets)

Amended by [ADR-0197](0197-lent-authority-reaches-only-owners-its-lender-chose.md): under lent authority a pattern edge reaches only the lender's own verbs, and an exact edge's owner is recorded when the caller is written.


## Context

A verb's declared call graph (`?calls=`, `DeployedVerb.allowed_calls`) is an exact-name allowlist,
checked deny-by-default at every `compose.invoke`. That makes *dynamic* dispatch inexpressible: the
a dispatcher must ask a **caller-chosen** destination's `:accept` before moving
anything in, but it cannot declare every possible destination route up front. A client-side
convention (the SPA asks `GET /v1/<dest>:accept` first) is skipped by a rogue client, so the check
must live verb-side.

## Decision

Allow one constrained pattern form in the declared call list: **`*:<verbName>`** — any object path,
a fixed verb name (the name follows the deployable-verb grammar `[a-z][a-zA-Z0-9]*`).

- **Runtime match** (`call_allowed`): an exact route hit, OR a declared `*:v` whose `v` equals the
  target's verb-name part. A colon-less target matches as the unbound route (consistent with
  resolution). Deny-by-default is preserved — a wildcard is itself an explicit deploy-time
  declaration, and only the verb NAME is dynamic.
- **No partial-path globs.** `rooms/*:accept` is rejected at deploy (`400 invalid-call-graph`)
  rather than stored as a dead literal edge; any token containing `*` is held to the one supported
  form. Whole-path-or-nothing keeps the matching trivial to reason about; finer scoping can be
  added later additively if a real need appears.
- **Wildcard × purity (C2):** a **`function` may not declare a pattern** (deploy
  `400 invalid-call-graph`). `validate_function_call_edges` statically rejects a function whose
  declared edge names a deployed action — a dynamic edge cannot be checked that way, so the
  contradiction is refused up front. The runtime function→action refusal in `invoke_core` remains
  the backstop regardless.
- **Discovery:** a pattern edge renders in `callGraph` as `{"verb":"*:accept","kind":"action"}` —
  the kind defaults to `action` since the callee is unresolvable (and only actions may declare
  patterns). The x-restact `callEdge.verb` description names the form; feature token
  **`compose-patterns`**.

## Consequences

- A dispatcher declares `calls=*:accept` and composes `<dest>:accept` directly; this pairs with
  runs-as-owner (ADR-0044) so the veto runs with the destination owner's authority, and a rogue
  client cannot bypass it.
- Authorization is unchanged: each composed hop still resolves the callee and checks its execute
  policy against the runs-as principal (every-hop, ADR-0017), and the C3 shared budget and
  depth/fan-out bounds apply as for any edge. The pattern widens only *which* edges may be
  attempted, never who may execute what.
- A function's advertised call graph stays statically function-only (the x-restact schema
  constraint holds — patterns can't appear on functions).
- Coverage: conformance `COMPOSE/PATTERN-RAO` gated on `compose-patterns`, plus the host's unit and
  HTTP tests.

## Amendment (2026-11-17, restact/restact#136): an edge's kind is recorded when the caller is written

The core draft fixes each edge's kind when the caller's record is written, not at each call. Resolving the callee
on every call let whoever could redeploy a callee turn an action's declared call to a function into a side-effecting
call, with no change by the caller's deployer.

- **Recording.** `DeploymentRecord.action_calls` lists the declared edges recorded as action calls; every other edge is
  a function call. A write that carries code or declarations records them: a deploy through any interface, a code
  replacement, a rollback, and the boot deploys. Every edge of a function is a function call. An action's edge is a
  function call only when its route resolves to a function at that moment; one that resolves to an action, or to
  nothing, is an action call, and so is a `*:<verbName>` edge. A policy write, a properties write, a reown and a
  checkpoint restore carry the kinds forward: they write no code and no declaration, and a principal who may only
  change policy must not re-arm an edge. Loading reads the kinds and never recomputes them, so every node and both
  executor backends enforce the same ones.
- **Enforcement.** A call is admitted by its exact edge when one is declared, otherwise by a pattern. When the
  admitting edge was recorded as a function call and the target now resolves to an action, the call is refused
  `403 forbidden-side-effect` where a function calling an action is refused (ADR-0138's C6), until the caller's record
  is written again. Preferring the exact edge is the closed reading when both match. The deploy-time
  `invalid-call-graph` check for functions and the HTTP frame's functions-only rule (ADR-0161) are unchanged.
- **Discovery** shows the recorded kinds, so `callGraph` states what the host enforces even after a callee changes
  kind. The registry lookup ADR-0139 describes happens at the write.
- **A record without recorded kinds** reads as all function calls, the closed choice.
- **Native verbs** (ADR-0052) have no record write and register again in every isolation worker. A native function's
  edges are function calls and a native action's are action calls, so the parent and each worker agree whatever their
  stores held when the native registered.
- **Parsing.** The server splits `calls` on a literal `,` before percent-decoding each entry, so a `,` inside a route
  travels as `%2C`. Each entry then drops empty path segments (`a/:x` is recorded `a:x`), and an empty value declares
  none. A client encodes each entry and joins them with a raw comma.

Residual risk: on a shared store with several nodes, the writing node records from its own registry, which can lag a
peer's deploy by the reload delay; the recorded kind is the one that node saw.
