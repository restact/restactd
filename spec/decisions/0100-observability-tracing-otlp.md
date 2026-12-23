---
status: accepted
amends: [22, 28]
summary: >-
  The host's diagnostics are `tracing` events and spans; OpenTelemetry is only an exporter, behind an off-by-default `otel` feature that exports nothing without an endpoint. Stderr grammars stay byte-identical. Telemetry is never the system of record. Guest logs are escaped and rate-limited, the access log escaped; metrics carry a fixed cardinality budget. No discovery token, route or WIT change.
---
# ADR-0100 — Observability for the reference host: `tracing` in, OTLP out

Amended by [ADR-0151](0151-blob-reference-counting-and-reclamation.md): two blob reclaim counters and the `restact.store.blob.path` label.

Amended by [ADR-0212](0212-mcp-facet-failed-credential-is-http-401.md): in D4's note on the `/mcp` facet, `restact.auth` is a child of `http.server`, not of `restact.mcp.call_tool` (amended 2026-12-22).

Amended by [ADR-0214](0214-failure-detail-for-code-writers.md): in D3, the stderr layer drops `rmcp`'s `trace` lines whatever `RESTACT_LOG` says (amended 2026-12-22).

*Stage labels in code comments (`B.n`, `C.7a`, `C.7b`, `C.9`, `C.10`) name build stages, not decisions; the rules they cite are the D-sections below.*

**Feature token: none, by design.** A discovery token advertises something a client can use. This
record adds no route (there is deliberately no `/metrics`), media type, WIT change or request/response
field. A conforming client cannot tell a telemetry-enabled host from one that is not, and MUST NOT be
able to: nothing in a client's behaviour may depend on whether the operator is watching. A token would
also disclose the operator's monitoring posture to every anonymous caller, because discovery computes
tokens from live state. The one foreseen client-observable artefact is the phase-3 `Server-Timing:
trace` header (D11); a later phase that makes client behaviour depend on it files its own token.

**Configuration surface.** `RESTACT_LOG`, `RESTACT_LOG_FORMAT` (D3); `RESTACT_GUEST_LOG_CEILING_PER_SEC`
/ `_RATE_PER_SEC` / `_BURST` / `_MAX_BYTES` (D6); `RESTACT_ACCESS_LOG_INVOCATIONS` (D10); the `otel`
Cargo feature (D1, off by default); honoured `OTEL_*`: `OTEL_EXPORTER_OTLP_ENDPOINT` (and the
per-signal `_{TRACES,METRICS,LOGS}_ENDPOINT`), `OTEL_SDK_DISABLED`, `OTEL_TRACES_SAMPLER`,
`OTEL_TRACES_SAMPLER_ARG`, `OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES`. Refused at boot when an
exporter would be built: every `OTEL_EXPORTER_OTLP_*HEADERS`, `*CERTIFICATE`, `*CLIENT_CERTIFICATE` and
`*CLIENT_KEY` spelling (D2, D12). Operator reference: [`docs/configuration.md`](../../docs/configuration.md) §Observability.

## Context

[ADR-0022](0022-review-hardening-decisions.md) deferred "structured logging/metrics". `/readyz`
shipped; structured logging and metrics did not. Before this ADR the host had:

- no `tracing`/`log` crate: `eprintln!` was the only diagnostic channel; no request id, no
  `traceparent` handling, no metrics (so ADR-0015's "budgets are reported, not gated" reported into a
  log nobody graphs);
- an access log (`RESTACT_ACCESS_LOG`, ADR-0028) that interpolated `path` and `subject` raw, so a
  caller with a crafted object path forged a second stderr line (including `warning:` or
  `egress-audit:`), and that never fired for a verb invocation;
- a guest log (`host.log`) whose WIT-promised per-tenant rate limit did not exist and whose message
  was unescaped: a verb could forge `notice:`/`warning:`/`access `/`egress-audit:` lines without limit;
- audit grammars (`egress-audit:`, `llm-audit:`) that escape caller-influenced fields but interpolate
  `principal.label()` raw, while `secrets-audit:` escapes `principal` and `path` with `escape_field`
  (`\xNN` for ASCII controls, the space and the backslash). Changing an audit grammar's bytes is its
  own change; the asymmetry is a residual here, not a fix;
- a worker re-exec path with no async runtime whose spawn removed only four environment variables, so
  a child would inherit every `OTEL_*` variable.

**"Off by default" rests on this repo's feature convention**, not dependency cost: a generic capability
ships off (`postgres`, `openbao`), and the embedder opts in through its own manifest. No protocol
change: `traceparent` is W3C Trace Context, OTLP export is invisible to clients, the WIT world stays
byte-unchanged (D6).

## Decision

### The principle that binds all twelve — telemetry is never the system of record

Verb deployment history (ADR-0089's history objects), spend (ADR-0095's budget ledger, where
`budget/state` is the brake) and the stderr audit lines remain **authoritative**. Admission never
consults OTel. A grafted, dropped, folded or unsampled span changes no decision the host makes.

This is a security statement before it is a durability one: an OTLP receiver is an unauthenticated
write port, so the OTLP *copy* of an audit record is forgeable by anyone who can reach the collector,
while the object and the stderr line are not. It is also the answer to every "then telemetry is lossy"
objection (D5's overflow fold, D8's grafted parent, D9's span-less child): the loss is of
*legibility*, never of record. Where a decision weakens legibility, it names the unsampled record that
survives.

### D1 — `tracing` is the instrumentation API; OpenTelemetry is only an exporter, behind an off-by-default `otel` feature

`tracing` and `tracing-subscriber` (feature `env-filter`) are **unconditional** host dependencies;
every diagnostic is a `tracing` event and every request, invocation, store operation and outbound call
a span. Behind `otel` (`default = []`): `opentelemetry`, `opentelemetry_sdk` (with
`spec_unstable_metrics_views`), `tracing-opentelemetry` (spans) and `opentelemetry-otlp` (D12). The
log appender is hand-written (D6); `opentelemetry-appender-tracing` and `opentelemetry-prometheus`
(deprecated upstream) are not used. `tracing-subscriber`'s `json` feature is not enabled: D3's JSON
format is a hand-written `serde_json` object.

**The subscriber never bridges `log` records.** `tracing-subscriber` is built with
`default-features = false` (no `tracing-log`). Dependencies such as `ureq` log full request headers at
`debug` through `log`, and a mediated-egress connector's spliced headers (an `x-api-key`) would
otherwise print a resolved credential under `RESTACT_LOG=debug`. Cargo features are additive across the
graph, so a dependency bump that re-enables `tracing-log` must be caught by re-checking
`cargo tree -e features`, not assumed. Any future `log` capture must pass `export_filter`'s target
allowlist (D4); a bare `LogTracer::init()` is forbidden. Pinned by
`adr0100_logbridge_credential_leak.rs`.

Exactly **one module**, `host/src/telemetry.rs`, knows OpenTelemetry exists, and one facade inside it
is the only place a span-attribute key or metric-instrument name is minted. `pub fn init(config:
TelemetryConfig) -> Result<TelemetryGuard, TelemetryError>` is the **public embedder API**: idempotent
(a second call returns a guard that owns nothing), safe in the `RESTACT_WORKER` child, and it installs
the subscriber. It is public because an embedder may print boot diagnostics before `restactd::run()`
and a subscriber installed inside `run()` would miss them; for the same reason `init` must be
worker-safe. A late call (after `run()` started) is undefined rather than refused.

`init` builds a layered subscriber in which **every layer carries its own `.with_filter(...)`** — a
bare `.with(...)` layer acts as a global gate on `tracing`'s callsite-interest cache ahead of every
per-layer filter: (1) the stderr layer of D3, filtered by `RESTACT_LOG` only; (2) when D2 admits it,
the OTLP trace layer and the log appender, each filtered by `export_filter()` composed with a fixed
`LevelFilter::INFO` ceiling, independent of `RESTACT_LOG` (C10-dec-1); (3) a metrics reader carrying
D5's views (metrics use the OTel API directly and bypass `tracing`'s filters). No `unwrap`/`expect` in
`init`; a failure is a `fatal:` stderr line and a refused boot. The `TelemetryGuard` flushes and shuts
providers down **off** the runtime's main task.

