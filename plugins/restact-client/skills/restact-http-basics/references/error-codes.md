# REST:ACT error triage

Errors are RFC 9457 Problem Details (`application/problem+json`) with extension
members `restact_code` (stable machine code) and `restact_verb`. Read `title`/
`detail`/`restact_code` before retrying anything — the body usually names the
exact cause (a JS/Python deploy `422` carries the engine's parse error and line).

## Status → meaning → what to do

| Status | Typical `restact_code` | Meaning | Do this |
|---|---|---|---|
| `400` | `invalid-input`, `invalid-call-graph`, … | bad input: malformed route (a `calls` entry or object path that is not valid UTF-8 or begins with a URI scheme and `://` included), unknown policy matcher, reserved `$`/`@` field, function declaring an action call, an `on` + uppercase name (`onFoo`, a hook name) deployed as a `function` (it must be `kind=action`), oversize `mem_mb`, `request_headers`/`http_produces`/`redirects` without `http=true` or a header name outside the host's ceiling, an `If-Match`/`If-None-Match` on an action or an accessor-served write (`invalid-input`), a `Restact-Write-Scope` that is empty, malformed, over 16 members or names a member a client cannot address, or one sent on a route that does not read it (`invalid-input`) | fix the request; don't retry as-is |
| `401` | — | unauthenticated. Once ANY auth is configured, anonymous callers may not MUTATE (deploy, `:verb` writes, data-plane PUT/PATCH/DELETE) | obtain/pass a bearer token (restact-auth-tokens skill) |
| `403` | `forbidden`, `disallowed-import`, `forbidden-side-effect` | authenticated but denied: policy mismatch (or a subscription topic only a role/group matcher lets you read), not the owner, a wasm upload importing outside the allow-list or something the host does not provide, an undeclared compose edge, or a *function* attempting a write | check `:verb/policy` and ownership; declare `?calls=`; make it an action |
| `403` | `signature-invalid` | a delivery to a `verify` verb: a header field missing, malformed or outside the 300 s window, or the signature does not match; the detail ends in one reason, no `WWW-Authenticate` | check the key, the body bytes and the clock; a resend with a fresh signature is a new delivery |
| `403` | `delegation-bound` | the credential is bound by delegation: a delegated token calling the grants API, the exchange or sub-token minting, a sub-token calling the grants API or the exchange, or the actor of a live grant it has exchanged creating/renewing a grant or minting a sub-token; or a delegated request outside its grant (read-only grant + write, including `invoke_verb` of an action at `/mcp`, decided once the route resolves) | use the subject's own ordinary credential; or widen the grant (`PATCH /v1/tokens/grants/{id}`) |
| `403` | `forbidden` | a sub-token's own confinement: a write, delete or management request, any verb invocation (`obj:verb`, `GET` included), a custom route, an event stream, a metadata read, a path outside its prefix, an endpoint with no object path (listing, operations, schedules, subscriptions, admin), and minting another sub-token | use the minting principal's own credential, or mint a sub-token with the scope you need |
| `403` | `forbidden` | a request under `Restact-Write-Scope`: a write, `event.publish` or object creation outside the scope ("outside this request's write scope"), entering a `runs_as=owner` verb another owner holds, or a typed connector call through a connector the caller does not own; decided from the path, so an absent object answers the same | widen the scope, or call without it; the guest sees an ordinary `forbidden` |
| `403` | `forbidden` | the `Host` is not one the server serves (`RESTACT_ALLOWED_HOSTS`), or a browser cross-origin unsafe request / `/mcp` request from an unlisted origin; the detail names the variable | call by a listed name; non-browser clients send no `Origin` and are unaffected |
| `404` | `verb-not-deployed` | the route resolves to no verb, whoever you are and whatever is stored at the object. A verb that ran never returns this code to its caller (it becomes `not-found`) | verify the route via `restact discover`; deploy the verb |
| `404` | `not-found` | no such object/operation — or a resource you may not see (operations are owner-scoped); `POST /v1/subscriptions` on a topic that is absent or unreadable | verify the route via `restact discover`; check whose token you're using |
| `405` | — | method/taxonomy mismatch: GET on an action, POST on a function, POST on a plain data object, or PATCH on one without an accessor | switch method (the `Allow` header lists the valid ones); functions=GET, actions=POST |
| `408` | — | the request body did not arrive before the body deadline | send it faster, or raise `RESTACT_REQUEST_TIMEOUT_MS` |
| `409` | — | idempotency-key conflict (in flight, a worker lost before it answered under process isolation, or a store fault at the commit when the host can't tell what was written), or strict object-binding: deploying a verb on a missing/foreign object | in flight: repeat with the same key later; outcome unknown: read back the state the call would have changed, and send a new key only if the write is missing (see *Retrying safely*); binding: create/own the object first (`PUT /v1/<obj>`) |
| `409` | `ancestor-claim` | creating an object that sits above another principal's object or verb definition (the guard is on only when the host advertises `ancestor-creation-guard`) | create it under your own path; the owner (or the host operator) creates the parent |
| `412` | — | `If-Match` precondition failed (someone else wrote), or `If-None-Match: *` on an object that already exists | re-GET, re-apply, retry with the fresh ETag |
| `413` | `payload-too-large`, `object-too-large` | module/request body/blob/object over a size cap | shrink it; blob cap and per-object caps are server-configured |
| `414` | — | the request target (path and query) is over 64 KiB, or a proxy in front refused a shorter one; the response has no body. A deploy sends its metadata in the query, so large schemas, `description` or `calls` can reach it | shorten the query; send function `?input=` in the body instead |
| `415` | `unsupported-language` | the host has no runner for that source language | check `service.acceptedSourceLanguages`; a host without the JS/Python runner rejects `text/javascript`/`text/x-python` |
| `415` | `invalid-input` | a non-empty data-plane `PUT` body, on a path no `:update` accessor serves, has no `Content-Type`, a blank or malformed one (a comma anywhere in it, or not `type/subtype`), or any `PUT` has more than one `Content-Type` line | send `application/json` (or a `+json` type) to merge properties, or the value's own media type for a binary value |
| `422` | `invalid-source` | the uploaded JS/Python source failed the deploy-time parse | read `detail` — it names the syntax error; fix and re-upload |
| `429` | — | fuel budget or per-tenant quota (calls/fuel/storage/objects) exhausted, a deploy (or a `:code`/`:policy` write at a new `{id}` instance path) that would create a verb past the owner's verb cap (`quota`, no `Retry-After`; delete a verb to free a slot), a schedule or subscription past the per-tenant registration cap (`quota`, no `Retry-After`; delete one), or too many of the caller's verbs or object reads already executing, or of its in-flight `Idempotency-Key` requests, or past its share of the keyed calls and `respond-async` starts a node is starting (such a call waits 1 s for its own earlier ones first), or of its schedule and subscription creates and deletes, or, under authentication, the share of request slots or body bytes that unauthenticated callers may hold | back off; quotas are cumulative per tenant; the concurrency and share refusals clear when others finish (`Retry-After: 1`; an anonymous request with a bad token can get the share's `429` instead of `401`) |
| `431` | — | the request line plus headers are over 128 KiB or have more than 100 header fields, or a proxy in front refused a smaller head; no body | drop oversized headers or cookies |
| `500` | `internal` | the runner failed while validating your upload (not your source; nothing was stored), or a stored component's first use could not be compiled within the host's compile limits (the same answer repeats for ten minutes); also a stored binary value whose `$blob` reference is dangling or corrupt, the script runner failing at invoke, or another host fault such as a failed task | do not rewrite the source. A failed upload stored nothing, so sending it again is safe; for a first use, tell the operator. Any other `internal` may follow a write: see *Retrying safely* below |
| `500` | `verb-unlinkable` | a stored verb no longer links against this host (an interface it imports was removed or changed); it still shows in discovery and never ran | redeploy the verb against this host, or delete it |
| `500` | `invalid-verb-response` | an HTTP verb (`http=true`) set a response the host refuses: a status outside its table, a header it may not set, a `Location` that leaves the origin, an undeclared content type, or a `handle` result with an unknown key. The detail names the rule and field, never the value; nothing the verb buffered was committed. Under process isolation the same `500` plus `reason=worker-integrity` in the host log means the worker's response failed the parent's re-check (an incident for the operator; a retry with the same `Idempotency-Key` is `409`) | fix the verb; operator: keep the log line and report it |
| `501` | `unsupported-feature` | feature not supported by this host (or disabled: schedules/subscriptions off), or a needed setting is absent (no HS256 secret to issue a token), or an HTTP verb whose `request_headers` the host's ceiling no longer covers (names the field, unless the host now denies it) | gate on `service.features` before using an optional feature |
| `503` | `unavailable` | the store is unreachable or refuses a write, at capacity (e.g. SSE stream cap, the outbound-call concurrency cap, the request-body budget, the node's claim capacity for keyed calls, `respond-async` starts and verified webhook deliveries (waited 1 s; `Retry-After: 1`; nothing was claimed), the blocking-read limit (`RESTACT_MAX_BLOCKING_READS`: a listing, discovery, subscribe, registration list or item read, or schedule or subscription create that waited 1 s; `Retry-After: 1`), the response budget for a large `GET`/`OPTIONS` reply: nothing was done, `Retry-After: 1`; any other method waits for response room and gets `504` past the deadline), an SSE stream whose event log cannot be read, a store failure while a verb's buffered writes commit (under `conditional` a retry can re-apply writes that already landed), too many requests waiting for the identity provider's keys (`Retry-After: 1`), a source upload's syntax check timed out (`Retry-After`; nothing stored, source not judged), a stored component's first use needs more CPU time than the host allows or finds no compile slot free in time (`Retry-After`), a call (or property write) to a verb whose stored code cannot be read (`Retry-After: 1` for a failed read; none when the code is missing or damaged: the owner redeploys or deletes the verb), or every request but the probes, discovery and the reset while the host cannot list its deployments after a failed reset (`Retry-After: 1`) | where the cause says nothing was done or nothing was stored, retry with backoff after `Retry-After`; a store failure on a write or at a verb's commit may have written, so see *Retrying safely* below; do not rewrite the source |
| `504` | — | wall-clock limit hit mid-invocation (sleeping or waiting on a WASI clock counts; a successful result that arrives after the deadline is a `504` too, while an error a guest returns late keeps its own code (a native verb's late result is a `504` whatever it is); a call the verb starts after the deadline takes no effect, and a native verb's `504` is sent when its handler returns), the request deadline (`RESTACT_REQUEST_TIMEOUT_MS`), or a stored component's first use still compiling at the deadline | optimize the verb or raise `?wall_ms=` (server-clamped), and for an action see *Retrying safely* before sending it again; in a call tree the root's `wall_ms` bounds the whole tree, so raise the root's |
| `507` | — | verb exceeded its memory limit; a JS verb also gets it past the runner's 24 MiB script heap or 192 KiB stack (uncatchable: a script that catches the heap failure and returns still gets `507`) | reduce memory use or raise `?mem_mb=` (server-clamped; it does not raise a JS verb's heap) |
| `508` | — | composition cycle / depth / fan-out exceeded | break the cycle; check the declared call graph |

## Retrying safely

A `500`, `503` or `504` can arrive after the write already happened. Retry without checking only when:

- the method is `GET`, `HEAD` or `OPTIONS` (a function call included);
- the answer says nothing ran or nothing was stored (the capacity refusals above that carry `Retry-After`, a failed upload).

Otherwise read back the state the call would have changed, and send it again only if the write is missing.

An `Idempotency-Key` makes a resend safe only when no answer came back (a dropped connection, your own timeout) and you called with a credential: the repeat normally replays the first result, or answers `409` while the first still runs. It does not cover a `500`, `503` or `504` you received: a run that ended in an error normally keeps no result, so a repeat runs the action again (when the host can't tell what was written, the key answers `409` instead). A server may ignore keys, and any server may ignore them from an anonymous caller.

A node at its connection cap, or one whose per-source share the client's address already holds, resets a new connection before any byte, so the client sees a connection error and no status; the request never ran, so retrying later or on another node is safe.

## Script-tier runtime errors

A deployed JS/Python verb that throws/raises at invoke returns `script-error`
with the exception message in `detail` (source location included). That text is
caller-visible by design — treat it as the debugging channel. A JS verb that
exhausts the script heap is `507` `memory-limit`, not `script-error`; Python's
heap limit still raises `MemoryError`, a `422` `script-error`.

A verb may raise only `invalid-input`, `forbidden`, `not-found` and `conflict` (plus codes of its own).
Any other host-reserved code it returns (`unauthorized`, `quota`, `cpu-budget`, `timeout`, `egress-*`)
answers `422` `invalid-input` naming the attempted code, with no `WWW-Authenticate` or `Retry-After`;
only a refusal the host itself raised in the same request keeps its status and headers.

## Decoding quickly

On a server error, `restact` prints `restact: <restact_code, else title> (HTTP <status>): <detail>`; with `--json` the whole problem is in `error.problem`.
Raw curl equivalent:

```sh
curl -gsS -X POST --data-binary 'in' "$BASE/v1/obj:action" | python3 -m json.tool
```
