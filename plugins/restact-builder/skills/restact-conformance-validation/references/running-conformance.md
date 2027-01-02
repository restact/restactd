# Running the conformance suite

Verified against `conformance/README.md`, the header comment of `conformance/src/main.rs` and the table in `conformance/src/checkdocs.rs`.

## What it is

`restact-conformance` is a black-box runner. It (1) fetches `/.well-known/restact`, (2) asserts
the mandatory **core** for every conformant server, then each **optional feature the server
advertises** — unadvertised features are SKIPPED, (3) reports per-check `PASS`/`FAIL`/`WARN`
(a `SHOULD`)/`SKIP` with a `<document> §<section>` label, and exits non-zero on any failure. It
doubles as the reference host's integration tests.

## Two ways to run

### Against the reference host (both backends)

From a restactd checkout:

```sh
./scripts/conformance-test.sh
```

Builds the host + runner + fixtures and runs the suite against **both** executor backends — the
in-process executor and the process-isolation worker — proving identical observable behavior. Use
this when developing the host itself; a change must stay green on both.

### Against an arbitrary server

`scripts/run-conformance.sh` (this skill) wraps `cargo run -p restact-conformance` and locates the
repo for you:

```sh
RESTACT_BASE_URL=https://staging.example.com scripts/run-conformance.sh
```

