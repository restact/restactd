# Outbound calls and secrets

restactd can make an outbound HTTP call on a caller's behalf and add a stored credential to it without the credential ever reaching the caller, a verb, a log line or a stored object. This guide configures that mechanism, calls a local origin through it, and walks through the checks that keep a misconfigured host from starting.

## How outbound calls work

A verb runs in a sandbox with no network access, so it cannot open a socket. Two host-mediated paths reach the outside world:

- Mediated egress is a function of the Rust host API, `RouteContext::mediated_call`. An application that [embeds restactd](../building-applications.md) registers its own route and calls it. restactd adds no HTTP route for egress by itself, so there is nothing for an anonymous client to probe.
- The `llm` capability lets a verb request one text completion from a model provider through a connector. It uses the same allowlist, secrets and scrubbing as mediated egress. It is a typed call, not general HTTP, and a verb that imports it cannot be deployed as a function.

Both take the credential from the server's own secrets, as shown below. An application that embeds restactd can [supply its own](../building-applications.md#secrets-from-your-own-store) instead.

This guide covers the first path. The demo embedder route `POST /demo/egress` exists to exercise it over HTTP and is the worked example below. It is switched on with `RESTACT_DEMO_NATIVE=1` and is not meant for production.

## Prerequisites

- A restactd binary built from source (see [Install](../start/install.md)).
- `curl`, `openssl` and `python3`, plus jq for the discovery and secret checks.
- A signing secret for test tokens in a shell variable: run `SECRET=$(openssl rand -base64 48); echo "$SECRET"` in the terminal that starts the host, and run `SECRET='<the value it printed>'` in the terminal you use for the later steps. Authentication is required, because a connector is owned by the person who created it. [Add authentication](authentication.md) explains the token you mint here.

## 1. Start a local origin

Use a disposable test credential. This local server prints the `Authorization`
header so you can check what reaches the destination. Save it as `origin.py`
and leave it running in its own terminal.

```python
import http.server, socket, sys

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        auth = self.headers.get("Authorization") or ""
        sys.stderr.write("origin saw Authorization: %s\n" % auth); sys.stderr.flush()
        if self.path.startswith("/v1/echo"):
            body = auth.encode()                # echoes the credential back
        else:
            body = b'{"things":["a","b"]}'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *a): pass

# Bind the address family that "localhost" resolves to first, since the host
# resolves the same name.
family = socket.getaddrinfo("localhost", 9290, type=socket.SOCK_STREAM)[0]
class Server(http.server.HTTPServer):
    address_family = family[0]

Server((family[4][0], 9290), Handler).serve_forever()
```

```sh
python3 origin.py
```

## 2. Understand what the host refuses to start with

Egress needs three settings to agree. If they do not, restactd exits at startup with an `error:` line, so a half-configured host never serves traffic.

| Variable | Meaning |
|---|---|
| `RESTACT_EGRESS_ALLOW` | Comma-separated `host[:port]` destinations the host may call. A DNS name, a `*.`-prefixed suffix or an address literal. Unset means the feature does not exist. |
| `RESTACT_SECRETS_URL` and `RESTACT_SECRETS_MOUNT` | The secrets backend, and the object-path pattern where secrets are written, for example `ws/{ws}/secrets/{name}`. Both must be set together. |
| `RESTACT_EGRESS_CONNECTOR_PREFIX` | Where connector objects are created, for example `ws/{ws}/connectors`. |

An allowlist with no way to supply a credential is a mistake, so the check is one-sided: setting the allowlist without the rest is fatal, while setting the secrets mount alone boots normally and advertises `secrets-management` but not `mediated-egress`. On the in-memory store that host also logs `warning: webhook verification needs a durable store, so it is not offered: set RESTACT_DATA_DIR or RESTACT_DATABASE_URL (PostgreSQL)`, because [webhook verification](webhooks.md) is on by default and keeps its replay guard in the store; the line is harmless here and goes away with `RESTACT_DATA_DIR` (as in section 3) or `RESTACT_WEBHOOK_VERIFICATION=off`.

