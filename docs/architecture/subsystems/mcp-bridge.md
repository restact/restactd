---
slug: mcp-bridge
name: 'restact mcp: the MCP bridge as a pure HTTP client of a REST:ACT host'
sources:
  - path: cli/src/mcp/mod.rs
  - path: cli/src/mcp/bridge.rs
  - path: cli/src/host.rs
  - path: cli/src/grant.rs
  - path: cli/src/mcp/tools.rs
  - path: cli/src/discovery.rs
  - path: cli/src/route.rs
  - path: cli/src/mcp/route.rs
  - path: cli/src/mcp/resources.rs
  - path: cli/src/mcp/strict_json.rs
  - path: cli/src/mcp/forge.rs
  - path: cli/src/mcp/foreign.rs
  - path: cli/src/mcp/write_scope.rs
  - path: cli/CLAUDE.md
  - path: cli/docs/mcp/SPEC-GAPS.md
---

# restact mcp: the MCP bridge

`cli/src/mcp/` implements `restact mcp` (the `mcp` feature of the `restact` crate). It serves
MCP clients and talks to any REST:ACT host over HTTP. It embeds no host and grants no authority
of its own. It acts as the caller using the bearer token it forwards and, when configured,
its file root. A listener shares both with every local process, so it refuses to start with
either unless the operator acknowledges the risk.

There are no in-process references between `cli/src/mcp` and `host/src`. All calls use
HTTP, so no module arrow joins them.

The HTTP client itself is the `restact` library core in `cli/src/`: `HostClient`
(`cli/src/host.rs`), the discovery model (`cli/src/discovery.rs`), RFC 9457 parsing
(`cli/src/problem.rs`), whose error an HTTP verb's answer is and the discovery lookup behind it (`cli/src/http_verb.rs`), the route rules, `resolve_route_kind` and `resolve_route_entry` (`cli/src/route.rs`). `cli/src/mcp/` keeps the
rmcp half, in the same crate.

A grant context (`restact grant create`) holds a rotating grant secret in a per-context store (`cli/src/grant.rs`: a 0600 file under `grants/` next to `config.toml`, locked so only one process exchanges at a time; on macOS the secret is in the login Keychain and the TOML record holds only metadata) and trades it for a 15-minute access token on demand. The commands use it, and so does the stdio bridge, which exchanges for itself on demand (concurrent tool calls share one exchange) and answers an ended grant with a tool error naming `restact grant create`. A listening bridge takes the URL only, and `RESTACT_MCP_HOSTS` or `RESTACT_MCP_HOST_URL` reads no context; `RESTACT_MCP_BEARER` or `RESTACT_TOKEN` beside a grant context exits 2.

The bridge maps MCP requests to the host's API.

- `tools/list` builds a catalog from the host's discovery document (`cli/src/host.rs`,
  `discover`, `cli/src/discovery.rs`). `cli/src/mcp/tools.rs` encodes tool names. The bridge
  rebuilds the catalog per request with the calling credential and never shares it across callers.
- `tools/call` invokes `GET /act/<obj>:<fn>` or `POST /act/<obj>:<action>` (`bridge.rs`, `call_tool`).
- `resources/*` uses the object data plane (`resources.rs`).
- `deploy_verb`/`delete_verb` use `PUT`/`DELETE
/act/<obj>:<verb>/code` (`forge.rs`).

Every tool that puts a route or object path into a URL uses the same safe route builder.
The rules live in `cli/src/route.rs` and the MCP error wrappers in `cli/src/mcp/route.rs`.

A successful host body reaches the caller byte-exact up to the cap (`RESTACT_MCP_MAX_BLOB_BYTES` on the inline object and verb paths, 25 MiB elsewhere), shaped by its media type (ADR-0153): one classifier,
`tools::classify_body`, decides JSON, text or binary for every verb tool, `get_object` and `resources/read`.
It parses JSON with `strict_json.rs`, which refuses a repeated member name, so a tool's text block and its
`structuredContent` never disagree. A JSON body of any type is `structuredContent` for a client that negotiated MCP
2026-07-28; for an older one rmcp keeps the member only when it is an object.

`cli/src/mcp/foreign.rs` is the gate on another principal's stateful actions (`RESTACT_MCP_FOREIGN_ACTIONS`, ADR-0190, D34). Every call re-reads the addressed host's discovery with the call's own bearer and classifies the concrete route as the host would match it (`resolve_route_entry`): only an entry the host marks `ownedByCaller` that does not compose is the caller's, and anything uncertain is foreign. A foreign action is refused or sent with `Restact-Write-Scope: none`; `put_object`/`delete_object` are scoped to their own path, and a foreign registration target is refused. `tools/list` only advises.

With verb deploys off, `delete_object` reads the addressed host's discovery first and asks the host to remove no verb with the object (`_cascade=refuse`), or sends nothing to a host that cannot be asked (ADR-0219, D15 in `cli/docs/mcp/DESIGN.md`).

`cli/src/mcp/write_scope.rs` holds `RESTACT_MCP_WRITE_SCOPE` (ADR-0203, ADR-0187): one table puts each tool, and each resource read by the shape of its route, in a class. `Send` requests carry the scope, `Plain` ones are safe reads on a route the host takes no scope on and go without it, and `Refuse` ones are requests the host cannot bound, refused with nothing sent. A host without `invocation-write-scope` is refused before anything but discovery goes out, and a result whose host echo does not confirm the scope carries a warning. A built-in tool call naming an argument its schema does not list, even with every gate and feature on, is refused before this gate (a tool that lists none ignores `random_string`), and the call itself is never sent; only a `seal` route has its discovery read first, so that its own refusal is the one returned. Two guards keep a mistake from reaching the wire: a unit test fails for a built-in tool with no class, and the client core refuses a request that neither carries the scope nor is marked a plain read.

A verb whose discovery entry carries `httpVerb` is rendered as a `{status, location?, body?}` result envelope with its own error provenance, not by this classifier alone (D32 in `cli/docs/mcp/DESIGN.md`); one gated by `httpVerb.verify` is no tool and has no recipe (D33).

Rules live in `cli/CLAUDE.md`: the draft wins over host behavior, unadvertised
features are absent, config is the `RESTACT_MCP_*` environment with the selected context as the default target, and a gap in the standard is recorded in
`cli/docs/mcp/SPEC-GAPS.md`, never silently worked around. Black-box proof: `cli/scripts/mcp/m*.sh`
(`make mcp-black-box`).
