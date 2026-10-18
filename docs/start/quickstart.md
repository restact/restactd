# Quickstart

In about five minutes you will deploy a JavaScript function and an action, call both, read the server's discovery document and watch the sandbox stop a runaway verb. You need a running restactd with the JavaScript runner and `curl`; see [Install](install.md).

The examples assume the host at `localhost:8080`. The default configuration has no authentication, so every call below works without credentials. Data lives in memory and is gone when you stop the server.

## 1. Start the host

From the repository root:

```sh
cargo run -p restactd
```

In another terminal:

```sh
curl localhost:8080/healthz
```

```text
ok
```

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
curl -i -X POST --data-binary @hello.js \
  'localhost:8080/v1/modules?verb=greeter:hello&kind=function&lang=text/javascript'
```

```http
HTTP/1.1 201 Created
location: /v1/greeter:hello
…
```

The query parameters say what you are deploying. `verb=greeter:hello` names the object `greeter` and the verb `hello`. `kind=function` makes it a function. `lang=text/javascript` selects the language; the host reads the language only from `lang`, not from `Content-Type`. The response body is a JSON descriptor of the deployed verb.

## 3. Call it with GET

```sh
curl 'localhost:8080/v1/greeter:hello?input=Ada'
```

```text
Hello, Ada!
```

`input` arrives as the argument to `invoke`. Without it, the verb greets the world:

```sh
curl localhost:8080/v1/greeter:hello
```

```text
Hello, world!
```

A function is called with `GET` only. A `POST` is refused:

```sh
curl -X POST localhost:8080/v1/greeter:hello
```

```json
{"detail":"verb is a Function; invoke it with GET","restact_code":"method-not-allowed","restact_verb":":hello","status":405,"title":"Method Not Allowed","type":"about:blank"}
```

Errors are RFC 9457 problem documents. `restact_code` is a stable machine-readable code.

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
curl -g -X POST --data-binary @save.js \
  'localhost:8080/v1/modules?verb=notes/{id}:save&kind=action&lang=text/javascript'
```

`-g` stops curl from expanding the braces in `{id}`. Now call it twice on different objects:

```sh
curl -X POST -d '{"text":"buy milk"}' localhost:8080/v1/notes/groceries:save
curl -X POST -d '{"text":"call Sam"}'  localhost:8080/v1/notes/todo:save
```

```json
{"saved":8}
{"saved":8}
```

The verb wrote to the object it was called on. Each object now holds its own data, which you read with a plain `GET`:

```sh
curl localhost:8080/v1/notes/groceries
```

```json
{"text":"buy milk"}
```

## 5. Read the discovery document

A host describes itself at a well-known URL, so clients never have to guess what it supports:

```sh
curl localhost:8080/.well-known/restact
```

The document has two parts. `service` carries the accepted source languages, the list of optional `features` this host advertises, and the default limits. `verbs` lists every deployed verb with its route, kind and capabilities. Your two verbs appear there:

```json
{
  "route": "notes/{id}:save",
  "verb": {
    "binding": "entity",
    "kind": "action",
    "name": "save",
    "sourceMediaType": "text/javascript",
    "capabilities": { "maxComputeUnits": 200000000, "maxDurationSeconds": 2.0, "maxMemoryBytes": 33554432, … }
  }
}
```

To read one verb's descriptor without the rest, request its `/meta`:

```sh
curl localhost:8080/v1/greeter:hello/meta
```

See [Discovery and optional features](../concepts/discovery.md) for how to read the feature list.

## 6. Watch a limit stop a verb

Every call runs under a compute budget, a time limit and a memory limit. By default a call gets 200,000,000 compute units, 2 seconds and 32 MiB, as the descriptor above shows. Deploy a verb that never returns:

```sh
echo 'function invoke(input) { while (true) {} }' > spin.js
curl -X POST --data-binary @spin.js \
  'localhost:8080/v1/modules?verb=greeter:spin&kind=function&lang=text/javascript'
curl -i localhost:8080/v1/greeter:spin
```

```http
HTTP/1.1 429 Too Many Requests
content-type: application/problem+json
retry-after: 1
…

{"detail":"CPU budget exhausted","restact_code":"cpu-budget","restact_verb":":spin","status":429,"title":"Too Many Requests","type":"about:blank"}
```

The host cut the verb off and kept serving. Budgets and how verbs share them when they call each other are covered in [Capabilities and budgets](../concepts/capabilities-and-budgets.md).

A script that does not parse is refused at upload instead of failing at the first call:

```sh
echo 'function invoke(i) { return ' > bad.js
curl -s -X POST --data-binary @bad.js \
  'localhost:8080/v1/modules?verb=greeter:bad&kind=function&lang=text/javascript'
```

```json
{"detail":"Error: unexpected token in expression: ''\n    at verb:2:1\n","restact_code":"invalid-source","restact_verb":":bad","status":422,"title":"Unprocessable Entity","type":"about:blank"}
```

## 7. Clean up

A verb's code is its `/code` resource. Deleting it removes the verb. Quote the route when it contains `{id}`, and pass `-g`:

```sh
curl -X DELETE localhost:8080/v1/greeter:spin/code
curl -g -X DELETE 'localhost:8080/v1/notes/{id}:save/code'
curl -X DELETE localhost:8080/v1/notes/groceries
```

Each returns `204`. A call to the removed verb now returns `404`:

```sh
curl -X POST -d '{"text":"x"}' localhost:8080/v1/notes/todo:save
```

```json
{"detail":"no verb deployed","restact_code":"not-found","restact_verb":":save","status":404,"title":"Not Found","type":"about:blank"}
```

Stop the server with Ctrl-C. Because the data lived in memory, nothing remains. Set `RESTACT_DATA_DIR` to a directory to keep verbs and data across restarts.

## Next steps

- Build a multi-user app with object data, queries, authentication and a lifecycle hook: [Tutorial: build a small app](tutorial.md).
- Understand the pieces: [The model in one page](../concepts/overview.md).
- Write verbs in depth: [JavaScript](../guides/javascript.md), [Python](../guides/python.md), [Rust](../guides/rust.md).
- Every route, header and status code: [HTTP API](../http-api.md).
- Turn on authentication: [Add authentication](../guides/authentication.md).
