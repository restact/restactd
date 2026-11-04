# Conformance suite

`restact-conformance` — a black-box runner that drives *any* REST:ACT server over HTTP and asserts
spec behavior. It is the executable definition of "compliant" and doubles as the reference host's
integration tests.

## How it works

1. Fetches the server's `/.well-known/restact` discovery document.
2. Asserts the **mandatory core** (every conformant server), then each **optional feature the server
   advertises** — unadvertised features are SKIPPED, not failed. This is the draft's "small core +
   advertised optional features" model ([ADR-0015](https://github.com/stackumi/restactd/blob/main/spec/decisions/0015-conformance-minimal-core.md)).
3. Reports per-check `PASS`/`FAIL`/`WARN` (a `SHOULD`)/`SKIP` with a draft reference, and exits
   non-zero on any failure.

Each check has an id mapped to a draft section, e.g. `CORE/METH-03` (§HTTP Method Semantics — a GET
on an action is `405`), `OPT/COMP-03` (§Composition — a cycle is `508 composition-cycle`),
`OPT/ASYNC-02` (§Async Operations — `202` → poll → `done`), `OPT/OPENAPI-01` (§Discovery — the
`openapi-document` feature's `/openapi.json` parses and covers every discovered verb route,
ADR-0054).

## Coverage

- **Core:** addressing grammar + `404` resolution; **verb resolution** up the hierarchy, `{id}`
  bound-verb patterns, a literal entity definition overriding a same-depth `{id}` wildcard
  deterministically on every call ([ADR-0029](https://github.com/stackumi/restactd/blob/main/spec/decisions/0029-resolution-most-specific-match.md)),
  and unbound `/:verb` at the root; the function/action method taxonomy (`405`
  on mismatch); RFC 9457 Problem Details shape; the resource-limit triad (wall-clock `408`, compute
  `429`, memory `507`); discovery + `OPTIONS` + descriptor `kind`/`binding` vocabulary.
- **Core:** discovery document shape + a valid consistency level.
- **`SHOULD`:** Idempotency-Key replays the original result.
- **Authorization** (when test tokens are configured): an owner-only verb admits its owner (`200`),
  refuses an anonymous caller (`401`) and a non-owner (`403`), and rejects an invalid token (`401`).
- **Optional (feature-gated):** composition (declared-edge, undeclared `403`, all three bounds —
  cycle / depth / fan-out → `508`, shared budget, wildcard targets, runs-as-owner); capability
  denial (`403 disallowed-import`); the code/policy/meta management plane (read/replace code, read/
  replace policy), per-property `OPTIONS` Allow sets, `415`, oversized-upload `413`, and the code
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
  `REG/SUBSCRIPTION-PUBLISHER`), the `gap` frame (`OPT/EVENT-GAP-*`), and the lifecycle hook read
  gate (`OPT/HOOK-READ-GATE`). `conformance/src/main.rs` names every check id, and a run prints each check it
  runs or skips with its outcome.

## Run

```sh
./scripts/conformance-test.sh
```

builds the host + runner + fixtures and runs the suite against **both** Executor backends — the
in-process executor and the process-isolation worker ([ADR-0019](https://github.com/stackumi/restactd/blob/main/spec/decisions/0019-process-isolation-backend.md))
— proving identical observable behavior.

Against an arbitrary server: set `RESTACT_BASE_URL`, optionally `RESTACT_CONFORMANCE_TOKEN` (bearer),
and either let the runner deploy fixtures via the management plane or pre-deploy the `conf:*` verbs
and pass `RESTACT_CONFORMANCE_NO_SETUP=1`. `RESTACT_CONFORMANCE_REQUIRE_FEATURES=a,b` turns a
skipped feature into a failure when the server does not advertise it. The authorization checks need
the per-subject tokens `RESTACT_TOKEN_ALICE` and `RESTACT_TOKEN_BOB` (the delegation checks need
their subjects to be literally `alice` and `bob`; add `RESTACT_TOKEN_OPERATOR` for the re-own
checks, `RESTACT_TOKEN_GROUPS` for the group, delegation and subscription checks: subject `gina`
with a `groups` claim containing `builders`; `RESTACT_TOKEN_CLIENT` for the delegated client-actor
checks); without them they SKIP.
With no `RESTACT_CONFORMANCE_TOKEN`, ASYNC-01..03 skip when the server declines
`Prefer: respond-async` for the anonymous principal.
Each unset `RESTACT_FIX_*` variable (including `RESTACT_FIX_COUNTER`) falls back to its file in
`../share/restact-conformance/fixtures/` next to the runner's binary (the release tarball layout); a variable
that is set always wins.
A wasm fixture path (`RESTACT_FIX_DEMO`, `RESTACT_FIX_WC`, `RESTACT_FIX_NET`) that is unset or unreadable
makes the checks needing it SKIP, naming the variable, and the run continues; an empty `verbs[]` in
discovery is compliant.
`RESTACT_CONFORMANCE_TIMING=1` (or `true`) appends ` [N ms]` to every check line and prints the ten slowest
checks after the summary. It times the check's own body; fixture setup isn't counted; a check that didn't run
shows 0 ms. The output is unchanged when the variable is unset or has any other value.
The delegated-schedule checks (`AUTHZ/DELEG-REGISTRATION`, `AUTHZ/DELEG-ELEVATED-DOOR-SCHEDULE`, the schedule leg of `AUTHZ/DELEG-ACTOR`) register their schedules at the server's own minimum interval, which they read from the `400` a below-floor registration returns ("below the server floor N"; a host that doesn't say gets 10 s), and size every quiet window as that interval plus 6 s. A stock host (floor 10 s) therefore sees 10 s schedules and 16 s windows; `scripts/conformance-test.sh` starts its hosts with `RESTACT_SCHEDULE_MIN_INTERVAL_SECS=2`. There is no variable for it. The interval is never below 2 s, even on a host whose floor is lower; a host that accepts a 1 s registration gets the probe as a real schedule, which the runner then deletes. A host whose floor is above about 25 s still times out the fixed `wait_n` and `poll_body` bounds of these checks.
`RESTACT_CONFORMANCE_ONLY=OPT/OBJBIND,AUTHZ/FRESHKEY` runs only the checks whose
id starts with one of the comma-separated prefixes (the coupled-binding legs of the script use it). The
coupled-binding items are `CORE/OBJBIND-TOKEN`, `CORE/OBJBIND-IMPLICIT-DELETE`, `OPT/OBJBIND-*`, `AUTHZ/FRESHKEY-*`,
`AUTHZ/CASCADE-FAILCLOSED`; the replacement-authorization items are `AUTHZ/REDEPLOY-*`; the verb
description item is `OPT/VERB-DESCRIPTION`; the verb-schema items are `OPT/VERB-SCHEMAS-01` (round trip) and `OPT/VERB-SCHEMAS-02` (refusals), gated on `verb-schemas`; the accessor items are `OPT/ACCESSOR-*`. `RESTACT_CONFORMANCE_SECRETS_PATH` names a path under the
secrets mount for the secret-value check.

## Status

Every check is green on both the in-process and process-isolation backends for what the reference
host advertises. A check for a feature the host does not advertise SKIPs, and runs against a server
that does. Not covered by a black-box suite:
- MUSTs with no black-box observable (a `GET` MUST NOT mutate observable state; TLS transport);
- in-runner JSON-Schema validation of the discovery document (`openapi/scripts/check_discovery.py`
  does it separately; the runner checks the document's structure and vocabulary instead).
