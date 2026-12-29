---
status: accepted
summary: >-
  The MCP bridge is named restact-mcp where it names itself: env prefix RESTACT_MCP_*, serverInfo name
  and resource URI scheme. It runs as `restact mcp` (ADR-0128); there is no restact-mcp package or binary.
---
# ADR-0122 — Rename the MCP bridge to restact-mcp (restact#376)

Accepted 2026-10-20. Driven by restact#376.

## Context

One name covers the bridge everywhere a user sees it. The client CLI is named `restact`, and
[ADR-0128](0128-the-restact-client.md) makes the bridge its `restact mcp` subcommand.

## Decision

| Item | Name |
|---|---|
| Cargo package and binary | `restact`, run as `restact mcp` (ADR-0128) |
| Environment variables | `RESTACT_MCP_*` |
| MCP `serverInfo.name` | `restact-mcp` |
| Resource URI scheme | `restact-mcp:` (`restact-mcp:spec/openapi`, `restact-mcp:guide/authoring`) |
| Release assets | `restact-<tag>-<target>.tar.gz` |
| Plugin bootstrap and pins | `restact-bootstrap.sh`, `restact-pins.env`, `RESTACT_MCP_RELEASE_TAG` |
| Cache directory | `~/.cache/restact/restact` |
| Rust types | `BridgeServer` and the other `Bridge*` types |

The bridge's code is in `cli/src/mcp/`. Host knobs keep their `RESTACT_*` names; only the bridge's own
configuration takes the `RESTACT_MCP_` prefix. The host keeps the exact name `RESTACT_MCP`, the
ADR-0093 facet switch, and the bridge never reads it. Host facet settings added later use
`RESTACT_FACET_MCP_*`.

The `RESTACT_MCP_*` variables, the `serverInfo` name and the URI scheme name the bridge and not the binary.
There is no `restact-mcp` package or binary.

## Consequences

- `make check-old-name` fails on a tracked path or file whose name contains `verbsmith` in any
  letter case, and on tracked content containing it, outside this ADR and `scripts/rebrand`.
- Embedders make the same rename downstream.