Structural invariants (source-shape pins): `telemetry.rs` reads `RESTACT_WORKER` exactly once; no
`OTEL_` literal or `OTEL_*` env read outside `telemetry.rs`; no `restact.`-prefixed attribute key or
instrument name outside the facade; `init` twice yields one subscriber and one provider set.

**Residuals.** (a) `tracing` and its transitive set land in every build, accepted because an
instrumentation API behind a feature would mean two spellings of every site. (b) Every Rust OTel crate
is 0.x and versioned in lockstep; confinement to one module makes a bump a one-file change, not a free
one. D5's view also rests on the SDK's unstable-metrics-views API. (c) A source-shape pin can be walked
by building a key from fragments; it is believed only once the mutation that should defeat it has run.

### D2 — No endpoint, no exporter — decided by this module, not by the SDK

`telemetry::init` builds **no exporter** unless `OTEL_EXPORTER_OTLP_ENDPOINT` (or a per-signal
endpoint) is set; honours `OTEL_SDK_DISABLED=true` by building none; and **never** builds one when
`RESTACT_WORKER` is set (single accessor, D1). The check runs **before** any builder's `.build()`,
because the SDK resolves protocol, timeout and compression from the environment during `.build()` and
offers no global "disable env reading" switch; so "no endpoint, no SDK" is a property of this module's
own presence check. Endpoint, protocol and timeout are set programmatically.

**Boot refusals** (all checked here; each applies **only when an exporter would be built**; each is a
non-zero exit with a `fatal:` line naming the variable and **never** its value):

1. any `OTEL_EXPORTER_OTLP_{,TRACES_,METRICS_,LOGS_}HEADERS` is set — this host reads none, so a backend
   credential can never ride on every export, and refusing keeps "never reads it" from degrading into
   "boots while the operator believes it configured a credential";
