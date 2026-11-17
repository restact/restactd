# Production checklist

Work through this list before a restactd host takes traffic from anyone you do not control. Each item says what to set and links to the page that explains it. The full variable list is in the [configuration reference](../configuration.md).

A host with no authentication configured is intentionally open: every caller is the same `anonymous` principal and owns every verb and object, so anyone can replace or delete anything. That is fine on localhost and wrong anywhere else.

## Version

- [ ] Pin what you run. Deploy an exact release (`VERSION` from a release archive, or a container image by digest such as `ghcr.io/stackumi/restactd@sha256:<digest>`), not `latest`. Verify the download against `checksums.txt` first. See [Install](../start/install.md) and [Released images](docker.md#released-images).
- [ ] Confirm it. `restactd --version` prints the build line (version and commit, and the runner hashes a release build pins) without starting the server; the same line is the first thing a running host prints.

## Network and identity

- [ ] Bind deliberately. `RESTACT_BIND` defaults to `127.0.0.1:8080`. Set `0.0.0.0:8080` (the Docker image already does) only with authentication configured; without it the host refuses to start. See [Run with Docker](docker.md#run-it).
- [ ] List the host names clients use. A non-loopback bind makes `RESTACT_ALLOWED_HOSTS` mandatory; without it the host refuses to start. It also needs authentication: with none, the host refuses to start unless `RESTACT_ALLOW_UNAUTHENTICATED_BIND` is set, and production never sets it. List exactly the public name and any in-network service name. Avoid `*` unless the proxy in front pins the `Host` header. See [Allowed host names](docker.md#allowed-host-names).
- [ ] Terminate TLS in front. restactd speaks plain HTTP. Put a reverse proxy or load balancer in front that serves HTTPS and forwards the public `Host`. The [single-node Compose example](docker.md#a-single-node-deployment) uses Caddy.
- [ ] Configure authentication. Set `RESTACT_JWT_SECRET` (HS256 bearer tokens) or all three of `RESTACT_OIDC_ISSUER`, `RESTACT_OIDC_JWKS_URL` and `RESTACT_OIDC_AUDIENCE`. All three OIDC variables are required: setting only some of them (or any to an empty value) refuses boot and names what is missing. The JWKS URL must be `https://` (plain `http://` only to a loopback address). A blank or shorter-than-32-byte `RESTACT_JWT_SECRET`, or a trusted sibling header without `RESTACT_TRUSTED_IDENTITY_HEADER`, also refuses boot. Confirm the boot line `auth: OIDC/JWKS verification enabled …`. Once any authentication is configured, anonymous callers cannot deploy or write (`401`); they can still read and invoke verbs that are public. See [Authentication](../configuration.md#authentication--authorization).
- [ ] If a filtering proxy inspects request bodies, make it read them as restactd does. See [Running behind a filtering proxy](#running-behind-a-filtering-proxy).
- [ ] Use a trusted identity header only behind its proxy. `RESTACT_TRUSTED_IDENTITY_HEADER` takes the header's value at face value with no signature check. Enable it only when restactd is reachable exclusively through the proxy that sets the header and strips any client-supplied copy of it and of every roles, groups or scopes header restactd trusts. Prefer OIDC where you can. See [Trusted-header mode](../configuration.md#authentication--authorization).
- [ ] OIDC egress. With OIDC, the host fetches the issuer's JWKS over HTTPS. Allow outbound 443 to the issuer, or every token gets `401`.
- [ ] One identity source per subject namespace. If you enable both HS256 and OIDC, make sure their subjects cannot collide: they share one flat namespace.
- [ ] Keep the built-in site off. `RESTACT_BUILTIN_SITE` is unset by default; leave it unset. Turning it on also serves repository documentation from the working directory.
- [ ] CORS only if browsers call the API. `RESTACT_CORS_ALLOW_ORIGIN` is unset by default (same-origin only). Name exact origins; avoid `*`.

## Who can define and reach what

- [ ] Object binding. On a host where more than one principal deploys verbs, leave `RESTACT_OBJECT_BINDING` at its default `strict` (or `auto-create`). Create the collection roots your wildcard-bound verbs use, with credentials, before users arrive. See [Who may define a verb where](../configuration.md#who-may-define-a-verb-where).
- [ ] Declare ACLs on object data. Undeclared object properties are public. Add `$policy` or per-property ACLs to anything that should not be world-readable or writable.
- [ ] Keep the admin routes narrow. `POST /admin/reset`, `/admin/checkpoint` and `/admin/reown` do not exist until you name who may call them. Name a dedicated operator subject (`sub:ops-1`), never `public`, on an exposed host.
- [ ] Scripting tiers. The JavaScript and Python tiers are on when their runner components are present. Remove the runner (or build the image with `make docker-build-core`) if you do not want callers to upload source verbs. Pin a runner's hash with `RESTACT_JS_RUNNER_SHA` or `RESTACT_PY_RUNNER_SHA` so the host refuses a swapped file.

## Isolation and limits

- [ ] Process isolation for shared hosts. Set `RESTACT_ISOLATION=process` when untrusted tenants share the host. It needs a durable store. See [Pick an executor](storage.md#pick-an-executor).
- [ ] Quotas with a window. Set `RESTACT_QUOTA_FUEL` and `RESTACT_QUOTA_CALLS`, and `RESTACT_QUOTA_WINDOW_SECS` (for example `86400`) so the caps reset. Without the window they are lifetime totals. Add `RESTACT_QUOTA_STORAGE_BYTES` (a cap on the binary bytes each owner holds, durable and cluster-wide) if callers can upload binary values. Set `RESTACT_QUOTA_OBJECTS` (for example `10000`) when untrusted principals can write, and `RESTACT_QUOTA_VERBS` (for example `200`) when they or their agents can deploy verbs; without authentication every caller shares one count.
- [ ] Review the concurrency and time limits. `RESTACT_REQUEST_TIMEOUT_MS`, `RESTACT_MAX_INFLIGHT`, `RESTACT_MAX_INFLIGHT_BODY_BYTES` (the memory the host may spend on buffered request bodies), `RESTACT_MAX_INFLIGHT_RESPONSE_BYTES` (the memory it may spend on responses its clients have not read), `RESTACT_MAX_WASM_INFLIGHT`, `RESTACT_WORKER_TIMEOUT_MS`, and the per-verb ceilings `RESTACT_MAX_VERB_FUEL`, `RESTACT_MAX_VERB_MEMORY_MB`, `RESTACT_MAX_VERB_WALL_MS`. See [Limits](storage.md#limits-that-bound-storage-and-load).
- [ ] Anonymous shares. With authentication configured, unauthenticated requests hold at most half of `RESTACT_MAX_INFLIGHT` and half of `RESTACT_MAX_INFLIGHT_BODY_BYTES` (`RESTACT_MAX_INFLIGHT_ANONYMOUS`, `RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS`), so a flood of them cannot starve signed-in callers; past a share they get `429`. Raise a share, or set it `off`, only if most of your traffic is unauthenticated. `/healthz` and `/readyz` take neither a share nor a request permit, and concurrent `/readyz` calls share one store ping.
- [ ] Connection cap. `RESTACT_MAX_CONNECTIONS` (default 1024) bounds open connections to the main port, and a connection over it is reset at accept. Size it at least as large as `RESTACT_MAX_SSE_STREAMS` + `RESTACT_MAX_INFLIGHT` + the idle connections your proxy keeps open; the host warns at boot when it is lower than the first two. The host raises its open-file limit to fit the cap. If the hard limit is too low it lowers the cap to fit and warns at boot, so raise the hard limit (`LimitNOFILE=`, `docker run --ulimit nofile=`) rather than relying on the clamp. Memory: a full cap of slow request heads costs about 135 MiB ([Performance](performance.md#sizing)).
- [ ] Send buffer. `RESTACT_SEND_BUFFER_BYTES` (default 64 KiB) sets `SO_SNDBUF` on every accepted socket, so the kernel queues about 128 KiB for a client that stopped reading, not up to `net.ipv4.tcp_wmem`'s 4 MiB. Run the host behind a proxy on the same host or network: a client far from a directly exposed node downloads large bodies more slowly with a fixed buffer. Setting it `off` restores autotuning and the larger queue. Check that the boot line `send buffer: requested ..., kernel reports ...` shows the value you expect, and raise `net.core.wmem_max` if the host warns.
- [ ] Egress interlock. If you set `RESTACT_EGRESS_ALLOW`, the host also needs the secrets mount and `RESTACT_EGRESS_CONNECTOR_PREFIX` or it refuses to start. A loopback entry in the allowlist is fatal unless `RESTACT_EGRESS_ALLOW_LOOPBACK` is set; do not set that in production. Like `RESTACT_PG_ALLOW_PLAINTEXT`, it takes `1`, `true`, `on` or `yes` for on and `0`, `false`, `off` or `no` for off; any other value refuses boot. Set the `RESTACT_QUOTA_EGRESS_*` caps. See [Mediated egress](../configuration.md#mediated-egress) and [Troubleshooting](troubleshooting.md#egress-boot-refusals).

## Storage

- [ ] Durable store. Set `RESTACT_DATA_DIR` (a volume, writable by the server's user) or `RESTACT_DATABASE_URL`. Without either, every restart loses everything. See [Pick a store](storage.md#pick-a-store).
- [ ] PostgreSQL over TLS. Use `sslmode=verify-full` with a CA. Do not set `RESTACT_PG_ALLOW_PLAINTEXT` (it takes `1`, `true`, `on` or `yes` for on and `0`, `false`, `off` or `no` for off; any other value refuses boot).
- [ ] Postgres sizing for a cluster. `max_connections` at least N × (`RESTACT_PG_POOL_SIZE` + `RESTACT_PG_LOCK_POOL_SIZE` + a few), PgBouncer in session mode for large fleets. See [PostgreSQL active-active](storage.md#postgresql-active-active).
- [ ] Compile cache on local disk. Put `RESTACT_COMPILE_CACHE_DIR` on a local persistent volume with room for `RESTACT_COMPILE_CACHE_MAX_BYTES`, run one version and set the same value on hosts that share it, and watch the logs for the eviction line (`compile cache: removed ... least recently used entries`) and the read-only warning. See [Compile cache is read-only](troubleshooting.md#compile-cache-is-read-only).
- [ ] Caller identity. Decide `RESTACT_IDENTITY_DISCLOSE_REAL` before verbs store data: off gives verbs pairwise identifiers, and changing it later changes every stored identifier. Back up the identity key apart from checkpoints, which carry only its id; losing it changes every identifier. A store with data and no key refuses to boot until `restactd identity-key create` runs. See [Identity key](../configuration.md#identity-key) and [The identity key](storage.md#the-identity-key).
- [ ] Backups, and a tested restore. Filesystem: checkpoints copied off the machine. PostgreSQL: `pg_dump` or snapshots. See [Backup and restore](storage.md#backup-and-restore).

## Monitoring

- [ ] Probes. Liveness: `restactd healthcheck` through the probe listener (`RESTACT_PROBE_BIND`, which the image sets to `127.0.0.1:8081`), run as a Kubernetes `exec` probe or the image's `HEALTHCHECK`. The probe listener sits outside the connection cap, so a flood on the main port cannot fail liveness and get the node restarted. Readiness: `httpGet` `/readyz` on the main port, where a full node should fail and shed load. Do not use a `tcpSocket` probe: the kernel completes the handshake whether or not the host is accepting, so it stays green on a wedged host. Without the probe listener (`RESTACT_PROBE_BIND=off`, or a binary run outside the image with it unset), health checks on the main port are reset while the cap is full, and an orchestrator that restarts on a failed liveness check can restart a node that is only busy. See [Health and readiness](observability.md#health-and-readiness).
- [ ] Logs collected. Send stderr to your log system; set `RESTACT_LOG_FORMAT=json` for structured lines and `RESTACT_ACCESS_LOG=1` for an access record. See [Logs](observability.md#logs).
- [ ] Metrics and traces if you use OpenTelemetry: build with `--features otel` and point `OTEL_EXPORTER_OTLP_ENDPOINT` at a collector on your own network. See [OpenTelemetry](observability.md#opentelemetry).
- [ ] Alerts on `429` and `5xx` rates and `/readyz` failures, from your proxy or access log.

## Running behind a filtering proxy

A WAF, API gateway or proxy rule that inspects request bodies has to read them the way restactd does. A filter that reads them differently can allow something restactd then treats as a different request. Rely on such a filter only for decisions restactd does not make itself; authorization stays with restactd.

- **A data-plane write body carries a media type.** A non-empty `PUT` to `/v1/<object>` is JSON when its `Content-Type` is `application/json`, `text/json` or any `+json` type such as `application/ld+json`. Any other single `type/subtype` stores the bytes as an opaque value. The type is matched ignoring case and parameters. A non-empty body with no `Content-Type`, a blank or malformed one, or more than one `Content-Type` line is refused with `415` and writes nothing; a control character in the type gets `422`. The exception is a path that an `:update` accessor verb serves, its own or an ancestor's: the accessor receives the body unparsed and the media-type checks do not apply; the repeated-name check still runs first on a body with no type or a JSON type. Verb and management endpoints name their expected type in the [HTTP API reference](../http-api.md).
- **Idle timeouts.** The host closes a keep-alive connection that sends no request within `RESTACT_HEADER_READ_TIMEOUT_MS` (75 seconds by default). The proxy's idle timeout for upstream connections must be below that, or it will reuse a connection as the host closes it and return `502`s.
- **Per-client connection limits belong at the proxy.** Behind a proxy every connection comes from the proxy's address, so the host's connection cap is shared by all clients.
- **Request lines up to 64 KiB.** A verb deploy sends its metadata in the query string, so the proxy has to pass request lines up to 64 KiB, or deploys go to the host directly. In nginx that is `large_client_header_buffers 4 72k;` in the `server` block (nginx sets it per server, not per location, and a request line must fit one buffer). An AWS ALB limits the request line to 16 KiB and cannot be raised, so deploy around it.
- **Names and strings are compared after escape decoding.** A member name written with `\u` escapes is the same name as its plain spelling, so a rule that matches raw bytes sees something different from restactd.
- **A repeated member name is refused.** A JSON body the host parses that repeats a name in any object, at any depth, gets `400`. Do not depend on which copy a filter or another parser would pick.

Give the filter the same view of the request as the host: forward `Content-Type` unchanged, and do not rewrite or re-encode the body.

## Related

- [Security model](../architecture/security-model.md)
- [Troubleshooting](troubleshooting.md)
