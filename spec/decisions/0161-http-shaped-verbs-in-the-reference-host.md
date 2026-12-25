---
status: accepted
amends: [24, 25, 36, 44, 46, 50, 61, 87, 94, 125, 127, 137, 144, 146, 147, 153, 158]
summary: >-
  How the reference host implements HTTP verbs and webhook verification: strict switches, requires
  stamped from the record's shape, per-frame request and response state, an always-atomic HTTP frame
  that composes functions only, a worker pinned to the parent's definition, a parent-side verifier,
  a fenced replay guard on every store, and a webhook account outside the principal namespace.
---
# ADR-0161 — HTTP-shaped verbs and webhook verification in the reference host (restactd#975)

**Status.** Accepted 2026-11-10 by Chris Byrd; the board's open questions are decided as D17, D20, D21, D24 and Channel reach state them. D10 was amended on 2026-11-11 by Chris Byrd: the frame reserves `S0` rather than capturing it. ADR-0165 amended D17's body-cap note and "The cost of a check" on 2026-11-11 (a per-node byte budget). ADR-0170 amended the same D17 note on 2026-11-12: an unverified delivery holds the anonymous shares of the budget and the request slots until its response head, so a full share answers it `429`. D20 was amended on 2026-11-12 to match ADR-0152: a delivery's blob bytes are held against the object's `$owner`, so the webhook account pays no storage. D8, D12, D15 and D24 were amended on 2026-11-12 to state what the code does (the entry kinds, the order of extraction, the facet's result, the OpenAPI operation); no behaviour changed. D2 was amended on 2026-11-13: both switches default on, and the readiness constants and their release checks are removed, as D2 planned. D1 was amended on 2026-11-13 by Chris Byrd: only an explicit `RESTACT_WEBHOOK_VERIFICATION=on` refuses a host with no durable store. D21 was amended the same day by Chris Byrd: no metric reports an owner's fill. D6 was amended on 2026-11-17 by Nathan Byrd's ruling and the merged draft (restact#145): a script verb deployed without `http=true` traps on any `request` or `response` call. D6 was amended again on 2026-11-17 to state the reach of that trap and the refusal on code replacement and rollback (restact/restact#147); no behaviour changed. D11 was amended on 2026-11-17 to state what the code does with an empty file name (restact/restact#149); no behaviour changed. D9 was amended on 2026-12-22 by Chris Byrd: a script frame's `cpu-budget` or `memory-limit` is a limit. D6 was amended on 2026-12-22 by ADR-0214: a trap's `detail` is a fixed sentence, and the message that names the call and the declaration is in `restact_failure.message`, sent only to a caller who may replace the verb's code. D11 and the request interface were amended on 2026-12-20 for a relative `Location` and `request.api-root` (restactd#2237; see the amendment before References). **Feature tokens:** `verb-http-handler`, `webhook-verification`; since the 2026-12-20 amendment also `verb-relative-location` and `request-api-root`. **Driven by:** the HTTP Verbs draft, `draft-byrd-restact-http-verbs-00`; the maintainers' decisions of 2026-11-05 on its security review; Nathan Byrd's ruling of 2026-11-10 that the feature ships before the public release; Chris Byrd's rulings of 2026-11-10 on clearing `verify` from a verb that runs as its owner (D22), on the staged release of the switches (D2) and on the board's open questions; the expert board's review of 2026-11-10.

**Amends:** ADR-0024 and ADR-0025 (the runner frame gains a mode), ADR-0036 (an SDK `http`
feature), ADR-0044 (billing of a verified delivery, and the `runs_as` rule when `verify` is
cleared), ADR-0046 (an HTTP frame is always atomic), ADR-0050 (the replay guard joins the shared
state), ADR-0061 (`set-at-if` is refused in an HTTP frame), ADR-0087 and ADR-0094 (a second caller
of `SecretsBackend::resolve`, behind a cache), ADR-0125 (the replay guard's file is a store
artifact), ADR-0127 (removals are buffered in an HTTP frame), ADR-0137 D8 (an HTTP verb's bridge
result is the status envelope, Channel reach), ADR-0144 (a delivery's in-flight slot keys on the
webhook account), ADR-0147 (two host codes), ADR-0153 (an HTTP verb's facet result; ADR-0153 is
`proposed`, and if it is rejected D15's facet text is rebased), ADR-0158 (its floor applies to an
HTTP frame's deferred events).

**Approvals.** The draft fixes the wire; this ADR decides how this host meets it, and does not
edit the draft. A maintainer approved on 2026-11-10 the `wit/` change set under ADR-0116 (the
`request` and `response` interfaces and the four worlds of D24, which the draft's WIT text,
restact/restact PR #90, names in place of its ten), the names below, replay identities that
survive a restart (D21), webhook verification only over a durable store (D1, D21), and the
sentences the board recommends for PR #90, except its S-2 B rewrite, which D20 replaces. The
x-restact schema members (`httpVerb`, `service.httpVerbs`, two tokens and the four world names, D24) were approved by a maintainer on 2026-11-10, and PR #90, carrying both tokens' sentences, merged on 2026-11-11 before either switch defaulted on (D2).

**Names.** The tokens `verb-http-handler` and `webhook-verification`; the draft's variables
`RESTACT_VERB_HTTP_HANDLERS`, `RESTACT_WEBHOOK_VERIFICATION`, `RESTACT_VERB_HTTP_REQUEST_HEADERS`
and `RESTACT_VERB_HTTP_REDIRECT_ORIGINS`; this host's `RESTACT_WEBHOOK_MAX_BODY_BYTES` (D17),
`RESTACT_WEBHOOK_MAX_REPLAY_IDS` and `RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER` (D21). The draft's
names replace the security review's `RESTACT_HTTP_VERB_*` names.

## Context

The draft lets a verb set its status, four response header fields and its content type, and read
the request header fields it declares. Under a second token, the server checks a signature before the verb runs.

Several of the draft's rules meet the engine as it stands:

- **Each frame commits on its own.** A frame persists its write buffer when it returns `Ok`, so a
  composed action's writes are durable before its caller decides anything. Under `eventual` and
  `conditional`, a foreign `set-at` writes through at the call. The draft wants a status of 400 or
  more to discard the writes of the HTTP frame and of every frame beneath it, at every level.
- **Events go out at the call.** `event.publish` reaches the bus at once. A verb could publish,
  answer 409, and the event would still be out.
- **Hooks see the request thread-local.** `with_request` sets it around `Executor::invoke`
  (`request.rs`), so a lifecycle hook run inside that call through `run_tree` sees it too: harmless
  for `Accept` negotiation, but header fields meant for "the root frame only" can't travel that way.
- **Header snapshots drop bytes.** `collect_request_headers` skips a value that is not UTF-8. The
  draft makes such a value a `400`, never "absent".
- **One status.** Every successful invocation answers `200`; an idempotent replay stores a media
  type and bytes.
- **One caller of the secrets backend.** Egress resolves a secret in the parent, never in a worker,
  on the route handlers' blocking pool. Verification needs a second caller with its own binding
  member (`verifiers`), on a route anyone may call; OpenBao's resolve blocks for up to 15 seconds.
- **Quota and concurrency key on the principal's label.** A verified delivery runs as `anonymous`,
  but the draft bills it to the owner, on an account of its own.
- **Shared state lives in memory on a filesystem host.** The idempotency cache lives in
  `InProcessSharedState`. It evicts the oldest entry past its cap and is gone after a restart. A
  replay guard may not evict, and the draft wants it kept across a restart.

## Decisions

### Switches and advertisement

- **D1 — Two switches, one source.**
  - `RESTACT_VERB_HTTP_HANDLERS` and `RESTACT_WEBHOOK_VERIFICATION` are strict booleans read through
    `parse_switch`. Any other value refuses boot.
  - `AppState.http_verbs: Option<HttpVerbsConfig>` is `Some` exactly when the first switch is on.
  - Its `webhooks: Option<WebhookConfig>` is `Some` exactly when both are on and a secrets mount is
    configured.
  - Verification is offered only over a filesystem or PostgreSQL store (D21). The refusal applies to an
    explicit `RESTACT_WEBHOOK_VERIFICATION=on` with the in-memory store, which refuses boot. At the
    default, a host with a mount and no durable store does not offer verification and logs `warning:
    webhook verification needs a durable store, so it is not offered`, as for the no-mount case.
  - Discovery advertises the two tokens from those fields, as for `secrets-management` and
    `mediated-egress`; every gate below reads them.
  - Webhook verification switched on with no mount is not an error. The token is not advertised, and
    boot logs `warning: RESTACT_WEBHOOK_VERIFICATION is on but no secrets mount is configured, so
    webhook verification is not offered`.
  - **Dependent variables.** `RESTACT_VERB_HTTP_REQUEST_HEADERS`, `_REDIRECT_ORIGINS` and the three
    webhook limits are always parsed, and an invalid value refuses boot whatever the switches say,
    so a typo shows at boot whichever way the switches are set. A valid one with no effect logs
    `warning: <VAR> has no effect while <SWITCH> is off`, as does `RESTACT_WEBHOOK_VERIFICATION=on` with
    HTTP verbs off. The three webhook limits log `… while webhook verification is off` instead: they
    go unread whenever the host does not serve verification, which includes the switch on with no
    secrets mount.
- **D2 — Both switches default on.**
  - Both switches default on, and every variable is documented in `docs/configuration.md`. With a
    switch off, a host behaves as the draft requires of a server without the token:
    - the new parameters are refused as unknown;
    - an import of `request` or `response` is refused at upload, `403 disallowed-import`, as any
      import the host does not grant;
    - a stored HTTP verb answers `501` and is left out of discovery and `/openapi.json`.
  - A token's bridge suite and guide section land with the token, and the draft's recommended
    sentences for it were agreed before its switch defaulted on, so the host never switches on what
    the standard has not agreed to.
  - **Staging removed.** The switches were first built default off behind a readiness constant per
    token and a release-build refusal of an unfinished token. Both tokens are now complete, so the
    constants and that refusal are deleted, and the one static check that remains fails when a Cargo
    profile used for release artifacts sets `debug-assertions`, which would ship the host's
    environment-driven test seams.
- **D3 — The off switch is complete.**
  - With `verb-http-handler` off, a stored HTTP verb answers `501 unsupported-feature` naming the
    token, before it runs, through every entry: the `:verb` route, composition, a hook, a
    subscription delivery or scheduled firing, accessor dispatch and the MCP facet.
  - The refusal is the existing `requires` check in `invoke_core` and the worker, with its detail
    "this server does not advertise the feature '<token>' that this verb requires". It works
    because every record carries its tokens (D4), and it takes the union of the stored tokens and
    those the record's shape implies, so a record written before the stamps is refused too.
    Discovery and `/openapi.json` leave such a verb out, keyed on the same predicate.
  - A verify-gated verb also answers `501` when only webhook verification is off. It never runs unverified.
  - The check runs before the entry gate (D18), so a missing token answers `501`, never `403`.

### Deployment

- **D4 — The record.** `DeploymentRecord` gains `http: Option<HttpDecl>` under `#[serde(default)]`.
  `DeployedVerb` and `VerbInfo` mirror it. PostgreSQL keeps the record in a `jsonb` column, so it
  needs no migration.
  - **Contents.** `HttpDecl` holds the declared request header names (lowercased, in order),
    `http_produces`, the redirect grant and `verify`: the scheme, the reference path and
    `accepted_by`, the subject whose deployment last set or kept `verify`. `verify` enters the
    record with `http`, whether or not the scope fallback (D2) is taken.
  - **Stamped `requires`.** On every write of the record the host derives `requires` from its
    shape: `verb-http-handler` whenever `http` is present, `webhook-verification` whenever
    `http.verify` is. The stamps merge with the deployer's own tokens and can't be removed; a
    redeploy that omits one still stores it.
    - Every write stamps (deploy, profile redeploy, options redeploy, profile write,
      `PUT …:verb/policy`, code replacement and rollback), at the single chokepoint where a record
      is saved, so a new write path can't skip it.
    - A later `HttpDecl` member that restricts who may run the verb gets its own stamped token.
    - The record view and the docs say that the server adds these tokens.
    - So a host that lacks a token, whether an older build, a build with the switch off or another
      node, refuses the verb (D3) instead of running it with part of its declaration ignored.
  - **Replacement.** A code replacement (`PUT …:verb/code`) or a rollback carries `http` over,
    `verify` included. A profile deployment declares `http` again, except on a verify-gated verb.
    There, a deployment that omits `verify` keeps the scheme, the reference and the `http`
    declaration, and only `verify=none` clears them. Dropping `http` draws a warning (D5).
  - **The asymmetry with `runs_as`.** A profile deployment that omits `verify` keeps it, but one
    that omits `runs_as` runs the verb as the caller. A redeploy that omits both keeps the gate and
    runs with `anonymous` authority, which fails closed; D22 refuses the one case that would not.
    The bridge's options redeploy re-sends `http` and its members (Channel reach).
- **D5 — The parameter list follows the tokens.**
  - The list of accepted deploy parameters is computed from the advertised tokens: the core list,
    plus `http`, `request_headers`, `http_produces` and `redirects` under `verb-http-handler`, plus
    `verify` and `verify_secret` under `webhook-verification`.
  - The strict-parameter check already answers `400 invalid-input` naming an unknown parameter, so a
    host without the token refuses `verify` and never deploys an unverified receiver. For a
    parameter of an unadvertised token the detail names it: "unknown deploy parameter 'verify': it
    needs the feature 'webhook-verification', which this server does not advertise". No deploy
    detail says "not supported by this server".
  - **The deploy response.** `warnings` is always present, an array of strings, so a client needs
    no existence check. `http` is the effective declaration after the write (the header names,
    `http_produces`, the redirect grant, and the verify scheme and reference). A profile deployment
    that removes `http` from a verb that had it warns.
- **D6 — Imports and declaration.**
  - **The import check.** The host's interface list gains `request` and `response`. A component
    that imports either without `http=true` is refused `400 invalid-input` naming `http`. While the
    token is off, the import is refused as one the host does not grant.
  - **Script verbs.** A script verb's runner imports both interfaces (D16), so for a script verb only
    the declaration counts. In a script verb deployed without `http=true`, any call of `request` or
    `response`, `method()` included, ends the invocation `500` `trap` at the host boundary (draft
    HTTP Verbs, "Verb code"). The frame's own verb decides: a non-HTTP callee composed from an HTTP
    root traps, an HTTP callee composed from a plain root does not. The trap discards the frame's
    buffered writes. The message names the call and the declaration it needs, for example
    "request.method is available only to a verb deployed with http=true". While the
    `verb-http-handler` token is off, every script verb is in that state.
  - **The reach of the trap (restact/restact#147).** The trap ends the trapping verb's invocation only. A
    caller that composed it receives `trap` from `compose` and may catch it, and keeps its own writes. A
    replacement of a verb's code, or a rollback, that would leave a component importing `request` or
    `response` under a record without `http=true` is refused `400`, as the deploy is.
- **D7 — An HTTP verb composes functions only, in this version.**
  - **At deployment.** `http=true` together with a declared call to a deployed action, or with a
    `*:` pattern, is refused `400 invalid-call-graph`.
  - **At run time.** The engine refuses a compose from an HTTP frame to an action, just as it
    refuses a function's call to one.
  - **The detail,** at deployment and at run time, names what to do instead: "an HTTP verb may call
    only functions in this version; '<callee>' is an action. To start work, write a work item that
    a schedule drains (see the webhook guide), or publish an event for a best-effort subscription".
  - **Why this is enough.** A function can neither write nor publish (C2), so the frames beneath an
    HTTP frame hold no writes. D9's discard of the HTTP frame's own write set then meets the draft's
    "the frame that set it and the frames beneath it".
  - **The cost.** This narrows the draft. See Alternatives and Residual risk.

### Execution

- **D8 — Per-frame state with explicit provenance.**
  - **The frame state.** `HostState` gains `http: Option<HttpFrame>`. It holds the request the frame
    sees and its response state: status, header fields, content type and the first refusal.
  - **The entry.** An `HttpEntry` has one of three kinds. `invoke::route_entry`, called from the `:verb` arm of
    `server/dispatch.rs`, builds a route
    entry from the method, the raw `HeaderMap`, the verified mark and the cost account. Accessor dispatch
    builds an accessor entry and the MCP facet a facet entry; both carry the method and no request header
    fields. The entry passes by value to a new `Executor::invoke_http`. *(Amended 2026-11-12.)*
  - **One path.** `invoke_http` is `invoke_core` plus the entry and the extraction of the outcome,
    on all three executors. The cost account parameterizes the existing tenant quota check and
    debit, never a second quota path.
  - **Who sees the request.** The explicit entry sets the root frame's request for every verb kind,
    in place of reading the thread-local when the call stack is empty. Every other frame, including
    a hook started inside the call, sees the synthetic request: no header fields, and `GET` or
    `POST` by kind, or the data-plane method for a dispatched accessor. An accessor or facet entry is
    itself a root, so its frame sees that synthetic request. *(Amended 2026-11-12.)* The `request.rs`
    thread-local stays only for the collectors that span the tree (the read set, the `produces`
    the root ran).
  - **One content-type channel.** `HttpFrame` holds an HTTP verb's response state.
    `RequestContext`'s content-type override stays the channel native verbs use (ADR-0053); a root
    HTTP frame writes its content type through it when it returns, so the edge reads one place.
  - **The outcome.** `invoke_http` returns an `HttpOutcome { status, headers, content_type, body }`.
    For a verb that is not an HTTP verb, that is `200` and its bytes, so the `:verb` arm needs no
    second lookup.
- **D9 — An HTTP frame is always atomic.**
  - The engine's tests of the global `atomic_invocation` flag become one per-frame predicate: the
    flag, or the frame is an HTTP frame.
  - An HTTP frame buffers its foreign `set-at` writes as ADR-0046 describes, whatever
    `RESTACT_CONSISTENCY` says, and commits them with its bound writes when it returns. `remove`
    and `remove-at` (ADR-0127) are buffered beside them and discarded with them.
  - A status of 400 or more counts as an error return for that commit: nothing persists, no hook
    fires (hooks run only after a commit), and the frame's buffered events are dropped. The verb's
    body is still served.
  - Once a setter has been refused, the frame's outcome is `500 invalid-verb-response`, unless the
    frame traps or exceeds a limit, whose outcome then wins. The detail names the first refused call
    and its rule, for example "response.setHeader('x-foo'): a verb may set only content-disposition,
    cache-control, content-language and location".
  - *(Amended 2026-12-22. Accepted by Christopher Byrd, 2026-12-22.)* A `cpu-budget` or `memory-limit` that a script verb's frame ends with is a limit:
    it wins over a refused setter and is counted as `fuel-exhausted` or `memory` (ADR-0100), with the status,
    code and detail it had. That covers the runner's own limit and one the script passed on, a child's or the
    host's own refusal (an oversized `get-bytes`): the host cannot tell them apart without a runner change,
    the call tree did hit a limit, and the label grants and discloses nothing. The runners refuse a script's
    hand-built tag for either code. The same codes from a compiled or native frame are the verb's own error.
    No other passed-on error wins: a child's `trap` is a returned error to the parent, and still loses to a
    refused setter.
  - *(Amended 2026-11-24, [ADR-0184](0184-filesystem-batch-rolls-back-on-error.md).)* The frame's write set
    lands whole on every store: the filesystem store rolls a batch back on any error it returns, so only a
    crash mid-commit, or a rollback that itself fails, can leave part of it.
  - **Compare-and-swap.** `set-at-if` (ADR-0061) commits at the call, so it can't join a commit
    that a later status may discard. In, or beneath, an HTTP frame it fails with
    `unsupported-consistency`, is never compared and writes nothing. Its detail names the HTTP frame,
    not the consistency level, for example "set-at-if is not available in an HTTP verb's call tree:
    its writes commit together when the root returns". `object-cas` stays advertised. At
    deployment, `http=true` with `requires: object-cas` is refused `400 invalid-input`, naming both.
- **D10 — An HTTP frame's events wait for the commit.**
  - `event.publish` in an HTTP frame appends to a frame buffer. The buffer is published after a
    successful commit, in call order.
  - **The authorization floor.** The frame reserves `S0` when it starts, as ADR-0158 D7 does for a worker.
    Before each buffered event is published, ADR-0158's shared floor predicate drops it,
    with a sequence-0 `gap`, once the topic's floor has reached `S0`. Otherwise an event built
    before a `$policy` or `$owner` change and published after it would reach readers the change
    admitted.
  - The checks on the event (size, name, the publisher stamp, the per-invocation charge) still run at
    the call, so a verb learns of a refused event at once.
  - Under isolation, the worker already returns its events in `WireResponse.events`. The parent
    publishes them only when the re-validated status is below 400, and it reserves `S0` before it
    starts the worker, since the parent's bus is the one that publishes.
- **D11 — Setters and the assembled response.** One pure module holds the response rules. They are
  checked at three points: each setter checks what its own argument decides; `invoke_http` checks
  the assembled response when the frame returns; and the isolation parent checks it again (D13).
  - **The rules:** the status table by kind, accessor name and redirect grant; the allowed header
    fields, their value characters and the 8192-byte total; `Content-Disposition`, parsed and
    rebuilt; the two `Cache-Control` directives; `Content-Language` tags; the `Location` grammar;
    the declared content types.
  - **An empty file name is no name (restact/restact#149).** An empty `filename` or `filename*` is no name and is never
    refused; a non-empty `filename*` wins over `filename`, and a name the server does not send is still checked.
  - **Checks on the whole response:** `204` has no body; `Location` comes only with `201`, `302` or
    `303`; `302` and `303` need a `Location`; `202` never has one.
  - **The `Location` sent.** The server checks the bytes it will send, never the verb's text. It
    serializes the value with the `url` crate (the path, query and fragment for the path form, the
    whole URL for the listed-origin form) and sends that, as it sends a rebuilt disposition.
    - **The check.** The server re-parses that exact serialization, resolves it against the request
      URL, checks the redirect grant against the resulting origin, and sends exactly the value it
      checked. A path-form grant passes only when the resolved origin equals the request's. Behind a
      proxy the host may not know its own scheme and host, so the request URL's origin is the fixed
      placeholder `https://origin.invalid`; a path that leaves one origin leaves every origin.
    - A path-form value whose serialization begins `//` is refused: `/.//evil.example` serializes
      to `//evil.example`, which a client reads as another host. Checking the bytes sent closes the
      class, not only that case. `/.//evil.example/x`, `/..//evil.example`, `/%2e%2e//evil.example`,
      `/%2E//evil.example` and `/\evil.example` are each refused under every grant.
    - A serialization longer than 2048 bytes is refused, like a longer value. The 8192-byte total is
      checked on the fields as the verb set them, as the draft defines it, and again as sent.
    - The isolation parent serializes and checks the worker's value itself and sends its own result.
    - Conformance checks the `Location` the server sent, after serialization: its origin resolved
      against the request URL (RFC 3986 §5) and the absence of a leading `//` or `/\`, never its
      exact bytes.
- **D12 — Request header fields.**
  - **The ceiling.** The draft fixes none of its members; the operator sets it. This host's default
    is the curated list that the 2026-11-05 decisions call for, as the draft's reference-host section
    names it: `accept`, `accept-language`, `content-type`, `x-hub-signature-256`, `x-github-event`,
    `x-github-delivery`, `x-github-hook-id`, `stripe-signature`, `x-slack-signature`,
    `x-slack-request-timestamp`, `x-slack-retry-num`, `webhook-id`, `webhook-timestamp` and
    `webhook-signature`.
    - `RESTACT_VERB_HTTP_REQUEST_HEADERS` adds exact names to the default. Boot is refused when an
      added name is not a field-name token or is on the fixed deny, and the line names the field.
    - No default carries a credential. `user-agent`, the forwarding fields and `referer` stay out.
    - A default name that the fixed deny also holds, because the authentication configuration reads
      identity from it, leaves the effective ceiling. Boot logs one line naming the field and the
      variable that put it on the deny, and starts: `warning: 'webhook-id' leaves the default
      request-header ceiling: RESTACT_TRUSTED_IDENTITY_HEADER names it as a header the server reads
      identity from; a deployment that declares it is refused, and a stored verb that declares it
      answers 501`.
    - An operator can't remove a default name: none carries a credential, and a verb reads only the
      names it declares (Alternatives).
  - **The fixed deny.** It holds the draft's credential fields (`authorization`,
    `proxy-authorization`, `cookie`, `cookie2`) and its informative list of proxy assertion fields;
    every field the host reads identity, roles, groups or scopes from (`RESTACT_OIDC_JWT_HEADER`
    when it names one, each configured `RESTACT_TRUSTED_*_HEADER`), taken from the resolved
    authentication configuration the auth layer reads, so a header authentication reads later joins
    the deny without another edit; and the connection-specific fields. A credential a proxy injects
    under another name stays out of reach unless the operator adds that name to the ceiling.
  - **At deployment.** A declared name outside the ceiling or on the deny is refused
    `400 invalid-input` naming `request_headers` and the refused name as outside the server's
    request-header allowlist; `service.httpVerbs.requestHeaders` lists the ceiling. *(Amended 2026-11-12.)*
  - **Extraction.** On the raw `HeaderMap`, after the record resolves and before the verb runs: a
    declared name outside the ceiling or on the deny gives `501`, its detail naming the field and
    `RESTACT_VERB_HTTP_REQUEST_HEADERS` (except for a denied field); a value with a byte other than
    visible ASCII, space or tab gives `400`; a field on more than one line gives `400` unless it is
    a known list field (`accept`, `accept-language`); each value is trimmed. It runs after the execute check and the
    method/kind check, so a refusal never discloses a declaration. *(Amended 2026-11-12.)*
  - **At boot.** The host logs an info line with the effective ceiling, and a `warning:` line for
    each stored verb whose declared names fall outside it, naming the verb and the missing field,
    since that verb will answer `501`.
  - **Caching.** A function's response carries `Vary: Authorization` and the declared names.
- **D13 — Isolation.**
  - **The pin.** The parent resolves the record and extracts the declared pairs (D12), then ships
    them in `WireRequest.http_entry` with a pin: the SHA-256 of the whole resolved
    `DeploymentRecord`, serialized canonically, `input_schema` and `output_schema` included. Before
    it runs any guest code, the worker computes the same digest over the record it resolves.
    - On a mismatch it runs and commits nothing and answers `503 unavailable` with `Retry-After: 1`
      and the detail "the verb's deployment changed while this request was starting; retry". The
      parent releases any replay or idempotency claim, since the verb never ran. On PostgreSQL this
      is expected only while a deployment is changing.
    - With the pin, a redeploy between the two resolutions can't change what the verb reads, how it
      runs or what it may answer, so the worker does not filter the header pairs a second time.
  - **One verdict.** The worker validates the assembled response against the pinned declaration
    before it commits, so it commits only on the verdict the parent will serve. It returns
    `WireResponse.http { status, headers, content_type }`.
  - **One-way trust.** The verified mark, the cost account and the switch values reach the worker
    by an explicit hand-over in `WireRequest`, never by a re-parse of the environment. The parent
    never takes the cost account or the verified mark from `WireResponse`.
  - **Where integrity lives.** Under isolation, the worker's host code performs the commit, the
    `requires` check, the entry gate (D18) and the off switch. The parent's re-validation guards the
    response edge only.
  - **The parent's check.** The parent never takes the status as given: it runs D11's checks on the
    assembled response against its own record, as the detector of a misbehaving worker. A breach
    found after the worker returned is audited `worker-integrity`, answers
    `500 invalid-verb-response`, and accepts the claim, never releases it, because the worker may
    have committed.
  - **The guard belongs to the parent.** Claim, accept and release run only in the parent. The Fs
    guard file is loaded, compacted and cleaned only when the parent builds its `SharedState`, never
    in `FsStore::open`, so a worker's open of the store leaves it untouched.
  - **Verification.** It runs only in the parent (D17), so the two backends verify identically and
    the webhook key never reaches a worker. A refused setter's detail is the worker's first refusal,
    so it reads the same on both backends.

### The edge and the other entries

- **D14 — Building the HTTP response.**
  - **Caching.** A function answers `Cache-Control: private, no-cache`, with the verb's `no-store`
    or `must-revalidate` added. An action answers `no-store`.
  - **Validators.** An `ETag` is emitted only for status `200`, and `If-None-Match` and `If-Match`
    are evaluated only then. The tag is the SHA-256 of a length-prefixed framing of the content
    type, the content language, the rebuilt disposition and the body.
  - **Hardening.** `harden_verb_output_headers` runs last. When it forces `attachment`, the host
    rebuilds the disposition as `attachment` and keeps the verb's file name.
  - **Asynchronous requests.** `Prefer: respond-async` is ignored.
  - **Idempotent replay.** The stored envelope becomes version 2 (status, the built header fields,
    content type and body), and it opens with a format byte so a later version is told apart
    without guessing. It is stored only below 400; otherwise the claim is released.
  - **A verify-gated route ignores `Idempotency-Key`; the replay guard is its deduplication.** The
    rule keys on the record (`verify` present), not on the outcome of verification, so the host never
    looks up, claims or stores an idempotency entry for such a verb, under any principal. An unsigned
    request reusing a delivery's key gets the `403`, never a stored response.
  - **CORS.** The layer exposes `Content-Disposition` beside `Location`, on every response, never per
    verb.
- **D15 — The other entries.**
  - **Composition.** A composed HTTP verb's outcome reaches its caller through the draft's code
    table, and its header fields are dropped.
  - **Registrations.** A hook, schedule or subscription firing that answers 400 or more is a failed
    firing with the mapped code, recorded as ADR-0146 describes.
  - **Accessors.** Accessor dispatch passes the real method into the synthetic request. It returns
    the verb's status and header fields as the data-plane response, under the accessor subset of the
    status table.
  - **The MCP facet.** It builds an `HttpEntry` of the facet kind, which carries no request header
    fields, so an HTTP verb never sees the MCP request's own. Its result carries `structuredContent`
    `{status, location?, body?}` at every status and `_meta["restact/http-response"]`. A status of 400 or
    more is a tool error that opens with the draft's sentence. A body that is not valid UTF-8 has no `body`
    member and rides base64 in a second content item (image, audio, or an embedded resource at the route's
    URI), as the draft says. *(Amended 2026-11-12.)*
  - **Native verbs.** A native verb is never an HTTP verb; an embedder that needs its own statuses
    or header fields uses a custom route (ADR-0052). `NativeCtx::compose` goes through
    `invoke_core`, so D7's refusal, the entry gate (D18) and this table apply to a native caller as
    to any other.
- **D16 — Script tiers.**
  - **The world.** Both runners move to the superset world, which includes `request` and `response`.
  - **The frame mode.** The host tells a runner it is running an HTTP verb through a new frame mode,
    `0x03`. The frame is private between the host and its own runner, so this needs no WIT change.
  - **Mode `0x03`.** The runner calls the script's `handle(input)` when it defines one and applies
    its return as the response. Otherwise it calls `invoke(input)`, whose return keeps today's
    meaning in both modes.
    - An object return's keys must be a subset of `status`, `headers` and `body`; any other key is
      `500 invalid-verb-response`, for example "handle returned 'statusCode'; its keys are status,
      headers, body", so a misspelt member fails loudly. A return that is not an object is the same
      error ("handle returned a <type>; return {status, headers, body}"), except that `undefined`
      (JS) or `None` (Python) counts as `{}`, so a `handle` that only calls the setters works.
    - `body` follows `invoke`'s return rules. `headers` names match case-insensitively;
      `content-type` goes to `set-content-type` and every other name to `set-header`, so each member
      passes the same rules as a setter call.
    - An absent member leaves earlier setter calls in force. A returned member replaces the value an
      earlier setter call gave, as a later setter call does in the draft; only a refused setter is
      sticky.
  - **Mode `0x01`.** The runner never looks for `handle`, so an existing script with a function of
    that name keeps working. The guides, `restact.d.ts` and `restact.pyi` document `handle` and
    this rule.
  - **The globals.** Both modes expose `request.method()`, `request.header()`, and
    `response.setStatus()`, `setHeader()` and `setContentType()` (Python: `set_status` and so on),
    through the host's rules; in mode `0x01` any call ends the invocation (D6). A script's own top-level `const response` or `let request` shadows the
    global in either mode, as a Python assignment does.

### Webhook verification

- **D17 — Where the steps run.**
  - **Placement.** The draft's nine steps run in the parent, in the `:verb` `POST` arm, before
    `invoke_http`, only for a verify-gated record, in a module that knows neither executor.
  - **Order.** Steps 1 to 4 run before any key work, in the draft's order, so a delivery whose
    header fields are missing, malformed or stale never reaches the secrets backend.
    Scheme fields are read from the raw `HeaderMap`, whatever the ceiling holds; the ceiling only
    governs what the verb may read.
  - **The MAC.** It is computed with `ring::hmac` and checked with `ring::hmac::verify`, on a
    blocking thread behind a semaphore of `max(2, cores / 2)` permits. The outer request timeout
    bounds the wait for a permit. One owner tag (D21) holds at most half of the permits, so a flood
    signed for one owner can't starve every other owner's deliveries.
  - **The key.** Step 5's checks on the reference (the mount, the `verifiers` listing and the
    owner's `read`) are store reads on every delivery, as the draft requires, so revoking the listing
    or the read stops deliveries at once. Only the key's value is cached.
    - **The cache.** The parent keeps resolved keys by reference path, each in a `SecretValue`,
      which moves from `egress.rs` to `secrets.rs` so both callers share the newtype that zeroizes on
      drop. An entry serves for 30 seconds from its resolve; expired entries are dropped on lookup and
      by a sweep once a minute, so the cache holds at most one key per reference a verify-gated verb
      names.
    - **A miss.** The key is resolved through `SecretsBackend::resolve` on the blocking pool, never
      on the reactor; concurrent deliveries for one reference wait on a single resolve. One owner tag
      has at most one resolve in flight, so an owner naming many references can't hold every permit.
      Resolves share a semaphore of 4 permits, which also bounds the blocking threads backend calls
      hold, and the request timeout bounds the wait. A failed or empty resolve is remembered for 5
      seconds, so a backend that is down sees at most one call per reference in that time.
    - **A second resolve for one owner.** A delivery needing a resolve for another reference of an
      owner whose one resolve is in flight gets `503 unavailable` with `Retry-After: 1` at once,
      audited `rate-limited` (the approved PR #90 sentence scopes that reason's "verifies" to the
      key the server holds; none is held). It holds no verb-run permit, so an owner naming many
      references can't fill the slots. It arises only on a cold cache, at most once per reference
      every 30 seconds; Stripe and Slack retry it, a `github` delivery needs a redelivery. Every
      step-5 `503` carries `Retry-After: 1` and one detail, so the header doesn't tell an anonymous
      sender that the reference checks passed.
    - **A mismatch.** When step 6 fails with a key resolved more than 5 seconds earlier and a resolve
      permit is free, the host resolves once more and checks again, so a key rotated on another node
      verifies at once. Without a free permit the delivery is refused as a mismatch, audited
      `rate-limited`. A mismatch with a key resolved in the last 5 seconds is final, audited
      `mismatch`. A flood of forgeries costs the backend at most one call per reference every 5
      seconds.
    - **Invalidation.** A write or delete through the secrets mount drops the entry on the node that
      made it, at once. Another node picks up the change at its next refresh after a mismatch, or
      within 30 seconds.
    - The cache serves every secrets backend, the file backend included, so the two behave alike.
  - **The facet.** It runs the same steps with no header fields, so it gets
    `403 signature-invalid` with the reason `missing-header`.
  - **Audit.** Each refusal writes a `webhook-audit:` line with the route, the scheme and one reason
    from the draft's closed set, never the signature, the key, its length or the content. The lines
    go to the log target `restact.webhook.audit`; those for steps 1 to 4, which anyone can trigger
    for free, are rate-limited per reason, with a counter of lines dropped. A counter
    `restact.webhook.deliveries` carries `scheme`, `outcome` and `reason` labels and no route label,
    so its cardinality stays fixed. `docs/operate/observability.md` documents both.
  - **The body cap.** `RESTACT_WEBHOOK_MAX_BODY_BYTES` (default 12 MiB, and an operator can only
    lower it) is step 1's limit. It bounds the content a MAC covers and the verb's input, not
    memory: the handler receives the body already buffered under the router-wide 12 MiB limit, which
    is bounded as on every `/v1` route (one `RESTACT_MAX_INFLIGHT` permit per request, the byte budget
    of ADR-0165, and the body deadline, which cuts a slow body with `408` and returns the permit).
- **D18 — The entry gate.** `invoke_core` refuses a verify-gated record, with `403 forbidden` and
  the draft's detail, in every frame except the root of an `invoke_http` call whose entry carries
  the verified mark. Only the parent sets the mark, after step 8; the worker receives it in
  `WireRequest`.
  - A verify-gated verb reached through a named compose, a `*:` pattern, accessor dispatch, a hook,
    a schedule, a subscription or the MCP facet (`signature-invalid`, D17) answers `403` and takes
    no claim.
  - The mark is consumed at the root, and no frame beneath it sees it, so a verified delivery can't
    lend its verification to a verify-gated verb it composes.
  - A rollback keeps `verify`, as a code replacement does (D4). The gate runs after `requires` (D3).
- **D19 — Who a delivery runs as.** A verified delivery runs as the anonymous principal, as decided
  on 2026-11-05, even when the request also carries a credential. That credential is still
  authenticated (an invalid one is still `401`), and step 3's `execute` check uses it. The verb's
  authority never exceeds `anonymous`, or the owner's under `runs_as=owner`.
  - A verified delivery carries no delegation actor, no sub-token scope and no `Idempotency-Key`.
    All three are dropped at the swap to the anonymous principal, before idempotency handling, so
    `caller.actor()` and `caller.invoker()` answer none and the credential serves only step 3.
- **D20 — The webhook account.**
  - **The key.** It is `"\u{1}webhook\u{1}"` followed by the owner's subject. No principal's label
    can produce it, since every identity path refuses a control character in a subject. A PostgreSQL
    `text` column holds U+0001, where it could not hold NUL.
  - **A typed account.** In code the account is a `CostAccount`, either a principal's label or the
    webhook account of an owner, and it becomes the U+0001 string only at the quota-key and storage
    boundary. A sentinel string passed beside principal labels would invite a later path, such as a
    log line, a registrant field or an idempotency key, to treat it as a principal.
  - **Billing.** The cost account travels in `HttpEntry` and `WireHttpEntry.cost_account` (reached as
    `WireRequest.http_entry`), and the tree's quota checks and debits use it in place of the
    principal's label (D8). It pays for fuel
    and calls; egress calls, bytes and wall time; the guest-log bucket; and the in-flight slot.
    - Storage stays with the object's `$owner`: the object count (ADR-0129) and the blob bytes held
      (ADR-0152). A receiver that runs as the caller creates objects and bytes counted against
      `anonymous`. Receivers that store data should run as their owner, and D22 warns when one
      does not.
    - A `429` for a delivery names "the owner's webhook account", so the owner knows which tally to
      look at.
  - **Reactions.** What a delivery's writes or events fire bills its registrant (ADR-0039,
    ADR-0045), so hooks the owner registered bill the owner's own account. The draft's promise that
    deliveries "cannot exhaust" the owner's quota covers the delivery's own call tree, as an
    approved PR #90 sentence says; a schedule paces costly work (Consequences).
  - **Limits.** The account has a principal's caps (`RESTACT_QUOTA_FUEL`, `RESTACT_QUOTA_CALLS`),
    the draft's reference default. The draft requires every webhook account to be bounded, so a
    calls or fuel cap the operator leaves unset takes the account's own default, over a window of
    `RESTACT_QUOTA_WINDOW_SECS` or else 86400 seconds (a lifetime cap would leave an account third
    parties spend refusing deliveries until a restart):
    - **Calls:** 65536, the per-owner replay cap's default (D21), so a `github` receiver meets the guard's
      cap first and a timestamped scheme gets about 2,700 deliveries an hour all day. The
      configuration guide's example of 10000 a day would refuse a busy GitHub organisation (364 to
      545 public events an hour before CI events), and GitHub never retries.
    - **Fuel:** 13107200000000, 65536 times a default verb's 200,000,000, so calls bind first. The
      guide's 1000000000 would admit a 5 KB Python receiver, which parses its source on every call
      (about 14,000,000 units), fewer than a hundred times a day.
    - The tallies are kept with no principal quota on, on every store (PostgreSQL takes the window
      per account), and boot logs the caps. Raising them means setting `RESTACT_QUOTA_*`, which caps
      principals too. These limits bound calls, fuel and windowed egress only. Storage takes no
      default, since it is not windowed (ADR-0057); see Residual risk.
  - **Concurrency.** A verified delivery takes its in-flight slot under the account's key, at the
    per-principal cap (ADR-0144). A flood to one owner then neither shares nor starves the anonymous
    bucket.
- **D21 — The replay guard.**
  - **The interface.** `SharedState` gains `webhook_claim(id, owner, retention)` (answering
    `Claimed` with a holder token, `Accepted`, `InFlight` or `Full`), and `webhook_accept` and
    `webhook_release`, each taking the identity and the holder token.
    - `owner` is a tag of the verb owner's webhook account (D20): the first 16 bytes of the SHA-256
      of the account's key, the same on every store.
    - `retention` is either a time, for a timestamped scheme, or a duration that the store adds to
      its own clock, for `github`.
    - The holder token is 128 random bits. Accept and release act only for the holder, so a node
      never accepts or releases a claim it no longer holds (PostgreSQL, below).
  - **The identity.** It is the SHA-256 of the route, the reference path and the computed MAC,
    separated by NUL. The route is the verb's route as its stored record defines it, never the text
    of the request target, so a percent-encoded spelling of the route is answered as a replay.
  - **The claim's fate.** The claim must outlive the request whenever the verb may still commit,
    or a resend during the run would run the delivery twice.
    - The guard that holds the claim moves into the blocking closure, beside the in-flight slot and
      the wasm permit, as the idempotency claim does (#1306). A request future dropped before the
      closure starts releases the claim. Once the closure starts, only the outcome of the execution
      decides it, so a client that disconnects mid-run changes nothing.
    - **Accept** on a commit that returned `Ok`, or on a decodable worker response that reports a
      commit.
    - **Release** only on an error return, a status of 400 or more, a refusal before the verb ran,
      the pin refusal (D13), or a `Command::spawn` error.
    - **An unknown outcome is accepted**, and the audit line records `outcome=unknown`. That covers
      a worker killed at the deadline with no decodable response, killed by a signal, exiting with
      unreadable or over-limit stdout, lost to a wait error, or a store fault at its commit. Such a worker may have committed
      before it died, and on Fs a kill can leave a partial commit. A fault that landed nothing is included on purpose: the host doesn't classify store errors further and fails closed. *(Amended 2026-11-24, [ADR-0184](0184-filesystem-batch-rolls-back-on-error.md).)* A batch the filesystem store rolled back whole is a known failure, so it is not in this list and the claim is released; a failed rollback is, and stays unknown.
    - An `Idempotency-Key` claim follows the same rules, on every store and under both backends.
  - **Retention.** Under a timestamped scheme, an identity is kept until the signed timestamp plus
    360 seconds: the draft's 300, plus a 60-second margin for clock skew. Under `github` it is kept
    for 72 hours from acceptance. Every store uses these rules.
  - **Clocks.** Step 4 judges a timestamp by the node's own clock, as the draft requires. What ages
    an identity reads the store's clock: on Mem and Fs the node's wall clock; on PostgreSQL the
    database's `now()` for the claim time, `lapse_at` and the lapse test, the 72 hours of `github`
    and the prune, as quota windows do (the guard's prune does not take the leader's cutoff). The
    margin covers a node that lags the database by up to 60 seconds; nodes need NTP, and the docs
    say so.
  - **Capacity.** Two caps. Reaching either answers `Full` (`503`, reason `guard-full`).
    - `RESTACT_WEBHOOK_MAX_REPLAY_IDS` (default 262144) caps the identities kept on the host.
    - `RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER` caps one owner's. Its default is a quarter of the
      host cap, at least 1 (65536 at the defaults). `0` or `off` disables it. A value above the host
      cap, or any other value that is not a whole number, refuses boot.
    - A full owner's routes are refused and no one else's are (Alternatives).
    - Both caps count the pending and accepted identities that have not expired. An identity
      already present answers `Accepted` or `InFlight` before either cap is tested, so a replay of
      an accepted delivery still gets its `200` when the guard is full.
    - A `guard-full` audit line adds `scope=owner` or `scope=host`, and the `503`'s detail names the
      scope and its variable: "the replay guard for this route's owner is full; the server operator
      can raise RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER", or "this server's replay guard is full;
      the server operator can raise RESTACT_WEBHOOK_MAX_REPLAY_IDS". Only a passing MAC reaches it,
      so it tells nothing to someone who can't sign.
    - An unexpired identity is never evicted.
    - **What the defaults allow.** For `github`, 65536 identities over 72 hours is about 910
      deliveries an hour (15 a minute) per owner. A busy organisation sees about 545 an hour, and
      one account can raise about 80 events a minute on a public repository. A full owner cap
      refuses all of that owner's verify-gated routes for up to 72 hours, and GitHub never retries
      such a refusal. So a `github` receiver for a public repository runs under an owner principal
      of its own, and the configuration rows and the webhook guide say so.
    - An audit warning naming the owner fires once each time it crosses 80% of its cap. No metric
      reports an owner's fill, since a per-owner label would have no bound. The webhook guide tells receivers to answer `2xx` for events they ignore; a
      released `github` delivery has no timestamp, so anyone holding its bytes can replay it until
      the secret rotates.
  - **Lapse.**
    - **Mem and Fs.** A pending claim never lapses. It ends only with the execution's outcome, and a
      restart clears it; the data-directory lock (ADR-0125) means no other process can hold one.
    - **PostgreSQL.** Each claim row carries the holder token and a `lapse_at` (`timestamptz`) in
      database time. Every node's lapse test is `now() > lapse_at`, never a lapse computed from its
      own configuration, so nodes with different timeouts agree on when a claim has lapsed.
      - At claim, `lapse_at` is `now()` plus the lease. When execution starts, the holder stamps it
        again with `UPDATE … SET lapse_at = now() + lease WHERE id AND token AND state = 'pending'`.
      - If that updates no row, the claim was lost to a lapse: the verb does not run, and the
        delivery answers as `webhook_claim` would now answer for that identity (`InFlight` → `409`;
        `Accepted` → the `200` replay).
        *(Amended 2026-12-21, [ADR-0050](0050-postgres-active-active-backend.md): a row that is gone, or a
        database that does not answer, is instead `503` `unavailable`, and the claim is released.)*
      - An accept or release that updates no row writes a `claim-lost` audit line.
      - **The lease** is E + 30 seconds, where E = max(`RESTACT_MAX_VERB_WALL_MS` +
        `RESTACT_PG_OP_TIMEOUT_MS`, `RESTACT_WORKER_TIMEOUT_MS`). E bounds the time from execution
        start to the accept at the commit: 65 seconds at the defaults, so the lease is 95 seconds.
        The 30 seconds cover scheduling delay and a stamp round trip of normal length; a stalled
        node is Residual risk.
  - **One behaviour on every store.** One table of cap semantics (host cap, owner cap, full,
    retention) runs against Mem, Fs and PostgreSQL on an injected clock, so the stores can't drift.
    Mem is memory only, so verification is refused on it at boot (D1).
  - **Fs.** Accepted identities go to one append-only file of fixed-size records,
    `webhook-replay.log` at the store root. Each record holds the identity, the owner tag, the
    retain-until time and a state byte.
    - `webhook_accept` runs on the blocking pool, appends under the guard's mutex and calls `fdatasync`
      before the response is sent.
    - Compacted at boot and at twice its live size, through a temporary file renamed over it. Only
      the parent loads, compacts and cleans it (D13). Pending claims stay in memory.
  - **A store artifact.** The file joins `STORE_ARTIFACTS` as a plain file, so `checkpoint_plan`
    takes it with the index files. A checkpoint copies it before `state/`; an identity is appended
    only after its delivery commits, so an identity in a snapshot always has its writes there too.
    The reverse can happen: a delivery committing during the copy may reach `state/` without its
    identity and run once more after a restore, as after a crash. A restore replaces the file.
    - An admin reset leaves the guard alone, on Fs and PostgreSQL: the secret values and the senders
      survive a reset, so a route redeployed with the same secret would otherwise accept old
      deliveries again. `wipe_all` skips the file as it skips the format stamp.
  - **PostgreSQL.** A new table modelled on `idempotency`, with the owner tag, the holder token and
    `lapse_at` in each row, and indexes on `(owner, retain_until)` and on `retain_until`. Its
    migration takes the next free number when it is written, checked again against `main` when it
    merges, since the migration runner applies a late lower number without complaint.
    - Claims use `INSERT … ON CONFLICT` with the `lapse_at` test folded in, expired rows go in the
      existing prune job, and every call runs in blocking context.
    - The caps test counts refreshed at most every 10 seconds, plus this node's claims since, so
      other nodes' claims can carry an owner or the host past a cap between refreshes. Mem and Fs
      count exactly.
- **D22 — Deploying `verify`.**
  - **When the invariants are checked.** On every write of the record, `PUT …:verb/policy` included.
  - **The `verifiers` member.** It is parsed as `connectors` is and, like it, taken only from the
    value the reference itself stores, never from an inherited value or a declared default
    (ADR-0094 D4.1). A malformed member lists nothing, and so does one the reference does not store.
    *(Amended 2026-12-24, accepted by Christopher Byrd.)*
  - **The secret checks.** They run in the draft's order: `secret-not-mount`, `secret-denied`,
    `secret-not-bound`, `secret-too-short`. Because `read` comes before the binding, a deployer who
    may not read a reference learns nothing about its `verifiers` member or whether it exists.
    - At deployment, once `read` has passed, `secret-not-bound` says which case it is: a malformed
      `verifiers` member, said as egress says it for `connectors`, or one that parsed without this
      route, with the exact entry expected, `{"route":"…","owner":"…"}`. A delivery's `503` stays
      the same in every case, since its sender can't act on the difference.
    - `secret-too-short` says "the secret is shorter than the 16 bytes webhook verification needs;
      generate a longer one at the sender (GitHub accepts any length; `openssl rand -hex 32` gives
      64 characters) and write it to the reference again". It never prints the length.
  - **Owner only.** Only the owner sets, keeps or clears `verify`. Anyone else gets `403`.
  - **Clearing the gate of a verb that runs as its owner.** A deployment that sets `verify=none` on
    a verify-gated verb whose record runs as its owner is refused `400 invalid-input` unless the same
    deployment states `runs_as`. The detail is: "verify=none removes the signature check from a verb
    that runs as its owner, so anyone could run it as the owner; add runs_as=owner to confirm that,
    or runs_as=caller to run it as each caller".
    - A profile deployment that omits `runs_as` runs the verb as the caller, so clearing `verify` that
      way would silently strip the owner's authority, and keeping `runs_as=owner` would leave a route
      with the owner's authority and no signature check. The refusal makes the deployer say which.
      The draft asks only for a warning, so this host is stricter; a deployment that states
      `runs_as` deploys here as on any other server.
  - **Warnings.** The deploy response's `warnings` (D5) carries one for each of:
    - a secret that verifies more than one route;
    - `verify=none` with `runs_as=owner` on a verb whose `execute` admits the anonymous principal;
    - `verify` set on a verb that runs as the caller and imports `object`: "this receiver's writes
      count against the shared anonymous storage" (D20).
  - **`llm`.** A verify-gated verb can't hold `llm` in this version.
    - Deploying `llm=allow` with `verify` set, or setting `verify` on a verb that holds `llm`, is
      refused `400 invalid-input`. The refusal keys on the effective grant after the write, so the
      order of the two deployments makes no difference. The detail is "a verify-gated verb cannot
      be granted llm in this version; write a work item and drain it from a schedule (see the
      webhook guide)", and it names `llm=deny` as the way to deploy.
    - Senders re-sign their retries, so each retry would be a new identity that pays for the model
      again; under isolation a completion is refused, so every delivery would fail and be retried.
      The owner-scheduled drain gives the same capability at the owner's own rate and budget.
    - The `llm` parameter stays strict (`allow` or `deny`, else `400 invalid-input` naming `llm`).
      Lifting the refusal later needs a maintainer and a note against ADR-0095.

### Codes and discovery

- **D23 — Two host codes.** `CODES` gains `invalid-verb-response` (500) and `signature-invalid`
  (403), neither of which a guest can raise; ADR-0147's gate turns a verb's attempt to raise either
  into `422 invalid-input`. `problem()` adds no `WWW-Authenticate` to `signature-invalid`.
- **D24 — Discovery and OpenAPI.**
  - **`service.httpVerbs`.** It comes from `HttpVerbsConfig`. `requestHeaders` is the ceiling,
    lowercased and sorted, never a name on the deny. `webhookSchemes` appears only under
    `webhook-verification`.
  - **A descriptor's `httpVerb`.** It comes from the record, and its `verify` names the scheme,
    never the reference.
  - **World names.** `wit/` gains four worlds, each adding `request` and `response` to a base
    world: `plugin-http-handler`, `plugin-object-http-handler`,
    `plugin-object-compose-event-http-handler` and the superset the host binds,
    `plugin-object-compose-event-llm-http-handler`. A verb declaring `http`, script or component,
    reports the one that extends its base world if there is one, else the base world (a script verb
    with no grants reports `plugin-identity`); `interfaces` lists `request` and `response` for every
    HTTP verb. An author needing another combination builds against the smallest of the four that
    includes it; the component imports only what it uses, so its descriptor stays exact.
  - **OpenAPI.** Each operation lists the statuses its kind and grant admit, narrowed by an accessor's
    name as `response::check_status` does (`201` for `:create` only, `204` for the writers only), and the
    declared fields as header parameters, except `Accept`, `Content-Type` and `Authorization`, which
    OpenAPI 3.1 ignores. `302` and `303` carry a `Location` response header. *(Amended 2026-11-12.)*

## Alternatives considered

- **Buffer the whole subtree instead of D7,** committing when the HTTP frame returns. That lifts
  D7's restriction, but a child's reads would have to see the parent's unflushed writes, the lock
  set would grow to the tree's write set, and both executors' commit paths would be reworked: more
  than the rest of this ADR. The restriction can be lifted later with no change on the wire.
- **Carry headers in the request thread-local.** One line of plumbing, but hooks in the same call
  would see the root's fields, which the draft's "derive what a frame sees from the frame" rules out.
- **Trust the worker's status.** That would be simpler, but the worker runs untrusted code, and the
  parent already re-checks a worker's events and reply size.
- **Resolve the key on every delivery.** A key would then sit in memory only for one check, and
  nothing would need invalidating. But anyone who writes a header of the right form could make each
  request a backend call, a blocking one of up to 15 seconds on OpenBao, on a route anyone may call.
- **Limit resolves per route instead of caching.** A limiter bounds backend load too, but every
  verified delivery still costs a backend call, and a flood of forgeries delays or refuses valid
  ones. With the cache, a flood of any size costs one call per reference every 5 seconds.
- **Queue a second resolve for one owner** under the request timeout (D17). It serves a delivery
  a short wait would save, but each waiter holds a request permit through another reference's
  backend call, so an owner naming many references fills the request slots.
- **Wait for a resolve permit after a mismatch.** That spares a delivery signed with a just-rotated
  key, but each forged delivery would hold its in-flight slot through a backend call.
- **An unbounded account on a host with no quota,** with the draft relaxed to match. One rule and
  no default, but a host at its defaults would let third parties spend without limit.
- **The guide's example quota as the default** (1000000000 fuel, 10000 calls a day). Familiar, but
  it refuses a busy GitHub organisation and starves a script receiver (D20).
- **A lease of max(the wall limit, the worker kill timeout) plus a commit margin** (D21). The margin
  must cover `RESTACT_PG_OP_TIMEOUT_MS`, and changing that timeout would quietly shrink it.
- **One host-wide replay cap.** Simpler and exact on every store, but one owner signing its own
  deliveries fills it, and every route on the host answers `503` until the identities expire.
- **Exact owner counts on PostgreSQL,** through a counter row updated in the claim's transaction.
  That removes the overshoot, but adds a second table and a decrement on every release, lapse and
  prune; a few seconds' overshoot doesn't defeat a cap that exists so one owner can't fill the guard.
- **A configurable `github` retention.** A longer one spaces out a captured delivery's replays but
  never ends them, and costs cap space; deduplicating on signed content ends them.
- **A restore that keeps the live guard.** It closes a same-directory restore's window, but adds an
  exception to install and rollback, and does nothing for a new machine or a PostgreSQL backup.
- **Send the verb's own `Location` text.** That keeps what the verb wrote, but a parser other than
  WHATWG's may then read a target other than the one the check accepted.
- **An empty default ceiling.** That is the strictest default, and the draft allows it. But the
  2026-11-05 decisions call for a curated default, and with an empty one every receiver that
  dispatches on `X-GitHub-Event` would need its operator to change the host's configuration first.
- **Refuse boot when an identity header equals a default ceiling name.** Literal to the draft, but it
  stops a host over a list its operator never wrote; dropping the name keeps the field out of reach.
- **A way to remove default ceiling names in this version.** No default carries a credential, so
  removal buys an operator little now. It needs its own variable, and it can be added later.
- **Test the webhook cap before buffering.** It would bound memory too, but streaming one route's
  body would change the router for every route.
- **A Cargo feature for the switches.** It would let a build offer a token the default build
  leaves out, but every script that builds the host would have to pass it.
- **Bill a delivery to the owner's own account,** as `runs_as=owner` bills the caller. The 2026-11-05
  decisions rejected this: a sender could exhaust the quota the owner's own requests draw on.
- **Stamp `requires` only on deploy, replacement and rollback.** Fewer paths, but a policy write or
  options redeploy would save a record without its tokens and run it with part of it ignored.
- **Pin only the code and the `HttpDecl`.** A smaller digest, but a redeploy changing `runs_as`, the
  grants or `requires` would still run under the parent's verdict.
- **A lapse each node computes from its own configuration.** No extra column, but nodes with
  different timeouts disagree, and on Mem and Fs a lapse could free an identity whose verb commits.
- **Answer a lost fence with `503`.** That is simple, but the identity's real state is known, and a
  sender gets a truthful `409` or the `200` replay instead of a retry.
- **Bill a delivery's blob bytes to the webhook account.** That keeps a sender's writes off the
  owner's storage, but ADR-0152 holds bytes against the object's `$owner` with no per-writer meter,
  so the account would need a meter of its own that a delete never credits.
- **Bill an owner's hooks fired by a delivery to the webhook account.** That keeps every cost a
  sender causes on the draft's account, but it contradicts the core's registrant billing; the
  draft's promise is scoped to the delivery's own tree instead (D20).
- **Admit `llm=allow` on a verify-gated verb under a webhook sub-ceiling.** Each re-signed retry
  pays for the model again, and under isolation every completion is refused, so each delivery fails.
- **Refuse `set-at-if` only in the HTTP frame itself.** Under D7 no frame beneath it can write, so
  the two read the same today, but only "in, or beneath" stays true if D7 is lifted.
- **Treat a non-object return from `handle` as `invoke`'s would be.** That is lenient, but a wrong
  shape then answers `200` with the return as its body, and the mistake goes unseen.
- **Make a returned member that differs from a setter call a refusal.** The draft lets a later
  setter call replace an earlier one, and a returned member is a later call.
- **Teach a subscriber that deduplicates, or a hook that drains the work.** Subscriptions drop
  firings inside their min-gap, and a hook runs inside the receiver's request; a schedule has neither.
- **Ten `-http-handler` worlds,** one per world. Every combination is named, but the set doubles
  with each later gated interface (D24).
- **A bridge result that unwraps a `200` object body, with no `outputSchema`.** The shape would
  depend on the status, so a verb's `200` body could pass for the bridge's redirect or `404` result.
- **Check the parsed `Location` and compare exact bytes in conformance.** A parsed value can differ
  from the bytes sent, as `/.//evil.example` does, and byte equality would make one URL library's
  output the standard.

## Consequences

- **Composition and the receiver pattern.** An HTTP verb can't compose an action in this version,
  can't use `set-at-if` and, when verify-gated, can't hold `llm`. The webhook guide teaches one
  pattern for a receiver that must start other work:
  - answer every delivery `2xx` unless a retry is wanted, never `3xx`, and run no model call or
    other slow work in the receiver or in a hook on a path it writes;
  - write a work item keyed by a signed identifier, never an unsigned header, and answer `202`
    within the sender's timeout;
  - an owner-registered schedule, never a hook, drains a fixed batch per tick through `obj.query`
    and claims each item with `set-at-if` (it needs `object-cas`, which `atomic-invocation`
    withdraws).
  - What remains: a re-signed retry is a new identity, a crash repeats work once, a GitHub
    Redeliver within 72 hours gets the `200` replay, and an event published for a subscription
    (D10) is best-effort, dropped inside its min-gap; no pattern relies on a subscriber to dedupe.
- **Consistency.** Under `eventual` or `conditional`, an HTTP verb's foreign writes commit when the
  frame returns, not at the call, and they take ADR-0046's sorted locks.
- **Filesystem hosts.** They gain their first durable piece of shared state, at the cost of one
  `fdatasync` per accepted delivery, and one more store artifact for checkpoints and restores.
- **Secrets.** `SecretsBackend::resolve` has two callers, both only in the parent and both holding
  the value in `SecretValue`. A verification key stays in memory up to 30 seconds after its
  resolve, and up to a minute more until the sweep drops it.
- **Clocks.** Nodes over PostgreSQL need their clocks within 60 seconds of the database's.
- **Worlds.** Four `-http-handler` worlds join the package; other combinations report their base
  world, so a client keying on the world name alone misses the capability (`interfaces` has it).
  A world can be added after the first public release but never removed. The direction after the
  release is for discovery to describe a verb's imports as a set, not a world name.
- **Runners and the SDK.** They move to the new superset world. A runner is pinned to the host build
  that bakes its hash, so an older host never meets a newer runner in a release.

## Channel reach

- **HTTP API.** Statuses, the four response header fields, request header access, signed deliveries
  and `Restact-Webhook-Replay`, as the draft sets them. The deploy refusal for `verify=none` without
  `runs_as` is a `400` on the deploy routes.
- **The host's MCP facet (`/mcp`).** D15: an HTTP verb's response becomes the tool result, with
  `_meta["restact/http-response"]`. A verify-gated verb gets `403 signature-invalid`.
- **The `restact mcp` bridge.** It reads `httpVerb` from discovery.
  - **Whose error it is.** It opens a tool error with the facet's sentence only when `httpVerb` is
    present, the status is one of that kind's statuses at 400 or more, and the content type is in
    `httpVerb.produces`. Anything else keeps "HTTP NNN", since it may come from the server or a
    proxy and not from the verb.
  - **The result shape** (amends ADR-0137 D8 for HTTP verbs; a plain verb keeps D8's shape). Every
    HTTP verb's tool declares the `outputSchema` `{status: integer, location?: string, body?: S}`,
    `S` being the verb's declared output schema or any value, and `structuredContent` is always that
    envelope. `status` is the status received, never read from the body, so a verb's `200` body
    can't pass for one the host answered; `body` is the parsed JSON or the text of a text body (a
    binary body stays in its content block). The content text leads with "the verb answered NNN"
    and any `Location`, marked "(cross-origin; not followed)" when it is, so a client passing only
    one of the two to the model sees both. A `204`, or a bodiless `201` or `202`, is `{status: N}`,
    a success; a verb-set status of 400 or more is a tool error with the same envelope, and D8's
    object rule holds for `body`. The cost: an agent reads an HTTP verb's result at
    `structuredContent.body`, as the tool's schema and description say.
    - The facet follows the draft: until PR #90 changes its shape, a facet result below 400 other
      than `200` carries its status and `Location` only in `_meta`, which current clients don't
      pass to the model; the cheat-sheets point agents at the bridge or at `get_object`.
  - **Deploying.** `runs_as` takes `owner` or `caller`, behind `allow_verb_admin`, and `llm` stays
    `deny` only. `verify=none` and `runs_as` on a verify-gated verb need `allow_verb_admin`. The
    `deploy_verb` description names the D22 rule ("clearing verify on a verb that runs as its owner
    also needs runs_as"), and the tool passes that refusal through as any other `400`.
  - The host's `warnings` are merged into the bridge's own, as text and in
    `structuredContent.warnings`. An options redeploy carries `http`, `request_headers`,
    `http_produces` and `redirects` over from `httpVerb`; an explicit argument overrides, and
    `http=false` is the only way to drop the declaration.
  - A verify-gated verb is not offered as a tool; its deploy returns `reachable: "signed deliveries
    only"` and no `invoke_verb` recipe. A tool whose declared header names fall outside the host's
    ceiling is left out, or annotated "always 501 on this host".
- **The `restact` CLI.** `restact deploy` gains `--http`, `--request-header`, `--http-produces` and
  `--redirects`, and `--runs-as caller`, with `--verify` and `--verify-secret` under the webhook
  token. Each flag is refused locally, naming the feature, when discovery lacks its token, and a
  human-mode deploy prints the host's `warnings` to stderr. `restact call` exits 0 on a `201`,
  `302` or `303` with a `Location`, which it prints to stderr (`--json` includes it), and takes a
  repeatable `--header`, refused locally with the declared list when discovery lists the verb. It
  decides whose error it is by the bridge's test, and counts a `302` or `303` as success only from
  an HTTP verb whose kind and redirect grant admit it, as the HTTP Verbs draft's Status table does.
- **`plugins/` skills.** The deploy cheat-sheets, the script contract and the authoring guide gain
  an HTTP section, and a cheat-sheet covers `verifiers`. The `deploy_verb` description lists the
  new parameters. The deploy cheat-sheets name the `runs_as` rule for `verify=none`. The webhook
  guide carries a signing recipe per scheme, the receiver pattern (Consequences), what a sender sees
  on a resend (`409` during a run, the `200` replay after a commit, a new run after a release),
  revoking through `verifiers` or `read` before rotating, and rotation per sender.
- **Downstream.** An embedder that moves past the changes that switch the two tokens on gets
  both tokens on by default, and verify-gated routes reachable by anonymous callers on any host
  with a secrets mount, which egress already implies. It also gets a new PostgreSQL migration, the
  CORS exposure of `Content-Disposition` (D14), new runner hashes, and the derived `requires`
  tokens, which appear in stored records and in `requiresFeatures`. The embedding Rust surface
  is untouched.
- **Host-side only.** The key cache, the owner cap, the clock rules, the store artifact
  change nothing a client sends. A client sees them only as the `503` and boot
  behaviour described above.

## Residual risk

- **The crash window and restores.** A crash between a delivery's commit and the `fdatasync` of its
  identity lets it run once more after the restart. Restoring an older checkpoint, or a PostgreSQL
  backup, forgets identities accepted after it was taken, and each such delivery can run once more
  while its retention lasts. The draft's "anti-replay, not deduplication" note already tells a verb
  to deduplicate on the event's own identifier, which covers both.
  A live checkpoint can miss an identity whose delivery committed during the copy, so a restore runs it once more.
- **`github` has no timestamp.** Its identities are kept for 72 hours. After that, a captured
  delivery is accepted once more, and again every 72 hours, for as long as the secret is unchanged.
  - GitHub's delivery identifier travels in `X-GitHub-Delivery`, which is not signed, so a verb
    can't deduplicate on it. It deduplicates on signed content, such as the identifiers in the
    payload.
  - GitHub keeps that identifier and the signed content the same when it redelivers, so a
    redelivery produces the same MAC and the guard answers it as a replay, unless the first
    delivery was released. The draft says otherwise today; the sentences approved for PR #90
    correct it.
  - A delivery whose outcome was unknown is accepted (D21). A GitHub Redeliver of it within 72 hours
    gets the `200` replay without running, even if the first run never committed. A sender that
    re-signs its retries, as the timestamped schemes do, presents a new identity, and that retry
    runs.
  - Where a sender offers a timestamped scheme, prefer it. The webhook guide says so.
- **Shared secrets.** Routes that share a secret each accept, once, a delivery captured at another.
  Deployment warns (D22).
- **Owners together.** Four owners, each at its cap, fill the host's cap. An operator who hosts many
  untrusted owners lowers the owner cap or raises the host's.
- **Clock skew.** A node whose clock lags by more than 60 seconds can accept a timestamped delivery
  whose identity has already been pruned, so the delivery can run again at that node.
- **Leases on PostgreSQL.** A node that dies between its commit and its accept, or whose accept fails, leaves a pending
  claim that lapses, so the delivery can run once more. A node that stalls past its lease, such as
  a suspended VM or a store call beyond its timeout, can commit after another node has run the same
  identity. A follow-up issue joins the accept to the commit's transaction, fenced on the holder
  token, so a lost claim aborts the commit.
- **Isolation.** Process isolation is not a privilege boundary: a worker runs as the server's user
  on the same store, so a sandbox escape can read the server user's 0600 files (and, on PostgreSQL, the
  database URL), commit any writes, and still be answered 500. The parent and every worker are
  non-dumpable under process isolation, so an escape reads neither the parent's environment nor its
  memory (ADR-0178). Verifying in the parent gives both backends one behaviour
  and keeps the key out of the worker, but contains no escape (ADR-0119's threat bound). A follow-up
  narrows what a worker holds: no `RESTACT_SECRETS_TOKEN_FILE` (the mount pattern comes in
  `WireRequest`), a review of the compile-cache key it hands the
  worker, and uid, landlock or seccomp separation weighed.
- **Reactions.** An owner's own hook, schedule or subscription on what a receiver writes or
  publishes lets senders spend the owner's quota at the sender's rate, up to the webhook account's
  calls times the hooks each delivery fires (D20). A subscription also drops deliveries inside its min-gap, after the sender has had
  its `2xx`. The receiver pattern (Consequences) keeps costly work on a schedule the owner paces.
- **Stored bytes.** A sender with a leaked secret can grow the owner's stored bytes until `RESTACT_QUOTA_STORAGE_BYTES`, the per-owner
  residency cap (ADR-0152, no default), refuses the write. An operator enabling webhook verification should set it.
- **Refused deliveries.** On a host with no quota, a receiver past 65536 deliveries in a day gets
  `429`, naming the owner's webhook account, for the rest of its window; a cold key for a busy owner
  gets `503` (D17). A sender that does not retry, as `github` does not, loses those deliveries until
  they are redelivered by hand.
- **Several nodes.** All nodes on one store must run identical `RESTACT_VERB_HTTP_*` and
  `RESTACT_WEBHOOK_*` values; the stamped `requires` makes a lagging node fail closed. The in-flight
  slot and the MAC permits are per node, so N nodes admit N times the cap. PostgreSQL's per-owner
  count can overshoot between its 10-second refreshes. Nodes need NTP. `docs/configuration.md` has a
  row; a follow-up adds a discovery hash so a mismatch shows.
- **A default name on the identity deny.** When an operator names one of the 14 default ceiling fields as
  an identity header, `service.httpVerbs.requestHeaders` leaves it out (D12), so diffing the advert against the
  published defaults shows it, though both deploy refusals give the same detail. It needs an unusual
  configuration, and the boot warning states it.
- **Whose error it is, in the bridge.** A `400` that axum or hyper answers itself, with no
  problem body, to a request for a verb that declares `text/plain` passes the bridge's test and is
  shown as the verb's own.
- **Key changes.** A key rotated or deleted directly in the backend, not through the mount, keeps
  verifying on a node for up to 30 seconds. A change through the mount takes effect at once on the
  node that made it, and on the others at their next mismatch or within 30 seconds. While forged
  deliveries hold every resolve permit, a delivery signed with a key just rotated on another node
  can be refused as a mismatch until the cached key expires. The sender's retry then verifies.
- **The cost of a check.** An anonymous sender can make the host compute a MAC over up to 12 MiB per
  request; the semaphore bounds the CPU and the request timeout the wait. Every `/v1` request may
  carry 12 MiB; the byte budget of ADR-0165 bounds buffered bodies per node, whatever
  `RESTACT_MAX_INFLIGHT` and `RESTACT_REQUEST_TIMEOUT_MS` are.
- **Portability.** A verb that deploys on a server that buffers the whole subtree may be refused
  here (D7), as are a `verify=none` without `runs_as`, where another server would only warn,
  `http=true` with `requires: object-cas` (D9) and `llm=allow` on a verify-gated verb (D22). The
  sentences approved for PR #90 make each a refusal the draft allows; the published draft does not.
- **Anonymous authority.** A verify-gated verb runs with `anonymous` authority. Anything it writes
  must therefore be writable by `anonymous`, which every other anonymous verb can then use too, or
  the verb must run as its owner. Clearing `verify` from a verb that runs as its owner takes an
  explicit `runs_as` (D22), and keeping the owner's authority draws a warning. The direction after
  the release is a dedicated webhook principal that ACLs can name, so an owner never has to grant
  `anonymous` what a receiver writes.

## Amendment 2026-12-20 — relative `Location` and the API root (restactd#2237)

The HTTP Verbs draft (restact/restact PR 343) adds a relative `Location` and `request.api-root` (a maintainer approved the `wit/` addition for
this issue only); they refine D11 and D13 and ride on `verb-http-handler`'s switch as tokens `verb-relative-location` and `request-api-root`.

- **The host sends the resolved value.** A reference (non-empty, no leading `/`, backslash, space, control character or `%2F`/`%5C`) is resolved
  with the `url` crate against the placeholder origin plus the request's path and query, accepted only on that origin with a path not beginning
  `//`, and sent as the resolved path, query and fragment, as form 1 is. A first segment holding `:` is refused (begin it with `./`). The
  2048-byte bound is on the verb's value, not its resolution.
- **The isolation parent re-runs the check (D13):** the worker reports the verb's text (`WireHttp.location`)
  and the entry carries the target (`WireHttpEntry.target`) with its query masked (ADR-0207); the parent resolves it and serves its own result.
- **Synthetic frames resolve against their route.** A route entry's root uses the request target; a composed
  call, hook, accessor root or facet call uses `/act/` plus the percent-encoded route, with no query.
- **`api-root` is the server's value in every frame** (`/act` here, ADR-0163); a script verb without `http=true` traps on it (D6).

## References

- `draft-byrd-restact-http-verbs-00` (restact/restact), with the core extension points E12 and E13
  and the webhook-scheme registry.
- ADR-0024, ADR-0025, ADR-0036, ADR-0039, ADR-0044, ADR-0045, ADR-0046, ADR-0047, ADR-0048,
  ADR-0050, ADR-0052, ADR-0053, ADR-0057, ADR-0061, ADR-0087, ADR-0094, ADR-0095, ADR-0116,
  ADR-0119, ADR-0125, ADR-0127, ADR-0129, ADR-0137, ADR-0138, ADR-0144, ADR-0145, ADR-0146,
  ADR-0147, ADR-0153 (`proposed`), ADR-0158.
- ADR-0057's windowed caps and ADR-0145's per-owner verb cap apply unchanged: the window covers the
  webhook account as any other tally key, and a delivery deploys nothing.
- The expert board's report and votes of 2026-11-10 on this ADR and its plan.
