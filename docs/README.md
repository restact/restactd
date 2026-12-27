# REST:ACT documentation

REST:ACT is an open HTTP protocol for attaching small programs called **verbs**
to web resources. [restactd](../README.md) is its main reference implementation,
a Rust server that runs those programs and stores the data they work on.

Read [the introduction](start/introduction.md) to see how a verb works, or go
straight to [writing a verb](#write-a-verb), [running a server](#run-a-server)
or the [reference](#reference).

## Try it locally

- [Install restactd](start/install.md) and [build a shortlist](start/quickstart.md).
  Give a book club a link that answers “Which books have 300 pages or fewer?”
- If you’ve tried the [README example](../README.md#quick-start), keep that server
  running and [save the club’s pick](start/quickstart.md#save-the-clubs-pick).
  Change the filter to skip the book the club just chose.
- To try permissions, [call one verb as two people](guides/caller-walkthrough.md).
  This starts a separate library with one object per book so you can make
  some books visible only to staff.

If a request fails, [check the status code](reference/errors.md). To see why the
same URL can give different answers, read [the model in one page](concepts/overview.md).

## Write a verb

Coming from Express, FastAPI or Workers? [Compare a verb with a request handler](start/coming-from-frameworks.md)
to see how it receives input, returns a response and accesses data.

Choose [JavaScript](guides/javascript.md), [Python](guides/python.md) or
[Rust](guides/rust.md). [Compare language support](concepts/language-tiers.md)
and use the [authoring reference](authoring-verbs.md) for the interfaces a verb can call.

| I want to… | Start here |
|---|---|
| Use one verb on many objects | [Object paths and route patterns](concepts/verbs-and-objects.md) |
| Read and change data | [Store and query objects](guides/object-data.md) and [handle concurrent edits](guides/object-data.md#conditional-requests) |
| Call one verb from another | [Composition](guides/composition.md) and [shared budgets](concepts/capabilities-and-budgets.md#one-budget-under-composition) |
| React to a change or run on a timer | [Lifecycle hooks](guides/lifecycle-hooks.md) and [schedules and subscriptions](guides/schedules.md) |
| Connect an external service | [Receive signed webhooks](guides/webhooks.md) and [manage outbound calls and secrets](guides/egress.md) |

## Build an application

- [Build a shared bookmark collection](start/tutorial.md) with search, click counts and two users.
- [Call a host from a browser app](guides/browser-apps.md), send a token and display HTML from a verb.
- [Add authentication](guides/authentication.md) and decide [who can run a verb and whose permissions it uses](concepts/identity-and-authority.md).
- [Decide who may read and change what](concepts/access-control.md), with recipes for sharing with a person or a group and for blocking a sender.
- [Let an agent find and call a verb over MCP](guides/agent-walkthrough.md) or [choose how to connect it](guides/ai-agents.md).
- [Embed restactd in a Rust app](building-applications.md) to add your own routes and native verbs. For a quick JavaScript project or an existing TypeScript app, see [restact-js](https://github.com/restact/restact-js).

## Run a server

The local example is open to anyone who can reach it. Review [security](#security)
before accepting uploads from others.

| I want to… | Start here |
|---|---|
| Deploy a container with initial data | [Docker](operate/docker.md) and [seed content at startup](seeding.md) |
| Keep data across restarts or run several nodes | [Choose a store](operate/storage.md#pick-a-store), [share PostgreSQL](operate/storage.md#postgresql-active-active) and [plan backups](operate/storage.md#backup-and-restore) |
| Host uploads from multiple tenants | [Choose an isolation mode](operate/storage.md#pick-an-executor) and [set quotas and limits](operate/production.md#isolation-and-limits) |
| Track down a slow or failed call | [Logs, metrics and traces](operate/observability.md), [performance](operate/performance.md) and [troubleshooting](operate/troubleshooting.md) |

## Security

- Review the [security model](architecture/security-model.md) and [known limits](project/limits.md) to see what the sandbox enforces and what the operator needs to protect.
- Check [what a verb can reach and how much it can spend](concepts/capabilities-and-budgets.md) and [whose permissions it uses](concepts/identity-and-authority.md).
- Choose [security settings](configuration.md#security) and work through the [production checklist](operate/production.md) before opening the server to traffic.
- [Report a vulnerability privately](../SECURITY.md).

## Reference

- [HTTP API](http-api.md) covers [deploying a verb](http-api.md#deploy-a-verb), [calling it](http-api.md#invocation-plane), [editing its code and policy](http-api.md#verb-properties) and [retrying actions](http-api.md#idempotency).
- [Command line](cli.md) lists `restact` commands, flags, contexts and exit codes. [Configuration](configuration.md) lists the server’s environment variables and defaults.
- [Discovery](concepts/discovery.md) explains how to find a server’s verbs, [optional features](reference/features.md) and live OpenAPI document.
- [WIT interfaces](reference/wit.md) describe the contract for compiled verbs. [The wasm-runner](reference/wasm-runner.md) covers hosts without native Wasmtime.
- [Glossary](reference/glossary.md) and [FAQ](project/faq.md) cover terminology and common questions.

## Architecture

[Explore the architecture](architecture.md) or [trace a request](architecture/request-lifecycle.md). The diagrams show [system context](architecture/c4-context.md), [containers](architecture/c4-containers.md), [components](architecture/c4-components.md) and [deployment](architecture/c4-deployment.md).

The [subsystem notes](architecture/subsystems/) cover individual parts of the implementation.

- Follow a call through the [HTTP surface](architecture/subsystems/http-surface.md), [HTTP verbs](architecture/subsystems/http-verbs.md) and [execution engine](architecture/subsystems/restact-execution-engine.md).
- Explore [capability confinement](architecture/subsystems/capability-confinement.md), [executor backends](architecture/subsystems/executor-backends.md) and the [compile cache](architecture/subsystems/compile-cache.md).
- See how [discovery gates features](architecture/subsystems/discovery-gated-features.md), the [MCP bridge](architecture/subsystems/mcp-bridge.md) exposes verbs and the [wasm-runner](architecture/subsystems/wasm-runner.md) runs components.

## Work on restactd

Start with [project status](project/status.md), [stability and versioning](project/stability.md),
[contributing](project/contributing.md) and [development setup](development.md).
[Open issues](https://github.com/restact/restactd/issues) track planned work.

- [Test a server for conformance](reference/conformance.md). The [conceptual model](https://github.com/restact/restact/blob/main/concepts.md), [core protocol draft](https://github.com/restact/restact/blob/main/draft-byrd-restact-protocol-00.md) and [extension drafts](https://github.com/restact/restact#specification-documents) live in the specification repository.
- For design and distribution, see [visual identity](design/restact-visual-identity.md), [SVG assets](images/) and [releasing](project/releasing.md).

After editing a guide, run `make plugins-check` to see whether a derived
[agent cheat sheet](../plugins/README.md) needs an update or a `Plugins-Reviewed:`
commit trailer after review.
