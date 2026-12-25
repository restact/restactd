---
status: accepted
amends: [43]
summary: >-
  An invocation or composed call whose route resolves to no verb answers 404 verb-not-deployed
  (feature verb-not-deployed); not-found keeps every other meaning. The code is about the route
  the caller named only: a verb's result carrying it is answered not-found. Resolution reads only
  the verb registry, which discovery already lists, so it reveals nothing new. No WIT change.
---
# ADR-0138 — A route that resolves to no verb answers 404 `verb-not-deployed` (restactd#737)

Proposed 2026-10-30; accepted 2026-10-30. The standard change was approved on 2026-10-29
(restact/restact#30), and this design was accepted as
proposed: the `featureToken` enum value falls within that approval, the token is the code's own
string, the verb-property plane and `OPTIONS` keep `not-found`, P4 goes into the draft, and a code a
verb returned is answered `not-found`. Driven by restactd#737. Amends [ADR-0043](0043-compose-call-patterns.md)
(what a pattern edge to an absent target returns). Feature token `verb-not-deployed`.

**No `wit/` change**: the code is a new value of the existing `invocation-error.code` string, and
the runners and SDK do not change. The standard changes (draft text, a registry row, the
`featureToken` schema enum) are under "Draft and registry changes"; they fall within the approval
above, and the restact-specs PR still needs the maintainer's OK to merge.

## Context

A mutator composes `<object>:accept` through a `*:accept` pattern (ADR-0043) so a veto deployed
there can refuse the change, and treats "nothing deployed there" as consent. Today both outcomes
answer `not-found`: an absent route (`InvokeError::NotFound`, `sub-verb not deployed`), and a
deployed veto that refused with `not-found`, whether its own code, an object it may not read (#583)
or a pass-up from its own call. A caller that reads every `not-found` as absence skips a deployed
veto; a downstream embedder's mutators do exactly this. The message is no help: any verb can write
`sub-verb not deployed`, and a veto passing up its own call's message looks absent.

The caller needs a code meaning "no verb ran for the route I named" that no verb can produce, with
no existence oracle for objects or verbs and no change to the guest contract. Facts this relies on:

- Resolution (`registry.rs`, draft §Resolution) reads only the definitions registry, never stored
  object data or an object ACL.
- Reference discovery is unauthenticated and lists every registry route, natives included
  (`discovery.rs`); redaction removes only property defaults and ACL tokens. Which routes resolve
  is already public.
- A guest can return any `invocation-error` code: a Rust or native verb sets the field, and the JS
  and Python runners read only the `\u0001restact-host-error\u0001` message prefix. The host honours
  `delegation-bound` and `verb-unlinkable` from a guest only when it recorded the refusal in the
  same tree (ADR-0130 D4).

## Decisions

### D1. The code

`verb-not-deployed`, status `404`: the invoked route, or a composed call's target, resolves to no
verb definition, so no verb ran for that route. Over HTTP: `restact_code` `verb-not-deployed`,
`detail` `no verb deployed`, `restact_verb` the verb part of the route from the colon on (for example `:nosuch`), as every
problem response gives it. In composition the calling verb
receives `invocation-error { code: "verb-not-deployed", message: "sub-verb not deployed" }`. Both
texts are fixed host sentences that interpolate nothing. `not-found` keeps every other meaning: an
absent or unreadable object, a verb's own `not-found`, an unaddressable route (D2.4), and an absent
verb on a server without the token.

### D2. When the host answers it

The host answers `verb-not-deployed` only from its own resolution of the route the immediate
requester named: the HTTP request's route, or the target of one `compose.invoke`. The checks run in
the order listed, except that C3's depth, fan-out and cycle bounds are checked after resolution and
the execute check, as they were before this change, so a target at the depth limit that is also
absent answers `verb-not-deployed`. Neither order reveals anything the other hides. Every row not
marked new is today's behaviour.

#### D2.1 Direct invocation (`GET /act/<path>:<fn>`, `HEAD`, `POST /act/<path>:<action>`)

| # | Request or state | Answer |
|---|---|---|
| H1 | A `.` or `..` path segment, literal or percent-encoded (#750) | `400 invalid-input` |
| H2 | A refusal decided from the credential and request alone: a bad credential, the Host allowlist or cross-origin guard (ADR-0117), a path-scoped sub-token on any verb route (ADR-0092), a read-only grant on `POST` (ADR-0109) | `401` / `403`, the same whether or not a verb resolves |
| H3 | The object part is not addressable (an `@` or empty segment) | over HTTP and at the `/mcp` facet an `@` segment is refused `400 invalid-input` at the edge, like a dot segment; any other unaddressable route `404 not-found` (D2.4). Never `verb-not-deployed` |
| H4 | The route resolves to no definition | **new: `404 verb-not-deployed`**, identical for every caller, whatever is stored at the path and whoever may read it |
| H5 | A definition resolves; the method does not match its kind | `405` |
| H6 | The caller is over quota | `429`, after the route and the method are judged, on both backends |
| H7 | The execute policy denies the caller, a born-private verb (ADR-0108) included | `401` / `403`, never `verb-not-deployed` |
| H8 | A `runs_as=owner` or delegation refusal; a stored verb that no longer links | `403 delegation-bound` / `500 verb-unlinkable` |
| H9 | The verb ran and failed with `not-found` | `404 not-found` |
| H10 | The verb ran and its result carries `verb-not-deployed` | **new: `404 not-found`**, message kept (D3) |
| H11 | `POST` with `Prefer: respond-async` | `202`; the operation's `error` carries H3 to H10, so `verb-not-deployed` for H4 |

#### D2.2 Composition (`compose.invoke(target, input)`)

| # | State | What the calling verb receives |
|---|---|---|
| C1 | The caller has no compose grant | `forbidden` |
| C2 | `target` matches no declared edge, exact or `*:<verb>` | `not-declared` |
| C3 | Depth, fan-out or cycle bound | `composition-cycle` |
| C4 | The target's object part is not addressable (`.`, `..`, `@`, an empty segment) | `not-found` (D2.4); the composed target is an argument, not a request target, so it does not get the HTTP dot-segment `400` |
| C5 | The target resolves to no definition | **new: `verb-not-deployed`**, `sub-verb not deployed` |
| C6 | A function calls an action | `forbidden-side-effect` |
| C7 | The callee's execute policy denies the frame's principal | unchanged: `unauthorized` for an anonymous principal, `forbidden` for an authenticated one |
| C8 | A `runs_as=owner` or delegation refusal; a link failure | unchanged codes |
| C9 | The callee ran and failed with `not-found` | `not-found` |
| C10 | The callee ran and its result carries `verb-not-deployed` | **new: `not-found`**, message kept (D3) |

A `*:<verb>` pattern only admits the edge at C2; the target then resolves by the normal walk, so
`ws/7:accept` finds a definition on `ws/7`, `ws/{id}`, `ws` or the root, and a veto on an ancestor
guards its descendants. C5 applies only when none holds one.

#### D2.3 Accessor dispatch, native verbs, binding and policy

| # | Case | Answer |
|---|---|---|
| A1 | Bare-path request, no candidate accessor resolves | the data plane; an absent or unreadable object is `404 not-found`. Never `verb-not-deployed`: the request named no verb |
| A2 | A candidate accessor resolves | an ordinary invocation, H5 to H10 |
| A3 | The accessor resolved at the dispatch pre-check and was undeployed before the call | `404 not-found`; the bare-path handler rewrites `verb-not-deployed` |
| A4 | Dispatch skipped (sub-token, secrets-mount path, dispatch off) | the data plane |
| A5 | Explicit accessor route (`GET /act/pet/dog:get`) | a direct invocation: `verb-not-deployed` when no `get` resolves |
| A6 | An accessor composing child accessors | C1 to C10 per child |
| N1 | A native verb at the key the route resolves to | runs like an upload; an upload at the same key shadows it (ADR-0052) |
| N2 | No native and no upload resolve | `verb-not-deployed` |
| N3 | The shadowing upload is deleted | the native resolves again |
| N4 | A native's result carries `verb-not-deployed` | `not-found` (D3 covers native frames) |
| B1 | Unbound `/:verb` | resolves at the root only; `verb-not-deployed` when the root has none, even if `a:verb` exists |
| B2 | Bound literal `a/b:verb` | the walk `a/b`, `a`, root |
| B3 | Entity `counters/{id}:incr` | resolves for every `counters/<x>`, stored or not, readable or not, so the code says nothing about instances |
| B4 | Object-binding modes | unchanged; they govern deployment and deletion, not invocation (Objects draft §Object Binding) |
| P1 | Execute denied | `401` / `403` (H7, C7) |
| P2 | `read` denied on `code`/`meta`, execute allowed | the verb runs |
| P3 | Bound to an object the caller may not read | resolution ignores objects; the verb runs or is refused by execute policy, and its reads of that object answer `not-found` |
| P4 | A server withholds a deployed verb from a caller (omits it from that caller's discovery) | MUST answer that caller as for an absent verb. The reference host withholds none |

#### D2.4 An unaddressable route is never "absent"

H3 and C4 are never `verb-not-deployed` (C4 and the HTTP edge's remaining unaddressable routes answer `not-found`; an `@` segment over HTTP or at the facet is refused `400` before resolution): the shared resolution step checks addressability first. (Today
`WasmtimeExecutor::invoke` resolves before any such check, so `a/@b:v` would otherwise get the new
code.) A composer that builds `<id>:accept` from an attacker's id (`../x`, `@host`, an empty
segment) must never hear "nothing deployed there", or it skips the guard; `not-found` makes it
refuse. A well-formed route from a hostile id is answered truthfully; the composer validates ids.

A name the server reserves is not "absent" either. While a secrets mount is configured, `seal` on a path that is not a
mount path answers `not-found` over HTTP, over MCP and in composition, whether or not a definition of that name is stored
there (ADR-0087 D4; the Connectors draft sets the code). The answer is the same for every caller, so P4 has nothing to hide.

### D3. Only the route the caller named

The host mints the code at resolution only: in `invoke_core` (every frame), and at the root in
`WasmtimeExecutor::invoke` and `invoke_metered` (the process-isolation worker). After the resolved
verb runs, `invoke_core` rewrites any error whose code is `verb-not-deployed` to `not-found` and
keeps its message. That covers a guest or native `invocation-error` (`InvokeError::Guest`), a
`Remote`, a `Refused` and the new variant itself. So `invoke_core(route)` returns
`verb-not-deployed` exactly when `route` did not resolve.

The rewrite runs at every frame, not only the root. Mutator M composes veto `ws/7:accept`, which
composes a missing `ws/7:audit` and lets the error propagate. Without the rewrite M receives
`verb-not-deployed` and skips a deployed veto, which is the bug. With it M receives `not-found` and
refuses. Forgery gets the same answer: a Rust or native verb returning the code, or a script that
builds or rethrows the tag, is rewritten at its own frame boundary. No verb can make its caller
believe the route it was invoked on is empty.

The rewrite's target is `not-found`, not ADR-0130's `invalid-input`: the commonest source is a
legitimate pass-up that already answered `not-found`, `invalid-input` would blame the caller's
input, and for a caller that reads only `verb-not-deployed` as absence `not-found` fails closed.

The boundary also checks the shape of the code, before any other judgement of it. A code a guest or
native verb returns that is not a lower-kebab-case token (ASCII lowercase letters, digits and single
interior hyphens, at most 64 bytes) is replaced at the frame by `invalid-input`, the code the host
already gives a reserved code it does not honour, and its message is kept; the verb's own
application error is then answered `422`. A forged `verb-not-deployed\u0001x` therefore never
reaches a composer as a string whose first SOH-separated field a script's `hostCode` would read as
the reserved code, and the exact-match judgements of `delegation-bound` and `verb-unlinkable` cannot
be sidestepped the same way. The rewrite additionally compares the first SOH-separated field, as
defence in depth.

### D4. No existence oracle

- **Objects.** Resolution reads no object data or ACL (B3, P3), so H4 is the same for a readable
  object, an unreadable one or nothing: bob's `POST /act/alice-private/x:nosuch` and
  `POST /act/never-stored/x:nosuch` get the same status, code and detail.
- **Verbs.** The code reveals only "a definition resolves for this route", which anyone can compute
  from reference discovery and the resolution rules. A server that withholds verbs is bound by P4.
- **Order.** H1 and H2 come first and do not depend on resolution; a path-scoped sub-token cannot
  probe at all. Every answer after H4 concerns a verb the caller can already see. In composition C2
  limits probing to declared edges, and `runs_as=owner` does not change the registry's answer.

What an attacker gains: a malicious verb can return the code, but D3 rewrites it, and it could
already return `not-found`. An object value never takes part in resolution. A request learns what
discovery publishes. No capability is added, run-as-caller and attenuation are untouched, and no
invariant in `CLAUDE.md` or `host/CLAUDE.md` is weakened.

### D5. What a composing verb sees

| Tier | Result of composing an absent target (C5) |
|---|---|
| Rust, cargo-component bindings | `compose::invoke(..)` returns `Err(InvocationError { code: "verb-not-deployed", message: "sub-verb not deployed" })` |
| Rust, `restact-sdk` | `restact_sdk::compose(..)` returns `Err(Error { code: "verb-not-deployed", .. })` (`Error` aliases the same record) |
| JavaScript | `compose(route, input)` throws an `Error` whose `message` is `\u0001restact-host-error\u0001verb-not-deployed\u0001sub-verb not deployed`; the documented `hostCode(e)` returns `"verb-not-deployed"` |
| Python | `compose(route, input)` raises `RuntimeError` with the same message; `host_code(e)` returns `"verb-not-deployed"` |
| Native | `NativeCtx::compose(..)` returns `Err(InvocationError { code: "verb-not-deployed", .. })` |

Uncaught, the runner returns that code and D3 turns it into `not-found` for the verb's caller. The
rule for authors: only `verb-not-deployed` means absent; anything else, `not-found` included, is a
refusal. The SDK gains no `not_deployed()` constructor, since the host would rewrite it.

```js
// Illustrative sketch, not shipped code.
try {
  compose(String(id) + ":accept", proposal);   // a veto that returns normally accepts
} catch (e) {
  if (hostCode(e) !== "verb-not-deployed") throw e;   // any other failure refuses the change
}
```

### D6. Feature token and discovery

- **Token `verb-not-deployed`**, the code's own string (the `object-binding` precedent). The
  reference host and every embedder build always advertise it.
- **No off-switch.** Turning a sharper error code off would only restore the ambiguity, and there
  are no deployments to stay compatible with (the no-shim ruling). The off state is what a
  server without the token does.
- **Contract**: the registry row under "Draft and registry changes". **Without the token** absence
  and refusal look alike, and a composer following D5 fails closed: every optional call looks
  refused, which is loud and safe.
- **Who checks.** A verb cannot read discovery, so the deploying application checks
  `service.features` at bootstrap, or runs conformance with
  `RESTACT_CONFORMANCE_REQUIRE_FEATURES=verb-not-deployed`. x-restact `requiresFeatures` is
  informational; the reference host does not enforce it at deploy.

### D7. Every plane, both backends, every store

- **One resolution step.** One host helper answers unaddressable (`NotFound`), absent (the new
  `InvokeError::VerbNotDeployed`) or the definition, and `WasmtimeExecutor::invoke`,
  `invoke_metered`, `invoke_core`, `resolve_kind` and the `/mcp` facet all use it. The variant maps
  to D1's texts in `invoke_error_parts`, `restact_status` and `invoke_error_to_ie`. `NotFound`
  stays for objects and unaddressable routes, with a neutral detail instead of `no verb deployed`.
- **Process isolation.** The worker runs the same `invoke_metered`, `run_tree` and `invoke_core`;
  its answer crosses as `Remote { 404, "verb-not-deployed", .. }`. The parent resolves the
  route before it starts a worker and answers `verb-not-deployed` itself, so it answers `not-found`
  for that code from any worker: a call racing a deploy gets the fail-closed answer. As in ADR-0130 D4, the
  parent never takes a worker's word over its own registry.
- **Host `/mcp` facet (ADR-0093).** `invoke_verb`'s pre-check answers `verb-not-deployed` for an
  absent route, `400 invalid-input` for a dot or `@` segment and `501 unsupported-feature` for a
  second verb, as HTTP does (D6.1 parity).
- **Elsewhere.** Async operations carry the code (H11). A schedule or subscription firing an
  undeployed target logs today's line (`Display` keeps `no verb deployed`). Hooks belong to a
  deployed verb. The telemetry outcome stays `VerbError`.
- **Stores.** None is touched; Mem, Fs and PostgreSQL behave the same.

### D8. Out of scope

- The verb-property plane (`:verb/code|meta|policy|props|history`) and `OPTIONS` keep `404
  not-found` for an absent verb: they answer about management resources, and discovery answers
  absence there. Deploy-time refusals are unchanged.
- Async `POST` still answers `202` before resolution (H11).

## Draft and registry changes

For the restact-specs PR (draft `draft-byrd-restact-protocol-00.md` at 5f55f4d):

1. **§Errors table**, a new row after `not-found`:
   `| verb-not-deployed | 404 | the invoked route, or a composed call's target, resolves to no verb
   definition ({{resolution}}); no verb ran for that route. Answered only by a server that
   advertises the verb-not-deployed feature, and never passed up from a verb that ran
   ({{composition}}) |`
   The `not-found` row gains a closing sentence: "On a server that advertises `verb-not-deployed`,
   an invocation or composed call of a route that resolves to no verb is answered with that code
   instead ({{composition}})."
2. **§Resolution.** "If no definition is found, the server MUST return `404`." becomes: "Resolution
   depends only on the deployed definitions, never on the target object's stored data or on
   whether the caller may read it. If no definition is found, the server MUST return `404`; a
   server that advertises the `verb-not-deployed` feature MUST answer an invocation of that route
   with `restact_code` `verb-not-deployed` ({{errors}}). A server that withholds a deployed verb
   from a caller (for example, omits it from that caller's discovery document) MUST answer that
   caller's invocations of it, direct or composed, as for an absent verb."
3. **§Composition**, a paragraph after rule 5: "**Absent targets.** A server that advertises the
   `verb-not-deployed` feature MUST report a composed call whose target resolves to no definition
   ({{resolution}}) to the calling verb as `verb-not-deployed`. It checks the declared call graph
   (rule 1) first, and answers a target whose object path is not addressable ({{addressing}}) as
   `not-found`, never as `verb-not-deployed`. The code describes only the route the calling verb
   named: when a verb that ran returns `verb-not-deployed`, or passes it up from a call it made, the
   server MUST answer that verb's caller `not-found` instead. A calling verb can therefore treat
   `verb-not-deployed`, and only that code, as "no verb is deployed there"."
4. **§Active Properties**, after "the server serves the stored representation unchanged": "A
   bare-path request names no verb, so it is never answered `verb-not-deployed`; an explicit
   accessor invocation such as `GET /pet/dog:get` is an ordinary invocation."
5. **§Security Considerations**, a new bullet: "**Optional calls.** A verb that calls another verb
   only when one is deployed (a veto, an extension point) must treat only `verb-not-deployed` as
   absence; `not-found` can come from a deployed verb that refused. A guard must be executable by
   every caller it guards (an execute refusal fails closed, a withheld verb looks absent), and a
   calling verb that builds a target route from input must validate that input, because a
   well-formed but wrong route is truthfully answered as absent."
6. **`registries/feature-tokens.md`**, a row after `compose-patterns`:
   `| verb-not-deployed | A direct or composed invocation of a route that resolves to no verb
   definition is answered 404 with restact_code verb-not-deployed, and not-found from an invocation
   never means that. A verb that ran never passes the code to its caller, which gets not-found
   instead, so a composing verb may read verb-not-deployed, and only that, as "nothing is deployed
   there". Without the token an absent verb is answered not-found, which a client cannot tell from
   a refusal. | provisional | draft §Errors, §Composition; ADR-0138 |`
7. **No change** to §IANA (the Error Codes registry is seeded from the §Errors table) or Appendix
   WIT. In this repo, add the token to the `featureToken` enum of
   `openapi/x-restact-extension.schema.json` and run `python3 openapi/scripts/validate.py`. The
   `invocation-error.code` comment ("e.g. invalid-input, not-found") stays accurate; naming the new
   code there would need the maintainer's approval (ADR-0116) and could ride the WIT-comment lane (#627).

## Alternatives considered

- **Keep `not-found`, tell the cases apart by message.** Messages are no contract, any verb can
  write `sub-verb not deployed`, and a pass-up still looks absent: the bug again.
- **A probe import (`compose.exists(route)`).** A WIT change, a gap between probe and call, and the
  nested pass-up stays ambiguous. The error code answers in the call itself.
- **Pass the code up when the host recorded it in the tree** (ADR-0130's `verb-unlinkable` rule).
  A nested absence is real but is not the caller's route, so the outer caller skips a deployed veto.
- **Rewrite to `invalid-input`** (ADR-0130's shape). Rejected under D3.
- **Another status.** `410` says it used to exist, `501` is for unsupported features, `424` for a
  failed dependency. `404` is HTTP's meaning, and clients keyed on status are unaffected.
- **A core requirement with no token.** A client could not tell an older server's `not-found` from
  a refusal; the draft's discovery-gating convention exists for this.
- **Another token name** (`distinct-verb-absence`). The code's own name is one string to search.
- **The property plane and `OPTIONS` too.** Widens the change across the management plane's 404s
  and the bridge's admin tools for no consumer (D8); it can come later under its own token.
- **On the A3 race, fall through to the data plane.** A write would run under the baseline object
  policy instead of the accessor it was routed to, for a window of milliseconds.
- **`verb-not-deployed` for an unaddressable composed route**, literally true. Rejected under D2.4.
- **A `.code` property on script errors.** Changes both runners (TCB) for what the documented
  helpers already give.

## Consequences

- A composing verb can call an optional verb safely. An embedder's mutators that do so
  switch to the D5 test.
- An absent route's code changes for every invocation. Clients keyed on `404` see no difference;
  clients keyed on `not-found` for "no such verb" switch. The `restact` CLI prints
  `verb-not-deployed (HTTP 404): no verb deployed`.
- `InvokeError` gains `VerbNotDeployed`; `NotFound` loses its verb wording. Discovery and the
  schema enum gain the token. A verb can no longer tell its caller "absent".
- Docs fix carried here: `docs/authoring-verbs.md` §"Distinguishing host errors" says a script-built
  tag is reported as `script-error` and the host honours the tag only on errors it raised. The
  runners read only the prefix, so a script can produce any code, as a Rust verb can; the
  exceptions are the host-asserted `delegation-bound`, `verb-unlinkable` and `verb-not-deployed`.

## Channel reach

- **HTTP API**: direct invocation and async operation errors. Docs: `docs/http-api.md` §Errors,
  `docs/reference/errors.md`, `docs/start/quickstart.md`, `docs/authoring-verbs.md`,
  `docs/guides/javascript.md`, `docs/guides/python.md`, `CHANGELOG.md`.
- **Host `/mcp` facet**: `invoke_verb` matches HTTP (D7).
- **`restact mcp` bridge**: forwards the host's problem, and `Problem::summary()` names the code; no
  code change. `cli/scripts/mcp/m0-core.sh` accepts a `404`. `cli/src/mcp/guide/authoring-js.md` gets the rule.
- **`plugins/`**: `restact-http-basics/references/error-codes.md`,
  `restact-publish-verbs/references/script-verb-contract.md` (the `compose` row),
  `restact-rust-verb-sdk/references/sdk-cheatsheet.md`; then `make plugins-sync`, the re-bless
  (`./plugins/tools/sync-vendored.sh --update-lock`) and `make plugins-check`.

## Testing

Tests come first, on both backends (`scripts/conformance-test.sh` runs the suite twice with HS256
tokens; `native-test.sh` covers both); no store leg, since nothing touches a store. Host tests use
public surfaces (the router, `Executor::invoke`), so they compile today and fail on assertion.

- **Unit.** `restact_status("verb-not-deployed")` is `404`; the D1 texts from `invoke_error_parts`
  and `invoke_error_to_ie`, with `not-found` kept for objects; the D3 rewrite of `Guest`, `Remote`
  and `Refused`, other codes untouched; the telemetry outcome `VerbError`; A3 at the bare-path
  mapping.
- **HTTP, in-process** (`host/src/tests/http_tests.rs` or a new `verb_not_deployed_tests.rs`): H4 for
  `GET`, `HEAD` and `POST`, bound and unbound (B1), with the B2 and B3 controls running; H1 (`..`)
  and H3 (`@`, the edge's `400 invalid-input`); H2 (a sub-token and a read-only grant get the same `403` on an
  absent and a present route); H5; H7 (bob `403`, anonymous `401`, born-private `403`); H9 (an
  obj-probe read of a hidden object); H10 (a forged tag from JS and Python, a native returning the
  code); H11; D4 (bob's absent route at alice's private object and at a never-stored path: same
  status, code and detail).
- **Composition** in Wasm, JS and Python: `verb-not-deployed` for an absent declared target;
  `not-found` when a callee passes up its own absent call or forges the code; controls
  `not-declared`, `forbidden` (execute-denied veto), C5 before C6 for a function composer, and C4.
  With `*:accept`, an ancestor's veto resolves for a descendant. The Wasm cells use two new
  test-only commands on `examples/obj-remove-probe`: `call <route> <input>` (prints
  `ERR:<code>:<message>` on failure) and `raise <code> <message>`.
- **Accessor** A1, A5 and A6; **native** N2 to N4 (`HostBuilder` test and `native-test.sh`);
  **isolation**: `worker_invocation_round_trips_through_real_host_binary` asserts
  `Remote { 404, "verb-not-deployed" }`, and a parent test shows the D7 check; **`/mcp` facet**:
  same status and code as HTTP for an absent route, `400` for a dot segment.
- **Black-box**: one `spike-smoke.sh` cell for H4; flip the pins on `no verb deployed` and
  `sub-verb not deployed` in `http_tests.rs` and `http_util.rs`. `CORE/ADDR-02` stays `Must`.

Conformance checks in `conformance/src/main.rs`, all `Level::Optional("verb-not-deployed")`; a JS or
Python check `SKIP`s without its source language, as `CORE/METH-06` does:

| Check | Asserts | Extra gate |
|---|---|---|
| `OPT/VND-01` | H4 for `GET` and `POST`, bound and unbound; `conf/deep/x:wc` resolves to `conf:wc` | |
| `OPT/VND-02` | `405` for a wrong method; a `{id}` verb on a never-stored instance runs | |
| `OPT/VND-03` | the demo fixture's `call` passes up an absent target; the HTTP caller gets `not-found` | `composition` |
| `OPT/VND-04`/`-05` | a JS / Python `*:accept` composer reports what it caught: `verb-not-deployed` for none, `not-found` for a pass-up, a forged code and an `@` target, `ok` for an accepting veto | `compose-patterns` |
| `OPT/VND-06` | a JS function composer's absent target gives `verb-not-deployed` | |
| `OPT/VND-07` | A1 and A5 | `bare-path-accessor-dispatch` |
| `OPT/VND-08` | an uncaught forged JS tag gives HTTP `404 not-found` | |
| `AUTHZ/VND-HIDDEN` | D4 under HS256 (add to `authz_checks`' skip list) | `object-policy` |
| `AUTHZ/VND-EXEC` | H7 and C7 never answer the new code | |

## Implementation plan

1. **Approval and spec** (orchestrator): the maintainer approves this ADR and the restact-specs PR.
2. **Host tests** (test-engineer): the unit, HTTP, composition, accessor, native, isolation and
   `/mcp` cells in `host/src/`, the flipped pins, and the two `obj-remove-probe` commands (built by
   `scripts/build-examples.sh`). Done when each fails for the right reason.
3. **Black-box tests** (test-engineer, parallel with 2): the conformance checks and the
   `spike-smoke.sh` and `native-test.sh` cells, on a `RESTACT_TEST_PORT` in the program's block.
   Done when they fail on today's host and `SKIP` correctly without a runner.
4. **Implementation** (host-engineer): the resolution helper and `InvokeError::VerbNotDeployed`, the
   three minting sites, the D3 rewrite, the `http_util.rs` and `wasm_exec.rs` mappings, the A3
   rewrite, the facet pre-check, the parent check in `process_exec.rs` (and its stale comment), the
   telemetry arm, the token in `discovery.rs`, the schema enum. Done when 2 and 3 pass unweakened
   under `cargo clippy -p restactd --lib --bins --tests -- -D warnings`, `cargo test -p restactd`,
   `./scripts/conformance-test.sh`, `./scripts/native-test.sh`, `./scripts/spike-smoke.sh`,
   `python3 openapi/scripts/validate.py` and `make check-c4`.
5. **Review** (code-reviewer): D2 to D4, the D7 parity points, test quality.
6. **Docs** (docs-keeper, same PR): the Channel reach list and the docs fix under Consequences, then
   `make plugins-sync`, the re-bless, `make plugins-check`, `make adr-check`. The status moves to
   accepted with the maintainer's approval.

## Residual risk

- **Registry lag across nodes.** A multi-node PostgreSQL node learns of a peer's deploy through
  `LISTEN`; until then it answers `verb-not-deployed`, so a guard deployed moments ago can look
  absent there. The window predates this ADR; the code now names it. Deploy a guard before relying
  on it.
- **Servers that withhold verbs.** Under P4 a withheld guard looks absent to that caller's
  compositions; the draft's security bullet covers it. The reference host withholds none.
- **A guard is only as strong as deploy authority below it.** Whoever may deploy `ws/7:accept`
  shadows `ws:accept` for `ws/7`. Resolution already works this way.
- **Hostile ids in well-formed routes** are answered truthfully as absent; the composer validates
  them. Unaddressable ids get `not-found` (D2.4). Under `auto-create` and `strict` binding,
  discovery's literal routes already imply the object existed at deploy (ADR-0030).

## References

restactd#737, #803, #750, #627; restact/restact#30; ADR-0012, ADR-0023
(#583 amendment), ADR-0030, ADR-0043, ADR-0052, ADR-0092, ADR-0093, ADR-0108, ADR-0109,
ADR-0116, ADR-0117, ADR-0130. Code: `host/src/wasm_exec.rs` (`invoke_core`, `compose_invoke_inner`,
`invoke_error_to_ie`, `WasmtimeExecutor::invoke`, `invoke_metered`), `host/src/registry.rs`,
`host/src/http_util.rs`, `host/src/process_exec.rs`, `host/src/mcp_facet.rs`, `host/src/server/dispatch.rs`
(bare-path dispatch), `host/src/discovery.rs`, `examples/js-runner/src/lib.rs`,
`examples/py-runner/src/lib.rs`, `wit/world.wit`.
