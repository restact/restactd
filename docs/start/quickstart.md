# Quickstart

Use REST:ACT to add a filter to a library and share it with a book club by URL.
The filter finds books that fit a page limit. Then save the club's pick
and change the shortlist to leave it out next time. You'll use curl for every step.
The [command line client](#use-the-restact-cli) is optional.

**Already tried the README?** Leave the server running and use the terminal where
you set `BASE`. [Save the club's pick](#save-the-clubs-pick) to continue.

## Start a local server

Use a fresh restactd with the JavaScript runner. If you [installed a release](install.md),
start `restactd` in one terminal. To build from source, you'll need Git, rustup 1.28
or later, make, curl, a C toolchain and internet access. Allow several minutes for
the first build.

```sh
git clone https://github.com/restact/restactd
cd restactd
rustup toolchain install
cargo install cargo-component --locked --version 0.21.1
make build-js-runner
cargo run -p restactd
```

Use the defaults for this exercise. The server starts empty and keeps everything
in memory. **Keep it on your machine.** Without authentication, anyone who can
reach it can replace the code or change the data.

In a second terminal, check that the server answers `ok`. Run the remaining
commands there.

```sh
BASE=http://127.0.0.1:8080
curl -sS "$BASE/healthz"
```

## Create the library

An **object** holds data at a URL. Give `library` one property, an array called
`books`. The server returns `201 Created` with no body. The `GET` reads the books back.

```sh
curl -sS -i -X PUT "$BASE/act/library" -H 'Content-Type: application/json' \
  --data '{
    "books": [
      {"title":"Dune", "pages":412},
      {"title":"Dune Messiah", "pages":256},
      {"title":"Foundation", "pages":255}
    ]
  }'
curl -sS "$BASE/act/library"
```

## Add the shortlist

A **verb** is a program attached to an object. Give the library a **function**
called `shortlist`. Anyone who can run it can ask for titles up to a given page
count. The server prevents a function from writing to the library.

```sh
curl -sS -X POST "$BASE/act/modules?verb=library:shortlist&kind=function&lang=text/javascript" \
  --data 'function invoke(input) {
    const limit = Number(input)
    return obj.get("books")
      .filter(book => book.pages <= limit)
      .map(book => book.title)
  }'
```

The server returns a description of the new verb. On `POST /act/modules`,
`lang=text/javascript` selects the source language. JavaScript and Python
verbs return `application/json` by default, which fits our array of titles.
For a plain text response, add `produces=text/plain` when you deploy the verb.

Call the function with `GET`. The server passes `300` to `invoke` as text, so
the first line converts it to a number. Here `obj` is the library named in the URL.

```sh
curl -sS "$BASE/act/library:shortlist?input=300"
```

```json
["Dune Messiah","Foundation"]
```

## Save the club's pick

The club votes for *Foundation*. To remember the choice, add an **action**
called `pick`. An action runs on `POST` and can write to the object. This one
checks the title against the library before it changes anything.

```sh
curl -sS -X POST "$BASE/act/modules?verb=library:pick&kind=action&lang=text/javascript" \
  --data 'function invoke(title) {
    if (!obj.get("books").some(book => book.title === title)) {
      throw new Error("Choose a book from the library")
    }
    obj.set("lastPick", title)
    return { lastPick: title }
  }'
```

The `warnings` in the reply say that `event is withheld`. Nothing is wrong: `pick`
publishes no events. Add `event=allow` when you deploy a verb that does.

Send the title in the request body.

```sh
curl -sS -X POST "$BASE/act/library:pick" -H 'Content-Type: text/plain' --data 'Foundation'
```

```json
{"lastPick":"Foundation"}
```

Check what changed.

```sh
curl -sS -w '\n' "$BASE/act/library"
curl -sS "$BASE/act/library:shortlist?input=300"
```

The library now holds `lastPick` alongside `books`. The shortlist still includes
*Foundation* because the function only checks the page count.

## Change the rule at the same URL

The club wants to skip its last pick. Replace the function's source with a
`PUT` to its `/code` URL. This keeps the name, permissions and output type.
For this request, `Content-Type` tells the server the language.

```sh
curl -sS -i -X PUT "$BASE/act/library:shortlist/code" -H 'Content-Type: text/javascript' \
  --data 'function invoke(input) {
    const request = JSON.parse(input)
    const limit = request.maxPages ?? request
    const lastPick = obj.get("lastPick")
    return obj.get("books")
      .filter(book => book.pages <= limit && book.title !== lastPick)
      .map(book => book.title)
  }'
```

After `204 No Content`, try the link you already gave the club.

```sh
curl -sS "$BASE/act/library:shortlist?input=300"
```

```json
["Dune Messiah"]
```

The new function accepts both a number like `300` and a JSON object like
`{"maxPages":300}`. That lets an agent pass a named argument while the club
keeps its original link. Try the agent's input with curl.

```sh
curl -sS -G "$BASE/act/library:shortlist" --data-urlencode 'input={"maxPages":300}'
```

## Discover what you can call

A new client can find the shortlist in the server's discovery document.
The first request lists the available verbs. The second asks for details
about the shortlist.

```sh
curl -sS -w '\n' "$BASE/.well-known/restact"
curl -sS "$BASE/act/library:shortlist/meta"
```

Look for `library:shortlist` and `library:pick` under `verbs`. Their `kind` tells
a client which HTTP method to use. Both have `"produces":"application/json"`.
The list depends on the caller's permissions.
Under `service`, clients can check the available languages, default limits and
[optional features](../concepts/discovery.md). The server also publishes
[OpenAPI](../http-api.md#discovery) at `/openapi.json`.

## Use the restact CLI

If you want to try the same calls with [`restact`](../cli.md), put the client
from [Install](install.md) on your `PATH`. For a source build, run these two
commands from the checkout in your second terminal.

```sh
cargo build -p restact
export PATH="$PWD/target/debug:$PATH"
```

Leave `RESTACT_TOKEN` unset for this local example. `--url` selects the local
server even if you've saved another default. `restact call` uses discovery
to choose `GET` or `POST`. It sends `--input` as a query parameter for the
function and as the request body for the action.

```sh
restact --url "$BASE" discover
restact --url "$BASE" call library:pick --input Foundation
restact --url "$BASE" get library
restact --url "$BASE" call library:shortlist --input 300
restact --url "$BASE" history library:shortlist
```

The last command lists earlier versions of the function. To make another
change, save the revised JavaScript in `shortlist.js` and run
`restact --url "$BASE" deploy shortlist.js --verb library:shortlist --update`.
Use `--update` to keep the existing settings. A full redeploy can reset
omitted options to their defaults. The [deploy reference](../cli.md#deploy)
explains when the CLI warns about this.

## See the server stop a runaway verb

What if a club member uploads a function that loops forever? Give it a small
compute budget with `fuel`, call it, then check the shortlist again.

```sh
curl -sS -w '\n' -X POST "$BASE/act/modules?verb=library:spin&kind=function&lang=text/javascript&fuel=10000000" \
  --data 'function invoke() { while (true) {} }'
curl -sS -i -w '\n' "$BASE/act/library:spin"
curl -sS "$BASE/act/library:shortlist?input=300"
```

The host stops `spin` with `429 Too Many Requests`. Look for
`"restact_code":"cpu-budget"` in the error body. The shortlist still returns
`["Dune Messiah"]`. The host also limits memory and elapsed time. When one verb
calls another, they [share a budget](../concepts/capabilities-and-budgets.md).

## Troubleshooting

Add `-i` to a curl command to see the status and headers. For an HTTP error,
look up `restact_code` in the [error reference](../reference/errors.md).

| What happened | What to check |
|---|---|
| Connection refused | Wait for the first build to finish. Check the address in the server terminal against `BASE`. If the port is busy, [change the port](install.md#change-the-port) in both terminals. |
| `415` on upload | Look for `text/javascript` in discovery under `service.acceptedSourceLanguages`. If missing, [check the runner installation](install.md#check-the-install) and restart the server. |
| `404` after restarting | The default store lives in memory. [Create the library](#create-the-library) and deploy the verbs again. |
| `405` calling a verb | Use `GET` for `shortlist` and `POST` for `pick`. |
| `422 script-error` from `pick` | Match the title exactly, including capitalization. Send plain text without JSON quotes. The previous pick stays in place. |

## Keep going or clean up

With this server still running, [ask an agent for the shortlist](../guides/agent-walkthrough.md#ask-an-agent-for-the-shortlist)
through MCP. It can use the function you just changed.

When you're finished, press Ctrl-C in the server terminal. That clears the
library and all three verbs on this in-memory server. To keep your work across
restarts, [choose a persistent store](../operate/storage.md#pick-a-store) before you start.

Next, try [one verb with two callers](../guides/caller-walkthrough.md) on a fresh
server with authentication. You'll see how the same library query returns
different books for different people. The [application tutorial](tutorial.md)
goes further with queries and lifecycle hooks. If you already write request
handlers, [compare verbs with Express, FastAPI and Workers](coming-from-frameworks.md).