## Environment variables

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_BASE_URL` | `http://127.0.0.1:8080` | The server under test; the base URL may carry a path prefix. Paths the runner writes are joined to the base as text; `Location` and `service.openapi` are resolved as RFC 3986 references against the request that returned them, so a server behind a prefix must write them with the prefix. When the base has a path, four more core checks run: `CORE/BASE-01` (discovery answers at the base), `CORE/BASE-02` (the `Location` of an async 202, `service.openapi`, and the `$links` and `$verbs` of an object the run writes each resolve, per RFC 3986, to a URL with the base's origin and path prefix), `CORE/BASE-03` (no discovery `route` carries the prefix) and `CORE/BASE-04` (verb output carries a strict Content-Security-Policy). At a root base URL they are not recorded. |
| `RESTACT_CONFORMANCE_TOKEN` | *(unset)* | The bearer the runner itself uses for SETUP (fixture deploys, prop declarations). Required once the target host has auth configured — anonymous deploys are `401` and setup aborts. Without it, `OPT/ASYNC-01..03` SKIP when the server declines `Prefer: respond-async` for the anonymous principal. |
| `RESTACT_TOKEN_ALICE` / `RESTACT_TOKEN_BOB` | *(unset)* | A pair of tokens for two DISTINCT subjects (the delegation checks need them to be literally `alice` and `bob`), enabling the **authorization** checks (owner `200`, anonymous `401`, non-owner `403`, invalid token `401`). Empty/unset → those checks SKIP with "no auth tokens". A grant creation or change refused `429` is sent again after its `Retry-After` (at most 75 s, three times). |
| `RESTACT_CONFORMANCE_CORS_ORIGIN` | *(unset)* | An origin the server is configured to allow. `CORE/CORS-01` checks the preflight answers and the allowed and exposed header fields for it; a missing `Access-Control-Allow-Origin` fails. Unset, the check SKIPs. |
| `RESTACT_CONFORMANCE_REQUIRE_FEATURES` | *(unset)* | Comma-separated feature tokens (`a,b`). A named feature the server does not advertise FAILS instead of SKIPping. |
| `RESTACT_TOKEN_OPERATOR` | *(unset)* | The operator's bearer, enabling the admin-plane re-own checks and the root-scope replace check (which skips unless its subject is a `sub:` entry of the server's `RESTACT_ADMIN_RESET`). |
| `RESTACT_TOKEN_GROUPS` | *(unset)* | A bearer whose subject is `gina` with a `groups` claim containing `builders`, enabling the group, delegation and subscription checks. |
| `RESTACT_TOKEN_CLIENT` | *(unset)* | A bearer whose subject begins `client:`, enabling the delegated client-actor checks. |
| `RESTACT_TOKEN_DELEGATED_AUD` | *(unset)* | Alice with `aud: ["restact-delegated"]`, validly signed; `CORE/RESERVED-DELEG-AUD-01` expects `401` from a server that does not advertise `delegated-tokens`. |
| `RESTACT_CONFORMANCE_WEBHOOK_OWNER` | *(unset)* | The subject that `RESTACT_CONFORMANCE_TOKEN` names. The `OPT/WEBHOOK-*` checks store a key at `/secrets` bound to it, and skip without it or without `secrets-management`. |
| `RESTACT_CONFORMANCE_LLM_PORT` | *(unset)* | A free port on `localhost` that the server lets a connector reach over plain `http`. The runner listens there as the model provider for `OPT/SECRETS-BIND-CONNECTOR`, which skips without it. `0` takes any free port. |
| `RESTACT_CONFORMANCE_NO_SETUP` | *(unset)* | Set `1` to skip initial fixture setup if the `conf:*` verbs are already deployed. Individual checks can still deploy verbs and change data. |
| `RESTACT_FIX_COUNTER` | *(unset)* | Path to the JavaScript `counter` fixture (source) that increments a `count` attribute; with neither it nor the shipped `counter.js` the declared-data-property checks (`OPT/DATAPROP-*`) SKIP. |
| `RESTACT_FIX_DEMO` | *(unset)* | Path to the `demo` fixture component (used by some checks). Each unset `RESTACT_FIX_*` variable falls back to its file in `../share/restact-conformance/fixtures/` next to the runner's binary (the release tarball layout); a variable that is set always wins. A wasm fixture variable that is unset or unreadable makes the checks needing it SKIP, naming the variable. |
| `RESTACT_FIX_WC` | *(unset)* | Path to the `word-count` fixture component. |
| `RESTACT_CONFORMANCE_ONLY` | *(unset)* | Comma-separated check-id prefixes (`OPT/OBJBIND,AUTHZ/FRESHKEY`); only matching checks run. |
| `RESTACT_CONFORMANCE_FORCE_FEATURES` | *(unset)* | Comma-separated feature tokens treated as advertised, so checks gated on them run against a server that does not advertise them yet (a test aid). |
| `RESTACT_CONFORMANCE_TIMING` | *(unset)* | Set to `1` or `true` to append ` [N ms]` to every check line and list the ten slowest checks after the summary. It times the check's own body; fixture setup isn't counted; a check that didn't run shows 0 ms. The output is unchanged when the variable is unset or has any other value. |
| `RESTACT_CONFORMANCE_NORMALIZED_PATHS` | *(unset)* | Set to `1` for a server whose platform normalizes dot segments first: `CORE/ADDR-03`/`-04` probe the deployed `conf:wc` (SKIP without it) and accept a dotted path that answers as the clean path does, or `400 invalid-input`; `CORE/ADDR-05` (a remaining dot name, literal or percent-encoded) still needs `400 invalid-input`. |
| `RESTACT_FIX_NET` | *(unset)* | Path to the capability-denial (`net`) fixture component. |
| `RESTACT_FIX_HTTP` | *(unset)* | Path to the HTTP-verb probe component (`http_probe.wasm`); the `HTTPV-*` checks need it. `RESTACT_FIX_HTTP_QUERY` (`http_probe_query.wasm`) is the query probe the `OPT/HTTPV-QUERY-READ`, `-STAR` and `-FRAMES` checks need; they skip without it. |
| `RESTACT_FIX_OBJPROBE` | *(unset)* | Path to the write-scope probe (`obj_probe_wscope_sdk.wasm`, base object ops only); every `OPT/WSCOPE-*` check that drives a Wasm verb needs it, except `OPT/WSCOPE-PUBLISH` and the two set-bytes checks. Also the component leg of `OBJ/READ-TIER-WRITE-REFUSED` (server with `object-data-read`, no `object-data-access`; needs `caller-identity` and `application/wasm` uploads): `403` `disallowed-import` naming `set` and `set-at`. |
| `RESTACT_FIX_OBJPROBE_EVENT` | *(unset)* | Path to the probe that imports `event` (`obj_probe_sdk.wasm`); only `OPT/WSCOPE-PUBLISH` reads it, and SKIPs naming the variable without it. |
| `RESTACT_FIX_BYTES` | *(unset)* | Path to the binary-value writer (`bytes_sdk.wasm`); the `OPT/WSCOPE-*` checks that write bytes need it. |

The delegated-schedule checks (`AUTHZ/DELEG-REGISTRATION`, `AUTHZ/DELEG-ELEVATED-DOOR-SCHEDULE`, the schedule leg of `AUTHZ/DELEG-ACTOR`) register their schedules at the server's own minimum interval, which they read from the `400` that a below-floor registration returns ("below the server floor N"; a host that doesn't say gets 10 s), and size each quiet window as that interval plus 6 s. A host with the default floor sees 10 s schedules and 16 s windows. `scripts/conformance-test.sh` starts its hosts with `RESTACT_SCHEDULE_MIN_INTERVAL_SECS=2`. No runner variable sets it. The interval is never below 2 s, even on a host whose floor is lower; a host that accepts a 1 s registration gets the probe as a real schedule, which the runner then deletes. A host whose floor is above about 25 s still times out the fixed `wait_n` and `poll_body` bounds of these checks.

`run-conformance.sh` additionally reads `RESTACT_REPO` (an explicit repo path) and passes every
`RESTACT_*` var above through to the suite (they are inherited via the environment).

## Setup models

