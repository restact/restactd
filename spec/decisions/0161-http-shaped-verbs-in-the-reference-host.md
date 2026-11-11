---
status: proposed
amends: [24, 25, 36, 44, 46, 50, 87, 94, 147, 153]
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
ships before the public release.

**Amends:** ADR-0024 and ADR-0025 (the runner frame gains a mode), ADR-0036 (an SDK `http`
feature), ADR-0044 (billing of a verified delivery), ADR-0046 (an HTTP frame is always atomic),
ADR-0050 (the replay guard joins the shared state), ADR-0087 and ADR-0094 (a second caller of
`SecretsBackend::resolve`), ADR-0147 (two host codes), ADR-0153 (an HTTP verb's facet result).

**Approvals this design waits on.** The draft fixes the wire. This ADR decides how this host
meets it, and it does not edit the draft. Four parts wait on a maintainer: the `wit/` change set
(the draft's decision 1, ADR-0116), the names (decision 2), replay identities that survive a restart
(decision 5, which D21 assumes), and the x-restact schema members (`httpVerb`, `service.httpVerbs`,
two feature tokens and ten world names).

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
- **One caller of the secrets backend.** Egress resolves a secret in the parent, never in a worker.
  Verification needs a second caller with its own binding member (`verifiers`, not `connectors`).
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
  - Discovery advertises the two tokens from those fields, as it already does for
    `secrets-management` and `mediated-egress`. Every gate below reads the same fields.
  - Webhook verification switched on with no mount is not an error. The token is not advertised, and
    boot logs one line saying why.
- **D2 — Defaults while the feature is built.**
  - Both switches default off until the change that completes their token on both backends. That
    change turns the default on and documents the variable.
  - Until then, the variables are undocumented staging controls that the new black-box suites set.
    A host with the default configuration behaves as the draft requires of a server without the
    token:
    - the new parameters are refused as unknown;
    - an import of `request` or `response` is refused at upload;
    - a stored HTTP verb answers `501` and is left out of discovery and `/openapi.json`.
  - The cost: before release, an operator who sets an undocumented variable gets an incomplete
    feature. A build flag would avoid that, but the black-box suites could not exercise the feature
    before it is finished.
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
    profile deployment declares it again, except `verify`, which only `verify=none` clears.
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
- **D12 — Request header fields.**
  - **The ceiling.** It is the draft's default list plus `RESTACT_VERB_HTTP_REQUEST_HEADERS`, as
    exact names. Boot is refused when a name is on the fixed deny or is not a field-name token.
  - **The fixed deny.** It is the draft's list, plus the configured `RESTACT_TRUSTED_*_HEADER` names
    and the connection-specific fields.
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
  - **Scheme fields.** They are read from the raw `HeaderMap`, whatever the ceiling holds. The
    ceiling only governs what the verb may read.
  - **The MAC.** It is computed with `ring::hmac` and checked with `ring::hmac::verify`, on a
    blocking thread behind a semaphore of `max(2, cores / 2)` permits. The outer request timeout
    bounds the wait for a permit.
  - **The key.** It is resolved on every delivery, with no cache in this version, through
    `SecretsBackend::resolve` into a `SecretValue`. That type moves from `egress.rs` to
    `secrets.rs`, so both callers share the newtype that zeroizes on drop.
  - **The facet.** It runs the same steps with no header fields, so it gets
    `403 signature-invalid` with the reason `missing-header`.
  - **Audit.** Each refusal writes a `webhook-audit:` line with the route, the scheme and one reason
    from the draft's closed set. The line never carries the signature, the key, its length or the
    content.
  - **The body cap.** `RESTACT_WEBHOOK_MAX_BODY_BYTES` (default 12 MiB, and an operator can only
    lower it) is step 1's limit.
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
  - **The interface.** `SharedState` gains `webhook_claim(id, retain_until)` (answering `Claimed`,
    `Accepted`, `InFlight` or `Full`), `webhook_accept(id)` and `webhook_release(id)`.
  - **The identity.** It is the SHA-256 of the route, the reference path and the computed MAC,
    separated by NUL.
  - **Retention.** An identity is kept until the signed timestamp plus 300 seconds, or for 72 hours
    from acceptance under `github`.
  - **Capacity.** `RESTACT_WEBHOOK_REPLAY_MAX` (default 262144) caps the identities kept. At the
    cap a claim answers `Full` (`503`, reason `guard-full`). An unexpired identity is never evicted.
  - **Lapse.** A pending claim lapses after the request timeout plus the maximum verb wall time. With
    the timeout disabled, it lapses after twice the maximum wall time plus 60 seconds.
  - **Mem.** Memory only. A Mem host's deployments don't survive a restart either.
  - **Fs.** Accepted identities go to an append-only file of fixed-size records under
    `<data-dir>/webhook-replay/`, each written with `fdatasync` before the response is sent. The
    file is compacted at boot and when it reaches twice its live size. Pending claims stay in
    memory; the data-directory lock lets a restarted host treat all of them as lapsed.
  - **PostgreSQL.** A new table modelled on `idempotency`. Claims use `INSERT … ON CONFLICT` with
    the lapse folded in, and expired rows go in the existing prune job.
- **D22 — Deploying `verify`.**
  - **When the invariants are checked.** On every write of the record, `PUT …:verb/policy` included.
  - **The `verifiers` member.** It is parsed as `connectors` is. A malformed member lists nothing.
  - **The secret checks.** They run in the draft's order: `secret-not-mount`, `secret-denied`,
    `secret-not-bound`, `secret-too-short`. Because `read` comes before the binding, a deployer who
    may not read a reference learns nothing about its `verifiers` member or whether it exists.
  - **Owner only.** Only the owner sets, keeps or clears `verify`. Anyone else gets `403`.
  - **Warnings.** The deploy response gains `warnings`, an array of strings, for a secret that
    verifies more than one route, `llm=allow` on a verify-gated verb, and `verify=none` on a public
    verb that runs as its owner.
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
- **Cache resolved keys.** A cache saves one backend read per delivery, but it brings invalidation, a
  second place a key lives in memory, and the draft's `rate-limited` path. A file read is cheap next
  to the MAC itself.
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
  `fdatasync` per accepted delivery.
- **Secrets.** `SecretsBackend::resolve` has two callers. Both run only in the parent, and both hold
  the value in `SecretValue`.
- **Runners and the SDK.** They move to the new superset world. A runner is pinned to the host build
  that bakes its hash, so an older host never meets a newer runner in a release.

## Channel reach

- **HTTP API.** Statuses, the four response header fields, request header access, signed deliveries
  and `Restact-Webhook-Replay`, as the draft sets them.
- **The host's MCP facet (`/mcp`).** D15: an HTTP verb's response becomes the tool result, with
  `_meta["restact/http-response"]`. A verify-gated verb gets `403 signature-invalid`.
- **The `restact mcp` bridge.** It reads `httpVerb` from discovery and turns a verb's own status of
  400 or more into a tool error with the facet's sentence. A server refusal is
  `application/problem+json`, a type a verb can't declare, so the two can't be confused. A
  redirect's status and `Location` go in `_meta`, not `structuredContent`, so a tool with an output
  schema still validates. A verify-gated verb is not offered as a tool.
- **`plugins/` skills.** The deploy cheat-sheets, the script contract and the authoring guide gain
  an HTTP section. The `deploy_verb` description lists the new parameters. Each token's section is a
  release gate for that token.

## Residual risk

- **The crash window.** A crash between a delivery's commit and the `fdatasync` of its identity lets
  that delivery run once more after the restart. The draft's "anti-replay, not deduplication" note
  already tells a verb to deduplicate on the event's own identifier.
- **A live checkpoint.** The snapshot copies `webhook-replay.log` after `state/`, so a delivery that commits
  during the copy may be missing from it, and an identity is copied after its effect. A delivery whose
  commit lands before the `state/` copy but whose identity append lands after the log copy is in the
  snapshot without its identity, and a restore lets it run once more. It is the crash window above, taken
  at a copy instead of a crash.
- **Shared secrets.** Routes that share a secret each accept, once, a delivery captured at another.
  Deployment warns (D22).
- **The cost of a check.** An anonymous sender can make the host compute a MAC over up to 12 MiB per
  request. The semaphore bounds the CPU and the request timeout bounds the wait. Each such request
  still holds a connection and its body until then.
- **Portability.** Because of D7, a verb that deploys on a server that buffers the whole subtree may
  be refused here. The draft does not yet say a server may refuse it.
- **Anonymous authority.** A verify-gated verb runs with `anonymous` authority. Anything it writes
  must therefore be writable by `anonymous`, or the verb must run as its owner. An owner who chooses
  `runs_as=owner` and later clears `verify` leaves a public route that runs with the owner's
  authority. Deployment warns.

## References

- `draft-byrd-restact-http-verbs-00` (stackumi/restact), with the core extension points E11 and E12
  and the webhook-scheme registry.
- ADR-0024, ADR-0025, ADR-0036, ADR-0039, ADR-0044, ADR-0045, ADR-0046, ADR-0050, ADR-0052,
  ADR-0087, ADR-0094, ADR-0116, ADR-0138, ADR-0146, ADR-0147, ADR-0153.
