---
status: accepted
amends: [6, 15, 21]
summary: >-
  The core grows to what every server already does: it must accept ?input= and advertise
  query-input, and body input becomes optional. A path deeper than a verb property is an extension
  point. Compute metering becomes a SHOULD, with one wall-clock deadline per request tree. Verb
  upload stays optional; a server that serves it advertises code-management and
  verb-reference-deployment.
---
# ADR-0141 — The core admits query input and a wall-clock bound; upload stays optional (amends ADR-0015)

**Status.** Proposed 2026-11-03; accepted 2026-11-05. **Origin.** stackumi/restact#45 (the spec
decisions of the split, stackumi/restact#40) and stackumi/restact#39 (the npm second implementation).
The core draft applies parts 1, 3 and 4 (stackumi/restact#64). Part 2 is not adopted (Chris,
2026-11-05, ruling D13(b) on stackumi/restact#81, with Nathan's agreement).

**What this ADR amends**

- [ADR-0006](0006-verbs-are-objects-with-properties.md): the path grammar no longer recurses past
  `/obj:verb/<property>` in the core (part 3).
- [ADR-0015](0015-conformance-minimal-core.md): the mandatory core gains query input (part 1), and
  its compute-limit MUST becomes a SHOULD (part 4).
  Core tokens are a new kind of feature token: registered, and advertised by every server.
- [ADR-0021](0021-query-string-function-input.md): `?input=` is no longer an optional form behind
  `query-input`; every server accepts it, and body input is the option (part 1).

## Context

ADR-0015 made conformance a small mandatory core plus advertised optional features. Three things
have moved since. Every server we know of reads a function's input from `?input=`, because a
browser cannot send a `GET` with a body, yet the core treated that form as optional. Verb upload
through `POST /v1/modules` is how every client deploys, and restactd advertises `code-management`
and `verb-reference-deployment` unconditionally, yet both were optional. And the core required a
compute limit that only a fuel-metering engine can meet exactly: a Node host (stackumi/restact#39, restactd#818)
can bound a request by wall clock, adding interpreter steps once its runner counts them, but has
no fuel.

The core grammar also allowed recursion past `/obj:verb/<property>` (`/a:b:c/code`), which no
implementation serves. restactd answers a second `:verb` segment with `501 unsupported-feature`
(`handle_v1_inner`; `http_tests::unknown_routes_and_nested_addressing`) and a further `/name` after
a verb property with `404 not-found` for every method, from `property_op`'s catch-all arm, once the
path checks (`400`), `deny_anonymous_mutation` (`401`) and `deny_change` (`403`) have let it through.

## Decision

The mandatory core of ADR-0015 changes in four ways.

1. **Query input is core (applied).** A server MUST accept a function's input in `?input=`, and
   MUST advertise `query-input`. A server MAY also accept the input in the body; a request
   carrying both is refused `400 invalid-input` before the verb runs. Body input becoming
   optional is its own change, so a ruling against it reverts alone. `query-input` stays registered, in the registry's new Core tokens table, which
   lists the tokens every server advertises and restates requirements the draft makes elsewhere.
2. **Upload stays optional (not adopted).** The draft proposed that every server accept verb
   creation and replacement through the reference profile and serve `PUT` on the `code` verb
   property, refusing through policy where it admits no uploader. It is not adopted. A server MAY
   serve upload; one that does MUST advertise `code-management` and `verb-reference-deployment`.
   A server whose verbs arrive only out of band serves neither, and conforms.
3. **Deeper paths are an extension point (applied).** The core addresses paths down to
   `/obj:verb/<property>`. A deeper path is extension point E10. Without an extension that defines
   one, a server MUST answer a second `:verb` segment with `501 unsupported-feature`, and a further
   `/name` after a verb property with `404 not-found`, never `405`, once the request has passed
   authentication and authorization.
4. **Compute metering is a SHOULD (applied).** Every server MUST enforce a
   wall-clock limit and a memory limit. A compute limit SHOULD be enforced, in a deterministic unit
   (fuel, instructions or interpreter steps). One request tree shares one deadline and, where
   compute is metered, one compute budget; it ends with `408` or `429`.

`data-plane` and `composition` stay optional. stackumi/restact#45 suggests promoting them as well; that needs its
own ruling.

## Rationale

- Parts 1 and 3 change nothing on the wire for restactd: they write down what it already does.
  Part 1 also puts function input in the request target, where it can reach logs, history and
  `Referer`; the draft's Security Considerations says so.
- Part 2 would have matched restactd, but it would also have widened every server's surface. On an
  open server (no authentication) the anonymous principal can deploy, so a mandatory upload
  endpoint adds an attack surface unless the server's policy refuses. Keeping upload optional
  leaves an out-of-band-only server with no upload endpoint at all, and the two tokens tell a
  client whether it can deploy.
- Part 4 lets a host without fuel conform. Termination and the per-tree bound still hold, so
  amplification stays bounded. What is lost is run-to-run determinism on a host that bounds only
  wall clock: the same verb on the same input can finish once and be stopped the next time.

## Consequences

- restactd keeps metering fuel and advertising every token it advertises today, `code-management`
  and `verb-reference-deployment` included. Parts 1 and 3 need no code change.
- Part 4 needs one. restactd gives each composed frame its own wall-clock deadline today
  (`wasm_exec.rs`, the MIN-2 note), while fuel is already one budget per tree. One deadline per
  tree is restactd#244.
- `maxComputeUnits` is in the server's unit and absent on a host with no compute limit; `cpu-budget`
  names any deterministic unit.
- The conformance runner's `--profile core` (restactd#811) reads the Core tokens table, which does
  not list the two upload tokens. After part 4, its compute-limit check `CORE/LIM-02` must accept a
  runaway verb stopped by the wall-clock limit, so that a host without fuel passes (restactd#811).
- A client that checks for `query-input` keeps working, because every server advertises it. A
  client that deploys checks for `code-management` and `verb-reference-deployment` first.

## Amendment (2026-11-10, stackumi/restact#74, restactd#1149): a server-ended deadline is 504

The core draft answers a request the server ends at its own deadline with `504` `timeout`, and `408` only for a request whose content was still arriving. Read this record's `408` for the wall-clock bound as `504`.

Retry-After on `504` (Chris Byrd, 2026-11-10): none. A deadline the server enforced recurs on retry. The body-cut `408` and the `429` keep their advisory `Retry-After: 1`.
