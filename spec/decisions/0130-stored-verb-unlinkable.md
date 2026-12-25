---
status: accepted
amends: [116]
summary: >-
  Invoking a stored verb whose component no longer links against the host answers 500
  verb-unlinkable, naming the deployed route pattern and the import. The failure is remembered per
  component hash, logged once per route and hash as an operator line, and discovery is unchanged. A
  worker can report it only through a host-typed wire field.
---
# ADR-0130 — A stored verb that no longer links answers 500 `verb-unlinkable` (restact#626)

Accepted 2026-10-27, with the 500 and the rule approved. Driven by restact#626, the second
follow-up of [ADR-0116](0116-wit-freeze-scope.md) D4; the first, #625, refuses a component that
does not link at deploy and runner registration. Sits beside
[ADR-0127](0127-object-property-removal.md), which adds interface functions that older hosts lack.

## Context

A host upgrade can remove or change a function that a stored component imports. Boot indexes stored
verbs from their records without compiling, so the verb stays listed. Without this decision the first call
fails at instantiation, surfaces as a guest trap, and every later call compiles and links it again.
The caller learns nothing, the operator sees nothing, and nothing says the fix is a redeploy.

## Decisions

### D1. The error

Invoking a compiled verb whose stored component does not link against the host's world answers
`500` with `restact_code` `verb-unlinkable`. The detail names the deployed route pattern (for a
wildcard verb `docs/{id}:summarize`, not the caller's concrete path) and the import that failed.
The host never ran the verb. A component also counts as unlinkable when it imports a
`rest-act:plugin/<x>` interface outside the host's list, even where the linker would accept it; this
is the check deploy applies (#625).

It is `500`, not `503`: the fault is in the host-and-verb pair, a retry cannot fix it, and the
operator redeploys the verb against this host or deletes it.

### D2. Cost and visibility

The failure is remembered per component content hash, so a later call answers the same `500`
without loading, compiling or linking again. The entry is the text of the failure, one per stored
hash, so the map is bounded by the deployed set. A redeploy produces a new hash. Discovery and
`/openapi.json` are unchanged: the verb stays listed and its descriptor does not change.

### D3. The operator line

One `verb-unlinkable: route=<pattern> import=<import>` line on stderr per (route, hash), both
fields escaped like other egress log fields.

- At boot, from the stored import names alone checked against the host's interface list, with no
  compile. This catches a removed interface.
- Otherwise on the first failed link, which catches what boot cannot see, such as a changed
  signature.
- Under process isolation the parent logs it. A worker never logs it, because every request starts
  a worker and any caller could otherwise multiply the line.

### D4. Trust boundary under process isolation

The parent keeps the per-hash map and answers a known-unlinkable hash without spawning a worker.

- A worker reports a link failure only in a host-typed field of its wire response (`unlinkable`:
  route pattern, hash, import), filled only from the worker host's own link step for the
  component it resolved. The parent never reads a hash or a code from the text of an error.
- The parent accepts a reported hash only when it equals the hash the parent itself resolves for
  that pattern, so a worker can mark only the component a deployed verb really has.
- A verb cannot return `verb-unlinkable` as its own error code. Like `delegation-bound`, it is a
  host-reserved code: a verb-returned one becomes `invalid-input`, unless the request recorded a
  real host link refusal (for example a composed child that failed to link), in which case the code
  is kept as the failure is passed up. This holds on both backends.
- The parent's shortcut runs only after the quota, execute-policy and method checks, so
  anonymous, unauthorized and wrong-method callers still get `401`, `403` and `405`. A
  `runs_as=owner` verb is left to the worker, which applies the delegation checks first.

### D5. Out of scope

Script verbs pinned to a retired runner (#517) are not changed here.

## Alternatives considered

- **`503`.** Rejected: it tells clients to retry, and a retry cannot help.
- **Withdraw the verb from discovery.** Rejected: the verb is still stored and still owned, and a
  listed verb with an explicit error is easier to diagnose than a vanished one.
- **Compile every stored component at boot.** Rejected for cost: boot time grows with the store,
  and the check would run again in every worker.
- **Trust the worker's error text.** Rejected: a verb can return any code, so one deployer could
  mark another verb's component unlinkable (D4).

## Consequences

- A host upgrade that breaks a stored verb is reported at boot and on the first call, with the
  route and import in both places.
- The `500` appears in `docs/reference/errors.md`, `docs/http-api.md` and
  `docs/operate/troubleshooting.md`, and in the restact-client `error-codes.md` cheat-sheet.
- The restact-specs draft lists the code in its `restact_code` table (restact-specs#26).

## Channel reach

HTTP data and action routes and `/mcp` tool calls see the same `500` body. Discovery
is unchanged. The operator line is on stderr only.

## Residual risk

- A signature change that boot cannot see is logged only on the first call, so an unused broken
  verb stays quiet until then.
- The map lives in memory. After a restart each broken verb is detected again, at boot or on its
  first call.
- Script verbs on a retired runner behave as before (#517).

## References

restact#626, #625, #517; ADR-0116 (D4), ADR-0127; `host/src/wasm_exec.rs`,
`host/src/wasm_exec/manage.rs`, `host/src/process_exec.rs`, `host/src/tests/verb_unlinkable_tests.rs`.
