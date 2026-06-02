# Configuration

The reference host is configured entirely through **environment variables**. This document lists
every variable, explains the security posture, and gives a production checklist.

## Environment variables

### Core

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_BIND` | `127.0.0.1:8080` | Bind address. Set `0.0.0.0:8080` to expose beyond localhost — **only with auth enabled** (see [Security](#security)). |
| `RESTACT_SITE_DIR` | `site` | Directory served as the static website + playground. |
| `RESTACT_DATA_DIR` | *(unset)* | Enables the durable content-addressed `FsStore` at this path. **Absent → in-memory, ephemeral** (everything is lost on restart). |

### Authentication & authorization

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_JWT_SECRET` | *(unset)* | Enables HS256 bearer-token auth and the MOO owner/public policy. **Absent → anonymous-only** (see warning below). |

### Isolation

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_ISOLATION` | *(unset)* | Set to `process` for per-request worker-process isolation. **Requires `RESTACT_DATA_DIR`.** ([ADR-0019](../spec/decisions/0019-process-isolation-backend.md)) |
| `RESTACT_WORKER_TIMEOUT_MS` | `30000` | Kill deadline for a process-isolation worker. |

### Quotas & rate limiting

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_QUOTA_FUEL` | *(unset)* | Per-tenant cumulative fuel cap. Enforced on **both** backends — fuel is debited under process isolation too ([ADR-0022](../spec/decisions/0022-review-hardening-decisions.md)). |
| `RESTACT_QUOTA_CALLS` | *(unset)* | Per-tenant cumulative invocation cap. |
| `RESTACT_REQUEST_TIMEOUT_MS` | `60000` | Outer HTTP request timeout. `0` disables. |
| `RESTACT_MAX_INFLIGHT` | `256` | Global in-flight request cap. `0` disables. |

### Bootstrap / examples

| Variable | Default | Effect |
|---|---|---|
| `RESTACT_DEMO_WASM` | *(unset)* | Path to a demo component to bootstrap on startup. |
| `RESTACT_JS_RUNNER_WASM` | *(built `js-runner` path)* | The shared QuickJS runner component for the `text/javascript` tier ([ADR-0024](../spec/decisions/0024-js-scripting-embed-interpret.md)). If absent, the host starts **without** the JavaScript tier (discovery omits it; a `text/javascript` upload returns `415`). Built by `scripts/build-js-runner.sh`. |
| `RESTACT_PY_RUNNER_WASM` | *(built `py-runner` path)* | The shared monty runner component for the `text/x-python` tier ([ADR-0025](../spec/decisions/0025-python-scripting-tier-monty.md)). If absent, the host starts **without** the Python tier (discovery omits it; a `text/x-python` upload returns `415`). Built by `scripts/build-py-runner.sh`. |
| `RESTACT_PY_RUNNER_SHA` | *(unset)* | Optional sha256 **pin** for the Python runner (the untrusted-Python TCB). If set, the runner's content hash must match or the host refuses to register it (Python tier stays off); unset → register whatever is at the path and print its sha to pin. |
| `RESTACT_DOCS_DIR` | `docs` | Directory of `*.md` seeded as object data at startup (ADR-0023). |
| `RESTACT_RENDER_WASM` | *(built `render-html` path)* | The markdown renderer deployed on `docs:renderHTML`; if absent, `bootstrap_docs` is skipped. |

> ⚠️ **Breaking change (ADR-0024) — upgrading from the AssemblyScript tier.** The browser-compiled
> AssemblyScript on-ramp and the core-module execution path it used are **retired**, replaced by the
> server-interpreted JavaScript tier:
>
> - **`RESTACT_AS_EXAMPLES_DIR` is removed; use `RESTACT_JS_RUNNER_WASM`** (above) to point at the
>   shared QuickJS runner. The build script **`scripts/build-as-examples.sh` is removed** — build the
>   runner with `scripts/build-js-runner.sh` instead.
> - **`text/x-assemblyscript` uploads now return `415`** (`unsupported-language`); author verbs in
>   `text/javascript` (interpreted) or `application/wasm`.
> - **Durable pre-ADR-0024 AssemblyScript verbs must be re-deployed.** With a `RESTACT_DATA_DIR`
>   store, a stale core-module deployment record (no source binding, not a component) is **skipped at
>   load** with a `warning: skip '<route>': …` line on stderr — it is no longer invokable, because the
>   core-module path is gone. Re-deploy each such verb as `application/wasm` or `text/javascript`.

## Security

> ⚠️ **The default configuration is OPEN — no access control.**
>
> With **no `RESTACT_JWT_SECRET`** set, the host runs **anonymous-only**: every request is the
> `anonymous` principal, every anonymously-uploaded verb is owned by `anonymous`, and any caller
> is therefore its owner. That means **anyone can upload, replace the code of, re-policy, or
> delete any verb** via the management plane (`PUT`/`DELETE` on `:verb/code|policy|props`).
>
> This is intentional for the local spike/demo, which binds `127.0.0.1` only. **Do not expose a
> host beyond localhost without setting `RESTACT_JWT_SECRET`.**

