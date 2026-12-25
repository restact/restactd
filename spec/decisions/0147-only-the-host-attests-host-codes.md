---
status: accepted
amends: [130, 138]
summary: >-
  A verb may raise only invalid-input, forbidden, not-found and conflict among the host-reserved
  codes. Any other reserved code it returns, or forges with the script host-error tag, answers 422
  invalid-input naming the attempted code, with no host status or header. A code the host minted
  in the same request tree keeps its status and headers. No WIT, schema or feature token change.
---
# ADR-0147 — Only the host attests host codes

Amended by [ADR-0221](0221-site-checks.md): while a site check or preparation is registered, `result-refused` is a code only the server attests, and
a covered frame's host refusals leave the tree's record when it ends.

Amended by [ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md): `invalid-verb-response` and `signature-invalid` join the codes a guest cannot raise. The script runners mint `invalid-verb-response` for a `handle` return that breaks ADR-0161 D16 and honour it as one of their own codes.

Amended by [ADR-0214](0214-failure-detail-for-code-writers.md) on 2026-12-22: `trap` and `script-error` are host codes,
attested by how the frame ended, and the script runners count `script-error` among the codes they mint.

Accepted 2026-11-05 by Chris Byrd on restactd#975, from that review's finding F1. Generalises the
`delegation-bound`, `verb-unlinkable` and `verb-not-deployed` gates ([ADR-0138](0138-verb-not-deployed-error.md))
to every reserved code. No `wit/` change: the code stays a string in `invocation-error`.

## Context

The status table (`http_util.rs`, `restact_status`) gives a reserved code a status and, for some, a
header: `unauthorized` is 401 with `WWW-Authenticate: Bearer`, `quota` and `cpu-budget` are 429 with
`Retry-After`. A guest reaches the table by returning the code from `invoke`, or in JavaScript and
Python by throwing the SOH-delimited host-error tag. Only three codes were checked, so a verb could
answer a caller as if the host had refused the request.

## Decision

- The table gains a **guest-raisable** column, default false. Only `invalid-input`, `forbidden`,
  `not-found` and `conflict` are true.
- A verb that returns any other host-reserved code gets `invalid-input` (422), the detail naming the
  attempted code. A code the registry does not reserve stays the verb's own.
- A host-attested refusal keeps its status and headers. The host records every error it hands a
  guest, and every refusal a native verb or a script runner raises, in the request tree's record
  (`TreeRefusals`). Only a code a verb may not raise is kept, with at most 8 messages each, since no other is ever
  looked up. A native's `quota`, `timeout` and `request-in-flight` ([ADR-0052](0052-native-verbs-and-embedding-api.md)'s
  amendment) and `object-binding` ([ADR-0208](0208-verb-side-object-delete.md) D11) are not recorded. A
  guest-returned code is honoured only when the record holds it, and then with the host's recorded detail. The check runs at each frame's boundary and at the root, so a callee's
  forgery never reaches its caller.
- The JS and Python runners honour a hand-built tag for the codes they mint themselves
  (`cpu-budget`, `memory-limit`, `internal`, `invalid-verb-response`, which a runner mints when a
  script's `handle` return breaks ADR-0161 D16, and `script-error`) only when they raised that exact message,
  and answer a forged one `invalid-input` naming it; a runner-raised code from a script frame is
  recorded as the host's.
- Under process isolation the worker runs the same gate, and the parent takes the status from the
  table for the reply's code, never from the wire's status number.
- The reserved codes are one table, `CODES` in `http_util.rs`: `(code, status, guest-raisable)`. It
  holds every code the host emits for its own conditions, registered or not, and a unit test fails
  on a minted code with no row.

## Consequences

- A verb that signalled quota or auth failures through its own return value now sees 422. The four
  raisable codes and any code of its own are unaffected.
- A new reserved code needs a column value: a unit test walks the table.
- The record is keyed by code, so a verb can pass up a refusal the host raised elsewhere in its
  tree, which is the intended propagation.

Amended 2026-11-05: the runners' engine and frame faults are `internal`.
