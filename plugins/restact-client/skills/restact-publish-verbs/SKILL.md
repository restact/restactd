---
name: restact-publish-verbs
description: Publish, update, and manage verbs on a REST:ACT (restact) server. Use when deploying JavaScript, Python, or wasm code to POST /act/modules, writing a restact verb or lens, replacing verb code, setting verb policy, or debugging 415 unsupported-language / 422 invalid-source deploy errors. Deploys with the restact CLI; includes JS/Python verb templates.
---

# Publishing verbs to a REST:ACT server

> **Prefer the bundled MCP tools when available.** This plugin ships the
> `restact` MCP server (the `restact mcp` bridge, launched via `.mcp.json`) with
> built-in `deploy_verb` / `delete_verb` tools (`mcp__restact__deploy_verb` /
> `mcp__restact__delete_verb`) that wrap the code-management PUT/DELETE below
> and fire `notifications/tools/list_changed` so a newly deployed verb shows
> up in `tools/list` immediately — the "write it, deploy it, call it" forge
> loop, without leaving the MCP session. The same server also has `get_verb`
> (descriptor, policy, and with `source: true` the source text),
> `verb_history`, `get_verb_access` (which definition a path runs and whether the
> caller may run it; needs `verb-access-read`), `rollback_verb` (`sha256`, plus `sourceSha256` and
> `sourceMediaType` from the history entry for a source verb),
> `set_verb_policy` (`read`/`execute`/`write`/`invokerVia` only; an absent key keeps its
> value) and `set_verb_props` (an array); the last two need the operator's
> `RESTACT_MCP_ALLOW_VERB_ADMIN`. On a host advertising
> `verb-conditional-requests`, `delete_verb`, `rollback_verb`, `set_verb_policy`
> and `set_verb_props` take `if_match`, and `deploy_verb` takes
> `if_none_match: "*"` (create-only). `get_verb` then also returns
> `etags` (`code`, `policy`, `props`): pass the matching one as `if_match`. On a host advertising
> `verb-conditional-deployment` it adds `etags.deployment`, the `if_match` of a `deploy_verb` that names an option
> (`etags.code` stays the one for `source` alone). A route with `%`, `\`, `?`, `#` or a `.`/`..`
> segment is refused, never encoded. `deploy_verb` also takes `runs_as`
> (`owner` or `caller`; offered only with `RESTACT_MCP_ALLOW_VERB_ADMIN`) and, on a
> host advertising `verb-http-handler`, `http`, `request_headers`, `http_produces`
> and `redirects` for an HTTP verb (own status, `Location`, header fields), and `verify` and
> `verify_secret` for a signed webhook receiver (feature `webhook-verification`; `references/verifiers.md`;
> the deploy result says it is reachable by signed deliveries only). A
> redeploy keeps the HTTP declaration, with or without other options; `http: false` drops it, except on a
> verb with a `verify` gate, which keeps it until `verify: "none"`.
> An HTTP verb's tool result is `{status, location?, body?}`: read what it returned
> at `structuredContent.body`; a status of 400 or more is a tool error. The
> `restact-mcp:guide/authoring` resource has an HTTP section. The HTTP workflow
> below is the fallback for Codex/Cursor and other MCP-less environments.

> **Iron rule: discover first.** `GET <base>/.well-known/restact` →
> `service.acceptedSourceLanguages` is the list of upload `Content-Type`s that
> won't `415`. No `text/javascript` there = this host has no JS tier; no
> `text/x-python` = no Python tier. `application/wasm` is always accepted.

> **The URL you are given is a base URL** and may carry a path. Append paths to
> it as text, follow `Location` and other URI references by resolving them
> against the request URL, and never try the origin's root
> (`restact-http-basics` has the rule).

> **Then read the OpenAPI document before writing a new verb.**
> `service.openapi` → `GET /openapi.json` (over MCP, a resource) — an already-
> deployed verb turns up there with its `x-restact-verb` descriptor (call
> graph, capabilities, properties), and when the operator supplies a base spec
> (ADR-0055) the data plane you're about to read/write shows up too, with real
> field schemas instead of guessing at property names. Curl/probe only for
> what neither document answers.

> **The `restact` CLI.** Deploys use `restact deploy`. Point it at a server with
> `--url <base-url>` or `RESTACT_URL`, and give it a token in `RESTACT_TOKEN`
> (never on the command line). If `restact` is not on `PATH`, install it with
> `cargo install --locked --rev a05aa521ba71d8e00f79fd38694896edbdbb0ea6 --git https://github.com/restact/restactd restact`. The
> plugin's MCP bootstrap caches the same build under `~/.cache/restact/restact/`.

> On a grant context, a deploy answers `403` `delegation-bound` while the grant is read-only. Ask the user to run
> `restact grant set AGENT --write` in their own terminal; the agent never runs `restact grant` commands
> (see `restact-auth-tokens`).

> A token over plain `http://` to a non-loopback host is refused. Use https, or
> `restact context add NAME --url http://… --allow-plaintext`,
> then target it with `--context NAME`, not `--url` or `RESTACT_URL`.

## Workflow

1. **Check the language** (above) and `service.objectBinding` — under `strict`,
   create the object first (`PUT /act/<obj>`), then deploy, or you get `409`.
2. **Write the verb** — one file, one entry point: `function invoke(input)` /
   `def invoke(input)`. Start from a template in `references/templates/`
   (`hello`, `counter`, `whoami` in both JS and Python). The contract and
   capability globals (`obj`, `caller`, `compose`, `log`): 
   `references/script-verb-contract.md`. **Traps:** input is a string (parse
   JSON yourself); stored property values are typed (`obj.get` returns `3`, `true`, lists; a string stays a string).