The threat model is **untrusted, possibly malicious uploads from day one**
([ADR-0003](../spec/decisions/0003-untrusted-upload-trust-model.md)). The defenses, layered:

- **Sandbox.** WASI 0.2 components with no ambient authority; a verb reaches only what its WIT
  world imports. No `wasi:filesystem`, no `wasi:sockets`. Disallowed imports are rejected at
  upload (`403`).
- **Resource limits.** Epoch (wall-clock → `408`), fuel (CPU → `429`), memory (`507`) on every
  invocation, on both executor backends.
- **Authorization.** HS256 bearer auth + the MOO `owner`/`public` policy, runs-as-caller — a verb
  can never exceed the caller's authority ([ADR-0008](../spec/decisions/0008-execution-identity-runs-as-caller.md)).
- **Quotas.** Per-tenant cumulative fuel/call caps, fail-closed.
- **Composition safety.** Declared call graph, single shared budget, depth/fan-out/cycle bounds,
  attenuation.
- **Process isolation.** `RESTACT_ISOLATION=process` runs each request in a worker subprocess for
  cross-tenant memory isolation.

> ⚠️ **Object data plane.** The data plane is **first-writer-owns**: the first writer of an object
> owns it (`$owner`) and only the owner may write its *undeclared* properties (ADR-0023). But under
> the anonymous-open default **every caller is `anonymous`**, so they all share ownership — treat an
> exposed, unauthenticated host's undeclared object data as world-writable, and **enable auth**.
> Declared properties follow their `acl`/`final`; the reserved `@`/`$` namespaces are unaddressable;
> shared properties aren't writable via the data plane; per-object size + `RESTACT_QUOTA_CALLS` bound
> growth. Verbs that emit `text/html` (e.g. `render-html`) render
> attacker-controlled data: the host sends `nosniff` + a strict CSP, but don't serve such output
> same-origin with privileged cookies.

## Production checklist

Before exposing a host beyond localhost:

- [ ] **`RESTACT_JWT_SECRET`** set (auth on; no longer anonymous-only).
- [ ] **Object data ACLs** declared on any object whose data isn't meant to be world-readable/writable
      (undeclared = public; ADR-0023). `RESTACT_QUOTA_CALLS` set to bound data-plane writes.
- [ ] **`RESTACT_DATA_DIR`** set (durable store; required for process isolation).
- [ ] **`RESTACT_ISOLATION=process`** for cross-tenant memory isolation.
- [ ] **`RESTACT_QUOTA_FUEL`** / **`RESTACT_QUOTA_CALLS`** set (denial-of-wallet defense).
- [ ] **`RESTACT_REQUEST_TIMEOUT_MS`** / **`RESTACT_MAX_INFLIGHT`** / **`RESTACT_WORKER_TIMEOUT_MS`**
      reviewed for your load.
- [ ] **`RESTACT_BIND`** set deliberately, behind TLS termination.
- [ ] The management plane is reachable only by trusted principals (policy review).

## Examples

```sh
# Local demo (default): open, ephemeral, localhost only.
cargo run -p restact-host

# Durable + authenticated, still localhost.
RESTACT_DATA_DIR=./data RESTACT_JWT_SECRET=dev-secret cargo run -p restact-host

# Hardened, exposed.
RESTACT_BIND=0.0.0.0:8080 \
RESTACT_JWT_SECRET="$SECRET" \
RESTACT_DATA_DIR=/var/lib/restact \
RESTACT_ISOLATION=process \
RESTACT_QUOTA_FUEL=1000000000 RESTACT_QUOTA_CALLS=10000 \
  cargo run -p restact-host --release
```

### Container

The [`Dockerfile`](../Dockerfile) image already sets `RESTACT_BIND=0.0.0.0:8080` and
`RESTACT_DATA_DIR=/data`; pass any other variable with `-e` and persist `/data` with a volume. See
[Development → Docker](development.md#docker) for building the image.

```sh
# Durable + authenticated + process isolation, mapped to host port 8080.
docker run -d -p 8080:8080 \
  -e RESTACT_JWT_SECRET="$SECRET" \
  -e RESTACT_ISOLATION=process \
  -e RESTACT_QUOTA_FUEL=1000000000 -e RESTACT_QUOTA_CALLS=10000 \
  -v restact-data:/data \
  ghcr.io/cognitivegears/restact:latest
```

> A **bind-mounted** data dir (`-v ./data:/data`) must be writable by the image's non-root user
> (uid 10001), or the durable store silently falls back to in-memory. A **named volume**
> (`-v restact-data:/data`, as above) inherits the right ownership automatically.
