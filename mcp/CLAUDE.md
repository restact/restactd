# CLAUDE.md (mcp/)

Guidance for working on the `verbsmith` crate, which lives at `mcp/` in the restact Cargo
workspace. See the root [`CLAUDE.md`](../CLAUDE.md) for the workspace as a whole (toolchain,
`host`/`conformance`, the spec, the plugin system); this file covers what's specific to the bridge.

## What this is

verbsmith is an MCP bridge for REST:ACT hosts, written in Rust. It is a **pure HTTP client** of a
REST:ACT host — it embeds nothing and grants nothing; its whole authority is the bearer token it
forwards (runs-as-caller end to end). The mapping it implements:

- MCP `tools/list` ← the host's `/.well-known/restact` discovery document
- MCP `tools/call` ← `GET /v1/<obj>:<fn>` (pure functions) / `POST /v1/<obj>:<action>`
- MCP `resources/list` / `resources/read` ← the object data plane (`GET /v1`, `GET /v1/<obj>`)
- Built-in `deploy_verb` / `delete_verb` tools ← `PUT`/`DELETE /v1/<obj>:<verb>/code`, followed by `notifications/tools/list_changed` — this powers the "forge loop" demo where an agent writes, deploys, and immediately uses a new verb
- Built-in `invoke_verb` tool ← invoke ANY verb by its raw route (function → GET, action → POST; kind resolved from the discovery snapshot, one-shot re-discovery for a route the bridge hasn't seen) — the always-present, ungated escape hatch for MCP clients that cache `tools/list` at connect time and never surface a just-deployed verb's dynamic tool (M8)
- RFC 9457 problem responses from the host become MCP tool errors

**Current state: all milestones landed** (M0 bridge core → M1 resources → M2 deploy/delete → M3 end-to-end demo → M4 Streamable HTTP transport + auth passthrough + multi-host → M5 cold-start agent affordances → M6 self-discovered OpenAPI resolution, ADR-0054 → M7 data-plane built-in tools + spec-first instructions → M8 static generic invocation, `invoke_verb` → M9 admin plumbing, DESIGN.md D22: opt-in flag matrix, request options, `host_features`, compact output — M9 task 1; `deploy_verb`'s options on new verbs, `created` flag and D12 `llm` warning landed in task 2, D23 (an options redeploy of an existing route is refused); the verb admin tools `get_verb`/`verb_history`/`rollback_verb`/`set_verb_policy`/`set_verb_props`, `get_policy`, the object-tool facet refusal and the ONE safe route builder (`src/route.rs`) landed in task 3, D24 — every tool that puts a route or object path in a URL goes through it, `host.rs`'s `verb_url` re-checks, and a refused route is never encoded; `put_blob`/`get_blob` landed in task 4, D26 — confined to `VERBSMITH_FILE_ROOT` by `src/blobs.rs`'s whole-path resolver, every blob object path through `route::check_blob_path`; `create_schedule`/`create_subscription`/`list_registrations`/`delete_registration`/`get_operation` landed in task 5, D27 — registrations are named collections gated on `schedules`/`verb-subscriptions` (never the SSE `event-subscriptions` token), `delete_registration` requires `kind`, writes need `VERBSMITH_ALLOW_REGISTRATIONS`; M9's bridge surface is complete; M10, D28 — `get_provenance` reads `?meta=provenance` (listed on `object-provenance`, a read tool, no flag), `boundVia`/`deployedVia` pass through verbatim, and a `delegation-bound` 403 is rendered in `Problem::into_tool_error` as "the permission this session acts under does not allow this; ask the user"); see the README milestone table and DESIGN.md's per-milestone sections for how each landed. verbsmith moved into this workspace at `mcp/` as a behavior-preserving vendoring (no bridge behavior changed by the move) so it can evolve alongside the host and ship in the Claude Code plugin; its former standalone repo's demo-only artifacts (`DEMO.md`, `demo.openapi.yaml`, `scripts/seed-demo.sh`, its own `Makefile`/`.mcp.json`/`Cargo.lock`/`rust-toolchain.toml`) were dropped in the move — they live on in that repo's git history, and the human-runnable demo has since been rebuilt at the repo root (`DEMO.md` + `scripts/seed-demo.sh`, a book API against the host's own advertised `/openapi.json`) — and `scripts/m3-demo.sh`'s seed step was inlined (see the script) since it keeps its own small self-contained seed.

