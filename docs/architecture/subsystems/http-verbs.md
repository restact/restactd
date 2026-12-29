---
slug: http-verbs
name: 'HTTP-shaped verbs: configuration, deployment, responses and webhook verification'
sources:
  - path: host/src/http_verb/mod.rs
  - path: host/src/http_verb/response.rs
  - path: host/src/http_verb/frame.rs
  - path: host/src/http_verb/request.rs
  - path: host/src/query_params.rs
  - path: host/src/invoke.rs
  - path: host/src/server/dispatch.rs
  - path: host/src/wasm_exec.rs
  - path: host/src/store.rs
  - path: host/src/process_exec.rs
  - path: host/src/worker.rs
  - path: examples/http-probe/src/lib.rs
  - path: examples/http-probe/src/ops.rs
  - path: host/src/http_verb/verify_deploy.rs
  - path: host/src/http_verb/webhook/mod.rs
  - path: host/src/http_verb/webhook/schemes.rs
  - path: host/src/http_verb/webhook/account.rs
  - path: host/src/http_verb/webhook/keys.rs
  - path: host/src/http_verb/webhook/verify.rs
  - path: host/src/openapi_doc.rs
  - path: host/src/management.rs
  - path: host/src/wasm_exec/deploy.rs
  - path: host/src/wasm_exec/manage.rs
  - path: host/src/wasm_exec/lifecycle.rs
  - path: host/src/discovery.rs
  - path: host/src/reown.rs
  - path: spec/decisions/0161-http-shaped-verbs-in-the-reference-host.md
---

# HTTP-shaped verbs

An HTTP verb controls its own response status, a small set of header fields and its content type
(ADR-0161). A webhook verb runs only for a request whose signature the host verified first. The
module `host/src/http_verb/` holds the host's side of that contract.

## Switches and the ceiling

Both `RESTACT_VERB_HTTP_HANDLERS` and `RESTACT_WEBHOOK_VERIFICATION` default to on.
They accept strict boolean values (see docs/configuration.md). At startup, the host reads
these switches and the lists below into `EnvValues`. The pure function `config_from_values`
returns `AppState.http_verbs`, which is `Some` exactly when the first switch is on.
Its `webhooks` member is `Some` when both switches are on and there is a source of secrets: the secrets
mount, or an embedder's lookup (`HostBuilder::secret_lookup`).
This step does not inspect the store.

For an in-memory store, `serve.rs` then clears `webhooks` and logs one `warning:` if the
operator left verification unset. If the operator explicitly enabled verification, the host
refuses to start (ADR-0161 D1). Invalid values also prevent startup and the error names the
variable. With HTTP handlers off, the host has no HTTP verb configuration and treats the
parameters as unknown.

- **The ceiling** starts as the draft's 14 reference names (the fields a webhook receiver reads:
  `accept`, `content-type`, `x-hub-signature-256` and the GitHub, Stripe, Slack and Standard
  Webhooks signature and delivery fields). `RESTACT_VERB_HTTP_REQUEST_HEADERS` adds exact,
  lowercased names after them; a name that is not an RFC 9110 token, or is or holds `*`, refuses
  boot. A default that a configured identity header also names leaves the ceiling, so the operator
  is never refused for a name they did not write.
- **The fixed deny** is the draft's credential and proxy-assertion fields, the connection-specific
  fields and every header the host reads identity from. `serve()` passes its resolved
  `TrustedHeaders` and `OidcConfig` to `identity_headers`, which lists each header with the variable
  that names it. It destructures both types field by field with no `..`, so a header that
  authentication starts reading fails to compile until it is added to the deny. A ceiling entry the
  operator writes that names one refuses boot.
- **Redirect origins** (`RESTACT_VERB_HTTP_REDIRECT_ORIGINS`) are `https` origins with no path,
  query, fragment or credentials, stored as the `url` crate serializes them (a default port is
  dropped), so the edge compares them by equality.

## Deployment

`management::deploy_params` is the accepted deploy-parameter list: the core list, plus `http`,
`request_headers`, `http_produces` and `redirects` when `http_verbs` is set, plus `verify` and
`verify_secret` when webhooks are. The strict-parameter check refuses any other name, so a host
without the token refuses them as unknown, and the detail names the feature that would add the
parameter.

