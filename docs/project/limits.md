# Limits, and when not to use restactd

restactd suits a particular job: letting clients add small sandboxed programs to a server that also holds the data those programs act on. This page lists where it stops being the right tool.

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

With `RESTACT_ISOLATION=process`, each verb invocation runs in its own worker process, so one invocation cannot read another's memory or the host's. The worker is the same binary and opens the same store, and it applies the same limits and the same capability checks.

It costs a process spawn and an engine start for every invocation, because there is no worker pool, and it needs a durable store: set `RESTACT_DATA_DIR` or `RESTACT_DATABASE_URL`, or the host refuses to start. It does not replace the sandbox.

It also leaves things exposed. The worker opens the same store with the same credentials, runs as the same operating-system user and has no syscall filtering. A Wasmtime escape inside a worker is cut off from other invocations' memory, but not from the store, the database credentials or anything else that user can read.

What the worker does not inherit is the operator's environment. It starts empty and receives only: the store (on a filesystem store the data directory; on PostgreSQL the connection URL and the `PG*` and `RESTACT_PG_*` settings), the log and TLS-root settings, the engine switches and limits it reads itself, the demo-native flag, and the values the host resolves for it (quotas, WASI caps, delegation, the connector prefix, the secrets mount pattern and, when the debugging opt-out below is on, that opt-out). A cloud credential, the signing secret, OIDC, secrets-backend and egress settings, and any other variable the allowlist does not name are not in it. An escape therefore finds the credentials the worker needs to open its store, and none of the rest.

On Linux the serving process and every worker mark themselves non-dumpable (`RESTACT_PARENT_DUMPABLE` turns that off, for debugging). A same-user worker then cannot read the parent's `/proc/<pid>/environ` or memory, such as the HS256 key, and cannot open a sibling worker's `/proc/<pid>/fd/0` or `fd/1` to read another caller's request or forge its reply. A short window between a worker's start and the point where it reads any input remains, in which a sibling could open its descriptors. Nothing else is closed: a worker can still read every file the server's user can, including 0600 key files and the data directory, and on PostgreSQL it inherits `RESTACT_DATABASE_URL`. Closing those needs the worker to run as a different user, or under a filesystem and syscall filter.

Use it when untrusted tenants share the host, and skip it when the verbs come from people you trust and latency matters more.

## Default ceilings

An uploaded verb gets 200,000,000 fuel units, 2 seconds of wall clock and 32 MiB of memory unless it asks for more, and the operator's ceilings cap what it can ask for. A large JavaScript or Python source can use up the default fuel just loading, so it needs a higher `?fuel=`. A binary value is limited to 8 MiB by default. See [Capabilities and budgets](../concepts/capabilities-and-budgets.md#metering) and [Storage and scaling](../operate/storage.md#limits-that-bound-storage-and-load).

## Outbound calls

A verb has no network access. The one outbound path an uploaded verb has is the `llm` interface, which the host sends through a connector, to a destination on the operator's egress allowlist. Calls with stored credentials to other services are available to Rust code that embeds restactd. See [Outbound calls and secrets](../guides/egress.md).

## Telemetry

restactd sends no telemetry. The server makes outbound connections only to places the operator configures: an OIDC issuer's key set, an OpenBao secrets server, an OTLP collector, a PostgreSQL database, an `llm` connector's endpoint and the egress allowlist. If none is configured, it makes none. The optional built-in website, off by default, loads its fonts from Google Fonts in the visitor's browser.
