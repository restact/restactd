# Walkthrough: one verb, two callers

In the [quickstart](../start/quickstart.md), `library:shortlist` read one
`books` array. What if some books are visible only to library staff? This
walkthrough starts a fresh library and gives each book its own object and
read policy. Alice, a librarian, sees four books. Bob, a reader, sees two.
They call the same `library:summary` function.

## Before you start

Use one fresh terminal for the whole walkthrough. You’ll need `openssl`,
`curl` and both binaries on your `PATH`. One optional command uses `jq`.

- **From a checkout**, finish the [source build](../start/install.md#build-from-source)
  with the JavaScript runner. From the repository root, run
  `cargo build -p restactd -p restact` and `export PATH="$PWD/target/debug:$PATH"`.
  Stay there so the server finds the runner.
- **From release archives**, [unpack both the host and client](../start/install.md#unpack-and-run)
  and run the `export PATH=` command in that directory.

If your quickstart server is still running, stop it with Ctrl-C in its terminal
or pick a different free port in `RESTACT_BIND` below. Keep the default
in-memory store and leave other authentication settings unset. The commands
use a temporary directory for the log and the script.

## 1. Start a server with authentication on

```sh
DEMO=$(mktemp -d "${TMPDIR:-/tmp}/restact-callers.XXXXXX")
export RESTACT_BIND=127.0.0.1:8080
export RESTACT_URL="http://$RESTACT_BIND"
export RESTACT_JWT_SECRET=$(openssl rand -base64 48)
restactd > "$DEMO/restactd.log" 2>&1 &
SERVER=$!
curl -fs --retry 120 --retry-connrefused --retry-delay 1 "$RESTACT_URL/healthz"
```

The first start can take a while as the server prepares the runners. Wait for
`ok`. Before you send any tokens, check that the process you started is the
one answering on that port.

```sh
grep -E '^(auth:|javascript:|REST:ACT host on)' "$DEMO/restactd.log"
```

```text
auth: HS256 bearer tokens
javascript: …/js_runner.wasm sha256 …
REST:ACT host on http://127.0.0.1:8080
```

The runner path and hash depend on the build. If the address is missing,
check `$DEMO/restactd.log`. If the port is busy, repeat step 1 with a free
port. A different server can also answer `ok`.

The server checks tokens using `RESTACT_JWT_SECRET`. The next step uses the
same secret to sign two local test tokens. Keep the secret and tokens private.

## 2. Mint a token for each user

```sh
ALICE=$(restactd token mint --sub alice --role staff)
BOB=$(restactd token mint --sub bob)
```

`restactd` keeps no user list. A user is whoever a valid token names. Alice is a librarian with the `staff` role. Bob is a reader with no role. Each token lasts an hour by default. You can change that with `--ttl` up to the server’s limit, seven days by default.

`restact` sends the token in `RESTACT_TOKEN` only to a server you named, which is why `RESTACT_URL` is set. For longer use, a named context stores the server and token: see [Tokens](../cli.md#tokens).

## 3. Seed the library as Alice

```sh
echo '{"name":"City Library","$policy":{"read":["public"],"inherit":["read"]}}' | RESTACT_TOKEN=$ALICE restact put library --content-type application/json
echo '{"title":"Dune","pages":"412","author":"frank-herbert","series":"dune"}' | RESTACT_TOKEN=$ALICE restact put library/book/1 --content-type application/json
echo '{"title":"Dune Messiah","pages":"256","author":"frank-herbert","series":"dune","$policy":{"read":["role:staff"]}}' | RESTACT_TOKEN=$ALICE restact put library/book/2 --content-type application/json
echo '{"title":"Children of Dune","pages":"444","author":"frank-herbert","series":"dune","$policy":{"read":["role:staff"]}}' | RESTACT_TOKEN=$ALICE restact put library/book/3 --content-type application/json
echo '{"title":"Foundation","pages":"255","author":"isaac-asimov","series":"foundation"}' | RESTACT_TOKEN=$ALICE restact put library/book/9 --content-type application/json
```

Each command prints nothing. The records use the paths and fields of the demo library, which numbers its books by row, so book 9 is *Foundation*.

A new object is private to its owner. `library` says that anyone may read it and, with `inherit`, what is below it, so anyone may read books 1 and 9. Books 2 and 3 carry `"$policy":{"read":["role:staff"]}`, so only a caller whose token holds the `staff` role may read them. `library` has to exist first, because on a server with authentication a verb is deployed onto an object its deployer owns.

## 4. Deploy one function as Alice

```sh
(
cd "$DEMO" || exit 1
cat > summary.js <<'EOF'
function invoke(input) {
  const page = obj.query({ prefix: "library/book/" });
  const titles = page.objects.map(r => r.properties.title);
  const pages = page.objects.reduce((sum, r) => sum + Number(r.properties.pages), 0);
  return { books: titles.length, pages, titles };
}
EOF
RESTACT_TOKEN=$ALICE restact deploy summary.js --verb library:summary --kind function --exec public --deny compose --deny event
)
```

```text
deployed library:summary
```

`obj.query` returns one page of the objects under a prefix that the caller may read. Four books fit on one page; a bigger library pages with `cursor` (see [Query a subtree](object-data.md#query-a-subtree)). `--exec public` lets anyone call the verb, since a new verb is otherwise private to its deployer. `--deny compose --deny event` withholds two capabilities this read-only verb does not need; step 9 shows the result.

Nothing on the command line says whose permissions the verb uses. Running as the caller is the default.

## 5. Call the same URL as each user

```sh
RESTACT_TOKEN=$ALICE restact call library:summary
```

```text
{"books":4,"pages":1367,"titles":["Dune","Dune Messiah","Children of Dune","Foundation"]}
```

```sh
RESTACT_TOKEN=$BOB restact call library:summary
```

```text
{"books":2,"pages":667,"titles":["Dune","Foundation"]}
```

```sh
(
unset RESTACT_TOKEN
restact call library:summary
)
```

```text
{"books":2,"pages":667,"titles":["Dune","Foundation"]}
```

The URL and the code are the same, and the token is the only difference. The function ran as Alice and then as Bob, and the host checked every read it made against that caller. Bob's call reads only books 1 and 9. The last call runs without a token in a subshell, so it gets the same answer as Bob and leaves your shell's token setting alone.

Alice reads books 2 and 3 because her token carries `staff`, not because she wrote them: a token for `alice` without `--role staff` gets the same two books as Bob. A policy that should always admit the owner lists `owner` too.

The response is marked `Cache-Control: private, no-cache` and `Vary: Authorization`, so a shared cache does not hand Alice's answer to Bob.

## 6. The data plane agrees

```sh
RESTACT_TOKEN=$BOB restact get library/book/2
```

```text
restact: not-found (HTTP 404): no object data at /act/library/book/2
```

```sh
RESTACT_TOKEN=$BOB restact ls objects --prefix library/book/
```

```text
library/book/1  4
library/book/9  4
```

Bob's own reads get the same answer the verb gave him. A record he may not read looks like one that does not exist (`404`, exit 1). Alice's listing shows all four books.

## 7. Bob cannot widen his view

```sh
echo '{"$policy":{"read":["role:staff"]}}' | RESTACT_TOKEN=$BOB restact put library/book/1 --content-type application/json
```

```text
restact: forbidden (HTTP 403): writing '$policy' on 'library/book/1' requires its owner
```

Only the owner changes a policy. On a book he cannot read, the same attempt answers `404`, so it reveals nothing either.

## 8. Change the policy, change the answer

```sh
echo '{"$policy":null}' | RESTACT_TOKEN=$ALICE restact put library/book/3 --content-type application/json
RESTACT_TOKEN=$BOB restact call library:summary
```

```text
{"books":3,"pages":1111,"titles":["Dune","Children of Dune","Foundation"]}
```

`null` removes book 3's policy, so `library` decides again and everyone can read it. Nothing was redeployed, and Bob's call to the same URL now includes the book. The policy decided the earlier answer.

## 9. See what the verb may do

Inspect the descriptor as Bob. Without `jq`, look for the `library:summary` entry in `RESTACT_TOKEN=$BOB restact discover --raw`.

```sh
RESTACT_TOKEN=$BOB restact discover --raw | jq '.verbs[] | select(.route == "library:summary").verb'
```

```json
{
  "binding": "collection",
  "callGraph": [],
  "capabilities": {
    "interfaces": [
      "rest-act:plugin/host",
      "rest-act:plugin/object",
      "rest-act:plugin/identity"
    ],
    "maxComputeUnits": 200000000,
    "maxDurationSeconds": 2.0,
    "maxMemoryBytes": 33554432,
    "networkAccess": "none",
    "world": "plugin-object"
  },
  "kind": "function",
  "name": "summary",
  "produces": "application/json",
  "sourceMediaType": "text/javascript"
}
```

The owner's view needs no `jq`:

```sh
RESTACT_TOKEN=$ALICE restact get library:summary/meta
```

```text
{"grants":["object"],"limits":{"maxComputeUnits":200000000,"maxDurationSeconds":2.0,"maxMemoryBytes":33554432},"owner":"alice","route":"library:summary","sourceMediaType":"text/javascript","verb":{"binding":"collection","callGraph":[],"capabilities":{"interfaces":["rest-act:plugin/host","rest-act:plugin/object","rest-act:plugin/identity"],"maxComputeUnits":200000000,"maxDurationSeconds":2.0,"maxMemoryBytes":33554432,"networkAccess":"none","world":"plugin-object"},"kind":"function","name":"summary","produces":"application/json","sourceMediaType":"text/javascript"}}
```

```sh
RESTACT_TOKEN=$ALICE restact get library:summary/policy
```

```text
{"execute":"public","owner":"alice","read":"owner","write":"owner"}
```

The policy explains why Bob can call the function. Its `execute` rule is
`public`. Only Alice can read the code or change it. The function has access
to logging (`host`), object data (`object`) and caller information (`identity`).
The deployment withheld `compose` and `event`, and `networkAccess` is `none`.

Two fields are worth checking before you call an unfamiliar verb.

- **`kind`** is `function` here, so this verb can’t change the books. An action
  can make changes within its permissions. A caller can
  [restrict writes for a call](../http-api.md#write-scope-invocation-write-scope).
- **`runsAs`** is absent, so the server uses the caller’s permissions. A verb
  deployed with `--runs-as owner` shows `"runsAs": "owner"` and uses the
  [owner’s subject](../concepts/identity-and-authority.md#running-as-the-owner)
  without their roles. Alice’s `staff` role would therefore be absent too.

For scripts, discovery lists the interfaces left after `--deny`. For compiled
components it lists the declared imports, even if the host blocks an operation
at runtime. See [script runners](../concepts/language-tiers.md#shared-properties-of-the-script-tiers),
[WIT worlds](../authoring-verbs.md#the-worlds) and
[capability checks](../concepts/capabilities-and-budgets.md).

## 10. Clean up

```sh
kill "$SERVER"
wait "$SERVER"
unset ALICE BOB SERVER RESTACT_JWT_SECRET RESTACT_BIND RESTACT_URL
```

Stopping the in-memory server clears the library. The script and log remain
in `$DEMO`. The server also keeps a [compile cache](../configuration.md)
across runs.

The host checked the verb's `execute` policy against each caller, ran it as that caller, and checked each object read against the caller. One deployed function gave each user the answer that user may see.

Next, [Add authentication](authentication.md) covers OIDC and proxies, and [Identity and authority](../concepts/identity-and-authority.md) explains the model. The [Tutorial](../start/tutorial.md) builds a multi-user app, and [Walkthrough: an agent calls a verb on an object](agent-walkthrough.md) calls a verb from an MCP client.
