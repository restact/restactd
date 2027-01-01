# Compose verbs

One verb can call another and use its result. The call tree shares a compute budget and a deadline. Each verb inherits the current caller’s permissions by default.

Start with a greeting that calls a second verb to turn text into uppercase.
Then test what happens when a helper runs out of time, lacks permission to
read an object or throws an exception.

## Prerequisites

- A running restactd on `localhost:8080` with the JavaScript tier. The same calls work from Python and Rust verbs.
- For the identity step, a host with HS256 authentication configured. [Add authentication](authentication.md) shows how to set it up and mint tokens.

## Call a verb from a verb

1. Deploy the callee, a function that upper-cases its input.

   ```sh
   curl -gX POST -H 'Content-Type: text/javascript' \
     --data-binary 'function invoke(i){ return i.toUpperCase(); }' \
     'localhost:8080/act/modules?verb=util:shout&kind=function&lang=text/javascript&produces=text/plain'
   ```

2. Deploy the caller. It calls `compose(verb, input)`, and `calls=` declares the edge.

   ```sh
   curl -gX POST -H 'Content-Type: text/javascript' \
     --data-binary 'function invoke(i){ return compose("util:shout", "hello " + i); }' \
     'localhost:8080/act/modules?verb=util:greetLoud&kind=function&lang=text/javascript&calls=util:shout&produces=text/plain'
   ```

3. Call the outer verb.

   ```sh
   curl -g 'localhost:8080/act/util:greetLoud?input=ada'
   ```

   ```text
   HELLO ADA
   ```

`compose` sent `"hello ada"` to `util:shout` and returned the uppercase result
as a string. You can call the same JavaScript function from another language.
If your host has the Python runner, save this action as loud.py to try calling
`util:shout` from Python.

```python
def invoke(input):
    shouted = compose("util:shout", "hello " + input)
    return shouted + "!"
```

```sh
curl -gX POST -H 'Content-Type: text/x-python' --data-binary @loud.py \
  'localhost:8080/act/modules?verb=py:loud&kind=action&lang=text/x-python&calls=util:shout&produces=text/plain'
curl -gX POST --data-binary ada localhost:8080/act/py:loud       # HELLO ADA!
```

In a Rust verb built with the SDK's `compose` feature, the call is `restact_sdk::compose("util:shout", &input)?`; see [Write verbs in Rust](rust.md#compose-another-verb).

## Declare every call

The call graph is part of the deployment. A verb that calls something it did not declare is refused when the call happens:

```sh
curl -gX POST -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i){ return compose("util:shout", i); }' \
  'localhost:8080/act/modules?verb=util:sneaky&kind=function&lang=text/javascript&produces=text/plain'
curl -g 'localhost:8080/act/util:sneaky?input=ada'
```

```json
{"detail":"verb 'util:sneaky' is not declared to call 'util:shout'","restact_code":"not-declared","restact_verb":":sneaky","status":403,"title":"Forbidden","type":"about:blank"}
```

Functions and actions follow different rules. A function has no side effects, so a function may only declare calls to other functions. Declaring a call from a function to an action fails at deploy time, once the action exists:

```sh
curl -gX POST -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i){ return "side effect"; }' \
  'localhost:8080/act/modules?verb=eff:act&kind=action&lang=text/javascript&produces=text/plain'
curl -gX POST -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i){ return compose("eff:act", ""); }' \
  'localhost:8080/act/modules?verb=eff:fn&kind=function&lang=text/javascript&calls=eff:act&produces=text/plain'
```

```json
{"detail":"a function may not declare a call to the action 'eff:act'","restact_code":"invalid-call-graph","restact_verb":":fn","status":400,"title":"Bad Request","type":"about:blank"}
```

An action may declare calls to both kinds. This is what keeps `GET` safe: a function's whole tree is free of side effects.

The kind of each edge is recorded when the caller is written (a deploy, a code replacement or a rollback). An edge to a function stays a function call even if that verb is later redeployed as an action, and a call over it is refused `403` `forbidden-side-effect` until the caller is written again. A policy, properties, owner or restore write leaves the recorded kinds as they are. So when a callee changes kind, redeploy the verbs that call it. When both an exact edge and a `*:<verb>` pattern match a call, the exact edge decides.

