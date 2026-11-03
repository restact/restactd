---
status: proposed
amends: [6, 15, 21, 108]
summary: >-
  The core grows to what every server already does: it must accept ?input= and advertise
  query-input, and body input becomes optional. A path deeper than a verb property is an extension
  point. Drafted, awaiting a ruling: mandatory verb upload under the server's policy, and compute
  metering as a SHOULD with one wall-clock deadline per request tree.
---
# ADR-0141 — The core admits query input, mandatory upload and a wall-clock bound (amends ADR-0015)

**Status.** Proposed 2026-11-03. **Origin.** stackumi/restact#45 (the spec decisions of the split,
stackumi/restact#40) and stackumi/restact#39 (the npm second implementation). The spec text is on the split branch
(stackumi/restact#64). Parts 2 and 4 below are drafted but not applied there: each changes a
security-relevant rule and waits for a maintainer's ruling.

**What this ADR amends**

- [ADR-0006](0006-verbs-are-objects-with-properties.md): the path grammar no longer recurses past
  `/obj:verb/<property>` in the core (part 3). After part 2, `code` is no longer an optional
  property name: every server serves `PUT` on it.
- [ADR-0015](0015-conformance-minimal-core.md): the mandatory core gains query input (part 1) and,
  after the rulings, verb upload (part 2), and its compute-limit MUST becomes a SHOULD (part 4).
  Core tokens are a new kind of feature token: registered, and advertised by every server.
- [ADR-0021](0021-query-string-function-input.md): `?input=` is no longer an optional form behind
  `query-input`; every server accepts it, and body input is the option (part 1).
- [ADR-0108](0108-verbs-private-by-default.md): after part 2, `verb-reference-deployment` is always
  advertised, so its "absence is not proof" rule goes (part 2).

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
   MUST advertise `query-input`. A server MAY also accept the input in the body; when both are
   present the body wins. Body input becoming optional is its own change, so a ruling against it
   reverts alone. `query-input` stays registered, in the registry's new Core tokens table, which
   lists the tokens every server advertises and restates requirements the draft makes elsewhere.
2. **Upload is core (drafted, needs a ruling).** A server MUST accept verb creation and replacement
   through the reference profile and serve `PUT` on the `code` verb property, and MUST advertise
   `verb-reference-deployment` and `code-management`, which join the Core tokens table. Who may
   deploy is the server's policy, and a policy may admit nobody, so a server whose verbs arrive
   only out of band still conforms: it refuses every upload.
3. **Deeper paths are an extension point (applied).** The core addresses paths down to
   `/obj:verb/<property>`. A deeper path is extension point E10. Without an extension that defines
   one, a server MUST answer a second `:verb` segment with `501 unsupported-feature`, and a further
   `/name` after a verb property with `404 not-found`, never `405`, once the request has passed
   authentication and authorization.
4. **Compute metering is a SHOULD (drafted, needs a ruling).** Every server MUST enforce a
   wall-clock limit and a memory limit. A compute limit SHOULD be enforced, in a deterministic unit
   (fuel, instructions or interpreter steps). One request tree shares one deadline and, where
   compute is metered, one compute budget; it ends with `408` or `429`.

`data-plane` and `composition` stay optional. stackumi/restact#45 suggests promoting them as well; that needs its
own ruling.

## Rationale

- Parts 1 and 3 change nothing on the wire for restactd: they write down what it already does.
  Part 1 also puts function input in the request target, where it can reach logs, history and
  `Referer`; the draft's Security Considerations says so.
- Part 2 also matches restactd. It removes the core's "out of band only" profile as a separate
  shape: such a server now serves the endpoint and refuses through policy. The threat model already
  assumes hostile uploads, and with any authentication configured the anonymous principal cannot
  deploy. On an open server (no authentication) the anonymous principal can, so making the endpoint
  mandatory widens that server's surface unless its policy refuses. That is why it waits.
- Part 4 lets a host without fuel conform. Termination and the per-tree bound still hold, so
  amplification stays bounded. What is lost is run-to-run determinism on a host that bounds only
  wall clock: the same verb on the same input can finish once and be stopped the next time.

## Consequences

- restactd keeps metering fuel and advertising every token it advertises today. Parts 1 to 3 need
  no code change.
- Part 4 needs one. restactd gives each composed frame its own wall-clock deadline today
  (`wasm_exec.rs`, the MIN-2 note), while fuel is already one budget per tree. One deadline per
  tree is restactd#244.
- `maxComputeUnits` is in the server's unit and absent on a host with no compute limit; `cpu-budget`
  names any deterministic unit.
- The conformance runner's `--profile core` (restactd#811) reads the Core tokens table. Once part 2
  is ruled, it gains `verb-reference-deployment` and `code-management`.
- A client that checks for `query-input` (and, after part 2, the two upload tokens) keeps working,
  because every server advertises them.
