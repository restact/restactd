# Verified webhook receivers: `verify`, `verify_secret` and `verifiers`

An HTTP verb deployed with `verify` accepts only deliveries whose signature the host has checked. Offered when discovery lists `webhook-verification` (`service.httpVerbs.webhookSchemes` names the schemes). Full walk-through: the "Receive signed webhooks" guide, `docs/guides/webhooks.md`.

## Deploy

```
POST /act/modules?verb=github/acme:recv&kind=action&lang=text/javascript&http=true
    &verify=github&verify_secret=ws/1/secrets/github-acme&exec=public&runs_as=owner&llm=deny
```

| Param | Values | Effect |
|---|---|---|
| `verify` | `github` \| `stripe` \| `slack` \| `standard-webhooks` \| `none` | the scheme the host checks before the verb runs; `none` clears it |
| `verify_secret` | a reference under the host's secrets mount | the key; the reference's `verifiers` member must list this route and owner |

Requires `http=true`, `kind=action`, a concrete route (no `{id}`), `exec=public`, `redirects` none, and a non-anonymous owner. The object must exist under strict binding. A redeploy that omits `verify` keeps it, and without `http=true` it keeps the `http` settings too, which then bind `produces` and the code's imports as if stated; `verify=none` clears it and, for a verb that runs as its owner, needs an explicit `runs_as`. Only the verb's owner may set, keep or clear it. A verify-gated verb cannot hold `llm`: never deploy one with `llm=allow`, and pass `llm=deny` when a redeploy turns a verb that holds `llm` into a receiver, since omitting the flag keeps the stored grant. Its call tree cannot call `set-at-if` or `update-at-if`. The result's `http.verify` names the scheme and reference.

## The secret reference

An object at the mount. Its binding is written with `PUT /act/ws/1/secrets/github-acme`:

```json
{"verifiers": "[{\"route\":\"github/acme:recv\",\"owner\":\"alice\"}]"}
```

The key (at least 16 bytes) is written by the mount's `seal` verb, from stdin; a `PUT` with a `value` member is `400`. First take the route from discovery and check that its `sourceMediaType` is `application/x-native`; on a host without `secrets-management` a `seal` is an ordinary verb someone else may own. See `restact-data-plane`'s `references/objects.md`.

```sh
jq -Rs '{value: rtrimstr("\n")}' < key.txt | restact call ws/1/secrets/github-acme:seal -
```

`verifiers` is a string holding JSON text, a list of `{route, owner}`. Only a list stored on the reference itself counts, never an inherited value or a declared default. The host re-checks the binding and the owner's `read` on every delivery, so removing an entry or the right stops deliveries at once. A key is cached 30 s per node; a write through the mount applies at once on that node, a change made directly in the secrets backend within 30 s. Share a reference across routes only on purpose: a delivery signed with it is accepted once at each.

## Schemes (all HMAC-SHA256)

| Scheme | Header fields | Signed content | Stored key |
|---|---|---|---|
| `github` | `X-Hub-Signature-256: sha256=<hex>` | body | the string; no timestamp |
| `stripe` | `Stripe-Signature: t=<ts>,v1=<hex>` | `<ts>.<body>` | the whole `whsec_...` string |
| `slack` | `X-Slack-Request-Timestamp`, `X-Slack-Signature: v0=<hex>` | `v0:<ts>:<body>` | the signing secret |
| `standard-webhooks` | `webhook-id`, `webhook-timestamp`, `webhook-signature: v1,<base64>` | `<id>.<ts>.<body>` | `whsec_<base64>`; the key is the decoded bytes |

Timestamps must be within 300 s of the host clock. Svix sends `svix-*` names by default; the host reads only `webhook-*`, so use the endpoint's `webhook-` white-label option. A key under 16 bytes is refused at deploy (`403 secret-too-short`).

## What a sender gets

| Case | Answer |
|---|---|
| verb ran | the verb's own status |
| same signed delivery after a commit | `200`, empty body, `Restact-Webhook-Replay: 1`; verb not run |
| same delivery while the first runs | `409 request-in-flight`, `Retry-After: 1` |
| bad or missing header, stale time, wrong signature | `403 signature-invalid`, detail ends in the reason |
| key, binding or owner read unconfirmed | `503 unavailable`, `Retry-After: 1` |
| replay guard full | `503 unavailable`, no `Retry-After`; the detail names the variable to raise |
| the replay guard unable to record the delivery, or the claim lost before the verb started | `503 unavailable`, `Retry-After: 1`; the verb did not run |
| owner's webhook account spent, or its share of the claims this node is starting | `429 quota` |
| the node's claim capacity full for 1 s | `503 unavailable`, `Retry-After: 1` |

A failed run (error, status 400 or more, or a host refusal) releases the delivery, so a resend runs again. A verb that may have committed when the worker died is kept as accepted.

## Receiver rules

- Answer `2xx` unless a retry is wanted, never `3xx`; answer `202` within the sender's timeout.
- Do no slow work and no model call in the receiver or in a hook on a path it writes. Write a work item keyed by an identifier inside the signed payload (never `X-GitHub-Delivery`, which is unsigned), and drain items from a schedule the owner registers, claiming each with `set-at-if` (feature `object-cas`, withdrawn by `atomic-invocation`).
- The replay guard is anti-replay, not deduplication: a sender that signs a retry again makes a new identity. `github` has no timestamp, so its identities are kept 72 h from acceptance and a captured delivery is accepted again after that.
- A verify-gated route ignores `Idempotency-Key`.
- Deliveries are billed to the owner's webhook account (65536 calls and a fuel cap a day by default), not the caller's.
