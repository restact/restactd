# Observability

restactd writes logs, serves two health endpoints and can export traces, metrics and logs over OpenTelemetry.

## Logs

Collect both output streams. Log events go to stderr, one event per line. Most of the startup summary, including the `store:` and `auth:` lines, goes to stdout as plain text. Lines starting with `telemetry:`, `build:`, `quota:`, `compile cache:` or `warning:` go to stderr.

```text
telemetry: off (no OTEL_EXPORTER_OTLP_ENDPOINT)
restactd dev commit=2c46581a1b2c target=x86_64-unknown-linux-gnu profile=release features=none
store: filesystem (durable) at /var/lib/restact
auth: HS256 bearer tokens
…
REST:ACT host on http://127.0.0.1:8080
```

The first stdout line is the build: version, the commit it was built from (`unknown` when the build could not tell), target, profile and compiled features. `restactd --version` prints the same line and exits without starting anything, so quote it in bug reports. The same information is one `info` event on the `restact.boot` target, the stderr line that starts with `build:`. With `RESTACT_LOG_FORMAT=json` its parts are the fields `version`, `commit`, `triple` (the target), `profile` and `features`, and on a release build `js_runner` and `py_runner`, the hashes of the script runners it trusts.

Read the boot summary after every deployment: it states the store, the authentication mode, the quotas (`quota: fuel=off calls=3 storage_bytes=off objects=off window=lifetime`) and which optional surfaces are on. A `warning:` line there means the host started with a feature disabled, such as a missing runner component.

