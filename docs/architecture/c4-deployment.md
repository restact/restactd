# Deployment

Read this as three ways to run restactd. Start with the Docker image on its own, then look at the two independent Compose examples.

## What you are looking at

- The default `Dockerfile` build packages the host, the example verbs and both runners into a slim image that runs as a non-root user. It binds `0.0.0.0:8080` inside the container, with `localhost` as the allowed host name, and keeps durable state in a `/data` volume.
- In `docker-compose.postgres.yml`, `node-a` and `node-b` share one PostgreSQL database. A write through one node is visible through the other.
- In `docker-compose.openbao.yml`, `token-writer` writes the development token to a shared volume and exits. The host mounts that volume read-only and uses the token to authenticate with OpenBao.

The generator reads service names from the Compose files. If the connections change, update the relationships in the generator too. The generated model is `docs/architecture/c4/workspace.c4`, and [How the diagrams are made](c4-model.md) lists the rule for each node.

<!-- c4:DockerDeployment -->

## Reading it

A single node needs only the image and a volume. The other two files add a database or a secrets store. For the options that wire them up, see [Configuration](../configuration.md), and for running the image, [Run with Docker](../operate/docker.md). The [Production checklist](../operate/production.md) lists what to review before you expose a node.