3. **Deploy**:

   ```sh
   restact deploy ./wc.js --verb docs:wordCount --kind function
   restact deploy ./wc.js --verb docs:wordCount --kind function \
       --exec public      # a new verb is born owner-only; --exec public lets other callers run it
   restact deploy ./look.js --verb 'rooms/{id}:look' --kind function \
       --lib ./_lib.js
   restact deploy ./sum.js --verb docs:summarize --kind action \
       --calls docs:wordCount
   restact deploy ./wc2.js --verb docs:wordCount --update   # replace code
   ```

   A script verb answers `application/json` unless it declares another `--produces` type; a verb that returns text sets `--produces text/plain`.

   The language comes from the file extension (`.wasm`, `.js`, `.py`); any other
   extension is refused locally. Set the server with `--url <base-url>` or
   `RESTACT_URL` and the token in `RESTACT_TOKEN`. Further flags: `--description`,
   `--input-schema FILE`, `--output-schema FILE` (JSON Schema 2020-12, host feature
   `verb-schemas`), `--fuel`, `--mem-mb`, `--wall-ms`, `--runs-as owner|caller`,
   `--allow <cap>` (needed for `event`, `llm`, `webhook`), `--deny <cap>`, `--create-only`, `--if-match <deploymentTag>` (replace only what you read; feature `verb-conditional-deployment`), and for an HTTP-shaped verb `--http`,
   `--request-header`, `--request-query` (feature `verb-http-query`), `--http-produces`, `--redirects` (host feature `verb-http-handler`). `--update` replaces only the code and takes no other option except `--lib`; where the verb is only inherited, it creates your own definition and says `created`. A deploy of an existing route without `--update` resets every option it leaves out (the policy, the data-property declarations and the capability grants are kept); `restact deploy` warns on stderr, naming the flags, before it does.

   Raw form and every query param (`kind`, `calls`, `produces`, `lang`, `fuel`,
   `mem_mb`, `wall_ms`, `runs_as`, `exec`, `object/compose=deny`, `event/llm/webhook=allow`, and the
   HTTP-verb `http`, `request_headers`, `request_query`, `http_produces`, `redirects`, `verify`, `verify_secret` (`references/verifiers.md`); `runs_as` is `owner|caller`, default `caller`):
   `references/publish-options.md`.
4. **Test immediately** — invoke it (`restact-http-basics` skill,
   `restact call`). A `422` at deploy names the
   syntax error; a runtime exception surfaces as `script-error`, with its
   message and position in `restact_failure` when you may replace the verb.
5. **Set policy if needed** — a new verb is owner-only on hosts advertising
   `verb-private-default` (older hosts: public-read/public-execute/owner-write);
   `exec=public` at deploy opens execution, `PUT …/policy` sets anything else:

   ```sh
   echo '{"execute":["role:member"]}' |
     restact put docs:summarize/policy --content-type application/json
   ```

6. **Iterate / manage** via the `:verb/{code,policy,meta,props}` properties —
   read-back, replace, delete, effective limits: `references/management-plane.md`.

## HTTP-shaped verbs

Deploy with `http` (CLI `--http`; host feature `verb-http-handler`) when the caller needs a `201` with a
`Location`, a `404`/`422` that says why, a redirect or a download name. A script defines `handle(input)` and
returns `{status, headers, body}`; the status table, header rules and `request_headers`/`http_produces`/
`redirects` are in `references/script-verb-contract.md` and `references/publish-options.md`. A refused response
is `500 invalid-verb-response`. `PUT :verb/code` and rollback keep the declaration; a `POST /act/modules` redeploy that omits `http`
(or the bridge's `http: false`) drops it, except on a verify-gated verb, which keeps it until `verify=none`.

## Choosing kind and declaring calls

- `--kind function` = pure, GET-invoked, cacheable, composable freely — and
  **enforced**: a function that writes (`obj.set`) gets `403
  forbidden-side-effect` at runtime. `--kind action` = POST, side effects.
  State one on every upload; there is no default.
- Composition edges must be declared at deploy (`--calls a,b`); an undeclared
  `compose()` call is `403` at runtime. A function may only declare calls to
  functions (`400 invalid-call-graph` otherwise). Each edge's kind is recorded when the
  verb is written: after a callee changes kind, redeploy its callers, or a call over a
  stale function edge is `403 forbidden-side-effect`. Encode each `calls` entry
  and join with a raw `,` (a `,` inside a route is `%2C`; `restact deploy` does this).

## Deploy failures at a glance

| Status | Fix |
|---|---|
| `401` | mutations need a token once auth is on — `restact-auth-tokens` skill |
| `403` | not the route owner / wasm `disallowed-import` |
| `409` | strict binding: `PUT /act/<obj>` first (own the object) |
| `415` | language not in `acceptedSourceLanguages` |
| `422` | syntax error — read `detail`, fix, redeploy |

On a server error, `restact` prints `restact: <restact_code, else title> (HTTP <status>): <detail>`; with `--json` the whole problem is in `error.problem`.

## Bulk publishing (seeding an app's verbs)

Redeploys are idempotent (`POST` on a route you own replaces it), so loop
`restact deploy` over your verb files. For whole-application seeding — object
ordering, shared libs, policies, reset loops — use the
`restact-build-application` skill (restact-builder plugin, if installed).

## Related skills

- `restact-http-basics` — discovery, invoking what you deployed, error triage
- `restact-auth-tokens` — tokens for deploys, verb policy matchers
- `restact-data-plane` — the object data your verbs read/write via `obj.*`
- `restact-rust-verb-sdk` (restact-builder plugin, if installed) — authoring wasm verbs in Rust
