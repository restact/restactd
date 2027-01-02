# Conformance suite

Use `restact-conformance` to check how a REST:ACT server responds to HTTP requests.
It works with any implementation and also runs as the reference host's integration
suite. Each result identifies the rule it tests.

**Use a test server.** The suite deploys verbs, writes objects and leaves some of
them behind. The Run section covers both a local checkout and a server you already
have running.

## How it works

1. The runner reads the server's `/.well-known/restact` discovery document.
2. It checks the mandatory core and the optional features the server advertises.
   By default, it skips checks for unadvertised features
   ([ADR-0015](https://github.com/restact/restactd/blob/main/spec/decisions/0015-conformance-minimal-core.md)).
3. It reports `PASS`, `FAIL`, `WARN` (a `SHOULD` recommendation) or `SKIP` for each check.
   Any failure gives the run a nonzero exit code. Read the reason for each skip.
   Even an advertised feature can go untested if a fixture or token is missing.

Each check has an id and a label of the form `<document> §<section>`. The document is one of `core`,
`objects`, `events`, `delegation`, `connectors`, `presentation`, `http-verbs` or `mcp` (the split drafts,
`draft-byrd-restact-<document>-00`), and the section is a heading of it. For example `CORE/METH-03`
is `core §HTTP Method Semantics` (a GET on an action is `405`), `OPT/COMP-03` is `core §Composition`
(a cycle is `508 composition-cycle`), `OPT/OBJLIST-01` is `objects §Object collection listing` and
`AUTHZ/DELEG-EXCHANGE` is `delegation §Delegated tokens`. The table that maps every id to its
document and section is `CHECK_DOCS` in `conformance/src/checkdocs.rs`; the label is derived from it.
The label, not the id prefix, names the defining document. `OPT/` marks a token-gated check and
some of them are core rules (`OPT/EVENT-RESERVED-NAMES`, `OPT/HOOKNAME-01`). Extension checks without
the prefix are `AUTHZ/DELEG-*`, `REG/*` and `DISCOVERY/SUBTOKEN-EMPTY`. Checks that moved to an
extension and carry `OPT/` include `OPT/EVENT-PURE-PUBLISH`, `OPT/OBJBIND-TOKEN` and
`OPT/OBJBIND-IMPLICIT-DELETE`.

## Base URL with a path prefix

If `RESTACT_BASE_URL` includes a path such as `/restact`, the runner adds four
checks. It omits them from the report when the server runs at the root.

- `CORE/BASE-01` checks that discovery works at the base URL.
- `CORE/BASE-02` resolves the `Location` of an async 202, `service.openapi` and the
  `$links` and `$verbs` of an object the runner writes. Under RFC 3986, each URL
  must keep the base's origin and path prefix.
- `CORE/BASE-03` checks that no discovery `route` includes the prefix.
- `CORE/BASE-04` checks for a strict Content-Security-Policy on verb output.

## Profiles

Use `restact-conformance --profile core` to run just the checks defined by `core`.

- The runner omits extension checks (`objects`, `events`, `delegation` and others)
  from both the run and the report.
- The server must advertise every core token (`query-input` in the registry's
  "Core tokens" table). A missing core token fails the run. The runner still
  exercises the checks that depend on it.
- Other tokens still control which checks run.
- A `restactd §<token>` label marks reference host behavior that no draft defines yet.
  The core profile excludes those checks.

Two core checks (`CORE/RESERVED-READSET-01`, `CORE/RESERVED-DELEG-AUD-01`) assert the reserved names:
a server that does not advertise `targeted-invalidation` emits neither `Restact-Read-Set` header, and
one that does not advertise `delegated-tokens` refuses with `401` a bearer whose `aud` contains
`restact-delegated` (token in `RESTACT_TOKEN_DELEGATED_AUD`). Each skips on a server that advertises
the feature. `scripts/conformance-test.sh` also runs `--profile core` on a host with eventing and
delegation off (a core-minimal host), on both executor backends, and requires both to PASS there.

`RESTACT_CONFORMANCE_FORCE_FEATURES=a,b` treats those tokens as advertised, so the checks gated on them run against a server that does not advertise them yet (a check written ahead of its implementation fails on its behaviour, not on the missing token).

The run lists each check it ran, and the exit code is non-zero on any failure. An unknown profile,
format or flag is a usage error: the runner exits 2, naming the text, before it sends any request. Without
`--profile` every check runs, each gated on discovery.

## Output

The default table has one row per check and a summary. The runner uses color
only when stdout is a terminal and `NO_COLOR` is unset or empty.

For machine-readable output, use `--format json`. The runner writes one JSON
object per check and nothing else to stdout.

```json
{"id":"CORE/DISC-03","result":"PASS","detail":null}
{"id":"OPT/VND-01","result":"SKIP","detail":"feature 'verb-not-deployed' not advertised"}
```

Each `result` is `PASS`, `FAIL`, `WARN` or `SKIP`. Look in `detail` for the reason.
On success it is usually `null`. A `PASS` can include a note about which allowed
outcome the server returned or which part of a check the runner skipped.
Both formats use the same exit codes and stderr. Only the table supports
`RESTACT_CONFORMANCE_TIMING`.

## Coverage

- **Core:** addressing grammar + `404` resolution; **verb resolution** up the hierarchy, `{id}`
  bound-verb patterns, a literal entity definition overriding a same-depth `{id}` wildcard
  deterministically on every call ([ADR-0029](https://github.com/restact/restactd/blob/main/spec/decisions/0029-resolution-most-specific-match.md)),
  and unbound `/:verb` at the root; the function/action method taxonomy (`405`
  on mismatch); a new object path or verb route that holds a control, format or blank character, or a space at the
  edge of a segment, is `400 invalid-input` and creates nothing, while a Persian word with U+200C is accepted
  (`CORE/ADDR-07`); RFC 9457 Problem Details shape; the required resource limits (wall-clock `504`,
  memory `507`); discovery + `OPTIONS` + descriptor `kind`/`binding` vocabulary.
- **Core:** discovery document shape + a valid consistency level.
- **Idempotency-Key** (`REC/IDEM-01`): a server that honours the key replays the original result
  (or refuses the changed payload with `422`); one that re-executes fails, except with no `RESTACT_CONFORMANCE_TOKEN`, where it skips, since a server may ignore an anonymous key.
- **Keyed asynchronous repeats** (`OPT/IDEM-ASYNC`): a `Prefer: respond-async` repeat under the same key
  returns the original result and does not run the action again, under the same operation name or another one;
  a repeat with another body may be refused `422`. It skips with no `RESTACT_CONFORMANCE_TOKEN`, when the
  server answers synchronously, and when it cannot tell: a `429`, `503` or `504`, an operation still running
  after 30 s or ended in one of those errors, an operation evicted before its result could be compared, or a
  direct `200` that differs from the operation's result, since the draft fixes no common form. A second run
  fails in every case.
- **Single rules:** an unknown deploy parameter is refused and deploys nothing (`OPT/DEPLOY-UNKNOWN-PARAM`; a
  missing `errors` entry is a warning); an upload without `kind` is refused and deploys nothing, for a new verb and
  over a deployed one (`OPT/DEPLOY-KIND-REQUIRED`); an upload without `lang` is in the language of its
  `Content-Type`, and one with neither is refused `415` and deploys nothing (`OPT/DEPLOY-LANGUAGE`, whose script
  leg needs `text/javascript` in `acceptedSourceLanguages`); a verb property refuses and names a query parameter nobody defined
  (`CORE/VPROP-QUERY`: a `GET` of each property whose `OPTIONS` lists it and that answers `200`, and, with
  `code-management` and `verb-reference-deployment`, where `OPTIONS` lists them, the `PUT` of a verb's policy, which
  must stay as it was where it can be read, and the `DELETE` of its code, after which the verb must still run; a
  missing `errors` entry is a warning); on the verb-property plane `%7Bid%7D` names the wildcard
  (`OPT/WILDCARD-PROP-01`) and elsewhere an object named `{id}` is an ordinary object
  (`CORE/WILDCARD-NAME-01`); a hook→write→hook chain ends (`OPT/HOOK-CHAIN-BOUND`: its count stays still for 10 s; one still firing
  after 30 s fails above 256 firings and skips at or below, and reads refused `429` skip it); under strict
  binding an object `DELETE` needs the authority a direct delete of each bound verb needs
  (`AUTHZ/CASCADE-PARITY`, with the two-subject tokens). The last and the wildcard check skip when
  `OPTIONS` on a verb's `policy` or `code` answers `404`, or shows no `PUT` on `policy` or no `DELETE` on `code`;
  `AUTHZ/CASCADE-PARITY` also when it shows no `GET` on `policy`.
- **Refusing the cascade** (feature `delete-refuse-cascade`): `?_cascade=refuse` on an object `DELETE` is refused
  while a verb would go with the object, another value is `400`, and on the `DELETE` of a verb's code any value is
  `400` and the verb stays (`OPT/DELETE-REFUSE-CASCADE`); it changes no answer to a caller already refused (`AUTHZ/CASCADE-REFUSE-PARITY`, with the two-subject tokens).
- **Repeats of a running request** (`OPT/IDEM-IN-FLIGHT`, `OPT/WEBHOOK-IN-FLIGHT`): a repeat under the key
  of a request still running does not execute; it waits, or is refused `409` `request-in-flight` with
  `Retry-After`. A second delivery of a signed webhook still running is refused that way at once, so a
  server that holds it for more than 10 seconds fails. Both hold a run open with a JavaScript verb and skip
  without that tier. With no `RESTACT_CONFORMANCE_TOKEN`, `OPT/IDEM-IN-FLIGHT` skips when the server ignores
  the anonymous caller's key. The webhook check also needs `secrets-management`, to store
  its key, and `RESTACT_CONFORMANCE_WEBHOOK_OWNER`.
- **`SHOULD`:** a compute limit in a deterministic
  unit answers a runaway loop with `429 cpu-budget` (`CORE/LIM-02`). A server with no per-verb compute
  limit answers the setup's `fuel` declaration with `501`, and the setup deploys that fixture
  again without it.
- **Authorization** (when test tokens are configured): an owner-only verb admits its owner (`200`),
  refuses an anonymous caller (`401`) and a non-owner (`403`), and rejects an invalid token (`401`).
- **Optional (feature-gated):** composition (declared-edge, undeclared `403`, all three bounds —
  cycle / depth / fan-out → `508`, a shared budget that ends a runaway callee at the compute or the
  wall-clock limit, limited calls (`OPT/COMPLIMIT-*`), wildcard targets, runs-as-owner); capability
  denial (`403 disallowed-import`); the code/policy/meta management plane (read/replace code, read/
  replace policy), per-property `OPTIONS` Allow sets, `415`, oversized-upload `413`, and the code
  DELETE round-trip; conditional requests (`If-None-Match` → `304`, `If-Match` → `412`); async
  operations (`202`/poll/cancel); the data plane (object listing, declared data properties,
  property inheritance, object policy, object binding); the JavaScript and Python tiers; lifecycle
  hooks, event publish, and schedules and subscriptions; the atomic consistency level; the
  discovery-advertised OpenAPI document (`service.openapi` + `GET /openapi.json`, `openapi-document`).
  Four rules of their own: `PUT`, `PATCH` and `DELETE` at a verb's address are refused and run nothing
  (`CORE/METH-09`); a prefix longer than a server's path limit lists and queries nothing without a refusal
  (`OPT/OBJLIST-PREFIX-02`, `OPT/OBJQUERY-PREFIX-02`); a secret's `connectors` and `verifiers` come
  only from what it stores (`OPT/SECRETS-LISTS-*`); and an MCP result of
  a verb that declares no media type is text, not structured content (`OPT/MCP-RESULT-UNDECLARED`).
  Also covered: delegated tokens and client actors (`AUTHZ/DELEG-*`); verb subscriptions
  (`AUTHZ/SUBREG-*`, `AUTHZ/SUBDELIVER-*`); the admin plane (`OPT/ADMIN-*`: re-own, reset, checkpoint);
  caller identity (groups, invoker, actor); object query, provenance, `readers:`/`prop:` matchers,
  verb-private-default, verb conditional requests, operations listing, query input and atomic
  conditional writes. Event and hook integrity: reserved event names (`OPT/EVENT-RESERVED-NAMES`), the
  name and payload rules (`OPT/EVENT-NAME-RULE`, `OPT/EVENT-PAYLOAD-OBJECT`), the server-set
  `$publisher` stamp on the stream and in subscription deliveries (`OPT/EVENT-PUBLISHER-*`,
  `REG/SUBSCRIPTION-PUBLISHER`), the `gap` frame (`OPT/EVENT-GAP-*`), ephemeral
  events (`OPT/EVENT-EPHEMERAL-*`), and the lifecycle hook read
  gate (`OPT/HOOK-READ-GATE`). Failure detail (`OPT/FAILDETAIL-*`, with the two-subject tokens): the runtime's
  message and position reach only a caller who may replace the failed verb's code, for script errors,
  traps, composed callees and asynchronous operations. `conformance/src/main.rs` names every check id and `conformance/src/checkdocs.rs` maps it to its document, and a run prints each check it
  runs or skips with its outcome.

## Run

**Test the reference host.** From the repository root, run the following command.

```sh
./scripts/conformance-test.sh
```

The script builds the host, runner and fixtures. It runs the suite against both
the in-process executor and the process-isolation worker
([ADR-0019](https://github.com/restact/restactd/blob/main/spec/decisions/0019-process-isolation-backend.md)).

To run it against a host on PostgreSQL, name the `postgres` leg and give the script an admin URL on a PostgreSQL server.
The script creates a database for each host it starts and drops it afterwards.

```sh
RESTACT_CONFORMANCE_LEGS=postgres RESTACT_DATABASE_URL=postgres://postgres:restact@127.0.0.1:5433/restact ./scripts/conformance-test.sh
```

**Test another server.** Run the conformance binary with these settings.

- Set `RESTACT_BASE_URL` to the server address. A prefix such as `https://h.example/restact`
  works. The runner appends its own paths to the base and resolves `Location` and
  `service.openapi` as RFC 3986 references. The server must preserve the prefix in those URLs.
- Set `RESTACT_CONFORMANCE_TOKEN` to a bearer token if the server requires one.
  The runner deploys its fixtures by default. If you already deployed the `conf:*`
  fixtures, set `RESTACT_CONFORMANCE_NO_SETUP=1` to skip initial setup. Individual
  checks can still deploy verbs and write or delete data.
- Set `RESTACT_CONFORMANCE_REQUIRE_FEATURES=a,b` to fail the run if the server
  omits any listed feature from discovery.

**Repeat a run.** You can reuse the server without resetting it. Checks that need
fresh objects or verbs include a run ID in their names. The runner tries to remove
the schedules and subscriptions it registered and the grants it created for
`AUTHZ/DELEG-GRANT-NOT-YOURS` and `AUTHZ/DELEG-PREFIXES-REFUSED`. A replacement
deploy may return `200` or `201`. A new route must return `201`. The script runs
the full suite twice on the same host for `inproc`. To repeat the `iso` run too,
set `RESTACT_CONFORMANCE_REPEAT_ISO=1`.

**Authorization checks.** The runner skips checks that lack the necessary tokens.

| Token | When to supply it |
|---|---|
| `RESTACT_TOKEN_ALICE` and `RESTACT_TOKEN_BOB` | Use two distinct subjects for authorization tests. Delegation requires the literal subjects `alice` and `bob`. |
| `RESTACT_TOKEN_OPERATOR` | Enables re-own checks. The root-scope replace check also requires the subject to appear as a `sub:` entry in the server's `RESTACT_ADMIN_RESET`. |
| `RESTACT_TOKEN_GROUPS` | Group, delegation and subscription checks need subject `gina` with a `groups` claim containing `builders`. |
| `RESTACT_TOKEN_CLIENT` | Enables delegated client-actor checks. |
| `RESTACT_TOKEN_DELEGATED_AUD` | Use alice with `aud: ["restact-delegated"]` for `CORE/RESERVED-DELEG-AUD-01`. |

If a grant creation or change returns `429`, the runner retries up to three times,
waiting for `Retry-After` (at most 75 s). Without `RESTACT_CONFORMANCE_TOKEN`,
ASYNC-01..03 skip when the server declines `Prefer: respond-async` for the anonymous
principal. `REC/IDEM-01` skips when the server ignores an anonymous caller's
`Idempotency-Key`.

**CORS.** Set `RESTACT_CONFORMANCE_CORS_ORIGIN` to an origin the server allows.
`CORE/CORS-01` checks the preflight response and the allowed and exposed headers.
A missing `Access-Control-Allow-Origin` fails the check. If you leave the variable
unset, the runner skips it.

**Fixtures.**

Each unset `RESTACT_FIX_*` variable (including `RESTACT_FIX_COUNTER`) falls back to its file in
`../share/restact-conformance/fixtures/` next to the runner's binary (the release tarball layout); a variable
that is set always wins.
A wasm fixture path (`RESTACT_FIX_DEMO`, `RESTACT_FIX_WC`, `RESTACT_FIX_NET`, `RESTACT_FIX_HTTP`, `RESTACT_FIX_HTTP_QUERY`, `RESTACT_FIX_OBJPROBE`,
`RESTACT_FIX_OBJPROBE_EVENT`, `RESTACT_FIX_BYTES`) that is unset or unreadable makes the checks needing it SKIP, naming the
variable, and the run continues. `RESTACT_FIX_OBJPROBE` (the write-scope probe, `obj_probe_wscope_sdk.wasm`) serves the component leg of
`OBJ/READ-TIER-WRITE-REFUSED` (below) and every
`OPT/WSCOPE-*` check that drives a Wasm verb except `OPT/WSCOPE-PUBLISH`, which reads `RESTACT_FIX_OBJPROBE_EVENT`
(`obj_probe_sdk.wasm`, the probe that imports `event`), and `OPT/WSCOPE-SETBYTES` and `-SETBYTESAT`, which read
`RESTACT_FIX_BYTES` (`bytes_sdk.wasm`); `RESTACT_FIX_HTTP` is `http_probe.wasm`. `RESTACT_FIX_HTTP_QUERY` (`http_probe_query.wasm`: the probe plus `request.query` and `query-all`, and no other gated import) serves the `OPT/HTTPV-QUERY-*` checks that read a parameter (`READ`, `STAR`, `FRAMES`), which SKIP, naming the variable, when it is unavailable; it is separate so that `http_probe.wasm` stays deployable on a server without `verb-http-query`. The refusal, deploy and discovery checks use `http_probe.wasm`. An empty `verbs[]` in discovery is compliant.
`OBJ/READ-TIER-WRITE-REFUSED` runs against a server that advertises `object-data-read` without
`object-data-access`. Its component leg uploads the write-scope probe and wants `403` `disallowed-import`
with `set` and `set-at` named in the detail. That leg also needs `caller-identity`, `application/wasm` in
`service.acceptedSourceLanguages` and `RESTACT_FIX_OBJPROBE`, or the check notes it as not checked. It runs
without a JavaScript tier.

**Timing.** `RESTACT_CONFORMANCE_TIMING=1` (or `true`) appends ` [N ms]` to every check line and prints the ten slowest
checks after the summary. It times the check's own body; fixture setup isn't counted; a check that didn't run
shows 0 ms. The output is unchanged when the variable is unset or has any other value.

**Path normalization.** Dot-segment checks (`CORE/ADDR-03` to `-05`) send `.` and `..` segments, literal and percent-encoded, unnormalized, and expect `400 invalid-input`. Set `RESTACT_CONFORMANCE_NORMALIZED_PATHS=1` for a server whose platform normalizes the path first: `ADDR-03` and `-04` then probe the deployed `conf:wc` (they SKIP when it is not deployed or does not answer 2xx) and pass when each dotted path answers what the clean path answers, or `400 invalid-input`. `ADDR-05` sends a dot name that remains, literal or percent-encoded (`..:noise`, `%2E%2E:noise`, `%2e:noise`), and needs `400 invalid-input` in both modes.

**Schedules.** The delegated-schedule checks (`AUTHZ/DELEG-REGISTRATION`, `AUTHZ/DELEG-ELEVATED-DOOR-SCHEDULE`, the schedule leg of `AUTHZ/DELEG-ACTOR`) register their schedules at the server's own minimum interval, which they read from the `400` a below-floor registration returns ("below the server floor N"; a host that doesn't say gets 10 s), and size every quiet window as that interval plus 6 s. A stock host (floor 10 s) therefore sees 10 s schedules and 16 s windows; `scripts/conformance-test.sh` starts its hosts with `RESTACT_SCHEDULE_MIN_INTERVAL_SECS=2`. There is no variable for it. The interval is never below 2 s, even on a host whose floor is lower; a host that accepts a 1 s registration gets the probe as a real schedule, which the runner then deletes. A host whose floor is above about 25 s still times out the fixed `wait_n` and `poll_body` bounds of these checks.

**Object binding.** Against a server whose discovery document reports `objectBinding` `strict`, the runner creates the object a verb route hangs from (its literal prefix before the first `{id}` segment) before each deploy, as the deploying principal: it reads the object and, on a `404`, creates it with a create-only `PUT` of `{}` (`If-None-Match: *`), so a check measures its own behaviour and not the `409 object-binding` of an absent object. The checks that assert the binding refusals (`OPT/OBJBIND-*`, `OPT/DELETE-REFUSE-*`, `AUTHZ/FRESHKEY-*`, `AUTHZ/REDEPLOY-NONREADER-*`, `AUTHZ/WRITE-AUTHORITY-*`, `AUTHZ/CASCADE-*`, `AUTHZ/ANCESTOR-CLAIM*`, `AUTHZ/ROOT-SCOPE-*`) are exempt, since the absent object is what they measure. `AUTHZ/REDEPLOY-NONREADER-409` (needs `object-policy`) deploys as bob over alice's verb on an object bob may not read, rolls it back where the server serves a rollback, and compares each answer with that of a path that holds no object; `AUTHZ/REDEPLOY-NONGRANTEE-403` does the same deploy on an object bob may read. Under `strict`, `AUTHZ/REDEPLOY-GRANTEE`, `AUTHZ/REDEPLOY-MANAGE-403` and `OPT/VERB-OWNED-04` run a coupled variant, because a non-owner cannot deploy onto another principal's object: alice shares the object with bob through its `$policy`, and bob's write to her verb is a rollback. All three need `RESTACT_TOKEN_ALICE`, `RESTACT_TOKEN_BOB`, `code-management` and `object-policy`; `AUTHZ/REDEPLOY-GRANTEE` and `OPT/VERB-OWNED-04` also need `verb-history` (and the latter `verb-owned-by-caller`), and a missing token skips the check. The runner asks the verb's properties by `OPTIONS` first: a server whose `history`, `rollback` or `code` (`PUT`) property is missing also skips those two, a missing `policy` (`GET`, `PUT`) skips all three, and a missing `code` `DELETE` skips `AUTHZ/REDEPLOY-MANAGE-403`. Without `verb-history` or one of those properties, `AUTHZ/REDEPLOY-MANAGE-403` still runs and notes that its control did not. Two others run a coupled variant, since the object gate refuses a non-owner's deploy before the rule they measure: `AUTHZ/HOOK-CODE-OWNER-ONLY` compares bob's rollback of the hook (`403`, rollback being exempt from the object gate) with his rollback of a plain verb (`200` or `204`), and skips where the server has no rollback (under either binding it also skips where `OPTIONS` shows no `PUT` on the hook's `policy` or `code`), and `AUTHZ/DELEG-ROLLBACK-RESTAMP` makes the groups principal the owner of the anchor and the verb, with bob as its delegate, and checks the stamp on the delegate's own rollback; the stamp re-applied after another principal's rollback is checked only under `implicit`. A leading-wildcard route has no anchor to create. Under `implicit`, or with no `objectBinding`, nothing is created.

**Select checks.** `RESTACT_CONFORMANCE_ONLY=OPT/OBJBIND,AUTHZ/FRESHKEY` runs only the checks whose
id starts with one of the comma-separated prefixes (the coupled-binding legs of the script use it). The
coupled-binding items are `OPT/OBJBIND-*` (including `OPT/OBJBIND-TOKEN` and `OPT/OBJBIND-IMPLICIT-DELETE`), `OPT/DELETE-REFUSE-CASCADE`, `AUTHZ/FRESHKEY-*`,
`AUTHZ/WRITE-AUTHORITY-OWNER-403`, `AUTHZ/CASCADE-FAILCLOSED`, `AUTHZ/CASCADE-PARITY`, `AUTHZ/CASCADE-REFUSE-PARITY`, `AUTHZ/ANCESTOR-CLAIM*`, `AUTHZ/ROOT-SCOPE-*`; the replacement-authorization items are `AUTHZ/REDEPLOY-*`; the verb
description item is `OPT/VERB-DESCRIPTION`; the verb-schema items are `OPT/VERB-SCHEMAS-01` (round trip), `OPT/VERB-SCHEMAS-02` (refusals) and `OPT/VERB-SCHEMAS-03` (the portable floor), gated on `verb-schemas`; the accessor items are `OPT/ACCESSOR-*`. The secrets items are `OPT/SECRETS-*` and
`AUTHZ/DELEG-SECRET-VALUE`, gated on `secrets-management`; `OPT/SECRETS-ABSENT` runs on a server without it. `OPT/SECRETS-BIND-CONNECTOR` also needs `llm-connector` and `RESTACT_CONFORMANCE_LLM_PORT`.

## Status

Every check is green on both the in-process and process-isolation backends for what the reference
host advertises. A check for a feature the host does not advertise SKIPs, and runs against a server
that does. Not covered by a black-box suite:
- MUSTs with no black-box observable (a `GET` MUST NOT mutate observable state; TLS transport);
- in-runner JSON-Schema validation of the discovery document (`openapi/scripts/check_discovery.py`
  does it separately; the runner checks the document's structure and vocabulary instead).
