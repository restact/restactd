# Embed restactd in a Rust app

Embed restactd when your Rust app needs to serve its own HTTP routes or let
uploaded code call a Rust function you provide. For example, your app can
fetch posts for a reader and let that reader write a verb to rank them.

If you're writing the ranking function to upload, see [Authoring verbs](authoring-verbs.md).

## The two-tier model

The code you compile into your binary has the permissions of the server
process. The host runs code your users upload in a sandbox.

| | Code in your application | Uploaded verbs |
|---|---|---|
| Who writes it | You, the operator | Your users or third parties |
| What it is | Native Rust verbs and custom HTTP routes compiled into your binary | WebAssembly, JavaScript or Python verbs uploaded over HTTP |
| Trust | Trusted code with full process authority | Limited to granted interfaces and the permissions of the identity it runs as |
| How it runs | A host function | A Wasmtime sandbox with fuel, time and memory limits |
| Examples | `feed:candidates`, a WebFinger route, federation delivery | A custom feed ranking, profile widget or redaction filter |

For the feed, write a native `feed:candidates` verb that runs an indexed query
over everyone's posts. Run it as the caller so it returns only posts that
person may read. A reader can then upload a `timeline:rank` verb that calls
yours and sorts the results. The reader controls the ranking without direct
access to the database. The server limits how much fuel the ranking can use.

> [!NOTE]
> Use the stock `restactd` binary for applications built entirely from uploaded
> verbs and object data. Embed it if you need to contact another server,
> serve a non-`/act` URL such as a WebFinger endpoint or an ActivityPub actor
> document, or offer a controlled way to run a privileged query.

## The embedding API

The `restactd` crate provides both the Rust library and the stock server.
This example assumes your application and the `restactd` checkout are
sibling directories. Adjust the path to your checkout or use a Git
dependency pinned to a commit. The example registers a feed function that
returns an empty array. Replace the body with your own query when you're
ready to connect a data source.

```toml
# Cargo.toml of your platform crate
[dependencies]
restactd = { path = "../restactd/host" }
```

```rust
// src/main.rs of your platform crate: a thin entry, exactly like the stock binary.
use std::sync::Arc;
use restactd::{HostBuilder, NativeCtx, NativeVerbSpec, Policy, VerbKind};

fn main() -> std::process::ExitCode {
    let builder = HostBuilder::new()
        .register_native_verb(
            "feed:candidates",
            NativeVerbSpec::new(VerbKind::Function, Policy::default_for("anonymous")),
            Arc::new(|ctx: &mut NativeCtx| {
                // ...privileged work, run as the caller (see below)...
                Ok(b"[]".to_vec())
            }),
        );
    match restactd::run(builder) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        // The host already logged a refusal; mapping the error keeps the exit status and prints nothing more.
        Err(e) => e.into(),
    }
}
```

Call `restactd::run(builder)` to open the configured storage backends, apply
your `HostBuilder` registrations and start serving. Your binary uses the same
settings for storage (`RESTACT_DATA_DIR` or `RESTACT_DATABASE_URL`), isolation
and authentication as the stock server. See [Configuration](configuration.md)
for the full list. You can register native verbs, custom routes and site checks.
The server has no built-in website, so `GET /` and other paths outside the
API are available for your own routes.

**Call `run` once per process.** Telemetry and the isolation label are
global. Retrying after a startup failure keeps the first call's settings.

The stock binary starts in `restactd::cli::main()`. It handles `--help`,
`--version`, `healthcheck`, `checkpoint`, `restore`, `reown`, `audit ancestry`,
`identity-key create`, `subject` and `token mint` without starting a server. With no
subcommand it calls `restactd::run_default()`. The return type of `cli::main()`
is `anyhow::Result<ExitCode>`.

`run_default()` is shorthand for `run(configure_host())`, which uses the default
extensions. Both it and `run` return `Result<(), restactd::BootError>` and
print the build information to stdout before startup, except in isolation
workers. The host logs startup failures (bad settings, unusable stores or
failed safety checks) and runtime failures (such as a failed bind) once.
It returns an error with `exit_code()` 1. Your application decides when to exit.

In your own binary, map that error to an exit code as shown in
`fn main() -> ExitCode` above. Returning a `Result` from `main` would make
Rust print a second `Error:` line.

### `HostBuilder`

Chain these methods to register your application's handlers before the server starts.

```rust
HostBuilder::new()
    .register_native_verb(route, spec, handler)   // a host-implemented verb
    .register_route(method, path, handler)        // a custom non-/act HTTP route
    .reserve_subject_prefix("agent:")             // keep a subject namespace for your own HS256 principals
    .require_script_tier(ScriptTier::JavaScript)  // refuse to start without this script runner
    .register_site_check(scope, revision, hook)   // a rule on what leaves an address, see Site checks
    .register_site_prepare(route, revision, prepare)
    .secret_lookup(lookup)                        // your own source of secrets, see Secrets from your own store
```

`HostBuilder` is `Clone` and cheap to clone (handlers are `Arc`s). That matters for process isolation. Under `RESTACT_ISOLATION=process` the per-request worker re-execs your binary and re-runs `main`, which rebuilds the same builder, so your native verbs resolve identically in the parent and the worker. The only rule: build the `HostBuilder` deterministically (the worker must produce
the same registrations the parent did). The worker receives only an allowlisted environment, so decide what to
register from code or from allowlisted variables, and never from a random seed or the wall-clock.

Uploaded Wasm components are compiled in a child process, and the child is your binary re-executed with
`RESTACT_COMPILE_CHILD` set. So `main` must call `restactd::run` before it writes anything to stdout. A binary that
cannot do that (a test harness, for example) names one that can with `HostBuilder::compile_child_exe(path)`, such as the
stock `restactd`. The path is resolved once at boot, and a path that does not resolve refuses boot. The boot probe runs the named binary exactly as it runs the default, and a binary that gives no
answer refuses boot.

### Get the script runners

For JavaScript uploads, install `js_runner.wasm`. For Python, install
`py_runner.wasm`. Cargo doesn't include these components with the `restactd`
crate. The server can build and start without them, but uploads in a
language with no runner return `415`. Match each runner to your dependency.

| Your `restactd` dependency | Runner to use |
|---|---|
| A release, by version or by its tag | The `restactd-runners` archive of that release |
| Any other commit | A runner built from that same commit |

A runner from the nearest release may not match a commit between two releases. When you move the dependency, replace
the runners and their pins too. Script verbs that are already deployed keep the runner they were deployed with until you
deploy them again.

**From a release.** Download and verify the archive, then unpack it:

```sh
VERSION=0.1.0-rc.5
base=https://github.com/restact/restactd/releases/download/v$VERSION
curl -fLO $base/restactd-runners-v$VERSION.tar.gz
curl -fLO $base/checksums.txt
sha256sum -c checksums.txt --ignore-missing
gh attestation verify restactd-runners-v$VERSION.tar.gz --repo restact/restactd --deny-self-hosted-runners
tar -xzf restactd-runners-v$VERSION.tar.gz
```

The runners are in `restactd-runners-v$VERSION/share/restactd/runners/`. On macOS, check with
`shasum -a 256 -c checksums.txt --ignore-missing`.

