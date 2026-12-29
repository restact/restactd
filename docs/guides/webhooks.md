# Receive signed webhooks

GitHub, Stripe and Slack can sign webhook deliveries with a key they share
with you. restactd checks the signature before your verb runs. The verb
never sees the key, and other entry points can’t bypass verification.

Start with a GitHub receiver that queues events for a scheduled action.
Then check how retries work, compare signing schemes and set limits on
what a sender can consume.

The receiver is an [HTTP verb](../authoring-verbs.md#http-verbs-status-header-fields-and-redirects) deployed with `verify` and `verify_secret`. The host checks the delivery in this order: the body size, the route, your `execute` policy, the scheme's header fields, the key, the signature, the replay guard, and the owner's webhook account. Only then does the verb run. The rules are in the [HTTP Verbs draft](https://github.com/restact/restact/blob/main/draft-byrd-restact-http-verbs-00.md).

A signature covers the body and not the URL, so a receiver declares no query parameters: `request_query` (and `*`) is refused with `verify`, and a delivery whose URL carries a parameter other than `input` is `400` after the signature check and before the replay guard. Give each sender its own route instead of telling senders apart by a parameter.

## Prerequisites

- A restactd with the JavaScript tier, a secrets mount and a durable store, `curl` and `openssl`. HTTP verbs and webhook verification are on by default; `RESTACT_VERB_HTTP_HANDLERS=off` and `RESTACT_WEBHOOK_VERIFICATION=off` turn them off. Verification is offered only with the secrets mount open and a durable store (`RESTACT_DATA_DIR` or PostgreSQL), so the replay guard survives a restart. Without a mount the host starts without the feature and logs nothing, so check discovery for `webhook-verification` and `service.httpVerbs.webhookSchemes`. With a mount and an in-memory store, the host starts without the feature and logs `warning: webhook verification needs a durable store, so it is not offered: set RESTACT_DATA_DIR or RESTACT_DATABASE_URL (PostgreSQL)`. If you set `RESTACT_WEBHOOK_VERIFICATION=on` yourself with an in-memory store, the host refuses to start with `fatal: RESTACT_WEBHOOK_VERIFICATION needs a durable store to keep accepted deliveries across restarts: set RESTACT_WEBHOOK_VERIFICATION=off, or set RESTACT_DATA_DIR or RESTACT_DATABASE_URL (PostgreSQL)`. With the switch on and no mount, it logs `warning: RESTACT_WEBHOOK_VERIFICATION is on but no secrets mount is configured, so webhook verification is not offered`.

Use a fresh working directory for this demo. The setup overwrites the secrets
file. See [section 2](egress.md#2-understand-what-the-host-refuses-to-start-with)
of the egress guide for how the mount works. Run `restactd` from the release
bundle or `cargo run -p restactd` from a clean source checkout.

Pause after the first three commands so you can copy the test signing secret
to a second terminal before starting the server. Keep both terminals open.

```sh
mkdir -p secrets && chmod 700 secrets
echo '{}' > secrets/secrets.json && chmod 600 secrets/secrets.json
export RESTACT_JWT_SECRET=$(openssl rand -base64 48)
RESTACT_DATA_DIR=./data \
RESTACT_SECRETS_URL=file:$PWD/secrets/secrets.json \
RESTACT_SECRETS_MOUNT='ws/{ws}/secrets/{name}' \
restactd
```

In another shell, export the same `RESTACT_JWT_SECRET` value and mint a token for `alice`: `TOKEN=$(restactd token mint --sub alice)` (see [Add authentication](authentication.md)). The examples use `http://localhost:8080`.

The examples store secrets under `ws/1/secrets/`, which is the mount pattern `ws/{ws}/secrets/{name}` from the egress guide. Use your own mount.

## 1. Store the key and bind it to the route

Generate a key and write it to the mount. GitHub accepts any length, and the host refuses a key shorter than 16 bytes, so `openssl rand -hex 32` is a good choice. A `PUT` creates the reference with its binding, and the mount's [`seal` verb](../http-api.md#the-secrets-mounts-seal-verb) writes the key, read from stdin. This step also needs `jq` and the [`restact` client](../cli.md) (`cargo run -p restact --` from a source checkout). Check the `seal` route against discovery, as its reference describes, before you send a real key.

```sh
KEY=$(openssl rand -hex 32)
curl -X PUT -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"verifiers":"[{\"route\":\"github/acme:recv\",\"owner\":\"alice\"}]"}' \
  http://localhost:8080/act/ws/1/secrets/github-acme

printf '%s' "$KEY" | jq -Rs '{value: .}' |
  RESTACT_URL=http://localhost:8080 RESTACT_TOKEN=$TOKEN restact call ws/1/secrets/github-acme:seal -
```

The `verifiers` member is a string that holds a JSON array. Each entry names a route, written as discovery writes it, and the subject that owns the verb. The host deploys a verb with `verify` only when the reference lists that exact route and owner, so a secret cannot be pointed at a route its owner did not approve, and a verb that another principal later deploys at the same route does not inherit the binding. Only a list stored on the reference itself counts, never an ancestor's value or a declared default: a reference that stores no `verifiers` lists no route. Paste `$KEY` into the webhook's secret field at GitHub.

## 2. Deploy the receiver

A receiver answers anonymous callers, because the signature is the authentication, so it needs `exec=public`. With strict object binding the route's object must exist first.

```sh
curl -X PUT -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"purpose":"github receiver"}' http://localhost:8080/act/github/acme
curl -X PUT -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"purpose":"github work items"}' http://localhost:8080/act/work/acme
```

The second object is the parent of the work items the receiver writes; the receiver works without it, but you cannot read the parent itself until it exists.

The receiver turns each event into a work item and answers `202`. It never does the work itself. Save this as `recv.js`:

```js
// Queue a work item for each push or issue event, keyed by identifiers in the signed payload.
function handle(input) {
  let ev;
  try { ev = JSON.parse(input); } catch (e) { return { status: 200, body: "ignored" }; }

  let key = null;
  if (ev.after && ev.repository) {
    key = "push-" + ev.repository.id + "-" + ev.after;
  } else if (ev.issue && ev.action) {
    key = "issue-" + ev.issue.id + "-" + ev.action + "-" + ev.issue.updated_at;
  }
  if (key === null) return { status: 200, body: "ignored" };   // a 2xx for events you do not use

  const path = "work/acme/" + key.replace(/[^A-Za-z0-9-]/g, "-");
  if (obj.getAt(path, "state") === undefined) {                // a re-signed retry finds the item there
    obj.setAt(path, "state", "pending");
    obj.setAt(path, "payload", input);
  }
  return { status: 202, body: "queued" };
}
```

```sh
curl -gX POST -H "Authorization: Bearer $TOKEN" -H 'Content-Type: text/javascript' --data-binary @recv.js \
  'http://localhost:8080/act/modules?verb=github/acme:recv&kind=action&lang=text/javascript&http=true&verify=github&verify_secret=ws/1/secrets/github-acme&exec=public&runs_as=owner&llm=deny'
```

The response is `201`, and its `http.verify` member names the scheme, the secret reference and the principal that accepted the deliveries. A receiver may not hold `llm`; a new verb holds it only with `llm=allow`, so `llm=deny` here only states that. `runs_as=owner` lets the verb write under the owner's authority. Without it the verb runs as the anonymous principal and can write only where `anonymous` may. A function or action the receiver composes runs with that owner's authority too, so it starts only when its own owner wrote its current code with their own credential and belongs to the receiver's owner or to an owner the receiver's owner recorded for that exact call (see [Lent authority](../http-api.md#lent-authority)).

The verb reads the identifiers from the body and not from `X-GitHub-Delivery` or `X-GitHub-Event`. Those two header fields are not part of what GitHub signs, so anyone who holds a delivery can change them. Key a work item by something inside the signed content.

The deploy is refused when a rule is not met. The detail names the rule:

| Refusal | Cause |
|---|---|
| `400` `invalid-input` | `exec` is not public, `http` is missing, the verb is a function, its route has a pattern segment or ends in an accessor or lifecycle name, `redirects` is not none, the owner is `anonymous`, `requires` names `object-cas` (refused for every HTTP verb, not only receivers), or it is granted `llm`. A new verb holds `llm` only with `llm=allow`, so leave that out; a redeploy that omits the flag keeps the stored grant, so send `llm=deny` when you turn a verb that holds `llm` into a receiver |
| `403` `secret-not-mount` | `verify_secret` is not under the secrets mount |
| `403` `secret-denied` | the reference does not exist or you may not read it, answered alike |
| `403` `secret-not-bound` | the reference's `verifiers` member does not list this route and owner; the detail gives the entry to add |
| `403` `secret-too-short` | the key is under 16 bytes, or a `standard-webhooks` value is not valid base64 |

## 3. Send a delivery

GitHub signs the body with HMAC-SHA256 and sends the hex digest in `X-Hub-Signature-256`. To test without GitHub, sign a payload yourself:

```sh
printf '{"ref":"refs/heads/main","after":"9f2c1a7","repository":{"id":424242}}' > push.json
SIG=$(openssl dgst -sha256 -hmac "$KEY" -r < push.json | cut -d' ' -f1)
curl -gi -X POST -H "X-Hub-Signature-256: sha256=$SIG" -H 'X-GitHub-Event: push' \
  -H 'Content-Type: application/json' --data-binary @push.json \
  http://localhost:8080/act/github/acme:recv
```

```http
HTTP/1.1 202 Accepted

queued
```

The receiver wrote one work item, at `work/acme/` plus the key with each character outside `A-Za-z0-9-` replaced by `-`, so a timestamp's colons become dashes. List the items and read one:

```sh
curl -H "Authorization: Bearer $TOKEN" 'http://localhost:8080/act?prefix=work/acme/'
curl -H "Authorization: Bearer $TOKEN" http://localhost:8080/act/work/acme/push-424242-9f2c1a7
```

Send the same request again. The host does not run the verb a second time:

```http
HTTP/1.1 200 OK
restact-webhook-replay: 1
```

A request with a wrong signature is `403` and the verb does not run:

```json
{"detail":"this route accepts only signed deliveries: does not match","restact_code":"signature-invalid","status":403,…}
```

Sign the exact bytes you send. `printf` and `--data-binary` keep them, while `echo` adds a newline and `curl -d` can strip one.

## 4. Drain the queue on a schedule

The work items wait at `work/acme/…`. A schedule you register runs a second verb that claims a few items per tick and does the slow part. The receiver never calls a model or any other slow work, and no hook on a path it writes does either, because the sender is waiting and gives up after a few seconds. The drain is an ordinary action, deployed on its own object:

```js
// drain.js: claim up to five pending items per tick, work on each, mark it done.
function invoke(input) {
  const page = obj.query({ prefix: "work/acme/", predicate: { key: "state", value: "pending" }, limit: 5 });
  let done = 0;
  for (const row of page.objects) {
    try {
      obj.setAtIf(row.path, "state", "claimed", "pending");    // only one run wins an item
    } catch (e) {
      continue;
    }
    const ev = JSON.parse(String(row.properties.payload));
    obj.setAt(row.path, "summary", "handled " + (ev.after || (ev.issue && ev.issue.id)));
    obj.setAt(row.path, "state", "done");
    done += 1;
  }
  return String(done);
}
```

```sh
curl -gX POST -H "Authorization: Bearer $TOKEN" -H 'Content-Type: text/javascript' --data-binary @drain.js \
  'http://localhost:8080/act/modules?verb=work/acme:drain&kind=action&lang=text/javascript'
curl -X POST -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"target":"work/acme:drain","intervalSeconds":10}' http://localhost:8080/act/schedules
```

After the next tick the item reads `{"state":"done","summary":"handled 9f2c1a7",…}`. See [Schedules and subscriptions](schedules.md) for the registration.

The claim uses `setAtIf`, which needs the `object-cas` feature. A host that runs with `RESTACT_CONSISTENCY` set to a buffered level withdraws it (see [Update safely under contention](object-data.md#update-safely-under-contention)), and the drain would be refused. The receiver cannot claim anything itself, since an HTTP verb may not call `setAtIf` or `updateAtIf`.

Use a schedule and not a hook or a subscription. A hook runs inside the delivery's path and its cost is the owner's, at the sender's rate. A subscription is best effort and drops a firing that arrives inside its minimum gap, after the sender has already had its `2xx`.

If the sender signs a retry again with a different signature, the host treats
it as a new delivery. The receiver finds the existing work item by its key
and leaves it alone.

If the drain crashes after claiming an item, the item stays in `claimed`.
The example query never picks it up again. For production, record a deadline
and have the drain reclaim items stuck in `claimed` past that deadline.
Make the work safe to repeat because a retry can run it twice.

## Signing recipes

Every scheme is HMAC-SHA256. The host never signs anything; these recipes are for testing a receiver and for the senders that you write yourself. Each one was checked against the scheme's published example where it has one, and by delivering the request to a host.

### GitHub

The signed content is the body. The header is `X-Hub-Signature-256: sha256=<hex>`.

```sh
SIG=$(openssl dgst -sha256 -hmac "$KEY" -r < body.json | cut -d' ' -f1)
```

GitHub's documentation gives the secret `It's a Secret to Everybody` and the payload `Hello, World!` (13 bytes, no newline), which sign to `757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17`:

```sh
printf 'Hello, World!' | openssl dgst -sha256 -hmac "It's a Secret to Everybody" -r | cut -d' ' -f1
```

### Slack

The signed content is `v0:`, the timestamp, `:` and the body. The headers are `X-Slack-Request-Timestamp` and `X-Slack-Signature: v0=<hex>`. The timestamp must be within 300 seconds of the host's clock.

```sh
TS=$(date +%s)
SIG=$({ printf 'v0:%s:' "$TS"; cat body.txt; } | openssl dgst -sha256 -hmac "$KEY" -r | cut -d' ' -f1)
curl -gX POST -H "X-Slack-Request-Timestamp: $TS" -H "X-Slack-Signature: v0=$SIG" \
  -H 'Content-Type: application/x-www-form-urlencoded' --data-binary @body.txt \
  http://localhost:8080/act/slack/acme:recv
```

### Stripe

The signed content is the timestamp, `.` and the body. The header is `Stripe-Signature: t=<timestamp>,v1=<hex>`. The stored key is the whole `whsec_…` string as Stripe shows it, not a decoded form. Entries other than `t` and `v1` are ignored, so Stripe's extra debugging entries do no harm.

```sh
TS=$(date +%s)
SIG=$({ printf '%s.' "$TS"; cat body.json; } | openssl dgst -sha256 -hmac "$KEY" -r | cut -d' ' -f1)
curl -gX POST -H "Stripe-Signature: t=$TS,v1=$SIG" -H 'Content-Type: application/json' \
  --data-binary @body.json http://localhost:8080/act/stripe/acme:recv
```

With the Stripe CLI, `stripe listen` prints a signing secret that starts with `whsec_`. Store that string as the key, then forward real test events to the route:

```sh
stripe listen --forward-to localhost:8080/act/stripe/acme:recv
stripe trigger invoice.paid
```

### Standard Webhooks

The signed content is the message id, `.`, the timestamp, `.` and the body. The headers are `webhook-id`, `webhook-timestamp` and `webhook-signature: v1,<base64>`, and an empty `webhook-id` is refused as `malformed-header`. The stored value is `whsec_` followed by the base64 of the key, or that base64 alone, and the key is the decoded bytes. The signature is padded base64 of the raw 32-byte MAC, so the key goes to openssl as hex:

```sh
WHSEC='whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw'
KEYHEX=$(printf '%s' "${WHSEC#whsec_}" | openssl base64 -d -A | od -An -tx1 | tr -d ' \n')
ID=msg_$(openssl rand -hex 8); TS=$(date +%s)
SIG=$({ printf '%s.%s.' "$ID" "$TS"; cat body.json; } \
  | openssl dgst -sha256 -mac HMAC -macopt hexkey:"$KEYHEX" -binary | openssl base64 -A)
curl -gX POST -H "webhook-id: $ID" -H "webhook-timestamp: $TS" -H "webhook-signature: v1,$SIG" \
  -H 'Content-Type: application/json' --data-binary @body.json http://localhost:8080/act/sw/acme:recv
```

The specification's example, with that secret, the id `msg_p5jXN8AQM9LWM0D4loKWxJek`, the timestamp `1614265330` and the body `{"test": 2432232314}`, signs to `g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=`.

### Svix

Svix signs with the Standard Webhooks scheme, so the recipe above applies, with the secret from the Svix dashboard. By default Svix names its header fields `svix-id`, `svix-timestamp` and `svix-signature`. The host reads only the `webhook-` names, so a receiver for Svix needs an endpoint that Svix sends under the `webhook-` prefix, which Svix offers as a white-label option on its paid plans. A delivery that arrives with only the `svix-` names is refused as `missing-header`. Svix's own CLI was not run against this host.

The host does not answer a sender's endpoint handshake, because that would turn the key into a signing oracle. A handshake that arrives signed, such as Slack's `url_verification`, is an ordinary delivery that your verb answers itself.

## What a sender sees

| Situation | Answer |
|---|---|
| The verb ran and committed | the verb's own status, for example `202` |
| The same signed delivery arrives again after a commit | `200`, an empty body and `Restact-Webhook-Replay: 1`; the verb does not run |
| The same delivery arrives while the first still runs | `409` `request-in-flight` with `Retry-After: 1`, at once |
| The verb failed, answered `400` or more, or the host refused it after the signature check | the failure; the claim is released, so a resend runs again |
| Header field missing, malformed or stale, or the signature does not match | `403` `signature-invalid`, with no `WWW-Authenticate`; the detail ends in one reason |
| The request reached the verb by inheritance and not at its own route | `403` `forbidden` |
| The body is over the cap | `413` |
| The key, the binding or the owner's read could not be confirmed | `503` `unavailable` with `Retry-After: 1`, the same for every cause |
| The owner's webhook account is over its limit for the window, or has too many deliveries running at once on this node | `429` `quota`, naming the owner's webhook account |
| The replay guard is full | `503` `unavailable`, the detail naming the variable |
| The replay guard cannot record the delivery (its database does not answer, or its log cannot be written), or the claim was lost before the verb started | `503` `unavailable` with `Retry-After: 1`; the verb does not run, so resend |
| This node is starting too many deliveries at once (its claim capacity is full for a second) | `503` `unavailable` with `Retry-After: 1`, the detail naming the claim capacity; resend, nothing was claimed. A full replay guard's `503` has no `Retry-After` and names a variable |
| The owner's webhook account has too many deliveries starting on this node at once | `429` `quota` with `Retry-After: 1`; resend, nothing was claimed |

The reasons behind a `403` are `missing-header`, `malformed-header`, `stale-timestamp`, `future-timestamp` and "does not match". They describe only the request. A failure on your side is always the same `503`, so an anonymous sender learns nothing about whether the secret exists, who may read it or how long it is.

GitHub's Redeliver button resends the same bytes with the same signature. If the first delivery was accepted within the last 72 hours, the host answers it as a replay with `200` and does not run the verb. If the first one failed and was released, the redelivery runs.

Stripe and Slack sign again with a new timestamp when they retry, so a retry is a new delivery and runs.

Answer `2xx` for every event you do not use, and never a `3xx`. A released `github` delivery has no timestamp, so anyone who holds its bytes can replay it until you change the secret.

## Replay protection, not deduplication

The guard checks whether the host already accepted this exact signed request.
It tracks the route, secret reference and signature the host computed. A retry
with a fresh signature can pass that check, and some senders deliberately
deliver an event more than once. To process an event only once, keep a record
keyed by an identifier inside the signed content, as the receiver does with
its work item path.

How long an identity is kept depends on the scheme.

| Scheme | Kept until |
|---|---|
| `slack`, `stripe`, `standard-webhooks` | the signed timestamp is more than 360 seconds old, which is the 300 second window plus a margin for clock skew |
| `github` | 72 hours after the host accepted the delivery |

`github` has no timestamp, so the rule has a hole that you should know about. After 72 hours a captured delivery is accepted again, and again every 72 hours, for as long as the secret is unchanged. GitHub's `X-GitHub-Delivery` identifier is not signed, so you cannot deduplicate on it; deduplicate on signed content such as the identifiers in the payload. Prefer a sender's timestamped scheme where it offers one.

The guard is kept on disk or in PostgreSQL and is shared by the nodes on one store. Restoring an older checkpoint or a PostgreSQL backup forgets the identities accepted after it was taken, so those deliveries can run once more while their retention lasts. An operator reset keeps them. A crash between a delivery's commit and its identity reaching disk has the same effect for that one delivery. See [Storage and scaling](../operate/storage.md).

One owner can hold at most its share of the guard. `RESTACT_WEBHOOK_MAX_REPLAY_IDS_PER_OWNER` defaults to a quarter of `RESTACT_WEBHOOK_MAX_REPLAY_IDS`, which is 65536 identities at the defaults, or about 910 `github` deliveries an hour. An owner at its cap has all of its verify-gated routes refused with `503` for up to 72 hours, and GitHub does not retry a refusal. A receiver for a public repository, whose event rate anyone can raise, should run under an owner principal of its own. Both caps are in [Configuration](../configuration.md#quotas--rate-limiting).

A verify-gated route ignores `Idempotency-Key`. The replay guard is its deduplication.

## What a delivery costs

A verified delivery does not run on the caller's account, since the caller is anonymous, and it does not run on the owner's own account either. Each owner has a webhook account, shared by all of that owner's verify-gated verbs. The delivery's fuel and calls are charged to it. A flood of signed deliveries therefore cannot use up the quota that your own requests draw on.

The account is capped even on a host with no quota configured: 65536 calls and 13107200000000 units of fuel a day. Past the cap a delivery gets `429` with a detail such as `the owner's webhook account calls quota exhausted`, and `github` never retries it. A delivery that finds the owner's webhook account already running its share of concurrent verbs on the node gets `429` `quota` too, with the detail `the owner's webhook account has too many deliveries in flight`; the per-principal cap `RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL` sets that share. An operator whose receivers are busier sets `RESTACT_QUOTA_CALLS` and `RESTACT_QUOTA_FUEL` high enough. Those variables cap ordinary principals too, so raising the webhook account's limit raises theirs as well. The account's window is `RESTACT_QUOTA_WINDOW_SECS`, or a day when it is unset. The boot line shows the caps in effect:

```text
quota: fuel=off calls=off storage_bytes=off objects=off window=lifetime webhook: calls=65536 (default) fuel=13107200000000 (default) window=86400s (default)
```

Stored bytes are not part of the account. Each object counts against its own `$owner`, so a receiver that stores data runs as its owner, and a receiver that runs as the caller would charge everything it writes to the shared `anonymous` principal. A host that takes signed deliveries should set `RESTACT_QUOTA_STORAGE_BYTES`, since a leaked secret otherwise lets a sender grow the owner's stored bytes without a bound. Work that a delivery's writes or events start, such as a hook, is billed to whoever registered it, which for your own hooks is your own account.

## Keys, rotation and revoking

The host keeps a resolved key in memory for 30 seconds, and the owner's `read` permission and the `verifiers` listing are checked on every delivery. Three consequences follow.

- Removing the route from `verifiers`, or taking away the owner's `read` on the secret, stops deliveries at once.
- A key changed through the mount applies at the next delivery on every node. A key changed directly in OpenBao, behind the mount, is not used: the reference still names the earlier version, and that value stays in use. Write the new value through the mount.
- After a key is deleted and one of the same name is created, another node can accept the deleted key for up to 30 seconds.
- A delivery that needs a key while another of the same owner's keys is loading gets `503` with `Retry-After: 1`. This happens only on a cold cache and at most once per key every 30 seconds. Stripe and Slack retry it. A `github` delivery needs a redelivery.

A program that embeds restactd can supply the keys itself, see [Secrets from your own store](../building-applications.md#secrets-from-your-own-store). Its answer is asked for at every delivery, and the server keeps no key.

Rotate per sender, and give each route its own secret. When one reference lists several routes, a delivery signed with it is accepted once at each of them, so a captured delivery can run once at another route; the deploy result warns about it. To rotate, revoke through `verifiers` or `read` first if you suspect a leak, send the new value to `seal`, and update the sender. Between the two steps deliveries signed with the old value are refused.

## Rules for a verify-gated verb

- A verify-gated verb runs only as the root of a verified delivery. A composed call, a hook, a schedule, a subscription, accessor dispatch and the MCP facet are refused with `403`, and the `restact mcp` bridge lists it as no tool. Test it with signed requests, as above.
- Only the verb's owner may set, keep or clear `verify`. Another principal with write access to the verb gets `403` for a replacement that keeps it.
- A replacement that omits `verify` keeps the scheme and the secret, and one that also leaves out `http=true` keeps the verb's declared `http` settings. What is kept counts as if the request had stated it: the code may import `request` and `response`, and `produces` may not name a type only the server writes (`400`). `verify=none` clears them, and for a verb that runs as its owner it is refused unless the same request states `runs_as`, so the deployer says whether the owner's authority stays.
- An HTTP verb cannot call `setAtIf` or `updateAtIf`, and a verify-gated verb cannot hold `llm`: the deploy is refused with a detail that points here. A delivery that needs a model call writes a work item that a schedule drains.
- The deploy result carries a warning when the secret's `verifiers` lists more than one route.

## Watching it

Every refused delivery writes a `webhook-audit:` line on the `restact.webhook.audit` log target, and a counter records every delivery. [Observability](../operate/observability.md#webhook-deliveries) has the line shapes. When deliveries fail, [Troubleshooting](../operate/troubleshooting.md#webhook-deliveries-fail) maps each reason to a fix.
