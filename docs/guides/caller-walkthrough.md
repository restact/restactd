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

`restactd` gets each user’s identity and roles from a valid token. There’s
no separate user list. Alice’s token gives her the `staff` role. Bob’s token
has no role. Both tokens expire in an hour by default. You can change that
with `--ttl` up to the server’s limit, seven days by default.

`restact` sends the token in `RESTACT_TOKEN` only to a server you named.
That’s why step 1 set `RESTACT_URL`. To save a server and token together for
later use, see [Tokens](../cli.md#tokens).

## 3. Seed the library as Alice

```sh
echo '{"name":"City Library","$policy":{"read":["public"],"inherit":["read"]}}' | RESTACT_TOKEN=$ALICE restact put library --content-type application/json
echo '{"title":"Dune","pages":"412","author":"frank-herbert","series":"dune"}' | RESTACT_TOKEN=$ALICE restact put library/book/1 --content-type application/json
echo '{"title":"Dune Messiah","pages":"256","author":"frank-herbert","series":"dune","$policy":{"read":["role:staff"]}}' | RESTACT_TOKEN=$ALICE restact put library/book/2 --content-type application/json
echo '{"title":"Children of Dune","pages":"444","author":"frank-herbert","series":"dune","$policy":{"read":["role:staff"]}}' | RESTACT_TOKEN=$ALICE restact put library/book/3 --content-type application/json
echo '{"title":"Foundation","pages":"255","author":"isaac-asimov","series":"foundation"}' | RESTACT_TOKEN=$ALICE restact put library/book/9 --content-type application/json
```

These commands print nothing on success. The paths and fields match the
demo library, which numbers its books by row. That’s why *Foundation* is book 9.

A new object is private to its owner. `library` lets anyone read it and, with
`inherit`, what is below it, so anyone can read books 1 and 9. Books 2 and 3
carry `"$policy":{"read":["role:staff"]}`, so only callers with the `staff`
role can read them.

Alice creates `library` first so she can deploy a function there in the next
step. With authentication enabled, she must own the object she deploys to.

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

`obj.query` returns one page of objects under the prefix, filtered by the
caller’s read permissions. All four books fit on one page. For a larger
library, use `cursor` to fetch the remaining pages before adding up the totals
(see [Query a subtree](object-data.md#query-a-subtree)).

`--exec public` lets anyone call the function. By default, only the deployer
can call a new verb. Making it public leaves the books’ read policies intact
because the function runs as its caller by default.

`--deny compose --deny event` withholds two capabilities this function
doesn’t need. You’ll see the effect in step 9.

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

Bob and the anonymous caller both see books 1 and 9. The host checks each
read against the caller’s permissions before the function totals the pages.
The last call unsets the token in a subshell, leaving your shell’s token
setting alone.

Alice can read books 2 and 3 because her token carries `staff`. Even though
she owns both books, a token for `alice` without `--role staff` gets the same
two books as Bob. To give the owner access regardless of role, include `owner`
in the read policy too.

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

`null` removes book 3’s policy, so `library` decides again and everyone can
read it. Bob’s next call includes all 444 pages of *Children of Dune* without
a redeploy.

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

As the owner, Alice can read the metadata and policy directly, without `jq`.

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

The verb’s `execute` policy determines who can call it. For this function,
each book’s read policy determines which titles and pages count toward the
caller’s totals.

For OIDC and proxies, see [Add authentication](authentication.md).
[Identity and authority](../concepts/identity-and-authority.md) explains how
the host checks permissions. To build a multi-user app, follow the
[Tutorial](../start/tutorial.md). To try an MCP client, see
[Walkthrough: an agent calls a verb on an object](agent-walkthrough.md).
