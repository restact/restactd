---
status: proposed
amends: [24, 25, 36, 161]
summary: >-
  An HTTP verb declares the query parameters it reads (request_query, feature verb-http-query) and reads them with
  request.query and query-all. Every verb call, on every host and with no token, refuses a query name that is not
  input, not declared and not covered by a * opt-in: 400 invalid-input, after the execute, kind and quota checks.
---
# ADR-0207 — Declared query parameters on verb calls; undeclared names are refused (restactd#2206)

**Status.** Proposed 2026-12-20. Accepted 2026-12-17 as to the design (Nathan Byrd's ruling on restact/restact#289, merged as restact/restact#337)
and 2026-12-19 as to the `wit/` change (Nathan Byrd: exactly `query` and `query-all` on `interface request`). **Open:** the x-restact schema additions of D12 await a maintainer's approval, and D9 to D11 stand on their stated defaults unless a
maintainer overrules them. This record becomes `accepted` once both are settled. · **Date:** 2026-12-20 · **Amends:** ADR-0161
(the HTTP verb's request interface and deployment parameters), ADR-0024 and ADR-0025 (the runners' `request` object), ADR-0036
(the SDK `http` feature) · **Feature token:** `verb-http-query` (depends on `verb-http-handler`); the core refusal needs none ·
**Driven by:** restactd#2206, restact/restact#289, restact/restact#337 · **Relates to:** restactd#2255 (the same rule on the
object data plane, landing separately), ADR-0206 (`meta` carries the descriptor), ADR-0183 (claims), ADR-0193 (seeding).

## Context

`handle_act` read only `input` from a verb call's query and dropped every other name, so `GET /act/items:search?tag=rust`
ran the verb with an empty input and answered `200`. While unknown names are dropped, clients send them, and a later refusal or
a later meaning breaks those clients, so the rule lands before the first public release. The standard now says:

- a verb call whose query carries a name that is not `input`, not one the server defines and not one the verb declared is
  refused `400` `invalid-input` and the verb does not run;