**From a commit.** For a Git dependency, check out the commit that your `Cargo.lock` names and build there. For a path
dependency, build in the checkout that the path names. The tools are listed in [Build from source](start/install.md#build-from-source).

```sh
git clone https://github.com/restact/restactd
cd restactd
git checkout <commit>
make build-js-runner    # examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
make build-py-runner    # examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm
cd ..
```

**Install them beside your binary.** The host looks for `share/restactd/` next to the directory that holds the running
executable, whatever the executable is called:

```text
my-platform/
  bin/my-platform
  share/restactd/runners/js_runner.wasm
  share/restactd/runners/py_runner.wasm
```

Run these commands, like the ones above, from the directory that holds `my-platform/`. From the archive, copy the whole
`share/` directory:

```sh
cp -R restactd-runners-v$VERSION/share my-platform/
```

From your own build, copy the two files:

```sh
mkdir -p my-platform/share/restactd/runners
cp restactd/examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm my-platform/share/restactd/runners/
cp restactd/examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm my-platform/share/restactd/runners/
```

With `cargo run` the executable is in `target/debug/`, so the same rule finds `target/share/restactd/runners/`. If there
is no `share/restactd/` directory, the host looks under `examples/` in the working directory instead. To keep a runner
anywhere else, set `RESTACT_JS_RUNNER_WASM` or `RESTACT_PY_RUNNER_WASM` to its full path. The value `off` turns that
language off.

**Require a language your program needs.** A runner that is missing or refused only turns its language off, and the
server starts. If your program cannot work without it, call `.require_script_tier(ScriptTier::JavaScript)` or
`.require_script_tier(ScriptTier::Python)`. The server then refuses to start when that runner does not load, and says why.
`RESTACT_REQUIRE_SCRIPT_TIERS=js,python` does the same from the environment.

**Pin the hashes.** The runners are trusted code: every script verb runs inside one. A build of your own has
no runner hash built in, so it loads whatever file it finds. With `sha256sum` (`shasum -a 256` on macOS), take the
hash of each runner file that you verified or built. Set `RESTACT_JS_RUNNER_SHA` and `RESTACT_PY_RUNNER_SHA` to those
hashes where the host runs. A file with another hash is not loaded, and its language stays off.

The pins also matter for a data directory that already holds a script verb. Without a pin, a file missing from
the default place does not turn the language off there: the host keeps the stored runner and prints `stored runner kept`.

At startup the host prints one line for each language, with the runner's path and the start of its hash, or the reason
it loaded no file. Clients see the languages that are ready in `service.acceptedSourceLanguages` of the
[discovery document](concepts/discovery.md). All the runner variables are in
[Configuration](configuration.md#seeding-and-runners).

To check the setup, build your binary, install it at `my-platform/bin/my-platform` and start it without authentication on
your own machine:

```sh
(cd my-platform && cargo build --release)
mkdir -p my-platform/bin
cp my-platform/target/release/my-platform my-platform/bin/
my-platform/bin/my-platform
```

In a second terminal, upload a verb and call it:

```sh
echo 'function invoke(input) { return "hello " + input; }' > hello.js
curl -X POST -H 'Content-Type: text/javascript' --data-binary @hello.js \
  'localhost:8080/act/modules?verb=demo:hello&kind=action&lang=text/javascript&event=deny'
curl -X POST --data 'Ada' localhost:8080/act/demo:hello      # -> hello Ada
```

### Debug builds and the scripting tiers

If a script upload works in a release build but fails in a debug build,
check the startup log. With an empty compile cache, a debug build can exceed
the compile process's CPU limit (`RESTACT_COMPILE_CPU_SECONDS`, 30 seconds by
default) while compiling a runner. The server logs the limit, starts without
that language and returns `415` for `PUT text/javascript` or `text/x-python`.

Cargo reads `[profile]` settings only from the root manifest of the workspace
you're building. That means your crate doesn't inherit the
`[profile.dev.package.*]` overrides in restactd's `Cargo.toml` that optimize
Cranelift for debug builds. Copy these overrides into your workspace's root
`Cargo.toml` to keep the runners available during development.

```toml
[profile.dev.package.cranelift-codegen]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.cranelift-frontend]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.cranelift-bforest]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.cranelift-entity]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.cranelift-bitset]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.cranelift-control]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.regalloc2]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.wasmtime-internal-cranelift]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.wasmtime-environ]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.wasmparser]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.gimli]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.object]
opt-level = 3
debug = "line-tables-only"
[profile.dev.package.wasmtime]
opt-level = 1
debug = "line-tables-only"
```

The list follows restactd's own `Cargo.toml`, so compare the two when you move to a newer restactd.

### Native verbs

A native verb is a trusted Rust function. Clients call it in the same way as
an uploaded verb. The host applies the same routing, composition, accessor
dispatch, caller permissions, policy checks and tenant quotas to both.

Native code consumes no WebAssembly fuel and has no guest memory or compute
limit. Its name follows the same rule as an uploaded verb's (camelCase,
`[a-z][a-zA-Z0-9]*`); with any other name the server does not start. In discovery, `:verb/meta` and `/openapi.json`, its descriptor includes
`maxDurationSeconds` and omits `maxComputeUnits` and `maxMemoryBytes`.

The deadline in `limits.wall_clock_ms` defaults to 2 seconds. When the native
verb starts a call chain, its deadline also limits the verbs it calls.

- After the deadline, `set_at`, `set_value_at`, `update_at`, `update_at_if` (and their `update_value_*` forms), `set_subject_at`, `remove_at`,
  `remove_at_if`, `remove_value_at_if`,
  `delete_at`, `remove_bytes_at`, `publish`, `publish_ephemeral`, `compose`, `compose_limited` and `block_on` fail with
  `timeout` and take no effect.
- On the bound object, `set`, `set_value`, `set_subject` and `remove` can still
  return `Ok`. The host discards those buffered writes.
- A handler that returns late gets `504` whether it succeeded or failed.
  The host can't interrupt native code, so it sends the `504` only when the
  handler returns or the request times out. Set time limits on slow work in your handler.

In the server process a native verb holds one of the server's 512 threads for blocking work until it
returns, also while it waits in `block_on`. The future runs on the server's own runtime, so blocking work
that it starts, such as `tokio::fs` or the DNS lookup of an HTTP client, needs a second thread from the
same 512. If waiting native verbs hold all of them, that work cannot start and neither can any other
blocking work in the server, until one of them returns. A verb waiting for such work waits until
then, or until its own deadline.

At the default `RESTACT_MAX_WASM_INFLIGHT` of 256, native verbs alone cannot fill the pool. With `0`, or
from 512 up, they can, so keep it below 512 less [`RESTACT_MAX_BLOCKING_READS`](configuration.md). A
custom route's handler uses the same 512 threads, and `RESTACT_MAX_WASM_INFLIGHT` does not count the
handler itself. Under `RESTACT_ISOLATION=process` a called native verb's future runs in its worker, which
has threads of its own. A lifecycle hook fired by a direct object write still runs in the server process.

Native errors normally keep their code and status. Some codes, including
`quota`, `timeout` and `request-in-flight`, require a matching failure in
the host. Returning one yourself produces `422` `invalid-input` with the
attempted code and no `Retry-After`. You can pass through a composed call's
`quota` or `timeout` or a commit's `quota` from the same request and keep the
original status. For a busy or slow upstream service, return `unavailable`
(`503`).

This counter action needs the object grant. The read can fail, so propagate
a store error before handling a missing or nonnumeric count.

