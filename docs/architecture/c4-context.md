# System context

The outermost C4 view shows who uses restactd and which systems it depends on.

The diagram reflects the code in this checkout (see [How the diagrams are made](c4-model.md)). An integration appears only if its code is present.

## What you are looking at

- People and clients. API clients and applications call the server over HTTP. Verb authors upload verbs to it. AI agents reach it through the `restact mcp` bridge, which is a client of the same HTTP API.
- restactd. The server stores objects and verbs and runs uploaded code in a sandbox. [Containers](c4-containers.md) shows what happens inside the server.
- Conformance suite. A black-box test client that checks a host against its discovery document. It appears as an external system that calls the server over HTTP.
- External systems. The server can use an OpenID Connect identity provider to verify bearer tokens, PostgreSQL as a shared store, a secrets backend for credentials, an OpenTelemetry collector for traces and metrics, and external HTTP origins that it calls on a verb's behalf under an operator allowlist. Each is optional.

Arrows point from the caller to the system it calls. Labels describe the protocol or purpose.

<!-- c4:SystemContext -->

## Reading it

The server never calls out on its own initiative to an arbitrary address. Every outbound arrow is configured by the operator: the identity provider URL, the database URL, the secrets backend, the collector endpoint and the egress allowlist. See the [Security model](security-model.md) for how outbound calls are bounded.
