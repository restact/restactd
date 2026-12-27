# Limits, and when not to use restactd

restactd lets clients add small programs to a server that holds their data. Before choosing it for a shared application, consider what the programs need to do and which parts of the server you have to trust.

## What it is not

restactd is not a general function-as-a-service platform, a container runtime or a database. A verb is a WebAssembly component, or JavaScript or Python source that a shared runner interprets. It cannot start a process, open a socket or read a file. If you need a long-running service, arbitrary native code or a query planner, use something else and call it from your own code. See [Introduction](../start/introduction.md).

## One node or several

The memory and filesystem stores belong to a single host process; two nodes must not share a data directory. To run several nodes behind a load balancer, use PostgreSQL. Even then the egress quotas are counted in each process, so with N nodes the effective cap is N times the configured value. Fuel, call, object-count and storage quotas are shared through the database; during a rolling upgrade the storage tally can drift until it is recounted (see [Storage](../operate/storage.md#recount-the-owner-tally)).

Two other things to plan for with several nodes: every node needs the same authentication settings, and you back up PostgreSQL with the database's own tools, because the checkpoint endpoint and `restactd checkpoint` are refused on PostgreSQL. The memory store writes a checkpoint dump, but only a filesystem checkpoint can be restored.

The details are in [Storage and scaling](../operate/storage.md).

## What the sandbox does not cover

The sandbox confines an uploaded verb. It does not protect against a defect in what the sandbox relies on:

- The host itself, including its HTTP layer, policy engine and executor.
- Wasmtime, the WebAssembly runtime.
- The two runner components, QuickJS and monty. Every script verb shares one of them, so a defect there reaches all script verbs.
- Native verbs that an embedding program registers. They run as trusted host code.

No third party has audited restactd. The [security model](../architecture/security-model.md) describes the intended guarantees; treat them as claims that still need outside review.

The operator still has to set up authentication, TLS in front of the server, the list of allowed host names, quotas and a durable store. With no authentication configured the server is open by design and meant for loopback. The [Production checklist](../operate/production.md) covers each of these.

## What process isolation buys

With `RESTACT_ISOLATION=process`, each verb invocation runs in its own worker process, so one invocation cannot read another's memory or the host's. The worker is the same binary and opens the same store, and it applies the same limits and the same capability checks. On Linux that stays true when an upgrade replaces the file on disk while the host runs, and `ps` shows a worker as `exe`. On macOS a worker started after that runs the new file, so stop the host before you replace it.

It costs a process spawn and an engine start for every invocation, because there is no worker pool, and it needs a durable store: set `RESTACT_DATA_DIR` or `RESTACT_DATABASE_URL`, or the host refuses to start. It does not replace the sandbox.

It also leaves things exposed. The worker opens the same store with the same credentials and runs as the same operating-system user. A Wasmtime escape inside a worker is cut off from other invocations' memory and, on Linux, from most of what that user can read (below), but not from the store or the database credentials.

What the worker does not inherit is the operator's environment. It starts empty and receives only: the store (on a filesystem store the data directory; on PostgreSQL the connection URL and the `PG*` and `RESTACT_PG_*` settings), the log settings, the engine switches and limits it reads itself, the demo-native flag, and the values the host resolves for it (quotas, WASI caps, delegation, the connector prefix, the secrets mount pattern and, when the debugging opt-out below is on, that opt-out). A cloud credential, the signing secret, OIDC, secrets-backend and egress settings, and any other variable the allowlist does not name are not in it. An escape therefore finds the credentials the worker needs to open its store, and none of the rest.

On Linux the serving process and every worker mark themselves non-dumpable (`RESTACT_PARENT_DUMPABLE` turns that off, for debugging). A same-user worker then cannot read the parent's `/proc/<pid>/environ` or memory, such as the HS256 key, and cannot open a sibling worker's `/proc/<pid>/fd/0` or `fd/1` to read another caller's request or forge its reply. A short window between a worker's start and the point where it reads any input remains, in which a sibling could open its descriptors.

The sandbox does not revoke an open descriptor, so at startup the server marks every descriptor from 3 up close-on-exec, including any it was started with. A worker holds only standard input, output and error. The server refuses to start if it cannot mark them.

Each worker also confines itself before it reads its request. A Landlock domain limits it to the store directory (`<data-dir>/store`), the system library paths (read only), the loader's library cache, its own `/proc/self` (read only), `/dev/urandom` and, on PostgreSQL, the files the connection names (its unix socket, TLS files and password file) and its port. It can read or write neither the compile cache nor this binary, unless the binary is installed under a system library directory. No rule carries execute, so no program file can be run by path. A seccomp filter refuses `execve`, `execveat`, `ptrace` and every new process, so an escaped worker cannot run a second program, not even one it holds in memory; it can still run its own native code inside the worker, with no more reach than the worker has. It cannot read the server user's other files, such as 0600 key files, the secrets files, the host identity key at the data-directory root or an ssh key, and it cannot see other processes' `cmdline`, `status`, `environ`, `maps`, `mem` or `fd`. The same filter refuses the rest of the network: a filesystem worker opens no socket, and a PostgreSQL worker opens only unix, TCP and UDP sockets, with Landlock limiting its TCP to the database port. MPTCP, SCTP, raw sockets and `io_uring` are refused for every worker. Boot refuses when a secret file, or the compile cache directory, lies under a path a worker may read, or the cache directory holds one (the store, a TLS or password file); the check is skipped when confinement is `off`.

A worker holds no compile-cache key and compiles nothing. It asks the server for each component over its standard streams and receives the compiled entry re-sealed under a key made at boot, which seals nothing on disk. An escaped worker therefore cannot plant an entry the server or another worker would load. What it can do is ask the server to compile bytes it has written to the store, which is a deploy of those bytes into the cache and no more than the store write it already has.

`RESTACT_WORKER_CONFINEMENT` defaults to `required`, so a host that cannot apply all of this refuses to start: macOS, and a kernel or container without Landlock. `best-effort` runs the workers unconfined with a warning, and `off` skips confinement. Some reach remains even when it is on:

- The store and the database credentials, which the worker needs.
- With `best-effort` on a kernel without Landlock, or with `off`, the worker has no filesystem rules and runs as the server's user, so it can read the compile-cache key file (mode 0600, same user) and write the cache. Confinement is what keeps them out of reach; a separate user would close it.
- The `/proc/net` socket tables, which stay readable through the worker's own `/proc/self`.
- On PostgreSQL, UDP to any address, the database port on any address, and all TCP on a kernel below Landlock ABI 4 (Linux 6.7).
- Pathname unix sockets on a kernel below ABI 9 (7.1), and signals and abstract unix sockets below ABI 6 (6.12).
- On a non-Linux host, where `required` refuses to start and a worker does not die with the server.

The server's own compile child applies a Landlock domain too, with no seccomp filter, so MPTCP, UDP and SCTP stay open there. Closing the remaining reach needs the worker to run as a different user, or the store behind a broker the worker cannot bypass.

Use it when untrusted tenants share the host, and skip it when the verbs come from people you trust and latency matters more.

## Default ceilings

An uploaded verb gets 200,000,000 fuel units, 2 seconds of wall clock and 32 MiB of memory unless it asks for more, and the operator's ceilings cap what it can ask for. A large JavaScript or Python source can use up the default fuel just loading, so it needs a higher `?fuel=`. A binary value is limited to 8 MiB by default. See [Capabilities and budgets](../concepts/capabilities-and-budgets.md#metering) and [Storage and scaling](../operate/storage.md#limits-that-bound-storage-and-load).

## Outbound calls

A verb has no network access. The one outbound path an uploaded verb has is the `llm` interface, which the host sends through a connector, to a destination on the operator's egress allowlist. Calls with stored credentials to other services are available to Rust code that embeds restactd. See [Outbound calls and secrets](../guides/egress.md).

## Telemetry

restactd sends no telemetry by default. Operators can configure an OTLP collector for metrics and traces. Other outbound connections depend on operator settings for OIDC signing keys, OpenBao secrets, PostgreSQL, an `llm` connector or destinations on the egress allowlist. Without any of these settings, the server makes no outbound connections.