- **Runner deploys fixtures (default).** The suite deploys the `conf:*` verbs it needs via the
  management plane, using `RESTACT_CONFORMANCE_TOKEN` (or anonymously on an open host). The runner's
  principal must be allowed to deploy.
- **Repeat runs.** A server can be tested again without a reset. A run leaves objects and verbs behind (a
  check that needs a new one puts an id for the run in its name) and deletes, as far as the server allows,
  the schedules and subscriptions its registration checks create and the grants of `AUTHZ/DELEG-GRANT-NOT-YOURS` and
  `-PREFIXES-REFUSED`. A deploy that replaces a verb may answer `200` or `201`; one to a new route answers
  `201`.
- **Strict binding.** Against a server reporting `objectBinding` `strict`, the runner
  creates the object a verb's route hangs from (create-only, as the deploying principal) before each deploy;
  the checks that assert the binding refusals are exempt. `AUTHZ/REDEPLOY-GRANTEE`, `-MANAGE-403` and
  `OPT/VERB-OWNED-04` run with bob's write made as a rollback: they need the alice and bob bearers,
  `code-management` and `object-policy`, and the first and last also `verb-history`.
- **Pre-deployed fixtures.** Deploy the `conf:*` verbs yourself and set
  `RESTACT_CONFORMANCE_NO_SETUP=1`. Use a test server even with this setting. Checks can still create, replace or delete verbs and objects.

## Check-id scheme

Every check has an id and a label `<document> §<section>` naming the specification document and
section that define it. The document is `core`, `objects`, `events`, `delegation`, `connectors`,
`presentation`, `http-verbs` or `mcp`; the section is a heading of that draft (`CORE/METH-03` = `core §HTTP Method
Semantics`: a GET on an action is `405`; `OPT/OBJLIST-01` = `objects §Object collection listing`;
`AUTHZ/DELEG-EXCHANGE` = `delegation §Delegated tokens`). The id prefix is `CORE/<AREA>-NN` for a
mandatory-core behavior and `OPT/<AREA>-NN` for a token-gated feature (e.g. `OPT/COMP-03` = a
composition cycle is `508 composition-cycle`; `OPT/OPENAPI-01` = the `openapi-document` feature's
`GET /openapi.json` parses and covers every discovered verb route, ADR-0054). Internally each carries
a `Level`: `Must`, `Should`, or `Optional(featureToken)`; the `Optional` checks are the ones gated on
the advertised feature set.

## The core profile

`restact-conformance --profile core` runs only the checks whose document is `core` and lists the
ones it ran. A core token (`query-input`) must be advertised: a server that omits it fails, and a
check gated on a core token runs instead of skipping. Every other token gates as before. An unknown
profile or flag exits 2 before any request. Two core checks assert the reserved names: `CORE/RESERVED-READSET-01` (no `Restact-Read-Set` header without `targeted-invalidation`) and `CORE/RESERVED-DELEG-AUD-01` (a bearer whose `aud` has `restact-delegated` is `401` without `delegated-tokens`). Each skips on a server that advertises the feature, so `scripts/conformance-test.sh` also runs `--profile core` on a host with eventing and delegation off, on both backends, where they must PASS. Without the flag every check runs. A `restactd §<token>` label marks a check of behavior the reference host offers that no draft defines yet; the profile excludes it.

## Output

The table is coloured only when stdout is a terminal and `NO_COLOR` is unset or empty.
`--format json` prints one JSON object per line for each check instead of the table, and nothing
else on stdout: `{"id":"CORE/DISC-03","result":"PASS","detail":null}`. `result` is
`PASS`/`FAIL`/`WARN`/`SKIP`; `detail` is the reason, `null` on a PASS unless the check adds a note:
which of several allowed outcomes the server gave, or a leg it did not run. The exit code and
stderr do not change; an unknown format exits 2 like an unknown profile.

## Coverage (what it asserts)

- **Core:** addressing grammar + `404` resolution; verb resolution up the hierarchy, `{id}`
  bound-verb patterns, literal-entity-overrides-wildcard determinism, unbound `/:verb`; the
  function/action method taxonomy (`405` on mismatch); a new object path or verb route with a control,
  format or blank character, or a space at the edge of a segment, is `400 invalid-input` and creates
  nothing (`CORE/ADDR-07`); RFC 9457 Problem Details shape; the
  required resource limits (wall-clock `504`, memory `507`); discovery + `OPTIONS` +
  descriptor `kind`/`binding` vocabulary; discovery shape + a valid consistency level.
- **Idempotency-Key** (`REC/IDEM-01`): a server that honours it replays the original result (or
  refuses the changed payload with `422`); runs only on a server that advertises `idempotency-key`, else a SKIP; with no `RESTACT_CONFORMANCE_TOKEN` it skips if the repeat re-executes, because a server may ignore an anonymous caller's key.