2. any endpoint variable carries URL userinfo, a query string or a fragment (the places an operator
   would put a token; they would otherwise reach the boot line and the SDK's `internal-logs`);
3. an endpoint scheme other than `http` or `https` (judged on the trimmed value);
4. any non-empty `OTEL_EXPORTER_OTLP_{,TRACES_,METRICS_,LOGS_}CERTIFICATE`, `…CLIENT_CERTIFICATE` or
   `…CLIENT_KEY`, pointing at `SSL_CERT_FILE`/`SSL_CERT_DIR` (D12);
5. an `OTEL_TRACES_SAMPLER` outside D8's set, or a malformed `OTEL_TRACES_SAMPLER_ARG`;
6. `https://` with an empty system trust store (`TelemetryError::TrustStore`, D12).

The same hygiene covers the OpenBao secrets backend's own URL: userinfo, query or fragment is a boot
refusal (hardening rulings A2, I-1), and a plaintext non-loopback URL is a `warning:` (A1).

**Residuals.** `OTEL_SDK_DISABLED` is honoured by this module, not the SDK, so keeping that true across
a crate bump is ours. Upstream CI never sets an endpoint: the export path is exercised against an
in-repo stub receiver, and "it exports correctly to product X" is never a claim CI makes.

### D3 — Stderr stays byte-identical: a hand-written `FormatEvent`, an opt-in JSON format, one `telemetry:` boot line

The default stderr layer is a **hand-written `FormatEvent`** writing exactly the event's `message` plus
`\n`. No built-in formatter configuration can suppress the span-context prefix (`myspan: `) that the
full and compact formatters write whenever an event has an entered-span scope. Byte-identical means
identical for every pinned grammar: `fatal:`/`error:` openings, the `warning:` strings, `access …`,
`egress-audit:`, `llm-audit:` and the `[guest …]` prefix. A converted site keeps its message string
verbatim and adds structured fields **alongside** it, so an OTLP log record carries the fields as
attributes while stderr is unchanged.

`RESTACT_LOG_FORMAT=json` writes one JSON object per line with top-level keys exactly `ts`, `level`,
`target`, `trace_id`, `span_id`, `message`, `fields`; the event's own fields nest **under** `fields`
and can never shadow a canonical key. It is the **only** format in which a correlation handle appears
on stderr (which is why D9's child has none in the default format).

**`RESTACT_LOG` filters stderr only** (C10-dec-1). The default, when unset, is
`warn,restactd=info,restact.=info`: this crate's own targets at `info` (its `::` module paths and
its `.`-separated custom targets), everything else at `warn`. Third-party INFO and below therefore
stay off stderr while third-party WARN/ERROR still shows; `log`-crate records never reach stderr (D1).
An explicit value is taken verbatim. Each export layer carries its own `export_filter` plus the fixed
INFO ceiling, so stderr verbosity never widens or narrows export: `RESTACT_LOG=warn` does not drop the
INFO request spans, and `RESTACT_LOG=debug` makes DEBUG events visible on stderr but never exports
them.

*Amended 2026-12-22 ([ADR-0214](0214-failure-detail-for-code-writers.md)). Accepted by Christopher Byrd,
2026-12-22.* One dependency is narrower than the verbatim rule. `rmcp` prints each `/mcp` message whole at
`trace`, tool answers included, and an answer can hold a failed verb's runtime text, so the stderr layer drops
the `trace` events of `rmcp` and of its submodules whatever `RESTACT_LOG` says. Its other levels and every other
target are filtered as written. Dropping the lines is the only choice: `rmcp` fixes their level itself, and
`trace` is already the lowest. D1 refuses the `log` bridge for the same kind of reason: dependencies log request
headers there. An embedder that installs its own subscriber filters these lines itself.

**One boot line, server process only**, opening `telemetry:` (neither `warning:`, which means a safety
rule was overridden, nor `notice:`):

```
telemetry: off (no OTEL_EXPORTER_OTLP_ENDPOINT)
telemetry: off (OTEL_SDK_DISABLED)
telemetry: off (otel feature not compiled)
telemetry: otlp http://otel-collector:4318 traces,metrics,logs sampler=1.0 enduser=raw export=ok
```

Grammar: `telemetry: off (<reason>)` or `telemetry: otlp <endpoint> <signals> sampler=<ratio>
enduser=raw export=ok`, `<signals>` a comma-joined subset of `traces,metrics,logs` naming only signals
that export. Precedence: `OTEL_SDK_DISABLED` first, then "an endpoint is configured" (reads `off (otel
feature not compiled)` on a build without the feature, rather than misstating the operator's
configuration), then "no endpoint". **`export=` is always `ok`** in phase 1: the post-init bounded
`force_flush` has nothing queued at boot, so it succeeds whatever the collector's reachability and the
host boots and serves either way; `export=failed(<class>)` is reserved for a real reachability check
not yet implemented. A collector that fails later is visible only in the SDK's own `internal-logs`
events. `enduser=raw` states D4's subject posture. The worker prints nothing.

**Residuals.** (a) The process-level snapshot harness is slower and load-sensitive and belongs in a
serial lane. (b) At the default filter a converted site silently vanishes from stderr if it lands below
`info` or on a target outside `restactd`/`restact.`; every converted `eprintln!` therefore keeps
level `info` or higher and a `restact.<area>` target, unless diagnostic-only disappearance is stated.
(c) An explicit `RESTACT_LOG` can silence pinned grammars and boot refusals converted to events
(`restact.egress`, `restact.boot`, `restact.secrets`); the default never does. The directive spellings
live in `docs/configuration.md`. (d) Stdout banners (boot/config summaries, the listen and shutdown
banners, the worker's response write) stay `println!` and are never `RESTACT_LOG`-filtered or
JSON-wrapped, same posture as the boot line; a structural pin keeps the set from growing.

### D4 — The span tree, the facade, and the attribute allowlist

One trace per inbound HTTP request. For a verb invocation under process isolation:

```
http.server  "POST ws/{id}:budgetLedgerAppend"     tower layer, semconv attributes, no parent at creation
└─ restact.auth                                     principal resolution, outcome class
   └─ restact.policy                                 object binding + $policy + sub-token scope
      └─ restact.invoke   route pattern, kind, tier  the Executor::invoke seam
         ├─ restact.worker    spawn, wait, exit, fuel
         ├─ restact.store.op  op, backend
         ├─ restact.egress.call  connector, outcome  (never injects — D7)
         └─ restact.invoke   depth=1                 composed sub-invocation
```

The invocation span sits at the **`Executor::invoke` seam**, not in `invoke_core`: under process
isolation `invoke_core` runs in the child, which exports nothing (D9), and a span there would leave the
hardened posture with no invocation span. The only roots are `http.server`, `restact.schedule.fire` and
`restact.subscription.deliver`; verb lifecycle spans (`restact.verb.deploy`/`.property`/`.rollback`),
`restact.object.delete` and `restact.mcp.call_tool` are children of a request. `restact.mcp.call_tool`
is a child of `http.server` only, and a `restact.auth` span is its child: the facet authenticates through
`authenticate_in_span` like every other caller. *Amended 2026-12-01 ([ADR-0188](0188-mcp-facet-admits-delegated-tokens.md) D8):
this note said the `/mcp` transport, owned by the `rmcp` SDK, left no dedicated `restact.auth` seam; the span now
records `enduser.id`, the actor and the grant id for a facet call, and `restact.mcp.call_tool` carries no
`enduser.id` field of its own.* *Amended 2026-12-22 ([ADR-0212](0212-mcp-facet-failed-credential-is-http-401.md) D6):
the facet authenticates each `POST` before the tool call, so `restact.auth` is a child of `http.server` and ends
before `restact.mcp.call_tool` starts beside it.* The blocking-pool hop `run_wasm_blocking` captures `Span::current()` and
enters it inside the task. SSE subscriptions get an event and a gauge, never a long-lived span (it
would not export until it closes and is lost on `SIGKILL`). An async operation's continuation is a new
root linked to its kickoff (D8).

**Attributes.** Every key is minted through the facade.

| Attribute | Value | Signals | Notes |
|---|---|---|---|
| `http.request.method`, `http.route`, `http.response.status_code`, `url.scheme` | semconv stable | span, metric | `http.route` is the axum template (absent when unmatched). Method is one of the nine standard methods verbatim, else `_OTHER`. `url.scheme` is `http`/`https` only, else absent. |
| `server.address` | raw `Host`, grammar-checked | span | Recorded only if it parses as `host[:port]` (DNS labels or bracketed IPv6, ≤ 253 bytes), else absent, never truncated. The check bounds, it does not authenticate: it stays off every metric label. |
| `restact.verb.route` | deployed route pattern, e.g. `ws/{id}:budgetLedgerAppend` | span; metric only through D5's view | Never the concrete path. Deployer-minted and caller-extensible under `implicit` binding. |
| `restact.verb.kind`, `restact.verb.tier` | `function`/`action`; `wasm`/`js`/`py` | span, metric | Three interpreted/compiled tiers exist, one value each, chosen from the verb's source media type. |
| `restact.invoke.depth` | `0` root, `n` composed | span | |
| `restact.invoke.outcome` | `ok`, `verb-error`, `policy-denied`, `fuel-exhausted`, `timeout`, `memory`, `worker-failed`, `precondition-failed` | span, metric | Closed enum, never an error message. `fuel-exhausted` covers every `InvokeError::Quota` hit. A script frame's `cpu-budget` is `fuel-exhausted` and its `memory-limit` is `memory` (ADR-0161 D9, amended 2026-12-22). |
| `restact.fuel.consumed` | integer | span, metric (histogram) | |
| `restact.isolation` | `in-process`/`process` | resource; metric | As a metric it is a per-point label on `restact.invoke.inflight` only. |
| `restact.caller.kind` | `anonymous`, `user`, `sub-token`, `delegated` | span, metric | Derived from the principal's shape (`is_anonymous()`, `sub_scope`), never its id; `delegated` (changed by ADR-0109) for a request authenticated through a delegated token. `Principal` has no agent class, so there is no `agent` value. |
| `restact.auth.mechanism` | `trusted-header`, `oidc`, `hs256` | span, metric | `Principal` carries no mechanism, so it is recorded inside `authenticate_request` onto the already-current `restact.auth` span; the span is minted by the caller (the shared `authenticate_in_span` helper, a few hand-minted sites), and a source-shape test closes the set of direct callers. **Absent when no credential was presented** (anonymity belongs to `caller.kind`), so `restact.auth.decisions` counts presented credentials only and no metric counts unauthenticated requests; they are visible on spans and in the access log. |
| `restact.auth.actor`, `restact.auth.grant_id` | delegated actor id; grant id | span (`restact.auth`), log only | Delegated requests only (ADR-0109). **Never a metric attribute** (cardinality). |
| `enduser.id` | authenticated subject, **raw** | span, log only | Never on a metric. One facade function produces it. |
| `restact.trace.parent_source` | `local`/`remote` | span | `remote` on every adopted parent (D8). |
| `restact.agent.turn_id` | opaque, `^[A-Za-z0-9_-]{1,64}$` | span | From `X-Restact-Turn-Id`, only for a non-anonymous principal; never a metric label, never interpreted. A join key for a caller's own agent plane: any non-anonymous caller may set it, even to another caller's value, so it joins spans and authorizes nothing. |
| `restact.store.backend`, `restact.store.op` | `fs`/`pg`/`mem`; `get`,`put`,`cas`,`delete`,`list` | span, metric | |
| `restact.policy.decision`, `restact.policy.reason` | `allow`/`deny`; on deny one of `object-binding`, `policy`, `sub-token-scope` | span, metric | One `restact.policy` span per authorizing decision at every site (verb execute, object binding, sub-token scope, data-plane read/write/delete gates, secrets-mount delete, verb-bound `object.set`, raw `$policy` read), never nested under `restact.store.op`. A secrets-mount delete mints two `allow` spans: an accepted double-count. |
| `restact.auth.outcome` | `ok`/`rejected` | span, metric | On every `restact.auth` span. |
| `restact.connector` | connector id | span only | Caller-mintable, so unbounded: never on a metric. The `validate` refusal arm records `__unvalidated__`, never the caller's bytes; other arms record it only after it resolved to a readable, governed connector. |
| `restact.egress.outcome` | ADR-0094 D9's taxonomy | span, metric | Shared with `restact.llm.*`. |
| `restact.llm.provider` | a registered provider row (`anthropic-messages/v1`) | metric | Set only once the connector record resolved to a registered provider; never the model or the connector. |
| `restact.worker.exit` | `ok`, `timeout`, `killed`, `decode-failed`, `spawn-failed` | span, metric | `spawn-failed`: the worker never started or the parent lost its handle. A stdin-write failure is classified from what the child then did. |
| `restact.events.topic_class` | `object`, `anchor` (`gap` on `.dropped`) | metric | `anchor` for an `@host/...` virtual topic, else `object`. |
| `restact.verb.lifecycle.op`, `restact.verb.lifecycle.outcome` | `upload`,`code`,`policy`,`props`,`rollback`,`delete` (no `meta`); `ok`,`error` | metric | `code`+`DELETE` classifies as `delete`; any other (prop, method) pair yields no point. |
| `restact.store.blob.path` | `overwrite`, `release`, `boot`, `checkpoint`, `pin-expiry` | metric | Which reclaim freed a blob (ADR-0151). A closed set of five, always paired with `restact.store.backend`. |
| `restact.store.outcome`, `restact.schedule.outcome`, `restact.egress.status_class`, `restact.egress.direction`, `restact.llm.outcome`, `restact.llm.direction`, `restact.guest.log.reason` | closed enums (`ok`/`error`; `ok`/`verb-error`/`task-failed`; `1xx`…`5xx`/`other`; `in`/`out`; taxonomy; `in`/`out`; `rate`/`size`) | metric | An out-of-set value drops the point rather than record an unbounded string. |

**Never an attribute, on any signal:** request or response bodies, verb inputs and results, `$secret`
values, `Authorization` or any forwarded credential header, query strings, **the percent-decoded
concrete object path**, `tracestate`, guest log text, error messages originating in guest code, and
verb-authored strings such as an LLM `model` name (span-only if at all).

**Never exported: a third-party crate's own `tracing` instrumentation, at any level.**
`telemetry::export_filter()` is a TARGET allowlist, not a level floor: it admits only spans/events this
crate's facade mints or targets under `restact.<area>`, whatever `RESTACT_LOG` says. (`rmcp` emits tool
arguments at `debug`; a level gate would hand them to the exporter when an operator raised the level.)
The `restact.` prefix alone is not enough: the reserved guest-log target `restact.guest` is excluded by
name, ahead of the prefix rule.

`enduser.id` rides **raw**, in-network and off-box: it is the field the access log already records.
No pseudonymisation function is built, the boot line states `enduser=raw`, a collector-side
`attributes/drop-subject` recipe stays an operator option, and metrics never carry a subject.

**Residuals.** (a) There is no SDK-side attribute allowlist for spans (only metrics have views), so the
span-side allowlist is the facade's discipline plus the exfiltration battery (sentinels searched for in
plain, base64, percent-encoded, per-JWT-segment and prefix forms, each absence paired with a presence
assertion) — a review-and-test guarantee, not a structural one; a `SpanProcessor` that drops unlisted
keys in `on_end` would be the structural version and is not built. (b) `enduser.id` reaches whatever
backend the collector feeds. (c) An undeployed route under process isolation still spawns a worker and
records an orphaned `restact.worker` span with no `restact.invoke` parent (the wasmtime backend rejects
it earlier); short-circuiting `ProcessExecutor::invoke` changes a returned error type and is its own
change.

