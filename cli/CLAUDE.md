# CLAUDE.md (cli/)

Guidance for working on the `restact` crate at `cli/`: the client core (library), the `restact`
command line, and the MCP bridge `restact mcp` (`cli/src/mcp/`, cargo feature `mcp`, on by default).
See the root [`CLAUDE.md`](../CLAUDE.md) for the workspace as a whole (toolchain, `host`/`conformance`,
the spec, the plugin system). The command line is documented in [`docs/cli.md`](../docs/cli.md) and its decisions are in
[ADR-0128](../spec/decisions/0128-the-restact-client.md); the rest of this file covers the bridge. The bridge's README, design record and spec gaps are in `cli/docs/mcp/`.

The bridge's async stack (tokio multi-thread, rmcp, axum) is built only with the `mcp` feature, and its
runtime starts only inside `restact mcp` (`cli/src/mcp/mod.rs::run`); the other commands never start
it. `restact mcp` on a build without the feature exits 2, naming the `mcp` feature. The binary without
the bridge is `cargo build -p restact --no-default-features --features cli`.

## What this is

`restact mcp` is an MCP bridge for REST:ACT hosts, written in Rust. (The MCP `serverInfo` name stays
`restact-mcp`; the `RESTACT_MCP_*` variables keep their names.) It is a **pure HTTP client** of a
REST:ACT host — it embeds nothing and grants nothing; its whole authority is the bearer token it
forwards (runs-as-caller end to end) and, when configured, its file root. The mapping it implements:

