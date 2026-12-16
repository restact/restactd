# Quickstart

In about five minutes you will deploy a JavaScript function and an action, call both, read the server's discovery document and watch the sandbox stop a runaway verb. You need a running restactd with the JavaScript runner and the `restact` command line; see [Install](install.md). `curl` appears where the raw HTTP is the point.

The commands assume `restactd` and `restact` are on your `PATH`, as set up in [Unpack and run](install.md#unpack-and-run). Run the host in one terminal and everything else in a second; a new terminal has to set `VERSION`, `TARGET` and the `PATH` line again.

The examples assume the host at `localhost:8080`. The default configuration has no authentication, so every call below works without credentials. Data lives in memory and is gone when you stop the server.

## 1. Start the host

Start the `restactd` you installed ([Install](install.md)):

```sh
restactd
```

In another terminal, put the `restact` client on your `PATH` and check that the server answers. If you built from a checkout instead, run `cargo run -p restactd` from the repository root, and `cargo build -p restact` followed by `export PATH="$PWD/target/debug:$PATH"` for the client.

```sh
restact --version
curl localhost:8080/healthz
```

```text
ok
```

`restact` talks to `http://127.0.0.1:8080` unless you point it elsewhere; see [the command line reference](../cli.md#choosing-the-server).

## 2. Deploy a function

A function is a verb you call with `GET`. Write one in JavaScript:

```sh
cat > hello.js <<'EOF'
function invoke(input) {
  return `Hello, ${input || "world"}!`;
}
EOF
```

Upload it:

```sh
restact deploy hello.js --verb greeter:hello --kind function --produces text/plain
```

```text
deployed greeter:hello
```

`--verb greeter:hello` names the object `greeter` and the verb `hello`. `--kind function` makes it a function. The language comes from the `.js` extension. `--produces text/plain` says the response is text: a script verb answers `application/json` unless it declares another type, and a verb that returns text sets `produces=text/plain`.

On the wire this is one `POST` of the file to `/v1/modules`, and you can send it with curl:

```sh
curl -i -X POST --data-binary @hello.js \
  'localhost:8080/v1/modules?verb=greeter:hello&kind=function&lang=text/javascript&produces=text/plain'
```

```http
HTTP/1.1 201 Created
location: /v1/greeter:hello
…
```

The query parameters say what you are deploying. `lang=text/javascript` selects the language; the host reads the language only from `lang`, not from `Content-Type`. `produces=text/plain` declares the response type. The response body is a JSON object with the verb's `verb` route, `kind`, the `sha256` of its source and its `imports`. The full descriptor is in the discovery document and at `:verb/meta`.

## 3. Call it with GET

```sh
restact call greeter:hello --query input=Ada
```

```text
Hello, Ada!
```

`input` arrives as the argument to `invoke`. Without it, the verb greets the world:

```sh
restact call greeter:hello
```

```text
Hello, world!
```

`restact call` reads the server's discovery document and sends a `GET` for a function and a `POST` for an action. A function is called with `GET` only, so a `POST` is refused. This is the raw response:

```sh
curl -X POST localhost:8080/v1/greeter:hello
```

```json
{"detail":"verb is a Function; invoke it with GET","restact_code":"method-not-allowed","restact_verb":":hello","status":405,"title":"Method Not Allowed","type":"about:blank"}
```

Errors are RFC 9457 problem documents. `restact_code` is a stable machine-readable code. `restact` prints it with the status and exits 1 (the [exit codes](../cli.md#exit-codes) tell failures apart):

```sh
restact call greeter:hello --post
```

```text
restact: method-not-allowed (HTTP 405): verb is a Function; invoke it with GET
```

## 4. Deploy an action that stores data

An action is called with `POST` and may write. This one is bound to every object under `notes/`. Inside it, `obj` is the object the URL names:

```sh
cat > save.js <<'EOF'
function invoke(input) {
  const note = JSON.parse(input);
  obj.set("text", note.text);
  log("saved a note");
  return { saved: note.text.length };
}
EOF
restact deploy save.js --verb 'notes/{id}:save' --kind action
```

`restact` sends the braces as written. (With curl you would need `-g` or `%7Bid%7D`.) Now call it twice on different objects:

```sh
restact call notes/groceries:save --input '{"text":"buy milk"}'
restact call notes/todo:save --input '{"text":"call Sam"}'
```

```json
{"saved":8}
{"saved":8}
```

The verb wrote to the object it was called on. Each object now holds its own data, which you read with a plain `GET`:

```sh
restact get notes/groceries
```

```json
{"text":"buy milk"}
```

## 5. Read the discovery document

A host describes itself at a well-known URL, so clients never have to guess what it supports:

```sh
restact discover
```

That prints a summary: the version, the object binding mode, the features, the accepted languages and the verbs. `restact discover --raw` prints the whole document, which is what `curl localhost:8080/.well-known/restact` returns.

The document has two parts. `service` carries the accepted source languages, the list of optional `features` this host advertises, and the default limits. `verbs` lists the deployed verbs the caller may see (read, run or own) with their route, kind and capabilities. Your two verbs appear there:

```json
{
  "route": "notes/{id}:save",
  "verb": {
    "binding": "entity",
    "kind": "action",
    "name": "save",
    "produces": "application/json",
    "sourceMediaType": "text/javascript",
    "capabilities": { "maxComputeUnits": 200000000, "maxDurationSeconds": 2.0, "maxMemoryBytes": 33554432, … }
  }
}
```

To read one verb's descriptor without the rest, request its `/meta`:

```sh
restact get greeter:hello/meta
```

See [Discovery and optional features](../concepts/discovery.md) for how to read the feature list.

## 6. Watch a limit stop a verb

Every call runs under a compute budget, a time limit and a memory limit. By default a call gets 200,000,000 compute units, 2 seconds and 32 MiB, as the descriptor above shows. Deploy a verb that never returns:

```sh
echo 'function invoke(input) { while (true) {} }' > spin.js
restact deploy spin.js --verb greeter:spin --kind function
curl -i localhost:8080/v1/greeter:spin
```

```http
HTTP/1.1 429 Too Many Requests
content-type: application/problem+json
retry-after: 1
…

{"detail":"CPU budget exhausted","restact_code":"cpu-budget","restact_verb":":spin","status":429,"title":"Too Many Requests","type":"about:blank"}
```

`restact call greeter:spin` shows the same refusal as `restact: cpu-budget (HTTP 429): CPU budget exhausted`. The host cut the verb off and kept serving. Budgets and how verbs share them when they call each other are covered in [Capabilities and budgets](../concepts/capabilities-and-budgets.md).

A script that does not parse is refused at upload instead of failing at the first call:

```sh
echo 'function invoke(i) { return ' > bad.js
restact deploy bad.js --verb greeter:bad --kind function
```

```text
restact: invalid-source (HTTP 422): Error: unexpected token in expression: ''
      at verb:2:1

```

## 7. Clean up

`restact rm` removes a verb when the argument is `ROUTE:VERB`, and an object otherwise. Without a terminal it needs `--yes`:

```sh
restact rm greeter:spin --yes
restact rm 'notes/{id}:save' --yes
restact rm notes/groceries --yes
```

On the wire a verb's code is its `/code` resource, and each of these is a `DELETE` that returns `204`. A call to the removed verb now returns `404`. Discovery no longer lists the route, so `--post` picks the method:

```sh
restact call notes/todo:save --post --input '{"text":"x"}'
```

```text
restact: verb-not-deployed (HTTP 404): no verb deployed
```

Stop the server with Ctrl-C. Because the data lived in memory, nothing remains. Set `RESTACT_DATA_DIR` to a directory to keep verbs and data across restarts.

## Next steps

- Build a multi-user app with object data, queries, authentication and a lifecycle hook: [Tutorial: build a small app](tutorial.md).
- Know where a verb differs from a request handler in Express, FastAPI or Workers: [Coming from Express, FastAPI or Workers](coming-from-frameworks.md).
- Understand the pieces: [The model in one page](../concepts/overview.md).
- Write verbs in depth: [JavaScript](../guides/javascript.md), [Python](../guides/python.md), [Rust](../guides/rust.md).
- Control a verb's status, headers and redirects: [HTTP verbs](../authoring-verbs.md#http-verbs-status-header-fields-and-redirects).
- Every route, header and status code: [HTTP API](../http-api.md).
- Call a verb from an AI agent over MCP: [Walkthrough: an agent calls a verb on an object](../guides/agent-walkthrough.md).
- Turn on authentication: [Add authentication](../guides/authentication.md).
- See a verb run with its caller's permissions: [Walkthrough: one verb, two callers](../guides/caller-walkthrough.md).
