---
slug: mcp-bridge
name: 'restact mcp: the MCP bridge as a pure HTTP client of a REST:ACT host'
type: concept
sources:
  - path: cli/src/mcp/mod.rs
  - path: cli/src/mcp/bridge.rs
  - path: cli/src/host.rs
  - path: cli/src/mcp/tools.rs
  - path: cli/src/discovery.rs
  - path: cli/src/route.rs
  - path: cli/src/mcp/route.rs
  - path: cli/src/mcp/resources.rs
  - path: cli/src/mcp/forge.rs
  - path: cli/CLAUDE.md
  - path: cli/docs/mcp/SPEC-GAPS.md
links:
  - to: discovery-gated-features
    relation: relates
  - to: http-surface
    relation: relates
---

# restact mcp: the MCP bridge

`cli/src/mcp/` (`restact mcp`, the `mcp` feature of the `restact` crate) is an MCP server that is a **pure HTTP client** of any REST:ACT host:
it embeds nothing and grants nothing; its whole authority is the bearer it forwards
(runs-as-caller end to end). There are NO in-process call edges between `cli/src/mcp` and
`host/src` — every hop is HTTP, so the wiring graph cannot connect them; this node does.

The HTTP client itself is the `restact` library core in `cli/src/`: `HostClient`
(`cli/src/host.rs`), the discovery model (`cli/src/discovery.rs`), RFC 9457 parsing
(`cli/src/problem.rs`), the route rules and `resolve_route_kind` (`cli/src/route.rs`). `cli/src/mcp/` keeps the
rmcp half, in the same crate.

The mapping: MCP `tools/list` ← the host's discovery document (`cli/src/host.rs` `discover`,
`cli/src/discovery.rs`, encoded into tool names by `cli/src/mcp/tools.rs`); `tools/call` ←
`GET /v1/<obj>:<fn>` / `POST /v1/<obj>:<action>` (`bridge.rs` `call_tool`); `resources/*` ← the
object data plane (`resources.rs`); `deploy_verb`/`delete_verb` ← `PUT`/`DELETE
/v1/<obj>:<verb>/code` (`forge.rs`). Every tool that puts a route or object path into a URL goes
through the one safe route builder: the rules in `cli/src/route.rs`, the MCP error wrappers in
`cli/src/mcp/route.rs`.

Rules live in `cli/CLAUDE.md` (unindexed): the draft wins over host behavior, unadvertised
features are absent, config is the `RESTACT_MCP_*` environment with the selected context as the default target, and a gap in the standard is recorded in
`cli/docs/mcp/SPEC-GAPS.md`, never silently worked around. Black-box proof: `cli/scripts/mcp/m*.sh`
(`make mcp-black-box`).
