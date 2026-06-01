# ADR-0021 — Query-string function input (`?input=`)

- Status: accepted
- Date: 2026-05-30

## Context

A function is invoked with `GET /v1/<obj>:<fn>` and reads its input through the component
`invoke(input)` argument ([ADR-0001] taxonomy; at the time a core module could alternatively read it
through the `read_input` byte ABI, a path since retired in [ADR-0024](0024-js-scripting-embed-interpret.md)).
The reference host sources that input from the **request body** — which works for `curl -X GET --data …` but is
unreachable from the one client that matters most for adoption: the browser. The Fetch standard
forbids a body on a `GET`/`HEAD` request (`fetch()` throws *"Request with GET/HEAD method cannot have
body"*), and `XMLHttpRequest` silently drops it. So from a browser a function could only ever be
called with **empty** input.

This surfaced concretely in the playground: the `hello` example (a function) shipped a pre-filled
input of `Ada`, yet every GET returned `Hello, world!` — the body was dropped before it left the
browser. Switching the call to `POST` is not a fix: the host enforces the kind taxonomy strictly
(`wasm_exec.rs`, `MethodMismatch`), so `POST`-ing a function returns `405`. A function is, by
definition, safe and cacheable; it must stay a `GET`. The question is **how a `GET` function receives
input** when the body channel is closed.

## Decision

A function MAY receive its input from the **`input` query parameter**: `GET /v1/<obj>:<fn>?input=<v>`
delivers the URL-decoded value of `v` to the verb as its input bytes, exactly as a body would.

- **Precedence.** A non-empty request body wins; the query is consulted only when the body is empty.
  This keeps `curl -X GET --data …` and every existing GET-with-body call behaving identically, and
  makes the query a pure superset.
- **Cacheability.** Because the input now lives in the URL, it is part of the cache key — which is
  precisely correct for a safe, cacheable function: two different inputs are two different cache
  entries, and an intermediary can cache them independently. Putting function input in the query is
  the cache-honest channel; a GET body would not be (proxies ignore it for keying).
- **Scope.** Query-string input applies to the **function (GET) invocation** path only. Actions carry
  their input in the body (a `POST` body is fully supported and is part of the request the
  idempotency key replays); they do not consult the query. The management plane
  (`:verb/{code,policy,meta,props}`) is unchanged.
- **Optional + advertised.** The capability is gated behind the discovery feature token `query-input`
  (`service.features`), so a minimal server that only reads the body can omit it and a client/
  conformance run can detect it. Default reference-host config advertises it.

## Rationale

- **Browsers are first-class clients.** REST/ACT pitches "invoke a verb over plain HTTP"; a function
  that can't take input from a browser breaks that promise. The query string is the only input
  channel a browser can attach to a `GET`.
- **No contract change.** The frozen WIT world is untouched — *how the host sources the `input`
  bytes* is a host-layer concern, invisible to the guest. The guest's `invoke(input)` receives the
  same bytes whether they came from the body or the query.
- **Right cache semantics for free.** Encoding input in the URL aligns the function's cacheability
  claim ([ADR-0001]) with HTTP's actual cache-keying, rather than relying on a body that caches
  can't see.
- **Backward-compatible.** Body-sourced input is unchanged and takes precedence; adding a query
  parameter to a server that ignores it simply yields empty input, the prior behavior.

## Consequences

- `host/src/main.rs`: `handle_v1` gains a `Query<HashMap<String,String>>` extractor; the GET/function
  branch falls back to `params["input"]` when the body is empty; `discovery` advertises `query-input`.
- `openapi/x-restact-extension.schema.json`: `featureToken` enum gains `query-input` (strict
  `additionalProperties:false` preserved — enum extension only).
- `site/play.js` + `site/playground.html`: the playground appends the input box as `?input=` on GET
  (and the card/label now explain the GET-query vs POST-body split), so the `hello` example returns
  `Hello, Ada!` from the browser.
- Tests: `scripts/spike-smoke.sh` asserts a GET function reads `?input=`; the conformance suite gains
  a `query-input`-gated check. Both stay green on both executor backends (sourcing happens in the
  protocol layer, ahead of the `Executor` seam).
- **Deferred:** richer input shapes (multiple named query params mapped to a structured input, or a
  declared input schema per verb) — today `input` is a single opaque value, mirroring the body.

[ADR-0001]: 0001-url-verb-convention.md