```rust
use restactd::{NativeCtx, NativeVerbSpec, Policy, VerbKind};

// A native ACTION that reads + bumps a counter property on its bound object.
let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous"));
spec.granted_data = true;                       // grant the `object` capability
let handler = std::sync::Arc::new(|ctx: &mut NativeCtx| {
    let n: u64 = ctx.get("count")?.and_then(|s| s.parse().ok()).unwrap_or(0);
    ctx.set("count", &(n + 1).to_string())?;    // buffered; commits if the invocation succeeds
    Ok(serde_json::to_vec(&serde_json::json!({ "count": n + 1 })).unwrap_or_default())
});
builder = builder.register_native_verb("ctr/{id}:bump", spec, handler);
```

[`NativeVerbSpec`](../host/src/wasm_exec/native.rs) carries everything a deployed verb would:
`kind`, `policy`, `produces`, `data_properties`, `runs_as_owner`, `limits`, `imports`, `allowed_calls`,
the capability grants (`granted_data` / `granted_compose` / `granted_event` / `granted_llm`, plus
`invoker_grant` for `invoker()`), `invoker_via` (the subjects whose `runs_as=owner` verbs may call it for somebody else, as `invokerVia` in the policy of an uploaded verb), and `shadow` (`Shadow::Deny` by default; see below). The grants are deny-by-default: a verb that
doesn't set `granted_data` provably can't reach object data, same as an uploaded verb whose world
doesn't import `object`.

The handler receives a `NativeCtx`, the trusted mirror of the sandbox's host state, reusing the
identical capability cores so native and wasm behavior match:

