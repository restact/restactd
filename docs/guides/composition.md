# Compose verbs

One verb can call another and use its result. The host runs the whole call tree under one shared budget, with the original caller's authority at every step, and turns a failure anywhere in the tree into a defined response.

This guide builds a small chain, then shows how the budget, the caller's identity and failures travel through it.

## Prerequisites

- A running restactd on `localhost:8080` with the JavaScript tier. The same calls work from Python and Rust verbs.
- For the identity step, a host with HS256 authentication configured. [Add authentication](authentication.md) shows how to set it up and mint tokens.

## Call a verb from a verb

1. Deploy the callee, a function that upper-cases its input.

   ```sh
   curl -gX POST -H 'Content-Type: text/javascript' \
     --data-binary 'function invoke(i){ return i.toUpperCase(); }' \
     'localhost:8080/v1/modules?verb=util:shout&kind=function&lang=text/javascript&produces=text/plain'
   ```

2. Deploy the caller. It calls `compose(verb, input)`, and `calls=` declares the edge.

   ```sh
   curl -gX POST -H 'Content-Type: text/javascript' \
     --data-binary 'function invoke(i){ return compose("util:shout", "hello " + i); }' \
     'localhost:8080/v1/modules?verb=util:greetLoud&kind=function&lang=text/javascript&calls=util:shout&produces=text/plain'
   ```

3. Call the outer verb.

   ```sh
   curl -g 'localhost:8080/v1/util:greetLoud?input=ada'
   ```

   ```text
   HELLO ADA
   ```

What just happened: `compose` sent `"hello ada"` to `util:shout` and returned its output as a string. The caller does not need to know which language the callee is written in. A Python verb can call that same `util:shout`:

```python
def invoke(input):
    shouted = compose("util:shout", "hello " + input)
    return shouted + "!"
```

```sh
curl -gX POST -H 'Content-Type: text/x-python' --data-binary @loud.py \
  'localhost:8080/v1/modules?verb=py:loud&kind=action&lang=text/x-python&calls=util:shout&produces=text/plain'
curl -gX POST --data-binary ada localhost:8080/v1/py:loud       # HELLO ADA!
```

In a Rust verb built with the SDK's `compose` feature, the call is `restact_sdk::compose("util:shout", &input)?`; see [Write verbs in Rust](rust.md#compose-another-verb).

## Declare every call

The call graph is part of the deployment. A verb that calls something it did not declare is refused when the call happens:

```sh
curl -gX POST -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i){ return compose("util:shout", i); }' \
  'localhost:8080/v1/modules?verb=util:sneaky&kind=function&lang=text/javascript'
curl -g 'localhost:8080/v1/util:sneaky?input=ada'
```

```json
{"detail":"verb 'util:sneaky' is not declared to call 'util:shout'","restact_code":"not-declared","restact_verb":":sneaky","status":403,"title":"Forbidden","type":"about:blank"}
```

Functions and actions follow different rules. A function has no side effects, so a function may only declare calls to other functions. Declaring a call from a function to an action fails at deploy time, once the action exists:

```sh
curl -gX POST -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i){ return "side effect"; }' \
  'localhost:8080/v1/modules?verb=eff:act&kind=action&lang=text/javascript'
curl -gX POST -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i){ return compose("eff:act", ""); }' \
  'localhost:8080/v1/modules?verb=eff:fn&kind=function&lang=text/javascript&calls=eff:act'
```

```json
{"detail":"a function may not declare a call to the action 'eff:act'","restact_code":"invalid-call-graph","restact_verb":":fn","status":400,"title":"Bad Request","type":"about:blank"}
```

An action may declare calls to both kinds. This is what keeps `GET` safe: a function's whole tree is free of side effects.

The kind of each edge is recorded when the caller is written (a deploy, a code replacement or a rollback). An edge to a function stays a function call even if that verb is later redeployed as an action, and a call over it is refused `403` `forbidden-side-effect` until the caller is written again. A policy, properties, owner or restore write leaves the recorded kinds as they are. So when a callee changes kind, redeploy the verbs that call it. When both an exact edge and a `*:<verb>` pattern match a call, the exact edge decides.

## One budget for the whole tree

