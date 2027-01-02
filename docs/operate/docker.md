# Run with Docker

The repository's `Dockerfile` builds a small non-root image with restactd, the example verbs and both scripting runners. For a prebuilt image from `ghcr.io/restact/restactd`, go to [Released images](#released-images). To build from a checkout, start here.

## Build the image

```sh
git clone https://github.com/restact/restactd
cd restactd
make docker-build IMAGE=restactd   # tags restactd:dev, with the JavaScript and Python tiers
```

The first build compiles the host, the QuickJS runner (it downloads a WASI SDK and compiles QuickJS from C) and the Python runner, so expect a long build and a few GB of cache. Later builds reuse the layers.

| Target | Result |
|---|---|
| `make docker-build` | Host, example verbs, JavaScript tier and Python tier. |
| `make docker-build-core` | Host and example verbs only (`WITH_JS=false`, `WITH_PY=false`). The image has no runner, so a JavaScript or Python upload (`lang=text/javascript`, `lang=text/x-python`) answers `415`. |
| `make docker-build-pg` | Adds the PostgreSQL backend (`WITH_PG=true`). Needed for [active-active clusters](storage.md#postgresql-active-active). A released `-full` image already has it. |

The Dockerfile also takes `--build-arg WITH_OPENBAO=true` to compile the OpenBao secrets backend. `make help` lists every target. `IMAGE` and `TAG` set the image name and tag (`TAG` defaults to `dev`). This page uses `IMAGE=restactd`; pass the same `IMAGE` to the other targets, or run `docker build -t restactd:dev .` yourself.

## Released images

Releases publish two images to `ghcr.io/restact/restactd`, built from the release binaries rather than from source.

| Flavour | Tags | Contents |
|---|---|---|
| slim | `X.Y.Z`, `X.Y`, `latest` | Without PostgreSQL. It refuses to start with `RESTACT_DATABASE_URL` set and names the `-full` image. |
| full | `X.Y.Z-full`, `X.Y-full`, `full` | Adds the PostgreSQL, OpenBao and OpenTelemetry features. |

A release candidate gets only `X.Y.Z-rc.N` and `X.Y.Z-rc.N-full`. Both flavours run as uid 65532, keep data in `/data`, and install `restactd` at `/usr/local/bin/restactd` with the JavaScript and Python runners under `/usr/local/share/restactd/runners/`, and the editor type files for JavaScript and Python verbs under `/usr/local/share/restactd/types/`. They carry no `/app` directory, site or docs content. The third-party licence notices for the image are at `/usr/local/share/doc/restactd/THIRD-PARTY-LICENSES.txt`.

Pin the image by digest so a change to a tag can’t change what you deploy.
Set `VERSION` to the image tag from
[GitHub Releases](https://github.com/restact/restactd/releases), omitting the
leading `v`. For example, `VERSION=0.1.0-rc.6` selects the slim image of release
`v0.1.0-rc.6`. Inspect your chosen tag.

```sh
docker buildx imagetools inspect "ghcr.io/restact/restactd:${VERSION:?Set VERSION to a published image tag}"
```

Set `DIGEST` to the full top-level digest from the output or the release
notes, including the `sha256:` prefix. Set `SECRET` to your HS256 signing
secret. For a local test, generate one with `SECRET=$(openssl rand -base64 48)`.
This authenticated example uses a separate data volume.

```sh
docker run --rm -p 127.0.0.1:8080:8080 -v restact-auth-data:/data \
  -e RESTACT_JWT_SECRET="${SECRET:?Set SECRET to your signing secret}" \
  "ghcr.io/restact/restactd@${DIGEST:?Set DIGEST including the sha256 prefix}"
```

`gh attestation verify oci://ghcr.io/restact/restactd:$VERSION --repo restact/restactd --deny-self-hosted-runners` checks an image's build provenance. Add `--predicate-type https://cyclonedx.org/bom` to check its SBOM, which lists the Rust crates and the Debian packages in the image.

## Run it

This local test runs the image you built without enabling authentication. It publishes the port on loopback.

```sh
docker run -d --name restactd -p 127.0.0.1:8080:8080 -v restact-data:/data -e RESTACT_ALLOW_UNAUTHENTICATED_BIND=1 restactd:dev
curl -s localhost:8080/healthz
```

`-p 127.0.0.1:8080:8080` publishes the port on your machine only (other containers on the same Docker network can still reach it). A bare `-p 8080:8080` publishes it on every interface, and on Linux Docker's rules bypass ufw and firewalld.

The host listens on `0.0.0.0` inside the container and has no authentication configured, so it refuses to start unless `RESTACT_ALLOW_UNAUTHENTICATED_BIND=1` says you mean it. That is fine with the port published on `127.0.0.1`. Anywhere else, set `RESTACT_JWT_SECRET` instead, as in [Allowed host names](#allowed-host-names).

`docker run --rm restactd:dev --version` prints the version and the commit the image was built from, then exits. An image built by `make docker-build` reports `dev` as the version; a release image reports its version number. `make docker-build` passes the commit; a hand-run `docker build` needs `--build-arg RESTACT_BUILD_COMMIT=$(git rev-parse --short=12 HEAD)`, since the build context has no `.git`.

The image sets these variables:

| Variable | Value in the image | Why |
|---|---|---|
| `RESTACT_BIND` | `0.0.0.0:8080` | A container must listen on all interfaces to be reachable. Which machines can reach it is set by where you publish the port. |
| `RESTACT_DATA_DIR` | `/data` | The [filesystem store](storage.md#filesystem) lives on the `/data` volume. |
| `RESTACT_PROBE_BIND` | `127.0.0.1:8081` | A loopback-only listener for `/healthz` and `/readyz`, outside the connection cap, so the health check still answers during a flood on the main port. It is not published. Set `RESTACT_PROBE_BIND=off`, or another port, when 8081 is taken (`--network host`, or a `RESTACT_BIND` on port 8081, which refuses to start). |
| `RESTACT_ALLOWED_HOSTS` | `localhost` | The host answers only to these `Host` names. This is not access control; see below. |

It sets no authentication and does not set `RESTACT_ALLOW_UNAUTHENTICATED_BIND`, so a run with neither refuses to start.

The container runs as uid and gid 65532 on a distroless base with no shell. If the data directory isn't writable, the container refuses to start. It never falls back to memory.

- A fresh, empty named volume (`-v restact-data:/data`) inherits the right ownership. Docker only copies ownership into an empty volume.
- For a bind mount (`-v ./data:/data`) or a named volume containing files owned by another uid, make sure uid 65532 owns the data. For the bind mount, run `sudo chown -R 65532:65532 ./data`.

To fix the named volume, use a separate container so the restactd image doesn't need a shell.

```sh
docker run --rm -v restact-data:/data busybox:1.38.0@sha256:850f8d5ddea5167d5818f023fbbf809d9dcffc9d3c844e597e26b27b401ab7d5 chown -R 65532:65532 /data
```

The image's entrypoint is `restactd`, so its other commands run as `docker run --rm <image> <command>`. To snapshot a stopped host's volume, or restore one, use a one-off container on the same volume while the server's container is stopped; the data directory is locked while a server runs. The full procedure, including a running host, is in [Backup and restore](storage.md#backup-and-restore).

```sh
docker stop -t 75 restactd
docker run --rm -v restact-data:/data restactd:dev checkpoint
```

To restore, set `SNAPSHOT` to the full path printed by the checkpoint
command, for example `SNAPSHOT=/data/snapshots/checkpoint-1792512000-0`.
Confirm it’s the backup you want before running the restore. The last line
starts the server again; run it after a checkpoint too.

```sh
docker run --rm -v restact-data:/data restactd:dev restore \
  --from "${SNAPSHOT:?Set SNAPSHOT to the checkpoint path}"
docker start restactd
```

If the volume holds data that has never had an identity key, create the key once before you start the host, or set `RESTACT_IDENTITY_DISCLOSE_REAL=1`. If the key is missing, for example after a restore onto a new volume, put your backup of `identity.key` in the volume's root instead, owned by uid 65532 with mode `0600`. Otherwise the host refuses to start.

Run the key creation command in a one-off container or a Kubernetes Job, while the server's container is stopped. You can run it on every deploy because exit `3` means the key already exists. Back up `identity.key` from the volume's root separately. Checkpoints carry only its ID. See [The identity key](storage.md#the-identity-key).

```sh
docker stop -t 75 restactd
docker run --rm -v restact-data:/data restactd:dev identity-key create
docker start restactd
```

The image has a `HEALTHCHECK` that runs `restactd healthcheck` every 30 seconds. The command requests `/healthz` on the address in `RESTACT_PROBE_BIND` when it names one, else on `RESTACT_BIND` (`--ready` requests `/readyz` instead), prints nothing on success and exits 1 with one line on stderr otherwise. The image carries no `curl`.

> [!WARNING]
> A host with no authentication configured is open: any caller can deploy, replace and delete verbs, and read and write every object. The commands on this page that pass `RESTACT_ALLOW_UNAUTHENTICATED_BIND=1` publish on `127.0.0.1`, which is fine on your machine. Before you publish the port anywhere else, drop that variable and set `RESTACT_JWT_SECRET` (or OIDC) as in the example below.

### Allowed host names

The host rejects any request whose `Host` header is not `localhost`, `127.0.0.1`, `[::1]` or listed in `RESTACT_ALLOWED_HOSTS`. This blocks DNS-rebinding attacks, where a web page in your browser reaches the host under a name it controls.

The allowlist is not access control. A client writes its own `Host` header, so a caller on another machine that sends `Host: localhost` passes it. Turn on authentication before you publish the port beyond your machine, then list the names clients use. The first line stops and removes the container from [Run it](#run-it), which holds the port and the volume. The data stays in the volume, and everyone can read the objects written without authentication.

```sh
docker stop -t 75 restactd && docker rm restactd
SECRET=$(openssl rand -base64 48)   # restactd token mint signs tokens with it
docker run -d --name restactd -p 8080:8080 -v restact-data:/data \
  -e RESTACT_JWT_SECRET="$SECRET" \
  -e RESTACT_ALLOWED_HOSTS=restact.example.com,restactd \
  restactd:dev
```

List the public name your clients use and any in-network service name. `/healthz` and `/readyz` are exempt, so probes by IP keep working. See [`RESTACT_ALLOWED_HOSTS`](../configuration.md#core).

### Configure with environment variables

Pass any variable from the [configuration reference](../configuration.md) with `-e` or `--env-file`. For local development, `make docker-run` sets `RESTACT_SEED_DIRS=/app/examples:/app/docs` for example content and `RESTACT_CORS_ALLOW_ORIGIN` for the playground's origin. Leave both off in production. The locally built image includes the bundles and seeds nothing until you name them. See [Seed content at startup](../seeding.md).

`make docker-run` runs the image in the foreground on port `PORT` (default `127.0.0.1:8080`) with the volume `DATA_VOL`; `make docker-stop` removes the container.

### Debug a running container

The runtime image has no shell and no package manager, so `docker exec <container> sh` fails. You can still run the `restactd` binary directly. Set `CONTAINER` to the name or ID from `docker ps`, for example `CONTAINER=restactd`.

```sh
docker exec "${CONTAINER:?Set CONTAINER to the container name or ID}" restactd token mint --sub alice --ttl 1h
docker exec "${CONTAINER:?Set CONTAINER to the container name or ID}" restactd healthcheck --ready
```

`token mint` reads `RESTACT_JWT_SECRET` from the container's environment, so it needs a container started with that variable, as in [Allowed host names](#allowed-host-names).

To get a shell beside a running container, start a throwaway one that shares its process and network namespaces:

```sh
docker run --rm -it --pid="container:${CONTAINER:?Set CONTAINER to the container name or ID}" --network="container:$CONTAINER" \
  busybox:1.38.0@sha256:850f8d5ddea5167d5818f023fbbf809d9dcffc9d3c844e597e26b27b401ab7d5
```

For a shell inside the image itself, `make docker-build-debug` builds a local-only variant, `$(IMAGE):dev-debug` (`restactd:dev-debug` with this page's `IMAGE=restactd`), on the distroless `debug-nonroot` base, which adds busybox. It is never published; use it on a workstation only:

```sh
docker run --rm -it --entrypoint sh restactd:dev-debug
```

### Extend the image

To add files, such as a verb library or a certificate bundle, copy them in from another stage. There is no shell, so a `RUN` instruction (and `apt-get`) cannot run in the final stage:

```dockerfile
FROM scratch AS extra
COPY ./my-files /my-files

FROM restactd:dev
COPY --from=extra --chown=65532:65532 /my-files /app/my-files
```

Do any package installs or file preparation in an earlier stage and `COPY` the result across.

### Trust a private CA

The image carries the public CA roots. For an OTLP collector (`OTEL_EXPORTER_OTLP_ENDPOINT`) behind a corporate CA, mount a PEM bundle and point `SSL_CERT_FILE` at it. The file replaces the trust roots rather than adding to them, so it must hold every CA the exporter needs:

```sh
docker run -d -v ./corp-ca.pem:/etc/ssl/corp-ca.pem:ro -e SSL_CERT_FILE=/etc/ssl/corp-ca.pem ... restactd:dev
```

## A single-node deployment

This Compose file runs restactd with HS256 authentication, process isolation, per-tenant quotas and a persistent volume, with Caddy in front terminating TLS. restactd is reachable only on the Compose network.

Save it as `compose.yaml` in the repository checkout, next to the `Dockerfile`:

```yaml
services:
  restactd:
    build: .
    restart: unless-stopped
    stop_grace_period: 75s
    environment:
      RESTACT_ALLOWED_HOSTS: restact.example.com
      RESTACT_JWT_SECRET: ${RESTACT_JWT_SECRET:?set RESTACT_JWT_SECRET in .env}
      RESTACT_ISOLATION: process
      RESTACT_QUOTA_FUEL: "1000000000"
      RESTACT_QUOTA_CALLS: "10000"
      RESTACT_QUOTA_WINDOW_SECS: "86400"
      RESTACT_ACCESS_LOG: "1"
    volumes:
      - restact-data:/data
    expose:
      - "8080"

  caddy:
    image: caddy:2
    restart: unless-stopped
    ports:
      - "80:80"
      - "443:443"
    volumes:
      - ./Caddyfile:/etc/caddy/Caddyfile:ro
      - caddy-data:/data
    depends_on:
      - restactd

volumes:
  restact-data:
  caddy-data:
```

The `Caddyfile` next to it:

```text
restact.example.com {
    reverse_proxy restactd:8080
}
```

It forwards every path, [`/secrets`](../http-api.md#secrets) included. If you list paths or add `encode`, read [the proxy rules](production.md#running-behind-a-filtering-proxy) first.

Create the secret and start the stack:

```sh
echo "RESTACT_JWT_SECRET=$(openssl rand -base64 48)" > .env
chmod 600 .env
docker compose up -d --build
```

### Stop a host

On the first `SIGTERM` or `SIGINT` the host accepts no new connection, ends every event stream, so that a client reconnects with `Last-Event-ID`, and finishes the requests in progress. A request that has not started, because it waits for a `RESTACT_MAX_INFLIGHT` permit or its head is still arriving, gets `503` `unavailable` with `Retry-After: 1` and does nothing.

Usually the host exits as soon as the running requests are answered. A slow client can hold it for `RESTACT_REQUEST_TIMEOUT_MS` plus 5 seconds, 65 seconds by default. The host then closes the connections still open and logs how many. A second signal is the hard stop: it closes every connection at once, so a caller whose request is still running gets no answer and must check whether it took effect. A checkpoint or a reset that is running still completes before the exit, and so does a verb that is already executing.

The host also waits, for the same 65 seconds at most, for the [asynchronous operations](../http-api.md#async-operations) it has answered with `202`. It goes on starting the waiting ones until `RESTACT_MAX_VERB_WALL_MS` before the end of that wait, 35 seconds after the signal by default, so that one started last can still finish in time. After that, or at a second signal, an operation that has not started is not run. It ends as failed with `unavailable`, which another node on the same PostgreSQL database shows to a poll, and its `Idempotency-Key` is released, so a retry with the same key runs the action. The host logs how many there were. When operations are waiting at the first signal it also logs a warning with their number and the length of that wait. If your supervisor kills the host before it starts or settles them, that warning is their only sign. It does not count operations already running or accepted after the signal. An operation that has started always runs to its end, and it can outlast the wait: the time to compile a verb and load its data does not count against the wall-clock limit, and a verb built into the host has no such limit.

The host does not wait for [schedule and subscription firings](../guides/schedules.md) that are due but still waiting for their turn. They can start while the stop goes on, and one that has not started when the host exits is lost. If any wait at the first signal, a warning says how many, and if any are lost, a second one at the exit says how many. A host that is killed before it exits logs only the first.

Set the grace period above that wait. Docker kills a container 10 seconds after `docker stop`, and Kubernetes a pod after 30 seconds, unless you say otherwise:

| Where | Setting |
|---|---|
| Docker | `docker stop -t 75 restactd` |
| Compose | `stop_grace_period: 75s` |
| Kubernetes | `terminationGracePeriodSeconds: 75` in the pod spec |

A running checkpoint has no cap. If you take checkpoints of a large store, [allow for the copy too](storage.md#containers-and-kubernetes).

Clients send `Authorization: Bearer <HS256 JWT>` signed with that secret; see [Authentication](../configuration.md#authentication--authorization) for the claims. With authentication on, anonymous callers can read and invoke public verbs but cannot deploy or write data (`401`).

`RESTACT_ISOLATION=process` confines each worker with Landlock and a seccomp filter, and the default mode refuses to start without them. Docker's default seccomp profile admits the Landlock system calls on current releases, and the image needs no extra capability or option, so the Compose file above boots on a Linux host whose kernel has Landlock (5.13 or newer). On a runtime that blocks the calls, such as gVisor, the container exits at boot with a line naming `RESTACT_WORKER_CONFINEMENT`; set it to `best-effort` or `off` to run the workers unconfined, which leaves an escaped worker able to read everything the `restactd` user can. See [what process isolation buys](../project/limits.md#what-process-isolation-buys).

Quota values are in fuel units and calls per tenant per window; see [Storage and scaling](storage.md) and the [production checklist](production.md) for how to size them.

## Compose files in the repository

Both files are local demonstrations, not production templates.

### `docker-compose.postgres.yml`

```sh
docker compose -f docker-compose.postgres.yml up --build
```

Starts one PostgreSQL 16 container and two restactd nodes built with `WITH_PG=true`, both pointing at the same database through `RESTACT_DATABASE_URL`. Node A is published on `127.0.0.1:8080`, node B on `127.0.0.1:8081` and PostgreSQL on `127.0.0.1:5432`, so only your machine can reach them. A write, deploy, schedule or event on one node is visible on the other. The demo runs without authentication and sets `RESTACT_PG_ALLOW_PLAINTEXT=1` because the stock `postgres:16` image has no TLS; in production use `sslmode=verify-full` and drop that variable. `down -v` removes the database volume.

### `docker-compose.openbao.yml`

```sh
docker compose -f docker-compose.openbao.yml up --build
```

Starts a throwaway OpenBao server in dev mode, a one-shot container that writes a token file readable only by the restactd user, and one restactd node built with `WITH_OPENBAO=true` and pointed at it through `RESTACT_SECRETS_URL` and `RESTACT_SECRETS_TOKEN_FILE`. It exists to develop against the OpenBao secrets backend. The dev-mode server is unsealed, in-memory and uses a fixed root token, so never reuse it outside local development. OpenBao is published on `127.0.0.1:8200` and the host on `127.0.0.1:8080`.

## Related

- [Storage and scaling](storage.md): the data volume, PostgreSQL and backups.
- [Production checklist](production.md)
- [Troubleshooting](troubleshooting.md)