## The standard — verbsmith must stay compliant

verbsmith exists to *demonstrate* the REST:ACT standard, so compliance with it is a hard requirement, not a preference. The spec (draft, concepts, registries) is [stackumi/restact-specs](https://github.com/stackumi/restact-specs/); in this repo:

- Spec: [`draft-byrd-restact-protocol-00.md`](https://github.com/stackumi/restact-specs/blob/main/draft-byrd-restact-protocol-00.md) — **the normative protocol** (Internet-Draft source): addressing, function/action taxonomy, capabilities, errors (RFC 9457), discovery, authorization, consistency. When bridge behavior and the draft disagree, the draft wins.
- Spec: [`concepts.md`](https://github.com/stackumi/restact-specs/blob/main/concepts.md) — the conceptual model and rationale; start here for the "why".
- Spec: [`registries/`](https://github.com/stackumi/restact-specs/tree/main/registries/) — IANA-style registries (verb property names, capability interfaces, source languages).
- `spec/decisions/` — ADRs recording the hard-to-reverse choices.
- `openapi/` — the concrete schema of the discovery document and verb descriptors. This is what `tools/list` is built from — keep the bridge's parsing aligned with it, not with what the reference host happens to emit.
- `docs/http-api.md` (and the rest of `docs/`) — practical HTTP surface documentation.
- `conformance/` — the black-box conformance runner, **the executable definition of "compliant"**. It encodes the "small core + advertised optional features" model: verbsmith must likewise treat unadvertised optional features as absent (degrade, don't fail) and never depend on reference-host quirks.
- `examples/` — smaller worked examples shipped with the host.

### Tracking gaps in the standard

If development surfaces a gap in the standard — something the bridge needs that the draft doesn't specify, an ambiguity, or a place where MCP semantics and REST:ACT semantics don't line up — do **not** silently work around it. Record it in `mcp/SPEC-GAPS.md`: what was needed, the recommended change and why, and the interim workaround verbsmith uses. Entries here should be updated when the spec/host resolves them.

## Commands

Run from the **workspace root** unless noted:

- `cargo build -p verbsmith` — build the bridge (or `cargo build --workspace` for everything)
- `cargo test -p verbsmith` — unit tests (run a single test with `cargo test -p verbsmith <name>`)
- `make mcp-black-box` — the thirteen milestone suites in `mcp/scripts/m<N>-*.sh` (`m0-bridge` … `m8-invoke`, `m9-admin`, `m9-blobs`, `m9-registrations`, `m10-provenance`; the suites bind `RESTACT_TEST_PORT` (default 8080), so on a box where something else holds it set `RESTACT_TEST_PORT=<free port>`; m4 also needs `HTTP_PORT` (18080) and port+1 free); folded into `make suites`
- `cargo clippy -p verbsmith --all-targets -- -D warnings` — must pass clean (or `make clippy` for the whole workspace)
- `cargo run -p verbsmith` — start the bridge on stdio against `$VERBSMITH_HOST_URL`

Running the bridge, `make mcp-black-box`, or the M3 demo suite requires a REST:ACT host: `cargo build -p restactd` from the workspace root (`make build`). The black-box suites additionally need `jq` and `shellcheck` on `PATH`, plus the JS runner built once (`make build-js-runner`; needs `cargo-component` + `wasm32-wasip2`, network-dependent — see the root `CLAUDE.md`'s toolchain gotchas). `mcp/scripts/lib.sh` resolves `HOST_BIN`/`JS_RUNNER_WASM` relative to the workspace root automatically (both remain overridable via env).

## Configuration surface

Bridge config is env-only: `VERBSMITH_HOST_URL` (default `http://127.0.0.1:8080`; single unnamed host), `VERBSMITH_HOSTS` (named multi-host form, `name=url,name=url,…`, replaces `VERBSMITH_HOST_URL` when set — see README for the naming rules and the tool/resource prefixing that any named entry enables), `VERBSMITH_LISTEN` (`host:port`; unset = stdio, set = Streamable HTTP at `/mcp`; a non-loopback address refuses to start unless `VERBSMITH_ALLOW_NONLOOPBACK` is set, then boots with one `warning:` line), `VERBSMITH_BEARER` (global fallback bearer; unset = anonymous), `VERBSMITH_BEARER_<NAME>` (per-host override in multi-host mode; a caller's own `Authorization` header on the HTTP transport overrides both, per request), `VERBSMITH_ALLOW_DEPLOY` (`false`/`0` hides `deploy_verb`/`delete_verb`), `VERBSMITH_PAGE_SIZE` (optional; sets the `pageSize` the bridge sends on `GET /v1` behind `resources/list` in single-host mode only — MCP has no page-size param of its own; unset uses the host's own default; multi-host `resources/list` is un-paginated, see DESIGN.md), `VERBSMITH_OPENAPI` / `VERBSMITH_OPENAPI_<NAME>` (optional operator-supplied OpenAPI 3.1 doc, file path or URL, single- and multi-host forms respectively — enriches `tools/list` schemas wherever the doc describes a route; a missing/unparseable file is a startup error, everything else degrades to the M0–M4 permissive schema, see README/DESIGN.md's M5 section — **now an explicit override, not the only source:** when unset, `openapi::resolve` (M6, ADR-0054) tries the host's own discovery-advertised `service.openapi`, then a conventional `<base>/openapi.json`/`.yaml` probe, before falling back to permissive; a host with no env override that's down at startup or hasn't published a document yet is retried lazily on the next `tools/list`, see README/DESIGN.md's M6 section). M9 adds `VERBSMITH_ALLOW_VERB_ADMIN` and `VERBSMITH_ALLOW_REGISTRATIONS` (both **default closed**; `1`/`true` opens), `VERBSMITH_FILE_ROOT` (unset keeps `put_blob`/`get_blob` absent; they also need the host's `binary-values`) and `VERBSMITH_MAX_BLOB_BYTES` (positive integer, default 26214400; `put_blob`'s local cap and `get_blob`'s download bound, D26) and `VERBSMITH_MAX_SOURCE_BYTES` (positive integer, default 262144; the bound on `get_verb`'s source text, D24) and `VERBSMITH_REQUEST_TIMEOUT_SECS` (positive integer; `0`/garbage is a startup error; an overrun is a tool error saying it timed out) — the flag matrix is DESIGN.md D22. `VERBSMITH_ALLOW_VERB_ADMIN` also opens `deploy_verb`'s `runs_as`/`invoker`/`exec` (D23) and lists `set_verb_policy`/`set_verb_props`; `rollback_verb` follows `VERBSMITH_ALLOW_DEPLOY`; the other deploy options sit under `ALLOW_DEPLOY`. A gated tool is checked at call time as well as in `tools/list`. M10 adds no configuration: `get_provenance` follows the host's `object-provenance` token alone. Do not add server-side configuration — host knobs keep their `RESTACT_*` names and live in the host.

## Conventions (mirrors the rest of this workspace)

- Strict lint posture, inherited from the workspace root (`[workspace.lints]` in the root `Cargo.toml`, picked up here via `[lints] workspace = true` in `mcp/Cargo.toml`; the root `clippy.toml` applies by directory walk, so this crate has none of its own): `unsafe_code` forbidden; `clippy::all`, `unwrap_used`, `expect_used`, and `panic` denied in production code. `unwrap`/`expect`/`panic!` **are** allowed inside `#[cfg(test)]` modules.
- Pure Rust, no wasm target: agent-authored verbs run on the host's interpreted JS/Python tiers, so the bridge never builds components.
- Tests are the source of truth: any change to observable behavior should extend the black-box milestone suites (`mcp/scripts/m<N>-*.sh`, one per milestone). Suites start a REST:ACT host plus the bridge and assert over MCP.
- Record non-obvious design decisions in comments, the way the rest of this workspace does (see the existing comments in `mcp/Cargo.toml` for the style).
- License is provisionally `Apache-2.0 OR MIT`, matching the workspace; confirm before any public release.
