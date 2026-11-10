---
status: proposed
amends: [24, 25, 36, 44, 46, 50, 87, 94, 125, 147, 153]
summary: >-
  How the reference host implements HTTP verbs and webhook verification: two strict switches, a
  per-frame request and response state passed explicitly, an always-atomic HTTP frame that composes
  functions only, a response re-validated in the parent, a parent-side verifier, a replay guard on
  every store, and a webhook account keyed outside the principal namespace.
---
# ADR-0161 — HTTP-shaped verbs and webhook verification in the reference host (restactd#975)

**Status.** Proposed 2026-11-10. **Feature tokens:** `verb-http-handler`, `webhook-verification`.
**Driven by:** the HTTP Verbs extension draft, `draft-byrd-restact-http-verbs-00`; the maintainers'
decisions of 2026-11-05 on its security review; Nathan Byrd's ruling of 2026-11-10 that the feature
ships before the public release; Chris Byrd's rulings of 2026-11-10 on clearing `verify` from a verb
that runs as its owner (D22) and on the release gate (D2).

**Amends:** ADR-0024 and ADR-0025 (the runner frame gains a mode), ADR-0036 (an SDK `http`
feature), ADR-0044 (billing of a verified delivery, and the `runs_as` rule when `verify` is
cleared), ADR-0046 (an HTTP frame is always atomic), ADR-0050 (the replay guard joins the shared
state), ADR-0087 and ADR-0094 (a second caller of `SecretsBackend::resolve`, behind a cache),
ADR-0125 (the replay guard's file is a store artifact), ADR-0147 (two host codes), ADR-0153 (an HTTP
verb's facet result).

**Approvals this design waits on.** The draft fixes the wire. This ADR decides how this host
meets it, and it does not edit the draft. Four parts wait on a maintainer: the `wit/` change set
(the draft's decision 1, ADR-0116), the names (decision 2), replay identities that survive a restart
(decision 5, which D21 assumes), and the x-restact schema members (`httpVerb`, `service.httpVerbs`,
two feature tokens and ten world names).

**Names.** All of these wait on the maintainer's names decision (decision 2). A rename is a search
and replace.

- The tokens `verb-http-handler` and `webhook-verification`.
- The draft's variables `RESTACT_VERB_HTTP_HANDLERS`, `RESTACT_WEBHOOK_VERIFICATION`,
  `RESTACT_VERB_HTTP_REQUEST_HEADERS` and `RESTACT_VERB_HTTP_REDIRECT_ORIGINS`.
- This host's own variables: `RESTACT_WEBHOOK_MAX_BODY_BYTES` (D17), and
  `RESTACT_WEBHOOK_REPLAY_MAX` and `RESTACT_WEBHOOK_REPLAY_MAX_PER_OWNER` (D21).

## Context

The draft lets a verb set its status, four response header fields and its content type, and read
the request header fields it declares. Under a second token, the server checks a signature before
the verb runs.

Several of the draft's rules meet the engine as it stands:

- **Each frame commits on its own.** A frame persists its write buffer when it returns `Ok`, so a
  composed action's writes are durable before its caller decides anything. Under `eventual` and
  `conditional`, a foreign `set-at` writes through at the call. The draft wants a status of 400 or
  more to discard the writes of the HTTP frame and of every frame beneath it, at every level.
- **Events go out at the call.** `event.publish` reaches the bus at once. A verb could publish,
  answer 409, and the event would still be out.
- **Hooks see the request thread-local.** `request.rs` holds the current request in a thread-local
  that `with_request` sets around `Executor::invoke`. A lifecycle hook run inside that call through
  `run_tree` sees it too. That is harmless for `Accept` negotiation, but header fields meant for "the
  root frame only" can't travel that way.
- **Header snapshots drop bytes.** `collect_request_headers` skips a value that is not UTF-8. The
  draft makes such a value a `400`, never "absent".
- **One status.** Every successful invocation answers `200`. An idempotent replay stores a media type
  and bytes.
- **One caller of the secrets backend.** Egress resolves a secret in the parent, never in a worker,
  on the blocking pool that route handlers run on. Verification needs a second caller with its own
  binding member (`verifiers`, not `connectors`), on a route anyone may call. The OpenBao backend's
  resolve is a blocking HTTP call of up to 15 seconds.
- **Quota and concurrency key on the principal's label.** A verified delivery runs as `anonymous`,
  but the draft bills it to the owner, on an account of its own.
- **Shared state lives in memory on a filesystem host.** The idempotency cache lives in
  `InProcessSharedState`. It evicts the oldest entry past its cap and is gone after a restart. A
  replay guard may not evict, and the draft wants it kept across a restart.
- **Request bodies arrive buffered.** The `/v1` handler takes the whole body, read under the
  router-wide 12 MiB limit before any handler runs. The global `RESTACT_MAX_INFLIGHT` permit and the
  body deadline bound how many bodies are held and for how long.
- **Clocks differ by store.** PostgreSQL's idempotency rows carry the node's clock, and its prune
  takes the leader's clock. Its quota windows read the database's `now()`.

## Decisions

### Switches and advertisement

- **D1 — Two switches, one source.**
  - `RESTACT_VERB_HTTP_HANDLERS` and `RESTACT_WEBHOOK_VERIFICATION` are strict booleans read through
    `parse_switch`. Any other value refuses boot.
  - `AppState.http_verbs: Option<HttpVerbsConfig>` is `Some` exactly when the first switch is on.
  - Its `webhooks: Option<WebhookConfig>` is `Some` exactly when both are on and a secrets mount is
    configured.
  - Discovery advertises the two tokens from those fields, as it already does for
    `secrets-management` and `mediated-egress`. Every gate below reads the same fields.
  - Webhook verification switched on with no mount is not an error. The token is not advertised, and
    boot logs one line saying why.
- **D2 — Defaults while the feature is built, and at release.**
  - Both switches default off until the change that completes their token on both backends. That
    change turns the default on and documents the variable.
  - Until then, the variables are undocumented staging controls that the new black-box suites set.
    A host with the default configuration behaves as the draft requires of a server without the
    token:
    - the new parameters are refused as unknown;
    - an import of `request` or `response` is refused at upload;
    - a stored HTTP verb answers `501` and is left out of discovery and `/openapi.json`.
  - **Readiness.** Each token has a readiness constant in the code, and its switch's default follows
    the constant, so the two can't disagree. The change that completes the token sets it and
    documents the variable, and a test fails when the variable is documented while the constant is
    unset, or the reverse.
  - **The release gate.** While a token's constant is unset, a release build refuses to start when
    that token's switch is set on. The line names the variable and says the feature is not finished
    in this build.
    - A release build is one without `debug_assertions`: the release binaries, the container images
      and `make build-release`. A debug build, which every black-box suite runs, honours the switch.
    - So at the public release each token is either complete on both backends, on by default and
      documented, or its switch refuses boot. A staging variable never reaches a release in a usable
      state.
  - **Scope fallback.** If time runs short, `verb-http-handler` ships first and
    `webhook-verification` follows as its own token. Until then its switch is refused in release
    builds.
  - The cost: a developer's own release-profile build can't run an unfinished token. A Cargo feature
    would allow that, but every script that builds the host would have to pass it.
- **D3 — The off switch is complete.**
  - With `verb-http-handler` off, a stored HTTP verb answers `501 unsupported-feature` naming the
    token, before it runs, through every entry: the `:verb` route, composition, a hook, a
    subscription delivery or scheduled firing, accessor dispatch and the MCP facet.
  - The test is one predicate on the resolved record. Both the parent and the worker call it where
    they resolve.
  - A verify-gated verb also answers `501` when only webhook verification is off. It never runs
    unverified.

### Deployment

- **D4 — The record.** `DeploymentRecord` gains `http: Option<HttpDecl>` under `#[serde(default)]`.
  `DeployedVerb` and `VerbInfo` mirror it. PostgreSQL keeps the record in a `jsonb` column, so it
  needs no migration.
  - **Contents.** `HttpDecl` holds the declared request header names (lowercased, in order),
    `http_produces`, the redirect grant and `verify`: the scheme, the reference path and
    `accepted_by`, the subject whose deployment last set or kept `verify`.
  - **Replacement.** A code replacement (`PUT …:verb/code`) or a rollback carries `http` over. A
    profile deployment declares `http` again, except on a verify-gated verb. There, a deployment that
    omits `verify` keeps the scheme, the reference and the `http` declaration, and only
    `verify=none` clears them.
- **D5 — The parameter list follows the tokens.**
  - The list of accepted deploy parameters is computed from the advertised tokens: the core list,
    plus `http`, `request_headers`, `http_produces` and `redirects` under `verb-http-handler`, plus
    `verify` and `verify_secret` under `webhook-verification`.
  - The strict-parameter check already answers `400 invalid-input` naming an unknown parameter, so a
    host without the token refuses `verify` and never deploys an unverified receiver.
- **D6 — Imports and declaration.**
  - **The import check.** The host's interface list gains `request` and `response`. A component
    that imports either without `http=true` is refused `400 invalid-input` naming `http`. While the
    token is off, the import is refused as one the host does not grant.
  - **Script verbs.** A script verb's runner imports both interfaces (D16), so for a script verb only
    the declaration counts. A setter called from a frame whose verb is not an HTTP verb is a sticky
    `invalid-verb-response`, and `request.header` returns `invalid-input` for every name.
- **D7 — An HTTP verb composes functions only, in this version.**
  - **At deployment.** `http=true` together with a declared call to a deployed action, or with a
    `*:` pattern, is refused `400 invalid-call-graph`.
  - **At run time.** The engine refuses a compose from an HTTP frame to an action, just as it
    refuses a function's call to one.
  - **Why this is enough.** A function can neither write nor publish (C2), so the frames beneath an
    HTTP frame hold no writes. D9's discard of the HTTP frame's own write set then meets the draft's
    "the frame that set it and the frames beneath it".
  - **The cost.** This narrows the draft. See Alternatives and Residual risk.

### Execution

- **D8 — Per-frame state with explicit provenance.**
  - **The frame state.** `HostState` gains `http: Option<HttpFrame>`. It holds the request the frame
    sees and its response state: status, header fields, content type and the first refusal.
  - **The entry.** Only the `:verb` arm of `lib.rs` builds an `HttpEntry`, from the method, the raw
    `HeaderMap`, the verified mark and the cost account. It passes the entry by value to a new
    `Executor::invoke_http`.
  - **Who sees the request.** The root frame of that call sees the real request. Every other frame,
    including a hook started inside the call, sees the synthetic request: no header fields, and `GET`
    or `POST` by kind, or the data-plane method for a dispatched accessor. Nothing here reads the
    thread-local.
  - **The outcome.** `invoke_http` returns an `HttpOutcome { status, headers, content_type, body }`.
    For a verb that is not an HTTP verb, that is `200` and its bytes, so the `:verb` arm needs no
    second lookup.
- **D9 — An HTTP frame is always atomic.**
  - The engine's tests of the global `atomic_invocation` flag become one per-frame predicate: the
    flag, or the frame is an HTTP frame.
  - An HTTP frame buffers its foreign `set-at` writes as ADR-0046 describes, whatever
    `RESTACT_CONSISTENCY` says, and commits them with its bound writes when it returns.
  - A status of 400 or more counts as an error return for that commit:
    - nothing persists;
    - no hook fires, since hooks run only after a commit;
    - the frame's buffered events are dropped.
  - The verb's body is still served.
  - Once a setter has been refused, the frame's outcome is `500 invalid-verb-response`, unless the
    frame traps or exceeds a limit, whose outcome then wins.
- **D10 — An HTTP frame's events wait for the commit.**
  - `event.publish` in an HTTP frame appends to a frame buffer. The buffer is published after a
    successful commit, in call order.
  - The checks on the event (size, name, the publisher stamp, the per-invocation charge) still run at
    the call, so a verb learns of a refused event at once.
  - Under isolation, the worker already returns its events in `WireResponse.events`. The parent
    publishes them only when the re-validated status is below 400.
- **D11 — Setters and the assembled response.** One pure module holds the response rules. They are
  checked at three points: each setter checks what its own argument decides; `invoke_http` checks
  the assembled response when the frame returns; and the isolation parent checks it again (D13).
  - **The rules:** the status table by kind, accessor name and redirect grant; the allowed header
    fields, their value characters and the 8192-byte total; `Content-Disposition`, parsed and
    rebuilt; the two `Cache-Control` directives; `Content-Language` tags; the `Location` grammar;
    the declared content types.
  - **Checks on the whole response:** `204` has no body; `Location` comes only with `201`, `302` or
    `303`; `302` and `303` need a `Location`; `202` never has one.
  - **The path form of `Location`.** It is resolved with the `url` crate against a fixed placeholder
    origin, `https://origin.invalid`, and accepted when the result keeps that origin. A path that
    leaves one origin leaves every origin. So the host need not know the scheme and host it is served
    under behind a proxy.
  - **The `Location` sent.** The check returns the `url` crate's serialization of the value, and the
    response carries that, not the verb's text, as it carries a rebuilt `Content-Disposition`: the
    path, query and fragment of the resolved URL for the path form, and the whole URL for the
    listed-origin form.
    - The bytes sent are the bytes checked. The text rules already refuse `\`, control characters
      and `%2F` or `%5C`. The serialization also resolves dot segments, percent-encoded ones
      included, and writes the host and port one way. A client whose parser is not WHATWG's then
      reads the same target the check accepted.
    - A serialization longer than 2048 bytes is refused, like a longer value.
    - The 8192-byte total is checked on the fields as the verb set them, as the draft defines it,
      and again on the fields as sent, since a rebuilt disposition or a serialized `Location` can be
      longer.
    - The isolation parent serializes the worker's value itself and sends its own result.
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
      variable that put it on the deny, and starts. The draft's boot refusal catches an operator
      who writes a denied name into the ceiling. This operator wrote no ceiling name, and the field
      is out of reach either way.
    - An operator can't remove a default name. None of them carries a credential, and a verb reads
      only the names its deployment declares, from requests sent to its own route. A removal
      control, if one is wanted later, is a separate variable, since `-` and `!` are valid in a field
      name. It would be an addition.
  - **The fixed deny.** It holds:
    - the draft's credential fields, `authorization`, `proxy-authorization`, `cookie` and `cookie2`,
      and its informative list of proxy assertion fields;
    - every field the host reads the caller's identity, roles, groups or scopes from:
      `RESTACT_OIDC_JWT_HEADER` when it names one, and each configured `RESTACT_TRUSTED_*_HEADER`.
      These come from the resolved authentication configuration, the values the auth layer itself
      reads, not from a second list of variable names. A header that authentication reads later then
      joins the deny without another edit;
    - the connection-specific fields.
    - A credential that a proxy injects under some other name stays out of reach unless the operator
      adds that name to the ceiling, which only the operator can do.
  - **Extraction.** It works on the raw `HeaderMap`, after the record resolves and before the verb
    runs:
    - a declared name that is outside the ceiling or on the deny gives `501`. The detail names the
      field and `RESTACT_VERB_HTTP_REQUEST_HEADERS`, except for a field on the deny;
    - a value holding a byte other than visible ASCII, space or tab gives `400`;
    - a field sent on more than one line gives `400`, unless it is a list field the host knows
      (`accept`, `accept-language`);
    - each value is trimmed.
  - **At boot.** The host logs one line for each stored verb whose declared names fall outside the
    ceiling.
  - **Caching.** A function's response carries `Vary: Authorization` and the declared names.
- **D13 — Isolation.**
  - **The request.** The parent resolves the record and extracts the declared pairs (D12), then ships
    them in `WireRequest.http_entry`. The worker filters them again against its own record, so a
    redeploy between the two resolutions can't widen what the verb reads.
  - **The response.** The worker returns `WireResponse.http { status, headers, content_type }`. The
    parent never takes the status as given. It runs D11's checks on the assembled response against
    its own record, and a breach becomes `500 invalid-verb-response`.
  - **Verification.** It runs only in the parent (D17), so the two backends verify identically by
    construction.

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
    content type and body). It is stored only below 400; otherwise the claim is released.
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
  - **The MCP facet.** It builds no `HttpEntry`, so an HTTP verb never sees the MCP request's own
    header fields. Its result carries `_meta["restact/http-response"]`. A status of 400 or more is a
    tool error that opens with the draft's sentence and carries no structured content.
- **D16 — Script tiers.**
  - **The world.** Both runners move to the superset world, which includes `request` and `response`.
  - **The frame mode.** The host tells a runner it is running an HTTP verb through a new frame mode,
    `0x03`. The frame is private between the host and its own runner, so this needs no WIT change.
  - **Mode `0x03`.** The runner calls the script's `handle(input)` when it defines one, else
    `invoke(input)`, and applies a returned `{status, headers, body}` through the setters (a
    `content-type` member of `headers` goes to `set-content-type`).
  - **Mode `0x01`.** The runner never looks for `handle`, so an existing script with a function of
    that name keeps working.
  - **The globals.** Both modes expose `request.method()`, `request.header()`, and
    `response.setStatus()`, `setHeader()` and `setContentType()` (in Python, `set_status` and so
    on), all through the host's rules.

### Webhook verification

- **D17 — Where the steps run.**
  - **Placement.** The draft's nine steps run in the parent, in the `:verb` `POST` arm, before
    `invoke_http`, and only when the resolved record is verify-gated. They live in a module that
    knows neither executor.
  - **Order.** Steps 1 to 4 run before any key work, in the draft's order, so a delivery whose
    header fields are missing, malformed or stale never reaches the secrets backend. That filters
    only careless traffic: a `github` header of the right form costs a sender nothing to forge.
  - **Scheme fields.** They are read from the raw `HeaderMap`, whatever the ceiling holds. The
    ceiling only governs what the verb may read.
  - **The MAC.** It is computed with `ring::hmac` and checked with `ring::hmac::verify`, on a
    blocking thread behind a semaphore of `max(2, cores / 2)` permits. The outer request timeout
    bounds the wait for a permit.
  - **The key.** Step 5's checks on the reference (the mount, the `verifiers` listing and the
    owner's `read`) are store reads on every delivery, as the draft requires, so revoking the listing
    or the read stops deliveries at once. Only the key's value is cached.
    - **The cache.** The parent keeps resolved keys by reference path, each in a `SecretValue`. That
      type moves from `egress.rs` to `secrets.rs`, so both callers share the newtype that zeroizes on
      drop. An entry serves for 30 seconds from its resolve. Expired entries are dropped on lookup
      and by a sweep once a minute, so the cache holds at most one key for each reference that a
      verify-gated verb names.
    - **A miss.** The key is resolved through `SecretsBackend::resolve` on the blocking pool, never
      on the reactor. Concurrent deliveries for one reference wait on a single resolve. Resolves for
      different references share a semaphore of 4 permits, which also bounds the blocking threads
      that backend calls hold, and the request timeout bounds the wait for a permit. A resolve that
      fails or finds nothing is remembered for 5 seconds, so a backend that is down sees at most one
      call per reference in that time.
    - **A mismatch.** When step 6 fails with a key resolved more than 5 seconds earlier, the host
      resolves once more and checks again, so a key rotated on another node verifies at once. It
      does so only when a resolve permit is free at that moment. Otherwise the delivery is refused
      as a mismatch, and the audit line says `rate-limited`. A mismatch with a key resolved in the
      last 5 seconds is final and is audited `mismatch`. A flood of forged deliveries therefore costs
      the backend at most one call per reference every 5 seconds.
    - **Invalidation.** A write or delete through the secrets mount drops the entry on the node that
      made it, at once. Another node picks up the change at its next refresh after a mismatch, or
      within 30 seconds.
    - The cache serves every secrets backend, the file backend included, so the two behave alike.
  - **The facet.** It runs the same steps with no header fields, so it gets
    `403 signature-invalid` with the reason `missing-header`.
  - **Audit.** Each refusal writes a `webhook-audit:` line with the route, the scheme and one reason
    from the draft's closed set. The line never carries the signature, the key, its length or the
    content.
  - **The body cap.** `RESTACT_WEBHOOK_MAX_BODY_BYTES` (default 12 MiB, and an operator can only
    lower it) is step 1's limit.
    - It bounds the content a MAC is computed over and the input the verb receives. It does not
      bound memory, because the handler receives the body already buffered under the router-wide
      12 MiB limit.
    - Buffered bodies are bounded as on every other `/v1` route: each request holds one
      `RESTACT_MAX_INFLIGHT` permit, and the body deadline (`RESTACT_REQUEST_TIMEOUT_MS`) cuts a
      slow body with `408` and returns the permit.
- **D18 — The entry gate.** `invoke_core` refuses a verify-gated record, with `403 forbidden` and
  the draft's detail, in every frame except the root of an `invoke_http` call whose entry carries
  the verified mark. Only the parent sets the mark, after step 8; the worker receives it in
  `WireRequest`.
- **D19 — Who a delivery runs as.** A verified delivery runs as the anonymous principal, as decided
  on 2026-11-05, even when the request also carries a credential. That credential is still
  authenticated (an invalid one is still `401`), and step 3's `execute` check uses it. The verb's
  authority never exceeds `anonymous`, or the owner's under `runs_as=owner`.
- **D20 — The webhook account.**
  - **The key.** It is `"\u{1}webhook\u{1}"` followed by the owner's subject. No principal's label
    can produce it, since every identity path refuses a control character in a subject. A PostgreSQL
    `text` column holds U+0001, where it could not hold NUL.
  - **Billing.** The cost account travels in `HttpEntry` and `WireRequest.cost_account`, and the
    tree's quota checks and debits use it in place of the principal's label.
  - **Limits.** The account gets the same caps as a principal (`RESTACT_QUOTA_FUEL`,
    `RESTACT_QUOTA_CALLS`), the draft's reference default. With no quota configured, neither account
    is bounded. The concurrency slot below still bounds deliveries in flight.
  - **Concurrency.** A verified delivery takes its in-flight slot under the account's key, at the
    per-principal cap. A flood to one owner then neither shares nor starves the anonymous bucket.
- **D21 — The replay guard.**
  - **The interface.** `SharedState` gains `webhook_claim(id, owner, retention)` (answering
    `Claimed`, `Accepted`, `InFlight` or `Full`), `webhook_accept(id)` and `webhook_release(id)`.
    - `owner` is a tag of the verb owner's webhook account (D20): the first 16 bytes of the SHA-256
      of the account's key, the same on every store.
    - `retention` is either a time, for a timestamped scheme, or a duration that the store adds to
      its own clock, for `github`.
  - **The identity.** It is the SHA-256 of the route, the reference path and the computed MAC,
    separated by NUL.
  - **Retention.** Under a timestamped scheme, an identity is kept until the signed timestamp plus
    360 seconds: the draft's 300, plus a 60-second margin for clock skew. Under `github` it is kept
    for 72 hours from acceptance. Every store uses these rules.
  - **Clocks.** Step 4 judges a timestamp by the node's own clock, as the draft requires. What ages
    an identity reads the store's clocks:
    - in memory and on Fs, the node's wall clock for retention, and its monotonic clock for a
      pending claim's lapse;
    - on PostgreSQL, the database's `now()` for the claim time, the lapse test, the 72 hours of
      `github` and the prune, as quota windows already do. The guard's prune does not take the
      leader's cutoff.
    - The margin covers a node whose clock lags the database's by up to 60 seconds. Nodes need NTP,
      and the docs say so.
  - **Capacity.** Two caps. Reaching either answers `Full` (`503`, reason `guard-full`).
    - `RESTACT_WEBHOOK_REPLAY_MAX` (default 262144) caps the identities kept on the host.
    - `RESTACT_WEBHOOK_REPLAY_MAX_PER_OWNER` caps one owner's. Its default is a quarter of the host
      cap, at least 1 (65536 at the defaults). `0` or `off` disables it. A value above the host cap,
      or any other value that is not a whole number, refuses boot.
    - An owner knows its own secret and can sign any number of distinct deliveries. Without the
      owner cap, one owner could fill the guard, and every route on the host would answer `503` for
      up to 72 hours. With it, a full owner's routes are refused and no one else's are.
    - Both caps count the pending and accepted identities that have not expired. An identity
      already present answers `Accepted` or `InFlight` before either cap is tested, so a replay of
      an accepted delivery still gets its `200` when the guard is full.
    - The audit line of a `guard-full` refusal adds `scope=owner` or `scope=host`.
    - An unexpired identity is never evicted.
  - **Lapse.** A pending claim lapses after the request timeout plus the maximum verb wall time. With
    the timeout disabled, it lapses after twice the maximum wall time plus 60 seconds.
  - **Mem.** Memory only. A Mem host's deployments don't survive a restart either.
  - **Fs.** Accepted identities go to one append-only file of fixed-size records,
    `webhook-replay.log` at the store root. Each record holds the identity, the owner tag, the
    retain-until time and a state byte.
    - Each record is written with `fdatasync` before the response is sent.
    - The file is compacted at boot and when it reaches twice its live size, through a temporary
      file renamed over it.
    - Pending claims stay in memory; the data-directory lock lets a restarted host treat all of them
      as lapsed.
  - **A store artifact.** The file joins `STORE_ARTIFACTS` as a plain file, so `checkpoint_plan`
    takes it with the index files.
    - A checkpoint copies it before `state/`. An identity is appended only after its delivery
      commits, so an identity in a snapshot always has its writes there too. The reverse can happen:
      a delivery that commits during the copy may reach `state/` without its identity, and after a
      restore it can run once more, as after a crash.
    - A restore replaces it with the snapshot's.
    - An admin reset leaves the guard alone, on every store. A reset wipes the deployments and the
      reference objects, but the secret values and the senders remain, so a route redeployed with the
      same secret would otherwise accept old deliveries again. This also matches the reset contract,
      "as a restart would". `wipe_all` skips the file as it skips the format stamp, so no store path
      unlinks a file the guard holds open.
  - **PostgreSQL.** A new table modelled on `idempotency`, with the owner tag in each row and indexes
    on `(owner, retain_until)` and on `retain_until`.
    - Claims use `INSERT … ON CONFLICT` with the lapse folded in. Expired rows go in the existing
      prune job.
    - The caps test counts that are refreshed at most every 10 seconds, plus the claims this node
      made since. Between refreshes, other nodes' claims can carry an owner or the host past a cap by
      what they claim in that time. Mem and Fs count exactly.
- **D22 — Deploying `verify`.**
  - **When the invariants are checked.** On every write of the record, `PUT …:verb/policy` included.
  - **The `verifiers` member.** It is parsed as `connectors` is. A malformed member lists nothing.
  - **The secret checks.** They run in the draft's order: `secret-not-mount`, `secret-denied`,
    `secret-not-bound`, `secret-too-short`. Because `read` comes before the binding, a deployer who
    may not read a reference learns nothing about its `verifiers` member or whether it exists.
  - **Owner only.** Only the owner sets, keeps or clears `verify`. Anyone else gets `403`.
  - **Clearing the gate of a verb that runs as its owner.** A deployment that sets `verify=none` on
    a verify-gated verb whose record runs as its owner is refused `400 invalid-input` unless the same
    deployment states `runs_as`. The detail is: "verify=none removes the signature check from a verb that runs
    as its owner; state runs_as=owner to keep the owner's authority without the check, or
    runs_as=caller to drop it".
    - A profile deployment that omits `runs_as` runs the verb as the caller. Clearing `verify` that
      way would silently strip the owner's authority. Keeping `runs_as=owner` would leave a route
      that runs with the owner's authority and checks no signature. The refusal makes the deployer
      write down which one it means.
    - The draft asks only for a warning here, so this host is stricter. A deployment that states
      `runs_as` deploys here as on any other server.
  - **Warnings.** The deploy response gains `warnings`, an array of strings, for a secret that
    verifies more than one route, `llm=allow` on a verify-gated verb, and `verify=none` with
    `runs_as=owner` on a verb whose `execute` admits the anonymous principal.
  - **`llm`.** A verify-gated verb gets `llm` only with `llm=allow`.

### Codes and discovery

- **D23 — Two host codes.**
  - `CODES` gains `invalid-verb-response` (500) and `signature-invalid` (403), neither of which a
    guest can raise. ADR-0147's gate turns a verb's attempt to raise either into
    `422 invalid-input`.
  - `problem()` adds no `WWW-Authenticate` to `signature-invalid`.
- **D24 — Discovery and OpenAPI.**
  - **`service.httpVerbs`.** It comes from `HttpVerbsConfig`. `requestHeaders` is the ceiling,
    lowercased and sorted, never a name on the deny. `webhookSchemes` appears only under
    `webhook-verification`.
  - **A descriptor's `httpVerb`.** It comes from the record, and its `verify` names the scheme,
    never the reference.
  - **World names.** A verb's world name gets the `-http-handler` suffix when its record declares
    `http`, for a script verb as for a component.
  - **OpenAPI.** Each operation lists the statuses its kind and grant admit, and the declared fields
    as header parameters.

## Alternatives considered

- **Buffer the whole subtree instead of D7.** Every frame beneath an HTTP frame would write into the
  HTTP frame's buffer, which would commit only when it returns. That lifts D7's restriction, but a
  child's `get`, `get-at`, `shape` and `query` would have to read the parent's unflushed writes, the
  lock set would grow to the tree's whole write set, and the commit path would be reworked in both
  executors. That is more work than the rest of this ADR, and the restriction can be lifted later
  with no change on the wire.
- **Carry headers in the request thread-local.** That is one line of plumbing, but hooks started in
  the same call would see the root's header fields. This is the exposure the draft's "derive what a
  frame sees from the frame itself" rules out.
- **Trust the worker's status.** That would be simpler, but the worker is the process that runs
  untrusted code. The parent already re-checks a worker's events and reply size, so it re-checks the
  response too.
- **Resolve the key on every delivery.** A key would then sit in memory only for one check, and
  nothing would need invalidating. But anyone who writes a header of the right form could make each
  request a backend call, a blocking one of up to 15 seconds on OpenBao, on a route anyone may call.
- **Limit resolves per route instead of caching.** A limiter bounds backend load as well. But every
  verified delivery still costs a backend call, and under a flood of forged deliveries it delays or
  refuses valid ones. With the cache, a flood of any size costs one call per reference every
  5 seconds.
- **Wait for a resolve permit after a mismatch,** instead of refusing when none is free. That spares
  a delivery signed with a just-rotated key, but each forged delivery would hold its in-flight slot
  for as long as a backend call takes.
- **An operator setting for the cache's lifetime.** The draft's step 5 already keeps revocation
  immediate through the uncached checks, and the refresh after a mismatch handles rotation. A setting
  would add a name and a doc row for little gain, and it can be added later.
- **One host-wide replay cap.** That is simpler and exact on every store. But one owner who signs its
  own deliveries fills it, and then every route on the host answers `503` until the identities
  expire.
- **Exact owner counts on PostgreSQL,** through a counter row updated in the claim's transaction.
  That removes the overshoot between refreshes, but it adds a second table and a decrement on every
  release, lapse and prune. The cap exists so that one owner can't fill the guard, and a few seconds'
  overshoot doesn't defeat that.
- **A configurable `github` retention.** A longer retention spaces out the replays of a captured
  delivery but never ends them, and each identity kept longer counts against the caps. Deduplicating
  on signed content does end them. The setting can be added later with no change on the wire.
- **A restore that keeps the live guard.** That would close the replay window of a restore into the
  same directory. But it puts an exception into restore's install and rollback, and it does nothing
  for a restore onto a new machine or for a PostgreSQL backup.
- **Send the verb's own `Location` text.** That keeps what the verb wrote, but a parser other than
  WHATWG's may then read a target other than the one the check accepted.
- **An empty default ceiling.** That is the strictest default, and the draft allows it. But the
  2026-11-05 decisions call for a curated default, and with an empty one every receiver that
  dispatches on `X-GitHub-Event` would need its operator to change the host's configuration first.
- **Refuse boot when an identity header equals a default ceiling name.** That reads the draft's
  refusal literally, but it would stop a host over a list its operator never wrote. Dropping the name
  keeps the field out of reach just the same.
- **A way to remove default ceiling names in this version.** No default carries a credential, so
  removal buys an operator little now. It needs its own variable, and it can be added later.
- **Test the webhook cap before buffering.** A lowered `RESTACT_WEBHOOK_MAX_BODY_BYTES` would then
  bound memory too. But the `/v1` handler receives a buffered body, so streaming one route's body
  would change the router for every route, and the router's limit already equals the webhook
  default.
- **A Cargo feature for the staging switches.** It would let a release-profile build run an
  unfinished token on purpose, but every script that builds the host would have to pass it.
- **Bill a delivery to the owner's own account,** as `runs_as=owner` bills the caller. The 2026-11-05
  decisions rejected this: a sender could exhaust the quota the owner's own requests draw on.
- **Use the security review's `RESTACT_HTTP_VERB_*` prefix.** This ADR uses the draft's names,
  pending decision 2.

## Consequences

- **Composition.** An HTTP verb can't compose an action in this version. A receiver that must start
  other work writes objects itself, or publishes an event (D10) for a subscription to act on.
- **Consistency.** Under `eventual` or `conditional`, an HTTP verb's foreign writes commit when the
  frame returns, not at the call, and they take ADR-0046's sorted locks.
- **Caching.** Every HTTP function response carries `no-cache` and its `Vary` list.
- **Filesystem hosts.** They gain their first durable piece of shared state, at the cost of one
  `fdatasync` per accepted delivery, and one more store artifact for checkpoints and restores.
- **Secrets.** `SecretsBackend::resolve` has two callers. Both run only in the parent, and both hold
  the value in `SecretValue`. A verification key stays in the parent's memory for up to 30 seconds
  after its resolve, and up to a minute more until the sweep drops it.
- **Clocks.** Nodes over PostgreSQL need their clocks within 60 seconds of the database's.
- **Worlds.** The ten `-http-handler` worlds double the world set, and each later gated interface
  that may combine with every capability set doubles it again. The WIT package freezes at the first
  public release, and a world can be added after that but never removed. The direction after the
  release is for discovery to describe a verb's imports as a set, so that a world name stops being
  the capability signal.
- **Runners and the SDK.** They move to the new superset world. A runner is pinned to the host build
  that bakes its hash, so an older host never meets a newer runner in a release.

## Channel reach

- **HTTP API.** Statuses, the four response header fields, request header access, signed deliveries
  and `Restact-Webhook-Replay`, as the draft sets them. The deploy refusal for `verify=none` without
  `runs_as` is a `400` on the deploy routes.
- **The host's MCP facet (`/mcp`).** D15: an HTTP verb's response becomes the tool result, with
  `_meta["restact/http-response"]`. A verify-gated verb gets `403 signature-invalid`.
- **The `restact mcp` bridge.** It reads `httpVerb` from discovery and turns a verb's own status of
  400 or more into a tool error with the facet's sentence. A server refusal is
  `application/problem+json`, a type a verb can't declare, so the two can't be confused. A
  redirect's status and `Location` go in `_meta`, not `structuredContent`, so a tool with an output
  schema still validates. A verify-gated verb is not offered as a tool. Its deploy tool passes the
  `runs_as` refusal through as any other `400`.
- **`plugins/` skills.** The deploy cheat-sheets, the script contract and the authoring guide gain
  an HTTP section. The `deploy_verb` description lists the new parameters. The deploy cheat-sheets
  name the `runs_as` rule for `verify=none`. Each token's section is a release gate for that token.
- **Host-side only.** The key cache, the owner cap, the clock rules, the store artifact and the
  release gate change nothing a client sends. A client sees them only as the `503` and boot
  behaviour described above.

## Residual risk

- **The crash window.** A crash between a delivery's commit and the `fdatasync` of its identity lets
  that delivery run once more after the restart. The draft's "anti-replay, not deduplication" note
  already tells a verb to deduplicate on the event's own identifier.
- **Restores.** Restoring an older checkpoint, or a PostgreSQL backup, forgets the identities
  accepted after it was taken. Each such delivery can run once more while its retention lasts.
  Deduplication on the event's identifier covers this, as it covers the crash window.
- **`github` has no timestamp.** Its identities are kept for 72 hours. After that, a captured
  delivery is accepted once more, and again every 72 hours, for as long as the secret is unchanged.
  - GitHub's delivery identifier travels in `X-GitHub-Delivery`, which is not signed, so a verb
    can't deduplicate on it. It deduplicates on signed content, such as the identifiers in the
    payload.
  - Where a sender offers a timestamped scheme, prefer it. The webhook guide says so.
- **Shared secrets.** Routes that share a secret each accept, once, a delivery captured at another.
  Deployment warns (D22).
- **Owners together.** Four owners, each at its cap, fill the host's cap. An operator who hosts many
  untrusted owners lowers the owner cap or raises the host's.
- **Clock skew.** A node whose clock lags by more than 60 seconds can accept a timestamped delivery
  whose identity has already been pruned, so the delivery can run again at that node.
- **Key changes.** A key rotated or deleted directly in the backend, not through the mount, keeps
  verifying on a node for up to 30 seconds. A change through the mount takes effect at once on the
  node that made it, and on the others at their next mismatch or within 30 seconds. While forged
  deliveries hold every resolve permit, a delivery signed with a key just rotated on another node
  can be refused as a mismatch until the cached key expires. The sender's retry then verifies.
- **The cost of a check.** An anonymous sender can make the host compute a MAC over up to 12 MiB per
  request. The semaphore bounds the CPU and the request timeout bounds the wait.
  - Buffering the body is not specific to webhooks. Every `/v1` request may carry 12 MiB, so
    buffered bodies are bounded at `RESTACT_MAX_INFLIGHT` times 12 MiB (3 GiB at the defaults), each
    held at most until the body deadline.
  - With either variable set to `0`, nothing bounds them. A byte budget for buffered bodies would be
    a host-wide change, outside this ADR.
- **Portability.** Because of D7, a verb that deploys on a server that buffers the whole subtree may
  be refused here. The draft does not yet say a server may refuse it. A `verify=none` that omits
  `runs_as` is refused here too, where another server would only warn (D22).
- **Anonymous authority.** A verify-gated verb runs with `anonymous` authority. Anything it writes
  must therefore be writable by `anonymous`, which every other anonymous verb can then use too, or
  the verb must run as its owner. Clearing `verify` from a verb that runs as its owner takes an
  explicit `runs_as` (D22), and keeping the owner's authority draws a warning. The direction after
  the release is a dedicated webhook principal that ACLs can name, so an owner never has to grant
  `anonymous` what a receiver writes.

## References

- `draft-byrd-restact-http-verbs-00` (stackumi/restact), with the core extension points E11 and E12
  and the webhook-scheme registry.
- ADR-0024, ADR-0025, ADR-0036, ADR-0039, ADR-0044, ADR-0046, ADR-0047, ADR-0048, ADR-0050,
  ADR-0052, ADR-0087, ADR-0094, ADR-0116, ADR-0125, ADR-0138, ADR-0146, ADR-0147, ADR-0153.