| Variable | Effect |
|---|---|
| `RESTACT_LOG` | A `tracing` filter directive such as `info`, `debug` or `restact.egress=debug`. The default admits restactd's own events at `info` and everything else at `warn`. |
| `RESTACT_LOG_FORMAT=json` | One JSON object per line with the keys `ts`, `level`, `target`, `trace_id`, `span_id`, `message` and `fields`. |
| `RESTACT_ACCESS_LOG=1` | One `access` line per data-plane request, collection listing, SSE subscribe, registration create and delete, token mint, grant endpoint, token exchange and MCP `tools/call`: method, path, subject and status. Object values are never logged. The [configuration reference](../configuration.md#observability) lists the exact coverage. |
| `RESTACT_ACCESS_LOG_INVOCATIONS=1` | With the access log on, also one line per verb invocation, with the `:verb` in the path. |

With `RESTACT_ACCESS_LOG_INVOCATIONS=1` also set, each invocation line records the method, path, subject and status. JSON mode puts them under `fields`. Neither format includes an error code. The example uses text mode.

```text
access method=GET path=/act/demo:run subject=alice status=405
```

The access log is the complete per-route record. Metric route labels fold into an overflow series when a host has very many distinct routes, and the access line does not.

When the connection cap is full, the host logs `warning: connection cap reached (RESTACT_MAX_CONNECTIONS=N): refused M connection(s) since the last report, K open` on the `restact.connections` target: the first refusal at once, then at most one line every 10 seconds. It names no client address. With `RESTACT_MAX_CONNECTIONS_PER_SOURCE` on, a connection reset because its source holds that many logs `warning: per-source connection share reached (RESTACT_MAX_CONNECTIONS_PER_SOURCE=N): refused M connection(s) since the last report` on the same target, throttled the same way and also naming no address. Header timeouts, send stalls and client resets log at debug on the same target.

Values that callers control (paths, subjects, error text from a verb) are escaped before they are logged, so one request cannot forge a second log line. The `secrets-audit:`, `secret-lookup:` and `egress-audit:` lines name the secrets they are about and never hold a value, so put nothing confidential in a secret's name. Verb `log` output is rate-limited per tenant and in total (`RESTACT_GUEST_LOG_RATE_PER_SEC`, `RESTACT_GUEST_LOG_BURST`, `RESTACT_GUEST_LOG_CEILING_PER_SEC`).

## Health and readiness

```sh
curl -i localhost:8080/healthz    # 200 ok
curl -i localhost:8080/readyz     # 200 ready
```

- `/healthz` answers `200` with `ok` as long as the process is serving HTTP. It checks nothing else. Use it as the liveness probe, through the probe listener when you have one (below).
- `/readyz` answers `200` with `ready` when the backing store responds. On PostgreSQL it runs `SELECT 1`; if the database is unreachable it answers `503` and logs a warning. Memory and filesystem stores are always ready. Use it as the readiness probe so a node that lost its database is taken out of rotation.

Both are exempt from the `RESTACT_ALLOWED_HOSTS` check, so a probe that addresses the container by IP works. The Docker image's built-in `HEALTHCHECK` runs `restactd healthcheck`, which requests `/healthz` on the probe listener.

`RESTACT_PROBE_BIND` (a loopback address and port, `127.0.0.1:8081` in the image, off by default) starts a second listener that serves only `/healthz` and `/readyz`. It has its own small connection limit and short deadlines and is outside `RESTACT_MAX_CONNECTIONS`, so liveness stays green while the main port is full. Readiness belongs on the main port: a node at its cap should fail it and shed load. The probe listener shows that the process answers, not that the main port is accepting. See [Production checklist](production.md#monitoring).

## OpenTelemetry

To export telemetry, build with the `otel` Cargo feature and set an endpoint. Without an endpoint, the host builds no exporter and opens no telemetry socket. The released `-full` images include the feature. The local `Dockerfile` has no build argument for `otel`, so exporting from a locally built image requires a custom build. To try it from source, run the following commands.

```sh
cargo build -p restactd --release --features otel
OTEL_EXPORTER_OTLP_ENDPOINT=http://otel-collector:4318 cargo run -p restactd --release --features otel
```

The host records its metrics only when it has a metrics endpoint. A program that [embeds the host](../building-applications.md) and installs its own global OpenTelemetry meter provider gets only the event subscriber gauge there, so set the endpoint to a collector to receive the rest.

With an endpoint set, a binary built without the feature says so on its first line: `telemetry: off (otel feature not compiled)`. With export on it prints, for example:

```text
telemetry: otlp http://otel-collector:4318 traces,metrics,logs sampler=1.0 enduser=raw export=ok
```

### Configuration

| Variable | Meaning |
|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | Base URL of an OTLP collector that accepts `http/json`. The host appends `/v1/traces`, `/v1/metrics` and `/v1/logs`. |
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, `…_METRICS_ENDPOINT`, `…_LOGS_ENDPOINT` | A full URL for one signal, used as given. |
| `OTEL_SDK_DISABLED=true` | Build no exporter, whatever else is set. |
| `OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES` | The exported resource. The host sets `service.version` to the version in its build line (`dev` for a build from a git checkout); a `service.version` in `OTEL_RESOURCE_ATTRIBUTES` replaces it. |
| `OTEL_TRACES_SAMPLER` | `always_on` (default), `always_off` or `traceidratio`. Any other value is a fatal startup error when an exporter would be built. |
| `OTEL_TRACES_SAMPLER_ARG` | The ratio for `traceidratio`, a number from 0 to 1. |

Rules the host enforces at startup, each as a `fatal:` line that names the variable:

- `OTEL_EXPORTER_OTLP_HEADERS` (and its per-signal forms) must not be set. Credentials for your telemetry backend belong on the collector, not on the host.
- An endpoint must be a plain `http://` or `https://` URL with no user name, password, query string or fragment.

`http://` endpoints are plaintext. Point them at a collector on your own network. `https://` is verified against the system CA certificates, so a slim container image needs `ca-certificates`. The standard `HTTP_PROXY`, `HTTPS_PROXY` and `NO_PROXY` variables apply. On shutdown the host flushes pending data and waits at most 2 seconds for the collector.

`RESTACT_LOG` controls stderr only. What is exported is fixed: the host's own spans and log records at `info` and above, and never output from verbs.

### Traces

The sampling decision is always made by the host. An incoming `traceparent` header from an authenticated caller becomes the parent of the request's trace; from an anonymous caller it is recorded as a link only, so an unauthenticated client cannot choose your trace ids.

| Span | Covers |
|---|---|
| `http.server` | One HTTP request. |
| `restact.auth` | Resolving the caller's identity. |
| `restact.policy` | An authorization decision. |
| `restact.invoke` | A verb invocation, including composed calls. |
| `restact.worker` | A process-isolation worker. |
| `restact.store.op` | A store operation, labeled with the backend. |
| `restact.verb.deploy`, `restact.verb.property`, `restact.verb.rollback` | Management writes. |
| `restact.object.delete` | An object delete and its cascade. |
| `restact.egress.call` | A mediated outbound call. |
| `restact.schedule.fire`, `restact.subscription.deliver` | Timer and subscription work. |
| `restact.async.continuation` | The background part of a `202` request; linked to the request that started it. |
| `restact.mcp.call_tool` | A tool call through the `/mcp` facet. The caller is resolved before it, in a `restact.auth` span beside it. |

Spans carry the caller's subject as `enduser.id`.

### Metrics

Metrics are exported on the same endpoint settings. None of them carries a subject or a concrete object path.

<!-- metrics-table:begin -->
| Instrument | Type | Unit | Labels | Use it to watch |
|---|---|---|---|---|
| `http.server.request.duration` | histogram | `s` | `http.request.method`, `http.route` (optional), `http.response.status_code`, `url.scheme` | Latency of HTTP requests. |
| `http.server.active_requests` | up-down-counter | none | `http.request.method`, `url.scheme` | HTTP requests in progress. |
| `restact.invoke.duration` | histogram | `s` | `restact.verb.route`, `restact.verb.kind`, `restact.verb.tier`, `restact.invoke.outcome`, `restact.caller.kind` | Latency of verb invocations. |
| `restact.invoke.fuel` | histogram | `{fuel}` | `restact.verb.route`, `restact.verb.kind` | Compute an invocation used, counted once for the whole call tree. |
| `restact.invoke.inflight` | up-down-counter | none | `restact.isolation` | Calls holding one of the host's execution slots. |
| `restact.worker.spawn.duration` | histogram | `s` | `restact.worker.exit` | Time of one worker run, the verb's own work included. Process isolation only. |
| `restact.store.op.duration` | histogram | `s` | `restact.store.backend`, `restact.store.op`, `restact.store.outcome` | Latency of object reads, writes, deletes and listings in the store. A verb's reads of one object are not timed. |
| `restact.events.subscribers` | gauge | none | none | Live event subscriptions. |
| `restact.events.published` | counter | none | `restact.events.topic_class` | Events published. |
| `restact.events.dropped` | counter | none | `restact.events.topic_class` | Events a slow subscriber missed. |
| `restact.schedule.fired` | counter | none | `restact.schedule.outcome` | Schedule firings. Subscription deliveries are not counted. |
| `restact.verb.lifecycle` | counter | none | `restact.verb.lifecycle.op`, `restact.verb.lifecycle.outcome`, `restact.caller.kind`, `restact.verb.route` | Management operations on verbs. |
| `restact.egress.calls` | counter | none | `restact.egress.outcome`, `restact.egress.status_class` (optional) | Mediated outbound calls. |
| `restact.egress.duration` | histogram | `s` | `restact.egress.outcome`, `restact.egress.status_class` (optional) | Latency of mediated outbound calls. |
| `restact.egress.bytes` | counter | none | `restact.egress.direction` | Bytes sent and received by mediated outbound calls. |
| `restact.llm.calls` | counter | none | `restact.llm.outcome`, `restact.llm.provider` (optional) | Calls to configured model connectors. |
| `restact.llm.tokens` | counter | none | `restact.llm.outcome`, `restact.llm.direction`, `restact.llm.provider` | Tokens the model provider reported. |
| `restact.auth.decisions` | counter | none | `restact.auth.mechanism` (optional), `restact.auth.outcome` | Authentication outcomes. A request without a credential is not counted. |
| `restact.policy.decisions` | counter | none | `restact.policy.decision`, `restact.policy.reason` (optional) | Authorization decisions, including those on the data plane. |
| `restact.guest.log.dropped` | counter | none | `restact.guest.log.reason` | Verb log lines dropped by the log limits. |
| `restact.store.blob.reclaimed` | counter | none | `restact.store.backend`, `restact.store.blob.path` | Binary values freed because nothing references them any more. |
| `restact.store.blob.reclaimed_bytes` | counter | none | `restact.store.backend`, `restact.store.blob.path` | Bytes of the binary values freed. |
| `restact.webhook.deliveries` | counter | none | `scheme`, `outcome`, `reason` | Webhook deliveries, except those the blocking-read limiter refused. |
| `restact.webhook.audit.dropped` | counter | none | `reason` | Audit lines of refused deliveries that the rate limit withheld. |
<!-- metrics-table:end -->

[`metrics.json`](metrics.json) holds the same list, with the histogram buckets and the values of each label that has a fixed set. A label marked optional is not on every point.

PostgreSQL frees a blob on an overwrite or delete in a database trigger, which `restact.store.blob.reclaimed` and `.reclaimed_bytes` do not count. Under `RESTACT_ISOLATION=process` a reclaim that happens inside a worker is not counted either, because workers build no exporter; the parent's release after it reaps the worker is counted.

The three instruments that carry a verb route label stop adding new label sets after 500; further sets fold into one point with `otel.metric.overflow=true`. Use the access log for per-route accounting on a host with many routes.

## Webhook deliveries

A host that verifies webhook deliveries ([Receive signed webhooks](../guides/webhooks.md)) writes one `warn` line for each refusal on the `restact.webhook.audit` log target, and counts deliveries. No line carries the signature, the key, the key's length or the content, and the route is escaped like any other caller-controlled value.

```text
webhook-audit: reason=mismatch scheme=github route=github/acme:recv
webhook-audit: reason=guard-full scheme=github route=github/acme:recv scope=owner
webhook-audit: outcome=unknown scheme=github route=github/acme:recv
```

A refusal carries one `reason` from a closed set: `too-large`, `wrong-route`, `missing-header`, `malformed-header`, `stale-timestamp`, `future-timestamp`, `mismatch`, `not-bound`, `secret-denied`, `secret-unavailable`, `key-too-short`, `owner-changed`, `replay`, `in-flight`, `guard-full`, `quota` and `rate-limited`. `guard-full` adds `scope=owner` or `scope=host` when the replay guard is full; with no `scope` it is a transient refusal that carries `Retry-After: 1`: the node's claim capacity, or a replay guard that could not record the delivery (its database did not answer, its log could not be written, or the system gave no random bytes). `replay` and `in-flight` are a delivery that lost its start to a claim held by an earlier delivery, possibly on another node. `rate-limited` is a second key load for one owner while another runs, withheld to protect the secrets backend. The [troubleshooting page](troubleshooting.md#webhook-deliveries-fail) maps each reason to a fix.

If the blocking-read limiter refuses a delivery (`503` or `429` before the signature check), the host writes no audit line and excludes it from `restact.webhook.deliveries`. Look for it in the invocation access log (`RESTACT_ACCESS_LOG_INVOCATIONS`) or tracing if enabled.

After the signature check, an audit line can carry an `outcome` instead of a refusal reason.

- `outcome=released` means the verb failed, returned status `400` or higher, or the host refused the call after checking the signature. The host frees the claim, so a resend runs again.
- `outcome=unknown` means the worker was lost or the store failed during commit. The verb may have committed, so the host keeps the claim and treats a resend as a replay to avoid running the verb twice.

An accepted delivery writes no audit line.

Lines for the reasons any sender can trigger without a valid signature (`too-large`, `wrong-route`, `missing-header`, `malformed-header`, `stale-timestamp` and `future-timestamp`) are limited to 20 per 60 seconds for each reason. The rest are written as they happen. When an owner's share of the replay guard reaches 80%, the host writes `webhook-audit: reason=guard-near-full owner=<tag> count=N cap=N`, once for each time it crosses, where the tag is the first four bytes, in hex, of an opaque owner tag. A holder that finds its claim gone writes `webhook-audit: reason=claim-lost op=accept` or `op=release`.

`restact.webhook.deliveries` counts deliveries, except those the blocking-read limiter refused. Its `outcome` is `accepted`, `refused`, `released` or `unknown`, and its `reason` is `none` when there is no refusal. It has no route label, so its size stays fixed. `restact.webhook.audit.dropped` counts the audit lines the rate limit withheld, by `reason`. A climbing value means someone is sending unsigned or malformed requests faster than the log shows.

## Metering signals

Each invocation is metered for fuel (compute), wall-clock time, memory and call count. These are enforced limits that also show up as status codes:

| Signal | Status | `restact_code` |
|---|---|---|
| Per-verb fuel exhausted | `429` | `cpu-budget` |
| Per-tenant call, fuel or storage quota exhausted | `429` | `quota` |
| Wall-clock deadline | `504` | `timeout` |
| Memory limit | `507` | `memory-limit` |
| Composition depth, fan-out or cycle | `508` | `composition-cycle` |

Count `429`, `504` and `507` responses in your proxy or from the access log to see which tenants hit limits; the `restact_code` is in the response body, not in the access line. See [Troubleshooting](troubleshooting.md#budget-exhaustion) for what each means and how to raise it.

## What to alert on

- `/readyz` failing for more than a few probe intervals.
- The `connection cap reached` warning repeating: the node is at `RESTACT_MAX_CONNECTIONS`, from load, slow clients or a flood. The `per-source connection share reached` warning repeating: one source holds its whole share (a flood from one address), or a proxy sits in front of a host where the share should be off.
- A rising rate of `5xx` (a verb that runs past its wall-clock limit counts here, as a `504`), and of `429` with `restact_code: quota`.
- `restact.events.dropped` above zero, and `restact.guest.log.dropped` climbing.
- `restact.store.op.duration` and `restact.worker.spawn.duration` p99.
- `restact.webhook.deliveries` with `outcome=unknown`, which marks a delivery the host could not prove committed, and a `webhook-audit: reason=guard-near-full` line, which comes before an owner's routes start answering `503`.
- On PostgreSQL, the log line `restact.pg.quota read_failed fail_open=true`: quota enforcement is degraded while the database errors.

## Related

- [Production checklist](production.md)
- [Configuration reference](../configuration.md#observability)