`http_verb::declaration` validates the four parameters and returns an `HttpDecl`, which is stored in
`DeploymentRecord.http` and mirrored on `DeployedVerb` and `VerbInfo`:

- `http` takes `true` or `false`; the other three need `http=true`.
- `request_headers` is at most 16 names, each inside the ceiling and off the deny. A name outside
  the ceiling and a name on the deny are refused in the same words, so the refusal does not map
  the deny.
- `http_produces` is at most 16 single media types of at most 256 bytes, in the grammar the
  response setter applies, each kept once, none of them a type only the server writes. The verb's
  core `produces` may not be such a type either.
- `redirects` is `none`, `same-origin` or `listed-origins`, and must be `none` on an accessor name.
- An HTTP verb may not declare a call to a deployed action or a `*:` pattern (`invalid-call-graph`),
  checked in `wasm_exec/deploy.rs` with the other call-graph rules.

A code replacement and a rollback copy `http` from the registration (`replace_options`), as does an override of an inherited verb (`override_options`, which refuses a verify-gated one); a profile
deployment states it again, so omitting the parameters declares none and draws a warning.

`verify` and `verify_secret` are parsed by `http_verb::parse_verify` and resolved against the stored
record by `management::resolve_verify`, inside the verb's critical section:

- A verify-gated verb keeps its scheme, reference and whole `http` declaration when a profile
  deployment omits `verify`; `verify=none` clears them, and that deployment declares `http` again or drops it with the warning. Only the owner sets, keeps or clears it
  (`403` otherwise, on a deployment, `PUT :code` and a rollback). A kept declaration meets the same `produces` and
  import checks as a stated one: the import check runs against it before the lock and again in the commit.
- `verify=none` on a verb that runs as its owner needs a stated `runs_as`.
- `http_verb::check_record` holds the record's invariants and runs from the commit in
  `wasm_exec/deploy.rs`, so every write of the record meets them, `PUT :verb/policy` included. It also
  refuses `http` with `object-cas` and `llm` on a verify-gated verb, keyed on the effective grant.
- `http_verb::verify_deploy::check_secret` runs the secret checks in the draft's order over two
  closures: the deployer's own read of the reference and the backend's resolve.
- Each deploy refusal type carries the parameter that caused it, set where the rule knows it, and
  `http_util::problem_naming` renders `errors[0].source.parameter` for deploys and verb calls. A value kept
  from the stored verb is named only through a parameter the request sent, except the `exec` that `verify`
  needs. `:verb` writes and the data plane render the same refusals without it.

The deploy response carries `warnings` (always) and the effective `http`.

## The stamp, the off switch and the release profile check

The server stamps the tokens a record's shape implies into `requires`: `http_verb::stamped` merges
them with the deployer's own, sorted and without duplicates, so a deployer cannot remove one. It
runs where a record is built or rewritten (`wasm_exec/deploy.rs` for deploy, profile and options
redeploy, code replacement and rollback; `wasm_exec/manage.rs` for a profile write), and again when a
record is loaded into the registry, so a record written without a stamp carries it in memory. The
registry's `requires` is always the union, which the one `requires` check in `invoke_core` reads
(the worker runs the same function), so a stored HTTP verb answers `501 unsupported-feature` on
every path when `verb-http-handler` is not advertised. Discovery advertises the token exactly when
`http_verbs` is `Some`, and `visible_descriptors` leaves out a verb whose `requires` holds an
unadvertised token, which hides it from discovery, `/openapi.json` and `list_verbs`.

