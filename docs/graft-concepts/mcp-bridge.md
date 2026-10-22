---
slug: mcp-bridge
name: 'restact-mcp: the MCP bridge as a pure HTTP client of a REST:ACT host'
type: concept
sources:
  - path: mcp/src/main.rs
  - path: mcp/src/bridge.rs
  - path: mcp/src/host.rs
  - path: mcp/src/tools.rs
  - path: mcp/src/discovery.rs
  - path: mcp/src/route.rs
  - path: mcp/src/resources.rs
  - path: mcp/src/forge.rs
  - path: mcp/CLAUDE.md
  - path: mcp/SPEC-GAPS.md
links:
  - to: discovery-gated-features
    relation: relates
  - to: http-surface
    relation: relates
---

# restact-mcp: the MCP bridge

`mcp/` (crate `restact-mcp`) is an MCP server that is a **pure HTTP client** of any REST:ACT host:
it embeds nothing and grants nothing; its whole authority is the bearer it forwards
(runs-as-caller end to end). There are NO in-process call edges between `mcp/src` and
`host/src` — every hop is HTTP, so the wiring graph cannot connect them; this node does.

The mapping: MCP `tools/list` ← the host's discovery document (`mcp/src/host.rs` `discover`,
`mcp/src/discovery.rs`, encoded into tool names by `mcp/src/tools.rs`); `tools/call` ←
`GET /v1/<obj>:<fn>` / `POST /v1/<obj>:<action>` (`bridge.rs` `call_tool`); `resources/*` ← the
object data plane (`resources.rs`); `deploy_verb`/`delete_verb` ← `PUT`/`DELETE
/v1/<obj>:<verb>/code` (`forge.rs`). Every tool that puts a route or object path into a URL goes
through the one safe route builder, `mcp/src/route.rs`.

Rules live in `mcp/CLAUDE.md` (unindexed): the draft wins over host behavior, unadvertised
features are absent, config is env-only (`RESTACT_MCP_*`), and a gap in the standard is recorded in
`mcp/SPEC-GAPS.md`, never silently worked around. Black-box proof: `mcp/scripts/m*.sh`
(`make mcp-black-box`).