## One budget for the whole tree

The verbs in a call tree share one compute budget. Splitting work across
calls doesn’t increase it. If a frame traps, the host charges your quota for
the fuel the frame could have burned. The charge is capped at 120 fuel per
nanosecond of the frame’s run time and never exceeds its grant.

The whole tree must finish within the root verb’s time limit, or the host
returns `504`. A child gets the time remaining or its own limit, whichever
is shorter. Each verb instance has its own memory cap.

`RESTACT_REQUEST_TIMEOUT_MS` limits the entire request to 60 seconds by
default. Discovery lists the verb defaults under `defaultCapabilities`.
They’re 200 million compute units, 2 seconds and 32 MiB.

Compare the cost of one call with four. `bud:burn` loops `input` times,
and `bud:tree` calls it four times.

```sh
curl -gX POST -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i){ let s=0; for(let k=0;k<Number(i);k++){ s+=k } return s; }' \
  'localhost:8080/act/modules?verb=bud:burn&kind=function&lang=text/javascript'
curl -gX POST -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i){ let t=0; for(let k=0;k<4;k++){ t += Number(compose("bud:burn", i)); } return t; }' \
  'localhost:8080/act/modules?verb=bud:tree&kind=function&lang=text/javascript&calls=bud:burn'

curl -g 'localhost:8080/act/bud:burn?input=20000'      # 199990000
curl -g 'localhost:8080/act/bud:tree?input=20000'      # 429
```

```json
{"detail":"CPU budget exhausted","restact_code":"cpu-budget","restact_verb":":tree","status":429,"title":"Too Many Requests","type":"about:blank"}
```

One `burn` call at 20000 fits in the budget. Four of them in one tree do not. The exact threshold depends on the script and the runner. Two structural limits apply too: a call chain may be at most 8 verbs deep (the entry verb counts), and one verb may make at most 16 `compose` calls per invocation. Past either limit the host answers `508`.

```sh
curl -gX POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "x"; }' \
  'localhost:8080/act/modules?verb=fan:leaf&kind=function&lang=text/javascript&produces=text/plain'
curl -gX POST -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i){ for(let k=0;k<Number(i);k++){ compose("fan:leaf",""); } return i; }' \
  'localhost:8080/act/modules?verb=fan:many&kind=function&lang=text/javascript&calls=fan:leaf&produces=text/plain'
curl -g 'localhost:8080/act/fan:many?input=16'      # 16
curl -g 'localhost:8080/act/fan:many?input=17'
```

```json
{"detail":"max fan-out 16 exceeded","restact_code":"composition-cycle","restact_verb":":many","status":508,"title":"Loop Detected","type":"about:blank"}
```

`fan:many` calls the leaf verb `input` times in a loop. A call that would close a cycle is refused with the same status, `508`, and a detail such as `cycle detected: 'loop:a' is already on the call stack`.

## Limit one call

A callee that loops can use up the budget and the time of the whole tree. To keep some for yourself, limit the call. You can limit its
compute, its time in milliseconds, or both. The limit covers the verb you call and everything it calls.

When you call a verb you do not trust, set wall-ms as well as fuel. Each language spells the two limits its own way:

| Language | Call | Limits |
|---|---|---|
| JavaScript | `composeLimited(verb, input, limits)` | `fuel` and `wallMs`, members of `limits` |
| Python | `compose_limited(verb, input="", fuel=None, wall_ms=None)` | `fuel` and `wall_ms` |
| Rust SDK | `restact_sdk::compose_limited(verb, input, limits)` | `fuel` and `wall_ms`, fields of `CallLimits` |

Deploy a verb that never returns, and a caller that gives it 50 milliseconds. Save the caller as patient.js.

```js
function hostCode(e) {
  const m = String((e && e.message) || "");
  return m.startsWith("\u0001restact-host-error\u0001") ? m.split("\u0001")[2] : null;
}
function invoke(input) {
  try {
    return composeLimited("lim:spin", input, { fuel: 100000000, wallMs: 50 });
  } catch (e) {
    if (hostCode(e) !== "call-limit") throw e;
    return "no answer";
  }
}
```

