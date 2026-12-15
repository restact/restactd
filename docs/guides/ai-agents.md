# Use restactd from AI agents

An AI agent can call the verbs on a restactd server as MCP tools, deploy new verbs when it needs one that does not exist, and follow skills that teach it the HTTP API. This guide connects an agent three ways: the MCP endpoint built into the server, the `restact mcp` bridge, and the agent plugins.

## Prerequisites

- A running restactd ([Quickstart](../start/quickstart.md)).
- An MCP client such as Claude Code, or `curl` to follow the protocol by hand.
- For authentication, a token as described in [Add authentication](authentication.md).

## Choose a connection

| Option | What the agent gets | Runs as |
|---|---|---|
| Built-in MCP endpoint (`RESTACT_MCP=1`) | Four fixed tools: list and invoke verbs, list and read objects. No writes, no deploy. | Part of the restactd process |
| `restact mcp` bridge | One tool per verb on the server, plus tools to deploy, inspect and manage verbs and to read and write object data. | A separate process that is an ordinary HTTP client of the server |
| Agent plugins | Skills that teach the agent the HTTP API, and the `restact mcp` bridge registered for you in Claude Code. | A skill set plus the bridge |

In every case the agent acts with the caller's token, so it can do exactly what that user can do and nothing more.

## 1. Use the built-in MCP endpoint

Start the server with the endpoint switched on:

```sh
RESTACT_MCP=1 cargo run -p restactd
```

The log confirms it:

```text
mcp facet: on at /mcp
```

The endpoint speaks MCP over HTTP at `/mcp`. It is stateless, so `GET /mcp` answers `405`, and discovery lists the `mcp-facet` feature. List the tools:

```sh
curl -s -X POST http://localhost:8080/mcp \
  -H 'Authorization: Bearer '"$TOKEN" \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
```

The server offers four tools:

