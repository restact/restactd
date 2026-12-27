# Host components

Read an arrow from the Rust module that uses a dependency to the module it uses. For example, `store` points to `policy` because the store uses the policy code. These arrows describe source dependencies. To follow a single HTTP call, see the [request lifecycle](request-lifecycle.md).

The overview shows the most frequent dependencies. Open it at full size to trace a path, or jump to a subsystem below to find one module. Modules that don’t appear in a subsystem note are under [Support](#support).

<!-- c4:HostComponents -->

The overview shows only arrows with at least 35 references and the modules they connect. The group views below include every module in each group, plus neighbours linked to a member by at least 35 references. Groups with more than 12 modules span several views.

## HTTP surface

The router and the handlers behind it: invocation, the management plane for deploying and configuring verbs, the object data plane, listing, schedules and subscriptions, event streams and their replay, and mediated outbound calls. This is where a request enters and where errors become problem documents.

<!-- c4:HostHttpSurface* -->

## Execution engine

The engine resolves a route to a verb, instantiates the component with its limits, runs it and mediates every capability call. It also manages the verb registry, composition and native verbs.

<!-- c4:HostExecutionEngine -->

## Capability confinement

The code that decides what a verb may do: the policy matchers, the identity chain, and the shared read and write rules for object data. A verb's authority is bounded here, and the data plane and the verb capabilities share this code.

<!-- c4:HostCapabilityConfinement -->

## Executor backends

The HTTP layer can run verbs in process or in a separate worker. These modules implement both executors, coordinate writes and provide the memory, filesystem and PostgreSQL stores.

<!-- c4:HostExecutorBackends* -->

## Discovery

The discovery document and the generated OpenAPI description. Both are built from the live state of the server, so optional features appear exactly when they are active.

<!-- c4:HostDiscovery -->

## Support

Modules that serve several concerns: configuration of quotas and limits, telemetry, secrets, the compile cache and shared helpers.

<!-- c4:HostSupport* -->

## restact mcp components

The MCP bridge is the `restact mcp` subcommand, with its own small set of modules: tool listing and calling, the built-in admin tools and the transports. Discovery reading, route building and the HTTP calls live in the client core below. The bridge turns what the host advertises into tools an AI agent can call.

<!-- c4:BridgeComponents -->

## Client core components

The `restact` client core is the library the MCP bridge builds on for every call to a host. A library is not a deployable unit, so the diagram shows the bridge depending on it and no arrow from it to restactd. It holds the discovery model, the route builder that refuses unsafe paths, problem parsing and the HTTP client.

<!-- c4:ClientCoreComponents -->
