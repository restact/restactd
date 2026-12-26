---
name: restact-http-basics
description: Interact with any live REST:ACT (restact) server over HTTP. Use whenever the user gives a REST:ACT server URL or mentions restact, /.well-known/restact discovery, invoking verbs (GET /act/obj:fn, POST /act/obj:action), applications built on a REST:ACT host, or debugging restact_code problem+json errors. Covers discovery-first workflow, addressing grammar, invocation, and error triage; the entry point for the other restact-client skills.
---

# REST:ACT over HTTP — the basics

> **Prefer the bundled MCP tools when available.** This plugin ships the
> `restact` MCP server (the `restact mcp` bridge, launched via `.mcp.json`) —
> if `mcp__restact__*` tools are present, call them directly instead of curl
> (`tools/call` maps to `GET`/`POST /act/<obj>:<verb>`, with schemas enriched
> from the server's `GET /openapi.json`); its built-in `list_objects`/
> `get_object`/`put_object`/`delete_object` tools cover the data plane too, so
> curl is only ever the fallback for whatever neither the spec nor a tool can
> answer. The HTTP workflow below is the fallback for Codex/Cursor and other
> MCP-less environments — same operations, driven by hand.

> **Iron rule: discover first.** Fetch `GET <base>/.well-known/restact` before
> anything else, and gate every action on `service.features` and
> `service.acceptedSourceLanguages`. Never assume the reference host — servers
> legally implement a small core plus only the features they advertise.

> **The URL you are given is a base URL.** It may carry a path, such as
> `https://h.example/restact`. Append every path to it as text
> (`<base>/act/...`, `<base>/.well-known/restact`); never resolve a path as a
> reference, which drops the prefix. Follow `Location`, `service.openapi` and
> any other URI reference by resolving it against the URL of the request that
> returned it. Never try the origin's root. Object paths and routes (a
> discovery `route`, a `$name`, an event topic) carry no prefix.

> **Then read the OpenAPI document, before any manual probing.**
> `service.openapi` → `GET /openapi.json` (a reference, resolved as above; over MCP, exposed as a resource) —
> read it right after discovery, before reaching for curl to guess at a
> request/response shape. Use curl only for what neither document answers.

REST:ACT extends REST: an object (`/act/<obj>`) holds data (the noun), and
**verbs** (`/act/<obj>:<verb>`) are sandboxed programs deployed onto it. A
**function** is pure → invoked with `GET` (safe, cacheable). An **action** has
side effects → invoked with `POST`. The host enforces the method (`405` on a
mismatch).

## Discovery → OpenAPI

Discovery (above) names the verbs, their kinds, and the advertised features —
it carries no request/response schemas. Once you have it:

1. Fetch `service.openapi` (conventionally `GET /openapi.json`, feature token
   `openapi-document`, always served on the reference host).
2. Every deployed verb turns up there as a path with its `x-restact-verb`
   descriptor — the same one discovery redacts, so it never claims more than
   discovery does.
3. If the operator configured a base document (`RESTACT_OPENAPI_SPEC`,
   ADR-0055), the document ALSO documents the bare-object **data plane** —
   real per-property schemas for `GET`/`PUT`/`DELETE /act/<obj>` — instead of
   the generator's permissive placeholder. A host with no base configured just
   has no data-plane paths there; that's not a bug.

Only fall back to hand-probing (`OPTIONS`, a speculative `GET`) for whatever
neither document answers.

> **The `restact` CLI.** The commands below use `restact`, the REST:ACT command
> line. Point it at a server with `--url <base-url>` or `RESTACT_URL`, and give
> it a token in `RESTACT_TOKEN` (never on the command line). If `restact` is not
> on `PATH`, install it with
> `cargo install --locked --rev 9060bd7904ddda0e6a4ae8ef7e69197a5e731b60 --git https://github.com/restact/restactd restact`.
> The plugin's MCP bootstrap caches the same build under `~/.cache/restact/restact/`.

> An agent should run on a grant context, not a stored full token. The user creates the grant in their own
> terminal (`restact grant create AGENT`, read-only unless `--write`); the agent never runs `restact grant`
> commands, and works through the bridge's tools (see `restact-auth-tokens`).

> A token over plain `http://` to a non-loopback host is refused. Use https, or
> `restact context add NAME --url http://… --allow-plaintext`,
> then target it with `--context NAME`, not `--url` or `RESTACT_URL`.

## Workflow

