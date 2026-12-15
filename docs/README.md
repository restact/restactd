# REST:ACT documentation

These pages document restactd, the reference implementation of REST:ACT. The conceptual model is in
[`concepts.md`](https://github.com/restact/restact/blob/main/concepts.md) and the normative wire format is in the
[core protocol draft](https://github.com/restact/restact/blob/main/draft-byrd-restact-protocol-00.md),
its four extension drafts (Objects, Events, Delegation, Connectors) and the Presentation draft. They are
written as Internet-Drafts and not yet submitted to the IETF.

## Get started

| Page | Read it when you want to |
|---|---|
| [Introduction](start/introduction.md) | See what restactd is and how the pieces fit. |
| [Install](start/install.md) | Install a release archive or a container image, or build the host from source. |
| [Quickstart](start/quickstart.md) | Deploy and call your first verb. |
| [Coming from Express, FastAPI or Workers](start/coming-from-frameworks.md) | Learn where a verb differs from the request handler you know. |
| [Tutorial](start/tutorial.md) | Build a small application end to end. |

## Concepts

[Overview](concepts/overview.md), [verbs and objects](concepts/verbs-and-objects.md),
[capabilities and budgets](concepts/capabilities-and-budgets.md),
[identity and authority](concepts/identity-and-authority.md), [discovery](concepts/discovery.md) and
[language tiers](concepts/language-tiers.md).

## Guides

[JavaScript](guides/javascript.md), [Python](guides/python.md), [Rust](guides/rust.md),
[object data](guides/object-data.md), [composition](guides/composition.md),
[authentication](guides/authentication.md) with a [two-caller walkthrough](guides/caller-walkthrough.md), [calling a host from a browser app](guides/browser-apps.md), [lifecycle hooks](guides/lifecycle-hooks.md),
[schedules and subscriptions](guides/schedules.md), [external calls](guides/egress.md), [signed webhooks](guides/webhooks.md),
[AI agents](guides/ai-agents.md) with a [walkthrough](guides/agent-walkthrough.md), and [embedding the host](building-applications.md). Writing verbs
across all languages is covered in [authoring verbs](authoring-verbs.md).

## Operate

[Production checklist](operate/production.md), [Docker](operate/docker.md),
[storage](operate/storage.md), [seeding content at startup](seeding.md), [observability](operate/observability.md), [performance](operate/performance.md) and
[troubleshooting](operate/troubleshooting.md). Before a host takes outside traffic, read the [security](#security) section below.

## Security

| Page | Read it when you want to |
|---|---|
| [Security model](architecture/security-model.md) | See the threat model, the layers, the known limitations and what the operator is responsible for. |
| [Limits](project/limits.md) | Check what the sandbox does not cover, what process isolation buys and the default ceilings. |
| [Capabilities and budgets](concepts/capabilities-and-budgets.md) | See what a verb can reach and how fuel, time and memory are metered. |
| [Identity and authority](concepts/identity-and-authority.md) | See whose authority a call runs under. |
| [Configuration: security](configuration.md#security) | Find the defenses and their settings. |
| [Production checklist](operate/production.md) | Work through the settings before a host takes outside traffic. |
| [SECURITY.md](../SECURITY.md) | Report a vulnerability privately. |

## Reference

| Page | Contents |
|---|---|
| [HTTP API](http-api.md) | The invocation, management and data planes, discovery, errors, and conditional, idempotent and async requests. |
| [The restact command line](cli.md) | Every `restact` command and flag, contexts, tokens, exit codes and the client environment variables. |
| [Configuration](configuration.md) | Every environment variable, the security posture and the production checklist. |
| [Authoring verbs](authoring-verbs.md) | Writing verbs in Rust, JavaScript and Python, the WIT worlds, object data and composition. |
| [Building applications](building-applications.md) | Embedding the host as a library, native verbs, custom routes and the query primitive. |
| [Development](development.md) | Building, running and testing the project. |
| [Errors](reference/errors.md), [features](reference/features.md), [WIT](reference/wit.md), [conformance](reference/conformance.md) | Lookup tables. |
| [The wasm-runner](reference/wasm-runner.md) | The Pulley compiler and runner components for hosts without native Wasmtime: what ships, the frame, the host contract and memory. |

## Architecture

[Architecture](architecture.md) maps the repository and the host's modules. The
[security model](architecture/security-model.md), [request lifecycle](architecture/request-lifecycle.md)
and C4 views ([context](architecture/c4-context.md), [containers](architecture/c4-containers.md),
[components](architecture/c4-components.md), [deployment](architecture/c4-deployment.md)) go deeper.
The notes under [`architecture/subsystems/`](architecture/subsystems/) describe one concern each:
[capability confinement](architecture/subsystems/capability-confinement.md),
[executor backends](architecture/subsystems/executor-backends.md),
[HTTP surface](architecture/subsystems/http-surface.md), [HTTP verbs](architecture/subsystems/http-verbs.md),
[discovery-gated features](architecture/subsystems/discovery-gated-features.md),
[execution engine](architecture/subsystems/restact-execution-engine.md),
[compile cache](architecture/subsystems/compile-cache.md),
[MCP bridge](architecture/subsystems/mcp-bridge.md) and [wasm-runner](architecture/subsystems/wasm-runner.md).

## Project

[Status](project/status.md), [stability and versioning](project/stability.md), [limits](project/limits.md), the [glossary](reference/glossary.md), the [FAQ](project/faq.md), [contributing](project/contributing.md) and [releasing](project/releasing.md).
Deferred work is tracked in [GitHub issues](https://github.com/restact/restactd/issues).

## Visual identity

The name, mark, colour and type are described in [Visual identity](design/restact-visual-identity.md),
with SVG assets in `docs/images/`.

Agent skills distilled from these pages live in [`plugins/`](../plugins/README.md); after changing a
page, run `make plugins-check` to see whether a derived cheat-sheet needs review (edit it, or add a `Plugins-Reviewed:` commit trailer once you have checked it).