In a second terminal, start from the checkout root. Use a fresh test checkout
if you already have a secrets file or data directory there. The next command
overwrites the secrets file. Each of the three startup attempts should fail.

```sh
mkdir -p secrets && chmod 700 secrets
echo '{}' > secrets/secrets.json && chmod 600 secrets/secrets.json

# 1. An allowlist and nothing else.
RESTACT_EGRESS_ALLOW=api.example.com:443 cargo run -p restactd
```

```text
error: RESTACT_EGRESS_ALLOW is set but no secrets mount is in service — a destination allowlist with nothing to splice is a misconfiguration. Configure RESTACT_SECRETS_URL + RESTACT_SECRETS_MOUNT, register HostBuilder::secret_lookup in a program that embeds the server, or unset RESTACT_EGRESS_ALLOW.
```

```sh
# 2. A secrets mount, but no connector prefix.
RESTACT_EGRESS_ALLOW=api.example.com:443 \
RESTACT_SECRETS_URL=file:$PWD/secrets/secrets.json \
RESTACT_SECRETS_MOUNT='ws/{ws}/secrets/{name}' cargo run -p restactd
```

```text
error: RESTACT_EGRESS_ALLOW is set but RESTACT_EGRESS_CONNECTOR_PREFIX is not — the host must know where connectors live before it will call through one. Set it to the positional prefix connectors are created under, e.g. 'ws/{ws}/connectors'.
```

```sh
# 3. A loopback destination with no acknowledgement.
RESTACT_EGRESS_ALLOW=127.0.0.1:9290 \
RESTACT_SECRETS_URL=file:$PWD/secrets/secrets.json \
RESTACT_SECRETS_MOUNT='ws/{ws}/secrets/{name}' \
RESTACT_EGRESS_CONNECTOR_PREFIX='ws/{ws}/connectors' cargo run -p restactd
```

```text
error: RESTACT_EGRESS_ALLOW names the loopback destination(s) [127.0.0.1] — the only path by which a non-public destination is ever reachable, and never the default. Set RESTACT_EGRESS_ALLOW_LOOPBACK to acknowledge it (deterministic test harnesses only), or remove the entry.
```

The third case matters in production as well as in tests. Private and loopback addresses are blocked as destinations unless you name them and acknowledge the risk, so a connector cannot be pointed at an internal service by mistake. A real deployment allows public hostnames and never sets `RESTACT_EGRESS_ALLOW_LOOPBACK`.

## 3. Start the host

For this guide the origin is on loopback, so the acknowledgement is set:

```sh
RESTACT_JWT_SECRET="$SECRET" \
RESTACT_DATA_DIR=./data \
RESTACT_DEMO_NATIVE=1 \
RESTACT_SECRETS_URL=file:$PWD/secrets/secrets.json \
RESTACT_SECRETS_MOUNT='ws/{ws}/secrets/{name}' \
RESTACT_EGRESS_ALLOW=localhost:9290 \
RESTACT_EGRESS_ALLOW_LOOPBACK=1 \
RESTACT_EGRESS_CONNECTOR_PREFIX='ws/{ws}/connectors' \
cargo run -p restactd
```

The startup log reports the mode and prints a warning for the loopback override:

```text
secrets: file backend at …/secrets/secrets.json
warning: RESTACT_EGRESS_ALLOW_LOOPBACK is set — the host will reach the loopback destination(s) [localhost] in plain http …
mediated egress: on for 1 destination(s), connectors under 'ws/{ws}/connectors', loopback acknowledged
```

Discovery now lists `mediated-egress` and `secrets-management` under `service.features`.

## 4. Store a secret