### D5 — The metrics budget, the route label through one explicit view, and the legibility trade

**The table is the cardinality budget.** Adding a label means adding a row and a sentence saying why it
is bounded.

| Metric | Type | Labels |
|---|---|---|
| `http.server.request.duration` | histogram (`s`) | method, route template, status code, scheme |
| `http.server.active_requests` | up-down counter | method, scheme |
| `restact.invoke.duration` | histogram (`s`) | **verb route pattern (view)**, kind, tier, outcome, caller kind |
| `restact.invoke.fuel` | histogram (`{fuel}`) | **verb route pattern (view)**, kind |
| `restact.invoke.inflight` | up-down counter | isolation (tier admitted, not emitted: the semaphore wrapper does not know it) |
| `restact.worker.spawn.duration` | histogram (`s`) | exit class |
| `restact.store.op.duration` | histogram (`s`) | backend, op, outcome |
| `restact.events.subscribers` | observable gauge | none (reads the live count at collection) |
| `restact.events.published`, `.dropped` | counters | topic class |
| `restact.schedule.fired` | counter | outcome (schedule ticks only) |
| `restact.verb.lifecycle` | counter | op, outcome, caller kind, **route pattern (view)** |
| `restact.egress.calls`, `.duration`, `.bytes` | counter, histogram, counter | outcome class, status class; direction (`restact.connector` struck) |
| `restact.llm.calls`, `.tokens` | counters | outcome; direction; provider (`model` and connector struck) |
| `restact.auth.decisions` | counter | mechanism (never `anonymous`), outcome |
| `restact.policy.decisions` | counter | decision, reason class |
| `restact.guest.log.dropped` | counter | reason (`rate`, `size`) and nothing else |
| `restact.store.blob.reclaimed`, `.reclaimed_bytes` | counters | backend, blob reclaim path (ADR-0151; PostgreSQL's trigger path is not counted) |

`model` is verb-supplied and so unbounded; it rides on the span if at all.

**The route label.** `restact.verb.route` reaches a metric **only** through an `opentelemetry_sdk`
**View** with an explicit `attribute_keys` allowlist and an explicit **`cardinality_limit` of 500**, on
exactly `restact.invoke.duration`, `restact.invoke.fuel` and `restact.verb.lifecycle`. Views match by
instrument: an instrument added later without a view silently degrades to the SDK default of 2000, so
a new metric with a route label is a view edit in the same change. Past the limit the SDK folds further
attribute sets into one synthetic point with `otel.metric.overflow = true`; the retained subset is
arrival-ordered, not a top-N, and the lost per-route granularity is permanent until restart.
Dashboards that break down by route must display the overflow series and one alert watches it.

**The trade.** A limit below 2000 makes the legibility attack (deploy enough verbs to fold every
legitimate route) cheaper. The limit counts attribute **sets**, not routes: `restact.invoke.duration`
has up to 8 outcomes × 4 caller kinds = 32 sets per route (about 15 routes fold it) and
`restact.verb.lifecycle` has 6 ops × 2 outcomes × 4 caller kinds = 48 (about 10 routes). A legitimate
host with 60–100 routes can fold in ordinary traffic. This is bought for reviewability (an explicit
number in a diff, a view that can be tested) and memory headroom, with three compensating controls:
the overflow series is visible and alerted; `RESTACT_OBJECT_BINDING=strict` makes deploy owner-gated
(ADR-0030); and the unsampled per-route record of last resort is the **access log** (D10).

**Why 500.** A view restating 2000 is indistinguishable from no view and untestable at a reachable
cost; 500 is above the set count this repo's examples and conformance produce, and the negative
control costs 501 values in CI. Raising it converges on the SDK default in one line.

`restact.guest.log.dropped` carries `reason` alone and needs no view; per-verb attribution rides on the
drop marker's `route=` field (D6), since a route label on an unviewed instrument is what this decision
forbids. There is **no `/metrics` route**: a scrape endpoint would be an operational route on the
protocol surface needing a discovery token this record declines, and the crate that served it is
deprecated. Prometheus users scrape the collector. Span-derived rates (the collector's `spanmetrics`
connector) are sampling-dependent below ratio 1.0.

**Histogram units and boundaries** (carried by the same view; every non-semconv set is justified beside
`histogram_spec` in `telemetry/facade.rs`):

| Instrument | Unit | Boundaries |
|---|---|---|
| `http.server.request.duration` | `s` | semconv: 0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1, 2.5, 5, 7.5, 10 |
| `restact.invoke.duration`, `.worker.spawn.duration`, `.egress.duration` | `s` | 0.001 … 60 (semconv shape extended to 1 ms and 60 s: buckets are upper-inclusive and a call cut at the 30 s wall ceiling records slightly more than 30 s) |
| `restact.store.op.duration` | `s` | 0.0001 … 60 (a local write is tens of microseconds; a Postgres round trip reaches the 30 s statement timeout) |
| `restact.invoke.fuel` | `{fuel}` | 1e3 … 1e11 in decades plus 3× steps across 1e5–1e8 (default ceiling 100 G) |

**Residuals.** (a) Past the limit per-route metrics are gone until restart; only the access log still
answers "which route". (b) With `otel` off, `facade::record_*` still builds owned `String`s before the
no-op, and with `otel` on a per-instrument-kind `Mutex<HashMap>` serializes records; both are
performance gaps, not correctness ones.

### D6 — The guest log: escape first, then a two-bucket limiter keyed on `invoker`

This closes a hole that existed before any OTel work and is separable from it. In order:

1. **Escape first.** Every `host.log` message goes through the shared audit escaper
   (`escape_for_audit`), so **one `host.log` call is exactly one line**.
2. **The byte cap measures the WHOLE escaped line**, `[guest <route> log <level>] ` prefix included, and
   **drops the whole line** over the cap, never truncates (a truncation lets the caller choose the
   surviving prefix and re-opens forgery). `RESTACT_GUEST_LOG_MAX_BYTES`, default **4096**.
3. **A process-wide ceiling**, `RESTACT_GUEST_LOG_CEILING_PER_SEC`, default **200** lines/s.
4. **One token bucket per tenant** keyed on **`invoker.label()`**: `RESTACT_GUEST_LOG_RATE_PER_SEC`
   default **20**, `RESTACT_GUEST_LOG_BURST` default **50**.
5. **No per-verb bucket; attribution rides on the marker.** A per-verb bucket would let a tenant multiply
   its allowance by deploying more verbs.

**The key is `invoker`, never `principal`.** `principal` is reassigned to the owner on a
`runs_as_owner` frame (ADR-0044); `invoker` is the tree's root principal set once in `run_tree` and
threaded unchanged through every frame (ADR-0084). Keying on `principal` would charge an elevated
verb's flood to its owner and let a tenant escape its own bucket by calling someone else's elevated
verb. The per-tenant quota already keys on the root principal's label.

**A drop is announced in band**, once per (tenant, route, reason) window (up to four lines per
(tenant, route)), by one host-minted, rate-limited stderr marker opening `telemetry:`:

```
telemetry: guest log dropped route=ws/{id}:noisyVerb n=<count> reason=<rate|size> window=<secs>s
```

`route=` is the host-minted deployed pattern; no subject, principal id or guest bytes. A window yields
at most two markers per key: one at the end of the invocation that first dropped, and, only if more
drops followed, one closing marker carrying the remainder once the window has expired. A carried
remainder is flushed on **any** tenant's next flush, or never if no tenant ever flushes again. No WIT
edit: `wit/world.wit` keeps ADR-0087 D8's phrasing and already promises "per-tenant rate limits".

**Guest text never becomes an OTLP record.** The exclusion is structural, in `export_filter()`: an
exact `restact.guest` match, or a target starting with `restact.guest.` or `restact.guest_`, is
excluded and unreachable from `RESTACT_LOG` (`facade::TARGET_GUEST` reserved the name before any event
used it). `RESTACT_LOG`'s own matching is a separate, wider prefix rule with no separator boundary, so
`restact.guest=off` also silences `restact.guest.audit.*`, `.wasm` and `.boot`; the directive spellings
that preserve them are in `docs/configuration.md`.

**The log signal (ruling 9).** The OTLP log appender is **hand-written** (`LogAppenderLayer`): it sets the scope
from the event's `target`, records severity, timestamp and the enclosing span's trace/span ids, and
copies attributes from the **nearest ancestor span only, never from the event's own fields**
(`http.route`, `restact.verb.route`, `enduser.id`, and for delegated requests `restact.auth.actor` /
`restact.auth.grant_id`), so a field named `error` or a `%e` Display never reaches export. **The body is
set iff the event's target is an exact entry of the closed allowlist `facade::EXPORT_BODY_TARGETS`**
(`restact.sse`, `restact.lifecycle`; default-deny, `==` only). Every other admitted record, including
`restact.access` and the audit lines, exports bodiless. Every OTLP signal carries the resource
(`service.name`).

**Out of scope:** an owner-readable per-verb log ring (a generic capability admissible on its own
merits).

**Residuals.** (a) On an anonymous-open host every caller is one tenant, so the per-tenant bucket
collapses into the ceiling. (b) A drop is silent to the verb. (c) The defaults are chosen, not measured:
200 lines/s × 4096 bytes ≈ 0.8 MB/s worst case, which a container log driver absorbs. (d) **Under
process isolation the buckets are per invocation, not per process**: `HostState::log` runs in a fresh
child per invocation writing to inherited stderr, so the aggregate bound is the in-flight cap times the
per-invocation allowance. A parent-side limiter means capturing the child's stderr, a separate decision
near D9 option B. The transitive bound is the parent-owned quota ledger, vacuous when no quota is
configured (unset means unlimited). A child killed on its wall deadline flushes no marker; the parent's
408 is the only signal.

### D7 — Propagation crosses trusted hops only, carries `traceparent` only, and never leaves the perimeter

The only carrier is W3C `traceparent` (and the `TRACEPARENT` environment variable for the worker).
**`tracestate` and `baggage` are neither read nor forwarded**: `tracestate` is an attacker-controlled
key/value store riding into the backend, and `baggage` is designed to propagate onward across the
egress hop this host exists to mediate.

| Hop | Carrier | Rule |
|---|---|---|
| any HTTP client → host | `traceparent` | Sampling decided locally; parent or link per D8; `parent_source=remote` on adoption; never echoed. |
| host → its re-exec'd worker | `TRACEPARENT` env | The child extracts it for stderr correlation and is inert as a trace hop (D9). |
| host → mediated egress connector / LLM connector | **none** | Never injected. |
| host → OTLP collector | n/a | Destination from `OTEL_*` process configuration only (D2). |
| host → any response | **none** | No trace context is returned in phase 1; D11 is errors-only and never for adopted context. |

An embedder may mint `traceparent` on its own trusted hops; this rule does not forbid it.

**Why egress never injects.** A trace id on a third-party request leaks internal topology and timing and
hands that party a join key into the operator's picture; the mediated path is where this host controls
exactly what reaches an external service. The host also never **reads** trace context from an egress or
LLM response.

**Residual.** The OTLP exporter is a **second outbound HTTP channel exempt from egress mediation,
metering and audit by design**. Nothing about it is caller-influenced: its destination comes from
process configuration through one accessor, and no object, verb, request or response reaches it. This
is recorded as a trust-boundary fact.

### D8 — Inbound context: the sampling decision is always local; parent for a non-anonymous principal, link for an anonymous one

**Sampling.** `OTEL_TRACES_SAMPLER` accepts exactly `always_on`, `always_off`, `traceidratio` (with
`OTEL_TRACES_SAMPLER_ARG`, a float in `[0, 1]`, default `1.0`), or unset (`1.0`). Anything else
(including every `parentbased_*`, `jaeger_remote`, `xray`) is a `fatal:` boot refusal, but only when an
exporter would be built. An inbound `sampled` flag never raises the recording rate (without this an
unauthenticated caller holds a 100× amplification primitive at ratio 0.01). A span created with a
**local** sampled link already attached is always sampled, which keeps a `202` kickoff and its
continuation captured together below ratio 1. The boot line prints the ratio in `f64` `Debug` form.
Tail sampling is a collector concern.

**Which resolution decides.** Each principal-resolving handler's own authorizing resolution decides
parent-vs-link for the requests it serves, and attachment happens once, there. Four call sites serve
disjoint populations: `custom_route_handler` (embedder routes; the same resolution is the principal
`RouteContext::mediated_call` spends, and a credential that fails verification is refused `401` before
any graft decision, so it neither parents nor links), `list_objects_handler` (`GET /v1`), `handle_v1_inner` (the data plane),
and the verb-invocation/management arm. Management routes, sub-token minting, MCP and every other
authenticating site never call the graft decision; an inbound `traceparent` there is inert.

**The rule.** A request whose deciding resolution yields a **non-anonymous** principal has its inbound
`traceparent` adopted as the exported root's **parent**; every other request (anonymous) records it
as a **link** only; a request whose credential fails verification is refused `401` and records neither. `restact.trace.parent_source`
is `remote` on every adopted parent and `local` otherwise, so a grafted span is a labelled assertion and
never an invisible forgery. Adopted context is **never echoed**. A malformed `traceparent` is ignored
entirely (neither parent nor link, never an error).

*Amended 2026-10-21 (restact#419):* a custom route refuses a credential that fails verification with
the `/v1` `401` before the graft decision, so a failed credential neither parents nor links.

**Graft at export (C.8, R2).** `tracing-opentelemetry` 0.34 starts the OTel span at first enter, so
`set_parent` always returns `AlreadyStarted` by the time an auth decision exists. The mechanism is
therefore a `SpanProcessor`/`LogProcessor` pair (in `telemetry.rs`) that buffers a candidate root's
descendants until the root ends, then rewrites the whole batch's trace id (a parent grant: the root's
span id is unchanged, only the trace id and the root's `parent_span_id`/remote flag move), adds one link
(the anonymous case, or an overflow fallback), or forwards the batch unmodified. `parent_source` is
stamped onto the exported root at that moment. The sampler therefore never sees a remote id, by
construction. The live in-memory span context is never mutated, so stderr JSON lines consult the same
decision table; the stderr correlation line describes the auth-time decision ("granted adoption … export
falls back to a link if the per-root budget overflows"), not the eventual export shape.

**Bounds.** Per root, 256 items (spans and log records counted together, both sides); globally across
all pending roots, 65,536; concurrent tracked roots, 4,096 (beyond which a new root is simply untracked);
an age sweep at 300 s for a root whose span never ends. Overflow of the per-root or global budget, or the
age sweep, **degrades** an attempted grant to the link fallback and flushes the buffer unmodified,
counting; memory never grows without bound. A late span or log record whose own trace already ended
(typically an async continuation's link) is served by a bounded tombstone FIFO (4,096) mapping the local
id to its resolved remote id, or parked until the target resolves, with the same age rule.

**Async continuation.** `invoke.rs::start_async`'s continuation is a **new root** linking
(`follows_from`) to the kickoff's context, rewritten through the tombstone if the kickoff was grafted;
the `202` ends at the response and the kickoff's `http.server` is not held open.

**Worker.** The child's `TRACEPARENT` carries the id the request was exported under (inbound if
adopted, else local), read through `telemetry::outbound_traceparent()`; it seeds the worker's own local
trace id so its JSON stderr lines correlate. The worker still builds no exporter and joins no trace
(D9). A malformed or absent value starts a fresh local id silently.

**A trace id is never a capability.** Nothing is authorized, unlocked, scoped or attributed by a trace
or span id, on any plane. **The phase-3 decision of D11 re-examines this decision in the same change**
rather than inheriting it.

**Residuals.** (a) N authenticated requests carrying **one attacker-chosen** `traceparent` merge into a
single oversized trace; bounded by the local ratio and the collector's limits, an analysis nuisance, not
a DoS. (b) When a visible reference ships (D11), a revealed trace id names other principals' activity
and parent adoption becomes a way to write into the operator's picture; this binds D11. (c) The rule's
strength is the embedder's auth posture: on an anonymous-open host it grants nothing, and on a host with
cheap bearers it grants whatever they cost.

### D9 — The worker boundary: the parent's span is the child's whole story (option C)

Under `RESTACT_ISOLATION=process` the child is a fresh process per invocation with a one-shot
stdin/stdout envelope (`WireRequest`/`WireResponse`), inherited stderr and **no async runtime**. The
child **builds no exporter** (D2). The parent's `restact.worker` span is its whole story: duration, exit
class and fuel from `WireResponse`. The same holds for metrics: the child builds no meter provider, so
anything a worker-side path would increment (e.g. `restact.guest.log.dropped`) never reaches the
exporter, and the parent's `restact.worker.spawn.duration` point is the whole metric-side story.

The worker's environment is an allowlist (`env_clear`, then the names it reads), so none of the **nine** OTEL
names reaches it: `OTEL_EXPORTER_OTLP_ENDPOINT`, the three per-signal endpoint spellings,
`OTEL_EXPORTER_OTLP_HEADERS` and its three per-signal spellings, and `OTEL_SDK_DISABLED`. That is **defence
in depth**, not the mechanism: the mechanism is D2's `RESTACT_WORKER` gate. The names appear in the code
only in test-only lists. An inherited `TRACEPARENT` is never passed on; the parent sets its own (D7, D8).

**Honest cost.** On the hardened posture the invocation tree is **one span**: no sub-invocation spans,
store timings or per-call egress span from inside the child. The child's stderr carries a trace id only
under `RESTACT_LOG_FORMAT=json`.

**Options not taken.** **A: the child exports its own spans.** Viable (the SDK needs no tokio runtime),
rejected on measured cost: provider construction is ~0.7–1.1 ms plus a blocking `force_flush` per
invocation, on top of the spawn cost isolation already pays. A future phase re-opens it on that axis.
**B: the child records into an in-memory exporter and returns spans in `WireResponse` for the parent to
re-emit with explicit timestamps.** Supported by the API; deferred on cost and wire-schema growth.

### D10 — The access log and log hygiene: escape first, then extend to verb invocations behind its own switch

**Scope.** `access_log` is the one function that writes the `access method=… path=… subject=… status=…`
line, and every call site passes the once-decoded matched route parameter (or a literal), never
`req.uri()`, so the line carries no query string. The concrete object path **stays**: it is the line's
purpose, and the one place a concrete path is admitted, because it is a log line and not a telemetry
attribute. Sites: the data plane (including the `?meta=` facet read and accessor dispatch), the `GET /v1`
listing, SSE subscribe (synthetic method `GET-SSE`), registration create/delete, sub-token mint and
delegated-grant create/update/redeem/token-exchange (ADR-0109), and an MCP `tools/call` (synthetic method
`MCP`, status fixed `200`), with the site list kept in `docs/configuration.md`.

1. **Escape.** `path` and `subject` go through `escape_field`: every ASCII control byte (tab included), the
   space and the backslash become `\xNN`, as do C1 controls and U+00AD; LS/PS and every other Unicode
   format character (Cf) become `\u{XXXX}`. One event is exactly one line and **one field exactly one
   token**: a parser may split on the single ASCII space and read each field at its first occurrence. Non-ASCII whitespace (U+00A0, U+3000) passes through, so a
   Unicode-aware tokenizer can still be shadowed; split on 0x20 only.
2. **Verb invocations behind their own switch**, `RESTACT_ACCESS_LOG_INVOCATIONS` (default off), a scope
   widener on an already opt-in line, inert unless `RESTACT_ACCESS_LOG` is on. The grammar does not
   change; `path` is the concrete route including `:verb`, and the route *pattern* belongs on the span
   and metric. A second switch rather than widening the first, because silently adding a line per
   invocation would change a shipped deployment's log volume and redden count-based assertions
   (amends ADR-0028).

**Log hygiene (ruling 9).** The "escape first" rule extends to every `tracing` line in the crate:

- every caller-, guest- or deployer-chosen value is escaped — `escape_field` mid-line, `escape_for_audit`
  for the line's last free-form field — over the **whole rendered error**, not one named value;
- operator URLs pass `redact_url` before any boot line or error quotes them: userinfo is stripped; a
  value that does not parse, or carries an unaccounted `@`, becomes the fixed placeholder
  `<unparseable url>` and is never echoed, the accepted cost being that a bare `@` outside the authority
  is also mangled. `redact_url_in` also scrubs a `://…@` run inside free text; a string with no `@` takes a byte-identical fast path, and a spliced result is re-parsed before it is trusted. `redact_url` strips userinfo only: a credential in a query string is not its business
  (the boot refusals of D2 and the OpenBao `redact_secrets_url`, A3, handle that class). A JWK's key
  material is never `{:?}`-dumped;
- store and backend parse errors never echo stored values: a `Category::Data` serde error Displays the
  offending scalar, so object-store reads name the parse **position**, and PostgreSQL row mappers
  use fixed, position-free text per record kind;
- OpenBao HTTP error bodies are never echoed: only the status and a fixed class (`permission denied`,
  `not found`, `sealed`, `server error`, `request denied`).

**F-2.** A present but unparseable `deployments.json`/`registrations.json` makes `FsStore::open` refuse;
under `RESTACT_DATA_DIR` that is a fatal boot (durability was asked for, so no silent fall-back to
`MemStore`), and mid-life writes are refused with a generic 503 `unavailable` ([ADR-0150](0150-host-error-codes-registered-or-mapped.md)), never the raw parse
failure.

**Residuals.** The line carries the concrete path and subject in plain text on stderr, by design. The
invocation extension makes the access log the **unsampled per-route record** D5's overflow fold relies
on, so with `RESTACT_ACCESS_LOG_INVOCATIONS` off that control is not armed.

### D11 — Surfacing a trace id to a user: `Server-Timing: trace`, phase 3, errors only

**Deferred to phase 3 (not implemented).** When telemetry is enabled the host would emit
`Server-Timing: trace;desc=00-<trace-id>-<span-id>-<flags>` on responses with status **≥ 400 only**,
with the flags byte held constant or the header suppressed under a sub-1.0 ratio (otherwise a sampling
oracle), **never** for a request whose inbound context was adopted (D7), and added to
`Access-Control-Expose-Headers` in the same change. Host-asserted metadata carried as a response header
follows the draft's own precedent. `traceresponse` is declined: it is not in the published Trace Context
Level 2 draft or the IANA registry. ≥ 400 only because the need is "a user saw an error and has nothing
to quote". **This decision re-examines D8 in the same change.** Residual: `Server-Timing` renders in
browser devtools timing UI (acceptable; the value is a single `desc` string). A client affordance is not
part of this record; backends look up the full 32-hex id, no prefix. Phase 3 also covers D9 option B's
re-measurement.

### D12 — The OTLP transport: exact feature list, `http/json`, optional rustls TLS, and reqwest 0.13

```toml
opentelemetry-otlp = { version = "0.33", default-features = false,
  features = ["http-json", "reqwest-blocking-client", "logs", "internal-logs"] }
```

- **`http-json`**: pinned end to end so negative controls inspect a canonical, greppable encoding.
- **`reqwest-blocking-client`**: required, because `default-features = false` removes the default client
  and a bare `http-json` build fails at boot with `no HTTP client is configured`; its export runs on an
  SDK-owned `std::thread` and needs no tokio runtime.
- **`logs`**: `http-json` does not imply the logs signal.
- **`internal-logs`**: without it the SDK's export failures are invisible.

An explicit export timeout of **10 s** is set programmatically. Shutdown flushes spans, metrics and logs
each on its own host-spawned thread and waits at most 2 s in total.

**TLS.** `OTEL_EXPORTER_OTLP_ENDPOINT` and each per-signal endpoint accept `http://` (plaintext) and
`https://` (TLS); the scheme is the option and there is no flag. TLS is **rustls on the `ring`
provider** (reqwest's `rustls-no-provider` plus a direct `rustls` dependency on `ring`, which the host
already links through `ureq`); each exporter client carries its own `ring` rustls config ([ADR-0133 amendment of 2026-10-30](0133-client-https-trust-store.md)), so no
process-wide provider is installed. The `otel`
tree contains no `aws-lc-rs`, `native-tls` or `openssl` (a C TLS stack must not enter the process that
executes untrusted verbs) and exactly one `rustls`; `adr0100_c7a_supply_chain.rs` pins this and
`cargo deny check` runs with and without the feature. Trust roots are the **system CA store** via the
platform verifier, overridden by `SSL_CERT_FILE`/`SSL_CERT_DIR` (the private-CA route); a slim container
base needs `ca-certificates`. `OTEL_EXPORTER_OTLP_*CERTIFICATE` and `CLIENT_*` are refused at boot (D2)
because the SDK's http path has no CA option. There is **no skip-verify knob anywhere**.
Every signal gets its own HTTP client. An `http://` signal's client has an empty root set, so a plaintext
endpoint never needs a CA store and a redirect to `https` fails closed; an `https://` signal's client
verifies through the platform verifier. A trust store that cannot be loaded fails telemetry init with the
distinct `TrustStore` refusal naming the system trust store, `ca-certificates` and `SSL_CERT_FILE`, never
the URL.

**reqwest 0.13.** `reqwest-blocking-client` brings reqwest `^0.13` into the workspace, the version the
`restact` client also uses ([ADR-0133](0133-client-https-trust-store.md)). Consequences adopted knowingly: certificate verification uses the OS trust store with no opt-out, the
default crypto provider would change ring → aws-lc-rs (avoided by the `ring` choice above), and slim
bases need `ca-certificates`.

**No hand-written `opentelemetry_http::HttpClient` adapter over `ureq`.** It works and saves ~27 crates,
but makes this host the unlinked owner of timeout, error and certificate semantics on the one outbound
channel exempt from egress mediation, for a saving that lands only in builds that opted in.

**Residuals.** 0.x lockstep versioning across five OTel crates is the standing cost, contained by the
one-module rule. The exporter's dependency subtree is large relative to what it does, accepted because it
is the maintained implementation and absent from a default build.

## Non-goals

No protocol change (the one foreseen client-observable addition is D11's phase-3 header). No
verb-facing telemetry capability: no `telemetry` import, no span from guest code, no attribute a verb
can set; verb *output* never enters a signal. No `/metrics` route. No exporter destination from data and
no `*_HEADERS` read by this host (a backend credential lives on the collector). No `tracing` for its own
sake: a diagnostic site converts only if its stderr bytes are preserved. No claim that CI proves export.

## Alternatives considered

- **`otel` on by default.** Rejected on the feature convention: generic capabilities ship off.
- **`log` + `env_logger` instead of `tracing`.** No spans, structured fields or context propagation; the
  OTel bridges are `tracing`-first; closes only the "structured logging" half of ADR-0022's deferral.
- **A hand-written `ureq` `HttpClient` adapter** (D12). Unlinked ownership of the unmediated channel.
- **A host-side top-N route cap with an `other` bucket.** A weaker second implementation of the SDK's
  own fold, with an aggregate that no longer sums.
- **Route on spans only, rates derived by the collector's `spanmetrics`.** Span-derived rates inherit the
  sampling ratio and cannot be tested in CI with no collector. Counter-argument: an explicit limit below
  2000 makes the legibility attack cheaper while the SDK already bounds memory.
- **Prometheus `/metrics` on the host.** An operational route on a push-only service, needing a token.
- **`traceresponse` as the response header.** Unpublished and unregistered.
- **A long-lived SSE subscription span.** Not exported until closed, lost on `SIGKILL`.
- **Child exports its own spans / returns spans in `WireResponse`** (D9 A/B). Cost and wire growth.
- **Truncating an over-cap guest log line** instead of dropping it. Re-opens the forgery.
- **Widening `RESTACT_ACCESS_LOG` in place.** Changes shipped log volume.
- **Telemetry as REST:ACT objects.** High-volume and operator-facing; the objects stay authoritative.
- **A parent-based sampler honouring inbound `sampled`.** A 100× amplification primitive (D8).
- **`set_parent`/`add_link` at span creation for D8.** Infeasible with `tracing-opentelemetry` 0.34.
- **Link for every request** (D8; the dissent). Its case: the rule's strength would not depend on the
  embedder's auth posture, and link→parent is a pure widening later while parent→link is a visible
  regression. Parent was chosen because it yields one trace id across an embedder's proxy → sidecar →
  host with no new plumbing and keys the rule on the authorization kernel's single output rather than a
  second trust tier; the posture dependence is a residual.
- **A loopback-peer predicate for parent adoption.** There is no `ConnectInfo`, and behind a reverse proxy
  every request looks loopback, so it inverts into "admit everyone".
- **HMAC-pseudonymised `enduser.id`.** Declined: the field is the one the access log already records.
- **`opentelemetry-appender-tracing`.** Copies every event field and the body verbatim with no removal
  knob, incompatible with the binding principle (D6).
- **A `log` bridge.** Leaks credentials that dependencies log in headers (D1).

## Consequences

- The host gains structured, correlated diagnostics and an exporter absent from a default build,
  closing ADR-0022's deferral and making ADR-0015's report-don't-gate posture graphable.
- Two live holes close: a verb or a caller can no longer forge an operator-facing stderr line, and the
  WIT's per-tenant log promise becomes true.
- `tracing` becomes an unconditional dependency and the subscriber part of boot; an embedder wanting its
  own subscriber calls `telemetry::init` (or accepts the host's), a new embedder-visible contract.
- The access log's scope is operator-selectable (amends ADR-0028).
- reqwest `^0.13` and rustls on `ring` enter the `otel` tree.
- The host has a second outbound HTTP channel that egress mediation does not see.

## Residual risk

- **A misconfigured or hung collector is the likeliest real state.** `internal-logs` is on and the export
  timeout explicit, but a collector failing later is visible only in the SDK's diagnostics, the boot
  line cannot tell, and the batch buffer is lost on `SIGKILL`.
- **Metric legibility is attackable** (D5), compensated by visibility, strict binding and the access
  log, which is armed only with `RESTACT_ACCESS_LOG_INVOCATIONS`.
- **A grafted parent is admissible by design** for any non-anonymous principal (D8); its strength is the
  embedder's auth posture.
- **`enduser.id` rides raw** wherever the collector sends it (D4).
- **The exporter is an unmediated outbound channel** and the OTLP receiver an unauthenticated write port,
  which is why the binding principle exists.
- **Stderr byte-compatibility is test-enforced, not structural**; the snapshot harness stands between the
  conversion lane and scripts that grep exact lines.
- **The worker boundary** (D9): per-invocation guest-log buckets and a one-span invocation tree under
  process isolation.
- Implementation gaps tracked as issues: graft/metric performance details (D5, D8).

## Verification principles

Every absence assertion is paired with a presence assertion over the same payload. Guards are attacked,
not read: a pin is believed only after the mutation that should defeat it turned it red, with a negative
control that stayed green. Every stderr grammar is checked at process level (spawn the host, read its
stderr), not by a formatter's return value. CI never contacts a collector: the export path runs against
an in-repo stub receiver, and `--features otel` is built and audited, not pointed at a network. Tests are
the source of truth for the per-decision pins.

## References

- [ADR-0022](0022-review-hardening-decisions.md): the deferral this record closes (amended).
  [ADR-0028](0028-object-collection-listing.md): the access log (amended).
  [ADR-0015](0015-conformance-minimal-core.md): report-don't-gate. [ADR-0019](0019-process-isolation-backend.md):
  the worker D9 bounds. [ADR-0030](0030-object-binding-modes.md): binding modes (D5). [ADR-0044](0044-runs-as-owner.md)
  and [ADR-0084](0084-identity-invoker.md): the switched frame and `invoker` (D6).
  [ADR-0050](0050-postgres-active-active-backend.md): the feature-off precedent.
  [ADR-0087](0087-secrets-backend-and-mediated-mount.md) D8: the "`world.wit` byte-unchanged" phrasing.
  [ADR-0089](0089-verb-deployment-history.md): history objects stay authoritative.
  [ADR-0092](0092-path-scoped-sub-tokens.md): the sub-token principal shape.
  [ADR-0094](0094-mediated-outbound-call.md) D9: the egress outcome taxonomy and the mediated channel D7
  refuses to instrument. [ADR-0095](0095-typed-connectors-llm.md): the budget ledger.
  [ADR-0109](0109-delegated-tokens.md): `caller.kind=delegated` and the actor/grant attributes.
- External: OTLP/HTTP and the OTel SDK environment-variable and `TRACEPARENT` carrier conventions;
  W3C Trace Context (Level 2 draft, `Server-Timing` `trace`); the stable HTTP semantic conventions.

## Amendment (2026-11-10, restact/restact#74, restactd#1149): a server-ended deadline is 504

The core draft answers a request the server ends at its own deadline with `504` `timeout`, and `408` only for a request whose content was still arriving. Read this record's `408` for a deadline as `504`.