Every verb in a call tree draws from the same pool of compute, so a request cannot get more compute by splitting work across verbs. A frame that traps is charged to the quota for the fuel it could have burned, up to 120 fuel per nanosecond of its own run time and never more than its grant. Wall-clock time is shared the same way: the whole tree must finish within the root verb's time limit (a tree that overruns ends with `504`), and a composed verb runs in what remains of it, within its own limit if that is smaller. Memory is different: each verb instance has its own cap. In addition, `RESTACT_REQUEST_TIMEOUT_MS` (60 seconds by default) bounds the request as a whole. The defaults are in the discovery document under `defaultCapabilities`: 200 million compute units, 2 seconds and 32 MiB.

This pair makes the point. `bud:burn` loops `input` times, and `bud:tree` calls it four times:

```sh
curl -gX POST -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i){ let s=0; for(let k=0;k<Number(i);k++){ s+=k } return s; }' \
  'localhost:8080/v1/modules?verb=bud:burn&kind=function&lang=text/javascript'
curl -gX POST -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i){ let t=0; for(let k=0;k<4;k++){ t += Number(compose("bud:burn", i)); } return t; }' \
  'localhost:8080/v1/modules?verb=bud:tree&kind=function&lang=text/javascript&calls=bud:burn'

curl -g 'localhost:8080/v1/bud:burn?input=20000'      # 199990000
curl -g 'localhost:8080/v1/bud:tree?input=20000'      # 429
```

```json
{"detail":"CPU budget exhausted","restact_code":"cpu-budget","restact_verb":":tree","status":429,"title":"Too Many Requests","type":"about:blank"}
```

One `burn` call at 20000 fits in the budget. Four of them in one tree do not. The exact threshold depends on the script and the runner. Two structural limits apply too: a call chain may be at most 8 verbs deep (the entry verb counts), and one verb may make at most 16 `compose` calls per invocation. Past either limit the host answers `508`.

```sh
curl -gX POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "x"; }' \
  'localhost:8080/v1/modules?verb=fan:leaf&kind=function&lang=text/javascript'
curl -gX POST -H 'Content-Type: text/javascript' \
  --data-binary 'function invoke(i){ for(let k=0;k<Number(i);k++){ compose("fan:leaf",""); } return i; }' \
  'localhost:8080/v1/modules?verb=fan:many&kind=function&lang=text/javascript&calls=fan:leaf'
curl -g 'localhost:8080/v1/fan:many?input=16'      # 16
curl -g 'localhost:8080/v1/fan:many?input=17'
```

```json
{"detail":"max fan-out 16 exceeded","restact_code":"composition-cycle","restact_verb":":many","status":508,"title":"Loop Detected","type":"about:blank"}
```

`fan:many` calls the leaf verb `input` times in a loop. A call that would close a cycle is refused with the same status, `508`, and a detail such as `cycle detected: 'loop:a' is already on the call stack`.

## The caller's identity follows the chain

