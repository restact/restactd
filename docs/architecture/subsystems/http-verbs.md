---
slug: http-verbs
name: 'HTTP-shaped verbs: configuration, deployment, responses and webhook verification'
sources:
  - path: host/src/http_verb/mod.rs
  - path: host/src/http_verb/response.rs
  - path: host/src/http_verb/verify_deploy.rs
  - path: host/src/http_verb/webhook/mod.rs
  - path: host/src/http_verb/webhook/schemes.rs
  - path: host/src/discovery.rs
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

Two strict booleans, `RESTACT_VERB_HTTP_HANDLERS` and `RESTACT_WEBHOOK_VERIFICATION`, default off.
They are staging controls, so docs/configuration.md does not list them yet. Boot reads them and the
lists below into `EnvValues`, and the pure `config_from_values` returns `AppState.http_verbs`, which
is `Some` exactly when the first switch is on; its `webhooks` member is `Some` when both are on and a
secrets mount is open (it is built without seeing the store; on the in-memory store `serve.rs` then refuses boot, ADR-0161 D1). A bad value refuses boot and names the variable. The off state is the host
as it was: the parameters are unknown and no config exists.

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

A code replacement and a rollback copy `http` from the registration (`replace_options`); a profile
deployment states it again, so omitting the parameters declares none and draws a warning.

`verify` and `verify_secret` are parsed by `http_verb::parse_verify` and resolved against the stored
record by `management::resolve_verify`, inside the verb's critical section:

- A verify-gated verb keeps its scheme, reference and whole `http` declaration when a profile
  deployment omits `verify`; `verify=none` clears them, and that deployment declares `http` again or drops it with the warning. Only the owner sets, keeps or clears it
  (`403` otherwise, on a deployment, `PUT :code` and a rollback).
- `verify=none` on a verb that runs as its owner needs a stated `runs_as`.
- `http_verb::check_record` holds the record's invariants and runs from the commit in
  `wasm_exec/deploy.rs`, so every write of the record meets them, `PUT :verb/policy` included. It also
  refuses `http` with `object-cas` and `llm` on a verify-gated verb, keyed on the effective grant.
- `http_verb::verify_deploy::check_secret` runs the secret checks in the draft's order over two
  closures: the deployer's own read of the reference and the backend's resolve.

The deploy response carries `warnings` (always) and the effective `http`.

## The stamp, the off switch and the release gate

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
operation lists the statuses its kind and redirect grant admit (`302` for a function, `303` for an
action) and each declared request header as an optional header parameter.

Each token has a readiness constant (`VERB_HTTP_HANDLER_READY`, `WEBHOOK_VERIFICATION_READY`), both
false, and its switch defaults to it. `release_gate` is a pure function that refuses a switch that is
on, for a token that is not ready, in a release build (no `debug_assertions`); `config_from_env`
calls it once with `!cfg!(debug_assertions)`. `scripts/check-release-gate.sh` is the static half: no
release-artifact Cargo profile sets `debug-assertions`, and a tree holding `wit/http.wit` is not
taggable while the handlers constant is false. The switch variables get a configuration row only when
their constant is true.

The dependent variables are validated whatever the switches say. A valid one with no effect logs
`warning: <VAR> has no effect while RESTACT_VERB_HTTP_HANDLERS is off`.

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
  text. A serialization over 2048 bytes is refused, and so is a path form whose serialization begins
  `//` (a dot segment can leave one).
- **One setter entry.** `validate_header` runs the allowlist, the value characters and the field's
  own rule, and returns the exact value to store. `check_response` returns the stored fields. The
  8192-byte total is checked twice: on the verb's raw values first, before any field is parsed,
  then on the stored values. Every path that emits a header (the engine, the edge, the isolation
  parent) emits the stored value: for `Content-Disposition`, the host's own build; for `Cache-Control`
  and `Content-Language`, the validated text (`Cache-Control` trimmed); for `Location`, the checked
  serialization.
- **Assembled checks.** `check_response` runs every field rule and the cross-field ones: a `204`
  has no body, `Location` comes only with `201`, `302` or `303`, and a `302` or `303` needs both a
  `Location` and a grant.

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
