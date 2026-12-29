# Walkthrough: an agent calls a verb on an object

An agent can use the same function you call with curl. The [`restact mcp` bridge](ai-agents.md#2-use-the-restact-mcp-bridge)
reads the server's discovery document and offers verbs as tools through the
Model Context Protocol (MCP).

If you finished the quickstart, try the [book club's shortlist](#ask-an-agent-for-the-shortlist).
You can make the call from a terminal without installing an MCP client.
To have an agent change an object, [build a counter](#1-deploy-a-verb-bound-to-objects).
The counter works on a fresh server too.

## Before you start

Keep the [quickstart server](../start/quickstart.md#start-a-local-server) running
in one terminal with JavaScript enabled. The examples use a local server without
authentication. Anyone who can reach it can change the code and data.

In a second terminal, put the [`restact` client](../start/install.md#unpack-and-run)
on your `PATH`. If you're working from a checkout, run these commands from its root.

```sh
cargo build -p restact
export PATH="$PWD/target/debug:$PATH"
```

Use a shell without `RESTACT_TOKEN` or `RESTACT_MCP_*` settings for the local demo.
The commands use `--url` so they won't pick up a saved server or its stored token.
Change the port if you started your server elsewhere.

```sh
BASE=http://127.0.0.1:8080
restact --url "$BASE" discover
```

## Ask an agent for the shortlist

This optional example uses the [updated shortlist](../start/quickstart.md#change-the-rule-at-the-same-url)
with *Foundation* saved as the last pick. Keep the same `BASE` and make sure
[`restact` is on your path](#before-you-start).

If you've [connected an MCP client](#3-connect-an-mcp-client), try this prompt.

> Use `call_function` to call `library:shortlist` with input `{"maxPages":300}`.
> Which books can we finish in 300 pages or fewer?

You can also make the tool call yourself. These messages start an MCP session
over standard input and output, then ask the bridge to call the function.

```sh
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"book-club","version":"1"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"call_function","arguments":{"route":"library:shortlist","input":{"maxPages":300}}}}' |
  restact --url "$BASE" mcp
```

Look for the reply with `"id":2`. Its first text block contains the same JSON
array you got with curl.

```json
["Dune Messiah"]
```

The bridge passes the input object as JSON text. If you get an empty list,
check that you replaced the original function, which expected a number.

## 1. Deploy a verb bound to objects

The counter example needs only the [local setup](#before-you-start). One action
at `counters/{id}:bump` can count separately for `counters/a`, `counters/b` and
so on. The URL of each call determines which object `obj` refers to.

```sh
cat > bump.js <<'EOF'
function invoke() {
  const n = Number(obj.get("n") ?? 0) + 1
  obj.set("n", n)
  return { n }
}
EOF
restact --url "$BASE" deploy bump.js --verb 'counters/{id}:bump' --kind action
```

```text
deployed counters/{id}:bump
```

## 2. See it as a tool

Send the bridge a `tools/list` request. The last command filters the response
so you can see the tool name your agent will use.

```sh
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"check","version":"0"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' |
  restact --url "$BASE" mcp | grep -o '"name":"counters[^"]*"'
```

```text
"name":"counters_-id-__bump"
```

The bridge turns the route pattern into a tool name. The tool takes an extra
argument, `__path`, to select the counter. The bridge also offers tools such as
`call_function`, `call_action`, `get_object` and, by default, `deploy_verb`.

## 3. Connect an MCP client

Any MCP client that can start a server over standard input and output works.
For Claude Code, add this entry to `.mcp.json` in your project. Use the absolute
path printed by `command -v restact` and the same server address as `BASE`.

```json
{
  "mcpServers": {
    "restact": {
      "command": "/path/to/restact",
      "args": ["--url", "http://127.0.0.1:8080", "mcp"]
    }
  }
}
```

Start the client in that directory and approve the server when prompted.
This example connects anonymously. On a shared server,
[give the agent a grant](ai-agents.md#keep-your-own-token-away-from-the-agent)
and select its context in place of `--url`.

## 4. Call the verb on an object

Ask your agent to use the tools.

> Call the counters bump verb on counters/a twice, then read counters/a.

A fresh counter starts at zero. If you repeat the prompt, the agent adds two
to the stored value each time.

```text
counters_-id-__bump   {"__path":"counters/a"}    →  {"n":1}
counters_-id-__bump   {"__path":"counters/a"}    →  {"n":2}
get_object            {"path":"counters/a"}      →  {"n":2}
```

Check the value yourself.

```sh
restact --url "$BASE" get counters/a
```

```json
{"n":2}
```

If the client cached an older tool list, it can call `call_action` with
`{"route":"counters/a:bump"}` instead. Each call increments the counter.

## 5. Let the agent deploy a verb

Ask the agent to add a reset action to the counter. It can call `deploy_verb`
with these arguments.

```json
{
  "object": "counters/{id}",
  "verb": "reset",
  "kind": "action",
  "language": "text/javascript",
  "source": "function invoke() { obj.set(\"n\", 0); return { n: 0 }; }"
}
```

The bridge tells the client the tool list changed. Ask it to call
`counters_-id-__reset` with `{"__path":"counters/a"}`, or `call_action` with
`{"route":"counters/a:reset"}`. Read the counter again to verify `{"n":0}`.

On this open local server the calls are anonymous. With a bearer token the
bridge also [limits writes by other people's actions](ai-agents.md#2-use-the-restact-mcp-bridge).
Read [Add authentication](authentication.md) before sharing a server.

When you're done, press Ctrl-C in the server terminal. Stopping the server
clears the in-memory store, including any books from the quickstart.
