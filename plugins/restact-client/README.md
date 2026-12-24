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

1. `RESTACT_MCP_HOST_URL` (one host) or `RESTACT_MCP_HOSTS` (several). With either set, no `restact`
   context or `RESTACT_TOKEN` is read.
2. Otherwise the host `restact` itself would use: `RESTACT_URL`, then `RESTACT_CONTEXT`, then the current
   context (`restact context add NAME --url URL --token-stdin --use`, `restact context use NAME`). A
   context's stored token goes only to that context's URL.
3. Otherwise `http://127.0.0.1:8080`. No token is sent to it, neither a stored one nor
   `RESTACT_MCP_BEARER` or `RESTACT_TOKEN`, so the bridge is anonymous and prints a stderr line naming
   the variable it held back. Set `RESTACT_URL` to send a token to a host.

Whatever the chosen host, a set `RESTACT_MCP_BEARER` is the token. Under `RESTACT_MCP_HOSTS`, give each
host its own, `RESTACT_MCP_BEARER_<NAME>`; a global `RESTACT_MCP_BEARER` beside a host with no token of
its own refuses to start, over stdio and under `RESTACT_MCP_LISTEN`, unless `RESTACT_MCP_SHARED_BEARER=1` shares it. The bridge prints
one stderr line per host naming the token source (own, shared or none). `RESTACT_TOKEN` applies in step 2. A grant context chosen in step 2 (`RESTACT_CONTEXT=AGENT`) gives a stdio bridge its own exchanged token, and `RESTACT_MCP_BEARER` or `RESTACT_TOKEN` beside it exits 2. Under `RESTACT_MCP_LISTEN` a
context supplies the URL only, and `RESTACT_MCP_BEARER` is the one token the bridge itself holds. Under `RESTACT_MCP_LISTEN`, `RESTACT_MCP_BEARER` (and `RESTACT_MCP_FILE_ROOT`) also need `RESTACT_MCP_ALLOW_SHARED_LISTENER=1` (with several hosts and a shared token, `RESTACT_MCP_SHARED_BEARER=1` too), because every local process can reach a listener. `RESTACT_MCP_LISTEN` needs a chosen server (`RESTACT_URL`, `RESTACT_MCP_HOST_URL`, `--url` or a context); with none the bridge exits 2.

With a token, the bridge gates another principal's stateful actions: `RESTACT_MCP_FOREIGN_ACTIONS` is `refuse`, `read-only`
(the default) or `allow`. Only an action the host marks as yours (`ownedByCaller`, feature `verb-owned-by-caller`) and that does not
compose runs as it is; any other stateful action runs with `Restact-Write-Scope: none` on a host that advertises
`invocation-write-scope`, and is hidden and refused on one that does not. A host that sends no marker therefore makes every
stateful action read-only or refused, your own included, until you set `RESTACT_MCP_FOREIGN_ACTIONS=allow`. Anonymous calls and
functions are never gated.

`RESTACT_MCP_WRITE_SCOPE` (unset by default) puts a write scope on every call: `none`, or one to 16 object path prefixes (where `RESTACT_MCP_FOREIGN_ACTIONS` also scopes a call, the narrower wins). Writes
and verb calls carry it, as do reads on object routes (`get_object`, `get_blob`, the `?meta` tools, object resources); reads on routes the host takes no scope on (listings, verb reads, registration lists, operation polls) go without it; and the deploy, verb-management and schedule or subscription tools are refused,
since the host cannot bound what they set up. A host without `invocation-write-scope` is refused outright. With it, the host also
refuses entry into another owner's `runs_as=owner` verb, a function included, so use it beside `RESTACT_MCP_FOREIGN_ACTIONS=allow`.

Anonymous, the bridge can deploy verbs and write object data only on a host with no auth configured (the
local quickstart). A host with auth configured refuses those with `401`, but still serves its reads and
its public actions.

The `restact` commands and context file are described in [`docs/cli.md`](../../docs/cli.md), and the
bridge's other settings in [`cli/docs/mcp/README.md`](../../cli/docs/mcp/README.md). See
[`../README.md`](../README.md#mcp-bridge-restact-client) for how the bootstrap
script resolves a `restact` binary.

**Cold start:** the first launch on a machine with no pinned release
available for its platform (or before the project's first `v*` release) falls
back to a source build. A first build compiles restact and its dependencies and can take
**several minutes**, so build ahead of time (see "Intel Macs" in
[`../README.md`](../README.md)); the bootstrap reuses a binary installed into its cache, and
`RESTACT_MCP_BOOTSTRAP_BIN` is only for a binary you built somewhere else.
Claude Code's MCP connection attempt may time out during that window; the
binary keeps building in the background and the *next* `/mcp` reconnect (or
tool call) picks up the now-cached binary instantly. Raise the client-side
timeout while a cold build is expected by setting `MCP_TIMEOUT` (milliseconds)
in Claude Code's environment before launching.

To run the bridge as a read-only agent, you create a grant in your own terminal (`restact grant create AGENT`; add `--write` only when the agent must change things) and launch Claude Code with `RESTACT_CONTEXT=AGENT` in the environment the MCP server starts in. The agent never runs `restact grant` commands. `.mcp.json` names no context, because a fixed name would break every user who named theirs differently. Without a context the bridge uses the current context's stored token, which is your own full authority, so check that a write tool such as `put_object` fails with `403` `delegation-bound` on a read-only grant. A grant restrains the agent only if its shell cannot read `~/.config/restact`; see [Keep your own token away from the agent](../../docs/guides/ai-agents.md#keep-your-own-token-away-from-the-agent), which also covers Codex and Cursor.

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