Discovery and OpenAPI render the declaration (`discovery.rs`, `openapi_doc.rs`). `service.httpVerbs.requestHeaders`
is the ceiling, sorted and with any denied name filtered out. A verb's descriptor carries `httpVerb`
(`requestHeaders`, `produces` with the verb's own type first, `redirects`), lists `request` and `response`
in `interfaces`, and reports the `-http-handler` world extending its base world (`plugin`,
`plugin-object`, `plugin-object-compose-event`); any other base is reported unchanged. An OpenAPI
operation lists the statuses its kind, redirect grant and, for an accessor, its name admit (`302` for a
function, `303` for an action, never for an accessor; `201` only from `create`; `204` only from `create`,
`update`, `set` and `delete`, as `response::check_status` does), gives `302` and `303` a `Location` header,
and lists each declared request header as an optional header parameter except `Accept`, `Content-Type` and
`Authorization`, which OpenAPI 3.1 ignores.

`scripts/check-release-gate.sh` fails when a release-artifact Cargo profile sets `debug-assertions`, because
`cfg(debug_assertions)` gates the host's environment-driven test seams and a release profile that set it
would ship them.

The dependent variables are validated whatever the switches say. A valid one with no effect logs
`warning: <VAR> has no effect while RESTACT_VERB_HTTP_HANDLERS is off`; the three webhook limits
(`RESTACT_WEBHOOK_MAX_BODY_BYTES` and the two replay caps) decide from whether the host resolved
webhook verification on, and log `warning: <VAR> has no effect while webhook verification is off`.

## Response rules

`response.rs` is pure: it takes the verb's record (kind, accessor name, redirect grant, the
operator's listed origins, the declared content types) and the response a verb assembled, and either
admits it or returns a `Refusal`. It has no executor dependency, so the engine and the edge call the
same functions. A refusal is answered `500 invalid-verb-response`, a registered code in
`host/src/http_util.rs` that no guest can raise (a registration records it as it is), and its
detail names the rule and the field, never the value the verb supplied.

- **Status.** `check_status` applies the baseline by kind (a function has `302`, an action `303`,
  each under a redirect grant), narrows it for the reserved accessor names, and refuses every other
  status with its reason. The detail of a wrong redirect says which of `302`/`303` applies.
- **Header fields.** Only `Content-Disposition`, `Cache-Control`, `Content-Language` and `Location`
  are admitted, each once, as visible ASCII, space and tab, and together at most 8192 bytes counting
  names. `Content-Disposition` is parsed and rebuilt by the host (an RFC 8187 `filename*` carries a
  non-ASCII name), never echoed. `Cache-Control` from a function holds only `no-store` and
  `must-revalidate`.
- **Location.** A path form is checked as text and then resolved with the `url` crate against the
  fixed placeholder origin `https://origin.invalid`, because the text check alone misses what a
  browser's parser does and the resolution alone misses other clients. The absolute form needs the
  `listed-origins` grant and an exact origin match. The value sent is the `url` crate's serialization
  (path, query and fragment for the path form, the whole URL for a listed origin), not the verb's
  text. A value over 2048 bytes is refused (the bound is on the verb's text, not on what it resolves
  to), and so is a path form whose serialization begins `//` (a dot segment can leave one).
  A relative reference (feature `verb-relative-location`, `resolve_relative`) resolves with the same
  crate against the placeholder origin plus a target, the request's path and query: refused when its first
  segment holds `:` (the detail says to begin it with `./`), when the result leaves the origin or when the
  resolved path begins `//`; what is sent is the resolved path, query and fragment. `LocationBase` is
  `None` (a relative value stays refused) or `Target`. The target is the request's own at a route entry's
  root (`HttpEntry::target`) and `route_target(route)` in every other frame: `/act/` plus the route
  percent-encoded, so `?`, `#`, `%` and `\` in an object path cannot start a query, a fragment or an
  escape, and no query. `HttpEntry::frame_target` picks between them for the parent and the engine alike, and
  `invoke.rs` sets the request's target with `with_target`, and `wasm_exec` sets a frame's route target with `with_route` only for an HTTP verb.
- **One setter entry.** `validate_header` runs the allowlist, the value characters and the field's
  own rule, and returns the exact value to store. `check_response` returns the stored fields. The
  8192-byte total is checked twice: on the verb's raw values first, before any field is parsed,
  then on the stored values. Every path that emits a header (the engine, the edge, the isolation
  parent) emits the stored value: for `Content-Disposition`, the host's own build; for `Cache-Control`
  and `Content-Language`, the validated text (`Cache-Control` trimmed); for `Location`, the checked
  and resolved serialization.
- **Assembled checks.** `check_response` runs every field rule and the cross-field ones: a `204`
  has no body, `Location` comes only with `201`, `302` or `303`, and a `302` or `303` needs both a
  `Location` and a grant.

## The root frame

`Executor::invoke_http` is `invoke` plus an explicit `HttpEntry` and an `HttpOutcome` (status, header fields, content type, body)
extracted afterwards. An entry holds the method, a cost account that defaults to the caller's label, and a kind
(`EntryKind` in `frame.rs`): `Route` for a `:verb` request, `Accessor` for data-plane accessor dispatch and `Facet`
for the MCP facet's `call_function` and `call_action`. Only a route entry carries request header fields; an accessor or facet entry
carries the method alone, which is the seam `extract` relies on. Each kind is the root of its frame and sees the
synthetic request. `invoke_http` runs the `invoke` path on each backend, so the refusals, the quota check and
the debit are the ones `invoke` makes; the account changes the key they use, and the guest-log
bucket's and the egress ledger's too. `frame.rs` holds the frame's state.

Under `RESTACT_ISOLATION=process` the parent sends `WireRequest.http_entry`: the method, the entry
kind, the request target (`WireHttpEntry.target`, a route entry's path and query, the query masked byte for byte so no value of it enters a worker), the operator's listed redirect origins, the verified webhook mark (`"verified"`, sent only for a root
delivery that passed steps 1 to 8; the worker takes it from `WireRequest` alone), the cost account (a typed `CostAccount`, which keys the
quota ledger, the guest-log bucket, the egress ledger and the in-flight slot) and the pin, the SHA-256 of the whole resolved
`DeploymentRecord` in canonical JSON, schemas included. The worker takes them from there and never
from its environment. Before any guest code it computes the pin over the record its own store
resolves; on a difference it runs and commits nothing and answers `superseded`, which the parent
serves as `503 unavailable` with `Retry-After: 1` (`InvokeError::Superseded`, the one error that
means the verb never ran; an error return releases the edge's claim). The worker returns the
response its frame assembled as `WireResponse.http` (status, header pairs, content type, and
`WireHttp.location`, the verb's own `Location` text). The parent
never reads the status or an account from the reply: it checks `http` with `check_response` against
the rules of the record it pinned, resolves `location` itself against the unmasked form of the
worker's target (`HttpRun.target`, `HttpEntry::frame_target`; the worker holds the query masked,
`masked_query`) and serves its own result, never the worker's resolved header, serves the checked
fields, serves the pinned record's effective `produces` when the verb set no type, and publishes the worker's
events only when that status is below 400. A
breach is audited `webhook-audit: reason=worker-integrity`, answers `500 invalid-verb-response`,
drops the events and marks the request's outcome unknown (`mark_unknown_outcome`), so the edge
accepts the claim with the unknown marker instead of releasing it, because the worker may have
committed.

The atomic commit marks the outcome unknown when the store faults in a way that may have left rows written. A filesystem batch that rolled back whole is a known failure and leaves it unmarked (store.rs `BatchRolledBack`); a rollback that failed (`BatchTorn`) marks it. The worker reports the mark in its reply's `unknown_outcome`, and its HTTP frame carries the mark out of its own request context.

In process the root frame's request is the entry, whichever kind it is; every other frame, a
lifecycle hook fired inside the call included, sees the synthetic request of its kind. The
thread-local request stays only the tree-wide collector. A frame keeps its first refusal, and a trap
or limit outcome wins over it. Each `response` setter is checked at the call
through `response.rs` and stored on the frame (a repeat call replaces by name); a refused call is
the sticky refusal, and its detail names the call and the rule. When the root returns, the whole
response is checked once more (`HttpFrame::assemble`) and the stored status, header fields and
content type reach `RequestContext`, the one place the edge reads; a trap, a guest error or a
refusal writes nothing. A composed child's setters stay in the child's frame. In a script verb
deployed without `http=true`, any `request` or `response` call traps (`500` `trap`) naming the call and `http=true`;
a Wasm verb cannot hold the interfaces without `http=true` (D6's import check), so its setters are refused `invalid-verb-response` only through the frame rules and never trap. A verb that is not an HTTP verb answers `200` and its bytes.

## The commit, events and composition

`HostState::atomic` (`wasm_exec.rs`, `frame_atomic`) is the one per-frame predicate behind every
buffered-write branch: the executor's consistency level asks for the atomic commit, or the frame
belongs to a verb deployed with `http=true`. An HTTP frame therefore buffers its bound, shared and
foreign writes, including `remove` and `remove-at`, whatever `RESTACT_CONSISTENCY` says, and
commits them together when it returns. A frame whose stored status is 400 or more
(`HttpFrame::discards_commit`) commits nothing, fires no hook and publishes nothing, and its body
is still served. A trap or a returned error discards the same way.

`event.publish` in an HTTP frame is checked at the call and appended to the frame's buffer. A frame
that can publish reserves `S0` with `EventBus::dispatch_mark` and takes `deletion_mark` when it
starts (`FrameMarks`). After a successful commit `ExecCtx::publish_frame_events` asks
`late_verdicts` for each topic, in call order: a deleted topic's events are dropped, a topic whose
`$policy` or `$owner` floor reached `S0` since is dropped with one sequence-0 `gap`, and the rest
are published. A bus that cannot reserve dates the frame at 0, so marked topics fail closed. A
capturing bus (an isolation worker) takes no marks and publishes as is, since the parent dates the
run.

An HTTP frame composes functions only. At run time a compose to an action, or one admitted only by
a `*:` pattern, is refused `forbidden-side-effect` with D7's detail. `set-at-if` or `update-at-if` in an HTTP frame
is refused `unsupported-consistency` with a detail naming the HTTP verb, before any compare;
`object-cas` stays advertised. From a function beneath the frame it is refused as a function's
write.

A frame that is not the entry's root and stored a status of 400 or more fails
(`HttpFrame::failed_outcome`) with the draft's composition table: `400`, `415` and `422` are
`invalid-input`, `403` `forbidden`, `404` and `410` `not-found`, `409` `conflict`, and the message
names the status. The four codes are guest-raisable, so they pass the host-code gate. A status below
400 returns the body, a composed `302` included, and the header fields and content type are dropped.
A hook, schedule or subscription firing runs its verb as such a root (the synthetic request), so the
same failure is its recorded outcome (`lastError.code`, the hook's `not fired` line) in process and
under isolation.

## The edge

A `:verb` route whose deployed verb has an `http` declaration, on a host with `http_verbs` set, takes
`invoke::invoke_http_function` (`GET`) or `invoke_http_action` (`POST`); every other verb keeps the
plain path unchanged. `Prefer: respond-async` is ignored for an HTTP verb. The request context
carries the operator's listed redirect origins, which `frame_rules` hands every frame's `Location`
check.

Accessor dispatch (`server/dispatch.rs`) takes the same two functions for an HTTP verb, passing the
request's own method (`PUT`, `PATCH`, `DELETE`, `POST` or `GET`) as the entry's, so the accessor sees
it from `request.method()`, in process and across `WireRequest.http_entry`. The verb's status and
header fields are the data-plane response, under the accessor subset of the status table, and a
status of 400 or more discards the commit, so the object stays unchanged.

Request header fields are extracted once, at the seam after the record resolves and before the verb runs
(`http_verb/request.rs::extract`). A route entry carries the raw `HeaderMap` with the server's effective
ceiling and deny (`invoke::route_entry`); `HttpEntry::extracted` selects the declared pairs, trimmed, and
refuses a bad byte or a repeated field with `400`, and a name outside the ceiling or on the deny with `501`
(the deny's detail does not name the field). In process the engine does this in `invoke_entered`; under
isolation the parent does it in `HttpRun::new` and ships the pairs in `WireHttpEntry.fields`, which the worker
does not filter again, since the pin fixes the record. Both run it only for a caller the verb's execute policy
admits and a method that matches the kind, so a refusal never discloses a declaration. The entry kind decides
who may carry fields: only `EntryKind::Route` does; an accessor entry and the MCP facet's entry never extract,
and `HttpEntry::from_wire` refuses an unknown kind. The root frame holds the pairs and every other frame none;
`HttpFrame::call_header` answers a declared name from them and any other name with an `invalid-input` that names
the call and `request_headers`. At boot `warn_lowered_ceiling` logs a `warning:` per stored verb whose names the
ceiling no longer holds.

Declared query parameters (ADR-0207) follow the same pattern with one more layer. `query_params.rs` parses the raw query once (`ParsedQuery`, repeats kept in order) and `admit` decides: `input` on a function, a declared name kept, `*` drops the rest, anything else (and `access_token`, a `_` name, `input` on an action) refused as `InvokeError::BadParameter` (`400`, `errors[0].source.parameter`). The request-only names are refused at the top of the invocation arm in `dispatch.rs`; every verb-dependent refusal runs after execute, kind and quota (a policy that could not be decided is refused there too, `503`) through `Executor::query_refusal` in the blocking hop of each path that can answer without running the verb (plain call, the keyed claim hop before the claim and replay, the async start, the verify-gated pipeline before the replay claim), and `HttpEntry::extracted` admits again against the pinned record. A route or accessor entry carries the declared pairs only (`WireHttpEntry.query`); the worker never sees the raw query. `HttpFrame::call_query`/`call_query_all` answer from `FrameRules.request_query`, and only the root frame holds pairs. An accessor entry is admitted the same way.

The `/mcp` facet's `call_function` and `call_action` are the second caller: they build an `HttpEntry` of the facet kind, with no request
header fields, and `http_verb_response` marks the response `HttpVerbResponse` (crate-private) so `mcp_facet.rs`
answers it with the draft's envelope, `structuredContent` `{status, location?, body?}` at every status; a body that
is not UTF-8 has no `body` member and rides base64 in a second content item. Refusals are unmarked.

`http_verb_response` builds the response from the `HttpOutcome`: the verb's status, body and
`Location`, `Content-Language` and `Content-Disposition`, under the host's marking. A function answers
`Cache-Control: private, no-cache` plus the verb's `no-store` or `must-revalidate`, and `Vary:
Authorization` followed by the verb's declared request header names; an action answers `no-store`. A weak `ETag` is emitted for a function's `200` only, the
SHA-256 of the length-prefixed media type, content language, built disposition and body, and
`If-None-Match` and `If-Match` are evaluated only then. The output hardening runs last: when it forces
`attachment` the disposition is rebuilt as `attachment` with the verb's file name. The CORS layer
exposes `Content-Disposition` beside `Location` on every response.

An action under an `Idempotency-Key` holds its claim in the blocking closure, beside the in-flight
slot and the wasm permit (ADR-0161 D21). The stored envelope opens with a format byte: `2` is a
response (status, media type, built header fields, body), stored only below `400`; `3` marks an
unknown outcome; `4` (`ENVELOPE_SCOPED`, ADR-0187) wraps either with the write scope its original ran under, and a
replay sends that scope, not the replaying request's; `5` (`ENVELOPE_REFUSAL`, ADR-0020) is an ordinary verb's
refusal under a declared property's `acl` or `final`, replayed as that error. Anything else, including a legacy envelope on an HTTP route, answers
`500 internal` and is never served. An HTTP verb's error return, status of `400` or more or
refusal releases the claim, and so does an ordinary verb's error other than the one byte `5` stores. A
worker lost without a decodable reply marks the request context (`mark_unknown_outcome`), and the claim is accepted with the unknown
marker: a resend answers `409 conflict` and the verb does not run again. So does a store fault at an atomic commit that may have left rows written (a failed filesystem rollback, a PostgreSQL commit error), which the worker passes on in `unknown_outcome`; a rolled-back batch releases the claim.

## The webhook delivery

- **Pipeline.** `invoke.rs` `verify_gate` finds the verify-gated record of a `POST`, and `webhook_pipeline` runs
  steps 1 to 8 of the draft in order (size, own route, credential, headers, key, MAC, replay claim, webhook
  account); step 9 is the run. Step 7's claim first passes the claim limiter under the owner's webhook account
  (`claim_limiter.rs`): `429` `quota` past the account's share, `503` `unavailable` with `Retry-After: 1` when the limiter
  stays full, both before anything is claimed. Its `Err` is the answer, so a refused delivery never reaches the executor. One
  read-limiter permit (ADR-0175) is taken after step 2 and held across the execute check (step 3) and the
  secret-reference read (step 5), and released before the signature check; a full limiter answers `503` `unavailable`, a
  full anonymous share `429` `quota`, before either read.
  `invoke_http_action` then swaps the principal for the anonymous sender and drops the actor and any
  `Idempotency-Key` (`dispatch.rs` skips parsing one on such a route), and sets the mark.
- **Entry gate.** `invoke_core` refuses a verify-gated verb with `403 forbidden` ("accepts only signed deliveries
  at its own route") unless it is the root of an `invoke_http` call whose entry carries the mark. A composed
  child, a schedule, a subscription and a hook reach it with no mark, and the mark is never read from an HTTP
  request, an environment or a reply.
- **MAC gate.** `verify.rs` `MacGate` bounds step 6 to `max(2, cores / 2)` blocking-pool permits, and one owner
  holds at most half. The permit moves into the blocking task and is dropped before any key refresh, so a refresh
  never holds one.
- **The claim's fate.** The replay claim (`invoke.rs`, the claim guard) lives in the run's blocking closure,
  after `webhook_start` re-stamps it. A status under 400 or an unknown outcome accepts it; a refusal, an error,
  a status of 400 or more, a quota refusal and the pin refusal release it. A request dropped before the closure
  starts releases it through the guard's `Drop`, which spawns a release hop rather than calling the store on the runtime worker, and once it started only the outcome decides, so a disconnect changes nothing.
- **Audit and counters.** `verify::record` records each refusal from step 1 on, except step 3, and each run's
  outcome in `restact.webhook.deliveries` (`scheme`, `outcome`, `reason`) and writes a `webhook-audit:` line on
  `restact.webhook.audit`, naming a reason from the draft's set, or the outcome alone (`unknown`, `released`) when
  none fits. Steps 1 to 4 lines are limited per reason, and the lines past the window are counted in
  `restact.webhook.audit.dropped`. The read limiter's refusal is not a verification refusal: it writes no
  `webhook-audit:` line and does not count in `restact.webhook.deliveries`, and shows only in the invocation
  access log and tracing, when enabled.

## Webhook schemes and the MAC

A delivery is anonymous until its signature verifies, so under authentication it holds the anonymous shares of the
request slots and the body budget from its arrival until its response head (ADR-0170); a full share answers it `429`.

`host/src/http_verb/webhook/schemes.rs` is pure: it knows no executor, store or secrets backend,
so the whole check is unit-testable against the registry's vectors.

- `parse` reads a scheme's header fields in the draft's order: presence, then form, then the
  300-second window either side of the host's clock. It returns the signed content's prefix
  (a scheme's timestamp and message id as received) and the candidate MACs, decoded.
- `decode_key` turns the stored value into key bytes (`standard-webhooks` takes `whsec_` plus
  base64 or base64 alone; the others use the stored bytes) and refuses anything under 16 bytes.
- `verify` computes one HMAC-SHA256 over the prefix and the request content with `ring` and
  compares every candidate in constant time, as HMAC(tag, candidate) against HMAC(tag, tag),
  so a header of many candidates costs no extra pass over the body. It returns the computed MAC,
  the replay identity's input.

A repeated or non-text field is malformed. A signature of a bad form inside a header that
carries the element (Stripe `v1`, Standard Webhooks `v1`) never matches and ends as a mismatch.

## The webhook key cache

`host/src/http_verb/webhook/keys.rs` is the one place a verify key is resolved from the secrets mount
(ADR-0161 D17). `serve()` passes the configured backend through `keys::wrap_for_boot` once and hands the
wrapped backend to both the engine and `AppState`; `AppState.webhook_keys` holds the cache (`None` with no
secrets mount).

- An embedder's lookup never goes through this cache: `secret_lookup.rs` asks it at each delivery.
- An entry is kept by reference and by the `version` the reference names, so a rotated key counts at the next
  delivery on every node.
- A key serves for 30 seconds. A failed or empty resolve is remembered for 5 seconds, for every owner.
- A signature mismatch on a key more than 5 seconds old may force one refresh. A refresh whose resolve fails
  answers a mismatch and spends the same 5-second window as a failed lookup (one memory covers both), so a down
  backend costs one call per reference per window; the cached key keeps serving until its 30 seconds run out.
- Resolves are single-flight per reference, run on the blocking pool detached from the request (a dropped request
  leaves its permit with the resolve and still fills the cache), take one of four host-wide permits, and at most
  one is in flight per owner. A second reference of a busy owner, and a refresh whose owner already has a resolve
  in flight or that finds no free permit, are refused at once as rate-limited; a lookup from another owner waits
  for a permit.
- Invalidation: `secrets::InvalidatingBackend` drops the reference's entry (key and remembered failure) after
  every `put` and `delete` through the wrapped backend, and marks a resolve already in flight so its value is
  neither cached nor served: its waiters, including a lookup or refresh that joined after the write, go round
  once more on a fresh resolve. The mount's data-plane writes are the only writers in the server process. A write
  made in another process is covered by the 30-second lifetime. An expired entry is dropped when a lookup meets
  it, and a once-a-minute task sweeps the rest.
