# Request lifecycle

The first request uses `GET` to run a function. The second uses `POST` to run an action. Module paths below are relative to `host/src/`.

To try both calls, use a host with the JavaScript runner. The host loads the sample verbs from `examples/playground/examples/` at startup when `RESTACT_SEED_DIRS` includes `examples/`, as it does with `make run`.

```sh
curl 'localhost:8080/act/hello:greet?input=Ada'          # a function, GET: Hello, Ada!
curl -X POST localhost:8080/act/counters/a:increment     # an action, POST: {"count":1}
```

## The path in one picture

```mermaid
sequenceDiagram
  participant C as Client
  participant R as Router (server/router.rs)
  participant A as Auth (edge_auth.rs, auth.rs, oidc.rs)
  participant I as Invoke (invoke.rs)
  participant E as Executor (wasm_exec.rs)
  participant G as Registry + policy
  participant V as Verb component
  participant S as Store
  C->>R: GET /act/obj:fn
  R->>R: host and origin checks
  R->>A: resolve principal
  A-->>R: principal
  R->>R: split path, check method and anonymous-write rule
  R->>I: invoke_op(route, Function, principal)
  I->>E: invoke (limited concurrency)
  E->>G: resolve route, check kind
  G-->>E: verb, policy
  E->>E: quota check
  E->>G: execute allowed for principal?
  E->>V: instantiate with fuel, deadline, memory
  V->>S: object.get (ACL checked as caller)
  V-->>E: output bytes
  E-->>I: result
  I-->>C: 200 + ETag (or 304)
```

## A function call, step by step

1. Router. `build_router` in `server/router.rs` maps `/act/{*path}` to `handle_act` in `server/dispatch.rs`. Two middlewares in `origin_guard.rs` run first: the `Host` allowlist and the cross-origin check. A request timeout and in-flight cap apply to the whole request.
2. Path split. `handle_act_inner` splits the path at the last colon. With no colon, the request is on the data plane (`data_plane.rs`). With one, the left side is the object and the right side is the verb, optionally followed by `/<property>`.
3. Authentication. `authenticate_request` in `edge_auth.rs` walks the identity chain (trusted header, then OIDC through `oidc.rs`, then an HS256 token through `auth.rs`) and produces a principal. A `restact.auth` tracing span wraps the whole dispatch.
4. Admission rules. The router rejects a mutation by an anonymous caller when authentication is configured. For a bare verb, `GET` means the function kind and `POST` the action kind.
5. Invocation. `invoke_op` in `invoke.rs` hands the request to the executor on a blocking thread, behind a limiter that caps concurrently executing verbs. The request body or the `?input=` query string becomes the verb's input.
6. Resolution. In `wasm_exec.rs`, `WasmtimeExecutor::invoke` asks `registry.rs` to resolve the route: the object path is matched against deployed patterns with an ancestor walk, and the deepest match wins. Among patterns at one level, the one with a literal at the first differing segment from the left wins. A kind mismatch is `405`.
7. Quota. `quota.rs` checks the tenant's fuel and call counters. Over quota returns `429`.
8. Policy. `invoke_core` checks the verb's execute policy (`policy.rs`) for the principal. Anonymous callers who fail get `401`, named callers `403`. A verb deployed to run as its owner switches principal after this check.
9. Instantiation. The verb's component, compiled once and cached by `compile_cache.rs`, is instantiated with a fresh store carrying fuel, an epoch deadline and a memory limiter. Script verbs instantiate the shared runner and pass it the stored source with the input.
10. Capabilities. While the verb runs, each host call goes through the linked interfaces. `object.get` consults `store.rs` through the same read rules as the data plane. `compose.invoke` re-enters `invoke_core` for the callee with the shared budget. A function's attempt to write returns `403`.
11. Response. Output bytes return to `invoke_op`. For a function it computes a weak `ETag`, honours `If-None-Match` with `304`, and adds `Cache-Control: private, no-cache` and `Vary: Authorization`. Errors are mapped to RFC 9457 problem documents by `http_util.rs`.

## An action call, step by step

An action follows the same first five steps. If the request has an idempotency key, the host checks whether it can replay a stored result before running the action.

```mermaid
sequenceDiagram
  participant C as Client
  participant I as invoke_action
  participant E as Executor
  participant S as Store
  C->>I: POST /act/obj:act (Idempotency-Key)
  I->>I: claim key, or replay stored result
  I->>E: invoke
  E->>E: policy, quota, instantiate
  E->>S: commit buffered writes on success
  E-->>I: result
  I->>I: store result under key
  I-->>C: 200, or 202 + Location
```

- `invoke_action` first handles an `Idempotency-Key`. A repeated key from the same authenticated caller replays the original result, with the media type its first response had, instead of running again. A claim on a key lasts as long as the run, even if the client disconnects, so a retry cannot run the action twice.
- The executor runs the action under the same checks. Writes to the verb's own object are buffered and merged into the store only if the invocation succeeds. Writes to other objects commit at the call, unless the server runs at the `atomic-invocation` consistency level or the verb is an HTTP verb (`http=true`): then the whole write set commits together.
- After the response is decided, a data change the verb made can trigger lifecycle hooks and event delivery. These run as separate invocations under their registrant's authority and do not alter the response.
- An action `POST` that sends `Prefer: respond-async` returns `202` with `Location: /operations/{id}`, which the client polls. On a host with authentication configured an anonymous caller's preference is ignored and the action runs synchronously (see the Async operations section of `docs/http-api.md`).

## With process isolation

With `RESTACT_ISOLATION=process`, step 5 changes: `process_exec.rs` starts a worker subprocess, passes it the principal and the input, and reads back the output. The worker opens the same durable store and applies the same resolution, policy and limits. The `Executor` trait in `executors.rs` is the seam that lets both backends return the same results.
