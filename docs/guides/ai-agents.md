# Use restactd from AI agents

Every Friday, your support team hands off tickets still waiting for a reply.
If the queue already has a function that lists those tickets, your agent can
call it to prepare the handoff. The server checks the current queue and returns
the matches. Calling a function leaves the tickets unchanged.

If the team does this by hand, ask the agent to draft a function. Review the
code and try it on a few sample tickets before publishing it. Next Friday,
a teammate can open the link or ask their own agent to run the same check.

If the book club’s [shortlist](../start/quickstart.md) is running,
[call it over the Model Context Protocol (MCP)](agent-walkthrough.md#ask-an-agent-for-the-shortlist)
without restarting the server. The filter runs without a model. If you want
a verb to [call a language model](#models-in-verbs), deploy it as an action.

Before you [let an agent deploy a verb](agent-walkthrough.md#5-let-the-agent-deploy-a-verb)
on a shared server, [limit what it can change](#limit-what-an-agent-can-change).

## Choose a connection

| I want to… | Use |
|---|---|
| Let a remote client list and call verbs and read objects | The [built-in MCP endpoint](#1-use-the-built-in-mcp-endpoint) at `/mcp`. It has no deploy or direct object write tool. **Calling an action can still change data.** |
| Give a local client a tool for each available verb, or let it deploy code | The [`restact mcp` bridge](#2-use-the-restact-mcp-bridge). It runs as a separate process and talks to the server over HTTP. |
| Teach a coding agent to use the API or build an application | The [agent plugins](#3-install-the-agent-plugins). The client plugin also registers the bridge in Claude Code. |

The server checks the caller's credentials, permissions and quotas. By default,
a verb runs with the caller's permissions. A verb configured with
[`runs_as=owner`](../concepts/identity-and-authority.md) uses its owner's authority.
Grants and bridge settings can further limit what the agent can do.

## 1. Use the built-in MCP endpoint

Enable the endpoint at startup. From a checkout with the [JavaScript runner](../start/install.md#build-from-source),
run the following command. With a release binary, use `RESTACT_MCP=1 restactd`.

```sh
RESTACT_MCP=1 cargo run -p restactd
```

Keep this unauthenticated example on your machine. Restarting an in-memory
server clears its data and verbs. If you're continuing the quickstart on a
running server, the [bridge](#2-use-the-restact-mcp-bridge) needs no restart.

Discovery now lists `mcp-facet`. The endpoint uses stateless HTTP, so `GET /mcp`
returns `405`. In a second terminal, list the tools with `POST`.

```sh
BASE=http://127.0.0.1:8080
curl -sS -X POST "$BASE/mcp" \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
```

| Tool | What it does |
|---|---|
| `list_verbs` | Lists the same verbs as the caller's discovery document, including each route and its descriptor. The secrets mount's [`seal` verb](../http-api.md#the-secrets-mounts-seal-verb) is left out and cannot be called. |
| `call_function` | Calls a function by its concrete route with an optional `input` object, as `GET` would. |
| `call_action` | Calls an action the same way, as `POST` would. An action can change data. |
| `get_operation` | Reads an [asynchronous operation](../http-api.md#async-operations) you started, by its `name`, exactly `operations/<id>` with no leading `/`. |
| `list_objects` | Lists the objects you may find, like `GET /act`. An entry without `properties` is one you can't open. End a `prefix` with `/`. Keep paging while there's a `nextPageToken`, even if a page is empty. |
| `get_object` | Reads one object by `path`. |

Every tool but `call_action` is marked read-only, so a client can ask you before it runs an action. A call of the
wrong kind is refused and names the other tool. A call always returns the verb's final result; `get_operation` is
for an operation you started over HTTP with `Prefer: respond-async`. Only `call_function` and `call_action` accept
the [`Restact-Write-Scope` header](../http-api.md#write-scope-invocation-write-scope). Any other message carrying it
gets `400`. An argument the tool's schema doesn't list is refused with `invalid-input`, and nothing runs; only
`list_verbs`, which takes none, ignores one named `random_string`.

When a call fails, the tool error holds the same problem object the HTTP API would answer. If you may replace
the failed verb's code, that object includes `restact_failure` with the runtime's message and position, and so does
`get_operation` for a failed operation. The token on the request decides, so a read-only delegated token does not
get it. See [a failed verb's runtime message](../reference/errors.md#a-failed-verbs-runtime-message).
A `4xx` or `5xx` that an HTTP-shaped verb chooses to answer is not a problem object: it arrives as
`{status, location?, body?}`, like the verb's successful answers.

On this server, [create the library](../start/quickstart.md#create-the-library)
and follow the quickstart through [changing the rule](../start/quickstart.md#change-the-rule-at-the-same-url).
Then call the updated function through the endpoint.

```sh
curl -sS -X POST "$BASE/mcp" \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"call_function","arguments":{"route":"library:shortlist","input":{"maxPages":300}}}}'
```

Look for `["Dune Messiah"]` in the tool's text result. An HTTP client can connect
directly to `http://127.0.0.1:8080/mcp`. On a shared server, [configure authentication](authentication.md)
and supply a bearer token in the client's request headers. Without a token the
server applies its anonymous access rules.

### Limit what an agent can change

Give the agent a revocable [grant](../cli.md#grants). A read-only grant still
lets it read what you can read, including other people's text. It can call
functions. The built-in endpoint lists actions even when a read-only grant
would refuse the call with `403 delegation-bound`. After you revoke the grant,
the next request to `/mcp` is an HTTP `401`, as is any request with a token the server
cannot verify, such as an expired one. Check for `mcp-delegated-tokens` in discovery
before using a delegated token at `/mcp`. The endpoint refuses path-scoped sub-tokens.

For the CLI and the stdio bridge, use a [signed-in context](../cli.md#choosing-the-server)
on a server with delegation enabled. Run the following commands yourself to
create and check an eight-hour grant.

```sh
restact grant create agent --ttl 8h
restact --context agent ls verbs
```

Launch the bridge with the grant context. Leave `RESTACT_TOKEN`,
`RESTACT_MCP_BEARER`, `RESTACT_MCP_HOST_URL` and `RESTACT_MCP_HOSTS` unset.

```sh
restact --context agent mcp
```

Grants start read-only unless you pass `--write`. The bridge exchanges the grant
for a short-lived token and refreshes it. Revoke the grant with
`restact grant rm agent`. [Keep your own credentials out of the agent's reach](#keep-your-own-token-away-from-the-agent)
so it can't bypass the grant.

## 2. Use the restact mcp bridge

The bridge reads discovery from a REST:ACT server. You can leave the server's
built-in MCP endpoint off. [Install the client](../start/install.md#unpack-and-run)
or build it from a checkout.

```sh
cargo build -p restact
export PATH="$PWD/target/debug:$PATH"
```

To connect to the local demo over standard input and output, start the bridge
in a shell without `RESTACT_TOKEN` or `RESTACT_MCP_*` settings.

```sh
restact --url http://127.0.0.1:8080 mcp
```

The bridge waits for MCP messages. [Connect your client](agent-walkthrough.md#3-connect-an-mcp-client)
or [send a tool call by hand](agent-walkthrough.md#ask-an-agent-for-the-shortlist).
On a shared server, choose a [grant context](#limit-what-an-agent-can-change).

| MCP tool or resource | What it does |
|---|---|
| Verb tools | Expose individual verbs from the caller's discovery document. Schemas come from the verb first, then OpenAPI when available. Signed webhooks require signed delivery and have no tool. |
| `call_function`, `call_action` | Call a function or an action by route, even if it was added after the client last fetched the tool list. |
| `deploy_verb`, `delete_verb` | Add, change or remove a verb. After a deployment the bridge sends `notifications/tools/list_changed` so the client can refresh its tools. |
| `get_verb`, `verb_history`, `rollback_verb` | Inspect a verb and restore earlier code. |
| `list_objects`, `get_object`, `put_object`, `delete_object` | List, read, write or delete objects. The bridge also exposes objects as MCP resources. |

### Which actions can write?

Hiding deployment and object write tools still lets an agent call actions.
For calls with a bearer token, the bridge takes an extra precaution with
stateful actions. It treats an action as foreign unless discovery marks it
`ownedByCaller` and the action cannot call other verbs. For example, an action
that can call someone else's code counts as foreign even if you wrote it.

By default the bridge sends `Restact-Write-Scope: none` for a foreign action.
It refuses the call if the server lacks `invocation-write-scope` or the action
is marked to run as its owner. The check skips functions, actions with no
stateful capabilities and anonymous calls. It applies to the bridge only.
See the [bridge reference](../../cli/docs/mcp/README.md#tools-and-limits).

### Bridge settings

| Variable | Effect |
|---|---|
| `RESTACT_MCP_HOST_URL` | Select a server directly, bypassing saved contexts and their tokens. Without a bridge host setting, the bridge uses the [CLI's server selection](../cli.md#choosing-the-server). Only when nothing selects a server does it fall back to `http://127.0.0.1:8080` and withhold environment tokens. |
| `RESTACT_MCP_HOSTS` | Choose several hosts, e.g. `alpha=https://a.example,beta=https://b.example`. Tool names carry a host prefix. Give each its own token with `RESTACT_MCP_BEARER_<NAME>` (uppercase). See [multi-host settings](../../cli/docs/mcp/README.md#server). |
| `RESTACT_MCP_BEARER` | Supply a bearer for a chosen server. Over stdio, without this override the bridge can use `RESTACT_TOKEN`, a stored context token or the grant selected by a context. A grant context refuses either token variable. |
| `RESTACT_MCP_SHARED_BEARER` | With two or more hosts, set to `1` only if you intend to send `RESTACT_MCP_BEARER` to every host without its own token. Otherwise the bridge refuses that configuration. |
| `RESTACT_MCP_ALLOW_PLAINTEXT` | Set to `1` to allow sending tokens to a non-loopback HTTP address named by a bridge host setting. Contexts use their own `allow-plaintext` option. This setting never covers `RESTACT_URL` or `--url`. |
| `RESTACT_MCP_ALLOW_DEPLOY` | Set to `0` to disable deploy, rollback and verb deletion. Object writes have a separate switch. With deploys off, a server with strict object binding refuses `delete_object` while verbs are stored on the object. If that server cannot be asked to keep them, the bridge refuses every object delete. |
| `RESTACT_MCP_ALLOW_DATA_WRITES` | Set to `0` to disable `put_object`, `delete_object`, `put_blob` and overwrites by `get_blob`. |
| `RESTACT_MCP_ALLOW_VERB_ADMIN`, `RESTACT_MCP_ALLOW_REGISTRATIONS` | Off by default. Enable each with `1` to manage verb policy and properties or create schedules and subscriptions. |
| `RESTACT_MCP_FOREIGN_ACTIONS` | `read-only` by default. `refuse` blocks foreign actions. `allow` leaves their authorization to the server. |
| `RESTACT_MCP_LISTEN` | Serve MCP over HTTP at `http://<host:port>/mcp` instead of stdio. Requires an explicitly selected server. |
| `RESTACT_MCP_ALLOW_SHARED_LISTENER` | Set to `1` to allow a listener with a fallback credential or a file root. |

The two bridge host settings bypass context selection and `RESTACT_TOKEN` and
conflict with `--url` and `--context`. Boolean switches in the table accept
`1`, `true`, `on` or `yes` and `0`, `false`, `off` or `no`, case-insensitively.
See the [bridge configuration reference](../../cli/docs/mcp/README.md#configuration)
for defaults.

### Sharing an HTTP listener

For a request to one host, the client's `Authorization: Bearer` header takes
precedence over the bridge's configured token. With multiple hosts, listings
that query all of them use each host's configured credentials. A context
supplies only its URL to a listener, which ignores `RESTACT_TOKEN`, saved tokens
and grants. See [bridge authentication](../../cli/docs/mcp/README.md#authentication).

Even on loopback, other local processes can use a listener's fallback credentials
and file root. Sharing either requires `RESTACT_MCP_ALLOW_SHARED_LISTENER=1`,
including when you set per-host tokens. For a non-loopback listener, also set
`RESTACT_MCP_ALLOW_NONLOOPBACK` to `1` or `true` (any case). Leave it unset otherwise.
Choose a dedicated directory for `RESTACT_MCP_FILE_ROOT`. The blob tools can read
and replace files there. Review [transport settings](../../cli/docs/mcp/README.md#transport)
before sharing the bridge.

## 3. Install the agent plugins

Choose a plugin according to what you want the agent to do. Both include
[Agent Skills](https://agentskills.io). Each `SKILL.md` describes a task and
uses discovery to check what a compliant server supports.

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

A grant limits the agent only if it can’t use your own credential. An agent
running as you may be able to read your tokens from `credentials.toml`.

Find the restact configuration directory before setting up the agent. Use
the first location that applies.

1. The directory containing the file named by `RESTACT_CONFIG`.
2. `$XDG_CONFIG_HOME/restact` if you set XDG_CONFIG_HOME.
3. `~/.config/restact` otherwise.

The examples use `~/.config/restact`. Adjust the paths if yours differs.
Linux stores the grant secret in a file under this directory. On macOS the
grant secret lives in the login Keychain, but `credentials.toml` still holds
any saved tokens.

Before starting the agent, protect your own credentials.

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

Use a read-only grant with the bridge's object write tools enabled. Ask the
agent to call `put_object` on a new throwaway path such as `scratch/grant-check`.
Expect `403 delegation-bound`. If the write succeeds, delete the test object and
check the selected context and grant before continuing. With no explicit target
the bridge can pick up your current context's stored token. Name the grant
context in the server's arguments as shown above.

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
// reply: { text, droppedContent, stopReason, model, usage: { inputTokens, outputTokens, … } }
```

`droppedContent` is true when the provider answered with a block that is not text (a tool call, for example) and the host left it out of `text`; it is not a refusal, so a verb that must not act on a partial answer checks it.

The verb must be an action, because a completion has a cost and varies between calls. It holds the capability only when it is deployed with `llm=allow` (`restact deploy --allow llm`): a deploy that leaves the flag out withholds it, says so in its `warnings`, and the call is refused `403 forbidden`. A redeploy that omits the flag keeps what the verb has. The connector uses the same destination allowlist, secrets and response scrubbing as [mediated egress](egress.md), and the discovery document lists the `llm-connector` feature.

## Next steps

- [Write verbs in JavaScript](javascript.md) covers how an agent can add a function or an action.
- [Add authentication](authentication.md) shows how to give each agent its own identity and limit what it can do.
- [Outbound calls and secrets](egress.md) sets up the connectors an `llm` call uses.