In a third terminal at the checkout root, mint a token for `alice`
(see [Add authentication](authentication.md#mint-a-test-token)). Check that
discovery identifies the mount’s [`seal` verb](../http-api.md#the-secrets-mounts-seal-verb)
as native before sending it the test value. A `PUT` then authorizes one
connector to use the secret. The connector must also name the secret before
the host can send it.

```sh
export RESTACT_JWT_SECRET="$SECRET"     # the value the host was started with
export RESTACT_TOKEN=$(cargo run -q -p restactd -- token mint --sub alice)
export RESTACT_URL=http://localhost:8080
TOKEN=$RESTACT_TOKEN
printf 'sk-live-EXAMPLE-0123456789abcdef' > key.txt     # stands in for your credential file

# expect "application/x-native": the mount's own seal, not a verb someone deployed
cargo run -q -p restact -- discover --raw |
  jq '.verbs[] | select(.route == "ws/{id}/secrets/{id}:seal") | .verb.sourceMediaType'

jq -Rs '{value: rtrimstr("\n")}' < key.txt | cargo run -q -p restact -- call ws/1/secrets/key:seal -

curl -X PUT -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"connectors":"[\"ws/1/connectors/api\"]"}' \
  http://localhost:8080/act/ws/1/secrets/key
```

The secret reaches `seal` on stdin, so it is in no argument list. Make the discovery check before you send any real secret: on a host without a secrets mount, `seal` can be someone else's verb. `seal` answers `200` with `{"version":"1"}` and the `PUT` answers `204`. Only a `connectors` list stored on the reference itself counts: the host never takes one from an ancestor object or a declared default, and a read of the reference shows none that it does not store. A reference that stores no list lets no connector use the secret. Reading the secret back returns metadata only:

```sh
curl -H "Authorization: Bearer $TOKEN" http://localhost:8080/act/ws/1/secrets/key
```

```json
{"$create_time":"2026-10-18T16:42:40Z","$update_time":"2026-10-18T16:42:40Z","connectors":"[\"ws/1/connectors/api\"]","version":"1"}
```

No request returns the value. Another user asking for the same path gets `404`.

A reference is born owner-only. A creating `PUT` at the mount may carry its own `$policy` only if `read`, `write` and `delete` each admit just `owner`; `read` must be named, no list may be empty, and an `inherit` mark is not judged. Any other policy is `400` `invalid-input` and nothing is created. A create with no `$policy` gets the owner-only one, and the owner can widen it afterwards with an ordinary `$policy` write.

## 5. Create a connector

A connector is an object under the connector prefix that names a destination, the secrets it may use, how to place them in the request, and which paths may be called. Save this as `connector.json`:

```json
{"$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]},
 "destination":"{\"host\":\"localhost\",\"port\":\"9290\",\"tls\":\"required\"}",
 "secretRefs":"[\"ws/1/secrets/key\"]",
 "splice":"{\"headers\":{\"authorization\":\"Bearer ${secret:ws/1/secrets/key}\"}}",
 "pathPrefixes":"[\"/v1\"]"}
```

```sh
curl -X PUT -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d @connector.json http://localhost:8080/act/ws/1/connectors/api
```

The `${secret:…}` placeholder in `splice` is the only place the host substitutes a value. `splice.headers` may not name `restact-hop-limit`, `restact-budget` or `restact-deadline`, which the protocol reserves, and the host sends none of them. Nor may it name a header the server reads its own callers' identity from (`RESTACT_TRUSTED_IDENTITY_HEADER` and its `ROLES`, `SCOPES` and `GROUPS` forms). The connector must carry its own `$policy` that limits `write` and `delete` to the owner. A create under the prefix without one is refused, because holding `read` on a connector lets someone use its owner's credential:

```json
{"detail":"\"ws/1/connectors/bad\" is created under the declared connector prefix … so it must be born governed …","restact_code":"connector-birth-ungoverned","status":422,…}
```

Updating an existing object under the prefix is not affected by that rule.

## 6. Make the call

```sh
curl -X POST -H "Authorization: Bearer $TOKEN" \
  'http://localhost:8080/demo/egress?connector=ws%2F1%2Fconnectors%2Fapi&target=%2Fv1%2Fthings'
```

```json
{"body":"{\"things\":[\"a\",\"b\"]}","bytes_in":20,"bytes_out":0,"headers":[["content-type","application/json"],["content-length","20"]],"status":200,"truncated":false}
```

The origin's terminal shows what it received, and the response above shows what you received:

```text
origin saw Authorization: Bearer sk-live-EXAMPLE-0123456789abcdef
```

The origin got the credential. Your response, the host's log and the data directory do not contain it.

## What just happened

The route called `mediated_call` with the connector path and a target path. The host then did the following, in order:

1. Resolved the caller from the token and checked that the caller can read the connector.
2. Checked the destination against `RESTACT_EGRESS_ALLOW` and the target path against the connector's `pathPrefixes`.
3. Read the secret from the backend at the moment of sending and substituted it into the `splice` template.
4. Sent the request with bounds on request size, response size and wall time, refusing redirects.
5. Removed any occurrence of the secret from the response before returning it, and dropped response headers such as `Set-Cookie` that are not on the host's allowlist.
6. Wrote one audit line to the log, without the value:

```text
egress-audit: connector=ws/1/connectors/api principal=alice method=GET target=localhost:9290/v1/things secrets=ws/1/secrets/key outcome=ok status=200 bytes_in=20 bytes_out=0 wall_ms=0 ts=1792341769
```

## Check that secrets stay out of responses

The `/v1/echo` path on the origin returns the `Authorization` header it received, which is an attempt to launder the credential back to the caller:

```sh
curl -X POST -H "Authorization: Bearer $TOKEN" \
  'http://localhost:8080/demo/egress?connector=ws%2F1%2Fconnectors%2Fapi&target=%2Fv1%2Fecho'
```

```json
{"body":"Bearer [redacted:secret]","bytes_in":39,…,"status":200,"truncated":false}
```

The host replaces the value with `[redacted:secret]`. The value also does not appear in the host's own log or in any stored object.

## Refusals you will meet

These answers are the host working as intended:

| Request | Answer |
|---|---|
| A different user calls the connector | `egress-denied`: no connector readable at that path for this principal |
| A target outside `pathPrefixes`, such as `/admin` | `egress-not-allowed` |
| A request body containing the literal `${secret:` | `placeholder-in-caller-data`; placeholders are only honoured in the connector's own template |
| A request header the server reads its own callers' identity from (`RESTACT_TRUSTED_IDENTITY_HEADER` and its `ROLES`, `SCOPES` and `GROUPS` forms), in any letter case and for any destination | `invalid-input`: the call could reach this server itself and arrive as somebody else. A route that passes its caller's headers on leaves these out |
| A connector whose `splice.headers` names such a header | `egress-connector-invalid` |
| The origin answers with a redirect | `egress-redirect-refused`; redirects are never followed |
| A connector whose destination is not in `RESTACT_EGRESS_ALLOW` | `egress-not-allowed`: `the destination example.org:9999 is not in RESTACT_EGRESS_ALLOW` |
| An `llm` connector whose `budget` is not a valid object path: printable ASCII with no space and none of `: ? # % \`, and no empty, `.` or `..` segment (a trailing `/` is accepted) | `egress-connector-invalid` |
| A connector where a member the host needs has a value the caller may not read | `egress-connector-invalid`; the host's log names the member |
| A connector the secret does not list in its `connectors` member | `secret-not-bound`: a secret travels only where both its owners point |

A verb deployed under the connector prefix can declare a connector's members with a `read` list of their own. Give everyone on the connector's `$policy.read` list the right to read each member the host needs: `kind`, `destination`, `secretRefs`, `splice`, `pathPrefixes` and `limits`, and for an `llm` connector `provider`, `budget`, `models`, `meterTier`, `estimateUsdMicrosPerCall` and `pricing` as well (`limits` does not matter there). The host reads the connector as the caller and refuses the call if the caller may not read one of them; the answer does not name the member. The same goes for a value the connector does not store itself: a member declared `inherit` whose nearest inherited value, or whose declared default, the caller may not read refuses the call too. The host never uses a farther value or the default in its place. A member with no value anywhere never causes this refusal. The log also says when a value is inherited, and from where, or a default.

## Who a budget bills

An `llm` call spends from a budget the connector's owner holds, and the budget keeps a tally for each caller. Those entries (`totals.bySubject`, each open reservation's `principal` and each ledger row's `principal`) are named by the caller id a verb owned by the budget's owner reads from `identity.subject()`: the pairwise id by default, or the real subject when the host runs with `RESTACT_IDENTITY_DISCLOSE_REAL`. An anonymous caller shows as `anonymous`. The id is the same in every budget that owner holds, on every node and across restarts.

The host reads the budget as its owner. A budget where `totals`, `periodSeconds`, `ceilingCalls`, `ceilingUsdMicros` or `subCeilings` has a value its owner may not read, stored, inherited or default, refuses every call with `budget-unconfigured`, before anything is reserved. The answer does not name the member; the host's log does.

To cap one caller, wait for its first spend, copy its key from `totals.bySubject`, and put that key in `subCeilings`. A verb of yours can also read the id from `identity.subject()`. There is no way to cap a caller by name before it has spent. A `subCeilings` key that is a real subject binds nobody on a host that does not disclose real identities.

Replacing the identity key (`restactd identity-key create --replace`), changing `RESTACT_IDENTITY_DISCLOSE_REAL`, or reassigning the budget to another owner (an admin reown) changes every pairwise id, so each `subCeilings` entry keyed by one stops binding until you set it again from the new `bySubject` keys. The root ceiling keeps binding throughout.

A verb owned by someone else that spends through your connector, and can read the budget's `state`, can see which entry its call changed and so match your id for its caller with its own. Keep `read` on the budget's `state` to yourself if that matters.

The real caller is in the host's log. The `llm-audit:` line carries `principal=` (the verb's runs-as principal) and `invoker=` (the caller the call is billed to), then the connector's provider, model, budget and ledger sequence number. After the outcome and status it gives the connector's kind and metering tier, the input, output and cache-read token counts the provider reported, and the cost in USD micros with `estimate=true` when that cost is the connector's estimate rather than a figure computed from the tokens. The cost is the figure sent to the ledger. If that write fails, the ledger later settles the call at the estimate. The cost at tier 0, and the token counts when the provider reports no usage, print as `-`.

## Limits and quotas

Hard ceilings apply to every call. A connector can only lower them.

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_EGRESS_MAX_INFLIGHT` | `8` | Concurrent calls in the process. Beyond it a call is refused with `503` `unavailable`. |
| `RESTACT_EGRESS_MAX_REQUEST_BYTES` | 1 MiB | Request body ceiling. |
| `RESTACT_EGRESS_MAX_RESPONSE_BYTES` | 2 MiB | Response body ceiling. |
| `RESTACT_EGRESS_MAX_WALL_MS` | `30000` | Wall-clock ceiling for one call. |
| `RESTACT_QUOTA_EGRESS_CALLS`, `…_BYTES`, `…_WALL_MS` | unset | Per-principal caps that refuse calls once reached. Unset means metered but not enforced. |

See [Configuration](../configuration.md#mediated-egress) for the remaining header limits.

## Next steps

- [Embed restactd in a Rust app](../building-applications.md) shows how to register the route that calls `mediated_call` in your own application.
- [Add authentication](authentication.md) covers the tokens used above.
- [Observability](../operate/observability.md) explains where the audit lines and egress metrics go.
