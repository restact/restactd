# Docker & PostgreSQL deployment

Verified against `Dockerfile`, `docker-compose.postgres.yml`, and `docs/configuration.md`.

## The image

Build the development image from a checkout with `make docker-build IMAGE=restactd`
(`linux/amd64`). It is a self-contained multi-stage build: the
native host + example verbs + both scripting runners, in a slim distroless non-root (uid 65532) image.

**Presets baked in** (override with `-e`):

| Setting | Value | Note |
|---|---|---|
| `RESTACT_BIND` | `0.0.0.0:8080` | The host defaults to `127.0.0.1` (unreachable from outside the container), so the image overrides it. With no auth set the host then refuses to start unless `RESTACT_ALLOW_UNAUTHENTICATED_BIND=1` is passed; the image does not set it. |
| `RESTACT_ALLOWED_HOSTS` | `localhost` | The image answers to `localhost`/`127.0.0.1`/`[::1]` only; any other `Host` gets `403`. Set the names clients use (`-e RESTACT_ALLOWED_HOSTS=restact.example.com`) when you reach it by another name (ADR-0117). This stops DNS rebinding, not other machines (a caller can send `Host: localhost`): publish an unauthenticated container on `127.0.0.1` (`-p 127.0.0.1:8080:8080`). |
| `RESTACT_DATA_DIR` | `/data` | A `VOLUME`; persist it. |
| workdir | `/app` | So the relative default `RESTACT_*_WASM` paths resolve, and the seed bundles under `/app/examples` and `/app/docs` resolve when `RESTACT_SEED_DIRS` names them. The host serves no website (ADR-0194). |
| healthcheck | `restactd healthcheck` (exec form) | Liveness: one GET of `/healthz` on `RESTACT_BIND`. The image has no `curl`. |

The scripting tiers (JS/Python) are **on by default**; `--build-arg WITH_JS=false` /
`WITH_PY=false` build a lighter image whose host simply starts without that tier.
`--build-arg WITH_PG=true` (`make docker-build-pg`) compiles the PostgreSQL backend.

### Released images

Releases publish two images to `ghcr.io/restact/restactd`, assembled from the release binaries:

| Flavour | Tags |
|---|---|
| slim | `X.Y.Z`, `X.Y`, `latest` |
| full (PostgreSQL, OpenBao, OpenTelemetry) | `X.Y.Z-full`, `X.Y-full`, `full` |

Both run as uid 65532 with `restactd` at `/usr/local/bin/restactd`, the runners under
`/usr/local/share/restactd/runners/`, data in `/data`, and no `/app`. Slim refuses to start with
`RESTACT_DATABASE_URL` set and names `-full`; use `-full` for PostgreSQL.

### Run

```sh
docker run -d -p 8080:8080 \
  -e RESTACT_JWT_SECRET="$SECRET" \
  -e RESTACT_ISOLATION=process \
  -e RESTACT_QUOTA_FUEL=1000000000 -e RESTACT_QUOTA_CALLS=10000 \
  -v restact-data:/data \
  restactd:dev
```

`RESTACT_ISOLATION=process` Landlock-confines each worker, so the container exits at boot if its runtime blocks the `landlock_*` calls (gVisor) or its kernel has no Landlock; the fatal line names `RESTACT_WORKER_CONFINEMENT` (`best-effort` or `off` runs workers unconfined).

### The volume-ownership gotcha

> A **bind-mounted** data dir (`-v ./data:/data`), or a named volume that already holds files owned by
> another uid, must be writable by the image's non-root user (**uid 65532**), or the container **refuses to boot** (a `fatal:` line naming `RESTACT_DATA_DIR`,
> then exit — ADR-0100's F-2 amendment, 2026-09-24; it never falls back to in-memory). A
> fresh, empty **named volume** (`-v restact-data:/data`, as above) gets the right ownership
> automatically — prefer it.

## PostgreSQL active-active

Setting `RESTACT_DATABASE_URL` (on a `postgres`-feature binary) points N equal nodes at one
Postgres so object writes (advisory-lock-serialized — no lost updates), schedules (fire once
cluster-wide + fail over), idempotency, async ops, quota, and SSE/events all span the cluster.
Unset → byte-identical single-node behavior. Set on a binary built without the feature → refuses
to start. It is a storage/deployment choice, **not advertised in discovery**.

### Connection security is fail-safe

The DB link defaults to `sslmode=require`; the downgradeable modes (`disable`/`allow`/`prefer`) are
**refused** unless `RESTACT_PG_ALLOW_PLAINTEXT=1` (loopback/dev opt-out — a throwaway `postgres:16`
has no TLS). Use `sslmode=verify-full` (with a CA) in production.

### The two-node local demo

`docker-compose.postgres.yml` brings up one Postgres + two host nodes (both built `WITH_PG=true`)
sharing it:

```sh
docker compose -f docker-compose.postgres.yml up --build
# node A -> http://localhost:8080, node B -> http://localhost:8081, sharing one Postgres
# a write/deploy/schedule/event on one is visible on the other. Stop with: down -v
```

The demo runs anonymous-open (no `RESTACT_JWT_SECRET`) so a write on one node reads on the other
with no token — the simplest illustration. It sets `RESTACT_PG_ALLOW_PLAINTEXT=1` because that
`postgres:16` has no TLS (fine on the trusted compose network; **drop it in production** and use
`sslmode=verify-full`). For an authenticated cross-node demo, set the **same** `RESTACT_JWT_SECRET`
on both nodes (a token minted against node A validates on node B), and drop
`RESTACT_ALLOW_UNAUTHENTICATED_BIND`, which the compose file sets only because the demo has no auth.
Each node binds `0.0.0.0:8080` *inside* its container (so the image healthcheck works); only the
host port mapping differs.

### Health probes — wire the right one to the right check

- **`/healthz`** — static liveness (the process is up). Use as the k8s **liveness** probe.
- **`/readyz`** — does a `SELECT 1` against the DB. Use as the k8s **readiness** probe, so a node
  whose DB link is down is **drained** from the load balancer instead of taking traffic it can't serve.

### Sizing & ops

- **`max_connections`** ≥ N × (`RESTACT_PG_POOL_SIZE` + `RESTACT_PG_LOCK_POOL_SIZE` + a few LISTEN
  conns), plus up to `RESTACT_MAX_WASM_INFLIGHT` worker conns under `RESTACT_ISOLATION=process`.
- **`RESTACT_PG_LOCK_POOL_SIZE`** is the per-node ceiling on concurrent object writes and verb-management
  writes (each holds one lock connection for its critical section) — raise it for write-heavy clusters.
- **Front a large cluster with PgBouncer in *session* mode** — transaction mode breaks the session
  advisory locks the write serialization relies on.
- **Degradation is deliberate:** the idempotency claim and the webhook replay guard **fail closed** (`503`
  `unavailable`, `Retry-After: 1`) and the cross-node
  quota read **fails open** on a DB error; the prune loop is leader-elected (one node/tick).
- **Process isolation composes with PG:** the worker inherits `RESTACT_DATABASE_URL` and shares the
  DB via one lazy connection (no data dir needed).
- **Backups on PG:** use the database's own tooling (`pg_dump`, WAL archiving, managed snapshots) —
  `POST /admin/checkpoint` is filesystem-store only and is not advertised under PG.