```sh
curl -gX POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ for(;;){} }' \
  'localhost:8080/act/modules?verb=lim:spin&kind=function&lang=text/javascript&produces=text/plain'
curl -gX POST -H 'Content-Type: text/javascript' --data-binary @patient.js \
  'localhost:8080/act/modules?verb=lim:patient&kind=function&lang=text/javascript&calls=lim:spin&produces=text/plain'
curl -g 'localhost:8080/act/lim:patient'      # no answer
```

The error code tells you what ended the call:

- `call-limit`: the call passed a limit you set. You keep the rest of your own budget and time.
- `cpu-budget` or `timeout`: the callee met a limit of its own, or the whole tree ran out.
- `invalid-input`: you gave no limit, or a limit of zero. The callee did not run.

What the called verb had already committed stays, as after any failed call.

A limit never gives a call more than it would have without one. The callee's own limits and what is left of the tree's budget
and deadline still apply. The time counts from the moment the callee starts to run.

Only the verb that set the limit sees `call-limit`. If you don't catch it, your own caller gets `cpu-budget` or
`timeout` instead.

The host supports limited calls if `service.features` in discovery lists `composition-limits`.

## The caller's identity follows the chain

By default, a helper runs as the principal that called it. The host checks that principal’s permission to execute the helper. If the helper uses `runs_as=owner`, it then switches to its own owner’s subject. Its calls inherit that identity by default. For ordinary invocations, the original caller pays for the tree.
[Verified webhook deliveries](webhooks.md#what-a-delivery-costs) count against
the verb owner’s separate webhook account.

When a helper uses [lent authority](../concepts/identity-and-authority.md#lent-authority), the host checks who saved its code and whether the lender approved its owner. For example, if Alice’s owner-run action needs a helper that Bob owns, declare the exact route in `calls=` and save the action while that route resolves to Bob’s helper. A `*:name` pattern records no owner, so it cannot lend Alice’s permissions to Bob’s uploaded code.

If a call fails under lent authority, the error doesn't identify the helper.
Check `ownedByCaller` in discovery and `deployedBy` and `deployedVia` in
`GET /act/<route>/history`. A value of `false` for `ownedByCaller` on a verb
you own is a clue. Other owners’ verbs also show `false`, and these records
can miss a transfer back to the writer or an agent saving unchanged code.

Before saving any verb again, check who owns the helper at each exact route.
If a more specific definition redirects a call to another principal’s verb,
change the route. Adding that definition to `calls` or saving the caller while
the route points there would lend it your authority. Once you’ve verified the
targets, review and save the affected code with your own full credential.
If you’re unsure which helper failed, do this for each verb you own in the chain.

For this example, switch to a host with authentication enabled and mint tokens
for Alice and Bob. Set ALICE and BOB in your shell to the respective tokens.
The original caller’s identity stays the same throughout the chain. Authenticated hosts
use strict binding by default, so create the parents first.

```sh
curl -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' --data '{}' localhost:8080/act/vault
curl -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' --data '{}' localhost:8080/act/api
```

Then store an object only its owner can read:

```sh
curl -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
  --data '{"body":"launch codes","$policy":{"read":["owner"]}}' localhost:8080/act/vault/1
```

Deploy a reader and two layers above it. `exec=public` lets any caller run them. Save the three functions below as `vault-read.js`, `via-read.js` and `outer.js`:

```js
// vault:read
function invoke(i) {
  const v = obj.getAt("vault/1", "body");
  return { subject: caller.subject(), saw: v ?? null };
}
// api:viaRead (calls=vault:read)
function invoke(i) { return JSON.parse(compose("vault:read", "")); }
// api:outer (calls=api:viaRead)
function invoke(i) {
  return { outer: caller.subject(), inner: JSON.parse(compose("api:viaRead", "")) };
}
```

Deploy them as Alice:

```sh
deploy() { curl -gs -o /dev/null -w "%{http_code}\n" -X POST -H "Authorization: Bearer $ALICE" \
  -H 'Content-Type: text/javascript' --data-binary @"$1" \
  "localhost:8080/act/modules?verb=$2&kind=function&lang=text/javascript&exec=public$3"; }
deploy vault-read.js vault:read
deploy via-read.js api:viaRead '&calls=vault:read'
deploy outer.js api:outer '&calls=api:viaRead'
```

Call `api:outer` as the owner, as another user, and with no credentials:

```sh
curl -g -H "Authorization: Bearer $ALICE" localhost:8080/act/api:outer
curl -g -H "Authorization: Bearer $BOB"   localhost:8080/act/api:outer
curl -g                                    localhost:8080/act/api:outer
```

```json
{"outer":"1J8viswsNSSCYUrSU14W6OvcC4JB5jimYl6Eg-QqT90","inner":{"subject":"1J8viswsNSSCYUrSU14W6OvcC4JB5jimYl6Eg-QqT90","saw":"launch codes"}}
{"outer":"UWQnw3Z5sWC6F5Nr5Ht3WzTst1AndbzP9RWkG56E-Bs","inner":{"subject":"UWQnw3Z5sWC6F5Nr5Ht3WzTst1AndbzP9RWkG56E-Bs","saw":null}}
{"inner":{"saw":null}}
```

Subjects are pairwise by default. These illustrative values differ across hosts. All three verbs belong to Alice, so each sees the same identifier for a given caller. A helper owned by someone else would see a different identifier. Only Alice can read the vault, so Bob and the anonymous caller both get `null`.

## What happens when a callee fails

If a helper fails, `compose` throws in JavaScript, raises `RuntimeError` in
Python or returns `Err` in Rust. You can handle the failure or let it propagate.

For the next example, return to the local server without authentication.
Save and deploy each of the three functions separately, using the routes
and call declarations in the comments. Deploy the division function first.

```js
// calc:div: [a, b] -> a / b
function invoke(i) {
  const [a, b] = JSON.parse(i);
  if (b === 0) throw new Error("divide by zero");
  return String(a / b);
}
// calc:safe (calls=calc:div, produces=text/plain): recover with a fallback
function invoke(i) {
  try { return compose("calc:div", i); }
  catch (e) { return "fallback: " + e.message.split("\u0001").pop(); }
}
// calc:strict (calls=calc:div): do not catch
function invoke(i) { return compose("calc:div", i); }
```

```sh
curl -g -G --data-urlencode 'input=[1,0]' localhost:8080/act/calc:safe
curl -gi -G --data-urlencode 'input=[1,0]' localhost:8080/act/calc:strict
```

```text
fallback: a script raised an error that it did not handle
```

```http
HTTP/1.1 422 Unprocessable Entity
{"detail":"a script raised an error that it did not handle","restact_code":"script-error",...}
```

When a callee's error reaches the top uncaught, the caller of the whole chain gets that error's status and `detail`, such as `403` for a refused write or `422` for a script error. If the callee's failure is a host capability error, the message carries a code between SOH characters; the [JavaScript guide](javascript.md#handle-errors) shows how to read it. A caller never receives the runtime's text, so `calc:safe` cannot read "divide by zero" from `calc:div`. To tell a caller why, return an error with words of your own. When the error passes on unchanged, the last answer carries [`restact_failure`](../reference/errors.md#a-failed-verbs-runtime-message) about the callee, for a reader who may replace the callee's code.

Writes follow the consistency level of the host. With `RESTACT_CONSISTENCY=atomic-invocation`, each verb in the tree commits all its writes together when it succeeds and discards them all when it fails. The rule covers one verb at a time, not the tree: a callee that succeeded keeps its writes when its caller fails later. Published events follow the writes: at this level a verb's events go out when it commits, and a verb that fails sends none. To make several writes succeed or fail together, make them all in one verb. See [Store and query object data](object-data.md#make-an-invocation-atomic).

## Next steps

- [Capabilities and budgets](../concepts/capabilities-and-budgets.md): the model behind declared edges and shared budgets.
- [Identity and authority](../concepts/identity-and-authority.md): `runs_as`, scopes and delegation.
- [Lifecycle hooks](lifecycle-hooks.md): verbs that fire on object changes, and the composition bounds that apply to them.
- [HTTP API](../http-api.md): status codes and error bodies.
