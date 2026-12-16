# Walkthrough: one verb, two callers

This walkthrough deploys one function once and calls it as two users who get different answers. The difference comes from the read policies on the data, because a verb runs with the permissions of whoever calls it. It uses only the release archives and four records from the demo library.

You need `restactd` and `restact` on your `PATH`, as set up in [Install](../start/install.md#unpack-and-run), plus `openssl` and `curl`. `jq` is needed for one optional command. Stop any `restactd` still running from Install: this walkthrough starts its own on port 8080, in the same terminal.

Work in one terminal, in the directory where you unpacked the archives: `restactd.log` and `summary.js` land there, and the `SERVER`, `ALICE` and `BOB` variables below live in that one shell. If you opened a new shell, `cd` to that directory, set `VERSION` and `TARGET` and run the `export PATH=` line from [Install](../start/install.md#unpack-and-run) again first, so `restactd` and `restact` are found.

If port 8080 is taken, start `restactd` with `RESTACT_BIND=127.0.0.1:PORT` and use that port in the `curl` line below and in the `export RESTACT_URL` line of step 2.

## 1. Start a server with authentication on

```sh
export RESTACT_JWT_SECRET=$(openssl rand -base64 48)
restactd > restactd.log 2>&1 &
SERVER=$!
curl -s --retry 10 --retry-connrefused --retry-delay 1 http://127.0.0.1:8080/healthz
```

```text
ok
```

If that does not print `ok`, stop and check the port before going on: another program may hold it.

```sh
grep -E '^(auth:|javascript:|REST:ACT host on)' restactd.log
```

```text
auth: HS256 bearer tokens
javascript: /…/restactd-v0.1.0-x86_64-unknown-linux-gnu/share/restactd/runners/js_runner.wasm sha256 d7e4ac383415… (pin: this release build)
REST:ACT host on http://127.0.0.1:8080
```

The server checks tokens with `RESTACT_JWT_SECRET`, and `restactd token mint` below signs them with the same exported secret. The data stays in memory, so `kill $SERVER` at the end resets everything. If the `REST:ACT host on` line is missing, this server did not start: `fatal: Address already in use` in `restactd.log` means another server holds the port and answered the `ok` above. Stop it and start again. The `javascript:` path and sha256 differ between builds.

With authentication on, an anonymous caller can still read and call public verbs but cannot write, and a verb can be deployed only onto an object its deployer owns.

## 2. Mint a token for each user

```sh
export RESTACT_URL=http://127.0.0.1:8080
ALICE=$(restactd token mint --sub alice --role staff)
BOB=$(restactd token mint --sub bob)
```

`restactd` keeps no user list. A user is whoever a valid token names. Alice is a librarian with the `staff` role. Bob is a reader with no role. Each token lasts an hour (`--ttl` changes that, up to seven days).

`restact` sends the token in `RESTACT_TOKEN` only to a server you named, which is why `RESTACT_URL` is set. For longer use, a named context stores the server and token: see [Tokens](../cli.md#tokens).

## 3. Seed the library as Alice

```sh
echo '{"name":"City Library"}' | RESTACT_TOKEN=$ALICE restact put library --content-type application/json
echo '{"title":"Dune","pages":"412","author":"frank-herbert","series":"dune"}' | RESTACT_TOKEN=$ALICE restact put library/book/1 --content-type application/json
echo '{"title":"Dune Messiah","pages":"256","author":"frank-herbert","series":"dune","$policy":{"read":["role:staff"]}}' | RESTACT_TOKEN=$ALICE restact put library/book/2 --content-type application/json
echo '{"title":"Children of Dune","pages":"444","author":"frank-herbert","series":"dune","$policy":{"read":["role:staff"]}}' | RESTACT_TOKEN=$ALICE restact put library/book/3 --content-type application/json
echo '{"title":"Foundation","pages":"255","author":"isaac-asimov","series":"foundation"}' | RESTACT_TOKEN=$ALICE restact put library/book/9 --content-type application/json
```

Each command prints nothing. The records use the paths and fields of the demo library, which numbers its books by row, so book 9 is *Foundation*.

Books 1 and 9 have no `$policy`, so anyone may read them. Books 2 and 3 carry `"$policy":{"read":["role:staff"]}`, so only a caller whose token holds the `staff` role may read them. `library` has to exist first, because on a server with authentication a verb is deployed onto an object its deployer owns.

## 4. Deploy one function as Alice

```sh
cat > summary.js <<'EOF'
function invoke(input) {
  const page = obj.query({ prefix: "library/book/" });
  const titles = page.objects.map(r => r.properties.title);
  const pages = page.objects.reduce((sum, r) => sum + Number(r.properties.pages), 0);
  return { books: titles.length, pages, titles };
}
EOF
RESTACT_TOKEN=$ALICE restact deploy summary.js --verb library:summary --kind function --exec public --deny compose --deny event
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
restact call library:summary
```

```text
{"books":2,"pages":667,"titles":["Dune","Foundation"]}
```

The URL and the code are the same, and the token is the only difference. The function ran as Alice and then as Bob, and the host checked every read it made against that caller. Bob's call reads only books 1 and 9. With no token the caller is anonymous and gets Bob's answer.

Alice reads books 2 and 3 because her token carries `staff`, not because she wrote them: a token for `alice` without `--role staff` gets the same two books as Bob. A policy that should always admit the owner lists `owner` too.

The response is marked `Cache-Control: private, no-cache` and `Vary: Authorization`, so a shared cache does not hand Alice's answer to Bob.

## 6. The data plane agrees

```sh
RESTACT_TOKEN=$BOB restact get library/book/2
```

```text
restact: not-found (HTTP 404): no object data at /v1/library/book/2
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

`null` removes book 3's policy, so everyone can read it. Nothing was redeployed, and Bob's call to the same URL now includes the book. The policy decided the earlier answer.

## 9. See what the verb may do

A caller can look before calling. This is the one optional `jq` line; without it, find the `library:summary` entry in `restact discover --raw`.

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
{"route":"library:summary","verb":{"binding":"collection","callGraph":[],"capabilities":{"interfaces":["rest-act:plugin/host","rest-act:plugin/object","rest-act:plugin/identity"],"maxComputeUnits":200000000,"maxDurationSeconds":2.0,"maxMemoryBytes":33554432,"networkAccess":"none","world":"plugin-object"},"kind":"function","name":"summary","produces":"application/json","sourceMediaType":"text/javascript"}}
```

```sh
RESTACT_TOKEN=$ALICE restact get library:summary/policy
```

```text
{"execute":"public","owner":"alice","read":"owner","write":"owner"}
```

`interfaces` is the verb's grant:

- `host` is logging.
- `object` reads data as the caller.
- `identity` reads who the caller is.

`compose` and `event` are absent because the deploy withheld them, and `networkAccess` is `none`.

There is no `runsAs` member, so the verb runs as its caller and reaches only what you can. A verb deployed with `--runs-as owner` shows `"runsAs": "owner"` here and reads with its owner's permissions instead, so its answer is not bounded by yours. Check `kind` too before you call a verb someone else wrote: this one is a `function`, which cannot change data, while an `action` that runs as you can change anything you can.

JavaScript and compiled components differ in how the grant is enforced. Every JavaScript verb runs inside the same runner component, and that component imports every interface the host offers. For a script, the grant is therefore a record the host keeps for each verb: it starts from what the host offers scripts, `--deny` takes interfaces away, and the host checks every call the script makes against it. A compiled component's grant is the list of interfaces it imports: the host links only those, refuses an upload that imports one it does not offer, and `--deny` can only withhold one of them, which the host then enforces at each call: a write is refused and a read finds nothing. Discovery lists a script's grant after `--deny`, but a compiled component's imports as declared, so an import withheld with `--deny` still appears there. See [Shared properties of the script tiers](../concepts/language-tiers.md#shared-properties-of-the-script-tiers) and [The worlds](../authoring-verbs.md#the-worlds); [Capabilities and budgets](../concepts/capabilities-and-budgets.md) lists what each verb holds.

## 10. Clean up

```sh
kill $SERVER
```

The data was in memory, so no data remains. The server also keeps a compile cache under `$XDG_CACHE_HOME/restactd`, or `$HOME/.cache/restactd` when that is not set (see `RESTACT_COMPILE_CACHE_DIR` in [Configuration](../configuration.md)). The `compile cache:` line in `restactd.log` names the directory. Delete it if you want it gone too.

The host checked the verb's `execute` policy against each caller, ran it as that caller, and checked each object read against the caller. One deployed function gave each user the answer that user may see.

Next, [Add authentication](authentication.md) covers OIDC and proxies, and [Identity and authority](../concepts/identity-and-authority.md) explains the model. The [Tutorial](../start/tutorial.md) builds a multi-user app, and [Walkthrough: an agent calls a verb on an object](agent-walkthrough.md) calls a verb from an MCP client. An agent calling `library:summary` through `restact mcp` gets the answer for the token you give the bridge (`RESTACT_MCP_BEARER`).