- **Keyed asynchronous repeats** (`OPT/IDEM-ASYNC`): a `Prefer: respond-async` repeat under the same key
  returns the original result without running the action again, under the same operation name or another one;
  a repeat with another body may be refused `422`. It skips with no `RESTACT_CONFORMANCE_TOKEN`, when the
  server answers synchronously, and when it cannot tell: a `429`, `503` or `504`, an operation still running
  after 30 s or ended in one of those errors, an operation evicted before its result could be compared, or a
  direct `200` that differs from the operation's result, since the draft fixes no common form. A second run
  fails in every case.
- **Single rules:** an unknown deploy parameter is refused and deploys nothing (`OPT/DEPLOY-UNKNOWN-PARAM`; a
  missing `errors` entry is a WARN); an upload without `kind` is refused and deploys nothing
  (`OPT/DEPLOY-KIND-REQUIRED`); an upload without `lang` is in the language of its `Content-Type`, and one with
  neither is refused `415` (`OPT/DEPLOY-LANGUAGE`); a verb property refuses and names a query parameter nobody defined, on the `GET` of
  each property the server serves and, with the reference upload and where `OPTIONS` lists them, on the `PUT` of a
  verb's policy, which must not change, and the `DELETE` of its code
  (`CORE/VPROP-QUERY`; a missing `errors` entry is a WARN); on the verb-property plane `%7Bid%7D` names the wildcard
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
- **`SHOULD`:** a compute limit answers a runaway loop with `429 cpu-budget` (`CORE/LIM-02`); a WARN
  if not. A server with no per-verb compute limit answers the setup's `fuel` declaration with `501`; the
  setup then deploys that fixture again without it.
- **Authorization** (when test tokens are configured): an owner-only verb admits its owner (`200`),
  refuses an anonymous caller (`401`) and a non-owner (`403`), and rejects an invalid token (`401`).
- **Optional (feature-gated):** composition (declared-edge, undeclared `403`, all three bounds —
  cycle / depth / fan-out → `508`, a shared budget that ends a runaway callee at the compute or the
  wall-clock limit, limited calls (`OPT/COMPLIMIT-*`), wildcard targets, runs-as-owner); capability
  denial (`403 disallowed-import`); the code/policy/meta management plane (read/replace code, read/
  replace policy), per-property `OPTIONS` Allow sets, `CORE/META-ENTRY` (`meta`'s `route`/`verb` equal the discovery entry) and `CORE/VPROP-HEAD` (`Allow` names `HEAD` wherever it names `GET`), `415`, oversized-upload `413`, and the code
  DELETE round-trip; conditional requests (`If-None-Match` → `304`, `If-Match` → `412`); async
  operations (`202`/poll/cancel); the data plane (object listing, declared data properties,
  property inheritance, object policy, object binding); the JavaScript and Python tiers; lifecycle
  hooks, event publish, and schedules and subscriptions; the atomic consistency level; the
  discovery-advertised OpenAPI document (`service.openapi` + `GET /openapi.json`, `openapi-document`).
  Also covered: delegated tokens and client actors (`AUTHZ/DELEG-*`); verb subscriptions
  (`AUTHZ/SUBREG-*`, `AUTHZ/SUBDELIVER-*`); the admin plane (`OPT/ADMIN-*`: re-own, reset, checkpoint);
  caller identity (groups, invoker, actor); object query, provenance, `readers:`/`prop:` matchers,
  verb-private-default, verb conditional requests, operations listing, query input and atomic
  conditional writes. Event and hook integrity: reserved event names (`OPT/EVENT-RESERVED-NAMES`), the
  name and payload rules (`OPT/EVENT-NAME-RULE`, `OPT/EVENT-PAYLOAD-OBJECT`), the server-set
  `$publisher` stamp on the stream and in subscription deliveries (`OPT/EVENT-PUBLISHER-*`,
  `REG/SUBSCRIPTION-PUBLISHER`), the `gap` frame (`OPT/EVENT-GAP-*`), ephemeral
  events (`OPT/EVENT-EPHEMERAL-*`), and the lifecycle hook read
  gate (`OPT/HOOK-READ-GATE`). `conformance/src/main.rs` names every check id, `conformance/src/checkdocs.rs` maps each to its document, and a run prints each check it
  runs or skips with its outcome.

## Interpreting a run

- **Exit 0, a mix of PASS + SKIP** means no check failed. Read each skip reason to see what the runner couldn't test.
- **Any FAIL** means a requirement or a check failed. Read the detail and the cited rule before diagnosing the server.
- **A WARN** flags a `SHOULD` recommendation that the server missed in all or part of a check. Review it even though the run can still pass.
- **All-SKIP for a feature you expected** can mean the server omitted the feature from `service.features` in discovery. If it appears there, check the skip reasons for missing fixtures, test tokens or other prerequisites.