- the protocol's names are `input` and every name that starts with `_` (none is defined, so each is refused); `access_token`
  is refused whenever it is sent; `?input=` on an action is refused (an action's input is its body);
- a repeated name is accepted, never refused by the server;
- a refusal the request alone decides may come before the verb is resolved, one that depends on the verb comes only after the
  execute, kind and per-tenant quota checks, so a caller who may not run the verb learns nothing about its declarations.

## Decisions

**D1. One parse.** `host/src/query_params.rs` splits the raw query once, at `&` then the first `=`, reads `+` as a space,
percent-decodes (a `%` not followed by two hex digits stands for itself), skips empty segments, keeps repeats in request order and
compares names after decoding, case-sensitively (`%5Fx` is the reserved name `_x`). `flag` has an empty value; `=x` has the
name `""`, which is never admitted. The existing `HashMap` extractor still feeds `input`, `meta`, `raw`, `scope`, `after` and the
listing names, unchanged. The query is bounded by the 128 KiB head limit (ADR-0166).

**D2. Declaration.** `request_query=<name,...>` on `POST /act/modules`, only with `http=true`, at most 16 names, each 1 to 64 of
`[A-Za-z0-9._~-]`, never `input`, `access_token` or a `_` name. A duplicate is deduped, an empty value declares none. `*` as an
entry (the opt-in, D6) is stored as a flag, `request_query_any`, and does not count toward 16. `HttpDecl` carries both with
`serde` skips, so a record without them serialises as before: no store migration on the Mem, filesystem or PostgreSQL store, and the
`deployment_pin` digest is unchanged. A code-only replacement and a rollback keep the declaration; a redeploy that omits it declares
none, as for `request_headers`. The server stamps `verb-http-query` into `requires` when a name or `*` is declared.

**D3. Reading.** `request.query(name) -> result<option<string>, invocation-error>` is the first value or none; `query-all` is
every value in order, or an empty list. Both fail `invalid-input` for a name the verb did not declare, and for every name when the verb is not an HTTP verb. In a frame
no HTTP request started (a composed HTTP child, a hook, a registration) a declared name reads as none or an empty list. Only a route entry or a dispatched accessor's entry carries pairs; composed children, hooks, registrations and the `/mcp`
facet see none, so a parent's caller cannot steer a child through URL parameters. A declared value that is not UTF-8 refuses the request
`400`, since the WIT returns a string. The JS runner reads `request.query`/`queryAll`, the Python runner `request.query`/`query_all`, the Rust
SDK `http::request::query`/`query_all`; `sdk/js/restact.d.ts`, `sdk/python/restact.pyi` and `sdk/bindings.json` list them. A script verb
deployed without `http=true` traps on them as on every `request` call.

**D4. Where the refusal sits.** The request-only refusal (`access_token`, a `_` name) runs at the top of the invocation arm, after
authentication and the route-level gates, before resolution. Every verb-dependent refusal (an undeclared name, `input` on an
action, a non-UTF-8 declared value) runs after execute, kind and quota, through `Executor::query_refusal`, which returns `None` (the call
goes on to its ordinary answer) when the route resolves to nothing, the caller may not execute it, the kind differs, the account is over
quota, or the verb is held by an unadvertised token. It is called in the blocking hop of each path that can answer without running the
verb: a plain call, the keyed claim hop **before** the claim and the replay, a `respond-async` start after its quota pre-check, and the
verify-gated pipeline after the signature check and before the replay claim. An HTTP route entry is admitted again against the pinned
record (`HttpEntry::extracted`), in process and under isolation, so the declared set cannot change between check and read. Both
backends call the same helper, the process executor through its parent-side registry, so no worker round trip is made. A call whose
query is empty or holds only `input` on a function skips the check.

**D5. Corners.**
- A keyed replay with an added parameter answers `400`, not the stored result; a verified webhook delivery re-sent with an added
  parameter answers `400` before the replay claim. If the webhook account's quota is exhausted the check defers, and a replay then
  gets the replay answer it would get without the parameter.
- A keyed accessor replay is not re-checked for a non-UTF-8 value of a declared name: it is served from the store (a refused run stores
  nothing, so only a differing earlier request can be replayed).
- With handlers on and webhooks off, a held verify-gated verb called with `?zz=1` answers `400` before `501` for the parameter, and a
  held verb with a declaration answers `501` with or without a parameter.
- The capacity limits (per-principal slot, wasm permits, blocking-read permits, the claim limiter) are not ordered against the `400`:
  the standard orders only authorization, kind and the per-tenant quota.
- `errors[0].source.parameter` names the decoded parameter (lossy UTF-8, cut to 64 characters), through `InvokeError::BadParameter`.
  Deploy refusals keep their style; `errors[]` there is restactd#2274.

**D6. The `*` opt-in.** `*` in `request_query` makes a verb accept and drop every undeclared name; the verb cannot read them
(`query` still fails), discovery shows `*` last in `requestQuery`, and the `input`, `_` and `access_token` rules hold. It is refused with
`verify` and a non-HTTP verb has no opt-in. A deploy of a function that is an HTTP verb producing `text/html` without `*` carries a
warning that a shared link with an added tracking or cache-busting parameter is refused `400`; it is advisory.

**D7. Verify exclusion.** A signature covers the body and not the query, so `request_query` (or `*`) with `verify` is refused at deploy,
in `check_record`, so a later `verify` redeploy is refused too. The detail says why and suggests a route per source.

**D8. Accessors.** A deployed accessor may declare the listing's names but not a name the server answers before it picks an accessor
(`meta`, `raw`, `scope`, `after`; `PRE_DISPATCH_NAMES`, shared with restactd#2255). A dispatched HTTP accessor reads its declared
names. **Interim state:** until restactd#2255 the bare data-plane path still drops an undeclared name, because the standard's
data-plane rule lands in its own change; this ADR adds no refusal there. `scope` and `after` are refused on an accessor name even when
events are off.

**D9. Token and switch.** `verb-http-query` is advertised exactly when `verb-http-handler` is, and `RESTACT_VERB_HTTP_HANDLERS=off`
withdraws both: with it off `request_query` is an unknown deploy parameter naming the token. There is no separate switch: it would buy nothing anyone asked for.
**The core refusal is never switched off** (a compatibility switch for undeclared names): a switch would make the host non-conformant, so a host with handlers off still refuses
every name but `input`, and only on a function.

**D10. Discovery and OpenAPI.** `httpVerb.requestQuery` lists the names in declared order and `*` last, present (possibly `[]`) on every
HTTP verb while the token is advertised. `/openapi.json` gives each declared name a `query` parameter of `type: string`, not `array` with
`explode` (a repeat is not modelled as an array), described as repeatable; `*` emits none. `meta` inherits the member (ADR-0206).

**D11. Client channels.** `restact deploy --request-query NAME` (repeatable, `*` allowed, needs `--http` and the token).
`restact call --query K=V` refuses `access_token` and a `_` name always, and `input` on a POST, with exit 2 and nothing sent; a name
outside the verb's `requestQuery` (without `*`) is refused the same way when discovery lists the route, mirroring `--header`. The
`restact mcp` bridge gives each HTTP verb tool whose host advertises the token a reserved `__query` argument (not top-level
properties), `invoke_verb` an optional `query` object, and `deploy_verb` `request_query`. `__query` is checked against the verb's
declaration on every verb tool (a `*`-only verb's tool offers none but takes one and sends it in the URL); it is the bridge's only
where the tool offers it, and a verb whose own input schema names `__query` and whose tool offers none gets it as its own input
(listed with a warning). An empty-name or `=x` pair is refused as undeclared.

**D12. Schema.** Three additions to `openapi/x-restact-extension.schema.json` are needed and **await approval**: `verb-http-query` in
the feature enum, `httpVerb.requestQuery` (an array of at most 17 strings, 16 names plus `*`), and the rule that the token implies
`verb-http-handler`.

**D13. Conformance.** `RESTACT_FIX_HTTP_QUERY` names a probe, `http_probe_query.wasm` (`examples/http-probe-query`), that imports the
`query` reads and nothing behind another token; the `OPT/HTTPV-QUERY-READ`, `-STAR` and `-FRAMES` checks skip without it, while `-REFUSE`,
`-DEPLOY` and `-DISCOVERY` use `http_probe.wasm`. The core checks `CORE/QUERY-01` to `04` need no fixture.

## Alternatives considered

- **A compatibility switch** (`RESTACT_VERB_QUERY_UNDECLARED=drop`). Rejected: the core's MUST leaves no room, and it costs a
  non-conformant mode and a second path on both backends.
- **A separate env switch for `verb-http-query`** with a per-import check at upload. Rejected: it buys nothing anyone asked for.
- **One check inside `invoke_entered`.** Rejected: a keyed replay, a webhook replay and an async `202` answer before the run.
- **Refuse everything at the edge before resolution.** Rejected: it breaks the ordering MUST and shows a verb's declarations to a
  caller who may not execute it.
- **Refuse a repeated parameter.** Overruled by the ruling.
- **`*` stored in the name list.** Rejected: a request parameter literally named `*` would read as declared.
- **Top-level bridge arguments.** Rejected for `__query`: collisions with the input schema.

## Consequences

- **Breaking, on every host, with no token:** an undeclared query parameter on a verb call is `400` (it was dropped), and so is
  `?input=` on an action (it was dropped). A client that sent `_=<timestamp>`, `utm_*` or `access_token` gets `400`. Mitigations: `*`
  for HTTP functions, the deploy warning, the CHANGELOG entry. Pre-1.0.
- The rule costs one parse of the query and, when it holds a name other than `input`, one extra resolve and policy evaluation.
- No store, worker environment or allowlist change; the worker receives only the declared pairs, never the raw query, so an
  undeclared value never enters it. A hostile verb author gains nothing: `request_query` grants no capability, and `*` cannot become a
  side channel.
- The `wit/` change is additive (ADR-0116): `wit/http.wit`, `host/wit`, `sdk/rust/wit`, both runners, the harness doubles, the
  examples and conformance move together. `wit/README.md` still says `request` reads "the method and the declared request headers";
  its wording is restactd#2276, which needs a maintainer's OK.
- Release packaging does not ship `http_probe_query.wasm` (restactd#2275); a packaged runner skips the three read checks.

## Channel reach

HTTP API: the refusal on every verb call, deploy, discovery and `/openapi.json`. `restact`: `deploy --request-query`, `call --query`
checks. `restact mcp`: `__query`, `invoke_verb.query`, `deploy_verb.request_query`. Plugins: the cheat-sheets. The in-host `/mcp`
facet has no query channel, by design.

## Residual risk

- A non-HTTP verb is checked against the registry, not a pinned record; a redeploy inside the window changes nothing, since such a
  verb admits only `input`.
- A verify-gated replay with an exhausted webhook quota gets the replay answer (D5).
- Bare-path accessors drop undeclared names until restactd#2255.
- The CLI refuses an undeclared `--query` against a host that might accept it (an older or non-conforming one); the server's `400` is
  the check when discovery was not read.

## References

restact/restact#289, restact/restact#337 (core "Query parameters"; HTTP Verbs draft "Declared query parameters"); restactd#2206,
restactd#2255; ADR-0116, ADR-0161, ADR-0166, ADR-0183, ADR-0193, ADR-0206.