| `NativeCtx` method | What it does |
|---|---|
| `input()` | the request payload bytes |
| `get` / `set` / `get_at` / `set_at` | object-data capability (ACL- & scope-aware, run-as-caller); a path, property name or value holding U+0000 is `invalid-input`, and so is a `set_at` path over 1024 bytes (`get_at` returns `Ok(None)` there; `get` and `set` take no path); `get` and `get_at` return `Ok(None)` for absent or unreadable and fail `unavailable` on a store fault |
| `get_value` / `set_value` / `get_value_at` / `set_value_at` | the same, with JSON values instead of strings |
| `update_at` / `update_at_if`, `update_value_at` / `update_value_at_if` | write only to an object that exists, and compare a property first (feature `object-update`), with string or JSON values; see [Write only to an object that exists](guides/object-data.md#write-only-to-an-object-that-exists) |
| `remove(name)` / `remove_at(path, name)` | remove a property, under the same authority as `set` |
| `remove_at_if`, `remove_value_at_if` | remove a property only if a property matches (feature `object-remove-if`), with a string or JSON `expected`; see [Remove a property](guides/object-data.md#remove-a-property) |
| `delete()` / `delete_at(path)` | delete an object (feature `object-delete`), under the authority of a data-plane `DELETE`; never removes a verb under strict binding |
| `remove_bytes()` / `remove_bytes_at(path)` | remove a binary value only, authorized as `set_bytes` |
| `get_bytes(path)` | read a binary object value `(content_type, bytes)` ([binary values](#binary--media-values)); `Ok(None)` for absent or unreadable, `unavailable` on a store fault, `internal` for a dangling or corrupt blob |
| `query(prefix, order_by, descending, predicate, limit, cursor)` | the [ordered collection query](#the-query-primitive-collections), ACL-filtered as the caller |
| `compose(verb, input)` | invoke another verb under the shared attenuated budget |
| `compose_limited(verb, input, limits)` | `compose` with a [limit on this call](guides/composition.md#limit-one-call) (`CallLimits`: `fuel`, `wall_ms` or both, neither zero) |
| `publish(topic, name, data)` | emit an event (gated by `granted_event`); name 1-128 bytes, no ASCII control chars, and not `onCreate`/`onChange`/`onDelete`/`gap` (`forbidden`); data empty or one JSON object with no top-level `$` member, else `invalid-input`; the host adds a `$publisher` member naming the verb's route; topic at most 1024 bytes (`invalid-input`); data over 64 KiB stamped, or over 4 MiB published in one invocation, is `413 payload-too-large`; the topic's [publish list](http-api.md#who-may-publish-to-a-topic) must admit it |
| `publish_ephemeral(topic, name, data)` | `publish` for the [streams open on the topic](http-api.md#events-for-open-streams-only) only, never stored; same grant and checks, data at most 4096 bytes stamped |
| `subject()` / `invoker()` / `claim(name)` / `actor()` / `subject_kind()` | the run-as-caller identity, as an uploaded verb of the same owner reads it: `subject()` is the caller's pairwise identifier over the native verb's own owner, and `invoker()` the frame's originator in the same form (none when anonymous). `invoker()` fails the invocation with `forbidden` unless the spec sets `invoker_grant`, and below another owner's `runs_as=owner` verb unless `invoker_via` lists that owner. Both return `Result<Option<String>, InvocationError>`; a host with no identity key fails the invocation with `internal` even if the handler ignores the error, and once it has, the frame's later writes, publishes and composes are refused with the same error and `block_on` returns `None`. `claim` passes only operator-listed names, and `actor` reads `delegated` under a delegation. All of them read real values when the operator discloses real identities. Whatever a native verb returns reaches every verb that may compose it, so these are the values it can safely return |
| `is_anonymous` / `roles` / `scopes` / `groups` | the caller's credential, as an uploaded verb reads it |
| `real_subject()` / `real_invoker()` / `real_claim(name)` / `real_actor()` / `real_principal()` | the real identity, for server-side use only (audit, credential lookup, the embedder's own records). `real_invoker()` returns a `Result` and is refused where `invoker()` is. The value must never reach a verb an untrusted party wrote: not the native verb's output, a property such a verb may read, an event, or a composed input. `header()` is raw, so an identity-bearing header (`Authorization`, a trusted identity header) falls under the same rule |
| `set_subject(name)` / `set_subject_at(path, name)` | write the caller's real subject to a property, under the same checks as `set`/`set_at`; the way to name the caller for a `prop:` matcher without reading the subject. Like every write from a verb, it is `forbidden` on a list of names that the object's own `$policy` names. On a pairwise host it is refused `forbidden` unless the caller's credential carries the `identity:disclose` scope (never a delegated one) or the frame is on its verb owner's own chain |
| `accept` / `header` / `method` / `set_content_type` | the request context, for [representation negotiation](#representation-negotiation). In a lifecycle hook `set_content_type` has no effect: a hook's answer is not the request's answer |
| `block_on(future)` | drive an `async` future to completion (e.g. an outbound HTTP call) from the synchronous handler |
| `object_path()` | the bound object's path (for accessor verbs) |

Native verbs are defaults registered by the embedder, and an upload can never write one's own route: a
`POST /act/modules`, `PUT :verb/code`, `DELETE :verb/code`, `PUT :verb/policy`, `PUT :verb/props` or `POST :verb/rollback`
at the native's exact `(object, verb)` key is `403`, whatever the native's policy. Precedence compares the route patterns first, so
an upload at a more specific pattern (a deeper one, or one of the same depth with a literal where the native has
`{id}`) outranks the native on the paths it matches, and a native at a more specific pattern outranks an upload
at a less specific one. That more specific upload is refused `403` by default, so a built-in cannot be displaced
by whoever can deploy. To let each user replace a built-in such as `timeline:rank` on their own object, register
it with `.shadow(Shadow::Allow)`:

```rust
use restactd::Shadow;

let spec = NativeVerbSpec::new(VerbKind::Function, Policy::default_for("anonymous")).shadow(Shadow::Allow);
builder = builder.register_native_verb("timeline/{id}:rank", spec, handler);
```

With `Shadow::Allow` the more specific upload is admitted under every other deploy rule and wins where resolution
says, and removing it brings the native back. The opt-in is per native verb. At a native's own route the native is
always the definition: a record stored there before the native was registered is never resolved, listed or served,
and no verb-management write reaches it. The properties it declared keep their access rules. It answers again if the
host stops registering the native. An operator reset wipes it with the rest of the stored state and leaves the natives
registered. A definition stored at a more specific route that already wins over a `Shadow::Deny` native keeps
winning, and its owner can remove it but not replace it. List the verb names an application relies on before
registering a native verb under one of them with the default.

Who may upload a more specific route follows the usual deploy rules: under `strict` binding, the object's owner, who must also be allowed to write it.

**Publishing from a native verb.** A native verb is host code with no writer, so it matches no `code:` entry of a
[publish list](http-api.md#who-may-publish-to-a-topic). With sign-in, a native verb that anyone but the topic's owner
runs is refused under the built-in default. Give the object a list that admits the principals who run it, or set
`RESTACT_EVENT_PUBLISH_DEFAULT`.

### Custom routes

Native verbs live under `/act`. To serve URLs the protocol doesn't define (a WebFinger endpoint, an
ActivityPub actor document or inbox, an OAuth callback), register a plain HTTP route:

```rust
use restactd::{RouteContext, RouteError, RouteResponse};

builder = builder.register_route(
    "GET",
    "/.well-known/webfinger",
    std::sync::Arc::new(|rc: RouteContext| {
        let resource = rc.query.split('&')
            .find_map(|kv| kv.strip_prefix("resource="))
            .unwrap_or("");
        if resource.is_empty() {
            return Err(RouteError::new(400, "missing ?resource="));  // → RFC 9457 problem
        }
        // `rc.exec` is the narrowed RouteExecutor (read, query and invoke, run as a principal).
        let body = serde_json::json!({ "subject": resource });
        Ok(RouteResponse::ok("application/jrd+json", serde_json::to_vec(&body).unwrap_or_default()))
    }),
);
```

The handler is a synchronous `Fn(RouteContext) -> Result<RouteResponse, RouteError>` run on the
blocking pool (so it may `block_on` outbound I/O without starving the reactor); an `Err(RouteError)`
maps to an `application/problem+json` response with the status you chose and the code `route-error`, so `?` works for failures. To send a code a client can act on, name a [registered one](reference/errors.md): `RouteError::new(404, "no such account").with_code("not-found")`. Use the status that code normally has. A name that is not registered is sent as `route-error`, and so are `application-error`, `cancelled` and `request-in-flight`, which only the host can state. The server logs a warning that names the route and the replaced code. A body over the host's size limit never reaches the handler: it is answered `413` `payload-too-large`. Nor does one that breaks off or has invalid chunked framing: `400` `invalid-input`.
[`RouteContext`](../host/src/custom_routes.rs) gives it the method, path, raw query, headers (lowercased;
`rc.header("user-agent")`), body bytes, the host-verified caller (`rc.caller()`), and a
`RouteExecutor` (`rc.exec`), a narrowed
read/query/invoke handle (`object_get`/`object_put`/`object_get_blob`/`object_put_blob`/`query_objects`/
`invoke`/`resolve_kind`, each taking an explicit `&Principal`). It deliberately does not expose the
control-plane methods (`reset`/`remove`/`set_policy`/…), so a custom route can't reach them by
construction. `object_get` and `object_get_blob` answer `Ok(None)` for an absent or unreadable object, and an
`InvocationError` `unavailable` (answer `503`) when the store cannot be read. `query_objects` takes the `GET /act` listing prefix grammar: any other prefix returns
`PageTokenError::PrefixRefused` before anything is read, with the listing's text and never the prefix, and the
route maps it to its own status. `invoke`, `object_put` and `object_put_blob` can run guest code (a verb, or a lifecycle
hook), so each takes the request's in-flight slot and a global permit first. A request over its
per-principal cap gets `quota` at once (answer `429` with `Retry-After: 1`); a saturated host gets
`unavailable` after waiting up to 5 s (answer `503` with `Retry-After: 1`). The slot is billed to
the request's own caller, not to the `&Principal` the call runs as. The quotas follow the
`&Principal` the call runs as, under the data plane's rules and with no exemption for a route acting
for the host. `invoke` and a JSON `object_put` count against its `RESTACT_QUOTA_CALLS`, and a JSON
put is refused once the principal is over its fuel cap. `object_put_blob`'s stored bytes are
held against the row owner's `RESTACT_QUOTA_STORAGE_BYTES` residency cap. To charge the request's caller, pass
`rc.caller()`, the principal the host verified. A write that fires a lifecycle hook charges the
hook to the hook's owner, as on the data plane. Only the in-flight-slot `quota` is retried after a
second. A lifetime calls or fuel cap (the default when `RESTACT_QUOTA_WINDOW_SECS` is unset) and a
storage cap do not expire, so send no `Retry-After` for them; a windowed cap resets in the number of
seconds its `quota` message names, so send that. `object_put_blob` refuses a content type that is not exactly one ASCII media type with
`invalid-input`; an empty one is stored as `application/octet-stream`. A `$policy` given to `object_put` is
the policy's JSON text and follows the data plane's rules: an unknown member, a bad shape or an unknown
subject matcher is `invalid-input` and nothing is stored, and a valid one is stored in canonical form. The host authenticates the request before your handler runs: a request that
presents a bearer or identity header which fails verification gets the same `401` as `/act` and never
reaches the handler, and a request with no credential runs as anonymous. The host owns
`Authorization: Bearer` on custom routes, including on a host with no auth configured (any bearer
gets `401`), so a route cannot accept its own bearer scheme; other schemes (`Signature`, `Basic`)
reach the handler. Federation routes then verify their own HTTP signatures and choose the principal;
a public WebFinger uses `Principal::anonymous`. A `register_route` path at or under `/act` would
shadow an object, so the host refuses to start and names the path. [`RouteResponse`](../host/src/custom_routes.rs)
has `ok(content_type, body)`, `json(body)`, `status(code, msg)`, and `.with_header(name, value)`.
Custom routes are mounted only in the parent's router; a `(path, method)` pair that collides with a
built-in route panics at startup (an operator error, surfaced loudly). `GET /` and the other paths outside the API are free custom-route territory.

### Secrets from your own store

A [connector](guides/egress.md) and a [verified webhook](guides/webhooks.md) each name a secret. By default the server looks it up in its own secrets (`RESTACT_SECRETS_URL`). If your application already keeps its users' secrets, register a lookup instead. You then need no secrets backend, and no second copy of each secret.

```rust
use restactd::{HostBuilder, SecretLookup, SecretRefusal, SecretRequest, SecretUse, SecretValue};

struct Vault { /* your client */ }

impl SecretLookup for Vault {
    fn lookup(&self, request: &SecretRequest<'_>) -> Result<SecretValue, SecretRefusal> {
        // An error of your own code becomes `Failed`, and its text is dropped.
        let Some(secret) = self.find(request.name)? else { return Err(SecretRefusal::Denied) };
        // 1. May this principal use it?
        if !secret.users.iter().any(|u| Some(u) == request.principal.subject.as_ref()) {
            return Err(SecretRefusal::Denied);
        }
        // 2. Is it meant for this use?
        let bound = match request.usage {
            SecretUse::Connector { path, .. } => secret.connectors.iter().any(|c| c == path),
            SecretUse::Webhook { route, owner, .. } => secret.webhooks.iter().any(|(r, o)| r == route && o == owner),
            _ => false,
        };
        if !bound {
            return Err(SecretRefusal::NotBound);
        }
        Ok(SecretValue::from(secret.value))
    }
}

let builder = HostBuilder::new().secret_lookup(Vault { /* … */ });
```

Both decisions are yours, and the server checks neither again. Whoever writes a connector or deploys a verb chooses `request.name`, so treat it as untrusted. `request.principal` is the caller for a connector and the deployer for a webhook's deployment. For a delivery it is the verb's owner, as a subject with no roles, groups, scopes or claims.

| Your answer | A call through a connector | Deploying a webhook | A delivery (always the same `503`), as the audit log names it |
|---|---|---|---|
| `Denied`: may not use it, or it does not exist | `403` `secret-denied` | `403` `secret-denied` | `secret-denied` |
| `NotBound`: not meant for this use | `403` `secret-not-bound` | `403` `secret-not-bound` | `not-bound` |
| `NoValue`, or an empty value: permitted, but not filled in yet | `503` `secret-unresolvable` | deployed | `secret-unavailable` |
| `Failed`, any error, or a panic: could not decide | `503` `secret-unresolvable` | `503` `unavailable`, nothing deployed | `secret-unavailable` |

- The server asks at every use and keeps neither the value nor the answer, so a permission you take away is gone at the next call. If your lookup calls another service, cache there, within your own rules.
- The call is synchronous and nothing interrupts it, so set a time limit on what it waits for, well below `RESTACT_REQUEST_TIMEOUT_MS`. While it waits, a connector call holds one of the `RESTACT_EGRESS_MAX_INFLIGHT` slots (8 by default), and an `llm` call also holds its verb's run permit and its budget reservation. Eight lookups that hang make the server refuse every other connector call. A deployment holds a run permit too, but no lock.
- A delivery asks before its signature is checked, so anybody who knows a webhook's URL can cause one lookup per request. The server runs at most 32 of them at once, 16 for one owner. This is one more reason to cache in the lookup.
- The server logs one `secret-lookup:` line when your lookup fails or panics, with the secret's name and the use, and none of your text.
- The [metrics](operate/observability.md#metrics) count a refused call or delivery under the code in the table: the `reason` of `restact.webhook.deliveries`, and the outcome of `restact.egress.calls` and `restact.llm.calls`. No metric label holds the secret's name or any text of your lookup.
- To test a lookup, build its input with `SecretRequest::new` and `SecretUse::connector` or `SecretUse::webhook`.
- Never put a value in a log line or a panic message. The server drops the text of your errors, but it does not see what you print.
- A lookup and `RESTACT_SECRETS_URL` together refuse the boot, and so do two lookups.
- Discovery lists `webhook-verification` and `mediated-egress` as with the server's own secrets, but not `secrets-management`, and `/secrets` is `404`: there is nothing to manage here.
- With `RESTACT_ISOLATION=process` only the server process asks. Build the lookup in `main` as usual; a worker never calls it, so connect to your service at the first lookup and not while you build it.

## Site checks

A site check lets your application decide which results a caller can receive.
Register the rule on `HostBuilder` for a particular address. The rule still
applies if someone edits, replaces or inherits the verb that answers there.
Only your application can change the rule. The types live in `restactd::site_checks`.

In this example, a club lets members upload a function to plan a game night.
The application supplies the list of games and accepts up to five IDs from
that list. A second rule rejects results that contain a banned word.

This example also needs `serde_json = "1"` in your `Cargo.toml`.

```rust
use restactd::site_checks::{Hook, Preparation, PrepareCall, ReadRefused, Scope, SiteResult};
use restactd::HostBuilder;

/// Accept text without the banned word. A result that is not text is refused.
fn no_banned_words(result: &SiteResult<'_>) -> bool {
    result.strings().is_some_and(|texts| texts.iter().all(|text| !text.to_lowercase().contains("mafia")))
}

/// Offer the function the club's games, and accept up to five of them by ID.
fn club_evening(call: &mut PrepareCall<'_>) -> Result<Option<Preparation>, ReadRefused> {
    let games = call.read("lineup", "games", "admin")?;
    let Some(rows) = games.as_array() else { return Ok(None) };
    let ids: Vec<serde_json::Value> = rows.iter().filter_map(|game| game.get("id").cloned()).collect();
    let accept = Preparation::accept(move |answer| {
        answer.value().as_array().is_some_and(|picked| picked.len() <= 5 && picked.iter().all(|id| ids.contains(id)))
    });
    Ok(Some(accept.input(games).max_bytes(512)))
}

fn main() -> std::process::ExitCode {
    let builder = HostBuilder::new()
        .register_site_check(Scope::under("club"), "banned-words-v1", Hook::new(no_banned_words))
        .register_site_prepare("club/rules:plan", "club-evening-v1", club_evening);
    match restactd::run(builder) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => e.into(),
    }
}
```

The word check applies to all seven kinds of results under `club` listed below.
The preparation reads the games with the caller's permissions and passes them
to `club/rules:plan`. Tell callers that the server replaces whatever input
they send with this list.

### What is checked, and what you can skip

A check sees seven kinds of result: the answers of functions, the answers of actions, the answers of HTTP verbs (deployed with
`http=true`, functions and actions alike), the errors a verb raises or passes on, stored objects, the values a listing shows, and the events a stream sends. A
write refused by a declared property's `acl` or `final` ends the call, so the check sees that error even when the verb caught
it. Answers and errors are checked for a direct call, a composed call, an MCP tool call and an asynchronous operation. A stored
object, JSON or binary, is checked on a plain read (`GET`, `HEAD` or the MCP `get_object` tool) under the route `<path>:get`.
A refused read is never answered `304` or `412`.

An HTTP verb's answer is checked whatever its status, before anything the verb wrote is saved. When the check refuses it, nothing is
written, no event goes out, none of the verb's header fields are sent, and an `Idempotency-Key` or a webhook delivery can
be sent again. An accepted status of 400 or more is sent, and the verb's writes are dropped as they are without a check. When a
verb composes an HTTP verb that answers 400 or more, that answer is checked once as a response. The calling verb then gets an error, which is
checked at its own address if it passes the error on.

`GET /act` with a `filter` or a `readMask`, and the MCP `list_objects` tool with either, judge each covered object's members,
as a plain read would send them, under the route `<path>:get`. An object that is refused, that a check fails on, or that is
too large for a read is listed without values, or left out of a filtered page. A listing with neither is not judged. A binary
object is judged by its listed members, not its bytes.

An event is checked each time a stream is about to send it to a subscriber, after the subscriber's right to read the object, and
again when a reconnect replays it. The payload is judged as it is sent. An event belongs to an object, not to a verb, so only
`Scope::under` covers it. An event that a check refuses, fails on or is late for is left out of that stream. The
subscriber gets no `gap` for it, and the other events go on. The host's own `gap` events and `@host/` topics are not checked. Neither is
what a subscription passes to its target verb: the target gets the event, and what the target answers is checked at its own address.

An action that is not an HTTP verb has its answer checked once, before its writes are saved. An HTTP action's answer is
checked as an HTTP verb's answer. A lifecycle hook verb is an action, so its answer is checked under its own declared type. When
that answer is refused, the hook's held writes are dropped, the host logs a line, and the write that fired it stands. A schedule or subscription
firing that is refused records `application-error`. An asynchronous operation stores the outcome, and a replay or a poll of it
runs no check.

A check that refuses, fails or is late on an action's answer drops the writes held for the end of the action and frees its
`Idempotency-Key`. Some of what the action did before that stays:

| Consistency level | What stays, for an action that is not an HTTP verb |
|---|---|
| `conditional` | Writes to other objects and a `set-at-if`, `update-at-if` or `remove-at-if` on any object, with the lifecycle hooks they fired, and a published event |
| Every level | What a finished child action wrote and published, an outbound call, and anything a native handler changed in the host |

`Skip::Actions`, `Skip::Responses`, `Skip::Errors`, `Skip::Objects`, `Skip::Listings` and `Skip::Events` in `Hook::skip` leave
action answers, HTTP answers, errors, stored objects, listed values and events out, if you choose to. A skipped kind is
unchecked. Anyone who can deploy at, below or above the scope chooses the kind of verb, since a definition above also answers
at the addresses below it. With `Skip::Actions`, they can deploy an action and return anything.
An unchecked event can carry an object that a plain read would refuse. Metadata, discovery, verb source and your own custom
routes are outside site checks. The
same code called at an address outside the scope is not checked, and a verb outside the scope can read an object under it and
return the content. Use `Scope::under("/")` for a rule that must hold everywhere.

The host refuses to start on a scope that is not one concrete address (a pattern, a percent escape, an empty segment), a
second preparation on one route, or more than 256 registrations. Under `RESTACT_ISOLATION=process` it also refuses scope
names too long in all to hand to a worker.

The second argument of both methods is the revision, 1 to 128 visible ASCII characters. It names this version of the rule and
appears in the log. Change it whenever the rule or its settings change.

### Scopes

Write object paths without the `/act` prefix of the URL: `club` covers `/act/club`. A scope is one concrete address, not a
pattern. `Scope::route("club/rules:pick")` covers that verb at the path and at every path below it, and
`Scope::under("club")` covers everything at `club` and below. `Scope::under("/")` is the whole site. Coverage follows the address
that was called, whichever definition answers there. Where several rules cover a call, the deepest path goes first, then
`route` before `under`, then registration order, and all must accept.

The part of the address below the scope is the caller's to choose, and a function bound to `{id}` reads it through
`obj.path()`. So on a covered or prepared route a caller can still pass text to the function through a deeper address.

### What a check sees

`SiteResult` carries the raw `bytes()`, the `media_type()` the server sends, the parsed `value()` of JSON, and `strings()`, its
text: the decoded strings and member names of JSON, or any other text as written. HTML and XML character references are not
decoded. `strings()` is `None` for a body that is not UTF-8 or declares another charset, so decide what to do
with such a result. An error also has `code()` and `message()`. `caller()` is the caller who started the request, with the real
subject and claims; for a schedule, a subscription or a lifecycle hook it is the registrant. For an event it is the subscriber. For a verified webhook delivery it is
the principal whose credential came with the request, although the verb itself runs as anonymous and a preparation sees the anonymous caller.

An HTTP verb's answer also has `status()` and `headers()`: the fields the verb set, names in lower case, in the order set, with the
values that are sent. `Content-Type` is only in `media_type()`. Fields the host adds by itself are not listed. `strings()` holds
the body's text, then each header value, then the decoded name of an encoded `filename*`. An answer without a body has no
`value()`, and its `strings()` hold only what the header fields give. An action's answer without a body has no `value()` and
empty `strings()`, whatever its declared type.

An event has `name()`, such as `onChange`, and its `route()` is the object's path with no verb. Its `strings()` start with the name.

- The declared type decides what is JSON. A JavaScript or Python verb that declares no `produces` is `application/json`, so one
  that returns plain text is refused `422` at a covered address until it declares `text/plain`. A component that declares none
  is shown as `application/octet-stream` text, and its `value()` is `None`. JSON escapes in it are not decoded, and an MCP
  client gets the same text as written. An escaped word can pass a search, so refuse that media type if you search for words.
- JSON is parsed strictly, with at most 64 nesting levels, 1,048,576 values and 65,536 non-empty objects, and no repeated member
  name. An answer or stored object that does not parse is refused without running a check, and so is an empty one, except the
  answer of an action or an HTTP verb without a body, and a stored object nested past 64 levels. The 12 MiB cap applies to the answer of a function, an action or an HTTP verb, not to a stored object.
- `strings()` of JSON lists strings and member names, members in name order, not in the order written.
- A check sees the parameters of `produces` in `media_type()`, and callers see them in `Content-Type`.

### Preparations

A preparation covers only an uploaded function that is not an HTTP verb, runs as its caller and answers
`application/json` (a script that declares no type does), alone or with an unquoted `charset=utf-8`. Any other call at its
route is refused before it runs. No other parameter is allowed because callers receive the type and the predicate never
sees it.

A preparation may cover `:get`. Storage runs no predicate, so a plain read of stored data there is `422` `result-refused`,
and a listing withholds the object's values.

`PrepareCall::read` reads one member of one stored object, once, with the caller's own permissions, and only if the
subject you name owns the object. It never returns an inherited, default or shared value, or a secret, and its path has no
leading slash. A read that fails refuses the call whatever the hook does next, and the error
does not say why. Returning `None` refuses the call too.

A function given prepared input can put it in an error it does not catch, and whoever may replace the failing code then reads it
in [`restact_failure`](reference/errors.md#a-failed-verbs-runtime-message). Do not prepare data that the function's editor may
not see, and keep the caller's subject and claims out of it. A verb that calls the prepared function receives an answer picked
from the original caller's data, also when that verb runs as its owner, so its author can learn what the caller may choose.

### Hooks and time

Hooks are ordinary blocking functions, and they run on the call's own thread. Their time counts against the call: it ends at the earliest wall
of the verb and of the verbs that called it (`deadline()`), and a verdict given later is dropped. The checks of a stored read
have 2,000 ms in all, and never more than the request has left.

One listing page also has 2,000 ms of check time in all, within what the request has left, counted from its first judged
object. When it runs out, the page ends early with a `nextPageToken`, and the next object starts the next page. Only the first
judged object of a page can be withheld as late. The checks of one event have 2,000 ms in all. Nothing can interrupt a hook, so bound its work. A hook must not
call this server. Its time is charged to no quota, and it holds the call's or the read's slot while it runs.

The check of an event runs once for each open stream, so a paid check costs as many runs as there are subscribers. It holds a
blocking-read permit. Checks on events hold at most half of [those permits](configuration.md), and at most half of the anonymous share, so slow
ones leave room for listings and discovery. A stream whose events wait for a slow check falls behind and gets the usual `gap`.

`HostBuilder::site_check_time_ms` gives checks that need more time an extra 0 (the default) to 30,000 ms; a larger value
stops the host at startup. A stored read then has 2,000 ms plus the extra, and so does a listing page, once for the page. An event
gets none of it.
The checks of a call may run that long past the verb's wall limit, but never past the wall of a verb that called it or the
end of the request. The verb's own code and a preparation get no more time. What an action or
an HTTP verb wrote is saved after its answer is accepted, and that save may use the extra time too. A
[lifecycle hook](guides/lifecycle-hooks.md) that it fires gets none of it: when the wall limit of the outermost verb of the
call has passed, the hook does not run, and the host logs `[hook <object>:<hook>] not fired` with the reason. A call waiting on a check keeps its wasm
permit and its slot that much longer. A listing also holds its blocking-read permit while its checks run.

Under `RESTACT_ISOLATION=process` every hook still runs in the server process, so what it keeps in memory lasts from one
call to the next. The worker that runs the call asks the server for each verdict and waits, on the same time limits. A hook
runs there on a thread of its own: if it is still running when the worker's time is up, the call ends `504`, and the hook
keeps the call's wasm permit and slot until it returns. A hook that aborts the process or overflows its stack ends the
server. Your `main` also runs in every worker to build the same builder, with only the
[allowlisted environment](configuration.md), so it must not depend there on a setting or a connection that only the hooks
need. Open connections on a hook's first use.

A hook returns `bool`, or `Result<bool, E>` when it can fail; a preparation returns `Option<Preparation>`, or a `Result` of one.
An error or a panic is logged, and the caller gets a fixed `500`. A refusal is logged only at `debug` (add
`restact.invoke=debug` to `RESTACT_LOG`), with the rule's scope and revision. A malformed or oversized answer, or a target
that a preparation cannot cover, is not logged.

### What a client sees

| Response | When |
|---|---|
| `422` `result-refused` | A check or predicate refused, the answer was malformed or over `max_bytes`, or the call was refused before it ran |
| `500` `internal` | A hook failed, or the answer of a covered function, action or HTTP verb is over 12 MiB |
| `503` `unavailable` | The store failed during the preparation's read |
| `504` `timeout` | The call's or the read's time passed, also after an accept |
| `413` `payload-too-large` | The prepared input is over the request body limit |

Every answer to a call of a covered verb, or to a request for a covered object, has `Cache-Control: private, no-cache` unless
it is already `private` or `no-store`, skipped kinds included. So does a `GET /act` with a `filter` or a `readMask` under a
prefix that a rule reaches. Verb properties such as `:pick/meta`, a listing without either and a refusal sent before the
request is dispatched are not marked. A binary value is `private, no-cache` wherever a rule covers
`<path>:get`, also when every check there skips objects. A response carries no `Restact-Read-Set`
after a preparation replaced the input. While any rule is registered, only the host can raise `result-refused`: a verb that
raises it gets `invalid-input`. A parent verb can catch a refusal and decide for itself. A stored operation result or an
idempotent replay repeats what was accepted when the verb ran, so a tighter rule does not reach it.

On a route with a preparation, an error keeps its code only if it is `invalid-input`, `forbidden`, `not-found` or
`conflict`, or a refusal the host raised during the call. Any other, an exception the script did not catch included, becomes
`422` `invalid-input`. The message is replaced with fixed text.

### Differences from restact-js

| Point | restactd | restact-js |
|---|---|---|
| Member names in `strings()` | Name order | Order written |
| Error text on a prepared route | Every message replaced | A few fixed host texts kept |
| Leading slash in the read's path | `422` | Stripped |
| Malformed read arguments | `422` | `500` |
| Revision | Required | None |

## The enablers

A social app can use these four capabilities to build a feed, serve profile pictures and control which posts each reader sees.

### The query primitive (collections)

To build a timeline, ask the store for one page of posts under a path prefix.
You can specify an order, filter on a property and pass a cursor to fetch
the next page. A native verb uses `ctx.query(...)`. Uploaded verbs use the
`object` capability's `query` when the server advertises `verb-object-query`.
The host filters each page by access rights and caps the page size per call.
The separate `object-query` token covers just the listing options in
`GET /act?filter=/readMask=`.

This native handler asks for Alice's 20 newest posts.

```rust
// "newest 20 posts in this user's outbox", run as the caller, so ACLs apply.
let (rows, next) = ctx.query(
    "outbox/alice/",      // prefix: scope the scan to one collection
    Some("ts"),           // order_by: a property value (store ISO-8601 → lexicographic = chrono)
    true,                 // descending
    None,                 // optional (key, value) equality predicate
    20,                   // limit
    None,                 // cursor: the sealed token from a previous page's `next`
)?;
// rows: Vec<QueryObject{ path, readable (its readable props), order_value }>;
// next: Option<String>, an opaque sealed token, when more remain. A cursor this host did not
// issue for this query and caller is InvocationError { code: "invalid-input" }.
```

The prefix is empty or ends in `/`, as the `GET /act` listing prefix does. Any other prefix, or one no object path can begin with, fails the invocation with `invalid-input` before anything is read, from a native verb's `ctx.query` and from an uploaded verb's `object.query` alike. A verb without the `object` grant still gets an empty page.

ACL filtering happens above the store (`Executor::query_objects`, and `Executor::list_page` for `GET /act`): a query returns only rows
the caller may both read and list, and `GET /act` lists what the caller may list, with an object it may not read as a path
alone. Both use keyset pagination: a row the caller may not see is left out, and the cursor says whether to go on. On the PostgreSQL backend this is a real SQL query with a
`(order, path)` keyset, not a scan, except for an ordering by a property whose read access depends on the object, which every store places row by row. Uploaded verbs can call `object.query` directly, or compose a
native query verb you expose (e.g. `feed:candidates`) when the platform should control exactly what is
queryable. The same primitive backs `GET /act` object listing
(`order_by`-by-path, `filter=`, `pageToken`).

> [!TIP]
> Paginate via the cursor and don't infer "done" from a short page. To bound per-request
> work (a low-privilege query over a large store would otherwise scan everything), `query()` caps the
> candidates it examines per call, and ends a page whose rows reach 64 MiB, or, in an uploaded verb's
> `object.query`, a share of the memory the verb has for data: at the default memory limit 6 MiB in JavaScript,
> 2 MiB in Python and 8 MiB in a compiled verb. At either it returns a short page, possibly an empty one, plus a continuation
> cursor. So a `next` of `Some(cursor)` means "call again from here," even when fewer than `limit`
> rows came back; only `next == None` means the collection is exhausted. The exception is an
> ordering by a property whose read access depends on the object (an `owner` or `prop:` ACL): placing
> the first row needs every row, so past 10,000 rows under the prefix the call fails `501`
> `unsupported-feature` instead. Narrow the prefix, for example `tasks/<owner>/`.
>
> `GET /act` and the `/mcp` `list_objects` tool stop at the request's deadline with `504` `timeout`.
> A native verb's `ctx.query` has no such deadline.

### Binary / media values

An object can hold a binary value beside its properties (an avatar, a header image, post media), stored as a
content-addressed blob with a tiny `$blob` reference in the attribute map, not base64 in JSON
(features `binary-values` + `object-binary`):

- Data plane: `PUT /act/users/alice/avatar` with `Content-Type: image/png` stores the bytes; a
  `GET` serves them back with that content type + an opaque `ETag` (not the content hash). The object's representation
  is the bytes. Internally the dedup'd blob store holds them and the object keeps a tiny
  `$blob` reference, so the per-object size cap bounds the reference, not the media.
- A binary write fires the same hooks and events as a JSON write: `onCreate` for a new object, `onChange` otherwise, with the payload unchanged. This holds for the data plane and for `object_put_blob`.
- Verbs: a native verb reads bytes with `ctx.get_bytes(path)`; an uploaded wasm verb with the
  additive `object.get-bytes` / `get-bytes-at` methods (SDK: `object::get_bytes()`).
- A store fault while reading a binary value answers `503`, and a `$blob` reference whose bytes are
  missing or don't match their hash answers `500`. A verb's read fails the same way instead of
  returning no value.

Because a verb's output is already binary, the canonical pattern is a read-time transform: an
`avatar:get` accessor that reads the stored image, transforms it by caller/time/locale, and returns
the new bytes, with no second stored copy and no write capability needed. (An uploaded wasm verb can also persist binary with `set-bytes` / `set-bytes-at`, see
[Acting on object data](authoring-verbs.md#acting-on-object-data); a native verb has no binary write,
and a custom route stores one with `rc.exec.object_put_blob`. Streaming is not available.)

### Representation negotiation

A native verb, including an accessor, can read `Accept` to decide how to return a profile. A browser might want HTML while a federated server needs an ActivityStreams document.

```rust
let handler = std::sync::Arc::new(|ctx: &mut NativeCtx| {
    if ctx.accept().unwrap_or("").contains("application/activity+json") {
        ctx.set_content_type("application/activity+json");
        // ...return the ActivityStreams actor document...
    } else {
        ctx.set_content_type("text/html");
        // ...return an HTML profile page...
    }
    Ok(/* bytes */ Vec::new())
});
```

This is the general seam (`text/html`, `application/json`, `application/activity+json`, JSON:API's
`application/vnd.api+json`, …), not an ActivityPub one-off. The mechanism is in the host; each
representation's *document shape* is yours. A type the host cannot send as written (a non-ASCII
parameter, say) is served as `application/octet-stream` and as an attachment, since nothing vouches
for what the verb meant.

When a function reads `Accept`, its `200` and `304` carry `Vary: Authorization, Accept` and its weak `ETag`
covers the content type as well as the bytes, so a cache keeps the representations apart. Under
`RESTACT_ISOLATION=process` a native verb is not given `Accept`.

### Run as the caller

Every capability, native or uploaded (`query`, `get`, `set`, `compose`), is evaluated against the
caller's principal. A native
`feed:candidates` invoked by Alice reads only what Alice could read; the same verb invoked by Bob sees
Bob's view. This is *why* you can safely let users upload feed/search/view logic that composes your
primitives: their code inherits their authority and can never exceed it. (A platform verb that must
act with its owner's authority instead (for example a moderation hook) opts in with `runs_as_owner`,
setuid-style.)

## Worked example: a social platform users can reshape

Suppose you're building an ActivityPub server that works with Mastodon.
Alice wants posts with images near the top of her timeline. Another reader
wants a custom search or a different view of their profile.

Keep HTTP signatures, delivery, inbox processing and key management in trusted
Rust code. Readers can upload their own ranking, search and display verbs.
Those verbs run as the reader and call the native functions you register.
This sketch shows the registrations. You supply the handlers and policies.

```rust
fn main() -> std::process::ExitCode {
    let b = HostBuilder::new()
        // ── platform primitives (native, composable, run-as-caller) ──────────────
        // Candidate posts for a timeline: an indexed query over the people the caller
        // follows. Privileged + expensive; users compose it but can't bypass it.
        .register_native_verb("feed:candidates", feed_spec(), Arc::new(feed_candidates))
        // A read-time avatar transform (binary in, binary out).
        .register_native_verb("users/{id}/avatar:get", avatar_spec(), Arc::new(avatar_get))
        // ── federation surfaces (custom routes, the engine owns crypto/egress) ────
        .register_route("GET",  "/.well-known/webfinger", Arc::new(webfinger))
        .register_route("GET",  "/users/{id}",            Arc::new(actor_document)) // Accept-negotiated
        .register_route("POST", "/users/{id}/inbox",      Arc::new(inbox));         // verifies HTTP sigs
    match restactd::run(b) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => e.into(),
    }
}
```

Alice uploads this JavaScript verb to rank the posts your native query returns.
It moves posts with media up the list and links without other content down,
then returns the first 40 results.

```javascript
// timeline:rank, deployed by the user at users/alice/timeline:rank.
// It calls the native feed:candidates (run as the user, so it sees only their network),
// then orders by the user's own rule: boost posts with media, demote link-only posts.
function invoke(input) {
  const posts = JSON.parse(compose("feed:candidates", "") || "[]");
  return posts
    .map(p => ({ ...p, score: (p.hasMedia ? 2 : 1) - (p.linkOnly ? 0.5 : 0) }))
    .sort((a, b) => b.score - a.score)
    .slice(0, 40);
}
```

The same shape gives you user-defined search (`search:run` composing a native `posts:query`),
custom views (an accessor verb that reshapes the user's own object data), and reactions (an
action that writes a `shared`-scoped count). Every one of them is fuel-bounded and runs with the user's
authority, so every read is checked against what the user may read.

Where each enabler lands: `feed:candidates`/`posts:query` need the [query primitive](#the-query-primitive-collections);
avatars/media need [binary values](#binary--media-values); the actor document negotiates
`application/activity+json` vs HTML via [negotiation](#representation-negotiation); per-user scoping is
[run-as-caller](#run-as-the-caller); the federation engine reaches the network from
native handlers via `block_on`. An untrusted verb's one outbound path is the `llm` capability; the mediated outbound call
(see [Configuration → Mediated egress](configuration.md#mediated-egress)) is available only to embedder
routes, through `RouteContext::mediated_call`; a native verb makes its own outbound calls with its own
client through `block_on`. In this architecture the federation engine's egress stays trusted native
code.

## Operating an embedded host

An embedded host is configured and secured exactly like the stock one. It is the stock host plus
your registrations. So everything in [Configuration](configuration.md) applies unchanged: durable
storage (`RESTACT_DATA_DIR`) or the active-active PostgreSQL backend (`RESTACT_DATABASE_URL`),
authentication (`RESTACT_JWT_SECRET` / OIDC / trusted headers), per-request process isolation
(`RESTACT_ISOLATION=process`; remember the deterministic-builder rule above), quotas, CORS, and the
binary-blob cap (`RESTACT_MAX_BLOB_BYTES`). Run `RESTACT_DEMO_NATIVE=1` against the stock binary to
see a live native verb (`sys:objects`), a native query verb (`sys:query`), and a demo custom route
(`/.well-known/demo-webfinger`) before writing your own. These are the same registrations
[`scripts/native-test.sh`](../scripts/native-test.sh) exercises on both backends.

## See also

- [Authoring Verbs](authoring-verbs.md): the other side, writing the uploaded verbs your users deploy.
- [HTTP API](http-api.md): the wire surface your native verbs and routes sit beside.
- [Call a host from a browser app](guides/browser-apps.md): CORS, tokens and showing a verb's HTML in a sandboxed frame.
- [Architecture](architecture.md): where native verbs, the embedding seam, the query primitive, and blobs live in the code.
