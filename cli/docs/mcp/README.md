# restact mcp

> Every REST:ACT verb is an MCP tool — and an agent that's missing a tool can forge one.

**`restact mcp`** is the MCP bridge for [REST:ACT](https://github.com/stackumi/restactd) hosts,
plus the demo that motivates it: an agent that, mid-task, notices the tool it needs doesn't
exist, **writes it as a verb, deploys it, and uses it** — capability-confined, metered, and
policy-gated the whole way by the host.

MCP standardizes how an agent *discovers and calls* the functionality a service chose to expose;
REST:ACT standardizes how a caller *installs new functionality into* a service, safely. `restact mcp`
is the mechanical bridge between the two — written **once for every REST:ACT host in existence**,
because the discovery document is uniform. Point it at the reference host, at
[sigilverse](https://github.com/cognitivegears/sigilverse), or at any compliant server, and the
service's verbs appear as MCP tools.

## How the bridge maps

| MCP surface | ← REST:ACT surface |
|---|---|
| `tools/list` | the `/.well-known/restact` discovery document (verbs, kinds, limits, declared capabilities) |
| `tools/call` | `GET /v1/<obj>:<fn>` (pure function — host-enforced side-effect-free) / `POST /v1/<obj>:<action>` |
| `resources/list` / `resources/read` | the object data plane (`GET /v1`, `GET /v1/<obj>`) |
| `deploy_verb` (built-in tool) | `POST /v1/modules` for a brand-new route (always create-only, `If-None-Match: *`, on a host with `verb-conditional-requests`) / `PUT /v1/<obj>:<verb>/code` to redeploy an existing one (`Content-Type` = source language; JS/Python tiers need no toolchain) |
| `delete_verb` (built-in tool) | `DELETE /v1/<obj>:<verb>/code` (`if_match` under `verb-conditional-requests`) |
| `get_verb` / `verb_history` (built-in tools) | `GET <obj>:<verb>/meta` + `/policy` (+ `/code` as bounded text with `source: true`) / `GET <obj>:<verb>/history` |
| `rollback_verb` (built-in tool; `RESTACT_MCP_ALLOW_DEPLOY`) | `POST <obj>:<verb>/rollback` (`if_match` under `verb-conditional-requests`) |
| `set_verb_policy` / `set_verb_props` (built-in tools; `RESTACT_MCP_ALLOW_VERB_ADMIN`) | `PUT <obj>:<verb>/policy` (per-action merge) / `PUT <obj>:<verb>/props` (both take `if_match` under `verb-conditional-requests`) |
| `put_blob` / `get_blob` (built-in tools; `RESTACT_MCP_FILE_ROOT`, needs `binary-values`; `put_blob` also `RESTACT_MCP_ALLOW_DATA_WRITES`) | `PUT /v1/<path>` with the raw file bytes and `Content-Type` / `GET /v1/<path>` saved to a file under the root (or base64 with `inline`, at most 64 KiB), returning `{bytes, contentType, etag}`; `put_blob` refuses a JSON-family `content_type` (`application/json`, `text/json`, `+json`), which the host merges into properties instead of storing a blob (use `put_object`) |
| `create_schedule` / `create_subscription` / `delete_registration` (built-in tools; `RESTACT_MCP_ALLOW_REGISTRATIONS`; need `schedules` / `verb-subscriptions`) and `list_registrations` / `get_operation` (read tools; need those features / `async-operations`) | `POST /v1/schedules`, `POST /v1/subscriptions`, `DELETE /v1/{schedules\|subscriptions}/<id>` (`kind` required), `GET /v1/schedules` + `/v1/subscriptions`, `GET /operations/<id>` (DESIGN.md D27) |
| `get_policy` (built-in tool) | `GET /v1/<path>?meta=policy[&raw=1]` (needs `object-policy-read`) |
| `invoke_verb` (built-in tool) | invoke ANY verb by its raw route (function → `GET /v1/<route>`, action → `POST /v1/<route>`), kind resolved from the caller's own discovery, with an unauthenticated `OPTIONS` probe for a route it omits — the always-present escape hatch for MCP clients that cache `tools/list` at connect time and never surface a just-deployed verb's dynamic tool |
| `list_objects` (built-in tool) | `GET /v1` (ACL-filtered object listing, `prefix`/`pageSize`/`pageToken`; the host narrows through the prefix's last `/` when it advertises `object-listing-prefix`, the bridge matches the rest) |
| `get_object` (built-in tool) | `GET /v1/<path>`; the host's `ETag` comes back in the result's `_meta.etag`, to pass as `if_match` to `put_object`/`delete_object` |
| `put_object` (built-in tool) | `PUT /v1/<path>` (upsert-merge; gated by `RESTACT_MCP_ALLOW_DATA_WRITES`) |
| `delete_object` (built-in tool) | `DELETE /v1/<path>` (gated by `RESTACT_MCP_ALLOW_DATA_WRITES`) |
| `notifications/tools/list_changed` | fired after a successful deploy, rollback or delete, so the forged verb appears in the agent's own palette. A 2025-11-25 session gets it on its connection; a 2026-07-28 client receives it on a `subscriptions/listen` stream it opened with `toolsListChanged: true`, tagged with that request's id (stdio and Streamable HTTP alike). The bridge grants `toolsListChanged` only, never prompts, resource changes or per-resource updates |

The bridge is a **pure HTTP client** of the host — it embeds nothing and grants nothing. Its
authority is exactly the bearer token you hand it (runs-as-caller end to end), and everything an
agent deploys through it is confined by the host's capability model: deny-by-default imports,
fuel/epoch/memory metering, per-tenant quotas, and the function/action purity rule — so an agent
can deploy and freely invoke `GET` query verbs with a *server-enforced* guarantee of no side
effects.

## The demo: the forge loop

1. The agent connects over MCP and lists tools — the host's deployed verbs.
2. It's asked a question no tool answers (an aggregate over many objects).
3. It writes a small JavaScript **function** verb (zero capability grants beyond `object` reads),
   deploys it via `deploy_verb`, and the bridge fires `tools/list_changed`.
4. The new tool is in its palette; one `tools/call` returns the answer — no chatty per-object
   round-trips, no intermediate results burning context.

## Agent affordances

An agent that connects to `restact mcp` cold — no repo, no prior knowledge of REST:ACT — gets more
than a bare tool list: `initialize`'s `instructions` give a spec-first numbered recipe (read the
OpenAPI spec resource FIRST, then read/write object data with the built-in data-plane tools, then
invoke domain-logic verb tools, then — when deploy is allowed — forge one) and name both the
embedded authoring guide and, when configured, the spec resource below; every tool advertises the
read-only/idempotent/destructive hints an MCP client can act on without a trial call; a
`restact-mcp:guide/authoring` markdown resource covers the `invoke(input)` entry point, the JS
runtime's `obj.*` surface, and the verb-name grammar; and a `restact-object` resource template gives
the URL shape for the data plane without first listing every object. Discovered tools gain real
`inputSchema`/`outputSchema` shapes
wherever an OpenAPI document describes a route, instead of the permissive fallback — and the bridge
now finds that document on its own (ADR-0054): a REST:ACT host's own discovery-advertised
`service.openapi` (or a conventional `<base>/openapi.json`/`.yaml` probe) is resolved automatically,
no operator configuration required, with `RESTACT_MCP_OPENAPI` remaining as an explicit override for
a host that doesn't advertise one itself, or to pin a specific document. A host that's down when
the bridge starts is retried lazily on the next `tools/list`, so a bridge started before its host
comes up still becomes enriched once it does. Whichever document actually got used is exposed back
to the agent verbatim as a `restact-mcp:spec/openapi` MCP resource (listed alongside the guide
whenever one resolved), so the object/verb landscape it describes doesn't sit invisibly in bridge
config while an agent brute-forces its way to the same information (see SPEC-GAPS.md
(a)/(c)/(g)/(h)/(i) and DESIGN.md's M5, M5-R2, and M6 sections for the full design).

Four built-in tools bridge the object data plane directly, so an agent never has to curl it by
hand: `list_objects`/`get_object` (reads, always present) and `put_object`/`delete_object` (writes,
gated by `RESTACT_MCP_ALLOW_DATA_WRITES` — a false value (`0`/`false`/`off`/`no`) hides them, mirroring `deploy_verb`/
`delete_verb`'s own `RESTACT_MCP_ALLOW_DEPLOY` gate, and independent of it). Every one of the four
names the `restact-mcp:spec/openapi` resource in its own description, so a cold-start agent knows to
read the object landscape's field schemas before guessing at a path (see DESIGN.md's M7 section).

## Status

All milestones landed — the bridge core, the object data plane, the forge (`deploy_verb` /
`delete_verb` + `tools/list_changed`), the scripted end-to-end demo, Streamable HTTP transport +
per-request bearer passthrough + multi-host, cold-start agent affordances (OpenAPI-enriched
schemas, tool annotations, an embedded authoring guide, resource templates, and — per the M5-R2
field-run follow-up — the resolved OpenAPI doc exposed as its own `restact-mcp:spec/openapi`
resource), self-discovered OpenAPI resolution (ADR-0054), data-plane built-in tools +
spec-first server instructions, and the static generic invoker (`invoke_verb`) all work against
the reference host
(295 unit tests; black-box: 19 assertions in `scripts/m0-bridge.sh`, 12 in
`scripts/m1-resources.sh`, 15 in `scripts/m2-forge.sh`, 11 in `scripts/m3-demo.sh`, 30 in
`scripts/m4-transport.sh`, 27 in `scripts/m5-affordances.sh`, 9 in
`scripts/m6-advertised-openapi.sh`, 18 in `scripts/m7-data-tools.sh`, 10 in
`scripts/m8-invoke.sh`). Milestones (black-box suites
`scripts/m<N>-*.sh`, one per milestone, mirroring the sigilverse/REST:ACT convention):

| Milestone | What |
|---|---|
| ✅ M0 — bridge core | stdio MCP server: discovery → `tools/list`, invoke → `tools/call`, RFC 9457 problems → MCP tool errors |
| ✅ M1 — data plane | objects as MCP resources (list + read, `$`-fields intact) |
| ✅ M2 — the forge | `deploy_verb` / `delete_verb` + `tools/list_changed`; deploy gated by `RESTACT_MCP_ALLOW_DEPLOY` |
| ✅ M3 — the demo | scripted end-to-end forge loop (`cli/scripts/mcp/m3-demo.sh`) against a local reference host (the human-runnable walkthrough, with real data, is the workspace root's [`DEMO.md`](../../../DEMO.md), M7) |
| ✅ M4 — transport & multi-host | Streamable HTTP transport (`RESTACT_MCP_LISTEN`), per-request bearer passthrough, multi-host (`RESTACT_MCP_HOSTS`) |
| ✅ M5 — cold-start affordances | operator-supplied OpenAPI schema enrichment (`RESTACT_MCP_OPENAPI`), MCP tool annotations, an embedded `restact-mcp:guide/authoring` resource, resource templates, richer `initialize` instructions; **M5-R2 field-run follow-up:** the same OpenAPI doc served back as a `restact-mcp:spec/openapi` resource, a numbered workflow in `initialize`'s instructions, and a corrected guide (`shapeAt` children are full object paths) |
| ✅ M6 — self-discovered OpenAPI (ADR-0054) | `openapi::resolve`'s per-host chain — env override → discovery-advertised `service.openapi` → conventional `<base>/openapi.json`/`.yaml` probe → none — so a bridge with no `RESTACT_MCP_OPENAPI` configured still gets enrichment from a host that advertises or serves one itself; lazy re-resolution picks up a host that comes up (or starts publishing a document) after the bridge already started, on the next `tools/list` |
| ✅ M7 — data-plane tools + spec-first instructions | four built-in tools bridging `GET /v1`/`GET`/`PUT`/`DELETE /v1/<path>` (`list_objects`/`get_object`/`put_object`/`delete_object`; the two writes gated by `RESTACT_MCP_ALLOW_DATA_WRITES`), plus `initialize`'s instructions rewritten into a spec-first numbered recipe (demo feedback: agents were curling the data plane and never reading the OpenAPI spec resource) |
| ✅ M8 — static generic invocation | the always-present `invoke_verb` built-in: invoke any verb by raw route (function → GET, action → POST, kind resolved from the caller's discovery, with an `OPTIONS` probe for routes it omits), ungated by `RESTACT_MCP_ALLOW_DEPLOY`/`RESTACT_MCP_ALLOW_DATA_WRITES` — the server-side defense against MCP clients that cache `tools/list` at connect time and therefore never see a just-forged verb's dynamic tool, the exact failure a live Claude Agent SDK session hit downstream (M4; see DESIGN.md's M8 section) |
| ✅ M9 — admin plumbing (task 1) | opt-in flags `RESTACT_MCP_ALLOW_VERB_ADMIN`/`RESTACT_MCP_ALLOW_REGISTRATIONS`/`RESTACT_MCP_FILE_ROOT` and the flag matrix (DESIGN.md D22); `if_match`/`idempotency_key`/`filter`/`read_mask` request options refused when the host does not advertise their feature; `RESTACT_MCP_REQUEST_TIMEOUT_SECS`; compact tool output (one minified text block plus `structuredContent`); the `host_features` read tool. The admin tools themselves are declared but answer "not implemented" until D23-D27 |
| ✅ M9 — verb admin (task 3) | `get_verb` (descriptor, policy, source as bounded text), `verb_history`, `rollback_verb`, `set_verb_policy` (per-action merge, no `owner`), `set_verb_props`, `get_policy`; one safe route/URL builder every verb tool shares (refuses `%`, `\`, `?`, `#`, dot segments rather than misaddress a verb); the facet refusal on the object tools (DESIGN.md D24) |
| ✅ M9 — blobs (task 4) | `put_blob`/`get_blob` confined to `RESTACT_MCP_FILE_ROOT` (whole-path resolver: no `..`, absolute path or symlink escape; writes never follow a link, never create directories, land via temp file + rename), `RESTACT_MCP_MAX_BLOB_BYTES` (default 25 MiB), `inline` base64 for at most 64 KiB (DESIGN.md D26) |
| ✅ M9 — `deploy_verb` options (task 2) | limits, `description`, withholds (`compose`/`object_data`/`event`/`llm`), admin-gated `runs_as`/`invoker`/`exec`; options apply to new verbs, and to an existing one on a host advertising `verb-private-default` (one request carrying the unnamed declarations over; refused otherwise); a code redeploy keeps the verb's media type; `created` flag; the D12 `llm` spend-policy warning (DESIGN.md D23) |
| ✅ M9 — registrations and operations (task 5) | `create_schedule`, `create_subscription` (gated on `verb-subscriptions`, never the SSE `event-subscriptions` token), `list_registrations`, `delete_registration` (`kind` required, never inferred from the id) and `get_operation`; the three writes need `RESTACT_MCP_ALLOW_REGISTRATIONS`; targets and topics go through the safe route builder, ids are one plain segment (DESIGN.md D27) |
| ✅ M10 — provenance and delegation (ADR-0109, U4) | `get_provenance` (`GET /v1/<path>?meta=provenance`, listed on `object-provenance`, a read tool with no flag); `get_verb`/`verb_history` pass `boundVia`/`deployedVia` through; a `delegation-bound` 403 becomes the tool error "the permission this session acts under does not allow this; ask the user" (DESIGN.md D28) |

## Build & test

```sh
cargo build -p restact                  # build the CLI, bridge included (feature `mcp`, on by default)
cargo test -p restact                   # unit tests only; black-box milestone suites are make mcp-black-box
cargo clippy -p restact --all-targets -- -D warnings   # strict lints
cargo run -p restact -- mcp             # start the bridge on stdio against $RESTACT_MCP_HOST_URL
```

The demo (M3) needs a running REST:ACT host — `cargo build -p restactd` from the workspace
root (with its prebuilt JS runner, so agent-authored `text/javascript` verbs deploy without a
toolchain), or the container image. Its scripted form is `cli/scripts/mcp/m3-demo.sh` (or
`make mcp-black-box` from the repo root), with its own small inlined seed, independent of any
other corpus. The human-runnable walkthrough is the workspace root's [`DEMO.md`](../../../DEMO.md) (M7), seeded via `scripts/seed-demo.sh` against
a real ~215-record book library.

### Local test prerequisites

The black-box milestone suites (`make mcp-black-box` from the repo root, or the individual
`cli/scripts/mcp/m0-bridge.sh` … `m11-context.sh`) are shell scripts that assert over MCP, so
they additionally need `jq` and `shellcheck` on `PATH`, plus a locally built REST:ACT host and its
JS runner, built once from the workspace root. (`cargo test -p restact` runs only the crate's
unit tests and needs none of that.)

```sh
cargo build -p restactd
bash scripts/build-js-runner.sh   # needs cargo-component + wasm32-wasip2
```

The js-runner build is the heavier, network-dependent step — it isn't part of `cargo build`/`cargo
test` (see `.github/workflows/ci.yml`: the `suites` job builds it once via `make build-runners`
before `scripts/ci/lanes.sh` runs the bridge suites (the `mcp` entry, `make mcp-black-box-run`) alongside the rest of the black-box suites), so this is a
one-time local setup cost, not a per-push one.

## Configuration

**Transport**

- `RESTACT_MCP_LISTEN` — unset (default): serve MCP over stdio, exactly as M0–M3. Set to a
  `host:port` (e.g. `127.0.0.1:8080`) to instead serve MCP's Streamable HTTP transport at
  `http://<host:port>/mcp`. An invalid socket address is a startup error (exit 2, like every configuration error of the bridge). Binding a
  non-loopback address makes any configured `RESTACT_MCP_BEARER`/`RESTACT_MCP_BEARER_<NAME>` the
  default identity for anyone who can reach the port — see DESIGN.md's M4 security note — so
  it **refuses to start** unless `RESTACT_MCP_ALLOW_NONLOOPBACK` is `1` or `true` (any case). Any other value, an empty or `0` or `false` one included, exits 2 naming the variable, on a loopback address too. With the
  acknowledgement the bridge boots and prints one `restact mcp: warning:` line on stderr. Loopback means a
  parsed IP in 127.0.0.0/8 or `::1`; `::ffff:127.0.0.1` is not loopback and needs the
  acknowledgement; hostnames are rejected (no resolver). With it set, the selected `restact`
  context supplies the URL only: neither its stored token nor `RESTACT_TOKEN` becomes the
  default identity (only an explicit `RESTACT_MCP_BEARER` does). The bridge also **refuses to start** (exit 2, naming `RESTACT_URL` and `RESTACT_MCP_HOST_URL`) when no server was chosen, because each HTTP client's own `Authorization` would be forwarded to the unchosen built-in `http://127.0.0.1:8080`. A bad `RESTACT_MCP_LISTEN` value is reported first.

**Host(s)**

- `RESTACT_MCP_HOST_URL` — base URL of the single REST:ACT host to bridge (default `http://127.0.0.1:8080`). Ignored when
  `RESTACT_MCP_HOSTS` is set. When this, `RESTACT_MCP_HOSTS` and every `RESTACT_MCP_BEARER*` variable
  are unset, the host URL and bearer come from the selected `restact` context (`--context`, `--url`),
  and the context's token goes only to that context's own origin. A non-loopback `http://` URL is
  refused at startup (exit 2) when the bridge would send it a token: `RESTACT_MCP_BEARER` applies, or
  `RESTACT_MCP_LISTEN` is set, since each client's own bearer is forwarded. Set
  `RESTACT_MCP_ALLOW_PLAINTEXT` to accept that. Whether or not a token is involved, every explicit
  value must be an `http` or `https` URL with a host and no credentials, query or fragment; anything
  else exits 2, and `RESTACT_MCP_ALLOW_PLAINTEXT` does not excuse it.
- `RESTACT_MCP_ALLOW_PLAINTEXT` — `1`/`true`/`on`/`yes` lets `RESTACT_MCP_HOST_URL` and
  `RESTACT_MCP_HOSTS` name a non-loopback `http://` host that receives a token; `0`/`false`/`off`/`no`
  keeps the rule (the default). Any other value exits 2. It is parsed like the host's
  `RESTACT_PG_ALLOW_PLAINTEXT`.
- `RESTACT_MCP_HOSTS` — named multi-host form, e.g. `alpha=http://a:8080,beta=http://b:8080`.
  **Replaces** `RESTACT_MCP_HOST_URL` entirely when set. Each entry gets the plaintext rule above on its
  own: a non-loopback `http://` entry with a token (its `RESTACT_MCP_BEARER_<NAME>`, else the global
  bearer, or any entry under `RESTACT_MCP_LISTEN`) is refused by name. Each entry's URL must also meet
  the URL rule above, token or not. Each name must match
  `^[a-zA-Z0-9_-]{1,32}$`; duplicate names, empty names/URLs and entries not in `name=url` form are
  startup errors (exit 2) that never quote the entry's text: an entry is named by its position, or by its
  name once that name has passed the name rule. **Any** named
  entry — even a single one — switches the whole bridge into multi-host mode: every bridged tool
  name becomes `<name>--<encoded-route>` (e.g. `alpha--demo__greet`), and `resources/list` entries
  get a `<name>:` prefix on their `name` field (URIs stay the object's real absolute per-host URL,
  unprefixed — see DESIGN.md). A single unnamed host (the `RESTACT_MCP_HOST_URL` default path) gets
  no prefixes anywhere, bit-for-bit the same behavior as M0–M3. `deploy_verb`/`delete_verb` stay
  unprefixed built-ins in every mode; in multi-host mode they gain an optional `host` argument
  (which named host to target — defaults to the first one in `RESTACT_MCP_HOSTS` declaration order).
- `RESTACT_MCP_PAGE_SIZE` — optional; when set, the bridge sends `pageSize=<n>` on every `GET /v1`
  behind `resources/list` (MCP itself has no page-size parameter). Unset → the host's own default
  (1000). **Multi-host caveat:** this only applies in single-host mode. With `RESTACT_MCP_HOSTS` set,
  `resources/list` fetches each host's full listing with no `pageSize`/cursor forwarded at all —
  MCP's single opaque cursor can't multiplex N independent per-host host cursors without inventing
  bridge-side state, so multi-host `resources/list` is deliberately un-paginated (see DESIGN.md).

**Auth**

- `RESTACT_MCP_BEARER` — global fallback bearer token presented to the host(s); the bridge's whole
  authority when nothing more specific applies. Unset → anonymous (the host's posture decides what
  that may do). Neither `RESTACT_MCP_BEARER` nor `RESTACT_TOKEN` is sent to the built-in default
  `http://127.0.0.1:8080` when no host was chosen (no `--url`, `--context`, `RESTACT_URL`,
  `RESTACT_CONTEXT`, current context, `RESTACT_MCP_HOST_URL` or `RESTACT_MCP_HOSTS`), under
  `RESTACT_MCP_LISTEN` too. The bridge then runs anonymously and prints one line on stderr naming
  the variable it held back; set `RESTACT_URL` (or `RESTACT_MCP_HOST_URL`) to send it to a host.
- `RESTACT_MCP_BEARER_<NAME>` — per-host bearer override (`<NAME>` is the host's `RESTACT_MCP_HOSTS`
  name, uppercased, e.g. `RESTACT_MCP_BEARER_ALPHA` for host `alpha`). Only meaningful in multi-host
  mode.
- On the Streamable HTTP transport, a caller's own `Authorization: Bearer <token>` header on a
  given MCP request **overrides everything above for that request** (runs-as-caller passthrough —
  see DESIGN.md's M4 section and the per-request extraction mechanism it cites). Resolution order,
  first match wins: (1) the request's own header (HTTP transport only), (2)
  `RESTACT_MCP_BEARER_<NAME>` for the target host, (3) `RESTACT_MCP_BEARER`, (4) anonymous.

**Other**

The four `RESTACT_MCP_ALLOW_*` switches below (and `RESTACT_MCP_ALLOW_PLAINTEXT`) take `1`/`true`/`on`/`yes` or `0`/`false`/`off`/`no`, in any case. Any other value stops the bridge at startup with exit 2, naming the variable. Unset keeps the default; an empty value is an error.

- `RESTACT_MCP_ALLOW_DEPLOY` — set `0`/`false`/`off`/`no` to hide `deploy_verb`/`delete_verb` and serve a
  read/invoke-only bridge.
- `RESTACT_MCP_ALLOW_DATA_WRITES` — set `0`/`false`/`off`/`no` to hide `put_object`/`delete_object` (the two
  data-plane WRITE built-in tools; M7) — `list_objects`/`get_object` (reads) are never gated by
  this. Independent of `RESTACT_MCP_ALLOW_DEPLOY`: an operator can disable one without the other.
- `RESTACT_MCP_ALLOW_VERB_ADMIN`, `RESTACT_MCP_ALLOW_REGISTRATIONS` — **default closed** (M9, DESIGN.md
  D22): `1`/`true`/`on`/`yes` opens them. Verb admin lists `set_verb_policy`/`set_verb_props` and adds
  `runs_as`/`invoker`/`exec` to `deploy_verb`'s schema; registrations lists `create_schedule`/
  `create_subscription`/`delete_registration` (when the host advertises the feature). A gated
  call is refused with `invalid_params` even if the tool was never listed.
- `RESTACT_MCP_FILE_ROOT` — a directory; unset keeps `put_blob`/`get_blob` absent (`put_blob` also
  needs `RESTACT_MCP_ALLOW_DATA_WRITES`; both need the host to advertise `binary-values`).
- `RESTACT_MCP_MAX_BLOB_BYTES` — the largest file `put_blob` sends and `get_blob` saves, a positive
  integer; unset keeps 26214400 (25 MiB). Over it is a tool error naming this variable.
- `RESTACT_MCP_MAX_SOURCE_BYTES` — the largest source `get_verb` returns, a positive integer; unset
  keeps 262144. Over it is a tool error naming this variable, never a truncation.
- `RESTACT_MCP_REQUEST_TIMEOUT_SECS` — per-request HTTP timeout to the host, a positive integer;
  unset keeps the built-in 30 s. An overrun is a tool error that says it timed out.
- `RESTACT_MCP_OPENAPI` — optional; a file path or `http(s)://` URL to an operator-supplied,
  x-restact-annotated OpenAPI 3.1 document describing the host's verbs (see
  `openapi/`). A tool whose route+method matches an `x-restact-verb` operation in the
  doc gets that operation's `requestBody`/200-response schema as its `inputSchema`/`outputSchema`,
  instead of the permissive `additionalProperties:true` fallback (a schema the verb itself declares, ADR-0137, wins per half; DESIGN.md D29) — enrich-only, never a source of
  truth for what verbs exist (discovery still decides that). A local file that can't be read or
  doesn't parse is a **startup error** (exit 2); a URL that fails to fetch only warns and the bridge
  runs unenriched (from this source — see below). A value whose scheme is `http` or `https`, in any
  case, is a URL; log lines print it without userinfo, query or fragment, and text taken from the
  document or from discovery is cleaned of control characters before it is printed. Loaded once at startup — editing the doc needs a
  bridge restart to take effect. Single-host only; ignored (in favor of the per-host form below)
  once `RESTACT_MCP_HOSTS` is set. **This is now an explicit override, not the only way to get
  enrichment** (ADR-0054, see M6 above): when unset, the bridge instead tries the host's own
  discovery-advertised `service.openapi`, then a conventional `<base>/openapi.json`/`.yaml` probe,
  before finally falling back to the permissive schema — `openapi::resolve` (`src/openapi.rs`).
  Setting this var skips that chain entirely and decides the outcome by itself, exactly as before.
- `RESTACT_MCP_OPENAPI_<NAME>` — the multi-host form of the above (`<NAME>` matches a
  `RESTACT_MCP_HOSTS` entry, uppercased, e.g. `RESTACT_MCP_OPENAPI_ALPHA` for host `alpha`). There is
  no global fallback — one document describes one service, so a host with no `_<NAME>` entry falls
  through to the same discovery-advertised/probe chain as the single-host form.

The host's own variables are separate; `restact mcp` adds no server configuration.

### TLS trust

An `https://` host is verified against the operating system's CA store, the same for `restact mcp` and
the `restact` command ([ADR-0133](../../../spec/decisions/0133-client-https-trust-store.md)). A slim
container base needs the `ca-certificates` package. On Linux, `SSL_CERT_FILE` and `SSL_CERT_DIR` replace
the system store rather than add to it. There is no switch to skip verification. An `http://` host uses a
client with no trust roots, so it needs no CA store; an `http://` host that redirects to https is
refused with a named error, so configure the https URL. The client trusts whatever the machine trusts,
including a TLS-inspection root.

## Repository layout

The bridge is the `mcp` module of the `restact` crate (`cli/` in the restact Cargo workspace; see
`cli/CLAUDE.md`); the workspace root's `Makefile`/`Cargo.toml`/CI own the cross-crate commands.

| Path | What |
|---|---|
| `cli/src/mcp/` | the bridge (Rust; matches the REST:ACT family's pure-Rust, strict-lint posture) |
| `cli/src/*.rs` | the `restact` client core the bridge builds on: `HostClient`, discovery, problems, the route builder |
| `cli/tests/mcp_*.rs`, `cli/tests/fixtures/` | integration tests + suite-owned OpenAPI fixtures (unit tests sit beside the code) |
| `cli/scripts/mcp/` | black-box milestone suites (`m0-bridge.sh` … `m11-context.sh`) + `fixtures/` |
| `cli/docs/mcp/DESIGN.md` | design rationale, per milestone |
| `cli/docs/mcp/SPEC-GAPS.md` | tracked gaps in the REST:ACT standard the bridge surfaced |
| `cli/Cargo.toml` | crate manifest (the `mcp` cargo feature, on by default) |

## Contributing

Tests are the source of truth — extend the black-box milestone suites when you change observable
behavior. Record non-obvious design decisions the way the parent repos do.

## License

Licensed under the [Apache License, Version 2.0](../../../LICENSE), like the rest of restactd.
