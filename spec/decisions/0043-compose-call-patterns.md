---
status: accepted
summary: >-
  A verb's declared call list may include one pattern form, *:<verbName> (any object path, fixed verb name), for dynamic dispatch to a caller-chosen destination. Actions only (a function declaring one is a deploy 400); no partial-path globs. Deny-by-default and per-hop execute checks are unchanged. Feature compose-patterns.
---
# ADR-0043 — `*:<verbName>` compose-call patterns (dynamic dispatch targets)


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
