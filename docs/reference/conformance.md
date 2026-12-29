# Conformance suite

`restact-conformance` is a black-box test runner for REST:ACT servers. It reads a server's discovery document, checks the behavior every server must have, then checks each optional feature the server advertises. Use it to test restactd, or to test a server you are building.

The source is in [`conformance/`](../../conformance/). The suite is the executable form of the requirements in the [REST:ACT specification](https://github.com/restact/restact), and it also serves as the integration test for the reference host.

## Run it against restactd

From a checkout, the script builds the host, the runner and the fixture verbs. By default it runs all [test legs](#what-the-suite-covers), including both executor backends. Set `RESTACT_CONFORMANCE_LEGS` to a comma-separated list such as `inproc,strict` to run a subset, or `all` to run everything.

```sh
./scripts/conformance-test.sh
```

The script starts its own host. If port 8080 is taken, set `RESTACT_TEST_PORT` to a free port. The alias `RESTACT_CONFORMANCE_PORT` takes precedence if both are set. `make conformance` runs the same script.

## Run it against another server

Choose a test server where you can leave objects and verbs behind. Build the runner and point it at that server.

```sh
./scripts/build-examples.sh
(cd examples/netizen && cargo component build --release --target wasm32-wasip2)
cargo build -p restact-conformance
RESTACT_BASE_URL=https://your-server.example \
RESTACT_FIX_DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm \
RESTACT_FIX_WC=examples/word-count/target/wasm32-wasip1/release/word_count.wasm \
RESTACT_FIX_NET=examples/netizen/target/wasm32-wasip2/release/netizen.wasm \
RESTACT_FIX_HTTP=examples/http-probe/target/wasm32-wasip1/release/http_probe.wasm \
RESTACT_FIX_HTTP_QUERY=examples/http-probe-query/target/wasm32-wasip1/release/http_probe_query.wasm \
RESTACT_FIX_OBJPROBE=examples/obj-probe-wscope-sdk/target/wasm32-wasip2/release/obj_probe_wscope_sdk.wasm \
RESTACT_FIX_OBJPROBE_EVENT=examples/obj-probe-sdk/target/wasm32-wasip2/release/obj_probe_sdk.wasm \
RESTACT_FIX_BYTES=examples/bytes-sdk/target/wasm32-wasip2/release/bytes_sdk.wasm \
./target/debug/restact-conformance
```

The runner calls `GET /.well-known/restact` first and exits with status 2 if it cannot reach the server. Without `RESTACT_BASE_URL` it uses `http://127.0.0.1:8080`. An `https` server needs a certificate from a public CA: the runner trusts the Mozilla root certificates built into it, not the system trust store.

You can rerun the suite without resetting the server. Objects and verbs remain after a run. When a check needs a fresh name, it includes the run ID. The runner removes schedules and subscriptions created by the registration checks and grants created by `AUTHZ/DELEG-GRANT-NOT-YOURS` and `AUTHZ/DELEG-PREFIXES-REFUSED` where the server allows it. Replacing a verb from an earlier run may return `200` or `201`. Deploying to a new route returns `201`.

The runner deploys fixture verbs through `POST /act/modules` before it checks anything. A server that deploys verbs some other way can pre-deploy the same verbs, named `conf:*`, and set `RESTACT_CONFORMANCE_NO_SETUP=1`. The `setup` function in [`conformance/src/main.rs`](../../conformance/src/main.rs) lists them. The runner declares a per-verb compute limit (`fuel`) on `conf:slow`; a server that enforces none answers that deploy `501`, and the runner deploys the verb again without the limit. A server that does not advertise `composition` gets the same verbs without their `calls` declarations.

| Variable | Purpose |
|---|---|
| `RESTACT_BASE_URL` | The server to test; the base URL may carry a path prefix. Paths the runner writes are joined to the base as text; `Location` and `service.openapi` are resolved as RFC 3986 references against the request that returned them, so a server behind a prefix must write them with the prefix. Default `http://127.0.0.1:8080`. |
| `RESTACT_CONFORMANCE_TOKEN` | A bearer token for the default client, which deploys the fixtures and drives most checks. |
| `RESTACT_CONFORMANCE_NO_SETUP` | Set to `1` to skip fixture deployment and use verbs already deployed. |
| `RESTACT_FIX_DEMO`, `RESTACT_FIX_WC`, `RESTACT_FIX_NET` | Paths to the fixture components. Each unset `RESTACT_FIX_*` variable falls back to its file in `../share/restact-conformance/fixtures/` next to the runner's binary (the layout of the release tarball); a variable that is set always wins. A check that needs one is skipped, with the reason, if the variable is unset (with no such directory) or the file is unreadable. |
| `RESTACT_FIX_HTTP` | The HTTP-verb probe component (`examples/http-probe`, built by `scripts/build-examples.sh`; the tarball carries it as `http_probe.wasm`), with the same fallback. It imports `types`, `request`, `response`, `compose.invoke` and `object.set` / `object.set-at`, and nothing behind another token (no `event`, no other `object` function), so a server must grant composition and object access as well as advertise `verb-http-handler` to accept it. The `HTTPV-*` checks need it; they are skipped when neither is available. |
| `RESTACT_FIX_HTTP_QUERY` | The query probe (`examples/http-probe-query`, built by `scripts/build-examples.sh`; the tarball carries it as `http_probe_query.wasm`), with the same fallback. It imports `request.method`, `header`, `query` and `query-all`, `response`, `compose.invoke` and `object.set` / `set-at`, and nothing behind another token. The `OPT/HTTPV-QUERY-READ`, `-STAR` and `-FRAMES` checks need it and are skipped, naming the variable, when it is unavailable; `-REFUSE`, `-DEPLOY` and `-DISCOVERY` use `http_probe.wasm`. |
| `RESTACT_FIX_OBJPROBE` | The write-scope probe (`examples/obj-probe-wscope-sdk`, built by `scripts/build-examples.sh`; the tarball carries it as `obj_probe_wscope_sdk.wasm`), with the same fallback. It imports `object.set`, `set-at`, `get` and `get-at` and the ambient `identity`, and nothing behind another token (no `event`, no `get-bytes`), so a server without those tokens still accepts it. Every `OPT/WSCOPE-*` check that drives a Wasm verb needs it, except `OPT/WSCOPE-PUBLISH` and the two set-bytes checks; they are skipped when neither is available. It also serves the component leg of `OBJ/READ-TIER-WRITE-REFUSED`: on a server that advertises `object-data-read` without `object-data-access`, that leg wants the upload refused `403` `disallowed-import`, naming `set` and `set-at`. It needs `caller-identity` and `application/wasm` in `service.acceptedSourceLanguages` too, or the check notes it as not checked. |
| `RESTACT_FIX_OBJPROBE_EVENT` | The object-and-event probe (`examples/obj-probe-sdk`, built by `scripts/build-examples.sh`; the tarball carries it as `obj_probe_sdk.wasm`), with the same fallback. It imports `event`, so only `OPT/WSCOPE-PUBLISH` deploys it; that check is skipped, naming the variable, when it is unavailable. |
| `RESTACT_FIX_BYTES` | The binary-value writer (`examples/bytes-sdk`, built by `scripts/build-examples.sh`; the tarball carries it as `bytes_sdk.wasm`), with the same fallback. The `OPT/WSCOPE-*` checks that write bytes need it and are skipped when it is unavailable. |
| `RESTACT_FIX_COUNTER` | A JavaScript fixture, with the same fallback to `counter.js`. Checks that need it are skipped when neither is available. |
| `RESTACT_CONFORMANCE_ONLY` | A comma-separated list of check-id prefixes. Only checks whose id starts with one of them run. |
| `RESTACT_CONFORMANCE_TIMING` | Set to `1` or `true` to append ` [N ms]` to every check line and list the ten slowest checks after the summary. It times the check's own body; fixture setup isn't counted; a check that didn't run shows 0 ms. The output is unchanged when the variable is unset or has any other value. |
| `RESTACT_CONFORMANCE_NORMALIZED_PATHS` | Set to `1` or `true` when the server's platform normalizes dot segments before the host sees the path. `CORE/ADDR-03` and `CORE/ADDR-04` then probe the deployed `conf:wc` (SKIP if it is not deployed or does not answer 2xx) and accept a dotted path that answers what the clean path answers, or `400 invalid-input`; `CORE/ADDR-05` (a dot name that remains, literal or percent-encoded) still needs `400 invalid-input`. |
| `RESTACT_CONFORMANCE_REQUIRE_FEATURES` | A comma-separated list of feature tokens. A listed feature that the server does not advertise fails instead of being skipped. |

The delegated-schedule checks (`AUTHZ/DELEG-REGISTRATION`, `AUTHZ/DELEG-ELEVATED-DOOR-SCHEDULE`, the schedule leg of `AUTHZ/DELEG-ACTOR`) register their schedules at the server's own minimum interval, which they read from the `400` that a below-floor registration returns ("below the server floor N"; a host that doesn't say gets 10 s), and size each quiet window as that interval plus 6 s. A host with the default floor sees 10 s schedules and 16 s windows. `scripts/conformance-test.sh` starts its hosts with `RESTACT_SCHEDULE_MIN_INTERVAL_SECS=2`. No runner variable sets it. The interval is never below 2 s, even on a host whose floor is lower; a host that accepts a 1 s registration gets the probe as a real schedule, which the runner then deletes. A host whose floor is above about 25 s still times out the fixed `wait_n` and `poll_body` bounds of these checks.

The delegation checks make many grants as one subject. A grant creation (`POST`) or change (`PATCH`) refused with `429` is sent again after its `Retry-After` when that is at most 75 s (1 s when it has none), up to three times. No other request is retried this way.

The authorization checks need one token per subject, signed so the server accepts them. Without a token, the checks that use it are skipped.

| Variable | Subject |
|---|---|
| `RESTACT_TOKEN_ALICE`, `RESTACT_TOKEN_BOB` | `alice` and `bob`. The delegation checks need these literal subjects. |
| `RESTACT_TOKEN_OPERATOR` | The operator named for the re-own checks and the root-scope replace check; for the latter its subject must be a `sub:` entry of the server's `RESTACT_ADMIN_RESET`, else the check skips. |
| `RESTACT_TOKEN_GROUPS` | Subject `gina` with a `groups` claim that includes `builders`. |
| `RESTACT_TOKEN_CLIENT` | A subject that starts with `client:`, for the delegated client-actor checks. |
| `RESTACT_TOKEN_DELEGATED_AUD` | Alice's subject with `aud: ["restact-delegated"]`, validly signed and unexpired. `CORE/RESERVED-DELEG-AUD-01` expects a server that does not advertise `delegated-tokens` to refuse it with `401`; it skips on a server that advertises the feature, or when the variable is unset. |
| `RESTACT_TOKEN_DELEG_REG`, `RESTACT_TOKEN_DELEG_DOOR` | Optional separate owner tokens for the two delegated registration checks. Without them those checks reuse the shared token and wait 61 seconds first, to stay under the grant routes' rate limit of 30 writes per subject per minute. |
| `RESTACT_CONFORMANCE_WEBHOOK_OWNER` | The subject that `RESTACT_CONFORMANCE_TOKEN` names, for the `verifiers` member of the key each `OPT/WEBHOOK-*` check stores at `/secrets`. Without it, or without `secrets-management`, those checks skip. |
| `RESTACT_CONFORMANCE_LLM_PORT` | A free port on `localhost` that the server's configuration lets a connector reach over plain `http`. For `OPT/SECRETS-BIND-CONNECTOR` the runner listens there as the model provider, so it must run on the server's machine; `0` takes any free port, for a server that may reach them all. Without it that check skips, as it does on a server that refuses every completion under process isolation. |

## How checks are gated

Each check has an id, a level and a reference to a section of the specification.

| Level | Meaning |
|---|---|
| Must | The server must behave this way. Every server is checked. |
| Should | A recommendation. A failure is reported as a warning. |
| Optional | Runs only if the server advertises the named feature token. Otherwise it is skipped. |

The core checks cover addressing, verb resolution, the function and action methods, problem-document errors, the three resource limits, and the discovery document itself. Optional checks are tied to the feature tokens in the [features table](features.md): composition, the data plane, conditional requests, async operations, lifecycle hooks, events, schedules, the scripting tiers, delegated tokens, the admin plane and more. A server that advertises nothing optional is checked against the core only.

By default, the suite skips unadvertised features. If you require specific features, use the required feature list above to make their absence a failure.

## Read the results

The runner prints the target and the advertised features to stderr, then one line per check on stdout. Example output, with a made-up failure:

```text
  PASS CORE/METH-03  core §HTTP Method Semantics
  SKIP OPT/ASYNC-02  core §Asynchronous Operations (feature 'async-operations' not advertised)
  FAIL OPT/COMP-03   core §Composition      — status 200 (wanted 508); body=…
```

| Result | Meaning |
|---|---|
| `PASS` | The behavior matched. A check may add a note in parentheses: which of several allowed outcomes the server gave, or a leg it did not run. |
| `FAIL` | A must-level or advertised-feature check did not match. The line gives the status and a body excerpt. |
| `WARN` | A should-level check, or a recommendation inside another check, did not match. |
| `SKIP` | The server does not advertise the feature, or a token or fixture was not supplied. |

The last line summarizes the run, for example `120 passed, 0 failed, 1 warned, 30 skipped`. Scripts can use the exit status to distinguish a failed check from a startup error.

- **0** means no check failed. Skips and warnings do not affect the exit status.
- **1** means at least one check failed.
- **2** means the runner could not start because the server was unreachable, a fixture deployment failed or two checks shared an ID.

The result words are coloured only when stdout is a terminal and `NO_COLOR` is unset or empty, so output piped to a file or another program has no escape codes.

For a harness, `--format json` prints one JSON object per line for each check instead of the table, and nothing else on stdout:

```text
{"id":"CORE/METH-03","result":"PASS","detail":null}
{"id":"OPT/ASYNC-02","result":"SKIP","detail":"feature 'async-operations' not advertised"}
```

`result` is `PASS`, `FAIL`, `WARN` or `SKIP`, and `detail` is the reason, or `null` for a `PASS`, unless the check adds a note: which of several allowed outcomes the server gave, or a leg it did not run. The exit status and stderr are the same as for the table. Treat exit 2 as an error: the list may be empty or the run may be unusable.

The id names the area: `CORE/` for the mandatory core, `OPT/` for an optional feature, and `AUTHZ/` for the authorization checks, which need tokens. A few checks use their own prefix: `ACL/`, `COMPOSE/`, `CONS/`, `DISC/`, `DISCOVERY/`, `IDENT/`, `OPENAPI/`, `REC/` and `REG/`. Each id maps to a section of the specification, so a failing line points at the requirement.

When the base URL carries a path prefix, four more core checks run: `CORE/BASE-01` to `CORE/BASE-04` (discovery at the base, the async `Location`, `service.openapi`, `$links` and `$verbs` references resolving to the base's origin and prefix, no route carrying the prefix, a strict Content-Security-Policy on verb output: `default-src` and `form-action` exactly `'none'`, and any script, worker, object or frame directive `'none'`). `CORE/BASE-03` reads discovery after setup and cannot tell a route that carries the prefix from an object that happens to be named like it. At a root base URL they are not recorded.

## What the suite covers

Every check id maps to one document of the specification, except the few `restactd` rows, which cover reference-host behavior no draft defines. The Notes column lists the main sections, not every one. `--profile core` runs only the checks the core draft defines, requires the core tokens a core server advertises (`query-input`), and fails rather than skips a check gated on one.

| Document | Checks | Notes |
|---|---|---|
| Core (`draft-byrd-restact-protocol-00`) | Yes | Addressing, verb resolution, HTTP method semantics, errors, resource limits, composition, consistency, caller and execution identity, native representation, verb declaration (deployment profile), verb properties, ownership, grammar, the capability model, base URL, the object-data noun, discovery, asynchronous operations and authorization policy. This is the `--profile core` set. |
| Objects | Yes | Declared data properties, object binding, accessor verbs, object listing, object data access, conditional verb management and binary values. |
| Events | Yes | Publishing events, verb subscriptions, triggers and schedules, registration resources and delivery over server-sent events. |
| Delegation | Yes | Delegated tokens, client actors, grants, operator ownership recovery, path-scoped sub-tokens and the provenance facet. They need the per-subject tokens above, so they skip without them. A `PUT` of a secret's value under a delegated token is `delegation-bound`, whether or not the secret exists (`AUTHZ/DELEG-SECRET-VALUE`). |
| HTTP Verbs | Yes | Verb HTTP handlers: request access, status, headers, content type, the commit predicate, and webhook verification schemes. The webhook checks store their keys at `/secrets` and run only in their own leg. |
| restactd's own behavior | A few | Three checks of reference-host behavior that no draft defines yet: admin reset, operations listing, and one event-subscription rule. |
| Connectors | Yes | Secrets at `/secrets` (`OPT/SECRETS-*`, feature `secrets-management`): requests, members, refusals, preconditions, who may do what, the listing, that no code, tool, hook, listing or document reaches a secret, that a webhook deployment needs one the deployer may use, not through `inherited` alone, and that is bound to its route, that a verb's model completion is sent only while the secret names the connector (`OPT/SECRETS-BIND-CONNECTOR`, feature `llm-connector`), and that neither a planted value nor an end of one is in any answer. The checks need the tokens for `alice` and `bob`, make names of their own under a new prefix and delete them. On a server without the feature, `OPT/SECRETS-ABSENT` checks that every request there is `404` `not-found`. The suite does not check a connector used other than for a model completion, a backend that fails, or the audit log, which it cannot set up or see over HTTP, nor that no event is published for a secret, that each delivery of a webhook looks its key up again, or that a secret counts towards its owner's object quota. |
| Presentation | Yes | The view role in discovery (a function whose `produces` is the UI type by type and subtype, a reserved name excluded) and the refusal of an action that declares the UI type. |
| MCP | Yes | These checks cover the server's `/mcp` facet. It must list exactly the six tools with their annotations, refuse a call of the wrong kind before the verb runs, read an operation as its `GET` does and keep it from another principal, reject path-scoped sub-tokens and accept a route with one leading `/`. A tool call with a credential that fails verification must be an HTTP `401` with `WWW-Authenticate` (`AUTHZ/MCP-BADTOKEN-401`), and an anonymous caller refused by policy must get a tool error with one text item equal to its structured content (`AUTHZ/MCP-ANON-TOOL-ERROR`). The text item of a successful object read or function call must hold the response's bytes, and that of a refused object read the same value as the structured content (`OPT/MCP-RESULT-TEXT`, with `data-plane`; its function step also needs a script tier). With `mcp-delegated-tokens`, it must enforce read-only and write grants as over HTTP and refuse a revoked grant's token with an HTTP `401` (`AUTHZ/DELEG-MCP-REVOKE`). Without it, the server must refuse delegated tokens with `403 delegation-bound`. The `restact mcp` bridge has separate black-box tests. |

Failure detail (`OPT/FAILDETAIL-*`, core §Errors): a caller who may not replace a failed verb's code gets no runtime message or position anywhere in the answer, and a caller who may gets `restact_failure`. The checks cover a script error in JavaScript and Python (`-JS`, `-PY`), a trap raised from a script verb (`-TRAP`, which needs `verb-http-handler`, and which does not require the member of the writer), a composed callee (`-COMPOSED`, with `composition` and `javascript-verbs`) and a failed asynchronous operation (`-ASYNC`, with `async-operations`). They need `RESTACT_TOKEN_ALICE` and `RESTACT_TOKEN_BOB`. They do not cover replaced code, lent authority, delegated or narrowed credentials, or the stack frames of other verbs.

The per-check table is `CHECK_DOCS` in [`conformance/src/checkdocs.rs`](../../conformance/src/checkdocs.rs); the runner prints each check's document and section next to its id.

Select legs by name with `RESTACT_CONFORMANCE_LEGS`. Each starts its own host. The last five run on both executor backends.

| Leg | What runs |
|---|---|
| `inproc` | In-process executor with an in-memory store and implicit binding. Run the full suite with HS256 tokens twice on one host, where everything that passed the first time must pass again. Repeat with `--profile core`, then run the core profile on a host with eventing and delegation switched off. |
| `iso` | The same runs with a separate worker process per request, a temporary filesystem store and policy inheritance enabled. The full suite runs once here; `RESTACT_CONFORMANCE_REPEAT_ISO=1` adds the second run, as the nightly CI run does. |
| `objbind` | Strict binding without fixtures. Check object binding, fresh keys, a redeploy by a caller who may not read the object, write authority, cascades and their refusal, ancestor claims and root scope. |
| `strict` | Strict binding with fixtures. Run the core profile, HTTP verb checks and selected checks for object reads, hook code ownership, delegated rollbacks, the refusal of a redeploy (`AUTHZ/REDEPLOY-NONGRANTEE-403`, `AUTHZ/REDEPLOY-NONREADER-409`), and a grantee's rights on another principal's verb (`AUTHZ/REDEPLOY-GRANTEE`, `AUTHZ/REDEPLOY-MANAGE-403`, `OPT/VERB-OWNED-04`, which reach the grantee's write through a rollback here). The in-process run also checks atomic discard, twice on one host. |
| `webhook` | Verify webhooks, check discovery of the supported schemes and run the checks of `/secrets`. |
| `httpoff` | Disable HTTP verbs and check that discovery omits `verb-http-handler`. |
| `identreal` | Run identity checks with disclosure of the real subject enabled. |

Not covered by any leg or check:

- A server other than restactd. The suite is written to run against any server, but only restactd is run against it in this repository.
- PostgreSQL storage, OIDC, a trusted identity header, TLS and connector egress. The legs use the filesystem or in-memory store and HS256 tokens.
- A check that needs a fixture or token that is not supplied is skipped. Without the JavaScript runner's counter fixture the script checks skip, and without the tokens every authorization check skips.
- `OPT/ADMIN-CKPT-01`. No leg advertises `admin-checkpoint`, because none sets `RESTACT_ADMIN_CHECKPOINT` or `RESTACT_CHECKPOINT_INTERVAL_SECS`, so it always skips here.
- A requirement with no observable HTTP behavior, and the validity of OpenAPI documents (see Limits).

## Limits

The suite does not check requirements with no observable HTTP behavior, such as a `GET` never changing state or the use of TLS. It does not validate OpenAPI documents. `python3 openapi/scripts/validate.py` separately checks the `x-restact` extension schema and the example OpenAPI documents in `openapi/examples/`.

## Related

- [Feature flags in discovery](features.md) for the tokens that gate the optional checks.
- [Development setup](../development.md#test) for the other test suites.
- [Contributing](../project/contributing.md) for what a change must pass.
