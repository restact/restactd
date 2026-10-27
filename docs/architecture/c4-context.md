# System context

This diagram shows restactd as one box and the people and systems around it. It is the outermost view of the C4 model: who uses the server, and what it depends on.

The diagram is generated from the repository (see [How the diagrams are made](c4-model.md)). Elements appear only when the repository has the code for them, so an integration that is not built into this checkout does not show up.

## What you are looking at

- People and clients. API clients and applications call the server over HTTP. Verb authors upload verbs to it. AI agents reach it through the `restact mcp` bridge, which is a client of the same HTTP API.
- restactd. The server itself: it stores objects and verbs and runs verbs in a sandbox. Its internals are the next level down, in [Containers](c4-containers.md).
- Conformance suite. A black-box test client that checks a host against its discovery document. It appears as an external system that calls the server over HTTP.
- External systems. The server can use an OpenID Connect identity provider to verify bearer tokens, PostgreSQL as a shared store, a secrets backend for credentials, an OpenTelemetry collector for traces and metrics, and external HTTP origins that it calls on a verb's behalf under an operator allowlist. Each is optional.

Arrows point from the caller to the thing called, and each carries a short label for the protocol or purpose.

<!-- c4:SystemContext -->

## Reading it

The server never calls out on its own initiative to an arbitrary address. Every outbound arrow is configured by the operator: the identity provider URL, the database URL, the secrets mount, the collector endpoint and the egress allowlist. See the [Security model](security-model.md) for how outbound calls are bounded.
