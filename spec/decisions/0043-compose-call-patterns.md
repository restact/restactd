# ADR-0043 — `*:<verbName>` compose-call patterns (dynamic dispatch targets)

- Status: accepted
- Date: 2026-06-11

## Context

A verb's declared call graph (`?calls=`, `DeployedVerb.allowed_calls`) is an exact-name allowlist,
checked deny-by-default at every `compose.invoke`. That makes *dynamic* dispatch inexpressible: the
MOO demo's `go` verb wants to ask the **caller-chosen** destination's `:accept` before moving
anything in, but it cannot declare every possible destination route up front. The demo shipped the
veto as a cooperating-client convention instead (the dispatching SPA asks `GET /v1/<dest>:accept`
first) — which a rogue client simply skips. HOST-REQUESTS.md (b) asks for verb-side dynamic compose
targets.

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

- The demo's dispatcher becomes verb-side: `go` declares `calls=*:accept` and composes
  `<dest>:accept` directly; pairs with runs-as-owner (ADR-0044) so the veto runs with the
  destination owner's authority. A rogue client can no longer bypass it — the dispatch lives on
  the server.
- Authorization is unchanged: each composed hop still resolves the callee and checks its execute
  policy against the runs-as principal (every-hop, ADR-0017), and the C3 shared budget and
  depth/fan-out bounds apply as for any edge. The pattern widens only *which* edges may be
  attempted, never who may execute what.
- A function's advertised call graph stays statically function-only (the x-restact schema
  constraint holds — patterns can't appear on functions).
- Coverage: `call_allowed`/`is_valid_call_pattern` unit tests (`wasm_exec/types.rs`), the
  `wildcard_compose_and_runs_as_owner` in-crate HTTP test (dynamic dispatch, deny-by-default
  refusal, function-pattern + malformed-glob 400s), the conformance `COMPOSE/PATTERN-RAO` check
  gated on `compose-patterns`, and the discovery token in `spike-smoke.sh`.
