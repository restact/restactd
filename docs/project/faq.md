# FAQ

## What is a verb?

A small program you can attach to an object and call over HTTP. In the
[book club example](../start/quickstart.md), `GET /act/library:shortlist?input=300`
runs a **function** that finds short books. `POST /act/library:pick` runs an
**action** that records the club’s choice. Only the action can change the data.
See [the model in one page](../concepts/overview.md).

## Can anyone change my site?

You decide who can add, edit and run verbs. **The local quickstart is open.**
With authentication off, every request uses the same anonymous identity.
Anyone who can reach that server can replace the example’s code and data.

With [authentication](../guides/authentication.md) on and the default
[strict binding](../concepts/verbs-and-objects.md#binding-modes), you need
to own the object and have write access to attach a verb to it. New verbs
start out private. By default anyone can read an object’s undeclared
properties, but only its owner can write them. Set an
[object policy](../concepts/identity-and-authority.md#policies-and-matchers)
to protect private data.

## If I share a verb, do I share my permissions?

By default, the server uses the permissions of the person calling the verb.
In [one verb, two callers](../guides/caller-walkthrough.md), a librarian sees
four books and a visitor sees two. Both call the same function.

Check the verb’s descriptor for `"runsAs": "owner"`. That setting lets a
caller trigger work with the owner’s authority. Review
[when to use it](../concepts/identity-and-authority.md#running-as-the-owner)
before sharing such a verb.

## How do AI agents use it?

An agent can use HTTP directly or [call a verb over MCP](../guides/agent-walkthrough.md).
The optional `/mcp` endpoint can list and invoke verbs and read objects.
The `restact mcp` bridge also has tools to deploy verbs and edit data.
[Choose a connection](../guides/ai-agents.md#choose-a-connection) and
[give the agent limited credentials](../guides/ai-agents.md#keep-your-own-token-away-from-the-agent).

## Should I use restactd or restact-js?

Use **restactd** for a standalone Rust server, especially if you need to
evaluate process isolation for untrusted uploads, tenant quotas or several
nodes sharing PostgreSQL. For a quick JavaScript project or to embed the
protocol in an existing TypeScript app, see
[restact-js](https://github.com/restact/restact-js). Check its
[runtime support](https://github.com/restact/restact-js#runtimes) before
accepting uploads.

## Which languages can I write verbs in?

Upload [JavaScript](../guides/javascript.md) or [Python](../guides/python.md)
source if the server has the corresponding runner. The Python runner supports
[a subset of the language](../concepts/language-tiers.md#python). For a compiled
verb, use the [Rust SDK](../guides/rust.md) or a toolchain that can produce a
WebAssembly component matching the [WIT interfaces](../reference/wit.md).
Check `service.acceptedSourceLanguages` in [discovery](../concepts/discovery.md)
if an upload gets `415`.

## How is this different from serverless functions?

Ask who can deploy code and whose permissions it uses. In restactd a client
with [permission to deploy on an object](../concepts/identity-and-authority.md#who-may-define-a-verb)
can [publish a verb](../http-api.md#deploy-a-verb) through the same HTTP API it uses
to call it. The host runs the code in a sandbox and checks access to each object
as the verb runs. The
[protocol comparison](https://github.com/restact/restact#compared-with-other-approaches)
covers serverless platforms, WebAssembly runtimes, GraphQL and other approaches.

## Can I embed it in my own Rust application?

Yes. [Embed restactd as a library](../building-applications.md) to register
your own routes and native verbs. Those native verbs are trusted Rust code
and run outside the sandbox for uploads.

## How is untrusted code contained?

restactd treats every upload as potentially malicious. Wasmtime confines
uploaded code to a WebAssembly sandbox. The server checks which operations
a verb can use and limits compute, time and memory. Operators can also use
[a separate worker process](../operate/storage.md#pick-an-executor) for each
invocation. A worker still needs access to the store and its credentials.
See the [security model](../architecture/security-model.md) and
[limits of process isolation](limits.md#what-process-isolation-buys).

## Can a verb make network calls?

Uploaded code can’t open sockets or make arbitrary HTTP requests. With the
`llm` capability an action can ask the host for a text completion through a
configured connector. The host holds the credential. An application embedding
restactd can also make [outbound HTTP calls](../guides/egress.md) from its
own trusted Rust code.

## What does a call cost?

Each call uses part of the caller’s [compute budget](../concepts/capabilities-and-budgets.md#metering).
When verbs call each other, they share fuel and a deadline. Each verb has
its own memory limit. An operator can also set per-tenant quotas. If a call
fails, look up [`429`, `504` or `507`](../reference/errors.md#resource-limits)
and check [logs and metrics](../operate/observability.md).

## Where does it store data?

By default the standalone binary keeps objects and verbs in memory. They
disappear when the server stops. Set `RESTACT_DATA_DIR` for a durable store
on one node. For PostgreSQL, use a build with PostgreSQL support such as
[`restactd-full`](../start/install.md) and set `RESTACT_DATABASE_URL`. The
standard release binary refuses to start if that variable is set.
See [storage and backups](../operate/storage.md).

## Does it scale horizontally?

Yes. Use a build with PostgreSQL support and put several nodes behind a load
balancer. They share a database and need matching authentication settings.
[Cluster configuration](../operate/storage.md#postgresql-active-active)
explains which quotas apply across nodes and which apply to each process.

## Is restactd production ready?

Not yet. It’s [pre-1.0](status.md), its [interfaces can change](stability.md)
and it hasn’t had an independent security audit. Review the [known limits](limits.md)
and [production checklist](../operate/production.md) before deciding what
traffic and uploads to accept.

## Can I run a different server that speaks REST:ACT?

Yes. restactd is the main reference implementation. The
[protocol drafts](https://github.com/restact/restact) live separately.
Check [discovery](../concepts/discovery.md) before relying on optional features.

## How do I know a server behaves correctly?

Run the [conformance suite](../reference/conformance.md) to check the core
protocol and the optional features the server advertises.

## How do I report a bug or contribute?

See [Contributing](contributing.md). [Report vulnerabilities privately](../../SECURITY.md).