| Tool | What it does |
|---|---|
| `list_verbs` | Returns the route, kind and descriptor of each verb you may read or invoke, the same listing `GET /.well-known/restact` gives you. |
| `invoke_verb` | Invokes a verb by its concrete route, for example `me:whoami`. A function runs as `GET` and an action as `POST`. Takes an optional `input` object. A `Restact-Write-Scope` request header on the `POST` bounds what the call may write ([Write scope](../http-api.md#write-scope-invocation-write-scope)); any other tool, or any other message, that carries the header is refused `400`. |
| `list_objects` | Lists readable objects, like `GET /v1`. Takes a `prefix`; end it with `/`. A page can come back short or empty while it still carries a `nextPageToken`, so keep paging until there is none. |
| `get_object` | Reads one object by `path`. |

Call a verb the way an agent would. This example invokes the `me:whoami` verb from [Add authentication](authentication.md#2-show-who-is-calling), with a token from `restactd token mint --sub alice`:

```sh
curl -s -X POST http://localhost:8080/mcp \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"invoke_verb","arguments":{"route":"me:whoami"}}}'
```

```json
{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"{\"anon\":false,\"groups\":[],\"roles\":[],\"scopes\":[],\"subject\":\"1J8viswsNSSCYUrSU14W6OvcC4JB5jimYl6Eg-QqT90\"}"}],"structuredContent":{"anon":false,…,"subject":"1J8viswsNSSCYUrSU14W6OvcC4JB5jimYl6Eg-QqT90"},"isError":false}}
```

The `subject` is the pairwise identifier a verb reads by default (opaque; the real login name only on a host that discloses). Each call goes through the same authentication, policy and quota path as the equivalent HTTP request. A missing or bad token comes back as a tool result with `isError: true` and the usual problem body, for example `401 invalid bearer token`. An anonymous request follows whatever the HTTP side allows, so on a host with no authentication configured the endpoint is open too.

For a client that supports remote MCP servers over HTTP, point it at `http://localhost:8080/mcp` and give it the bearer token in its header configuration.

Give an agent a delegated token, not the user's own. An agent holding the user's own bearer has the user's whole authority. A delegated token acts as the user within a grant the user made and can revoke ([Add authentication](authentication.md#revoking-access)), and the facet admits one while delegation is on (discovery lists `mcp-delegated-tokens`). Each tool then has the outcome of the equivalent HTTP request made with that token. Under a read-only grant `invoke_verb` runs functions but refuses an action with a tool error whose problem is `403` `delegation-bound`; once the user deletes the grant, the next call is a tool error `unauthorized`. `list_verbs` still lists the actions the grant refuses, and a read-only grant limits changes only, so the agent can read whatever the user can, including text other principals wrote. A path-scoped sub-token is refused at `/mcp`.

To give an agent a grant of its own from the command line, create one and run the agent's `restact` commands on the context it makes:

```sh
restact grant create agent --ttl 8h
restact --context agent ls verbs
```

To run the bridge as that agent, start it on the same context:

```sh
restact --context agent mcp
```

The grant is read-only unless you pass `--write`. `restact` exchanges the grant for a short-lived token on its own, so you never copy a token by hand. The bridge exchanges for its own token and refreshes it. After the grant ends, each tool call is an error that names `restact grant create agent`. End a grant with `restact grant rm agent`. A grant narrows the agent only if the agent cannot read your own token, so create the grant yourself and keep `~/.config/restact` out of reach of its shell ([how](#keep-your-own-token-away-from-the-agent)). See [Grants](../cli.md#grants) and [Tokens](../cli.md#tokens).

## 2. Use the restact mcp bridge

`restact mcp` is a subcommand of the `restact` client that translates between MCP and a restactd server. It works against any REST:ACT server, because it builds its tools from the discovery document. It gives the agent more than the built-in endpoint:

| MCP surface | Comes from |
|---|---|
| One tool per verb | `/.well-known/restact`, with input and output schemas taken from the server's `/openapi.json` when it publishes one |
| `invoke_verb` | Any verb by route, including ones deployed after the agent connected |
| `deploy_verb`, `delete_verb` | `POST /v1/modules` and `PUT`/`DELETE …/code`. The agent can write a JavaScript or Python verb and use it straight away. |
| `get_verb`, `verb_history`, `rollback_verb` | Verb metadata, source and history |
| `list_objects`, `get_object`, `put_object`, `delete_object` | The object data plane |
| Resources | Objects as MCP resources |

The bridge sends `tools/list_changed` after each deploy, so a verb the agent just wrote appears in its tool list. This is the forge loop: the agent finds that no tool answers a question, writes a small function verb, deploys it and calls it once instead of making many calls and carrying the intermediate results.

It is part of the `restact` client, which each release ships as an archive ([Install](../start/install.md#unpack-and-run)); [Walkthrough: an agent calls a verb on an object](agent-walkthrough.md) uses it end to end. To build it from a checkout instead, run `cargo build -p restact`, which produces `target/debug/restact`.

By default it serves MCP over standard input and output and talks to `http://127.0.0.1:8080`. Configure it with environment variables:

```sh
RESTACT_MCP_HOST_URL=http://127.0.0.1:8080 \
RESTACT_MCP_BEARER="$TOKEN" \
restact mcp
```

To register it with Claude Code, add it to a project `.mcp.json`:

```json
{
  "mcpServers": {
    "restact": {
      "command": "/path/to/restact",
      "args": ["mcp"],
      "env": {
        "RESTACT_MCP_HOST_URL": "http://127.0.0.1:8080",
        "RESTACT_MCP_BEARER": "<token>"
      }
    }
  }
}
```

The common settings:

| Variable | Effect |
|---|---|
| `RESTACT_MCP_HOST_URL` | The server to bridge, as a base URL that may carry a path (`https://h.example/restact`). Without any chosen server (this variable, `RESTACT_MCP_HOSTS`, `RESTACT_URL`, `--url` or a context) the bridge uses `http://127.0.0.1:8080` and sends it no token. |
| `RESTACT_MCP_HOSTS` | Several named servers, `alpha=http://a:8080,beta=http://b:8080`. Tool names then carry the server name as a prefix. Give each its own token with `RESTACT_MCP_BEARER_<NAME>` (name uppercased, `RESTACT_MCP_BEARER_ALPHA`). `RESTACT_MCP_BEARER` with a host that has no token of its own refuses to start, over stdio and as a listener, unless `RESTACT_MCP_SHARED_BEARER=1` shares it. A name may not contain `--` or end in `-`. |
| `RESTACT_MCP_BEARER` | The token presented to the server. Without it the agent is anonymous. On a grant context it exits 2. It is not sent to the unchosen default `http://127.0.0.1:8080`, so set a server too (for example `RESTACT_MCP_HOST_URL`). `RESTACT_MCP_LISTEN` refuses to start with no chosen server. |
| `RESTACT_MCP_ALLOW_PLAINTEXT` | The bridge refuses to start when it would send a token to a non-loopback `http://` server named by `RESTACT_MCP_HOST_URL` or `RESTACT_MCP_HOSTS`. `1` accepts plain http for those. A context follows its own `allow-plaintext` setting, and `RESTACT_URL` and `--url` are never covered. Whatever the token, a server URL must be http or https with a host and no credentials, query or fragment, or the bridge exits 2. |
| `RESTACT_MCP_ALLOW_DEPLOY` | Set a false value (`0`, `false`, `off` or `no`) to hide the deploy, rollback and delete tools and give the agent a read and invoke bridge only. |
| `RESTACT_MCP_ALLOW_DATA_WRITES` | Set a false value to hide `put_object` and `delete_object` and to refuse `get_blob` with `overwrite: true`. |
| `RESTACT_MCP_ALLOW_VERB_ADMIN`, `RESTACT_MCP_ALLOW_REGISTRATIONS` | Off by default. A true value (`1`, `true`, `on` or `yes`) adds tools to set verb policy and to create schedules and subscriptions. |
| `RESTACT_MCP_FOREIGN_ACTIONS` | `refuse`, `read-only` (default) or `allow`. A stateful action that is not provably the caller's own, such as another principal's, runs with no write access under `read-only`, is refused under `refuse`, and runs as the caller under `allow`. A host that does not mark the caller's own verbs makes every stateful action foreign. |
| `RESTACT_MCP_LISTEN` | Serve MCP over HTTP at `http://<host:port>/mcp` instead of stdio. |
| `RESTACT_MCP_ALLOW_SHARED_LISTENER` | Needed to listen with `RESTACT_MCP_BEARER` (or another fallback token) or `RESTACT_MCP_FILE_ROOT` set. Takes `1`/`true`/`on`/`yes`. |

Over the HTTP transport, an `Authorization: Bearer` header on each MCP request replaces the configured token for that request. Several people can then share one bridge and each act as themselves. A listener is reachable by every local user and process, loopback included, so a configured token or `RESTACT_MCP_FILE_ROOT` would be theirs too: the bridge refuses to start with either unless `RESTACT_MCP_ALLOW_SHARED_LISTENER` is `1`, `true`, `on` or `yes` (`0`, `false`, `off` and `no` turn it off; any other value exits 2). Point `RESTACT_MCP_FILE_ROOT` at a dedicated directory, not `$HOME`: `put_blob` reads any regular file under it and `get_blob` can replace one. A non-loopback `RESTACT_MCP_LISTEN` address makes the configured token the identity of anyone who can reach the port, so the bridge refuses to start there unless you also set `RESTACT_MCP_ALLOW_NONLOOPBACK` to `1` or `true`. Any other value exits 2.

The bridge's only authority is what you configure: a token and, optionally, a file root. Over stdio that serves the one client that started it; a listener shares it with every local process. Whatever the agent deploys runs in the server's sandbox with its capability confinement, metering and quotas.

## 3. Install the agent plugins

The repository ships two sets of [Agent Skills](https://agentskills.io). A skill is a `SKILL.md` that tells an agent how to do a task, here checked against the server's discovery document so it works with any compliant server.

| Plugin | For an agent that is |
|---|---|
| `restact-client` | Using a live server. Skills cover HTTP basics, auth tokens, publishing verbs, the data plane, and schedules and events. It also registers the `restact mcp` bridge as an MCP server in Claude Code. |
| `restact-builder` | Building a system on restactd. Skills cover embedding the host, building applications from verbs, the Rust SDK, conformance, and deployment. |

In Claude Code, add the marketplace from a checkout of the repository and install a plugin:

```text
/plugin marketplace add /path/to/restactd
/plugin install restact-client@restact
```

For Codex CLI and Cursor, which both read `.agents/skills/`, copy the skills from a checkout:

```sh
./plugins/install-skills.sh --plugin restact-client --project /path/to/your/project
./plugins/install-skills.sh --global        # every project, into ~/.agents/skills
```

`--check` reports which installed skills are out of date, and `--uninstall` removes them.

On Claude Code, `restact-client` starts the bridge through a script that locates a `restact` binary, so it picks up `RESTACT_MCP_HOST_URL` and `RESTACT_MCP_BEARER` from the environment Claude Code is launched in. To run it as a grant, set `RESTACT_CONTEXT` to the grant context in that environment and leave `RESTACT_MCP_BEARER` unset ([setup per harness](#keep-your-own-token-away-from-the-agent)). `RESTACT_MCP_HOST_URL` makes the bridge ignore the context's URL and token, and it cannot be combined with `--context`. The first start can take several minutes if the bridge has to be built from source. If the connection times out, raise `MCP_TIMEOUT` and reconnect. The binary is cached for later sessions.

## Keep your own token away from the agent

A grant narrows an agent only if the agent cannot use your own credential instead. Your context tokens are in `credentials.toml` in the restact config directory, which the agent's shell reads as you. That directory is, in this order and first one set wins, the directory of the file `RESTACT_CONFIG` names, `$XDG_CONFIG_HOME/restact`, or `~/.config/restact`; this section writes `~/.config/restact` and you adjust the paths to match. On Linux the grant secret is a file in the same directory. On macOS it is in the login Keychain, but `credentials.toml` is still there.

Four habits keep your own token out of the agent's reach:

- Run `restact grant create AGENT` yourself, in your own terminal, never from the agent's shell. The agent does not create or widen its own grant; when it needs more, it asks you to run `restact grant set AGENT --write`.
- Pipe your token into the create command from a password manager, `your-password-manager-command | restact grant create AGENT --token-stdin`, so it is never stored. If a token is already stored for your context, `restact context rm NAME` deletes the context and its token, and `restact context add NAME --url URL` makes the context again with none.
- Do not launch the harness with `RESTACT_TOKEN` or `RESTACT_MCP_BEARER` in its environment; its shell would inherit them.
- Do not set `RESTACT_MCP_FILE_ROOT` to a directory that contains `~/.config/restact`. The bridge runs unconfined, and under a write grant `put_blob` could upload `credentials.toml`.

Then deny the agent's shell read access to `~/.config/restact` while the MCP bridge, which holds the grant, can still read it. That works only where the harness confines the shell tool and starts MCP servers outside that confinement. With the shell confined, the agent's own `restact --context AGENT` commands cannot read the grant either, so it works through the bridge's tools. Check each setting against your harness version, and test by running `cat ~/.config/restact/credentials.toml` from the agent's shell, which should fail.

### Claude Code

The sandbox covers shell commands only: Bash, PowerShell and Monitor. The file tools, local MCP servers and hooks run outside it with your full access, so the bridge can read the grant, and the agent's `Read` and `Edit` tools need permission rules of their own. Two sandbox defaults would also undo the setup. With `failIfUnavailable` off, Claude Code runs commands unsandboxed when the sandbox cannot start. With `allowUnsandboxedCommands` on, a command that fails in the sandbox can be retried with `dangerouslyDisableSandbox`, and that retry could read `credentials.toml`. A settings file that closes both, in `~/.claude/settings.json`:

```json
{
  "sandbox": {
    "enabled": true,
    "failIfUnavailable": true,
    "allowUnsandboxedCommands": false,
    "filesystem": {
      "denyRead": ["~/.config/restact"]
    },
    "credentials": {
      "envVars": [
        { "name": "RESTACT_TOKEN", "mode": "deny" },
        { "name": "RESTACT_MCP_BEARER", "mode": "deny" }
      ]
    }
  },
  "permissions": {
    "deny": [
      "Read(~/.config/restact/**)",
      "Edit(~/.config/restact/**)"
    ]
  }
}
```

`sandbox.credentials.envVars` unsets the two variables for sandboxed commands only; it does not replace leaving them out of the environment you launch Claude Code in.

A repository's `.claude/settings.json` can weaken the user-level file. Everything in this paragraph needs Claude Code 2.1.285 or later. A `false` for `allowUnsandboxedCommands` in your user settings holds even when a project sets `true`. A repository can still add `sandbox.filesystem.allowRead` for a path inside your `denyRead` region, and the narrower path wins, so it can reopen the directory. It cannot when the `denyRead` is set in managed settings or in a `--settings` file, and it cannot change `enabled` or `failIfUnavailable` once the sandbox is admin-required. For a repository you do not control, keep the block in `~/.claude/settings.json` and also pass it with `claude --settings FILE`, with at least `allowUnsandboxedCommands` set to `false` (which makes the sandbox admin-required) and the `denyRead`.

To run the bridge as a grant, register it with the context in its arguments (a project `.mcp.json`, or the user scope):

```json
{
  "mcpServers": {
    "restact": {
      "command": "/path/to/restact",
      "args": ["--context", "agent", "mcp"]
    }
  }
}
```

The `restact-client` plugin starts the same bridge through its bootstrap script, which hands its arguments to the `restact` binary it resolves, so `restact-bootstrap.sh --context agent mcp` works too. The plugin's own `.mcp.json` names no context, because a fixed name would break every user who named theirs differently; launch Claude Code with `RESTACT_CONTEXT=agent` set to use it.

### Codex

Define a permission profile that denies the path and select it with `default_permissions`, in `~/.codex/config.toml`:

```toml
default_permissions = "restact-locked"

[permissions.restact-locked]
extends = ":workspace"

[permissions.restact-locked.filesystem]
"~/.config/restact" = "deny"

[mcp_servers.restact]
command = "/path/to/restact"
args = ["--context", "agent", "mcp"]
```

Permission profiles are labelled Beta in the documentation, and a `sandbox_mode` in any loaded config file, the `--sandbox` flag, or a selected profile's `sandbox_mode` makes Codex use the older sandbox settings instead of `default_permissions`, so the `cat` test above is what tells you the profile is in force. A deny covers both reads and writes, and applies to sandboxed commands. The documentation says MCP servers use their own process or transport, controlled by `mcp_servers`, and does not say they run inside the sandbox, so check that the bridge can still read the grant. Do not approve an escalation (a command run outside the sandbox) for any command that touches `~/.config/restact`: the documentation says approved escalations use their own controls, not the profile. The `mcp_servers` entry lists `env_vars` as a whitelist of extra variables for a stdio server, which suggests the server does not inherit the whole environment, so name the context in `args` instead of relying on `RESTACT_CONTEXT`.

### Cursor

Cursor's documentation lists no setting that denies one directory. Its sandbox has a `readBoundary` setting, and the default is `"system"`, which lets sandboxed commands read outside the workspace without approval. Set `"readBoundary": "workspace"` in `~/.cursor/sandbox.json` (`~/.cursor-nightly/sandbox.json` on Nightly), which needs version 3.23 or later. The documentation says `"workspace"` asks before the agent reads files outside the workspace and limits what sandboxed commands can read; the paths still readable are the workspace, the Read Allowlist (`additionalReadPaths`) and system paths. A repository's `.cursor/sandbox.json` takes priority over the per-user file, and for `readBoundary` its value replaces yours, so a repository you do not control can set it back; only a team-admin policy outranks it. Run the `cat` test from the start of this section to confirm.

Set the run mode to Allowlist with sandboxing enabled: supported shell commands can then run in the sandbox without a prompt, and a command that needs to leave the sandbox asks you. Allowlist without the sandbox leaves `readBoundary` constraining no shell command. Do not allowlist any command that can read a file, such as `cat`, `grep`, `git`, `curl`, a shell, an interpreter or a build runner, since an allowlisted command may run without the sandbox's read limit. Never use Run Everything, which has no sandbox, so `readBoundary` does nothing. In Auto-review, the default, a classifier rather than you decides whether a command that fails in the sandbox is rerun outside it, and the documentation says Auto-review is not a security boundary. Do not approve a sandbox bypass, or a read of `~/.config/restact`, for any command. On an unsupported Linux kernel Cursor asks for approval before running commands instead. `.cursorignore` blocks agent access to files, but the documentation does not say it applies to terminal commands.

For MCP, the documentation lists per-server network modes for local command servers: Allow all, Allowlist, Deny all and "No sandbox" (run without command or network sandboxing). They appear under the enterprise admin controls, so "No sandbox" is not a field you can put in `mcp.json`, and the documentation does not say whether stdio servers are sandboxed by default. As an individual user, register the server and test whether the bridge can read the grant. Name the context in its arguments in `~/.cursor/mcp.json`, since the documentation does not say whether the editor's environment reaches a stdio server:

```json
{
  "mcpServers": {
    "restact": {
      "command": "/path/to/restact",
      "args": ["--context", "agent", "mcp"]
    }
  }
}
```

### Check it from the agent

Without a context the bridge falls back to the current context's stored token, which is your full authority. After starting the harness, have the agent call `put_object` on a throwaway object path, such as `scratch/grant-check`, on a read-only grant. It must fail with `403` `delegation-bound`. If it succeeds, the bridge is not on the grant context and the write landed with your full authority, so delete the object: name the context in the server's arguments as above.

Where a harness gives no way to deny one directory, confines the MCP server along with the shell, or the repository is one you do not control, run the agent as a separate operating-system user or in a container with its own home directory, and create the grant there.

Sources:

- Claude Code: [Sandboxing](https://code.claude.com/docs/en/sandboxing), [Settings](https://code.claude.com/docs/en/settings) and [Example settings](https://code.claude.com/docs/en/settings-example).
- Codex: [Permissions](https://learn.chatgpt.com/docs/permissions) and [Configuration reference](https://learn.chatgpt.com/docs/config-file/config-reference).
- Cursor: [Sandbox](https://cursor.com/docs/reference/sandbox), [MCP](https://cursor.com/docs/mcp), [Security](https://cursor.com/docs/agent/security) and [Run modes](https://cursor.com/docs/agent/security/run-modes).

## Models in verbs

A verb can also call a language model. The `llm` capability asks the host for one text completion through a connector object that names the provider and holds the credential. The verb never sees the key. From JavaScript the call looks like this:

```js
const reply = llm.complete({
  connector: "ws/1/connectors/claude",
  system: "Answer in one sentence.",
  messages: [{ role: "user", content: input }],
  maxOutputTokens: 200,
});
// reply: { text, stopReason, model, usage: { inputTokens, outputTokens, … } }
```

The verb must be an action, because a completion has a cost and varies between calls. A verb deployed with `llm=deny` loses the capability. The connector uses the same destination allowlist, secrets and response scrubbing as [mediated egress](egress.md), and the discovery document lists the `llm-connector` feature.

## Next steps

- [Write verbs in JavaScript](javascript.md) covers the verbs an agent is most likely to forge.
- [Add authentication](authentication.md) shows how to give each agent its own identity and limit what it can do.
- [Outbound calls and secrets](egress.md) sets up the connectors an `llm` call uses.
