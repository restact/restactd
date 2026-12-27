# restactd

**restactd** is the main reference implementation of [REST:ACT](https://github.com/restact/restact).
Run it as a standalone Rust server or [embed it in a Rust application](https://github.com/restact/restactd/blob/main/docs/building-applications.md)
to add native verbs and custom HTTP routes.

People and their agents can attach small programs called **verbs** to objects
while the server runs. A book club can add a filter to its library and give
everyone with access a link to the titles that fit a page limit.

| Request | What it does |
|---|---|
| `GET /act/library` | Reads the library’s data. |
| `GET /act/library:shortlist?input=300` | Calls a function that returns titles with 300 pages or fewer. |
| `POST /act/library:pick` | Calls an action that records the club’s choice. |

The [quickstart](https://github.com/restact/restactd/blob/main/docs/start/quickstart.md)
creates the library, uploads both verbs and changes the filter at the same URL.

## Run

If you plan to try the book club example, follow the JavaScript runner
instructions below before starting the server. From the root of a
[repository checkout](https://github.com/restact/restactd),
use the pinned Rust toolchain to start the server.

```sh
cargo run -p restactd
```

If you installed a binary, start it with `restactd` instead. Leave the server
running. In a second terminal, check its health and list the languages and
features it offers.

```sh
curl -fsS http://127.0.0.1:8080/healthz
curl -fsS http://127.0.0.1:8080/.well-known/restact
```

By default the server listens on loopback, keeps data in memory and treats
everyone as the same anonymous caller. Anyone who can reach a fresh server
can change the code and data. Keep this setup local. Stopping the server
clears the in-memory store.

## Choose a language

The host runs uploaded WebAssembly components in Wasmtime. JavaScript
and Python source run inside separate interpreter components. The book
club example needs the JavaScript runner.

- **GitHub release archives** for the server include both runners. Keep
  `share/restactd/runners/` alongside the archive’s `bin/` directory.
- **From a checkout**, follow the [build instructions](https://github.com/restact/restactd/blob/main/docs/start/install.md#build-from-source).
  Build the runners you want with `make build-js-runner` or `make build-py-runner`
  and start the host from the repository root.
- **Cargo installs** provide the server binary alone. To enable scripting,
  point `RESTACT_JS_RUNNER_WASM` or `RESTACT_PY_RUNNER_WASM` at a trusted
  runner from the [matching release](https://github.com/restact/restactd/releases)
  or your own build.

Check `service.acceptedSourceLanguages` in the discovery response before
uploading a verb. See the [HTTP API](https://github.com/restact/restactd/blob/main/docs/http-api.md)
for deployment, invocation and object data.

## Configure a shared host

restactd assumes uploads may be malicious. The sandbox restricts what a
verb can reach and limits compute, time and memory. By default a verb uses
its caller’s permissions. A function cannot write. An action can change
data within its permissions.

| Task | Settings |
|---|---|
| Authenticate users | Configure [OpenID Connect, an HS256 secret or a trusted proxy](https://github.com/restact/restactd/blob/main/docs/guides/authentication.md). A trusted identity header is unsigned. Only the proxy may reach the host, and it must strip all client-supplied identity headers the host trusts. |
| Keep data across restarts | Set `RESTACT_DATA_DIR` for one server per directory. For several servers, enable the `postgres` Cargo feature and set `RESTACT_DATABASE_URL` to a shared PostgreSQL database. |
| Isolate untrusted tenants | `RESTACT_ISOLATION=process` starts a separate worker per invocation. It needs a durable store and, by default, Linux with Landlock and seccomp support. Workers still have access to the store and its credentials. |
| Limit resource use | `RESTACT_QUOTA_FUEL`, `RESTACT_QUOTA_CALLS` and `RESTACT_QUOTA_WINDOW_SECS` set per-tenant limits over a window. |
| Load initial data | Set `RESTACT_SEED_DIRS` to directories containing [seed manifests](https://github.com/restact/restactd/blob/main/docs/seeding.md). By default the server seeds nothing. |

restactd is pre-1.0 and hasn’t had an independent security audit. Review the
[security model](https://github.com/restact/restactd/blob/main/docs/architecture/security-model.md),
[known limits](https://github.com/restact/restactd/blob/main/docs/project/limits.md),
[production checklist](https://github.com/restact/restactd/blob/main/docs/operate/production.md)
and [configuration reference](https://github.com/restact/restactd/blob/main/docs/configuration.md)
before accepting other people’s uploads.

## Source map (`src/`)

| Module | Responsibility |
|---|---|
| `main.rs`, `cli.rs`, `lib.rs` | Command line, `HostBuilder` and the `run` and `run_default` entry points. |
| `boot.rs`, `bootstrap.rs`, `seed.rs` | Configuration checks, storage setup, runner registration and initial content. |
| `server/`, `edge_auth.rs`, `auth.rs`, `oidc.rs` | HTTP routing, request limits and caller authentication. |
| `discovery.rs`, `management.rs`, `invoke.rs`, `data_plane.rs` | Discovery, verb deployment and calls, and object reads and writes. |
| `registry.rs`, `policy.rs`, `quota.rs` | Route resolution, access checks and per-tenant quotas. |
| `executors.rs`, `wasm_exec.rs`, `wasm_exec/` | The executor interface, Wasmtime sandbox, capabilities and composition. |
| `process_exec.rs`, `worker.rs`, `confine.rs` | Worker processes and operating system restrictions. |
| `store.rs`, `pg/` | Storage interface and the memory, filesystem and PostgreSQL implementations. |

Explore the [architecture](https://github.com/restact/restactd/blob/main/docs/architecture.md),
[design decisions](https://github.com/restact/restactd/tree/main/spec/decisions),
[conformance suite](https://github.com/restact/restactd/tree/main/conformance)
and [development workflow](https://github.com/restact/restactd/blob/main/docs/development.md).