Each verb in the tree runs as the original caller, not as the verb above it and not as the verb's owner (unless the verb is deployed with `runs_as=owner`; see [Identity and authority](../concepts/identity-and-authority.md)). A callee cannot see or change anything the caller could not. Below a `runs_as=owner` verb, below a lifecycle hook's root, and in a schedule or subscription firing, the authority is lent, and a verb there that does not run as its owner starts only when its own owner wrote its current code with their own credential and belongs to an owner the lender chose: the lender itself, or the owner the calling verb recorded for that exact `calls` entry when it was last written. A `*:name` pattern that lands on another principal's verb, and a more specific definition of a declared route that another principal's object holds, are refused with `503`. A shared library reached that way gets no wider reach of its own: its `*:name` calls run only the lender's verbs, since a pattern records no owner, so a library that dispatches to its own owner's verbs declares exact routes or has those verbs run as their owner (see [Identity and authority](../concepts/identity-and-authority.md#running-as-the-owner)).

When a call below such a verb is refused, the detail says how long it lasts but not which verb it was. Look at the verbs the call reaches. `ownedByCaller` `false` in discovery on a verb you own is one sign that you did not write all of it (discovery has no owner filter, and it shows `false` on other principals' verbs too), and `GET <route>/history` shows `deployedBy` and `deployedVia` for each save. Neither is complete, since a verb reowned to its writer and an agent that saves unchanged bytes again show neither, so when in doubt save again, with your own credential, each verb you own that the call reaches. Saving a verb records the owner of the verb each of its exact routes reaches now, so check who owns each one first: a verb another principal put at a more specific route is a shadow, and saving would lend it your authority. For a callee that belongs to another principal, first find who owns the verb the route reaches. If another principal deployed it at a more specific route (a shadow), naming it in `calls` would lend it your authority, so change the route instead; name it exactly in the calling verb's `calls`, and save the calling verb again, only when you chose that owner.

An authenticated host uses strict binding, so create the parents first:

```sh
curl -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' --data '{}' localhost:8080/v1/vault
curl -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' --data '{}' localhost:8080/v1/api
```

Then store an object only its owner can read:

```sh
curl -X PUT -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
  --data '{"body":"launch codes","$policy":{"read":["owner"]}}' localhost:8080/v1/vault/1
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
  "localhost:8080/v1/modules?verb=$2&kind=function&lang=text/javascript&exec=public$3"; }
deploy vault-read.js vault:read
deploy via-read.js api:viaRead '&calls=vault:read'
deploy outer.js api:outer '&calls=api:viaRead'
```

Call `api:outer` as the owner, as another user, and with no credentials:

```sh
curl -g -H "Authorization: Bearer $ALICE" localhost:8080/v1/api:outer
curl -g -H "Authorization: Bearer $BOB"   localhost:8080/v1/api:outer
curl -g                                    localhost:8080/v1/api:outer
```

```json
{"outer":"1J8viswsNSSCYUrSU14W6OvcC4JB5jimYl6Eg-QqT90","inner":{"subject":"1J8viswsNSSCYUrSU14W6OvcC4JB5jimYl6Eg-QqT90","saw":"launch codes"}}
{"outer":"UWQnw3Z5sWC6F5Nr5Ht3WzTst1AndbzP9RWkG56E-Bs","inner":{"subject":"UWQnw3Z5sWC6F5Nr5Ht3WzTst1AndbzP9RWkG56E-Bs","saw":null}}
{"inner":{"saw":null}}
```

Subjects are pairwise by default (the values above are illustrative: opaque, and different on every server), computed per frame from the frame's verb owner and runs-as principal: here all three verbs belong to Alice, so every frame reports the same value for the same caller. A child owned by someone else sees a different value for that caller, and a `runs_as=owner` frame sees the owner's. The innermost verb reports the same subject as the outermost, and it reads the vault only for the person who could read it. The permission check happens at each hop, so composing verbs never widens what a caller can do.

## What happens when a callee fails

A failure inside a callee comes back to the caller as an exception (`compose` throws in JavaScript, raises `RuntimeError` in Python, returns `Err` in Rust). You can handle it, or let it propagate.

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
curl -g -G --data-urlencode 'input=[1,0]' localhost:8080/v1/calc:safe
curl -gi -G --data-urlencode 'input=[1,0]' localhost:8080/v1/calc:strict
```

```text
fallback: Error: divide by zero
    at invoke (eval_script:3:26)
```

```http
HTTP/1.1 422 Unprocessable Entity
{"detail":"Error: divide by zero\n    at invoke (eval_script:3:26)\n",...}
```

When a callee's error reaches the top uncaught, the caller of the whole chain gets that error's status and `detail`, such as `403` for a refused write or `422` for a script error. If the callee's failure is a host capability error, the message carries a code between SOH characters; the [JavaScript guide](javascript.md#handle-errors) shows how to read it. Do not put secrets in error messages: they travel back through every layer.

Writes follow the consistency level of the host. With `RESTACT_CONSISTENCY=atomic-invocation`, a failure that reaches the top of the tree discards the writes of every verb in it, and a callee failure that its caller catches discards only that callee's writes. See [Store and query object data](object-data.md#make-an-invocation-atomic).

## Next steps

- [Capabilities and budgets](../concepts/capabilities-and-budgets.md): the model behind declared edges and shared budgets.
- [Identity and authority](../concepts/identity-and-authority.md): `runs_as`, scopes and delegation.
- [Lifecycle hooks](lifecycle-hooks.md): verbs that fire on object changes, and the composition bounds that apply to them.
- [HTTP API](../http-api.md): status codes and error bodies.
