# Containers

Start at the host. It receives HTTP requests, runs verbs and controls access to storage. In this diagram a container is a part of the system you can deploy or trust separately. Several can run in the same process. For the Docker image and Compose services, see [Deployment](c4-deployment.md).

## What you are looking at

- Host. The Rust server: HTTP routing, authentication, policy, the executor and the discovery document. Almost all logic is here. It embeds Wasmtime to run verbs.
- Verbs. The uploaded components. They are untrusted code and run inside the host's sandbox, one instance per invocation.
- JavaScript and Python runners. Two trusted components, built once and loaded by the host. Script verbs are stored as source and interpreted by the matching runner inside the same sandbox.
- Storage. The host keeps deployments, object data and binary values in memory or on disk. If you configure PostgreSQL, several hosts can share that database instead.
- `restact mcp`. The MCP bridge runs as a subcommand of the `restact` client. It uses the same HTTP API as any other client.
- Conformance suite. A black-box test client that checks any compliant server against its discovery document.

The trust boundary separates the trusted host and runners from the untrusted verbs they run.

<!-- c4:Containers -->

## Relationships worth noting

The host is the only container that touches the store. Verbs reach data only through the host's capability interfaces, and script verbs reach it through a runner that goes through the same interfaces. `restact mcp` and the conformance suite see only what any HTTP client sees. For the guarantees this arrangement provides, read the [Security model](security-model.md).
