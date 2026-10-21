---
status: accepted
summary: >-
  The MCP bridge crate and binary are renamed from verbsmith to restact-mcp: env prefix
  RESTACT_MCP_*, serverInfo name and resource URI scheme restact-mcp, release assets restact-mcp-*.
  The bridge is later absorbed into the restact CLI as `restact mcp`; restact-mcp is then removed.
---
# ADR-0122 — Rename the MCP bridge to restact-mcp (restact#376)

Accepted 2026-10-20 (Chris). Driven by restact#376.

## Context

The bridge was written as a standalone project called verbsmith and vendored into this workspace
at `mcp/`. The name says nothing about REST:ACT, and the client CLI is named `restact`. Before the
public release, one name should cover the bridge everywhere a user sees it.

## Decision

| Item | Name |
|---|---|
| Cargo package and binary | `restact-mcp` |
| Environment variables | `RESTACT_MCP_*` (was `VERBSMITH_*`) |
| MCP `serverInfo.name` | `restact-mcp` |
| Resource URI scheme | `restact-mcp:` (`restact-mcp:spec/openapi`, `restact-mcp:guide/authoring`) |
| Release assets | `restact-mcp-<tag>-<target>.tar.gz` |
| Plugin bootstrap and pins | `restact-mcp-bootstrap.sh`, `restact-mcp-pins.env`, `RESTACT_MCP_RELEASE_TAG` |
| Cache directory | `~/.cache/restact/restact-mcp` |
| Rust types | `BridgeServer` and the other `Bridge*` types |

The crate stays in `mcp/`. Host knobs keep their `RESTACT_*` names; only the bridge's own
configuration takes the `RESTACT_MCP_` prefix. The host keeps the exact name `RESTACT_MCP`, the
ADR-0093 facet switch, and the bridge never reads it. Host facet settings added later use
`RESTACT_FACET_MCP_*`.

The bridge is meant to become the `restact mcp` subcommand of the `restact` CLI. Until then it ships
as the standalone `restact-mcp` binary. When the subcommand lands, `restact-mcp` is deleted and the
`RESTACT_MCP_*` variables, the `serverInfo` name and the URI scheme stay as they are, because they
name the bridge and not the binary.

No bridge release has been cut and the pins file is empty, so no installed plugin breaks.

## Consequences

- `make check-old-name` fails on a tracked path or file whose name contains the old name in any
  letter case, and on tracked content containing it, outside this ADR and `scripts/rebrand`.
- ADR and board text that named the old project was rewritten in place, as the 2026-10 rebrand did.
- The downstream rename in stackumi is stackumi/stackumi#680.
