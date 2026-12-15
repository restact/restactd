# Walkthrough: an agent calls a verb on an object

This walkthrough deploys a verb, shows it to an AI agent as an MCP tool, calls it against an object and reads the object back. It uses only the release archives: no Rust toolchain and no checkout. [Use restactd from AI agents](ai-agents.md) has the reference for each piece.

You need `restactd` running and `restact` on your `PATH`, as set up in [Install](../start/install.md#unpack-and-run). The server is at `http://127.0.0.1:8080`. If yours is elsewhere, set `RESTACT_URL` for the `restact` commands below and `RESTACT_MCP_HOST_URL` for the bridge. Run the commands in a second terminal, because `restactd` holds the first; set `VERSION`, `TARGET` and the `export PATH=` line from Install there too, since a new terminal does not have them.

## 1. Deploy a verb bound to objects

A verb deployed at `counters/{id}:bump` is bound to every object under `counters/`, and `obj` is the object it was called on. This one keeps a count in the object's data:

```sh
cat > bump.js <<'EOF'
function invoke(input) {
  const n = Number(obj.get("n") ?? 0) + 1;
  obj.set("n", n);
  return { n };
}
EOF
restact deploy bump.js --verb 'counters/{id}:bump' --kind action
```

```text
deployed counters/{id}:bump
```

## 2. See it as a tool

`restact mcp` is the bridge: it reads the server's discovery document and offers each verb as an MCP tool. An MCP client starts it over standard input and output. To see what it offers without a client, send it the opening messages by hand and pick out the tools that name `counters`:

```sh
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"check","version":"0"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' |
  restact mcp 2>/dev/null | grep -o '"name":"counters[^"]*"'
```

```text
"name":"counters_-id-__bump"
```

The verb's route `counters/{id}:bump` becomes the tool name `counters_-id-__bump`. Because the route is bound to a pattern, the tool takes one argument beyond the verb's own input: `__path`, the concrete object to call it on. Next to the verb's tool the bridge offers the fixed tools, among them `invoke_verb`, `get_object` and `deploy_verb`.

## 3. Connect an MCP client

Any MCP client that can start a stdio server works. For Claude Code, put this in `.mcp.json` in your project directory, with the full path to the `restact` binary you unpacked (`command -v restact` prints it):

```json
{
  "mcpServers": {
    "restact": {
      "command": "/path/to/restact",
      "args": ["mcp"]
    }
  }
}
```

With no environment set, the bridge talks to `http://127.0.0.1:8080` and acts as an anonymous caller, which is what an unconfigured server allows. For another server or a token, add `RESTACT_MCP_HOST_URL` and `RESTACT_MCP_BEARER` under an `env` key; [the bridge settings](ai-agents.md#2-use-the-restact-mcp-bridge) list the rest. Start Claude Code in that directory and approve the `restact` server when it asks.

## 4. Call the verb on an object

Ask the agent: "Call the counters bump verb on counters/a twice, then read counters/a." It finds the tool from step 2 and makes these calls:

```text
counters_-id-__bump   {"__path": "counters/a"}    ->  {"n":1}
counters_-id-__bump   {"__path": "counters/a"}    ->  {"n":2}
get_object            {"path": "counters/a"}      ->  {"n":2}
```

`invoke_verb` reaches the same verb by route, so it also works for a verb deployed after the agent connected: `invoke_verb` with `{"route": "counters/a:bump"}` returns `{"n":3}` here. The object is ordinary data, so you can read it yourself:

```sh
restact get counters/a
```

```text
{"n":3}
```

## 5. Let the agent deploy a verb

The agent can also write the verb. `deploy_verb` takes these arguments:

| Argument | Meaning |
|---|---|
| `object` | The object part of the route, `counters/{id}` for the verb above. |
| `verb` | The verb name, camelCase. |
| `kind` | `function` (called with `GET`, cannot write) or `action` (called with `POST`). |
| `source` | The verb's code. |
| `language` | The source's media type, `text/javascript` or `text/x-python`. It defaults to `text/javascript` on a new verb; a name such as `javascript` is refused with `415`. |

For example, a verb that sets the count back to zero:

```json
{
  "object": "counters/{id}",
  "verb": "reset",
  "kind": "action",
  "language": "text/javascript",
  "source": "function invoke(input) { obj.set(\"n\", 0); return { n: 0 }; }"
}
```

The bridge tells the client the tool list changed, so `counters_-id-__reset` appears; `invoke_verb` with `{"route": "counters/a:reset"}` works at once. The bridge's other options, such as hiding the deploy tools, are in [Use restactd from AI agents](ai-agents.md#2-use-the-restact-mcp-bridge).

The agent acts with the token you gave the bridge, so it can deploy and write only what that caller may. A server with no authentication lets every caller do both, so read [Add authentication](authentication.md) before pointing an agent at one that others can reach.
