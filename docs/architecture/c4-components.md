# Host components

This diagram opens the host container. Each component is one module of the host crate, and an arrow means that one module imports and uses the other (`use crate::…`), or refers to it by path often enough to count. Every arrow is labelled `uses`. The number of references between the pair, counted from the source, decides which arrows the overview shows, so an arrow is evidence of a real dependency in the source and nothing else.

The host container carries the accent outline; modules are neutral. Modules are grouped by the architectural concern they serve. The groups come from the repository's subsystem notes, and a module that no note lists falls into support.

<!-- c4:HostComponents -->

The overview shows the most-connected modules, those joined to another by an arrow of at least 35 references, and the group views below list every module. It hides the arrows under 35 references, the minor ones. Each group below has its own view with the group's modules and the neighbours joined to a member by an arrow of at least 35 references. A group with more than 12 modules is split into several views.

## HTTP surface

The router and the handlers behind it: invocation, the management plane for deploying and configuring verbs, the object data plane, listing, schedules and subscriptions, event streams and their replay, and mediated outbound calls. This is where a request enters and where errors become problem documents.

<!-- c4:HostHttpSurface* -->

## Execution engine

The core of the host. It resolves a route to a verb, instantiates the component with its limits, runs it, and mediates every capability call. It also owns the verb registry, composition, and native verbs.

<!-- c4:HostExecutionEngine -->

## Capability confinement

The code that decides what a verb may do: the policy matchers, the identity chain, and the shared read and write rules for object data. A verb's authority is bounded here, and the data plane and the verb capabilities share this code.

<!-- c4:HostCapabilityConfinement -->

## Executor backends

The seam between the HTTP layer and the code that runs verbs, with the in-process executor and the process-isolation executor behind it, plus the stores: memory, filesystem and PostgreSQL, and the coordination of writes.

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
