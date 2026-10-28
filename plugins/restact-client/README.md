# restact-client

Agent skills for **using a live REST:ACT server** over HTTP — no checkout of
the restact repo required, just a server URL (and a credential, if the server
has auth configured).

Give your agent a base URL and a task ("publish a JS verb to
http://localhost:8080 that counts words"); the skills handle the rest —
discovery-first, feature-gated, with the curl sharp edges scripted away.

## Bundled MCP server

On Claude Code, installing this plugin also registers a live MCP server named
`restact` (`.mcp.json` → `mcp/restact-bootstrap.sh mcp`, wrapping the
`restact mcp` bridge) — so an agent gets real `mcp__restact__*` tools (one per
discovered verb, plus `deploy_verb`/`delete_verb`) and resources (the object
data plane) against whatever server you configure, no HTTP scripting
required. The bridge picks its host in this order:

1. The environment: `RESTACT_MCP_HOST_URL` (one host) or `RESTACT_MCP_HOSTS` (several), with
   `RESTACT_MCP_BEARER` as the token. Set them where you launch Claude Code.
2. The selected `restact` context and its stored token. Pick one with
   `restact context add NAME --url URL --token-stdin --use`, switch with `restact context use NAME`, or
   set `RESTACT_CONTEXT`. A stored token goes only to that context's own URL.
3. The default, `http://127.0.0.1:8080`, anonymous. No token is ever sent to it. It can deploy and write
   only on a host with no auth configured, which is the local quickstart; a host with any auth configured
   refuses anonymous writes.

The `restact` commands and context file are described in [`docs/cli.md`](../../docs/cli.md), and the
bridge's other settings in [`cli/docs/mcp/README.md`](../../cli/docs/mcp/README.md). See
[`../README.md`](../README.md#mcp-bridge-restact-client) for how the bootstrap
script resolves a `restact` binary.

**Cold start:** the first launch on a machine with no pinned release
available for its platform (or before the project's first `v*` release) falls
back to `cargo install --git`, which can take on the order of **30 seconds**.
Claude Code's MCP connection attempt may time out during that window; the
binary keeps building in the background and the *next* `/mcp` reconnect (or
tool call) picks up the now-cached binary instantly. Raise the client-side
timeout while a cold build is expected by setting `MCP_TIMEOUT` (milliseconds)
in Claude Code's environment before launching.

| Skill | Covers |
|---|---|
| `restact-http-basics` | **Start here.** Discovery (`/.well-known/restact`), addressing, invoking functions/actions, RFC 9457 error triage. `restact discover` / `restact call`; script: `verify-discovery.sh` |
| `restact-auth-tokens` | Bearer auth, minting HS256 JWTs (`restactd token mint`), 401/403 triage, policy matchers |
| `restact-publish-verbs` | Deploying JS/Python/wasm verbs (`restact deploy`), the script-verb contract, verb code/policy/meta management, templates |
| `restact-data-plane` | Object data CRUD, `$policy`/`$owner`, binary values, listing/query, SSE streams |
| `restact-schedules-events` | Async operations (`watch-operation.sh`), Idempotency-Key, schedules, subscriptions |

Skills follow one discipline: **fetch the discovery document first and gate on
advertised features** — they work against any compliant REST:ACT server, not
just the reference host.

Install (Claude Code): `/plugin install restact-client@restact` after adding
the marketplace. Codex CLI / Cursor: `../install-skills.sh --plugin
restact-client` from a checkout — see [`../README.md`](../README.md).

Building a REST:ACT *system* (embedding the host, authoring Rust verbs,
conformance validation)? That's the sibling **restact-builder** plugin.