1. **Discover**: `restact discover --url <base-url>` — prints `url`, `version`, `binding`,
   `features`, `languages` and the deployed verbs. `restact discover --json`
   (or `--raw`) gives the whole discovery document, including `consistency`,
   `accessorDispatch` and `lifecycleHooks`.
   Structure and every feature token: `references/discovery.md`.
2. **Authenticate if needed**: anonymous reads usually work; once a server has
   auth configured, anonymous *mutations* are `401`. Use the
   `restact-auth-tokens` skill (`restactd token mint` mints one when you
   hold the server's secret).
3. **Act**: invoke verbs (below), manage object data (`restact-data-plane`
   skill), publish verbs (`restact-publish-verbs` skill), automate
   (`restact-schedules-events` skill).
4. **On any 4xx/5xx**: read the RFC 9457 `problem+json` body — `title`,
   `detail`, and `restact_code` usually name the exact cause. Triage table:
   `references/error-codes.md`.

## Invoking verbs

Prefer `restact call` — it handles the sharp edges (brace encoding, the method
taken from discovery, input placement, problem+json decoding). A function is a
`GET`, an action a `POST`; `--get` / `--post` override that:

```sh
restact call docs:wordCount --input 'some text'            # function (GET): --input is the ?input= query; --input-file FILE or - sends the GET body
restact call demo:run --input 'echo hi'                    # action (POST); demo:run exists only on a host whose RESTACT_SEED_DIRS names examples/
restact call notes:publish --idempotency-key k1            # retry-safe
restact call ws/1:summarize --write-scope ws/1             # bound every write of the call to ws/1 (or --write-scope-none)
restact call docs:render --accept text/html -o out.html    # pick the Accept type, save the body
restact call hooks:recv --input x --header x-event-type=push  # only headers the verb declares
```

Raw curl equivalents (when you need something `restact call` doesn't cover):

```sh
curl -gsS -X GET  --data-binary 'input' "$BASE/act/docs:wordCount"    # body input
curl -gsS 'http://host/act/docs:wordCount?input=urlencoded%20input'   # query input
curl -gsS -X POST --data-binary 'input' "$BASE/act/demo:run" \
     -H "Authorization: Bearer $TOKEN"
```

Non-negotiables:

- **Always `curl -g`** — routes with `{id}` patterns (e.g. `profiles/{id}:view`)
  are otherwise mangled by curl's glob expansion. Or percent-encode: `%7Bid%7D`.
- Invocation **resolves up the path**: invoking `docs/42:ping` searches
  `docs/42`, then `docs`, then the root — first match runs, bound to `docs/42`.
- A `202` response is an async operation: poll the `Location` header
  (a reference, resolved against the base URL) — `../restact-schedules-events/scripts/watch-operation.sh`
  does this.
- Verb output `Content-Type` is whatever the verb declared as `produces`.
- An HTTP verb (`httpVerb` in its discovery descriptor) sets its own status, `Location` and header fields:
  a `201`/`302`/`303` carries a `Location` to resolve against the request URL, never auto-follow. Over
  `restact mcp` its tool result is `{status, location?, body?}`, not the bare body: read
  `structuredContent.body`. `references/http-cheatsheet.md` has the status table.

The full endpoint map (invocation, data plane, management plane, operations,
schedules): `references/http-cheatsheet.md`.

## Quick triage (details in references/error-codes.md)

| Symptom | Likely cause |
|---|---|
| `401` on a write, reads fine | server has auth on; anonymous can't mutate — get a token |
| `405` | wrong method for the verb kind (or POST/DELETE on a plain data object) |
| `415` on upload | no runner for that language — check `acceptedSourceLanguages` |
| `422 invalid-source` | your JS/Python didn't parse — `detail` names the line |
| `409` on deploy | strict object binding — `PUT /act/<obj>` first, then deploy |
| curl error about `{}` | you forgot `-g` |

## Sanity-checking a server

`scripts/verify-discovery.sh <base-url>` validates the live discovery document
against the vendored x-restact schema (needs python3 + `jsonschema`). Useful
before concluding a misbehaving server is *your* fault.

## Related skills

- `restact-auth-tokens` — mint HS256 bearer tokens, 401/403 triage, policy matchers
- `restact-publish-verbs` — deploy/update/manage verbs (JS, Python, wasm)
- `restact-data-plane` — object data CRUD, `$policy`/`$owner`, listing, SSE
- `restact-schedules-events` — async operations, schedules, subscriptions
- `restact-builder` plugin (if installed) — building/embedding/validating REST:ACT systems
