---
status: accepted
amends: [22, 147, 162]
summary: >-
  A verb can limit the fuel, the time or both of one call it makes with compose.invoke-limited. The called verb and all
  it calls run within the limit, and the caller keeps the rest of its own. Passing the limit is call-limit, a code only
  the caller of that call sees; passed on, it becomes cpu-budget or timeout. Token composition-limits.
---
# ADR-0231 — A verb limits what one call it makes may use (restactd#2755)

**Status.** Accepted. · **Amends:** ADR-0022 (the shared fuel pool), ADR-0147 (host codes), ADR-0162 (the runner's
fuel interface) · **Feature token:** `composition-limits` · **Driven by:**
https://github.com/restact/restactd/issues/2755 · **Relates to:** ADR-0035, ADR-0043, ADR-0052, ADR-0116, ADR-0138,
ADR-0196.

## Context

A request tree has one fuel pool and one deadline. A caller lends all it has to the verb it calls, so a called verb
that loops takes the caller down with it. The deployed limits of the called verb belong to its owner, and a caller
cannot lower them.

## Decisions

- **D1. One function.** `compose.invoke-limited` takes `call-limits` with `fuel` and `wall-ms`, at least one of
  them and none of them zero, else `invalid-input`. It accepts every edge `invoke` accepts, `*:name` included, with
  the same checks in the same order.
- **D2. A limit only tightens.** The call runs within the smallest of the limits, the called verb's own and what is
  left of the tree's.
- **D3. Fuel.** The host moves at most `fuel` from the tree's pool into a pool for the call and returns what is
  left when the call ends. Frames below take from that pool. Limited calls nest.
- **D4. Time.** The call gets a deadline of its own, never later than the caller's. It starts when the called verb
  is armed, so loading and compiling are not counted. Every wait, store call and provider call below is bounded by
  it. A host call that has begun may finish.
- **D5. Memory, depth, fan-out, provider calls and admission** are those of `invoke`.
- **D6. `call-limit`.** The host answers it to the calling verb when the call's own pool or deadline ended the call
  and the tree's did not. Else the answer is `cpu-budget` or `timeout`. The message names the limit. No guest can
  raise it (ADR-0147). When a verb returns it, the host puts `cpu-budget` or `timeout` in its place at that verb's
  boundary, by the limit it last answered to that verb, so it reaches no other verb and no client.
- **D7. Accounting.** The account is charged what ran, plus the fuel a verb ended by time had been granted, as for
  every timeout. That charge does not reduce the caller's pool. A host that runs the verb in the wasm-runner gets no
  reading from a verb it stops, so there the whole grant stays charged to the tree; a caller that sets `fuel` too
  loses at most that.
- **D8. Effects.** What the called verbs committed stays. Their held writes are dropped. A lifecycle hook of such a
  write runs within the call's deadline and on its registrant's fuel (ADR-0035).
- **D9. One implementation.** A tree runs on one thread, in the server or in one worker, so both executor backends
  use the same code. The wasm-runner's internal fuel interface gains the same call.
- **D10. Tiers.** `composeLimited` and `compose_limited` in the script runners, `compose_limited` in `restact-sdk`
  and `NativeCtx`. No switch on the host; `compose=deny` withholds it from a verb.

## Alternatives considered

- **A limit on the declared edge.** Fixed at deployment and blind to the input; also a change to the deployment
  schema.
- **A reserve for the caller.** The caller cannot see what is left, so it could not say what the called verb gets.
- **Fuel only.** A verb that waits uses no fuel.
- **Two codes.** Callers do the same for both.
- **Letting `call-limit` through to the client.** It would tell a client about a limit it did not set and cannot
  change.
- **Hooks outside the limit.** The caller's time limit would then not bound the call.

## Consequences

- A caller can go on after a called verb that loops or waits.
- A caller can wait longer than `wall-ms`: for a cold load, and for one host call that was running.
- A limit is not a guarantee. When less is left in the tree than the limit, the tree's budget ends the call.
- Ending a verb between two writes that commit at the call leaves the first one, as an exhausted tree does. A verb
  that needs both or neither runs at `atomic-invocation` or writes its bound object.

## Channel reach

HTTP API: no new status or code. `restact mcp`: unchanged. Plugins: the SDK and script contract sheets list the
function and the code.

## Residual risk

A caller can observe how much compute a called verb uses, as it can observe its run time. A verb must not let
either depend on a secret.

## References

The core draft, "Composition" and "Errors"; ADR-0022; ADR-0138; ADR-0147.
