---
status: accepted
amends: [100, 146, 147, 150, 161]
summary: >-
  A failed verb's runtime message and source position leave detail for every caller. They go out as
  restact_failure, only to a caller who may replace the code of the verb that failed. script-error and trap are
  codes only the host attests, each with a fixed detail.
---
# ADR-0214 — A failed verb's runtime text goes only to a caller who may replace its code (restactd#2235)

Amended by [ADR-0221](0221-site-checks.md): a failure that a site check refuses goes out as `422` `result-refused` and keeps `restact_failure` for a
caller who may replace the code; on a prepared route the code and detail are replaced too.

**Status.** Accepted 2026-12-22. Chris Byrd ruled on 2026-12-22 that `restact_failure` is withheld for an
owner-only verb, on lent authority and for replaced code (D6, D7), and that this ADR amends the decisions
below. · **Amends:** ADR-0100 (D3: the stderr filter drops `rmcp`'s `trace` lines; accepted by Christopher Byrd,
2026-12-22), ADR-0146 (D3: a script runtime error is recorded as `script-error`), ADR-0147 (`trap` and
`script-error` are attested by how the frame ended), ADR-0150 (D3: `script-error` is a server code, not the
verb's own), ADR-0161 (D6: the trap message that names the missing declaration is in `restact_failure.message`) ·
**Feature token:** none; this brings an existing surface to a MUST of the core · **Driven by:** restactd#2235,
the core draft's "Failure detail" text and the MCP draft's "Parity" (restact/restact#349, merged as `aec22c8e3`)
· **Relates to:** ADR-0060, ADR-0084, ADR-0109 (who may replace code), ADR-0175 (blocking reads), ADR-0180 (worker
frames), ADR-0196 (lent authority). No `wit/` or x-restact schema change.

## Context

An uncaught exception in a script, and a wasm trap, reached every caller: the exception text and stack in
`detail`, for anonymous callers too, in stored operations and in the error handed to a calling verb. That text can
hold data the verb read, constants from its source, and its internal structure. The core now says that the
runtime's message and position go only to a caller who may replace the code of the verb that failed, in a Problem
Details member, `restact_failure`, and that no other part of an answer may carry them.

Three facts shaped the answer. A guest can type the code `script-error`, so the code does not say who wrote the
text. An isolated worker flattens an error to a status, a code and a string. And about a dozen sinks print an
error's text.

## Decisions

**D1. `detail` is a fixed sentence for every caller.** `trap` and `script-error` each have one constant
`detail`, the writer's answer included. It names no verb and does not say whether a callee failed. A host fault
that is reported as `trap` has a third constant, and its text goes to the log.

**D2. The runtime's text is a typed value made in one place** (`host/src/failure.rs`). When a frame ends in a
wasm trap, or a frame of a verb with script source ends in `script-error`, the engine makes a failure value:
kind, message (4 KiB), position, at most 32 frames, the verb's defining route, the hash of its code, its owner at
that moment, and whether the frame ran on lent authority. Formatting the error prints only the code and the fixed
sentence.

**D3. Both codes are the host's.** `script-error` joins the registered host codes and ADR-0147's list of the codes
a runner mints. A verb that returns `trap` or `script-error` by hand, a script that types the runner's tag itself
included, is answered `422` `invalid-input` naming the code.

**D4. The position is parsed on the host** from the text the two runners already send. A text that does not parse
gives a message without a position, never a different failure. Python's source preview lines are never sent, since
`write` does not imply `read`.

**D5. The parent decides.** The worker sends the value in a typed, bounded field of its reply
(`WireResponse.failure`). The parent checks it against the reply's code, bounds it again, and takes the `detail`
from its own table.

**D6. The test is the one `PUT :verb/code` makes**, on the defining route of the failed verb: no path-scoped
sub-token, no read-only grant, no anonymous caller on a host with authentication, no native, the root-scope rule,
the `write` policy, the owner-only verbs, and object ownership in a coupled binding mode. A stored code hash that
differs from the failed one, a route over 16 KiB, or any fault, withholds. A delegated credential that may write
gets the member, except on lent authority.

**D7. A failure on lent authority goes only to the failed verb's owner, with a full credential.** Such a frame
read data with the lender's authority, and ADR-0196 already refuses to lend to code that a mere writer wrote. The
owner is the one recorded when the verb failed, so a later reown does not hand the text on.

**D8. Composition.** A calling verb gets the code and the fixed sentence. If it passes both on, the outer answer
carries the callee's failure and the test is made on the callee, whatever the caller may do to the outer verb.
The host keeps the last failure of each kind in a frame, so a verb that passes on an earlier child's error after a
later child failed the same way gets the later child's failure attached. The test is still made on the verb that
failure names.

**D9. Operations.** The failure is stored beside `error`, never in it (on PostgreSQL the nullable column
`operations.failure`, without the log text). Each poll, listing and cancel tests the credential that reads. A read
with something to test takes a blocking-read permit, and one that gets none is answered `503` `unavailable` with
`Retry-After: 1`, the whole listing for `GET /operations`, rather than a `200` that silently lacks the member. A
cancel of an operation that had already failed changes nothing when it is refused that way; a cancel of a running
operation never needs the test.

**D10. No cache.** An answer with the member carries `Cache-Control: no-store`.

**D11. Operator logs keep the text**: hook failures and firing failures. Registration records keep a code only.

## Alternatives considered

- **Strip `detail` at each sink.** Fails open: one missed sink leaks.
- **Decide by the code string.** Any verb can type it.
- **Decide in the worker.** It runs untrusted code.
- **Store the text in the operation's `error`.** A missed strip leaks from storage.
- **Decide when the operation settles.** A later read-only token of the same owner would read it.
- **The `write` policy alone.** It would show an owner-only verb's data, and a lender's data, to a grantee who
  cannot obtain it by replacing the code.
- **Omit the member when no read permit is free.** A writer could not tell that apart from a refusal.
- **Structured positions from the runners.** Better, but it changes runner bytes; the text suffices.

## Consequences

- The author of a script reads errors in `restact_failure`, which the `restact` command and the bridge print.
- Error text stops being a way for callers to debug someone else's verb. A verb that wants to tell its caller
  something returns an error with a code it may raise.
- A failed script firing is recorded as `script-error` instead of `application-error`.
- An embedder's custom route that calls a verb gets the fixed sentence.
- A grant made on another node is not seen by this one until it reloads the policy, so the member is withheld
  there until then. A narrowed policy is read from the store before the member is added.
- On PostgreSQL the test costs store reads. A caller the credential alone refuses costs none. Otherwise the failed
  verb's record is read by key, and a deleted or replaced verb stops there (a single node reads it once, after the
  policy test). If the code is the same, the definitions
  are refreshed (several prefix scans, behind the reconcile mutex), at most once per route in one listing, and an
  admitted caller costs a second record read. A node that never loaded the verb refreshes before it can refuse.
- The test of a synchronous failure runs after the wasm permit is returned. The per-principal wasm cap bounds how
  many a caller starts; an operator who turns that cap off removes the bound.

## Channel reach (consumer ADR-0052)

HTTP API: yes. `restact mcp` bridge: forwards the member, and its text line shows the message. `plugins/`:
cheat-sheets updated.

MCP facet (`/mcp`): yes. A tool error is the HTTP problem object, in the structured content and repeated in the text
item (the MCP draft, "Parity"), so D6 to D9 apply unchanged to the credential that authenticated the `POST`,
delegation included. Every answer the endpoint writes to a `POST` that authentication admits is `no-store`, member or
not. The refusals made before the endpoint has the body (a full request slot or body budget, `429` or `503`;
the body deadline, `408`) and the request-deadline `504` are written outside it: they lack `no-store` and never
carry the member. The response budget does not refuse a `POST`; a wait for it
that outlasts the request ends in that `504`. A tool error has no place for `Retry-After`, so the `503` of D9 arrives
without it. The MCP library (`rmcp`) prints each message at `trace`, answers included, so the host's stderr layer
drops its `trace` lines whatever `RESTACT_LOG` says: a narrower rule than ADR-0100 D3's verbatim filter, for this one
dependency. An embedder that installs its own subscriber filters those lines itself.

## Residual risk

- A verb that catches its own error and returns the text still discloses it; that is the verb's own text.
- A caller can tell a trap from a script error, and both from a verb's own refusal, by the code.
- The parent cannot tell a worker that names another verb with that verb's true hash, that claims a failure was
  not on lent authority, or that gives a false owner for it. A worker that has escaped the guest already writes the call's output.
- A script can forge the message and position its own writers see.
- Error text is at rest in the operations table until the row is pruned, as before.
- An operation settled by a node older than migration 0024 keeps the text in `error.detail`, for every reader of the
  operation, until it is pruned (one hour by default). The migration does not scrub it.
- A JavaScript error's class name is missing; the runner drops it.

## References

Core draft, "Errors" and "Failure detail"; MCP draft, "Parity"; Events draft, `lastError`; ADR-0060, 0084, 0109,
0146, 0147, 0150, 0161, 0175, 0180, 0196, 0197; restactd#2235.