- MCP `tools/list` ← the host's `/.well-known/restact` discovery document
- MCP `tools/call` ← `GET /act/<obj>:<fn>` (pure functions) / `POST /act/<obj>:<action>`
- MCP `resources/list` / `resources/read` ← the object data plane (`GET /act`, `GET /act/<obj>`)
- Built-in `deploy_verb` / `delete_verb` tools ← `PUT`/`DELETE /act/<obj>:<verb>/code` (and `rollback_verb` ← `POST <obj>:<verb>/rollback`), each followed by `notifications/tools/list_changed` (a 2026-07-28 client receives it on its `subscriptions/listen` stream, `src/mcp/listen.rs`) — this powers the "forge loop" demo where an agent writes, deploys, and immediately uses a new verb
- Built-in `call_function` / `call_action` tools ← call ANY verb by its raw route (function → GET, action → POST; a route of the other kind is refused naming the other tool; kind resolved from the caller's own discovery; a route it omits is probed with an unauthenticated `OPTIONS`, and only a 404 means not deployed, DESIGN.md D19) — the always-present, ungated escape hatch for MCP clients that cache `tools/list` at connect time and never surface a just-deployed verb's dynamic tool (M8)
- RFC 9457 problem responses from the host become MCP tool errors

The bridge's design, decision by decision, is in `cli/docs/mcp/DESIGN.md`. Rules that a change must keep:

- Every tool that puts a route or object path in a URL goes through `cli/src/mcp/route.rs`; `verb_url` in `cli/src/host.rs` re-checks, and a refused route is never encoded. The object tools refuse a path that holds `?`, `#` or `:`, raw or percent-encoded, and name the dedicated tool (D24).
- `put_blob`/`get_blob` stay confined to `RESTACT_MCP_FILE_ROOT` by the whole-path resolver in `cli/src/mcp/blobs.rs`, and every blob object path goes through `route::check_blob_path` (D26).
- An options redeploy of an existing route is refused, with nothing sent, unless the host advertises `verb-private-default`; then it is one `POST /act/modules` that carries over every declaration the caller did not name (a script's exact `application/json` counts as its default and is left out; over an inherited verb `runs_as`, `invoker`, `calls` and `verify` are left out too, and the result says so) and never reads, writes or restores the policy (D23).
- A `deploy_verb` result carries `created`, and a warning when the verb runs as its owner and holds `llm` (D23).
- Registrations are named collections gated on `schedules`/`verb-subscriptions`, never the SSE `event-subscriptions` token; `delete_registration` requires `kind`; writes need `RESTACT_MCP_ALLOW_REGISTRATIONS` (D27).
- `get_provenance` is a read tool listed on `object-provenance`, with no flag; `boundVia`/`deployedVia` pass through verbatim, and `Problem::into_tool_error` renders a `delegation-bound` 403 as "a delegation refused this call; the host's detail says which one" (D28).

## Layout: the client core and the bridge

The protocol-generic HTTP client lives in the `restact` library (`cli/`, package `restact`), which has no rmcp in its
dependency tree. `cli/src/host.rs` is `HostClient` (discover, invoke, objects, deploy, verb properties, blobs,
registrations, the feature constants), `cli/src/discovery.rs` the discovery model, `cli/src/http_verb.rs` whose error an HTTP verb's answer is (shared with the bridge), `cli/src/problem.rs` the RFC 9457
parsing, `cli/src/route.rs` the route rules plus `resolve_route_kind` over `CatalogEntry`s, and `cli/src/testing.rs`
the request-capturing mock host (feature `testing`, off by default, `#[doc(hidden)]`; this crate's own tests turn
it on). The `mcp` module keeps everything MCP-specific: `cli/src/mcp/route.rs` wraps the core's checks in
`invalid_params` errors that name the bridge's tools, `problem.rs` is `ProblemExt::into_tool_error`,
`bearer.rs` reads the caller's bearer off the rmcp request extensions and hands it to
`HostClient::with_bearer`, and `Catalog::resolve_route_kind` calls the core's free function. A protocol-level
change (a new host call, a discovery field, a route rule) goes in `cli/`; the tool that exposes it goes in `cli/src/mcp/`. The bridge's own files are `mod.rs` (startup), `config.rs`
(the `RESTACT_MCP_*` environment), `target.rs` (the default host and bearer from the selected context),
`bridge.rs`, `tools.rs`, `transport.rs` and the rest.

## The standard — `restact mcp` must stay compliant

`restact mcp` exists to *demonstrate* the REST:ACT standard, so compliance with it is a hard requirement, not a preference. The spec (draft, concepts, registries) is [restact/restact](https://github.com/restact/restact/); in this repo:

- Spec: [`draft-byrd-restact-protocol-00.md`](https://github.com/restact/restact/blob/main/draft-byrd-restact-protocol-00.md) — **the normative core protocol** (written as an Internet-Draft, not yet submitted to the IETF): addressing, function/action taxonomy, capabilities, errors (RFC 9457), discovery, authorization, consistency. The core draft has four extension drafts (Objects, Events, Delegation, Connectors) and the Presentation draft, all in the same repository. When bridge behavior and a draft disagree, the draft wins.
- Spec: [`concepts.md`](https://github.com/restact/restact/blob/main/concepts.md) — the conceptual model and rationale; start here for the "why".
- Spec: [`registries/`](https://github.com/restact/restact/tree/main/registries/) — IANA-style registries (verb property names, capability interfaces, source languages).
- `spec/decisions/` — ADRs recording the hard-to-reverse choices.
- `openapi/` — the concrete schema of the discovery document and verb descriptors. This is what `tools/list` is built from — keep the bridge's parsing aligned with it, not with what the reference host happens to emit.
- `docs/http-api.md` (and the rest of `docs/`) — practical HTTP surface documentation.
- `conformance/` — the black-box conformance runner, **the executable definition of "compliant"**. It encodes the "small core + advertised optional features" model: `restact mcp` must likewise treat unadvertised optional features as absent (degrade, don't fail) and never depend on reference-host quirks.
- `examples/` — smaller worked examples shipped with the host.

### Tracking gaps in the standard

If development surfaces a gap in the standard — something the bridge needs that the draft doesn't specify, an ambiguity, or a place where MCP semantics and REST:ACT semantics don't line up — do **not** silently work around it. Record it in `cli/docs/mcp/SPEC-GAPS.md`: what was needed, the recommended change and why, and the interim workaround `restact mcp` uses. Entries here should be updated when the spec/host resolves them.

## Commands

Run from the **workspace root** unless noted:

- `cargo build -p restact` — build the CLI with the bridge (or `cargo build --workspace` for everything)
- `cargo test -p restact` — unit and integration tests (run a single test with `cargo test -p restact <name>`; the `mcp_*` integration tests need the `mcp` feature)
- `make mcp-black-box` — the six suites in `cli/scripts/mcp/` (`m0-core.sh`, `m4-transport.sh`, `m7-data-blobs.sh`, `m9-admin-reg.sh`, `m10-auth-delegation.sh`, `m14-http-verbs.sh`), each a list of named sections (`MCP_SECTIONS`) that must all finish and an exact row count (`MCP_EXPECT_ROWS`); a skipped row is a failure under `CI`; `lib.sh` has the helpers (`refused_as`, `result_ok`, `skip`, `section_done`). The suites bind `RESTACT_TEST_PORT` (default 8080), so on a box where something else holds it set `RESTACT_TEST_PORT=<free port>`; `m4-transport.sh` also needs `PROXY_PORT` (port+1) and `M12_HTTP_PORT` (18081) free; folded into `make suites`
- `cargo clippy -p restact --all-targets -- -D warnings` — must pass clean (or `make clippy` for the whole workspace), and so must the build without the bridge: `cargo clippy -p restact --no-default-features --features cli --lib --bins -- -D warnings` (with `--all-targets` the crate's dev-dependency on itself turns the bridge back on)
- `cargo run -p restact -- mcp` — start the bridge on stdio against `$RESTACT_MCP_HOST_URL`, else the selected context

Running the bridge, `make mcp-black-box`, or the `m0-core.sh` suite requires a REST:ACT host: `cargo build -p restactd` from the workspace root (`make build`). The black-box suites additionally need `jq` and `shellcheck` on `PATH`, plus the JS runner built once (`make build-js-runner`; needs `cargo-component` + `wasm32-wasip2`, network-dependent — see the root `CLAUDE.md`'s toolchain gotchas). `cli/scripts/mcp/lib.sh` resolves `HOST_BIN`/`JS_RUNNER_WASM` relative to the workspace root automatically (both remain overridable via env).

## Configuration surface

Bridge config is the `RESTACT_MCP_*` environment, plus the selected `restact` context as the default target. With neither `RESTACT_MCP_HOSTS` nor `RESTACT_MCP_HOST_URL` set, the host URL and bearer come from the same target precedence as every command (`--url`, `--context`, `RESTACT_URL`, `RESTACT_CONTEXT`, the current context, then the default URL; `cli/src/mcp/target.rs`): a context's stored token goes only to that context's own URL, a grant context gives a stdio bridge its own exchanged token (a listener, the URL only; `RESTACT_MCP_BEARER`, `RESTACT_TOKEN` or a stored token beside it exits 2), an ad hoc target (`--url`, `RESTACT_URL`) gets no stored token (`RESTACT_TOKEN` is sent as `restact get` sends it), and the built-in default `http://127.0.0.1:8080`, used when nothing chose a server, gets neither `RESTACT_TOKEN` nor `RESTACT_MCP_BEARER` (one `restact mcp:` line on stderr names the variable held back), `RESTACT_MCP_BEARER` wins over either token on a chosen server, the config-file refusals of `restact get` apply (an untrusted `config.toml` plus a token exits 2), and `RESTACT_MCP_LISTEN` with no chosen server exits 2. `--url`/`--context` together with `RESTACT_MCP_HOSTS` or `RESTACT_MCP_HOST_URL` is a usage error. `RESTACT_MCP_HOST_URL` (default `http://127.0.0.1:8080`; single unnamed host; when set, the config file is not read), `RESTACT_MCP_ALLOW_PLAINTEXT` (`1`/`true`/`on`/`yes`; without it a non-loopback `http://` target named by `RESTACT_MCP_HOST_URL` or an `RESTACT_MCP_HOSTS` entry exits 2 when a token would be sent to it, i.e. its bearer applies or `RESTACT_MCP_LISTEN` is set; any other value exits 2; checked in `mcp::check_plaintext_targets`), `RESTACT_MCP_HOSTS` (named multi-host form, `name=url,name=url,…`, replaces `RESTACT_MCP_HOST_URL` when set — see README for the naming rules and the tool/resource prefixing that any named entry enables), `RESTACT_MCP_LISTEN` (`host:port`; unset = stdio, set = Streamable HTTP at `/mcp`; a non-loopback address refuses to start unless `RESTACT_MCP_ALLOW_NONLOOPBACK` is `1` or `true` (any case; any other value, empty included, exits 2, loopback listen too), then boots with one `restact mcp: warning:` line), `RESTACT_MCP_BEARER` (global fallback bearer; unset = anonymous), `RESTACT_MCP_ALLOW_SHARED_LISTENER` (strict `parse_switch`; `RESTACT_MCP_LISTEN` together with a non-empty `RESTACT_MCP_FILE_ROOT` or any fallback bearer (`RESTACT_MCP_BEARER` or a `RESTACT_MCP_BEARER_<NAME>`) exits 2 naming the variables unless it is on, since a listener, loopback included, is reachable by every local process; independent of `ALLOW_NONLOOPBACK`; stdio unchanged), `RESTACT_MCP_BEARER_<NAME>` (per-host token in multi-host mode), `RESTACT_MCP_SHARED_BEARER` (strict switch; with two or more hosts, lets `RESTACT_MCP_BEARER` also serve a host with no `RESTACT_MCP_BEARER_<NAME>`, else that mix exits 2 on stdio and under a listener alike; a listener needs it together with `RESTACT_MCP_ALLOW_SHARED_LISTENER`; a host name may not contain `--` or end in `-`), and on the HTTP transport a caller's own `Authorization` header wins for a call addressing one host, while fan-out calls (`tools/list`, `resources/list`) use each host's own token, `RESTACT_MCP_ALLOW_DEPLOY` (`0`/`false`/`off`/`no` hides `deploy_verb`/`delete_verb` and makes `delete_object` keep verbs, DESIGN.md D15; the four tool gates (and `ALLOW_PLAINTEXT`) parse strictly with `config::parse_switch`: `1/true/on/yes` or `0/false/off/no`, anything else exits 2, empty exits 2), `RESTACT_MCP_PAGE_SIZE` (optional; sets the `pageSize` the bridge sends on `GET /act` behind `resources/list` in single-host mode only — MCP has no page-size param of its own; unset uses the host's own default; multi-host `resources/list` is un-paginated, see DESIGN.md), `RESTACT_MCP_OPENAPI` / `RESTACT_MCP_OPENAPI_<NAME>` (optional operator-supplied OpenAPI 3.1 doc, file path or URL, single- and multi-host forms respectively — enriches `tools/list` schemas wherever the doc describes a route; a missing/unparseable local file is a startup error (exit 2), a URL that fails to fetch only warns, everything else degrades to the M0–M4 permissive schema, see README/DESIGN.md's M5 section — **now an explicit override, not the only source:** when unset, `openapi::resolve` (M6, ADR-0054) tries the host's own discovery-advertised `service.openapi`, then a conventional `<base>/openapi.json`/`.yaml` probe, before falling back to permissive; a host with no env override that's down at startup or hasn't published a document yet is retried lazily on the next `tools/list`, see README/DESIGN.md's M6 section). M9 adds `RESTACT_MCP_ALLOW_VERB_ADMIN` and `RESTACT_MCP_ALLOW_REGISTRATIONS` (both **default closed**; `1`/`true`/`on`/`yes` opens), `RESTACT_MCP_FILE_ROOT` (unset keeps `put_blob`/`get_blob` absent; they also need the host's `binary-values`) and `RESTACT_MCP_MAX_BLOB_BYTES` (positive integer, default 26214400; `put_blob`'s local cap, `get_blob`'s download bound, and the cap on a 2xx body `get_object`, `resources/read` and a verb tool return inline, D26) and `RESTACT_MCP_MAX_SOURCE_BYTES` (positive integer, default 262144; the bound on `get_verb`'s source text, D24) and `RESTACT_MCP_REQUEST_TIMEOUT_SECS` (positive integer; `0`/garbage is a startup error; an overrun is a tool error saying it timed out) — the flag matrix is DESIGN.md D22. `RESTACT_MCP_ALLOW_VERB_ADMIN` also opens `deploy_verb`'s `runs_as`/`invoker`/`exec` (D23) and allows `verify=none` (D33) and lists `set_verb_policy`/`set_verb_props`; `rollback_verb` follows `RESTACT_MCP_ALLOW_DEPLOY`; the other deploy options sit under `ALLOW_DEPLOY`. A gated tool is checked at call time as well as in `tools/list`. `RESTACT_MCP_FOREIGN_ACTIONS` (`refuse`/`read-only`/`allow`, default `read-only`, strict; `cli/src/mcp/foreign.rs`, DESIGN.md D34, ADR-0190) gates stateful actions that are not provably the caller's, at listing and at call time. M10 adds no configuration: `get_provenance` follows the host's `object-provenance` token alone. Do not add server-side configuration — host knobs keep their `RESTACT_*` names and live in the host.

## Conventions (mirrors the rest of this workspace)

- Strict lint posture, inherited from the workspace root (`[workspace.lints]` in the root `Cargo.toml`, picked up here via `[lints] workspace = true` in `cli/Cargo.toml`; the root `clippy.toml` applies by directory walk): `unsafe_code` forbidden; `clippy::all`, `unwrap_used`, `expect_used`, and `panic` denied in production code. `unwrap`/`expect`/`panic!` **are** allowed inside `#[cfg(test)]` modules.
- Pure Rust, no wasm target: agent-authored verbs run on the host's interpreted JS/Python tiers, so the bridge never builds components.
- Tests are the source of truth: any change to observable behavior should extend the black-box milestone suites (`cli/scripts/mcp/m<N>-*.sh`, one per milestone). Suites start a REST:ACT host plus the bridge and assert over MCP.
- Record non-obvious design decisions in comments, the way the rest of this workspace does (see the existing comments in `cli/Cargo.toml` for the style).
- `cli/Cargo.toml` takes the workspace's `license` (`Apache-2.0`).
