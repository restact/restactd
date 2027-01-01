# Production checklist

restactd is [pre-1.0](../project/status.md) and hasn’t had an independent
security audit. Review the [security model](../architecture/security-model.md)
and [known limits](../project/limits.md) against the code and data you plan to
host. Use the [configuration reference](../configuration.md) for defaults and
the [checks before rollout](#verify-before-rollout) to test the resulting service.

## Choose a deployment

- **Local evaluation.** Keep an unauthenticated server on loopback. Everyone
  who can reach it shares the `anonymous` identity and can change the example’s
  code and data.
- **One server with durable data.** Use a [filesystem store](storage.md#filesystem)
  with one server per directory, or PostgreSQL. Plan backups before taking writes.
- **Several servers.** Use [PostgreSQL](storage.md#postgresql-active-active)
  and match authentication and object binding settings across nodes. Outbound
  call quotas apply separately on each node.

For either shared deployment, configure authentication and TLS. When tenants
can upload code and don’t trust each other, use
[process isolation](storage.md#pick-an-executor). It requires a durable store.
A separate process still has access to that store and its credentials.

## Version

- [ ] Pin what you run. Deploy an exact release (`VERSION` from a release archive, or a container image by digest such as `ghcr.io/restact/restactd@sha256:<digest>`), not `latest`. Verify the download against `checksums.txt` first. See [Install](../start/install.md) and [Released images](docker.md#released-images).
- [ ] Run `restactd --version` to check the version, commit and any runner hashes pinned by the release build. It prints the same build line you see first at startup, then exits without starting the server.

## Network and identity

- [ ] Bind deliberately. `RESTACT_BIND` defaults to `127.0.0.1:8080`. Set `0.0.0.0:8080` (the Docker image already does) only with authentication configured; without it the host refuses to start. See [Run with Docker](docker.md#run-it).
- [ ] List the host names clients use. A non-loopback bind makes `RESTACT_ALLOWED_HOSTS` mandatory; without it the host refuses to start. It also needs authentication: with none, the host refuses to start unless `RESTACT_ALLOW_UNAUTHENTICATED_BIND` is set, and production never sets it. List exactly the public name and any in-network service name. Avoid `*` unless the proxy in front pins the `Host` header. See [Allowed host names](docker.md#allowed-host-names).
- [ ] If `RESTACT_MCP` runs behind a TLS proxy, set `RESTACT_PUBLIC_ORIGIN` to the origin clients use, such as `https://restact.example.com`. The `/mcp` facet then uses that origin in blob resource URIs in place of `http://` and the internal `Host`. This setting does not affect which hosts the server accepts or which requests count as same-origin. Include the public name in `RESTACT_ALLOWED_HOSTS` too.
- [ ] Terminate TLS in front. restactd speaks plain HTTP. Put a reverse proxy or load balancer in front that serves HTTPS and forwards the public `Host`. The [single-node Compose example](docker.md#a-single-node-deployment) uses Caddy.
- [ ] Enable at least one [authentication method](../configuration.md#authentication--authorization). With authentication configured, anonymous callers get `401` for deploys, verb management writes and direct object writes. They can still read public data and invoke public verbs, including actions. A public action can change [seeded objects](../seeding.md#what-the-host-does) for them only where the seed entry's `write` list says `public`.
- [ ] If using HS256, set `RESTACT_JWT_SECRET` to a random secret of at least 32 bytes. A blank or shorter value prevents startup.
- [ ] If using OIDC, set `RESTACT_OIDC_ISSUER`, `RESTACT_OIDC_JWKS_URL` and `RESTACT_OIDC_AUDIENCE` together. Missing or blank values prevent startup. Confirm the startup message `auth: OIDC/JWKS verification enabled …`. Use HTTPS for the JWKS URL. The host accepts plain HTTP only on loopback.
- [ ] If your provider does not send roles in `roles` and groups in `groups`, set `RESTACT_OIDC_ROLES_CLAIM` and `RESTACT_OIDC_GROUPS_CLAIM`. Name claims that users cannot edit. Sign in once and check the log for a line that starts with either variable.
- [ ] For OIDC, allow outbound HTTPS to the host and port in `RESTACT_OIDC_JWKS_URL` (usually port 443). The issuer may use a different host. If a refresh fails, cached keys can still verify tokens. Tokens that need an unavailable key get `401`.
- [ ] If a filtering proxy inspects request bodies, make it read them as restactd does. See [Running behind a filtering proxy](#running-behind-a-filtering-proxy).
- [ ] Use a trusted identity header only behind its proxy. `RESTACT_TRUSTED_IDENTITY_HEADER` takes the header's value at face value with no signature check. Enable it only when restactd is reachable exclusively through the proxy that sets the header and strips any client-supplied copy of it and of every roles, groups or scopes header restactd trusts. Setting a roles, groups or scopes header without the identity header prevents startup. Prefer OIDC where you can. See [Trusted-header mode](../configuration.md#authentication--authorization).
- [ ] One identity source per subject namespace. If you enable both HS256 and OIDC, make sure their subjects cannot collide: they share one flat namespace.
- [ ] CORS only if browsers call the API. `RESTACT_CORS_ALLOW_ORIGIN` is unset by default (same-origin only). Name exact origins; avoid `*`.

## Who can define and reach what

- [ ] Object binding. On a host where more than one principal deploys verbs, leave `RESTACT_OBJECT_BINDING` at its default `strict`. Create the collection roots your wildcard-bound verbs use, with credentials, before users arrive. See [Who may define a verb where](../configuration.md#who-may-define-a-verb-where).
- [ ] To restrict who can create objects or register schedules and subscriptions, set `RESTACT_CREATION_ALLOW` and `RESTACT_REGISTRATION_ALLOW` consistently across nodes. Neither setting imposes a limit when unset. If an owner's `runs_as=owner` verbs, hooks or firings create objects, give that owner a `sub:` entry. A role, group, scope or claim entry won't admit them. See [Who owns a new object](../concepts/identity-and-authority.md#who-owns-a-new-object).
- [ ] Decide whose code may act for your users. If untrusted accounts can deploy verbs, set `RESTACT_TRUSTED_AUTHORS` to the accounts that deploy your application, for example `sub:ci,seeded`. Use the same value on every node. If you leave it unset, any verb a user calls runs with that user's permissions. See [Trusted authors](../concepts/identity-and-authority.md#trusted-authors).
- [ ] Set access rules on the data itself. By default, only an object’s owner can read, write or delete it, and an object that `anonymous` owns is readable by everyone. The first writer owns the object. Use `$policy` to share it and per-property access rules to protect single properties. [An accessor alone cannot protect data](../guides/object-data.md#accessor-verbs-and-privacy).
- [ ] Review verb policies. A new verb is private by default. Check who can run and replace it, especially when it uses [`runs_as=owner`](../concepts/identity-and-authority.md#running-as-the-owner) or runs as a lifecycle hook. The identity that triggers the work can differ from the one that writes the data.
- [ ] Keep the admin routes narrow. `POST /admin/reset`, `/admin/checkpoint` and `/admin/reown` do not exist until you name who may call them. Name a dedicated operator subject (`sub:ops-1`), never `public`, on an exposed host.
- [ ] Know how you will stop one person. [`restactd subject refuse <name>`](storage.md#refuse-a-subject) needs a shell in the container or access to the database, so try it once before you need it.
- [ ] Scripting tiers. The JavaScript and Python tiers are on when their runner components are present. Remove the runner (or build the image with `make docker-build-core`) if you do not want callers to upload source verbs. Pin a runner's hash with `RESTACT_JS_RUNNER_SHA` or `RESTACT_PY_RUNNER_SHA` so the host refuses a swapped file. Name the tiers your deployment needs in `RESTACT_REQUIRE_SCRIPT_TIERS`, so a server that cannot load one refuses to start.

## Isolation and limits

- [ ] Process isolation for shared hosts. Set `RESTACT_ISOLATION=process` when untrusted tenants share the host. It needs a durable store, and a Linux kernel with Landlock (5.13 or newer): without it the host refuses to start unless `RESTACT_WORKER_CONFINEMENT` is `best-effort` or `off`. See [Pick an executor](storage.md#pick-an-executor). What a call costs as the deployment grows is in the [envelope](performance.md#process-isolation-envelope). The serving process and its workers are then non-dumpable on Linux, which keeps an escaped worker from reading the parent's environment and memory, or a sibling worker's request; it also means no core dump, and gdb or perf cannot attach. Set `RESTACT_PARENT_DUMPABLE=1` only to debug, and unset it afterwards. Start the host under a supervisor that stops it by pid, since `lsof` and `ss -p` cannot find it.
- [ ] Quotas with a window. Set `RESTACT_QUOTA_FUEL` and `RESTACT_QUOTA_CALLS`, and `RESTACT_QUOTA_WINDOW_SECS` (for example `86400`) so the caps reset. Without the window they are lifetime totals. Add `RESTACT_QUOTA_STORAGE_BYTES` (a cap on the binary bytes each owner holds, durable and cluster-wide) if callers can upload binary values. Set `RESTACT_QUOTA_OBJECTS` (for example `10000`) when untrusted principals can write, and `RESTACT_QUOTA_VERBS` (for example `200`) when they or their agents can deploy verbs; without authentication every caller shares one count.
- [ ] Review the concurrency and time limits. `RESTACT_REQUEST_TIMEOUT_MS`, `RESTACT_MAX_INFLIGHT`, `RESTACT_MAX_INFLIGHT_BODY_BYTES` (the memory the host may spend on buffered request bodies), `RESTACT_MAX_INFLIGHT_RESPONSE_BYTES` (the memory it may spend on responses its clients have not read), `RESTACT_MAX_BLOCKING_READS` (concurrent listing, discovery, subscribe-gate, registration and webhook pre-signature store reads), `RESTACT_MAX_WASM_INFLIGHT`, `RESTACT_WORKER_TIMEOUT_MS`, and the per-verb ceilings `RESTACT_MAX_VERB_FUEL`, `RESTACT_MAX_VERB_MEMORY_MB`, `RESTACT_MAX_VERB_WALL_MS`. See [Limits](storage.md#limits-that-bound-storage-and-load).
- [ ] Anonymous shares. With authentication configured, unauthenticated requests hold at most half of `RESTACT_MAX_INFLIGHT`, half of `RESTACT_MAX_INFLIGHT_BODY_BYTES`, half of `RESTACT_MAX_BLOCKING_READS` and half of `RESTACT_MAX_SSE_STREAMS` (`RESTACT_MAX_INFLIGHT_ANONYMOUS`, `RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS`, `RESTACT_MAX_BLOCKING_READS_ANONYMOUS`, `RESTACT_MAX_SSE_STREAMS_ANONYMOUS`), so a flood of them cannot starve signed-in callers; past a share they get `429`. Raise a share, or set it `off`, only if most of your traffic is unauthenticated. One signed-in account holds at most a quarter of the event streams (`RESTACT_MAX_SSE_STREAMS_PER_PRINCIPAL`); raise that for a gateway that opens streams for many users under one account. `/healthz` and `/readyz` take neither a share nor a request permit, and concurrent `/readyz` calls share one store ping.
- [ ] Connection cap. `RESTACT_MAX_CONNECTIONS` (default 1024) bounds open connections to the main port, and a connection over it is reset at accept. Size it at least as large as `RESTACT_MAX_SSE_STREAMS` + `RESTACT_MAX_INFLIGHT` + the idle connections your proxy keeps open; the host warns at boot when it is lower than the first two. The host raises its open-file limit to fit the cap. If the hard limit is too low it lowers the cap to fit and warns at boot, so raise the hard limit (`LimitNOFILE=`, `docker run --ulimit nofile=`) rather than relying on the clamp. On a host that clients reach directly, `RESTACT_MAX_CONNECTIONS_PER_SOURCE` limits how many of those connections one client address can hold; behind a proxy leave it off, because every connection then comes from the proxy. Memory: a full cap of slow request heads costs about 135 MiB ([Performance](performance.md#sizing)).
- [ ] Stop grace period. A stopping host waits up to `RESTACT_REQUEST_TIMEOUT_MS` plus 5 seconds for requests in progress and accepted asynchronous operations (65 seconds by default), longer than Docker (10 seconds) and Kubernetes (30 seconds) wait before they kill it. Set theirs above it: see [Stop a host](docker.md#stop-a-host).
- [ ] Send buffer. `RESTACT_SEND_BUFFER_BYTES` (default 64 KiB) sets `SO_SNDBUF` on every accepted socket, so the kernel queues about 128 KiB for a client that stopped reading, not up to `net.ipv4.tcp_wmem`'s 4 MiB. Run the host behind a proxy on the same host or network: a client far from a directly exposed node downloads large bodies more slowly with a fixed buffer. Setting it `off` restores autotuning and the larger queue. Check that the boot line `send buffer: requested ..., kernel reports ...` shows the value you expect, and raise `net.core.wmem_max` if the host warns.
- [ ] Egress interlock. If you set `RESTACT_EGRESS_ALLOW`, the host also needs `RESTACT_SECRETS_URL` and `RESTACT_EGRESS_CONNECTOR_PREFIX` or it refuses to start. Keep connectors under that prefix: no verb can create, change or delete an object there. A loopback entry in the allowlist is fatal unless `RESTACT_EGRESS_ALLOW_LOOPBACK` is set; do not set that in production. Like `RESTACT_PG_ALLOW_PLAINTEXT`, it takes `1`, `true`, `on` or `yes` for on and `0`, `false`, `off` or `no` for off; any other value refuses boot. Set the `RESTACT_QUOTA_EGRESS_*` caps. See [Mediated egress](../configuration.md#mediated-egress) and [Troubleshooting](troubleshooting.md#egress-boot-refusals).

## Storage

- [ ] Durable store. Set `RESTACT_DATA_DIR` (a volume, writable by the server's user) or `RESTACT_DATABASE_URL`. Without either, every restart loses everything. See [Pick a store](storage.md#pick-a-store).
- [ ] PostgreSQL over TLS. Use `sslmode=verify-full` with a CA. Do not set `RESTACT_PG_ALLOW_PLAINTEXT` (it takes `1`, `true`, `on` or `yes` for on and `0`, `false`, `off` or `no` for off; any other value refuses boot).
- [ ] Postgres sizing for a cluster. `max_connections` at least N × (`RESTACT_PG_POOL_SIZE` + `RESTACT_PG_LOCK_POOL_SIZE` + a few), PgBouncer in session mode for large fleets. See [PostgreSQL active-active](storage.md#postgresql-active-active).
- [ ] Compile cache on local disk. Put `RESTACT_COMPILE_CACHE_DIR` on a local persistent volume with room for `RESTACT_COMPILE_CACHE_MAX_BYTES`, run one version and set the same value on hosts that share it, and watch the logs for the eviction line (`compile cache: removed ... least recently used entries`) and the read-only warning. See [Compile cache is read-only](troubleshooting.md#compile-cache-is-read-only).
- [ ] Caller identity. Decide `RESTACT_IDENTITY_DISCLOSE_REAL` before verbs store data: off gives verbs pairwise identifiers, and changing it later changes every stored identifier, and a host refuses to boot when the setting disagrees with the mode the store recorded. Back up the identity key apart from checkpoints, which carry only its id; losing it changes every identifier. A store with data and no key refuses to boot until `restactd identity-key create` runs. See [Identity key](../configuration.md#identity-key) and [The identity key](storage.md#the-identity-key).
- [ ] Secrets. With `RESTACT_SECRETS_URL` set, configure authentication, use OpenBao when you run more than one node (a secrets file is for one), back up the secrets backend together with the store, and check the [proxy rules](#running-behind-a-filtering-proxy) for `/secrets`. See [What a snapshot leaves out](storage.md#what-a-snapshot-leaves-out).
- [ ] Test restoring a backup. For the filesystem store, copy checkpoints off the machine. For PostgreSQL, use `pg_dump` or snapshots. See [Backup and restore](storage.md#backup-and-restore).

## Monitoring

- [ ] For liveness, run `restactd healthcheck` through the probe listener (`RESTACT_PROBE_BIND`, set to `127.0.0.1:8081` in the image) as a Kubernetes `exec` probe or the image's `HEALTHCHECK`. The listener sits outside the connection cap, so a flood on the main port won't trigger a restart.
- [ ] For readiness, use `httpGet` on `/readyz` on the main port so a full node fails the check and sheds load. Do not use a `tcpSocket` probe. The kernel can complete the handshake even when the host has stopped accepting connections.
- [ ] Check where liveness probes go if you disable the probe listener (`RESTACT_PROBE_BIND=off`) or run the binary outside the image with the variable unset. At the connection cap the main port resets health checks, so an orchestrator that restarts on failed liveness can restart a busy node. See [Health and readiness](observability.md#health-and-readiness).
- [ ] Send stderr to your log system. Set `RESTACT_LOG_FORMAT=json` for structured lines and `RESTACT_ACCESS_LOG=1` for an access record. See [Logs](observability.md#logs).
- [ ] If you use OpenTelemetry for metrics and traces, build with `--features otel` and point `OTEL_EXPORTER_OTLP_ENDPOINT` at a collector on your own network. See [OpenTelemetry](observability.md#opentelemetry).
- [ ] Set alerts for `429` and `5xx` rates and `/readyz` failures using your proxy or access log.

## Verify before rollout

Test a staging deployment through the same proxy and identity provider your
clients will use. Use disposable records and two test accounts.

- [ ] Check `GET /readyz` on the main port of each node. Expect `200` and `ready`. A successful `/healthz` alone only tells you the process can serve HTTP.
- [ ] Request `GET /.well-known/restact` through the public URL. Check `service.objectBinding`, `service.acceptedSourceLanguages` and [feature flags](../reference/features.md) against your intended settings.
- [ ] Try a direct `PUT` of a new test object without credentials. Expect `401` from restactd, or rejection at your authenticating proxy. Verify that the object was never created.
- [ ] As the first user, create an object with an owner-only read policy. Check that the second user gets `404` on a direct read and can’t see the object in a listing or a query running as that user. [One verb, two callers](../guides/caller-walkthrough.md) demonstrates these checks locally.
- [ ] [Restore a backup](storage.md#backup-and-restore) in isolation and repeat the access checks. Verify that the expected verbs and policies survived alongside the data.

## Running behind a filtering proxy

A WAF, API gateway or proxy rule that inspects request bodies has to read them the way restactd does. A filter that reads them differently can allow something restactd then treats as a different request. Rely on such a filter only for decisions restactd does not make itself; authorization stays with restactd.

- **A data-plane write body carries a media type.** A non-empty `PUT` to `/act/<object>` is JSON when its `Content-Type` is `application/json`, `text/json` or any `+json` type such as `application/ld+json`. Any other single `type/subtype` stores the bytes as an opaque value. The type is matched ignoring case and parameters. A non-empty body with no `Content-Type`, a blank or malformed one, or more than one `Content-Type` line is refused with `415` and writes nothing; a control character in the type gets `422`. The exception is a path that an `:update` accessor verb serves, its own or an ancestor's: the accessor receives the body unparsed and the media-type checks do not apply; the repeated-name check still runs first on a body with no type or a JSON type. Verb and management endpoints name their expected type in the [HTTP API reference](../http-api.md).
- **Idle timeouts.** The host closes a keep-alive connection that sends no request within `RESTACT_HEADER_READ_TIMEOUT_MS` (75 seconds by default). The proxy's idle timeout for upstream connections must be below that, or it will reuse a connection as the host closes it and return `502`s.
- **Per-client connection limits belong at the proxy.** Behind a proxy every connection comes from the proxy's address, so the host's connection cap is shared by all clients.
- **Request lines up to 64 KiB.** A verb deploy sends its metadata in the query string, so the proxy has to pass request lines up to 64 KiB, or deploys go to the host directly. In nginx that is `large_client_header_buffers 4 72k;` in the `server` block (nginx sets it per server, not per location, and a request line must fit one buffer). An AWS ALB limits the request line to 16 KiB and cannot be raised, so deploy around it.
- **Secrets have their own path.** With `RESTACT_SECRETS_URL` set, a proxy that forwards only listed paths has to forward `/secrets` and `/secrets/*` too. A `PUT` there carries a credential, so the proxy must not log the body or write it to disk. nginx writes a body larger than its buffer to a temporary file unless you turn that off. It also turns a strong `ETag` into a weak one when it compresses the answer, and `If-Match` then never matches. Caddy's `reverse_proxy` does neither unless you add `encode` or request buffering.

  ```nginx
  location ~ ^/secrets(/|$) {
      # First repeat every proxy_set_header and auth_request line that applies to /act.
      proxy_pass http://restactd:8080;
      proxy_http_version 1.1;        # the default before nginx 1.29.7 is 1.0, which buffers a chunked body regardless of the next line
      proxy_request_buffering off;   # or a client_body_buffer_size as large as client_max_body_size
      gzip off;
  }
  ```

  The first comment matters for security. nginx passes nothing from one `location` to another, and a location with a `proxy_set_header` line of its own ignores those of the `server` block. If the line that sets `RESTACT_TRUSTED_IDENTITY_HEADER` or the `auth_request` is missing here, a client can name itself on `/secrets`.

- **Names and strings are compared after escape decoding.** A member name written with `\u` escapes is the same name as its plain spelling, so a rule that matches raw bytes sees something different from restactd.
- **A repeated member name is refused.** A JSON body the host parses that repeats a name in any object, at any depth, gets `400`. Do not depend on which copy a filter or another parser would pick. A member named `$serde_json::private::RawValue` (a name serde_json reserves) is refused `400` the same way in every JSON body the host parses, including `POST /mcp`.

Give the filter the same view of the request as the host: forward `Content-Type` unchanged, and do not rewrite or re-encode the body.

## Related

- [Security model](../architecture/security-model.md) and [Limits](../project/limits.md)
- [Install](../start/install.md), [Docker](docker.md) and [Storage](storage.md)
- [Reporting a vulnerability](../../SECURITY.md)
- [Troubleshooting](troubleshooting.md)
