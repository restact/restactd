# verbsmith

> Every REST:ACT verb is an MCP tool — and an agent that's missing a tool can forge one.

**verbsmith** is the MCP bridge for [REST:ACT](https://github.com/stackumi/restactd) hosts,
plus the demo that motivates it: an agent that, mid-task, notices the tool it needs doesn't
exist, **writes it as a verb, deploys it, and uses it** — capability-confined, metered, and
policy-gated the whole way by the host.

MCP standardizes how an agent *discovers and calls* the functionality a service chose to expose;
REST:ACT standardizes how a caller *installs new functionality into* a service, safely. verbsmith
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
| `rollback_verb` (built-in tool; `VERBSMITH_ALLOW_DEPLOY`) | `POST <obj>:<verb>/rollback` (`if_match` under `verb-conditional-requests`) |
| `set_verb_policy` / `set_verb_props` (built-in tools; `VERBSMITH_ALLOW_VERB_ADMIN`) | `PUT <obj>:<verb>/policy` (per-action merge) / `PUT <obj>:<verb>/props` (both take `if_match` under `verb-conditional-requests`) |
| `put_blob` / `get_blob` (built-in tools; `VERBSMITH_FILE_ROOT`, needs `binary-values`; `put_blob` also `VERBSMITH_ALLOW_DATA_WRITES`) | `PUT /v1/<path>` with the raw file bytes and `Content-Type` / `GET /v1/<path>` saved to a file under the root (or base64 with `inline`, at most 64 KiB), returning `{bytes, contentType, etag}`; `put_blob` refuses a JSON-family `content_type` (`application/json`, `text/json`, `+json`), which the host merges into properties instead of storing a blob (use `put_object`) |
| `create_schedule` / `create_subscription` / `delete_registration` (built-in tools; `VERBSMITH_ALLOW_REGISTRATIONS`; need `schedules` / `verb-subscriptions`) and `list_registrations` / `get_operation` (read tools; need those features / `async-operations`) | `POST /v1/schedules`, `POST /v1/subscriptions`, `DELETE /v1/{schedules\|subscriptions}/<id>` (`kind` required), `GET /v1/schedules` + `/v1/subscriptions`, `GET /operations/<id>` (DESIGN.md D27) |
| `get_policy` (built-in tool) | `GET /v1/<path>?meta=policy[&raw=1]` (needs `object-policy-read`) |
| `invoke_verb` (built-in tool) | invoke ANY verb by its raw route (function → `GET /v1/<route>`, action → `POST /v1/<route>`), kind resolved from discovery with a one-shot re-discovery for a route the bridge hasn't seen yet — the always-present escape hatch for MCP clients that cache `tools/list` at connect time and never surface a just-deployed verb's dynamic tool |
| `list_objects` (built-in tool) | `GET /v1` (ACL-filtered object listing, `prefix`/`pageSize`/`pageToken`; the host narrows through the prefix's last `/` when it advertises `object-listing-prefix`, the bridge matches the rest) |
| `get_object` (built-in tool) | `GET /v1/<path>` |
| `put_object` (built-in tool) | `PUT /v1/<path>` (upsert-merge; gated by `VERBSMITH_ALLOW_DATA_WRITES`) |
| `delete_object` (built-in tool) | `DELETE /v1/<path>` (gated by `VERBSMITH_ALLOW_DATA_WRITES`) |
| `notifications/tools/list_changed` | fired after a successful deploy/delete, so the forged verb appears in the agent's own palette |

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

An agent that connects to verbsmith cold — no repo, no prior knowledge of REST:ACT — gets more
than a bare tool list: `initialize`'s `instructions` give a spec-first numbered recipe (read the
OpenAPI spec resource FIRST, then read/write object data with the built-in data-plane tools, then
invoke domain-logic verb tools, then — when deploy is allowed — forge one) and name both the
embedded authoring guide and, when configured, the spec resource below; every tool advertises the
read-only/idempotent/destructive hints an MCP client can act on without a trial call; a
`verbsmith:guide/authoring` markdown resource covers the `invoke(input)` entry point, the JS
runtime's `obj.*` surface, and the verb-name grammar; and a `restact-object` resource template gives
the URL shape for the data plane without first listing every object. Discovered tools gain real
`inputSchema`/`outputSchema` shapes
wherever an OpenAPI document describes a route, instead of the permissive fallback — and the bridge
now finds that document on its own (ADR-0054): a REST:ACT host's own discovery-advertised
`service.openapi` (or a conventional `<base>/openapi.json`/`.yaml` probe) is resolved automatically,
no operator configuration required, with `VERBSMITH_OPENAPI` remaining as an explicit override for
a host that doesn't advertise one itself, or to pin a specific document. A host that's down when
the bridge starts is retried lazily on the next `tools/list`, so a bridge started before its host
comes up still becomes enriched once it does. Whichever document actually got used is exposed back
to the agent verbatim as a `verbsmith:spec/openapi` MCP resource (listed alongside the guide
whenever one resolved), so the object/verb landscape it describes doesn't sit invisibly in bridge
config while an agent brute-forces its way to the same information (see SPEC-GAPS.md
(a)/(c)/(g)/(h)/(i) and DESIGN.md's M5, M5-R2, and M6 sections for the full design).

Four built-in tools bridge the object data plane directly, so an agent never has to curl it by
hand: `list_objects`/`get_object` (reads, always present) and `put_object`/`delete_object` (writes,
gated by `VERBSMITH_ALLOW_DATA_WRITES` — `false`/`0` hides them, mirroring `deploy_verb`/
`delete_verb`'s own `VERBSMITH_ALLOW_DEPLOY` gate, and independent of it). Every one of the four
names the `verbsmith:spec/openapi` resource in its own description, so a cold-start agent knows to
read the object landscape's field schemas before guessing at a path (see DESIGN.md's M7 section).

## Status

All milestones landed — the bridge core, the object data plane, the forge (`deploy_verb` /
`delete_verb` + `tools/list_changed`), the scripted end-to-end demo, Streamable HTTP transport +
per-request bearer passthrough + multi-host, cold-start agent affordances (OpenAPI-enriched
schemas, tool annotations, an embedded authoring guide, resource templates, and — per the M5-R2
field-run follow-up — the resolved OpenAPI doc exposed as its own `verbsmith:spec/openapi`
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
| ✅ M2 — the forge | `deploy_verb` / `delete_verb` + `tools/list_changed`; deploy gated by `VERBSMITH_ALLOW_DEPLOY` |
| ✅ M3 — the demo | scripted end-to-end forge loop (`scripts/m3-demo.sh`) against a local reference host (the human-runnable walkthrough that once accompanied it predates the crate's move into this workspace and lives in the archived standalone verbsmith repo's git history — but the demo itself is back, with real data, as the workspace root's [`DEMO.md`](../DEMO.md), M7) |
| ✅ M4 — transport & multi-host | Streamable HTTP transport (`VERBSMITH_LISTEN`), per-request bearer passthrough, multi-host (`VERBSMITH_HOSTS`) |
| ✅ M5 — cold-start affordances | operator-supplied OpenAPI schema enrichment (`VERBSMITH_OPENAPI`), MCP tool annotations, an embedded `verbsmith:guide/authoring` resource, resource templates, richer `initialize` instructions; **M5-R2 field-run follow-up:** the same OpenAPI doc served back as a `verbsmith:spec/openapi` resource, a numbered workflow in `initialize`'s instructions, and a corrected guide (`shapeAt` children are full object paths) |
| ✅ M6 — self-discovered OpenAPI (ADR-0054) | `openapi::resolve`'s per-host chain — env override → discovery-advertised `service.openapi` → conventional `<base>/openapi.json`/`.yaml` probe → none — so a bridge with no `VERBSMITH_OPENAPI` configured still gets enrichment from a host that advertises or serves one itself; lazy re-resolution picks up a host that comes up (or starts publishing a document) after the bridge already started, on the next `tools/list` |
| ✅ M7 — data-plane tools + spec-first instructions | four built-in tools bridging `GET /v1`/`GET`/`PUT`/`DELETE /v1/<path>` (`list_objects`/`get_object`/`put_object`/`delete_object`; the two writes gated by `VERBSMITH_ALLOW_DATA_WRITES`), plus `initialize`'s instructions rewritten into a spec-first numbered recipe (demo feedback: agents were curling the data plane and never reading the OpenAPI spec resource) |
| ✅ M8 — static generic invocation | the always-present `invoke_verb` built-in: invoke any verb by raw route (function → GET, action → POST, kind resolved from the discovery snapshot with a one-shot re-discovery for unknown routes), ungated by `VERBSMITH_ALLOW_DEPLOY`/`VERBSMITH_ALLOW_DATA_WRITES` — the server-side defense against MCP clients that cache `tools/list` at connect time and therefore never see a just-forged verb's dynamic tool, the exact failure a live Claude Agent SDK session hit downstream (tabularasa M4; see DESIGN.md's M8 section) |
| ✅ M9 — admin plumbing (task 1) | opt-in flags `VERBSMITH_ALLOW_VERB_ADMIN`/`VERBSMITH_ALLOW_REGISTRATIONS`/`VERBSMITH_FILE_ROOT` and the flag matrix (DESIGN.md D22); `if_match`/`idempotency_key`/`filter`/`read_mask` request options refused when the host does not advertise their feature; `VERBSMITH_REQUEST_TIMEOUT_SECS`; compact tool output (one minified text block plus `structuredContent`); the `host_features` read tool. The admin tools themselves are declared but answer "not implemented" until D23-D27 |
| ✅ M9 — verb admin (task 3) | `get_verb` (descriptor, policy, source as bounded text), `verb_history`, `rollback_verb`, `set_verb_policy` (per-action merge, no `owner`), `set_verb_props`, `get_policy`; one safe route/URL builder every verb tool shares (refuses `%`, `\`, `?`, `#`, dot segments rather than misaddress a verb); the facet refusal on the object tools (DESIGN.md D24) |
| ✅ M9 — blobs (task 4) | `put_blob`/`get_blob` confined to `VERBSMITH_FILE_ROOT` (whole-path resolver: no `..`, absolute path or symlink escape; writes never follow a link, never create directories, land via temp file + rename), `VERBSMITH_MAX_BLOB_BYTES` (default 25 MiB), `inline` base64 for at most 64 KiB (DESIGN.md D26) |
| ✅ M9 — `deploy_verb` options (task 2) | limits, `description`, withholds (`compose`/`object_data`/`event`/`llm`), admin-gated `runs_as`/`invoker`/`exec`; options apply to new verbs, and to an existing one on a host advertising `verb-private-default` (one request carrying the unnamed declarations over; refused otherwise); a code redeploy keeps the verb's media type; `created` flag; the D12 `llm` spend-policy warning (DESIGN.md D23) |
| ✅ M9 — registrations and operations (task 5) | `create_schedule`, `create_subscription` (gated on `verb-subscriptions`, never the SSE `event-subscriptions` token), `list_registrations`, `delete_registration` (`kind` required, never inferred from the id) and `get_operation`; the three writes need `VERBSMITH_ALLOW_REGISTRATIONS`; targets and topics go through the safe route builder, ids are one plain segment (DESIGN.md D27) |
| ✅ M10 — provenance and delegation (ADR-0109, U4) | `get_provenance` (`GET /v1/<path>?meta=provenance`, listed on `object-provenance`, a read tool with no flag); `get_verb`/`verb_history` pass `boundVia`/`deployedVia` through; a `delegation-bound` 403 becomes the tool error "the permission this session acts under does not allow this; ask the user" (DESIGN.md D28) |

## Build & test

```sh
cargo build -p verbsmith              # build the bridge
cargo test -p verbsmith               # unit tests only; black-box milestone suites are make mcp-black-box
cargo clippy -p verbsmith --all-targets -- -D warnings   # strict lints
cargo run -p verbsmith                # start the bridge on stdio against $VERBSMITH_HOST_URL
```

The demo (M3) needs a running REST:ACT host — `cargo build -p restactd` from the workspace
root (with its prebuilt JS runner, so agent-authored `text/javascript` verbs deploy without a
toolchain), or the container image. Its scripted form is `scripts/m3-demo.sh` (from `mcp/`, or
`make mcp-black-box` from the repo root), with its own small inlined seed, independent of any
other corpus. The human-runnable walkthrough that once accompanied this crate before its move
into this workspace lives on in the archived standalone verbsmith repo's git history; the demo is
back as the workspace root's [`DEMO.md`](../DEMO.md) (M7), seeded via `scripts/seed-demo.sh` against
a real ~215-record book library.

### Local test prerequisites

The black-box milestone suites (`make mcp-black-box` from the repo root, or the individual
`mcp/scripts/m0-bridge.sh` … `m10-provenance.sh`) are shell scripts that assert over MCP, so
they additionally need `jq` and `shellcheck` on `PATH`, plus a locally built REST:ACT host and its
JS runner, built once from the workspace root. (`cargo test -p verbsmith` runs only the crate's
unit tests and needs none of that.)

```sh
cargo build -p restactd
bash scripts/build-js-runner.sh   # needs cargo-component + wasm32-wasip2
```

The js-runner build is the heavier, network-dependent step — it isn't part of `cargo build`/`cargo
test` (see `.github/workflows/ci.yml`: the `suites` job builds it once via `make build-runners`
before running `make mcp-black-box` alongside the rest of the black-box suites), so this is a
one-time local setup cost, not a per-push one.

## Configuration

**Transport**

- `VERBSMITH_LISTEN` — unset (default): serve MCP over stdio, exactly as M0–M3. Set to a
  `host:port` (e.g. `127.0.0.1:8080`) to instead serve MCP's Streamable HTTP transport at
  `http://<host:port>/mcp`. An invalid socket address is a startup error. Binding a
  non-loopback address makes any configured `VERBSMITH_BEARER`/`VERBSMITH_BEARER_<NAME>` the
  default identity for anyone who can reach the port — see DESIGN.md's M4 security note — so
  it **refuses to start** unless `VERBSMITH_ALLOW_NONLOOPBACK` is set (any value). With the
  acknowledgement the bridge boots and prints one `warning:` line on stderr. Loopback means a
  parsed IP in 127.0.0.0/8 or `::1`; `::ffff:127.0.0.1` is not loopback and needs the
  acknowledgement; hostnames are rejected (no resolver).

**Host(s)**

- `VERBSMITH_HOST_URL` — base URL of the single REST:ACT host to bridge (default
  `http://127.0.0.1:8080`). Ignored when `VERBSMITH_HOSTS` is set.
- `VERBSMITH_HOSTS` — named multi-host form, e.g. `alpha=http://a:8080,beta=http://b:8080`.
  **Replaces** `VERBSMITH_HOST_URL` entirely when set. Each name must match
  `^[a-zA-Z0-9_-]{1,32}$`; duplicate names and empty names/URLs are startup errors. **Any** named
  entry — even a single one — switches the whole bridge into multi-host mode: every bridged tool
  name becomes `<name>--<encoded-route>` (e.g. `alpha--demo__greet`), and `resources/list` entries
  get a `<name>:` prefix on their `name` field (URIs stay the object's real absolute per-host URL,
  unprefixed — see DESIGN.md). A single unnamed host (the `VERBSMITH_HOST_URL` default path) gets
  no prefixes anywhere, bit-for-bit the same behavior as M0–M3. `deploy_verb`/`delete_verb` stay
  unprefixed built-ins in every mode; in multi-host mode they gain an optional `host` argument
  (which named host to target — defaults to the first one in `VERBSMITH_HOSTS` declaration order).
- `VERBSMITH_PAGE_SIZE` — optional; when set, the bridge sends `pageSize=<n>` on every `GET /v1`
  behind `resources/list` (MCP itself has no page-size parameter). Unset → the host's own default
  (1000). **Multi-host caveat:** this only applies in single-host mode. With `VERBSMITH_HOSTS` set,
  `resources/list` fetches each host's full listing with no `pageSize`/cursor forwarded at all —
  MCP's single opaque cursor can't multiplex N independent per-host host cursors without inventing
  bridge-side state, so multi-host `resources/list` is deliberately un-paginated (see DESIGN.md).

**Auth**

- `VERBSMITH_BEARER` — global fallback bearer token presented to the host(s); the bridge's whole
  authority when nothing more specific applies. Unset → anonymous (the host's posture decides what
  that may do).
- `VERBSMITH_BEARER_<NAME>` — per-host bearer override (`<NAME>` is the host's `VERBSMITH_HOSTS`
  name, uppercased, e.g. `VERBSMITH_BEARER_ALPHA` for host `alpha`). Only meaningful in multi-host
  mode.
- On the Streamable HTTP transport, a caller's own `Authorization: Bearer <token>` header on a
  given MCP request **overrides everything above for that request** (runs-as-caller passthrough —
  see DESIGN.md's M4 section and the per-request extraction mechanism it cites). Resolution order,
  first match wins: (1) the request's own header (HTTP transport only), (2)
  `VERBSMITH_BEARER_<NAME>` for the target host, (3) `VERBSMITH_BEARER`, (4) anonymous.

**Other**

- `VERBSMITH_ALLOW_DEPLOY` — set `false`/`0` to hide `deploy_verb`/`delete_verb` and serve a
  read/invoke-only bridge.
- `VERBSMITH_ALLOW_DATA_WRITES` — set `false`/`0` to hide `put_object`/`delete_object` (the two
  data-plane WRITE built-in tools; M7) — `list_objects`/`get_object` (reads) are never gated by
  this. Independent of `VERBSMITH_ALLOW_DEPLOY`: an operator can disable one without the other.
- `VERBSMITH_ALLOW_VERB_ADMIN`, `VERBSMITH_ALLOW_REGISTRATIONS` — **default closed** (M9, DESIGN.md
  D22): `1`/`true` opens them. Verb admin lists `set_verb_policy`/`set_verb_props` and adds
  `runs_as`/`invoker`/`exec` to `deploy_verb`'s schema; registrations lists `create_schedule`/
  `create_subscription`/`delete_registration` (when the host advertises the feature). A gated
  call is refused with `invalid_params` even if the tool was never listed.
- `VERBSMITH_FILE_ROOT` — a directory; unset keeps `put_blob`/`get_blob` absent (`put_blob` also
  needs `VERBSMITH_ALLOW_DATA_WRITES`; both need the host to advertise `binary-values`).
- `VERBSMITH_MAX_BLOB_BYTES` — the largest file `put_blob` sends and `get_blob` saves, a positive
  integer; unset keeps 26214400 (25 MiB). Over it is a tool error naming this variable.
- `VERBSMITH_MAX_SOURCE_BYTES` — the largest source `get_verb` returns, a positive integer; unset
  keeps 262144. Over it is a tool error naming this variable, never a truncation.
- `VERBSMITH_REQUEST_TIMEOUT_SECS` — per-request HTTP timeout to the host, a positive integer;
  unset keeps the built-in 30 s. An overrun is a tool error that says it timed out.
- `VERBSMITH_OPENAPI` — optional; a file path or `http(s)://` URL to an operator-supplied,
  x-restact-annotated OpenAPI 3.1 document describing the host's verbs (see
  `openapi/`). A tool whose route+method matches an `x-restact-verb` operation in the
  doc gets that operation's `requestBody`/200-response schema as its `inputSchema`/`outputSchema`,
  instead of the permissive `additionalProperties:true` fallback — enrich-only, never a source of
  truth for what verbs exist (discovery still decides that). A file path that doesn't exist or
  doesn't parse is a **startup error**; a URL that fails to fetch only warns and the bridge runs
  unenriched (from this source — see below). Loaded once at startup — editing the doc needs a
  bridge restart to take effect. Single-host only; ignored (in favor of the per-host form below)
  once `VERBSMITH_HOSTS` is set. **This is now an explicit override, not the only way to get
  enrichment** (ADR-0054, see M6 above): when unset, the bridge instead tries the host's own
  discovery-advertised `service.openapi`, then a conventional `<base>/openapi.json`/`.yaml` probe,
  before finally falling back to the permissive schema — `openapi::resolve` (`src/openapi.rs`).
  Setting this var skips that chain entirely and decides the outcome by itself, exactly as before.
- `VERBSMITH_OPENAPI_<NAME>` — the multi-host form of the above (`<NAME>` matches a
  `VERBSMITH_HOSTS` entry, uppercased, e.g. `VERBSMITH_OPENAPI_ALPHA` for host `alpha`). There is
  no global fallback — one document describes one service, so a host with no `_<NAME>` entry falls
  through to the same discovery-advertised/probe chain as the single-host form.

Host-side knobs keep their `RESTACT_*` names — verbsmith adds no server configuration.

## Repository layout

This crate lives at `mcp/` in the restact Cargo workspace (vendored, not a sibling checkout — see
`CLAUDE.md`); the workspace root's `Makefile`/`Cargo.toml`/CI own the cross-crate commands.

| Path | What |
|---|---|
| `mcp/src/` | the bridge (Rust; matches the REST:ACT family's pure-Rust, strict-lint posture) |
| `mcp/tests/` | unit tests + `fixtures/` (suite-owned OpenAPI fixtures) |
| `mcp/scripts/` | black-box milestone suites (`m0-bridge.sh` … `m10-provenance.sh`) + `fixtures/` |
| `mcp/DESIGN.md` | design rationale, per milestone |
| `mcp/SPEC-GAPS.md` | tracked gaps in the REST:ACT standard the bridge surfaced |
| `mcp/Cargo.toml` | crate manifest (workspace member; `verbsmith` binary) |

## Contributing

Tests are the source of truth — extend the black-box milestone suites when you change observable
behavior. Record non-obvious design decisions the way the parent repos do.

## License

Provisionally `Apache-2.0 OR MIT` (to be confirmed before public release) — matching
[restact](https://github.com/stackumi/restactd) and
[sigilverse](https://github.com/cognitivegears/sigilverse).
