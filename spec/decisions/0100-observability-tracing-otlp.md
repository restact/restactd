# ADR-0100 — Observability for the reference host: `tracing` in, OTLP out (span tree, metrics budget, guest-log limiter, access-log scope)

- Status: accepted (2026-09-29, C.10 close-out — stages C.7a through C.10 all merged and gated)
- Date: 2026-09-22
- Feature token: **none, by design.** A discovery token advertises something a client can *use* —
  a route, a media type, a function, a field. This record adds none: no route (there is
  deliberately no `/metrics`), no media type, no WIT change (D6), and in phase 1 no request or
  response field. A conforming client cannot tell a telemetry-enabled host from one that is not,
  and MUST NOT be able to: nothing in a client's behaviour may depend on whether the operator is
  watching. A token would also be a disclosure of its own — `host/src/discovery.rs:280-306`
  computes tokens from live state, so a `telemetry` token would tell every anonymous caller the
  operator's monitoring posture. The one client-observable artefact this record foresees is the
  phase-3 `Server-Timing: trace` response header (D11), which is host-asserted metadata and grants
  lookup only; if a later phase makes any client behaviour conditional on it, that phase files its
  own token.
- Env flag: `RESTACT_LOG` (D3), `RESTACT_LOG_FORMAT` (D3), `RESTACT_GUEST_LOG_CEILING_PER_SEC` /
  `RESTACT_GUEST_LOG_RATE_PER_SEC` / `RESTACT_GUEST_LOG_BURST` / `RESTACT_GUEST_LOG_MAX_BYTES`
  (D6), `RESTACT_ACCESS_LOG_INVOCATIONS` (D10), plus the standard `OTEL_*` set — principally
  `OTEL_EXPORTER_OTLP_ENDPOINT`, `OTEL_SDK_DISABLED`, `OTEL_TRACES_SAMPLER`,
  `OTEL_TRACES_SAMPLER_ARG`, `OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES` (D2, D8). The
  compile-time switch is the `otel` Cargo feature, **off by default** (D1). No `OTEL_*_HEADERS`
  spelling is ever read by this host (D12).

## Context

[ADR-0022](0022-review-hardening-decisions.md)'s "Still deferred" list (`:111`) has carried
*"structured logging/metrics + `/readyz`"* since the first full review. `/readyz` shipped
(`host/src/lib.rs:1379`, routed at `:1408`). Structured logging and metrics did not. At the
440b8a79 pin this host has:

- **no `tracing` and no `log` crate at all** — `host/Cargo.toml` names neither, and `host/src`
  carries **148 `eprintln!` occurrences** — 19 in `lib.rs`, 15 in `wasm_exec.rs`, 12 in
  `process_exec.rs`, 32 across `pg/`'s four modules (`shared.rs` 12, `events.rs` 12, `mod.rs` 5,
  `coordinator.rs` 3), 9 in `secrets.rs`, 10 of them in the in-crate test module `http_tests.rs`,
  and the rest scattered — as its only diagnostic channel;
- **no request id and no `traceparent` handling** anywhere;
- **no metrics of any kind**, so ADR-0015's "budgets are reported, not gated" posture reports into
  a CI log nobody graphs;
- **an access log that is opt-in, half-scoped and unescaped.** `RESTACT_ACCESS_LOG`
  (`host/src/lib.rs:2255`, documented at `docs/configuration.md:170` as *"data-plane + `GET /v1`
  access"*) writes `access method={method} path={path} subject={subject} status=…` at
  `host/src/lib.rs:2264-2270` — with `path` and `subject` **interpolated raw**. A caller who can
  reach the data plane with a crafted object path can therefore forge a second stderr line today,
  including a `warning:` or `egress-audit:` one. It also never fires for a verb invocation, so the
  one plane where authorization is most interesting leaves no unsampled record;
- **a guest log channel whose documented rate limit does not exist and whose message is
  unescaped.** `wit/world.wit:50` promises *"Subject to per-tenant rate limits"*; the
  implementation is `eprintln!("[guest {} log {level:?}] {message}", self.verb)` at
  `host/src/wasm_exec.rs:1022` — one unbounded, unescaped write per call. A verb can forge a
  `notice:`/`warning:`/`access `/`egress-audit:` line today, and can emit them without limit;
- **two pinned audit grammars** that are the current system of record for outbound calls —
  `egress-audit:` (`host/src/egress.rs:1563`) and `llm-audit:` (`host/src/llm.rs:775`), each of
  which escapes its caller-influenced fields through `escape_for_audit`
  (`host/src/egress.rs:1508`) — **but not the subject**: both interpolate `principal.label()` raw
  (`host/src/egress.rs:1566`, `host/src/llm.rs:778`). D10 escapes `subject` on the access log, which
  leaves the two planes asymmetric; the call is recorded there as a **residual, not a fix**, because
  changing an audit grammar's bytes is its own change with its own downstream greps, and a subject
  is not caller-chosen on any authenticated path. Since B.6 cluster 7a (2026-09-23), `secrets.rs`'s
  third audit grammar, `secrets-audit:` (`host/src/secrets.rs:689-708`), escapes **both**
  `path` **and** `principal` with `crate::egress::escape_field` (`\xNN` for ASCII controls, the
  space and the backslash — the D10 access-log treatment, not `escape_for_audit`) — a deliberate,
  ruled byte change over this cluster's own original conversion (review-B6-c7a.md m-4), which makes
  the three audit grammars asymmetric with each other, not only with the access log;
- **a worker re-exec path with no async runtime** (`host/src/lib.rs:888-889` returns
  `run_worker(&builder)` before the `tokio::runtime::Runtime::new()` at `:893`) whose spawn
  removes exactly four environment variables (`host/src/process_exec.rs:176-179`:
  `RESTACT_ISOLATION`, `RESTACT_QUOTA_FUEL`, `RESTACT_QUOTA_CALLS`, `RESTACT_JWT_SECRET`), so a
  child would inherit every `OTEL_*` variable in the parent's environment.

This record is the decision vehicle for closing that gap. It is drafted **before any code**, and
it is upstream-first: the downstream consumer (`cognitivegears/tabularasa`) prepared the design as
`docs/futurestate/observability.md`, put it through a six-expert board on 2026-09-21
(`docs/futurestate/board/board-report.md`, tallies in `votes.md`, sourced findings in
`research-memo-1.md`/`-2.md`/`-3.md`), and its owner ruled on the six open items on 2026-09-22.
Every finding this record cites as `RA*`/`RB*`/`RC*` is that board's research pass; every `file:line`
was re-verified against this checkout at the 440b8a79 pin while drafting, and the handful that had
drifted are cited here at their true positions (see "Citation corrections" below).

**The ground for "off by default" is this repo's own feature convention, not host purity.** A
standing rule downstream says no client-specific software enters the host; its owner clarified
mid-board (2026-09-21) that the rule targets *client-specific* software, and that a dependency
which enables observability **generically, for every application**, is judged on its own merits —
maintainer burden, protocol purity, feature conventions. So D1's default rests on `host/Cargo.toml`'s
`[features]` block (`:24-39`) and nothing else. The `openbao` comment there is the precedent that
matters, because it ships **off** while stating it costs nothing:

> ```
> # Optional OpenBao secrets backend (ADR-0087 D2, tranche b: the `postgres`
> # precedent above — off by default, zero new dependencies in a plain build).
> # `ureq` + rustls are ALREADY unconditional host dependencies (they back OIDC
> # JWKS fetch, `host/src/oidc.rs`), so this feature adds no new crate at all —
> # it gates only `host/src/secrets_openbao.rs`'s adapter code and
> # `host/src/secrets.rs`'s selection logic that constructs it.
> ```

"Off by default" here is therefore not a dependency-cost argument. It is the house posture for a
generic capability: the embedder opts in, in the manifest its own conventions declare
authoritative.

**What this record does not propose.** No protocol change. `traceparent` is W3C Trace Context, a
transport-level HTTP standard any server may honour; OTLP export is invisible to clients; the WIT
world stays byte-unchanged (D6); no new route, media type or discovery token appears. The
consumer's client and the conformance suite keep working against a host built without the feature,
because there is nothing to detect.

### Citation corrections (the proposal's line numbers, re-verified here)

- `deny.toml:12` is a bare comment separator. The sentence that matters is `deny.toml:3-8`, and it
  declares **two** scopes, not one: a root `cargo deny check` covers host + conformance, while the
  workspace-excluded js-runner needs its own `--manifest-path … --config deny.toml` run. D12 is
  written against the two-scope shape.
- `wit/world.wit`: the `host` interface opens at `:47`, the per-tenant sentence is `:50`, the
  function is `:51`, the interface closes at `:52`. "Byte-unchanged" in D6 means `:46-52`.
- `host/src/wasm_exec.rs:1017` is the empty `types::Host` impl; the `host.log` implementation is
  `:1019-1024` with the unescaped `eprintln!` at `:1022`.
- `host/src/egress.rs`: `dispatch` is `:1348`; the `validate` refusal arm that audits with the
  caller-supplied `req.connector` is `:1359-1366` (the `audit`/`meter` pair at `:1363-1364`).
  `:1368-1375` is the per-caller egress quota gate, a different branch.
- `host/src/invoke.rs`: `run_wasm_blocking` is `:28-50` (signature at `:35`).
- `host/src/llm.rs:233` is the production site (`let requested_model = req.model.clone();`);
  `:1612-1620` is a test-module comment that names `requested_model` a caller/owner-authored
  string. The production site is what D5 rests on.
- **`Principal` carries no mechanism and no "agent" class.** `host/src/auth.rs:28-48` holds
  `subject`, `scopes`, `roles`, `groups`, `claims`, `sub_scope`; `is_anonymous()` is
  `subject.is_none()` (`:77-79`) and `label()` is `subject` or `"anonymous"` (`:81-83`). So
  `restact.caller.kind` (D4) is `anonymous` | `user` | `sub-token` and nothing else, the
  authentication *mechanism* is recorded where it is known — inside `authenticate_request`
  (`host/src/lib.rs:2095`, trusted-header at `:2099`, OIDC at `:2102`, HS256 by fall-through) —
  and **`agent` is not a host-visible caller class at this pin.** The proposal's attribute table
  listed `agent` and `trusted-header` as caller kinds; that is a downstream classification and is
  corrected here rather than mirrored.

## Decision

### The principle that binds all twelve — telemetry is never the system of record

Stated first because six of the twelve decisions below lean on it. Verb deployment history
(ADR-0089's history objects), spend (ADR-0095's budget ledger, where `budget/state` is the brake),
and the stderr audit lines remain **authoritative**. Admission never consults OTel. A grafted,
dropped, folded or unsampled span changes no decision the host makes.

This is a security statement before it is a durability one: an OTLP receiver is an
unauthenticated write port, so the OTLP *copy* of an audit record is forgeable by anyone who can
reach the collector, while the object and the stderr line are not. It is also the answer to every
"then telemetry is lossy" objection below (D5's overflow fold, D8's grafted parent, D9's
span-less child): the loss is a loss of *legibility*, never of record. Where a decision below
weakens legibility, it names the unsampled record that survives.

### D1 — `tracing` is the instrumentation API; OpenTelemetry is only an exporter, behind an `otel` feature that is off by default

**Mechanism.** `tracing` and `tracing-subscriber` (feature `env-filter`) become **unconditional**
host dependencies. Every diagnostic — today's 148 `eprintln!` sites, the audit lines, the access
log — becomes a `tracing` event; every request, invocation, store operation and outbound call
becomes a `tracing` span. Behind a new `otel` feature, with `default = []` preserved
(`host/Cargo.toml:24-25`): `opentelemetry`, `opentelemetry_sdk`, `tracing-opentelemetry` (spans),
`opentelemetry-appender-tracing` (log records) and `opentelemetry-otlp` (D12's exact line).
`opentelemetry-prometheus` is deprecated upstream and is not used.

**Amendment (2026-09-22, B.4 fix round 1).** `tracing-subscriber`'s `json` feature is dropped from
the dependency line above: D3's stderr JSON format is a hand-written `serde_json` object (the same
`FormatEvent` that rules out every built-in text formatter for RA6's span-prefix reason also rules
out the crate's built-in `.json()` layer), so the feature was never referenced anywhere in this
tree and only compiled `tracing-serde` into every build for nothing.

**Amendment (2026-09-22, logbridge credential-leak fix).** `tracing-subscriber`'s dependency line
gains `default-features = false`, restated with `default`'s own feature set minus `tracing-log`:
`env-filter` (D1's own addition, never a default), `ansi`, `fmt`, `smallvec`, `std`. The defect:
`tracing-subscriber`'s `default` feature set includes `tracing-log`, and `try_init()`
(`install_subscriber` below) installs a `LogTracer`
(`tracing-subscriber-0.3.23` `src/util.rs:68-74`) that bridges **every** `log::` record — not just
this crate's own instrumentation — into the process's one `tracing` subscriber, and therefore into
D3's stderr formatter, gated only by `RESTACT_LOG`. `ureq` 2.12.1 logs the full outbound request
prelude (method, path, and **every header**) at `debug` (`ureq/src/unit.rs:480-489`), redacting
only `Authorization` and `Cookie` — a fixed, small allowlist that does not know about a connector's
own header names. The mediated-egress path (`egress.rs`'s `send`, D5/D6) sends a connector's
spliced headers through exactly that `ureq` call — so a resolved secret spliced into any
OTHER header (the defect report's example: an `x-api-key`, the shape ADR-0095's typed `llm`
connector uses) printed to stderr, verbatim, on any host with `RESTACT_LOG=debug` (or any
`RESTACT_LOG` directive enabling the `ureq::unit` target) reaching a mediated-egress connector.
Before this ADR's B.4 landed `tracing-subscriber` as an unconditional host dependency, there was no
`log` backend in the host at all, so this could not happen — `RESTACT_LOG` is new, and turning it up
must never turn on a channel that prints a resolved credential.

The fix removes the bridge at its root rather than trying to widen `ureq`'s own redaction allowlist
(a per-dependency denylist is unbounded — the NEXT `log`-based crate this host links against, or
the next header name a connector splices into, would reopen the same hole) or filtering the
`log`/`tracing-log` target downstream (D6's `export_filter` allowlist governs the OTLP *export*
path only, stage C; it does not run in front of D3's stderr layer, and stage B has no OTLP export
at all). With `tracing-log` absent from the build, `log::debug!` records are dropped exactly as
they were in every host built before this ADR — the host's own `tracing` instrumentation, D3's
stderr grammar, and `RESTACT_LOG_FORMAT` are all unaffected, verified byte-identical by the
existing `adr0100_telemetry_boot.rs`/`adr0100_span_stderr_unchanged.rs`/
`adr0100_guestlog_accesslog.rs` suites (all green, unmodified, after the feature-list change).
`cargo tree -e features -p tracing-subscriber` (and, for completeness, `cargo tree -e features
--all-features` over the whole workspace) confirms no other crate in this host's dependency tree
re-enables `tracing-log` — Cargo features are additive across the graph, so a single re-enabler
anywhere would defeat this fix silently; a future dependency bump that adds one must be caught by
re-running that check, not assumed.

**The rule going forward:** this host's `tracing` subscriber must never bridge `log` records while
any dependency in the tree logs request headers (or any other potentially-credential-bearing
material) through the `log` facade. A future increment that has a real use for `log`-record
capture (e.g. stage C wanting a third-party crate's diagnostics in the OTLP log signal) must run
`log` records through the SAME `export_filter` targeted allowlist D6 already applies to `tracing`
events — never a bare `tracing_log::LogTracer::init()` — so a third-party crate's uncontrolled
`log::debug!` call can never reach stderr (or an exporter) by dependency default.

Regression coverage: `host/tests/adr0100_logbridge_credential_leak.rs`, a black-box test that
spawns the real binary, drives a real governed connector + governed secret reference through the
file secrets backend and ADR-0094's `POST /demo/egress` shim under `RESTACT_LOG=debug`, and asserts
a canary secret spliced into a non-`Authorization`/`Cookie` header (i) is present at a real loopback
upstream (the positive control — proof the reproduction exercises the real splice-and-send path)
and (ii) never appears on stderr.

Exactly **one module**, `host/src/telemetry.rs`, knows OpenTelemetry exists. Inside it, one facade
is the only place a span-attribute key or a metric-instrument name is minted; no other file names
one. `pub fn init(config: TelemetryConfig) -> Result<TelemetryGuard, TelemetryError>` is the
**public embedder API**: idempotent (a second call returns a guard that owns nothing), safe to
call in the `RESTACT_WORKER` child, and it installs the subscriber. It is public because an
embedder prints boot diagnostics *before* it calls `restact_host::run()` — in the consumer's
binary at `src/main.rs:191,328,389`, with `run()` at `:393` — so a subscriber installed inside
`run()` would miss them. The corollary is the reason `init` must be worker-safe: an embedder that
initializes before its own boot path also initializes in the re-exec'd worker, whose entry is the
same `main`.

`init` builds a layered subscriber, every layer carrying its OWN `.with_filter(...)`, never a bare
`.with(...)` mixed into the registry (a bare `Layer` acts as a GLOBAL gate on `tracing`'s
callsite-interest cache, ahead of every per-layer filter — **amended 2026-09-29, C.10 (C10-dec-1)**,
below): (1) the stderr layer of D3, filtered by an `EnvFilter` built from `RESTACT_LOG`, default
`warn,restact_host=info,restact.=info` (D3's 2026-09-22 B.6 step 0 amendment — narrowed from a
bare `info` the moment the subscriber existed made that bare default itself a byte-identity
regression); (2) when and only when D2 admits it, the OTLP trace layer and a log appender carrying
D6's hard-coded target filter, EACH additionally filtered by `export_filter()`'s crate-owned-target
allowlist composed with a fixed `LevelFilter::INFO` ceiling — independent of `RESTACT_LOG` entirely
(C10-dec-1); and a metrics reader carrying D5's views (metrics use the OTel API directly, outside
`tracing`'s filter chain, and are unaffected by either filter). No `unwrap`/`expect`
in `init`; a failure surfaces as a `fatal:` stderr line and a refused boot, matching the secrets
backend precedent (`host/src/secrets.rs:439,443,451,459,472`). The `TelemetryGuard` flushes and
shuts the providers down **off** the runtime's main task (a shutdown on the runtime thread can
deadlock).

**What a test pins.** Structural pins in the single-accessor style the consumer uses downstream
(`cognitivegears/tabularasa` `src/wake_tests.rs`: a source-shape test asserting that a named
environment variable is read in exactly one place). Scoped to what this change introduces, because
the existing tree is already wider than a naive pin would allow — `RESTACT_WORKER` is read at four
sites today (`host/src/lib.rs:304`, `:888`, `host/src/wasm_exec.rs:1782`,
`host/src/egress.rs:1307`), and `host/src/` holds 62 `env::var`/`env::var_os` calls: (i)
`telemetry.rs` contains **exactly one** read of `RESTACT_WORKER`, and those four existing reads are
named in the pin as unchanged, so a fifth telemetry-motivated read fails it; (ii) no `OTEL_`-prefixed
string literal, and no `env::var`/`env::var_os` of an `OTEL_*` name, appears **outside**
`telemetry.rs`; (iii) no `"restact."`-prefixed attribute-key or instrument-name literal appears
outside the facade; (iv) `init` called twice yields one subscriber and one provider set; (v) the
embedder's boot path, run in both the server and the worker process, installs a subscriber in both
and an exporter in neither (the worker half is D2's).

**Residuals.** (a) `tracing` + `tracing-subscriber` and their transitive set land in **every**
build, including a default one — unlike the `otel` set, this cost is unconditional and is
accepted, because an instrumentation API behind a feature would mean two spellings of every
diagnostic site. (b) Every Rust OTel crate is still 0.x and versioned in lockstep, with Traces and
Metrics beta; confining them to one module makes a bump a one-file change but does not make it
free, and upstream CI lanes that build `--all-features` will compile the feature on every run.
(c) A structural "only the facade mints keys" pin is a source-shape pin: it can be walked by
building a key from fragments. It is believed only once the mutation that should defeat it has
been run, with a negative control that stays green.

### D2 — No endpoint, no exporter — decided by this module, not by the SDK

**Mechanism.** `telemetry::init` builds **no exporter** unless `OTEL_EXPORTER_OTLP_ENDPOINT` (or a
per-signal `OTEL_EXPORTER_OTLP_{TRACES,METRICS,LOGS}_ENDPOINT`) is set; it honours
`OTEL_SDK_DISABLED=true` by building none regardless; and it **never** builds one when
`RESTACT_WORKER` is set, through the single accessor of D1. The check happens **before** any
builder's `.build()` is called. Every field the host wants deterministic — endpoint, protocol,
timeout — is set programmatically.

That ordering is the whole guard, and it is load-bearing because of how the crate reads the
environment (**RA7**): each resolver (`resolve_protocol`, `resolve_timeout`,
`resolve_compression_from_env`, `read_env_var`/`read_enum_env_var`) runs during `.build()`, never
at `builder()` and not again at first export, and each short-circuits on the programmatic value
before touching `std::env::var`. There is no global "disable env reading" switch to rely on, so
"no endpoint, no SDK" is a property of **this module's own presence check**, not of the SDK.

**What a test pins.** (i) No endpoint set → no exporter constructed and zero bytes reach a stub
receiver; (ii) `OTEL_SDK_DISABLED=true` with an endpoint set → likewise; (iii) `RESTACT_WORKER=1`
with an endpoint set → likewise, asserted from the child process's own behaviour and not only from
the parent's configuration; (iv) the structural pins of D1 (ii); (v) each of (i)–(iii) paired with
a positive control — endpoint set, server process, no kill switch → bytes **do** arrive — so no
absence assertion can pass vacuously.

**Residuals.** `OTEL_SDK_DISABLED` is honoured by this module, not by the SDK on the host's
behalf, so the honouring is ours to test and ours to keep true across a crate bump. And upstream
CI never sets an endpoint (a standing zero-cost rule downstream, kept here because a CI leg that
opens a socket to a collector is a leg that can hang): the export path is exercised against an
in-repo stub receiver, not a real backend, so "it exports correctly to product X" is never a claim
this repo's CI makes.

**Amendment (2026-09-25, C.7a review M-2/I-1) — two boot refusals, checked in this same presence
check, before any exporter is built.** Each applies **only when an exporter would be built** (an
endpoint set, `OTEL_SDK_DISABLED` not `true`, not a `RESTACT_WORKER` child) — never on a build that
would export nothing anyway — and each exits non-zero with a `fatal:` line that names the variable
and **never** its value:
1. **The headers refusal.** `OTEL_EXPORTER_OTLP_HEADERS`, or any of its three per-signal spellings
   (`…_TRACES_HEADERS`, `…_METRICS_HEADERS`, `…_LOGS_HEADERS`), is set. This host reads none of
   them (stated in this ADR's own metadata above) precisely so a backend credential can never ride
   on every export request — refusing to boot with one set, rather than silently ignoring it, is
   what keeps "never reads it" from silently degrading into "never reads it, but boots anyway while
   the operator believes it configured a credential".
2. **The endpoint-shape refusal.** Any endpoint variable — the base URL or a per-signal one —
   carries URL userinfo (`http://user:password@…`), or a query string or fragment (`?…`/`#…`). An
   OTLP endpoint is a plain URL; a query string is exactly where an operator would be tempted to
   put a token, and a fragment is client-side-only syntax that has no defined server meaning to
   misplace one into either way. Without this refusal, a userinfo or query-string credential would
   reach the boot line verbatim (redacted only for userinfo, by `redact_url`, D3) and the SDK's own
   `internal-logs` network-error diagnostics.

Both are pinned in `adr0100_c7a_endpoint_guards.rs` (the headers refusal at
`c7a_pin3_headers_with_endpoint_refuse_boot_naming_the_variable`, :190; the userinfo refusal at
`c7a_pin4_endpoint_userinfo_is_refused_without_echo`, :278) — `adr0100_c7a_boot_line_and_query.rs`
holds only the query-string/fragment half of the endpoint-shape refusal — with a same-shaped
control (the identical endpoint minus the offending part boots normally).

### D3 — Stderr stays byte-identical: a hand-written `FormatEvent`, an opt-in JSON format, one `telemetry:` boot line

**Mechanism.** The default stderr layer is a **hand-written `FormatEvent`** that visits the
event's `message` field and writes exactly that plus `\n`. This is not a preference: **RA6**
compiled and ran the alternatives and found that no configuration of the built-in formatters —
`without_time()`, `with_target(false)`, `with_level(false)`, `.compact()`, even a custom
`fmt_fields` that writes only `message` — can suppress the span-context prefix (`myspan: `) that
`Format<Full>` and `Format<Compact>` write unconditionally whenever an event has an entered-span
scope. A 48-line `FormatEvent` was verified byte-exact: an event with two structured fields, in an
entered span with its own field, printed `hello world\n` and nothing else.

Byte-identical therefore means byte-identical for every pinned grammar: `fatal:` and `error:`
openings, the consumer's three `warning:` strings, `access …` (`host/src/lib.rs:2266-2269`),
`egress-audit:` (`host/src/egress.rs:1563`), `llm-audit:` (`host/src/llm.rs:775`) and the
`[guest …]` prefix (`host/src/wasm_exec.rs:1022`). A converted site keeps its message string
verbatim and adds structured fields **alongside** it, so stderr is unchanged and an OTLP log
record carries the fields as attributes:

```rust
// illustrative, not the implementation
tracing::info!(target: "restact.audit.egress",
    connector, principal, method, target = %escaped_target, outcome, status,
    bytes_in, bytes_out, wall_ms,
    "egress-audit: connector={connector} principal={principal} …");
```

`RESTACT_LOG_FORMAT=json` switches the layer to one JSON object per line whose top-level keys are
exactly `ts`, `level`, `target`, `trace_id`, `span_id`, `message` and `fields`; the event's own
fields nest **under** the `fields` key and can never shadow a canonical one — an event field named
`level` or `target` (the `target = %escaped_target` field in the conversion example above, for
instance) lands at `fields.target`, never replacing the top-level `target` the layer itself sets
from the event's metadata (B.4 fix round 1 amendment, 2026-09-22: the first implementation inserted
fields at the top level, so a field literally named `target`, `level`, `ts`, `trace_id` or
`span_id` silently overwrote the canonical value). It is opt-in and it is the **only** format in
which a correlation handle appears on stderr — which is also why D9's child process has no
correlation handle in the default format.

**One boot line, on the server process only.** It opens `telemetry:` — a new opening, deliberately
neither `warning:` (which means a safety rule was overridden) nor `notice:` (a channel the
consumer deleted in 2026-07 and pins at zero). Exactly one of:

```
telemetry: off (no OTEL_EXPORTER_OTLP_ENDPOINT)
telemetry: off (OTEL_SDK_DISABLED)
telemetry: off (otel feature not compiled)
telemetry: otlp http://otel-collector:4318 traces,metrics,logs sampler=1.0 enduser=raw export=ok
telemetry: otlp http://otel-collector:4318 traces,metrics,logs sampler=1.0 enduser=raw export=failed(error)
```

**Amendment (2026-09-22, B.4).** `telemetry: off (otel feature not compiled)` is a stage-B cell,
added to the grammar the same change that lands `host/src/telemetry.rs`: on a build without the
`otel` Cargo feature (stage B — every build until stage C ships it), an endpoint IS configured
(`OTEL_EXPORTER_OTLP_ENDPOINT` or a per-signal spelling, and `OTEL_SDK_DISABLED` is not `true`) but
there is nothing to build the exporter WITH, so the line says so rather than silently landing on
the "no endpoint" cell, which would misstate the operator's own configuration back to them. `OTEL_SDK_DISABLED`
still wins over an endpoint being set — the cell precedence is `OTEL_SDK_DISABLED` first, then "an
endpoint is configured", then "no endpoint", mirroring D2's own check order. Stage B builds no
exporter under **any** input; this cell exists purely so an operator who has half-configured OTLP
export on a stage-B build gets an accurate diagnosis instead of a claim that no endpoint was set at
all.

Grammar: `telemetry: off (<reason>)`, or `telemetry: otlp <endpoint> <signals> sampler=<ratio>
enduser=raw export=<ok|failed(<class>)>`, with `<signals>` a comma-joined subset of the fixed
sequence `traces,metrics,logs` and `<class>` a closed enum, never an error string. `enduser=raw`
states the D4 subject posture on the line, per the consumer owner's Q2 ruling. The `export=` term
is the point of the line: a **bounded, non-fatal `force_flush()`** runs right after init and the
line is printed once it returns or its **2 s** deadline expires, because **RA9** measured that an
explicit `force_flush()` *does* return the export error (`Err(InternalFailure("HTTP export failed:
network error"))`) while the automatic background batch export's failures surface only through the
SDK's `internal-logs` channel — which here has a subscriber, but only after this line. Honest cost:
with an endpoint set and unreachable, boot is up to 2 s slower and the line arrives that late; with
no endpoint, no flush is attempted and there is no delay. The bound is a constant in phase 1, not a
knob. **The worker prints nothing.**

**Amendment (2026-09-22, B.6 step 0; corrected in the same step's fix round).** The DEFAULT
`RESTACT_LOG` (unset only; an explicit value is still taken verbatim) is narrowed from a bare
`info` to `warn,restact_host=info,restact.=info` — mirroring `export_filter`'s (D4) own two
admission shapes (this crate's `::`-separated module-path prefix, and its `.`-separated
custom-target prefix), rather than a single bare `restact` prefix, which would ALSO admit any
future `restact`-*named* third-party dependency with no boundary check at all. (The fix round
also dropped a redundant third entry, `http.server=info`, from an earlier draft of this default:
`http.server` is a facade SPAN NAME, not its target — no facade `info_span!` overrides `target:`,
so that span's real target, `restact_host::telemetry::facade`, was already admitted by
`restact_host=info`.) This narrowing exists because a bare `info` default admitted third-party
crates' own `tracing` INFO events too (e.g. rmcp's "Service initialized as server") — events that
reached nowhere before B.4 installed the subscriber, which made the bare default itself a D3
byte-identical regression the moment that subscriber existed.

**This narrows byte-identity for third-party INFO/DEBUG/TRACE events only — WARN and ERROR from
anything else's own `tracing` instrumentation still reach stderr on the default. (`log`-crate
records are a separate matter and never reach stderr: the host builds `tracing-subscriber` without
`tracing-log`, per the log-bridge amendment above, so no `log` record is bridged at any level.) The
ruling chose `warn` (an operator should keep seeing these) over `off` (which would have
been byte-identical for this class too); either way, the default stderr is **not** byte-identical
to pre-B.4 for third-party WARN/ERROR — only for INFO-and-below events from anything that is not
this crate's own instrumentation.

**Amendment (2026-09-29, C.10 — C10-dec-1): OTLP export is decoupled from `RESTACT_LOG`.**
Before this amendment, `install_subscriber`'s otel branch added `RESTACT_LOG`'s `EnvFilter` as a
BARE `.with(filter)` layer alongside the stderr layer, ahead of the trace and log export layers in
the same `Registry` — a bare `Layer` mixed into an otherwise per-layer-filtered registry acts as a
GLOBAL gate on `tracing`'s callsite-interest cache, not a filter scoped to the layer it was written
next to. **R2-1** (the C.7b review round 2) proved this live: under `RESTACT_LOG=warn`, the INFO
`http.server`/`restact.auth` request spans were never *created* at all, so the trace layer's own
`export_filter()` never got a chance to admit them, and every allowlisted log record lost its trace
id along with them. Raising or lowering stderr's own verbosity was silently changing what left the
box — exactly the coupling this ADR's D2/D6 design never intended.

**The fix.** `RESTACT_LOG`'s `EnvFilter` now filters the stderr layer ONLY, via
`layer.with_filter(filter)` (`telemetry.rs:878`) — every layer in the registry is now
per-layer-filtered, so callsite interest is the union of all filters, and no layer's admission
depends on another layer's filter. In its place, the OTLP trace layer and the log appender layer
each carry their OWN fixed ceiling, wholly independent of `RESTACT_LOG`: `export_filter()`'s
crate-owned-target allowlist (D6) composed with a fixed `tracing_subscriber::filter::LevelFilter::INFO`,
applied as a SEPARATE combinator at each export layer's own construction site
(`trace_layer`, `telemetry.rs:2841`; `log_layer`, `telemetry.rs:3496`) — never folded into
`export_filter()` itself, because `spans_tests.rs`'s `install_capture()` reuses `export_filter()`
for level-agnostic facade-shape testing with no export layer at all.

**The operator consequence.** `RESTACT_LOG=off` or `RESTACT_LOG=warn` no longer narrows what
exports: a normal request still exports its full INFO span set and the allowlisted log records
still carry trace ids, regardless of stderr's own verbosity. The converse also holds and is
equally load-bearing: raising stderr verbosity (`RESTACT_LOG=debug` or `trace`) never widens
export past the fixed INFO ceiling — a DEBUG-level event on a crate-owned target becomes visible on
stderr but is never exported. One casualty of the fixed ceiling: `restact.sse`'s only event (the
subscribe marker) is DEBUG-level (`lib.rs:2978`), so it is on the body allowlist but can never
export at any `RESTACT_LOG` setting — it is a dead allowlist entry under this ceiling (see the
residuals list and `docs/configuration.md`). Guest `host.log` targets stay excluded from export in
both directions, unchanged from D6 (the D6 carry) — they were never admitted by `export_filter()`
in the first place, so decoupling the ceiling from `RESTACT_LOG` does not touch them.

**What a test pins.** (i) **Process-level** stderr snapshot tests for every pinned grammar, before
and after conversion — a new harness, because the existing audit tests assert the formatter's
*return value* and not stderr at all (`host/src/egress.rs:5710` asserts
`line.starts_with("egress-audit: ")` on a returned `String`); (ii) each boot-line cell, character
for character, including "the worker prints no line"; (iii) `RESTACT_LOG_FORMAT=json` yields one
parseable object per line carrying `trace_id` when a span is active; (iv) the misconfigured-endpoint
control: endpoint at a closed port, host boots, `/healthz` (`host/src/site.rs:28`) and `/readyz`
(`host/src/lib.rs:1379`) stay 200, no request exceeds its bound, and SIGTERM exits within the
bounded shutdown flush (the C.7a 2s bound, plus slack) —
**amended 2026-09-29 (ADR-0100 C.10, M-1):** the line does NOT say `export=failed(...)` for this
control. The post-init `force_flush()` (this section's own mechanism paragraph) has nothing queued
at boot — no span or log record has been created yet — so it returns trivially successful whatever
the endpoint's reachability, and the boot line reads `export=ok` for a closed-port endpoint exactly
as it does for a reachable one. `export=failed(...)` therefore never fires from the D3(iv) control
as originally specified; it would require SOMETHING queued before the post-init flush runs, which
phase 1's boot sequence never does. `adr0100_c10_misconfigured_endpoint.rs` pins the corrected
liveness/health/bound clauses above, plus this `export=ok` fact, instead of a reachability probe
this ADR's C.10 ruling declines to add. That test's own shutdown assertion is NOT the coverage for
the shutdown bound: its endpoint is a closed port, and a closed port refuses the connection
instantly (ECONNREFUSED), so nothing is ever queued for the bounded flush to wait on and shutdown
finishes fast **regardless** of the bound's value — the control is inherently insensitive to it.
The bound is pinned by `adr0100_c7a_shutdown.rs::c7a_pin7b_hung_collector_exit_is_bounded`, whose
hung-collector endpoint (accepts a connection, never answers) is the shape that actually blocks on
the bound; breaking the bound (removing/inflating `telemetry.rs`'s `SHUTDOWN_BOUND`) reddens
`c7a_pin7b`, not `adr0100_c10_misconfigured_endpoint.rs` (verified live: state-C10.md §Mutations).

**Residuals.** (a) The snapshot harness spawns a process, so it is slower and load-sensitive, and
belongs in a serial lane. (b) **The default `RESTACT_LOG` (`warn,restact_host=info,restact.=info`,
B.6 step 0) admits only this crate's own targets at `info` — a converted site silently disappears
from stderr at the default in EITHER of two ways, not just one.** The level case: a site that lands
at `debug` (unchanged from the original wording of this residual). The target case, new with the
B.6 step 0 narrowing: a site whose target does not start with `restact_host` or `restact.` also
disappears at `info`, regardless of level — B.6's conversion rule 3 (every converted site's target
is `restact.<area>`) is exactly what keeps every converted line inside the admitted set, so this
trap is closed **by construction** for the rolling conversion lane itself, but it means a site that
skipped rule 3 (a bare module-path target outside `restact_host::`, or a target borrowed from
another crate's namespace) would vanish the same way a `debug`-level line does, with no error at
boot. Every converted `eprintln!` therefore keeps BOTH a level of `info` or higher AND a
`restact.<area>` (or `restact_host::`-module-path) target, unless the same change states that the
line is diagnostic-only and its disappearance is intended. This is the likeliest way the rolling
conversion lane breaks an operator expectation while every snapshot test still passes. (c)
`EnvFilter` gives an operator a way to
*silence* a pinned grammar (`RESTACT_LOG=error` hides the `access ` line); that is an operator
choice, and the default filter keeps today's behaviour. This same mechanism also reaches a boot
refusal that has been converted to an event, not only an in-band record — that now includes both the
egress interlock's `error:` refusal (`restact.egress`) and, since B.6 cluster 6, the three `lib.rs`
`fatal:` boot refusals on target `restact.boot` (a bad `RESTACT_DATABASE_URL`, the cross-process
lock-establishment failure, and the `RESTACT_GOVERNED_CREATION` interlock) (B.6 cluster
4 fix round 2, R2-m1, review B6-c34.md — correcting fix round 1's claim, which named the still-raw
`fatal:` lines instead of the one refusal actually converted at that time). An explicit `RESTACT_LOG` that
disables the `restact.egress` target (e.g. `off`, or `info,restact.egress=off`) silences that
refusal too, so the process exits 1 with no reason on stderr; the default filter never does this —
the same holds for an explicit `RESTACT_LOG` that disables `restact.boot` (e.g. `off`, or
`info,restact.boot=off`) against the three `lib.rs` refusals above. Since B.6 cluster 7a (2026-09-23), also `secrets.rs`'s ten `fatal:` secrets-backend-boot refusals on target `restact.secrets` (bad/missing `RESTACT_SECRETS_URL`, a failed secrets-file boot check, partial `RESTACT_SECRETS_URL`/`RESTACT_SECRETS_MOUNT` config, an unrecognized scheme, the OpenBao-selected-but-not-compiled refusal (fires WITHOUT the `openbao` Cargo feature), feature `openbao`'s token-file-unset/open-failed/boot-check-failed refusals, and, since the ADR-0100 hardening round (2026-09-25/28), OpenBao userinfo (A2) and query-or-fragment (I-1) refusals) — same residual: `off`, or `info,restact.secrets=off`, silences those refusals too, with no reason on stderr.
EnvFilter target directives are also **prefix** matches — `tracing-subscriber`'s own matching
(`filter/env/directive.rs:246`), independent of `export_filter`'s own prefix rule (D6) — and this
prefix rule is why `restact.guest=off` reaches `restact.guest.audit.*` (and, since B.6 cluster 5,
`restact.guest.wasm`, and, since B.6 cluster 7a (2026-09-23), `restact.guest.boot`) at all; `Directive` ordering
(most-specific-first) is a separate fact from prefix matching, and is why an explicit
`restact.guest.audit=info` override still wins even though `restact.guest=off` also matches it (R2-m2,
review B6-c34.md — fix round 1 conflated these two facts as one mechanism). So
`RESTACT_LOG=info,restact.guest=off` silences every `restact.guest.audit.*` line
(`egress-audit:`/`llm-audit:` and, since B.6 cluster 7a, `secrets-audit:` on
`restact.guest.audit.secrets`) and every `restact.guest.wasm` line (`wasm_exec.rs`'s host
diagnostics whose message can carry a guest-chosen path or property name, fix round 1, m-4, review
B6-c5.md, and, since B.6 cluster 7b, `wasm_exec/lifecycle.rs`'s four route-echoing rehydration
warnings and `wasm_exec/data.rs`'s `store_error`/`scan_cap_hit` query diagnostics, whose `prefix`
is a guest-chosen value on the verb-tier `object.query` capability), every `restact.guest.boot` line
(`bootstrap.rs`'s two example-verb bootstrap-failure
warnings, since B.6 cluster 7a), along with the `[guest …]` verb log it was aimed at — the spelling
that keeps the audit lines while quieting the guest log is
`…,restact.guest=off,restact.guest.audit=info` (one directive for every `restact.guest.audit.*`
sub-target), and `…,restact.guest=off,restact.guest.wasm=warn`
keeps the `restact.guest.wasm` lines too (cluster 7b's `store_error` line is ERROR, so this
directive also keeps it — only `off` at the leaf would drop it), and `…,restact.guest=off,restact.guest.boot=warn` keeps the
`restact.guest.boot` lines (m-2, review B6-c34.md; m-4, review B6-c5.md; see D6's own
guest-target paragraph below).

(d) **The stdout `println!` residual.** ADR-0100's rolling `eprintln!` conversion never touched
`println!` — the boot/config summary banners (`bootstrap.rs`, `checkpoint.rs`, `egress.rs`,
`secrets.rs`, `lib.rs`) and the `RESTACT_WORKER` child's own response writer stay `println!` on
purpose: they are boot/config summary banners, re-printed by `POST /admin/reset`'s reseed
(`bootstrap_all`, `admin.rs:136`), plus the listen banner (`lib.rs`'s `REST/ACT host (spike) on
http://{bound_addr}` — `bound_addr` is `listener.local_addr()`, the address the OS actually bound,
never the configured `RESTACT_BIND` string verbatim; hardening fix round 1, m-4, 2026-09-28) and
the shutdown banner (`lib.rs`'s `shutdown complete`) — never `RESTACT_LOG`-
filtered or JSON-wrapped, same posture as D3's one `telemetry:` boot line — or, for the worker
response, the one stdout write rule 6 (D9) requires to exist at all. Enumerated, with the
structural pin that keeps it from growing silently, in
`host/tests/adr0100_b6_c7b_print_allowlist.rs`'s `STDOUT_RESIDUAL_D3` (30 `println!` sites plus
the worker's response writer, closed out at B.6 cluster 7b, 2026-09-24).

### D4 — The span tree, the facade, and the attribute allowlist

**Mechanism — the tree.** One trace per inbound HTTP request. For a verb invocation under process
isolation:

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

The invocation span sits at the **`Executor::invoke` seam** — the trait method at
`host/src/executors.rs:87`, entered in the wasmtime backend at `host/src/wasm_exec.rs:2561` where
the per-tenant quota key is taken (`:2568`) — and **not** in `invoke_core`
(`host/src/wasm_exec.rs:2044`). Under `RESTACT_ISOLATION=process`, `invoke_core` runs **in the
child**, which exports nothing (D9); a span there would leave the hardened posture with no
invocation span at all. Under in-process isolation the same seam wraps the in-process call, so one
site serves both postures. An **undeployed route** is rejected by
`resolve_def_route(...).ok_or(InvokeError::NotFound)?` before the seam is ever reached in the
WASMTIME backend, so a 404 there produces no `restact.invoke` span. The MECHANISM differs under
`RESTACT_ISOLATION=process`: `process_exec.rs`'s `ProcessExecutor::invoke` looks up
`verb_info(route)` for SPAN purposes only — `None` leaves the call unspanned, but does NOT skip
the worker spawn. `run_in_worker` still runs a full subprocess for an undeployed route; the
CHILD's own `resolve_def`/registry lookup is what actually produces the `NotFound` (surfaced to
the parent as `Remote{status:404,..}`), one hop later than the wasmtime backend's own rejection.
So an undeployed route under process isolation still spawns a worker and records an orphaned
`restact.worker{exit=ok}` span under `restact.auth`, with no `restact.invoke` parent — a real,
open residual, not merely a documentation gap. A future code fix that short-circuits
`ProcessExecutor::invoke` on `info.is_none()` (mirroring the wasmtime backend exactly) is
available but changes that call's returned error type, so it needs its own task with the
dependent pin updated in the same change.

Other roots and subsystem spans: `restact.schedule.fire` (a root span per tick) and
`restact.subscription.deliver` (a root span per subscription delivery) are the **only** two other
roots. `restact.verb.deploy` (`host/src/management.rs`, `upload_module`),
`restact.verb.property` (`property_op`, whose `is_verb_mutation` predicate gates the
object-binding check), `restact.verb.rollback` (the `("rollback", &Method::POST)` arm of the same
dispatch), and `restact.object.delete` when the deleted object binds a verb, are all **children**
of that request's `http.server`/`restact.auth` (verified against a live capture) — `upload_module` mints its own
`restact.auth` (a standalone route, not nested under `handle_v1`) with `restact.verb.deploy`
entered as its child for the rest of the handler, once authentication has completed under
`restact.auth` (`restact.verb.deploy` must never be current at the `authenticate_request` call, or
the auth-span-current invariant's debug_assert fires); `restact.verb.property`/`.rollback`/
`restact.object.delete` are entered under the `restact.auth` span `handle_v1` already created,
since their principal is authenticated before dispatch reaches them. `restact.mcp.call_tool` is a
child of **`http.server` only** — the `/mcp` transport is owned by the `rmcp` SDK (mounted as a
nested service, `mcp_facet.rs`'s `mount`), which calls our `call_tool` trait method directly, so
there is no `handle_v1`-style seam to mint a dedicated `restact.auth` span around it; the router-
wide `http.server` span is the only ambient parent. `call_tool_impl`'s own `authenticate_request`
call therefore runs with `restact.mcp.call_tool` current, never `restact.auth` — the debug_assert
is widened to accept `restact.mcp.call_tool`, which — like `http.server` — declares no
auth-overlapping field, so recording onto it is a documented no-op.

**SSE subscriptions get an event and a gauge, never a long-lived span.** A span open for hours is
not exported until it closes and is lost entirely on `SIGKILL` (RA9), so a subscription span would
be invisible exactly while the subscription is interesting.

**The one non-obvious wiring step.** The blocking-pool hop `run_wasm_blocking`
(`host/src/invoke.rs:28-50`) does not propagate a span implicitly across `spawn_blocking`: the
closure captures `tracing::Span::current()` and enters it inside the task. It gets its own test.

**An async operation's continuation keeps the kickoff span open.**
`invoke.rs`'s async-operation kickoff (AIP-151, the 202-accepted long-running path) instruments its
spawned continuation with `.instrument(kickoff_span)`, which holds the kickoff request's
`restact.auth` span — and, through it, `http.server` — open until the continuation itself finishes,
not until the `202` response is sent. D5's histogram is unaffected (the tower layer records the
HTTP-level duration at response time, independent of when the span closes), but a stage-C exporter
would export `http.server` for that request only once the whole async operation completes, so its
recorded span DURATION would span the full operation, not just the synchronous `202` turnaround.
This is documented here, in stage B, rather than changed in code — the fix (a `follows_from` LINK
in place of a PARENT) needs an actual OTel context to link against, so it is a stage-C decision;
see Sequencing's stage C list.

**Mechanism — attributes.** Every key is minted through the facade. The allowlist:

| Attribute | Value | Signals | Notes |
|---|---|---|---|
| `http.request.method`, `http.route`, `http.response.status_code`, `url.scheme` | semconv stable | span, metric | `http.route` is the axum route template. An unmatched route gets no `http.route`. `http.request.method` is derived onto semconv's closed set of the nine standard HTTP methods verbatim, else `_OTHER` — never the caller's raw bytes (semconv requires an unknown method be recorded as `_OTHER`). `url.scheme` is `http`/`https` only; any other value (a bogus/attacker-chosen scheme) leaves the field ABSENT rather than recorded verbatim. |
| `server.address` | the raw `Host` header, grammar-checked | span | Recorded ONLY when the header value parses as `host[:port]` — DNS-label characters (alnum + hyphen per label, dot-separated) or a bracketed IPv6 literal, total length ≤ 253 bytes; otherwise the field is ABSENT (never truncated, never the raw unvalidated bytes). **Residual:** the grammar check bounds the value, it does not authenticate it — any DNS-shaped string up to 253 bytes passes, including an attacker's own chosen name. It must stay off any stage-C metric label (an attacker-chosen label is a cardinality/injection hazard); span and log use is fine because those are not aggregated by label value. |
| `restact.verb.route` | the deployed route pattern, e.g. `ws/{id}:budgetLedgerAppend` | span; metric **only through D5's view** | Never the concrete path. Deployer-minted, and caller-extensible under `RESTACT_OBJECT_BINDING=implicit`. |
| `restact.verb.kind`, `restact.verb.tier` | `function`/`action`; `wasm`/`js` | span, metric | |
| `restact.invoke.depth` | `0` at the root, `n` for composed | span | |
| `restact.invoke.outcome` | `ok`, `verb-error`, `policy-denied`, `fuel-exhausted`, `timeout`, `memory`, `worker-failed`, `precondition-failed` | span, metric | A closed enum, never the error message. `fuel-exhausted` covers every `InvokeError::Quota` hit — call-count quotas as well as fuel; there is no separate quota-class value. |
| `restact.fuel.consumed` | integer | span, metric (histogram) | |
| `restact.isolation` | `in-process` / `process` | resource; metric (§6-5 exception) | The metric use is narrower than the resource use: it is a per-point LABEL on `restact.invoke.inflight` ONLY (C.9) — set once at boot from the same isolation-backend decision `main` makes, read at the semaphore-permit seam (`invoke.rs`'s `run_wasm_blocking`). No other metric carries it. |
| `restact.caller.kind` | `anonymous`, `user`, `sub-token`, `delegated` | span, metric | `delegated` (ADR-0109 D9) is recorded on the `restact.auth` span of a request that authenticated through a delegated token; the invoke-level span and metric labels stay derived from the principal's shape until the delegation record rides the frame. Derived from the principal's **shape** — `Principal::is_anonymous()` (`host/src/auth.rs:77-79`) and `sub_scope` (`:47`) — never from its id. There is no `agent` value: see the citation correction above. |
| `restact.auth.mechanism` | `trusted-header`, `oidc`, `hs256` | span, metric | The ATTRIBUTE is recorded inside `authenticate_request`, onto whatever `restact.auth` span is already current — but the SPAN itself is never minted by `authenticate_request`, which is shared by every authenticated call site. The span is minted by the CALLER: most call sites mint it through the shared `authenticate_in_span` helper, and a handful that predate that helper (`handle_v1`, `list_objects_handler`, `upload_module`, and the async-operations listing/poll/cancel handlers) mint their own by hand around a direct call instead; MCP's `call_tool_impl` calls `authenticate_request` directly too, under `restact.mcp.call_tool` rather than a dedicated `restact.auth` span (it cannot use the helper — see the roots paragraph above). A source-shape test closes the set of direct callers (no call to `authenticate_request` outside `authenticate_in_span`, the named ad-hoc wrappers, and MCP's file). Mechanism branches are in `authenticate_request_inner` (trusted-header, oidc, and the HS256 fall-through), because `Principal` carries no mechanism field. **Absent when no credential was presented** — there is no `anonymous` mechanism, because one value in two enums is one value too many and `restact.caller.kind` is where a request's anonymity belongs. `restact.auth.decisions` is therefore incremented only for a presented credential. **This is a deviation from the adopted §4.3 table**, which gave that counter an `anonymous` mechanism value, and it is a real loss, not a relabelling: no metric counts unauthenticated requests as such, because the HTTP instruments carry only semconv-stable labels (method, route, status, scheme) and gain no `caller.kind`. Anonymous traffic is therefore visible on spans and in the access log, not in a counter; restoring the value — rather than widening a stable label set — is the way back if an operator needs the rate. |
| `restact.auth.actor`, `restact.auth.grant_id` | the delegated actor's id; the grant id (ADR-0109 D9) | span (`restact.auth`), log **only** | Present only on a request that authenticated through a delegated token. Operator telemetry: apart from the subject's own grants API it is the only place a grant id appears. **Never a metric attribute** (cardinality), pinned by `host/tests/adr0100_deleg_attrs_not_metric.rs`. |
| `enduser.id` | the authenticated subject, **raw** | span, log **only** | Never on a metric. One named function in the facade produces it and every plane calls that one. |
| `restact.trace.parent_source` | `local` / `remote` | span | Set on the `http.server` span whenever its parent was adopted from a caller, so a grafted span is a labelled assertion and never an invisible forgery (D8). |
| `restact.agent.turn_id` | an opaque turn id, `^[A-Za-z0-9_-]{1,64}$` | span | Accepted from the `X-Restact-Turn-Id` request header **only when the request resolved to a non-anonymous principal**, grammar-checked and length-bounded at the recording site, never a metric label, never interpreted. The host attaches no meaning to it; it is a join key for a caller that runs its own agent plane. **This is a widening of the adopted design**, which accepted the header "only from an agent principal, never from an arbitrary caller" — a predicate this host cannot express, because `Principal` has no agent class (see the correction above). Residual: any non-anonymous caller may therefore set it, including to another caller's value, so it joins spans and authorizes nothing (D8's standing rule). A maintainer who prefers the narrower predicate has only one option upstream — drop the attribute (open question 3). |
| `restact.store.backend`, `restact.store.op` | `fs`/`pg`/`mem`; `get`, `put`, `cas`, `delete`, `list` | span, metric | `mem` is `MemStore`'s tag — a third value beyond the two durable backends this row originally documented; no test currently pins a specific `MemStore` value, so nothing depends on the name, but an exporter or dashboard built against just `fs`/`pg` should account for it. |
| `restact.policy.decision`, `restact.policy.reason` | `allow`/`deny`; on deny only, one of `object-binding`, `policy`, `sub-token-scope` (closed) | span, metric (§6-5) | One `restact.policy` span per authorizing decision, at every site: the verb-arm execute-policy check (parent of `restact.invoke` for that call, per the tree diagram above), the object-binding gate, the sub-token confinement scope, the data-plane object READ gate (`object_read_allowed` — the ordinary `GET`/`HEAD` read decision, also reached off the reactor by the sub-token mint's own attenuation check), and every data-plane write/delete authorization decision — the JSON property write gate (`check_object_write`, one span per PUT regardless of property count), the object delete gate, the blob PUT's object-level write gate, the mediated secrets mount's delete gate, the verb-bound `object.set` write gate on an undeclared property, and the raw `$policy` read (gated on the same write/manage authority a `$policy` write needs) — never nested under `restact.store.op` (a raw store call under a policy span would misplace `restact.store.op`'s parent, which must stay a direct child of `restact.auth`). `allow` carries no reason. A successful secrets-mount delete mints TWO `allow` spans for what is one logical decision — the mediated pre-check (`data.rs:656`) and `object_delete`'s own gate, reached right after it (`data.rs:685`) — an accepted double-count, not a bug. |
| `restact.auth.outcome` | `ok`/`rejected` | span, metric | Recorded on **every** `restact.auth` span, including a rejected authentication that carries no other field — no longer an empty span on failure. |
| `restact.connector` | connector id (caller-mintable — any principal that can create an object can name one) | span **only** | Never on a metric. The `validate` refusal arm (`host/src/egress.rs:1359-1366`) records **`__unvalidated__`**, never the caller's bytes — that arm audits with the caller-supplied `req.connector`. Every other arm records `req.connector` **after** it resolved to a readable, `$policy`-governed connector object — "validated" here means exists, readable, governed, never canonicalised or checked against an operator allowlist. **C.9 (D4 never-list):** a connector id is caller-mintable (any principal that can create an object can name a connector), so it is UNBOUNDED cardinality and never appears on `restact.egress.calls`/`.duration`/`.bytes` or `restact.llm.calls`/`.tokens` — those metrics carry only the bounded keys below. |
| `restact.egress.outcome` | ADR-0094 D9's outcome taxonomy | span, metric | Shared with `restact.llm.*` (`LlmError = EgressError`, so `egress_outcome()` classifies both). |
| `restact.worker.exit` | `ok`, `timeout`, `killed`, `decode-failed`, `spawn-failed` | span, metric | `spawn-failed` covers the request's own `serde_json::to_vec` SERIALIZE failure (`process_exec.rs`'s `run_in_worker_inner`, before `Command::spawn` is even called) plus `Command::spawn`/stdout-take/`wait`/reader-panic failures — the worker never started, or the parent lost its own handle to it, before any output could exist. A stdin-write failure is NOT in that list: the child has already spawned by the time a write to it can fail, so it falls through to the wait/drain/decode path and is classified from what it actually did (`killed`/`decode-failed`/`ok`), never folded into `spawn-failed`; `decode-failed` is reserved for a genuinely malformed `WireResponse`. |
| `restact.events.topic_class` | `object`, `anchor` | metric (§6-5) | `anchor` for an `@host/...` virtual topic (`is_host_topic`), else `object`. Used on `restact.events.published`; `restact.events.dropped` always carries a third value, `gap` (a broadcast-lag drop is not about any one topic's class). |
| `restact.verb.lifecycle.op` | `upload`, `code`, `policy`, `props`, `rollback`, `delete` (closed; **no `meta`** — `management.rs` has no write handler for it) | metric (§6-5) | On `restact.verb.lifecycle` only. `code`+`DELETE` classifies as `delete`; every other (prop, method) pair not in this set yields no metric point at all. |
| `restact.verb.lifecycle.outcome` | `ok`, `error` | metric (§6-5) | On `restact.verb.lifecycle`, from the wrapping handler's own response status. |
| `restact.store.outcome` | `ok`, `error` | metric (§6-5) | On `restact.store.op.duration`, from the same `Result` the adjacent `restact.store.op` span already has. |
| `restact.schedule.outcome` | `ok`, `verb-error`, `task-failed` | metric (§6-5) | On `restact.schedule.fired` — `registrations.rs`'s `fire()`, its three `Ok(Ok)`/`Ok(Err)`/`Err(join)` arms. |
| `restact.egress.status_class` | `1xx`…`5xx`, `other` | metric (§6-5) | On `restact.egress.calls`, from `MediatedResponse::status` — absent on a refusal decided before a response exists. |
| `restact.egress.direction` | `in`, `out` | metric (§6-5) | On `restact.egress.bytes`/`restact.llm.tokens` — never on the same point as `restact.llm.direction`; the same value space, named per-metric-family for legibility. |
| `restact.llm.outcome` | ADR-0094 D9's outcome taxonomy (shared with `restact.egress.outcome`) | metric (§6-5) | On `restact.llm.calls`/`.tokens`. |
| `restact.llm.direction` | `in`, `out` | metric (§6-5) | See `restact.egress.direction` above; kept as a separate name because the two metric families are never queried together. |
| `restact.guest.log.reason` | `rate`, `size` (closed) | metric (§6-5) | On `restact.guest.log.dropped` — any other value (defence in depth; the limiter's own two buckets are the only callers) drops the point rather than recording an unbounded string. |

**Never an attribute, on any signal:** request or response bodies, verb inputs and results,
`$secret` values (the draft's own invariant, `spec/draft-byrd-restact-protocol-00.md:1260-1263`),
`Authorization` or any forwarded credential header, query strings, **the percent-decoded concrete
object path**, `tracestate`, guest log text, error messages originating in guest code, and
verb-authored strings such as an LLM `model` name (span-only if at all — D5).

**Never exported: a third-party crate's own `tracing` instrumentation, at any level.**
`telemetry::export_filter()` is a TARGET allowlist, not a level floor — it admits
only spans/events this crate's own facade mints or explicitly targets under `restact.<area>`, and
rejects everything else regardless of `RESTACT_LOG`. The motivating case: `rmcp` (3.1.4,
`service.rs:1535`) emits `tracing::debug!(%id, ?request, …)` on target `rmcp::service`, carrying a
tool call's raw arguments — a level-only gate would keep that out at the default `info` posture but
hand it straight to stage C's exporter the moment an operator raised `RESTACT_LOG` to `debug`.
Stage C's OTel layer wraps this same filter rather than inventing its own. The generic
`restact.`-prefix admission rule is NOT sufficient on its own: `export_filter()` excludes the
reserved guest-log target (`facade::TARGET_GUEST`, `"restact.guest"`) BY NAME, checked before the
prefix rule ever runs — the exclusion pre-dated the guest log's own move off `eprintln!` onto
`tracing` (B.6 cluster 5, `wasm_exec.rs`'s `HostState::log`, 2026-09-23) and now constrains the
`tracing` event that move wired in, excluded structurally from admission ahead of stage C ever
minting it, rather than relying on someone remembering to add the exclusion when it ships.

`enduser.id` rides **raw**, in-network and off-box alike: the consumer's owner ruled on 2026-09-22
that the authenticated subject is the same field the access log already records and needs no
scrambling, declining the board's unanimous recommendation of an HMAC form for telemetry leaving
the deployment. Consequences recorded rather than argued: no pseudonymisation function is built; the
boot line states `enduser=raw`; a collector-side `attributes/drop-subject` recipe stays documented
as an operator option, off by default; and metrics still never carry a subject.

**What a test pins.** Span names and attribute sets for a request through the full router, against
an in-memory exporter; the `spawn_blocking` carry-over (stage B, a capture-layer test — no OTel
context involved); `parent_source` on adoption (stage C only, once an OTel context exists to adopt
from — see the Sequencing scope ruling below); and the exfiltration battery — sentinel bearer,
sentinel `$secret`, sentinel body, sentinel verb result,
sentinel guest-log line and a concrete object path, each searched for in **plain, base64,
percent-encoded, per-JWT-segment and prefix forms** across every exported span, metric and log
record, each absence assertion **paired with a presence assertion over the same payload**.

**Residuals.** (a) **There is no SDK-side attribute allowlist for spans.** RA8: both SDKs offer
allowlists for *metrics* (views) but only count/length limits for spans (`SpanLimits`), so the
span-side allowlist is the facade's discipline plus the tests above — a review-and-test guarantee,
not a structural one. A hand-written `SpanProcessor` that drops unlisted keys in `on_end` is the
structural version and is not proposed in phase 1. (b) `enduser.id` on spans and logs means the
subject reaches whatever backend the collector feeds; that is now a deliberate posture, and the
collector recipe is the only mitigation. (c) `restact.agent.turn_id` is caller-supplied data
admitted onto a span: bounded and grammar-checked, but a non-anonymous caller can choose its value,
including choosing another caller's. It is a join key, never an identity, and nothing authorizes on
it.

### D5 — The metrics budget, the route label through one explicit view, and the legibility trade

**Mechanism — the budget.** The table *is* the cardinality budget. Adding a label means adding a
row here and a sentence saying why it is bounded.

| Metric | Type | Labels | Source |
|---|---|---|---|
| `http.server.request.duration` | histogram (`s`), semconv buckets | method, route template, status code, scheme | tower layer |
| `http.server.active_requests` | up-down counter | method, scheme | tower layer |
| `restact.invoke.duration` | histogram (s) | **verb route pattern (view)**, kind, tier, outcome, caller kind | `Executor::invoke` |
| `restact.invoke.fuel` | histogram (`{fuel}`) | **verb route pattern (view)**, kind | the `Executor::invoke` root |
| `restact.invoke.inflight` | up-down counter | tier (admitted, not currently emitted — the semaphore wrapper doesn't know the verb's tier at that layer), isolation (always emitted) | the blocking-pool semaphore (`host/src/invoke.rs:44`) |
| `restact.worker.spawn.duration` | histogram (s) | exit class | `process_exec` |
| `restact.store.op.duration` | histogram (s) | backend, op, outcome | the 7 `restact.store.op` span sites |
| `restact.events.subscribers` | gauge | — | `events.rs` |
| `restact.events.published`, `restact.events.dropped` | counters | topic class (`object`, `anchor`, `gap`) | the `events.rs` ring |
| `restact.schedule.fired` | counter | outcome | `spawn_schedule_loop` |
| `restact.verb.lifecycle` | counter | op (`upload`, `code`, `policy`, `props`, `rollback`, `delete` — **no `meta`**: `management.rs` has no write handler for it), outcome, caller kind, **route pattern (view)** | `management.rs` |
| `restact.egress.calls`, `restact.egress.duration` | counter, histogram | outcome class, status class | `dispatch` — **`restact.connector` struck** (D4 never-list: caller-mintable, unbounded cardinality) |
| `restact.egress.bytes` | counter | direction | `dispatch` — **`restact.connector` struck** |
| `restact.llm.calls`, `restact.llm.tokens` | counter, counter | outcome; direction | `llm.rs` — **`model` struck**; **`restact.connector` struck**; `provider` **omitted** in C.9's implementation (a closed enum in code, so permitted, but threading the validated value out of `dispatch` to `complete()`'s metering call site was not done this task — a named residual, not a required key here) |
| `restact.auth.decisions` | counter | mechanism (`trusted-header`/`oidc`/`hs256` — never `anonymous`; a request with no credential increments nothing here, a deviation from the adopted table, D4), outcome | `authenticate_request` |
| `restact.policy.decisions` | counter | decision (`allow`, `deny`), reason class | `policy.rs` |
| `restact.guest.log.dropped` | counter | reason (`rate`, `size`) — **and nothing else** | the D6 limiter |

**`model` is struck from every `restact.llm.*` label set.** It is verb-supplied
(`host/src/llm.rs:233`, `let requested_model = req.model.clone();`), so as a metric label it is an
unbounded caller-chosen dimension. It rides on the span if at all.

**Mechanism — the route label.** `restact.verb.route` reaches a metric **only** through an
`opentelemetry_sdk` metrics **View** that sets both an explicit `attribute_keys` allowlist (RA8 —
only listed keys survive, everything else is dropped before the exporter sees the data point) and
an explicit **`cardinality_limit` of 500**, on exactly these three instruments and no others:

1. `restact.invoke.duration`
2. `restact.invoke.fuel`
3. `restact.verb.lifecycle`

The list is enumerated here, in the record, because **views match by instrument**: an instrument
added later without a view silently degrades to the SDK's default, which is 2000 — not to
unbounded, but not to this bound either.

Past the limit the SDK does **not** drop and does **not** grow: it folds further attribute sets
into one synthetic data point carrying `otel.metric.overflow = true` (**RA3**, confirmed at source
in `opentelemetry-sdk/src/metrics/pipeline.rs`'s `DEFAULT_CARDINALITY_LIMIT: usize = 2000` and
`internal/mod.rs`'s overflow key). Two honest properties of that fold: the retained subset is
**arrival-ordered, not a top-N**, and the loss of per-route granularity is **permanent until
restart**, because an aggregate cannot be re-derived. Therefore every dashboard panel that breaks
down by route displays the overflow series, and one alert watches it.

**The trade, stated.** A limit below 2000 makes the legibility attack — deploy enough verbs to fold
every legitimate route into the overflow series — *cheaper*. `cardinality_limit` counts attribute
**sets**, not routes, and each route contributes as many sets as the OTHER labels on that
instrument can combine into: on `restact.invoke.duration` (up to 8 outcomes × 3 caller kinds = 24
sets per route) about **21** distinct deployed routes fold it at 500, and on
`restact.verb.lifecycle` (6 ops × 2 outcomes × 3 caller kinds = 36 sets per route) about **14** do —
not the 500 a route-only count would suggest. A legitimate host with 60–100 routes can therefore
fold in ordinary traffic, not only under attack. That cost is bought for reviewability (an explicit
number in a diff, a view that can be tested) and memory headroom, with three compensating controls:
the overflow series is visible and alerted, `RESTACT_OBJECT_BINDING=strict` makes a deploy
owner-gated (ADR-0030), and the unsampled per-route record of last resort is the **access log** of
D10 — which is why D10 lands first.

**Why 500.** It is a ruling, not a measurement. A view that merely restates 2000 is
indistinguishable from no view and cannot be tested at a reachable cost, so the number must be
below the default; 500 is above the SET count (not the route count) this repo's examples and
conformance suite produce, and low enough that the negative control costs 501 distinct values in CI
rather than 2001. Raising it converges on the SDK default with no behavioural surprise and is a
one-line change in one file.

**`restact.guest.log.dropped` carries `reason` alone** and therefore needs no view. The adopted
design's phrase "per-verb attribution in the counter only" cannot be honoured as a route **label**
without making this a fourth view instrument; it is honoured instead as *attribution without a
bucket* — there is no per-verb token bucket (D6), and the per-verb fact rides on the **drop
marker's own `route=` field** (D6 step 5), which exists precisely because the dropped line itself is
never emitted and so cannot carry its own `[guest <route> …]` prefix. A route label on an unviewed
instrument is exactly what this decision forbids.

**No `/metrics` route is added to the host.** This is a push-only design: a scrape endpoint would
be an operational route on the protocol surface, would need a discovery token (which this record
declines to mint), and the crate that used to serve it is deprecated. Prometheus users scrape the
collector's `prometheusexporter`, or its `spanmetrics` connector with an explicit `dimensions`
allowlist — and are told in `docs/deploy.md` that span-derived rates are sampling-dependent below
ratio 1.0.

**What a test pins.** The view is proved **by attack, never by reading the config**: an in-memory
reader, the limit set low, **`limit + 1` distinct route values pushed through each of the three
listed instruments**, and the overflow series must appear at the **configured** number — a test
that reddens if the view is inert, if it matches the wrong instrument, or if the number drifts.
Plus: `model` absent from every `restact.llm.*` label set; no metric anywhere carries `enduser.id`
or a concrete object path. (`__unvalidated__` is a SPAN-only sentinel — `restact.connector` never
reaches a metric at all, D4's never-list above — so it is pinned there, not here.)

**Residuals.** (a) The security expert's recorded minority view (S2b, adopted against 1–5) is that
the route label belongs on spans only, with route rates derived at the collector, precisely because
an explicit limit below the 2000 default makes the legibility attack cheaper while RA3 already
bounds the memory — the counter-argument the board accepted is that span-derived rates inherit the
sampling ratio and are untestable in a CI with no collector. (b) Past the limit, per-route metrics
are gone until restart; only the access log still answers "which route". (c) The `attribute_keys`
allowlist is the structural half of this decision and the `cardinality_limit` is the bound; neither
protects an instrument that no view names, so **a new metric with a route label is a view edit in
the same change** or it silently runs at 2000. (d) **The provider residual (C.9 review round 1,
not fixed this round):** with `otel` off, `facade::record_*` still builds owned `String`s (e.g.
`record_http_duration` formats the status code through `Display`) before reaching the no-op —
small per call, but not the "free with otel off" the original ruling intended; the fix is
`&'static str`/borrowed values with `KeyValue` construction moved inside `otel_impl` only. With
`otel` on, `telemetry.rs`'s per-instrument-KIND `Mutex<HashMap>` is held across every `.add`/
`.record`, serializing every histogram record in the process regardless of whether an exporter is
configured; per-instrument `OnceLock` statics (the mechanism this ADR's "behind a `OnceLock`"
language already pointed at) need no lock. Both are logged here as scope for a future round, not
silently dropped.

### D6 — The guest log: escape first, then a two-bucket limiter keyed on `invoker`

This is the decision that closes a hole that exists **today**, and its first half is deliberately
separable from every OTel concern (see "Sequencing").

**Mechanism, in order — and the order is the decision.**

1. **Escape first.** `host/src/wasm_exec.rs:1022` interpolates the guest's message raw, so a verb
   can emit newlines and forge any operator-facing line on stderr, including `warning:`, `fatal:`,
   `access ` and `egress-audit:`. Every `host.log` message goes through the existing audit escaper
   (`escape_for_audit`, `host/src/egress.rs:1508`, promoted to a shared helper) so that **one
   `host.log` call is exactly one line**, at the one place the line is built.
2. **The byte cap is measured on the WHOLE escaped line — the `[guest <route> log <level>] `
   prefix included, not just the message — and it drops the whole line.** `escape_for_audit`
   expands a control byte to `\xNN`, so a cap applied before escaping would let a 4 KiB hostile
   message become a 16 KiB stderr write. Over the cap, the line is **dropped entirely** — never
   truncated, because a truncation lets the caller choose what the surviving prefix looks like and
   re-opens the forgery the escaper just closed.
3. **A process-wide ceiling** is the hard bound: `RESTACT_GUEST_LOG_CEILING_PER_SEC`, default
   **200** lines/s across the whole process.
4. **Inside it, one token bucket per tenant**, keyed on **`invoker.label()`** —
   `RESTACT_GUEST_LOG_RATE_PER_SEC` default **20** lines/s with
   `RESTACT_GUEST_LOG_BURST` default **50**.
5. **No third bucket, and attribution rides on the marker.** Per-verb granularity is attribution,
   not allowance: a per-verb bucket would let a tenant multiply its own allowance by deploying more
   verbs. But a dropped line is never emitted, so the `[guest <route> log <level>]` prefix cannot
   carry the attribution either — it goes on the **drop marker**, which names the route pattern and
   is emitted once per **(tenant, route, reason)** window — up to four lines per `(tenant, route)`,
   since `reason` (`rate`/`size`) is part of the key and each window yields at most two markers
   (fix round 2, review I6: two prior mentions of this key said `(tenant, route)`, which the
   opening/closing marker paragraph below already contradicted with the correct key).
6. **`RESTACT_GUEST_LOG_MAX_BYTES`**, default **4096**, is the per-line cap of step 2 — the WHOLE
   escaped line, prefix included, not the message alone.

**The key is `invoker`, never `principal`.** `HostState.principal` is *reassigned* to the owner's
synthesized principal on a `runs_as_owner` frame (`host/src/wasm_exec.rs:582-585`, ADR-0044);
`invoker` is the tree's root principal, set once in `run_tree` and threaded **unchanged** through
every descendant frame including a nested authority switch (`:586-592`, ADR-0084). Keying on
`principal` would charge an elevated verb's log flood to the **owner**, letting any caller admitted
by that verb's `execute` list drain the owner's allowance — and, worse, letting a tenant escape its
own bucket by calling someone else's elevated verb. `WasmtimeExecutor::invoke` already keys the
per-tenant quota on the root principal's label (`host/src/wasm_exec.rs:2568`), so the limiter uses
the key the quota already uses.

**A drop is announced in band, once per (tenant, route, reason) window — up to four lines per
(tenant, route).** One host-minted stderr marker, itself rate-limited, opening `telemetry:`
(never `notice:`):

```
telemetry: guest log dropped route=ws/{id}:noisyVerb n=<count> reason=<rate|size> window=<secs>s
```

`route=` is the host-minted deployed route pattern — the same value `[guest <route> …]` carries and
the same one D4 admits as an attribute — so per-verb attribution survives a drop. No subject, no
principal id, no guest bytes. The `restact.guest.log.dropped` counter carries `reason` alone (D5).

A window yields at most two markers per (tenant, route, reason): one at the end of the invocation
that first dropped, carrying the drops so far, and — only if more drops followed inside the window —
one closing marker carrying the remainder once the window has expired. Counts are carried, never
discarded.

**Guest text never becomes an OTLP record.** The OTLP log appender carries a **hard-coded target
filter** excluding the guest-log target, unreachable from `RESTACT_LOG`: the exclusion is
structural, not a filter directive an operator can widen. That filter is `export_filter()` (D4
"Never exported"), and the exclusion shipped in stage B, ahead of the guest log itself moving off
`eprintln!` onto `tracing` — `facade::TARGET_GUEST` (`"restact.guest"`) reserved the name before any
event used it, so the by-name exclusion was already in place when B.6 cluster 5 wired the guest log
itself onto `tracing` (`wasm_exec.rs`'s `HostState::log`, 2026-09-23) — the exclusion needed no
change to start covering a real emitter. This exclusion's own boundary is narrower than it looks:
`export_filter()`'s check excludes an exact `restact.guest` match, or a
target starting with `restact.guest.` (`TARGET_GUEST_DOT_PREFIX`), or one starting with
`restact.guest_` (`TARGET_GUEST_UNDERSCORE_PREFIX`) — a hypothetical `restact.guestbook` target
would fail all three and so would NOT be excluded from OTLP export. `RESTACT_LOG`'s own STDERR
admission uses a SEPARATE `starts_with` rule with no separator boundary at all
(`tracing-subscriber`'s `EnvFilter`, `filter/env/directive.rs:246`) — a `restact.guest=off`
directive silences that same hypothetical `restact.guestbook` target too, purely because it starts
with the literal characters `restact.guest`. These are two INDEPENDENT `starts_with` rules with
different boundaries, not one mechanism reused (R2-m2, review B6-c34.md — fix round 1 called them
"the same mechanism"): quieting the guest log with `restact.guest=off` still, as a consequence of
EnvFilter's own (wider) rule, also silences `restact.guest.audit.egress`/`restact.guest.audit.llm`
(the `egress-audit:`/`llm-audit:` lines minted under cluster 4) and, since B.6 cluster 7a
(2026-09-23), `restact.guest.audit.secrets` too (`secrets.rs`'s `secrets-audit:` D8 line, whose
`path`/`object_path` is the concrete object path the caller asked to mount) and, since B.6 cluster 5
(2026-09-23), `restact.guest.wasm` too — `wasm_exec.rs`'s own hook-failure/racing-write/atomic-
commit-discard diagnostics, whose message can carry a caller- or guest-chosen concrete object path
or an undeclared property name (fix round 1, m-4, review B6-c5.md), and, since B.6 cluster 7b
(2026-09-24), `wasm_exec/lifecycle.rs`'s four route-echoing rehydration warnings and
`wasm_exec/data.rs`'s `store_error`/`scan_cap_hit` query diagnostics (whose `prefix` is a
guest-chosen value on the verb-tier `object.query` capability) — and, since B.6 cluster 7a
(2026-09-23), `restact.guest.boot` too (`bootstrap.rs`'s two example-verb bootstrap-failure warnings,
whose message can carry the JS/Python interpreter's own guest-authored parse-error text) — unless
the operator's directive also names the relevant sub-target explicitly: the audit-preserving spelling
is `…,restact.guest=off,restact.guest.audit=info` (D3 residual (c), m-2, review B6-c34.md — one
directive admits every `restact.guest.audit.*` sub-target, egress/llm/secrets alike); keeping
`restact.guest.wasm`'s own host-side diagnostics while still quieting the verb log needs
`…,restact.guest=off,restact.guest.wasm=warn` (cluster 7b's `store_error` line is ERROR, so this
directive also keeps it), and keeping `restact.guest.boot`'s needs
`…,restact.guest=off,restact.guest.boot=warn` (all combinable:
`…,restact.guest=off,restact.guest.audit=info,restact.guest.wasm=warn,restact.guest.boot=warn`).
Separately,
`restact.invoke` (and `restact.worker`) name both an event TARGET (this facade's constant) and a
SPAN NAME (`process_exec.rs`'s span macro) — `RESTACT_LOG` directives select event targets only, so
`RESTACT_LOG=restact.invoke=debug` does not affect that span, whose own target is
`restact_host::telemetry::facade` (n-2, review B6-c34.md).

**No WIT edit and no spec-changes row.** `wit/world.wit:46-52` stays **byte-unchanged**, keeping
[ADR-0087](0087-secrets-backend-and-mediated-mount.md) D8's phrasing, because `:50` already says
*"Subject to per-tenant rate limits"* — this decision implements the existing normative text
rather than changing it.

**Out of scope, named:** an owner-readable, policy-governed per-verb log ring. It is a generic host
capability (every application has verb authors who are not the operator) and admissible upstream on
its own merits; it is not proposed here, and the consumer files its DEFERRED row in the same change
so the gap is tracked rather than forgotten.

**What a test pins.** (i) A newline-bearing message is exactly one stderr line; (ii) a verb logging
past its bucket stops reaching stderr and increments the counter, while a negative control just
below the bucket still reaches stderr; (iii) the drop marker is keyed on **(tenant, route, reason)**,
carries the right (host-minted, pattern-form) `route=`, and is itself rate-limited to **at most two**
markers per window (the opening one, carrying the drops so far, and — only if more drops followed —
a closing one carrying the carried remainder, per the marker paragraph above) — pinned in both
directions: two verbs at different routes under **one** tenant dropping in one window produce
**two** markers, each naming its own route, while the **same** route dropping repeatedly in one
window produces at most **two**, never one per dropped line; (iv) **RED, the one that matters:** an elevated (`runs_as=owner`) logging verb invoked
by a non-owner charges the drop to the **invoker**, not the owner — the test that fails if the key
is ever `principal`; (v) a message whose escaped form exceeds the cap is dropped whole, with nothing
of it on stderr; (vi) `RESTACT_LOG=trace` plus a configured endpoint exports **zero** guest records
while the sentinel **is** on stderr.

**Residuals.** (a) On an anonymous-open host every caller is one tenant (`label()` is `"anonymous"`
for all of them, `host/src/auth.rs:81-83`), so the per-tenant bucket collapses into the
process-wide ceiling — which is why the ceiling exists, and it means one anonymous caller can
consume the guest-log allowance of every verb author on that host. (b) A drop is **silent to the
verb**: `host.log` returns nothing (`wit/world.wit:51`), so a verb author cannot tell their logs
were dropped; the deferred owner-readable ring is the answer, and until it exists the operator's
stderr marker is the only signal. (c) The defaults are a ruling, not a measurement. The arithmetic
they bound: 200 lines/s × 4096 bytes ≈ **0.8 MB/s** of stderr in the worst case, which a container
log driver can absorb; 20 lines/s per tenant is well above any plausible per-invocation debug
print, since each invocation also pays instantiation and fuel accounting. (d) **Under process isolation the buckets are
per invocation, not per process, and this ADR does not fix that.** `HostState::log` runs wherever
`invoke_core` runs (`host/src/wasm_exec.rs:2044`), which under `RESTACT_ISOLATION=process` is a
fresh child per invocation writing to the parent's **inherited** stderr
(`host/src/process_exec.rs:182`); the child's limiter state dies with it, so the ceiling bounds one
invocation's output and the aggregate bound is the in-flight cap times the per-invocation
allowance. A parent-side limiter is not a small change: the parent never sees those bytes, because
the child's stderr is inherited rather than piped, so enforcing there means capturing and draining
the child's stderr — a behaviour change with its own ordering and back-pressure cost, and a
separate decision (it lives near D9 option B). **There is, however, a transitive bound, and it is
worth stating because it is what makes the residual acceptable rather than open-ended:** the
*parent* owns the per-tenant quota ledger — `RESTACT_QUOTA_CALLS` is removed from the child's
environment at `host/src/process_exec.rs:178`, so the child cannot see or debit it and the parent
debits it per request root — and with `RESTACT_QUOTA_WINDOW_SECS` the tally is windowed
(ADR-0057, `host/src/quota.rs:8-11`). A tenant's guest-log output is therefore bounded by
(calls admitted per window) × (the per-invocation ceiling). The caveat that keeps this honest:
**both quota caps are unset by default and unset means unlimited** (`host/src/quota.rs:6`), so on a
host with no quota configured the transitive bound is vacuous and the per-invocation ceiling is the
only limit that binds. Phase 1 states the limitation instead of implying a guarantee it does not
have; the in-process posture gets the full bound. A child killed on its wall-clock deadline flushes
no marker; the parent's 408 is the only signal for that invocation. Fix round 2, R9: a carried
remainder is announced on the next flush of **any** tenant once its window has expired —
`flush_drops` walks every key in the pending map, not just the flushing tenant's — so a tenant
that goes quiet still gets its remainder surfaced by whichever tenant's request root happens to
flush next; a tenant with no further traffic from **anyone**, ever, never gets a closing marker
printed at all — the same "silent to the operator" residual this ADR already accepts for a killed
worker child (fix round 3, Minor B6: the prior wording here claimed the remainder is printed "at
its next invocation, whenever that is", which is self-contradictory — if there is no further
traffic ever, there is no next invocation to print it at).

**Amendment (2026-09-24, C.7b ruling 9, P-2 option A) — the log signal: no field copying, a closed
body allowlist.** D6 decided the guest log's own exclusion; this amendment is the log SIGNAL's
general shape, for every host-owned target `export_filter()` admits. The appender is
**hand-written** (`telemetry.rs`'s `LogAppenderLayer`), never `opentelemetry-appender-tracing` —
that crate's bridge copies every event field and the message body verbatim, with no removal knob,
which is incompatible with "telemetry is never the system of record" the moment an event carries a
caller-chosen string. The appender instead: sets the OTLP scope name from the event's `target`
(`SdkLogRecord::set_target`), records severity, timestamp and the trace/span ids of the enclosing
span, and reads up to three raw attributes — `http.route`, `restact.verb.route`, `enduser.id` — from
the nearest ancestor span, **never from the event's own fields**, so a field literally named `error`,
a `%e`/`?e` Display, or any other event-carried field never reaches export. **The body is set if and
only if the event's target is an EXACT entry of a closed allowlist, `facade::EXPORT_BODY_TARGETS`**
(currently `restact.sse` and `restact.lifecycle` — targets audited to carry no request-supplied path
or caller-chosen text) — default-deny, `==` only, never `starts_with`, so a target one character off
the allowlisted spelling (or a sub-target of it) gets no body. Every other admitted record —
including `restact.access`, `restact.telemetry`'s guest-log drop marker, and `restact.egress`/
`restact.llm` audit lines — exports **bodiless**: presence, severity, target and span-context only,
never the message text. `docs/configuration.md`'s `### Observability` section carries the current
allowlist and the three-attribute list verbatim; this amendment is the ADR-level record of the
mechanism as built. **`restact.sse` is on this body allowlist, but its events are DEBUG-level and
are not exported under C10-dec-1's fixed `INFO` export ceiling** (below) — the allowlist entry is
correct as written and is not itself in error, but under the current ceiling it never fires; see
the C.10 residual entry below.

### D7 — Propagation crosses trusted hops only, carries `traceparent` only, and never leaves the perimeter

**Mechanism.** The only carrier is the W3C `traceparent` header (and, for the worker, the
`TRACEPARENT` environment variable). **`tracestate` and `baggage` are neither read nor
forwarded** — `tracestate` is a free-form vendor field, i.e. an attacker-controlled key/value store
riding into the backend, and `baggage` is designed to be propagated onward, which would carry
caller-chosen data across the egress hop this host exists to mediate.

| Hop | Carrier | Rule |
|---|---|---|
| any HTTP client → host | `traceparent` | Sampling decided locally; parent or link per D8; `parent_source=remote` on adoption; never echoed. |
| host → its own re-exec'd worker | `TRACEPARENT` env | The OTel environment-carrier convention. The child extracts it at `telemetry::init` for stderr correlation and **is inert as a trace hop in phase 1**, because the child builds no exporter (D9). |
| host → mediated egress connector (`dispatch`, `host/src/egress.rs:1348`) | **none** | Never injected. |
| host → LLM connector (`host/src/llm.rs`) | **none** | Never injected. |
| host → OTLP collector | n/a (it *is* the telemetry channel) | Destination from `OTEL_*` process configuration only (D2); see the residual below. |
| host → any response | **none** | No trace context is returned in phase 1; D11's phase-3 header is errors-only and never for adopted context. |

An embedder may mint `traceparent` on its own trusted hops (the consumer forwards it on its `/chat`
proxy and its `:wake` push, and treats a valid hop header as a parent source); that is its
decision on its own plane, and it is named here only so the upstream rule is not read as forbidding
it.

**Why egress never injects.** A trace id on a third-party request leaks internal topology and
timing and hands that third party a join key into the operator's picture of the host. The mediated
call path is the one place this host deliberately controls what reaches an external service; a
header added "for debugging" would be the first uncontrolled field on it. The host also does not
**read** trace context out of an egress or LLM **response**.

**What a test pins.** An outbound request built by `dispatch` and one built by the LLM path carry
no `traceparent` and no `tracestate`, with a positive control asserting the headers the path *does*
set; an inbound `tracestate` is absent from every exported span; adopted context is absent from
every response.

**Residual.** The OTLP exporter is a **second outbound HTTP channel from the host that is exempt
from egress mediation, metering and audit by design**. Nothing about it is caller-influenced: its
destination comes from process configuration through one accessor (D2), and no object, verb, request
or response body reaches that accessor. (The named never-set list of variables that would select a
*vendor-fixed* destination — `ENABLE_BETA_TRACING_DETAILED`, `BETA_TRACING_ENDPOINT` and the four
content gates — is the **consumer's** design rule 8 about a child process this host does not spawn;
it is not an upstream mechanism and is referenced here only so the two records are not read as one.)
The exemption itself is real, and is recorded here as a trust-boundary fact rather than left
implicit. The consumer mirrors it as a trust-boundary row.

### D8 — Inbound context: the sampling decision is always local; parent for a non-anonymous principal, link for an anonymous one

**Mechanism — sampling.** `traceidratio` from `OTEL_TRACES_SAMPLER_ARG` (default `1.0`), applied
**locally**. Never `parentbased_*` for a remote parent. An inbound `sampled` flag can therefore
never raise this host's recording rate — without this, an unauthenticated caller holds a 100×
amplification primitive over a host running at ratio 0.01. Tail sampling is a collector concern.

**Mechanism — attachment.** The `http.server` span is created in the tower layer with **no parent**.
Inbound context is attached **after creation**, via `OpenTelemetrySpanExt::set_parent` or
`add_link` (**RA4**). Post-creation attachment is invisible to the sampler, and that invisibility is
exactly the property that makes the paragraph above true. RA4's caveats are inherited and stated:
`set_parent` is documented as an escape hatch for accepting remote context, intended to be called
**at most once**, and a link added after creation is invisible to samplers.

**Mechanism — which resolution decides.** The rule is per handler, not per request path: **each
principal-resolving handler's own authorizing resolution decides parent-vs-link for the requests it
serves**, and attachment happens once, there. The four `authenticate_request` call sites serve
**disjoint** populations:

- `host/src/lib.rs:1634` — inside `custom_route_handler` (`:1599`), the adapter for
  embedder-registered custom routes (ADR-0052 Phase 2). Its comment states that *this ONE
  resolution is also the principal `RouteContext::mediated_call` spends* (`:1627-1633`), so it is
  the authorizing resolution for every custom route — including an embedder's chat or proxy route,
  which never reaches any other site. It resolves with `.unwrap_or_else(|_| Principal::anonymous())`,
  so an authentication **error** yields an anonymous principal and therefore a **link**, not a
  parent — the error is not propagated, but it is also not upgraded.
- `:2199` — `list_objects_handler`, the `GET /v1` collection listing.
- `:2616` — the data plane (`handle_v1_inner`).
- `:2805` — the verb-invocation and management arm.

No request is decided twice: a custom route is served by `:1634` alone and never reaches `:2805`.

**Mechanism — the rule.** A request whose deciding resolution yields a **non-anonymous** principal
(`Principal::is_anonymous()` false, `host/src/auth.rs:77-79`) has its inbound `traceparent`
adopted as the span's **parent**. Every other request — anonymous, or an authentication error
swallowed to anonymous — records it as a **link** only. `restact.trace.parent_source` is set to
`remote` on every adopted parent and `local` otherwise, so a grafted span is a labelled assertion
and never an invisible forgery. Adopted context is **never echoed** in any response.

The `TRACEPARENT` environment carrier is the other parent source, and it is not caller-supplied:
the host spawns its own workers. It is **inert in phase 1**, because the child builds no exporter
(D9) — this ADR does not claim worker spans join the request trace.

**The loopback clause of the pre-board draft is absent by design.** There is no `ConnectInfo` at
`host/src/lib.rs:1364` (`axum::serve(listener, app)`, not
`into_make_service_with_connect_info`), so a peer-address predicate would have to be added; and
behind the reverse proxy a real deployment runs, every request *looks* loopback, so the predicate
would invert into "admit everyone".

**How this was decided.** The board split **3–3** and the consumer's owner ruled on 2026-09-22 for
the parent reading, in these words: *"The demo doesn't matter — that's just for development,
doesn't need to be considered."* The demo-login posture **does not need to be considered** in
weighing this rule. Both cases are kept on the record, because the phase-3 decision of D11 reopens
this one:

- **For parent (AI, REST/ACT, security experts).** It yields one trace id across an embedder's
  proxy → sidecar → host in phase 1 with no new plumbing, and it keys the rule on the
  authorization kernel's single output rather than standing a second trust tier beside it. The
  grafting attack it admits needs a trace id the host never hands back (no echo; the response
  header is phase 3), and whether a backend renders a *link* as navigation was never verified.
- **For link (architecture, engineering, UX experts).** The predicate's strength is decided by the
  embedder's auth posture rather than by the plane stating the rule, so the trace topology becomes
  posture-dependent across four call sites; and link→parent is a pure widening later while
  parent→link is a visible regression. In phase 1 the writes users actually ask about arrive with
  no inbound context under either text, so the parent reading buys less than it appears to.

**Security's E1, recorded verbatim as its author wrote it** (the condition on which the parent
reading was supported):

> (a) The cheap variant needs no victim's id at all: N authenticated requests carrying **one
> attacker-chosen** `traceparent` merge into a single oversized trace — bounded by the local ratio
> and by the collector's `memory_limiter` and per-trace limits, so it is an analysis nuisance, not a
> DoS, and I price it as accepted. (b) The path that actually matters is in **phase 3**: the moment
> a visible ref ships, the caller who triggered an agent turn learns the id of a trace that also
> holds `agent:<wsid>:<slug>` spans — so a revealed id names other principals' activity, and S1's
> parent tier then becomes a way to write into an operator's picture of the agent plane. The ADR
> must therefore state the rule that **a trace id is never a capability**, and bind the phase-3
> header decision to re-examine parent adoption rather than inherit it.

**So, as a standing rule: a trace id is never a capability.** Nothing is authorized, unlocked,
scoped or attributed by a trace or span id, anywhere, on any plane. And **the phase-3 decision of
D11 re-examines this decision in the same change** — it does not inherit it.

**What a test pins.** (i) An inbound `traceparent` with the `-01` flags byte, at
`OTEL_TRACES_SAMPLER_ARG=0.01`, records nothing beyond what the local ratio would have recorded;
(ii) an anonymous request's inbound context becomes a **link** and never a parent; (iii) a
non-anonymous request's becomes a **parent**, with `parent_source=remote`; (iv) a custom route
(`:1634`) with a valid bearer yields a **parent**, and the same route with an invalid one yields a
**link** — the pin that fails if the swallowed error is ever treated as authenticated; (v) no response on any arm
carries adopted context; (vi) a malformed `traceparent` is ignored entirely — neither parent nor
link, and never an error to the caller.

**Residuals.** E1(a) and E1(b) above, priced as their author priced them. Plus: the rule's strength
is the embedder's auth posture, exactly as the dissent argued — on an anonymous-open host it grants
nothing, and on a host whose bearers are cheap to mint it grants whatever those bearers cost. This
ADR states the rule; it does not claim the posture.

**C.8 amendment (2026-09-29): R2 "graft at export" replaces the `set_parent`-after-creation
mechanism; the sampler set, `parent_source`, worker `TRACEPARENT` and the async link are
implemented as below.** `tracing-opentelemetry` 0.34 (the only release compatible with this ADR's
pinned `opentelemetry` 0.33) starts the OTel span at the first enter or first child (the C.8a
spike), so `OpenTelemetrySpanExt::set_parent` always returns `AlreadyStarted` by the time an auth
decision is known — every deciding site runs deep inside the already-entered `http.server` future.
The board's 3–3 split still resolved for the parent reading (D8 above); only the MECHANISM changes:

- **Graft at export.** A `SpanProcessor`/`LogProcessor` pair (`host/src/telemetry.rs`, the ONE file
  D1 permits to know OpenTelemetry) buffers a candidate root's descendants until the root itself
  ends, then rewrites the WHOLE batch's trace id at once (a parent grant — the root's own span id
  is unchanged, only the trace id and the root's `parent_span_id`/remote flag move), adds ONE link
  (the anonymous case, or an overflow fallback — see below), or forwards the batch unmodified (no
  inbound context at all). The sampler therefore still never sees a remote id — R2 makes that true
  by construction, one level later than D8's original text assumed.
- **`restact.trace.parent_source`** (`remote`/`local`) is stamped directly onto the exported root's
  attributes by the graft processor at that same moment — never through a `tracing` span field,
  since the deciding call sites do not hold a handle to the root span.
- **Bounds (R2's required addition, the C.8a spike's verdict; logs joined the GLOBAL and log-side
  counts, and the age sweep stopped dropping, in fix round 1, review-C8.md rulings 5a/5b/5c; the
  SPAN-side per-root check was still spans-only until fix round 2, review-C8-r2.md m2).** A per-root
  item budget (256, SPANS AND LOG RECORDS COUNTED TOGETHER on both sides), a global item budget
  across every pending root (65,536), a concurrent-root budget (4,096, beyond which a new root is
  simply never tracked), and an age sweep (300 s) for a root whose span never ends. (Corrected, fix
  round 1: the realistic case is a slow upload with no body timeout, never a long-lived SSE stream —
  D4 gives an SSE request's `http.server` no long-lived span at all; it ends when the handler
  returns the stream.) Overflowing the per-root or global budget, from EITHER side, DEGRADES an
  attempted parent grant to the link fallback, flushes the buffer unmodified, and counts — memory
  never grows without bound. The age sweep degrades a root the SAME way rather than dropping it
  outright (fixed round 1; it used to drop the buffer and forget the decision, so a request that
  outlived the sweep exported with no parent, no link and no `parent_source` at all): the shard
  entry itself is kept, because the root's own span has not ended yet, so there is no root to stamp
  a link onto until it finally does — at which point the kept (now-overflowed) entry lets that stamp
  still happen — but (fix round 2, m2) its CONCURRENT-ROOT budget slot is freed immediately at the
  sweep, not held until the span actually ends, so a root whose `http.server` never closes cannot
  hold that slot forever (round 1 held it, which was itself named as the m5 defect: 4,096 such roots
  turned adoption off host-wide until restart). A late span or log
  record whose OWN trace already ended (the async continuation's link, most often) is served by a
  bounded tombstone FIFO (4,096) mapping the local id to its resolved remote id, or parked until the
  target resolves if it is still open — and (fixed, ruling 5c) a parked entry whose target never
  resolves is evicted by the SAME age rule, its span flushed rather than leaked.
- **The sampler set** (`OTEL_TRACES_SAMPLER`): `always_on`, `always_off`, `traceidratio` (with
  `OTEL_TRACES_SAMPLER_ARG`, a float in `[0, 1]`, default `1.0`), or unset (`1.0`) — every other
  value, including any `parentbased_*` variant this ADR's D8 text once assumed as a rejected
  alternative, `jaeger_remote`, and `xray`, is a `fatal:` boot refusal naming the variable, but
  ONLY when an exporter would actually be built (D2's admission gate) — a bad value never refused
  with no endpoint, `OTEL_SDK_DISABLED=true`, or inside a worker. The boot line prints the
  effective ratio in Rust's `f64` `Debug` form (`sampler=1.0`, `sampler=0.01`, …). A span created
  with a LOCAL (not remote) sampled link already attached is always sampled regardless of ratio —
  this is what keeps a `202` kickoff and its background continuation (D8's async split, below)
  captured together below ratio 1, since an inbound link added AFTER a span starts is otherwise
  invisible to the sampler exactly like a parent would be.
- **The async continuation** (`invoke.rs::start_async`) is a NEW ROOT, never instrumented under the
  kickoff's own span — `tracing`'s registry closes a parent only after its children close, so the
  pre-C.8 shape held the kickoff's `http.server` open for the continuation's whole background
  duration. The `202` now ends at the response; the continuation links (`follows_from`) to the
  kickoff's context, local→local, rewritten through the tombstone if the kickoff was itself grafted.
- **Worker `TRACEPARENT`** (D9, below) is graft-aware: the child's Command carries the SAME id the
  request was exported under (the inbound one if adopted, else the local one), read through the one
  public accessor, `telemetry::outbound_traceparent()` — which also seeds the worker's OWN local
  trace id (via `set_parent`, valid before the worker's first span is ever entered) so its stderr
  JSON lines correlate, even though the worker still builds no exporter and joins no trace (D9's
  "inert as a trace hop" is unchanged). A malformed or absent `TRACEPARENT` is ignored — the worker
  starts a fresh local id, silently.
- **stderr correlation** gains one production event: a PRE-DECISION debug-level line (the local id
  only) fires before a parent grant is registered, and a correlation line (both ids) fires
  immediately after — because the LIVE, in-memory span context is never mutated (only the exported
  copy is, at the root's `on_end`), a line printed before the decision naturally still reads the
  local id and every line from the correlation event onward reads the resolved one, simply by
  having the stderr JSON formatter consult the same table the export path does.
- **Non-D8 sites** (management, sub-token minting, MCP, and any other authenticating call site
  outside the four named in D8) never call the graft decision at all — an inbound `traceparent`
  there is inert, exactly as if D8 had never shipped.
- **The stderr correlation line describes the AUTH-TIME DECISION, not the eventual export shape**
  (fix round 1, review-C8.md ruling 7; reworded fix round 2, review-C8-r2.md ruling 1, since the
  line fires when auth decides and a grant made there can still be downgraded LATER by the
  request's own writes): a fresh grant reads "granted adoption … (export falls back to a link if
  the per-root budget overflows)", never "adopted" — the export has not happened yet. Under
  `always_off`, a ratio-excluded root, an untracked root (the concurrent-root budget was full), or a
  root that had ALREADY overflowed — by item budget or by age — before this decision was even
  reachable, the line names the same two ids and says so accurately (linked and WHICH of the two
  reasons, or not grafted at all) instead. A pure `Option<Decision>`-to-text function
  (`telemetry.rs`'s `correlation_text`) is the single source of every wording, pinned directly by
  unit tests, plus one live-process pin for the `always_off` case.
- **C.10 residuals named, not fixed, by fix round 1** (review-C8.md, 2026-09-29): (i) `on_start`
  deep-clones every span via `exported_data()` just to read its name; (ii) the tombstone map is
  guarded by ONE global mutex, not sharded like the pending-root table; (iii) the overflow/age-sweep
  drop counter is visible only to in-process unit tests — no exported metric carries it yet; (iv) a
  request that never carries (or carries a malformed) `traceparent` stays `Unknown`, and therefore
  buffered, for its own WHOLE lifetime — buffering is paid by every sampled request that has no
  header at all, not only a grafted one; (v) nothing joins an async continuation's trace id to its
  kickoff's `202` on stderr — only the exported LINK does that join, and only for a backend that
  reads links.
- **C.10 residuals ADDED by fix round 2** (review-C8-r2.md, 2026-09-29, m3/m4 — named, not fixed):
  (vi) one drain (a root's finalize, or the age sweep) can push up to the global 65,536-item budget's
  worth of spans into the batch span processor's own fixed 2,048-slot queue in one go, all on that
  one request's thread, and the OTel SDK batch processor drops whatever does not fit — "flushed,
  never dropped" (this file's own C.8/C.8a bounds description, above) holds only up to that
  processor-side capacity, not beyond it; (vii) `GraftProcessor::on_end` now also locks the
  `aged_span_flush` mutex on EVERY call to check for sweep-queued spans, even when that queue is
  empty — an atomic non-empty fast path would avoid the lock in the common case.

### D9 — The worker boundary: the parent's span is the child's whole story (option C)

**Mechanism.** Under `RESTACT_ISOLATION=process` the child is a fresh process per invocation with a
one-shot stdin/stdout envelope (`WireRequest`/`WireResponse`, `host/src/process_exec.rs:26-52`),
inherited stderr (`:182`), and **no async runtime** (`host/src/lib.rs:888-889` returns before the
runtime is built at `:893`). The child **builds no exporter** (D2). The parent's `restact.worker`
span is the child's whole story: duration, exit class, and fuel from `WireResponse`.

The spawn's `env_remove` chain (`host/src/process_exec.rs:176-179`, four variables today) gains
**nine** names (amended 2026-09-22, B.4 — the union of this sentence's original eight and
`OTEL_SDK_DISABLED`): `OTEL_EXPORTER_OTLP_ENDPOINT`, the three per-signal endpoint spellings,
`OTEL_EXPORTER_OTLP_HEADERS` and its three per-signal spellings, and `OTEL_SDK_DISABLED`. That is
**defence in depth, not the mechanism** — the mechanism is the `RESTACT_WORKER` gate of D2, because
an embedder may spawn its own children and because a future variable spelling would not be on this
list. `TRACEPARENT` **is** set on the child's environment (D7), and the child extracts it for
stderr correlation only.

**The two options not taken, recorded on the axis that actually decided them.**

- **A — the child exports its own spans over OTLP.** *Viable*: **RA2** established that the SDK
  needs no tokio runtime (batch processors run on an SDK-owned `std::thread` and the default HTTP
  client is blocking), and that it initializes, records, flushes and shuts down in a plain
  `fn main()`. **Rejected on measured cost, not on the absence of a runtime**: provider
  construction is ~0.7–1.1 ms plus a blocking `force_flush` **per invocation**, on top of the
  spawn cost process isolation already pays. Recorded this way so a future phase re-opens it on the
  right axis.
- **B — the child records into an in-memory exporter and returns the spans in `WireResponse`; the
  parent re-emits them with explicit timestamps.** Supported by the API
  (`SpanBuilder::with_start_time`/`with_end_time`). **Deferred on cost and wire-schema growth**, not
  on any ADR-0094/0095 prohibition — the pre-board draft misattributed one, and that
  misattribution is corrected here.

**Honest cost of option C.** On the hardened posture the invocation tree is **one span**: no
sub-invocation spans, no store timings, no per-call egress span from inside the child. And the
child's stderr lines carry a trace id **only under `RESTACT_LOG_FORMAT=json`** — in the default
message-only format the child's stderr has no correlation handle at all. An operator who wants
child-line correlation turns on the JSON format; there is no third option in phase 1. The same
boundary applies to metrics (C.9): the child builds no meter provider either, so any instrument a
worker-side code path would otherwise increment (e.g. `restact.guest.log.dropped`, whose limiter
runs inside the child under this isolation mode) never reaches the parent's exporter at all — the
parent's own `restact.worker.spawn.duration` point is the whole metric-side story for that
invocation, mirroring the span side above.

**What a test pins.** The child's stdout is byte-exact under process isolation with telemetry
configured, and the child prints no `telemetry:` line; the child's `Command` environment contains
`TRACEPARENT` (**stage C only**, once an OTel context exists to propagate — see the Sequencing
scope ruling below; D4's pin list carries the same marker for this move) and
**no** exporter variable in any spelling; with the `RESTACT_WORKER` gate mutated away, the "worker
builds no exporter" pin reddens (and a negative control stays green).

### D10 — The access log: escape first, then extend to verb invocations behind its own switch

**The line's real current scope, enumerated** — because "data-plane + `GET /v1`"
(`docs/configuration.md:170`) understates it, and because the escaping change and the downstream
count-assertion audit both need the site list rather than the sentence. `access_log`
(`host/src/lib.rs:2264-2270`, defined at `:2264`) is called from **eight** sites today:

| Site | What it logs | `subject` from |
|---|---|---|
| `host/src/lib.rs:2237` | `GET /v1` collection listing (`list_objects_handler`), literal `path="/v1"` | `principal.label()` (`:2216`) |
| `host/src/lib.rs:2662` | the SSE subscribe arm, with a **synthetic `method="GET-SSE"`** | `principal.label()` passed directly (`:2665`) — this arm returns at `:2668`, before the `who` binding at `:2670` that the three sites below use |
| `host/src/lib.rs:2698` | the `?meta=…` facet read (`meta_op`, inside `handle_v1_inner`) | `principal.label()` |
| `host/src/lib.rs:2748` | the accessor-dispatch data-plane exit | `principal.label()` |
| `host/src/lib.rs:2783` | the bare-object data-plane exit (`GET`/`PUT`/`DELETE`) | `principal.label()` |
| `host/src/registrations.rs:423` | `POST /v1/{noun}` registration create | `rec.owner` |
| `host/src/registrations.rs:527` | `DELETE /v1/{noun}/{id}` registration delete | `principal.label()` |
| `host/src/sub_tokens.rs:328` | the sub-token mint, logged at path `/tokens/sub` (`:94`'s `ROUTE`, **without** the `/v1` prefix every other site writes) | `principal.label()` |

So: the bare-object data plane, the `?meta=…` facet read, accessor dispatch, the `GET /v1` listing,
SSE subscribe, registration create and delete, and the sub-token mint.

**Mechanism, in order.**

1. **Escape — the one defect.** `access_log` sends `path` and `subject` through `escape_for_audit`
   before the line is built. This closes a live forgery primitive: today a caller who can reach any
   of those sites with a crafted object path writes raw bytes, newline included, into an
   operator-facing stderr line — and `RESTACT_ACCESS_LOG=1` is set in shipped deployments.
2. **`path=` already comes from the matched route parameter, and must keep doing so.** This is an
   invariant to preserve, **not** a fix: no call site reads `req.uri()` today — every one passes a
   literal or `format!("/v1/{path}")` built from the once-decoded matched parameter
   (`host/src/lib.rs:2237`, `:2664`, `:2698`, `:2748`, `:2783`), so the line already carries no query
   string and no doubly-decoded bytes. The concrete object path **stays** — it is the line's entire
   purpose (review SEC-F3/OPS-4: *"without it, bulk enumeration and object writes leave no
   trace"*) — and this is the **one** place a concrete path is admitted, precisely because it is a
   log line and not a telemetry attribute (D4's never-list, and the principle: this is the record,
   telemetry is the view).
3. **Then extend it to the verb-invocation branch, behind its own switch,**
   `RESTACT_ACCESS_LOG_INVOCATIONS` (default off), which is a **scope widener on an already opt-in
   line**: it is inert unless `RESTACT_ACCESS_LOG` is also on.
4. **The grammar does not change.** The invocation line is the same
   `access method=… path=… subject=… status=…` with `path=` the matched concrete route including
   its `:verb` suffix. No new field is added — a new field would break every existing parser, and
   the deployed route *pattern* belongs on the span and the metric, not here.

**Why a second switch rather than widening the first.** `RESTACT_ACCESS_LOG` ships today with a
scope that, whatever `docs/configuration.md:170` says, is the eight-site table above — and
downstream assertions count `access ` lines. Silently adding one line per verb invocation would
change a shipped deployment's log volume and redden count-based assertions that are correct today.
That makes this a **scope change to the line [ADR-0028](0028-object-collection-listing.md)
defined**, so it carries: a dated ADR-0028 amendment (Appendix B), its own switch, a rewrite of
`docs/configuration.md:170` that states the real scope (Appendix A), and a downstream audit of every
count-based `access ` assertion **against the site table above** — the audit's baseline is that
list, not the one-line summary the docs used to carry.

**What a test pins.** (i) **RED:** an object path containing `%0A` produces exactly one stderr line,
with the newline escaped — the test that fails today; (ii) the same for a subject containing a
control byte; (iii) the preserved invariant: a request whose URI carries a query
string still logs no query string, from every one of the eight sites; (iv) with `RESTACT_ACCESS_LOG=1` alone, a verb invocation logs **no** `access `
line (the count-preserving control); (v) with both switches on it logs exactly one; (vi) with
`RESTACT_ACCESS_LOG` unset and `RESTACT_ACCESS_LOG_INVOCATIONS=1`, nothing is logged.

**Residuals.** The line still carries the concrete path and the subject in plain text on stderr, by
design; escaping makes **one event exactly one line**, and — fix round 2, R8, replacing the "not
unforgeable, only unsplittable" wording this residual carried through round 1 — **one field exactly
one token**: `path` and `subject` go through `escape_field` (`host/src/egress.rs`), not
`escape_for_audit` — every ASCII control byte (tab included), the space, and the backslash become a
`\xNN` escape, so a value can contain none of those bytes. That means a parser MAY split the line on
single ASCII spaces and read each field at its first occurrence, and get the right answer — true
now, not merely "unsplittable": round 1's escaping closed only the newline vector, and a crafted
path or subject could still shadow the next field with its own `key=value` text (review B4, measured
live, unauthenticated). And the invocation extension makes the access
log the **unsampled per-route record** that D5's overflow fold relies on — so if an operator leaves
`RESTACT_ACCESS_LOG_INVOCATIONS` off, the compensating control D5 names is not actually armed. The
`docs/configuration.md` text says so in as many words. One further residual (fix round 3, Minor B4):
the split this guarantees is on the **ASCII** space (0x20) only — non-ASCII whitespace such as
U+00A0, U+2028 or U+3000 is not escaped and passes through a value verbatim, so a Unicode-aware
tokenizer (Python's `str.split()`, JS's `/\s+/`, Rust's `split_whitespace`) can still be shadowed by
one of those; a parser must split on the single ASCII space specifically, as this residual already
says, not on "whitespace" generally.

**Amendment (2026-09-24, B.6 cluster 7b security round, ruling 9).** D10's "escape first" mechanism
extends past the access log to every remaining site in the crate that interpolates a caller-,
guest- or deployer-chosen value into a `tracing` line, plus three adjacent leaks the same review
found: a boot/error line that logs an operator-configured URL, and a store-layer error that echoes
stored/deployment content verbatim.

- **P-1 (log-line forgery).** Every driven and undriven cluster-7b site named in
  `host/tests/adr0100_b6_sec_log_hygiene.rs`'s header inventory now routes its interpolated value
  through `escape_field` (a value with more fields after it on the line) or `escape_for_audit`
  (the line's last, free-form field) before the `tracing::` call — the same D10 mechanism, applied
  to every site that inventory names, not the access log alone. This closes a residual D10 itself
  did not fix: a guest's own thrown error text (`wasm_exec.rs`'s `[hook …] not fired: {e}`,
  `registrations.rs`'s `firing failed: {e}`) can carry a raw newline directly in the THROWN
  message, not merely in an already-multi-line stack trace — `escape_for_audit` closes it to one
  line using the audit-line variant of the same escape D10 established for the access log's
  `path`/`subject` (those two fields use `escape_field`, not `escape_for_audit`; the two functions
  share a mechanism, not an implementation). **Round-1 fix (2026-09-24, security review):** the
  first pass left two driven sites on a targeted `.replace()` of one named value instead of the
  whole rendered error (`management.rs`'s auto-create-object warning, `wasm_exec.rs`'s bound
  object.set drop and atomic-commit-discard warnings at two sites) — a second caller-controlled
  value elsewhere in the same error text passed through unescaped. Both now escape the whole `{e}`
  via `escape_for_audit` before formatting it into the line, closing that gap; also fixed in the
  same round: `escape_for_audit`/`escape_field` now treat U+0085 (NEL), U+2028 (LINE SEPARATOR) and
  U+2029 (PARAGRAPH SEPARATOR) as forge vectors alongside the ASCII/C1 control ranges, since a
  Unicode-aware line splitter treats them as line breaks too; ordinary non-ASCII text is untouched.
- **P-3/P-4/B-1 (operator-URL userinfo).** `RESTACT_OIDC_JWKS_URL`, `RESTACT_SECRETS_URL`, and the
  OIDC success banner's `issuer`/`jwks` fields can carry a `user:password@`/`user@` userinfo an
  operator embedded for their own reasons; `telemetry::redact_url`/`redact_url_in`
  (`host/src/telemetry.rs`) strip it before any boot line, error, or OpenBao status message quotes
  the URL back. A JWK's own key material (`AlgorithmParameters::OctetKey`/`OctetKeyPair`/`Other`)
  is never `{:?}`-dumped; only the key's kind is named. **Round-1 fix:** the first pass matched only
  a known-literal userinfo prefix, missing a `ureq`/`url::Url` percent-normalized re-serialization
  of the same userinfo, a raw (non-percent-encoded) `#`/`?` byte inside it, and a missing/typo'd URL
  scheme. `redact_url` began parsing with `url::Url` (added as a direct dependency, same locked
  version already in the tree transitively) and clearing username/password when parsing succeeds
  with a host, but fell back to a lenient hand scan — which still echoed the input — for anything
  `url::Url` rejected or found no host in. **Round-2 fix (2026-09-24, review-B6-c7b-sec.md R2-B1):**
  the lenient fallback is deleted. `redact_url`'s decision is now exactly: (1) no `@` at all in the
  raw value → unchanged, byte-identical (no re-serialization); (2) `url::Url::parse` fails, OR the
  parsed URL has an empty username AND no password despite the raw value carrying an `@` (the `@`
  is unaccounted for — e.g. `https://u/PW@host` parses fine with host `u`, but the whole userinfo
  landed in the path) → the fixed literal `<unparseable url>`, **never any byte of the input**;
  (3) otherwise splice the userinfo span out of the RAW string (keeping the operator's own
  spelling — case, path bytes, unresolved `..` segments) and verify the splice by re-parsing it and
  comparing to the originally parsed URL with credentials cleared, falling back to the placeholder
  on a mismatch (guards against a raw byte, e.g. a backslash inside a special-scheme authority,
  silently shifting where the real host is). `redact_url_in` (the sibling for text that EMBEDS a
  URL, e.g. a `ureq` transport error) is unchanged by round 2 — it is, and always was, a purely
  generic `://…@` scrub; it never parses with `url::Url` at all. **Two limits (fix round 3,
  review-B6-c7b-sec.md R3-n1/R3-n3), the ruling's accepted cost, not a defect:** (a) step 2's test
  cannot distinguish "the userinfo landed in the wrong span" from an ordinary URL that legitimately
  carries a bare `@` outside the authority — `https://host/a@b`, `https://host/jwks?tenant=a@b`, and
  `https://@host/jwks` all print as `<unparseable url>` too, mangling a value that held no
  credential at all; the ruling prefers the placeholder over any risk of a leak. (b) `redact_url`
  strips **userinfo only** — a credential an operator instead puts in the query string, e.g.
  `?token=SENTPW`, is not this function's business and prints unchanged.
- **F-2/m-1 (stored-content echo).** `FsStore::get_attrs`, `pg/store.rs`'s `get_attrs()`/`query()`/
  `registrations()`/`deployments()`/`deployment()`, and the OpenBao metadata/timestamp response
  parse each mapped a `serde_json` (or, for the timestamp, an RFC3339) parse/shape error through
  verbatim; a `Category::Data` error Displays the offending scalar from the record itself. These do
  **not** collapse to one identical message shape: `FsStore::get_attrs` and the OpenBao
  response-shape mismatch report a fixed message that names the parse **position** (line/column),
  never the value — the same shape `secrets.rs::read_map`'s `FileSecretsBackend` already used for a
  corrupt secrets file, generalized here to the object store and to the OpenBao backend; the OpenBao
  *timestamp* error (as opposed to the response-shape one) names no position at all, only its own
  fixed text ("not a valid RFC3339 UTC timestamp"). `pg/store.rs` has **five** `serde_json::from_value`
  call sites, not a single unified mapper: `deployments()`/`deployment()` keep their own
  `map_deployment_row_err`, whose fixed text names the record "deployments" (accurate for those two
  — this is genuinely a deployments record). **Round-2 fix (review-B6-c7b-sec.md R2-m2):**
  `get_attrs()`/`query()` (object attrs) and `registrations()` were also routed through
  `map_deployment_row_err` in the round-1 fix, so a corrupt attrs or registration row was
  misreported as "invalid deployments record" — a neutral sibling, `map_stored_row_err(e, kind)`,
  now reports "invalid object record"/"invalid registration record" for those three sites instead;
  `FsStore::get_attrs` keeps its own, unrelated position-only mapping (line/column) and was never
  meant to share a mapper with the PostgreSQL store — round 1's "one shared mapper" wording covering
  both stores was a documentation error, corrected here. Every PG mapper's message is
  **fixed and position-free** — `serde_json::from_value` parses an already-decoded `Value`, which
  carries no line/column to name. `Category::Syntax`/`Category::Eof` are unaffected throughout and
  keep serde's own text, since that text never quotes the input.
- **F-2 amendment (2026-09-24, review-F2.md M-4).** FS manifests
  (`deployments.json`/`registrations.json`): present but unparseable →
  `FsStore::open` refuses; with `RESTACT_DATA_DIR` set, that refusal is a FATAL
  boot exit (durability was asked for, so no silent fallback to an ephemeral
  `MemStore`). Mid-life, the same tripwire guards `put_deployment`/
  `delete_deployment`/`put_registration`/`delete_registration`: a refused write
  returns a generic 500 `store-error`, never the raw parse failure. Every error
  text is position-only (line/column), never a stored value. Depth:
  `host/src/lib.rs`'s `open_backends` (the fatal pair), `host/src/store.rs`'s
  `read_manifest_or_refuse` and its four call sites, `host/src/management.rs`'s
  `store_error_problem`, `host/tests/adr0100_b6_c6_lib_boot.rs`'s
  `b6c6_data_dir_*` pins.
- **P-4 (OpenBao error bodies).** An OpenBao HTTP error response's body (JSON or plain text) is
  OpenBao/policy-engine-controlled content this host has no business echoing to an arbitrary
  invoker or to stderr; `map_ureq_err` now reports only the status code plus a short fixed class
  (`permission denied`, `not found`, `sealed`, `server error`, `request denied`), never the body.

None of this widens D10's own switches or line grammar — `RESTACT_ACCESS_LOG`/
`RESTACT_ACCESS_LOG_INVOCATIONS` are unaffected. `docs/configuration.md`'s "Log hygiene" note
(Security section) is the operator-facing summary; the full site inventory and pin list live in
`host/tests/adr0100_b6_sec_log_hygiene.rs`, `host/tests/adr0100_b6_c7b_final_sites.rs`, and (for the
round-1 fix itself) the same two files' updated pins plus `host/src/telemetry.rs`'s and
`host/src/egress.rs`'s unit tests.

### D11 — Surfacing a trace id to a user: `Server-Timing: trace`, phase 3, errors only

**Mechanism (phase 3, not this phase).** When telemetry is enabled, the host emits
`Server-Timing: trace;desc=00-<trace-id>-<span-id>-<flags>` on responses with status **≥ 400
only**, with the flags byte held constant or the header suppressed under a sub-1.0 sampler ratio
(the flags byte is otherwise a sampling oracle), and **never** for a request whose inbound context
the host adopted (D7's no-echo rule). `Server-Timing` is added to `host/src/lib.rs:1838-1843`'s
`expose_headers` list in the same change, because custom response headers are not CORS-safelisted
and a cross-origin generic client cannot otherwise read it. The precedent for host-asserted
response metadata is the draft's own: *"The header is host-asserted metadata and MUST be carried as
a response header, never injected into the verb-authored representation"*
(`spec/draft-byrd-restact-protocol-00.md:1467-1469`).

**`traceresponse` was considered and declined.** **RC1**: it is **not** in the published Trace
Context Level 2 draft, not in the IANA field registry, and its standalone document is a
placeholder. The live editor's-draft mechanism for the response side is the `Server-Timing` `trace`
metric, so that is what this ADR names.

**Why ≥ 400 only.** The need is "a user saw an error and has nothing to quote". A header on every
response is a per-request side channel for no added answer.

**This decision re-examines D8 in the same change.** Per E1(b), shipping a visible reference is the
moment a revealed id names other principals' activity; the phase-3 change therefore re-decides
parent adoption rather than inheriting it.

**What a test pins (when it ships).** A 500 carries the header, a 200 does not; a request whose
context was adopted carries none; under a sub-1.0 ratio the flags byte is constant across sampled
and unsampled responses (or the header is absent); `Server-Timing` is present in
`Access-Control-Expose-Headers`.

**Residuals.** `Server-Timing` is a performance header being used as a diagnostic carrier, so
browser devtools will render it in their timing UI — acceptable, and the reason the value is a
single `desc` string rather than a duration. And a client-side affordance (a toast reference, a copy
action) is **not** part of this record: RC4 measured that backends look up the **full 32-hex id**
and no prefix, and a client control is a design decision on the consumer's plane, not here.

### D12 — The OTLP transport: exact feature list, plaintext in phase 1, and the reqwest 0.13 ruling

**Mechanism — the dependency line, exactly.**

```toml
opentelemetry-otlp = { version = "0.33", default-features = false,
  features = ["http-json", "reqwest-blocking-client", "logs", "internal-logs"] }
```

One sentence per feature, each verified against the crate at the pin:

- **`http-json`** — the OTLP `http/json` codec, pinned end to end (host, embedder sidecar, and the
  stub receiver the tests read) so the negative controls inspect a canonical, greppable encoding
  rather than protobuf frames. RA5 confirms `http/json` for all three signals in the Rust crate.
- **`reqwest-blocking-client`** — required, not optional: `default-features = false` switches the
  default client off, and a bare `http-json` build **fails at boot** with
  `no HTTP client is configured` (`opentelemetry-otlp-0.33.0/src/exporter/http/mod.rs:271-276`).
  The blocking client's export runs on an SDK-owned `std::thread` batch processor and needs no
  tokio runtime (RA2).
- **`logs`** — because `http-json` does **not** imply the logs signal; without it the log appender
  of D1 has no exporter to talk to.
- **`internal-logs`** — because without it the SDK's own export failures are invisible and a
  misconfigured endpoint fails silently. With it, they arrive as `tracing` events, which the
  subscriber this host installs will print (RA9).

An **explicit export timeout** is set programmatically (proposed: **10 s**), so a hung collector
never stalls anything on a request path and no `OTEL_EXPORTER_OTLP_TIMEOUT` read decides it (RA7's
per-field short-circuit is what makes setting it deterministic).

**Mechanism — TLS.** *(Superseded in part by the 2026-09-30 amendment below: `https://` is now an
optional, verified transport; the rustls-only and no-C-TLS guard rules stand.)* **No TLS backend
is compiled in phase 1.** Plaintext OTLP to an in-network
collector, stated here before any operator points a host at `https://`. When TLS is added it is
**rustls-only**, and a guard asserts that `--features otel` adds no `native-tls` and no
`openssl-sys` to the tree — a C TLS stack must not enter the process that executes untrusted verbs.
`cargo deny check` is re-run under **both** feature settings; note the two-scope shape at
`deny.toml:3-8` — the root run covers host + conformance, and the workspace-excluded js-runner
scope is untouched because this feature does not reach it.

**Mechanism — the reqwest 0.13 ruling.** `reqwest-blocking-client` brings **reqwest `^0.13`**
(0.13.x — 0.13.5 at the time of that audit) into this workspace, **beside `mcp/`'s held 0.12.28**
(`docs/dependency-majors-2026-09.md:43`, which records the hold and says it *"wants an ADR"*). The consumer's owner **accepted** that on
2026-09-22 — "needs to happen at some point" — and this is the record:

1. **Two reqwest majors live in one lockfile** until `mcp/` moves. They compile twice and must be
   audited twice; that is accepted as transitional. `mcp/`'s hold stands on its own reasons, and
   the majors row already notes a parallel cost: reqwest 0.12 requires `tower-http ^0.6` while the
   host is on 0.7, so the graph already carries two `tower-http` majors.
2. **The three consequences `dependency-majors-2026-09.md:43` names are adopted knowingly**:
   0.13's `rustls` feature (there is no `rustls-tls` any more) unconditionally pulls
   `rustls-platform-verifier`, moving certificate verification from the compiled-in `webpki-roots`
   bundle to the **OS trust store** with no feature to opt out; the default crypto provider changes
   **ring → aws-lc-rs**; and slim container bases ship no root CAs, so a component that worked on
   0.12 fails at runtime on 0.13 until `ca-certificates` is installed.
3. **Phase 1 compiles no TLS, so none of the three applies yet** *(they armed on 2026-09-30; see
   that amendment, which answers the crypto-provider question)*. They arm themselves the day TLS
   is enabled on this channel — which is why the rustls-only rule, the no-C-TLS guard, and the open
   question of whether to pin one workspace crypto provider (`rustls-no-provider` plus an explicit
   `CryptoProvider::install_default()`) are written down **now**, in the change that brings the
   major in, rather than discovered later.

**No hand-written `opentelemetry_http::HttpClient` adapter over `ureq`.** RA1 proved one works
(a ~25-line impl compiled and ran, with zero `reqwest` in the tree) and measured the saving at ~27
crates in a scratch project — while building *slower* in that trial. The board declined it 5–1: it
makes this host the **unlinked owner** of timeout, error and certificate semantics on the one
outbound channel that is exempt from egress mediation (D7's residual), for a saving that lands only
in builds which opted in. Recorded so it is not re-proposed without the reqwest-0.13 context above.

**What a test pins.** `--features otel` builds and exports to the stub receiver over `http/json`;
the same build's dependency tree contains no `native-tls` and no `openssl-sys`; `cargo deny check`
passes with and without the feature; an endpoint at a closed port boots healthy, no request exceeds
its bound, and SIGTERM exits within the bounded shutdown flush — **corrected 2026-09-29 (C.10,
M-1):** the boot line still reads `export=ok` for a closed-port endpoint (see D3(iv)'s own amendment
above for why), never `export=failed(...)`.

**Residuals.** 0.x lockstep versioning across five OTel crates is the standing maintenance cost,
contained but not removed by the one-module rule. And the exporter's dependency subtree is large
relative to what it does — accepted because it is the maintained, linked implementation, and
because it is absent from a default build.

## What is NOT asked

- **No protocol change.** No route, media type, discovery token, request field or response field in
  phase 1; `wit/world.wit` stays byte-unchanged (D6); the `openapi/` surface is untouched. The one
  client-observable addition this record foresees is D11's phase-3 response header, which is
  host-asserted metadata on the existing precedent.
- **No verb-facing telemetry capability.** No `telemetry` or `metric` import, no span from guest
  code, no attribute a verb can set. Verb *lifecycle* is observable because the host does the
  deploying, editing, rolling back and invoking; verb *output* never enters a signal.
- **No `/metrics` route** (D5). **No exporter destination from data** — `OTEL_*` process
  configuration only, through one accessor (D2). **No `*_HEADERS` variable read by this host**: a
  backend credential lives on the collector.
- **No `tracing` for the sake of removing `eprintln!`.** The 148 sites convert as a rolling lane
  gated by stderr snapshot tests; if a cluster cannot keep its bytes, it does not convert.
- **No claim that CI proves export.** CI never sets an endpoint; the export path is proved against
  an in-repo stub receiver.

## Residual risk, stated

Collected from the decisions, in the order an operator meets them.

- **A misconfigured or hung collector is the likeliest real state** (RA9). `internal-logs` is on, the
  bounded post-init flush states the outcome on the boot line, the export timeout is explicit, and
  the misconfigured-endpoint control is mutation-verified — but a collector that starts failing
  *later* is visible only in the SDK's own diagnostics, and anything in the batch buffer is lost on
  `SIGKILL`.
- **Metric legibility is attackable and the attack got cheaper** (D5). Compensated by visibility, by
  owner-gated deploys under strict object binding, and by the access log — the last of which is only
  armed if the operator turns on `RESTACT_ACCESS_LOG_INVOCATIONS`.
- **Under process isolation the guest-log limiter bounds an invocation, not a process** (D6 residual
  d), and on an anonymous-open host the per-tenant bucket collapses into the ceiling.
- **A grafted parent is admissible by design** for any non-anonymous principal (D8, E1(a)), and the
  strength of that predicate is the embedder's auth posture, not this host's.
- **`enduser.id` rides raw wherever the collector sends it** (D4), by ruling.
- **The exporter is an unmediated outbound channel** (D7 residual) and the OTLP receiver is an
  unauthenticated write port — which is why the binding principle exists: a forged OTLP record
  changes no decision and is not the record.
- **Stderr byte-compatibility is a test-enforced property, not a structural one.** The snapshot
  harness is the only thing standing between the conversion lane and about fifty scripts that grep
  exact lines.
- **A converted diagnostic can vanish from stderr at the default with no error at boot** (D3
  residual b) — either because it lands below `info` (e.g. an explicit `RESTACT_LOG=info` narrows
  further to `RESTACT_LOG=debug`-only sites), or, since the B.6 step 0 default narrowing, because
  its target skips conversion rule 3 (`restact.<area>` / `restact_host::`-module-path).

**C.10 close-out — every implementation residual from C.8/C.9 onward, consolidated in one list, each
with its consequence stated:**

- **C.8, the per-span deep clone (graft-at-export).** `GraftProcessor::on_start` calls
  `span.exported_data()` — a full clone of the span's data — on **every** span start on an
  exporting host, just to read its `name` and `parent_span_id` and decide whether it is a candidate
  root (`telemetry.rs:2611-2617`); this is not scoped to buffered candidate roots or paid only while
  a decision is pending — it runs on every single span, including ones that are never candidates
  at all; consequence: one full-clone allocation-and-copy on every span start in the process, on
  any host that exports.
- **C.8, the global tombstone mutex.** The bounded FIFO mapping a late span/log record's local id to
  its resolved remote id is one process-wide `Mutex`; consequence: every async-continuation link and
  every graft resolution serializes through it, a single contention point under high concurrent
  fan-out.
- **C.8, the test-only drop counter.** The per-root/global/concurrent-root overflow counts are
  incremented and readable only under `#[cfg(test)]`; consequence: an operator has no production
  signal for how often grafting silently degrades to a link — only a test can see the rate.
- **C.8, a request with no inbound `traceparent` still buffers for its whole life.** Every root, not
  only ones carrying inbound context, sits in the graft buffer until it ends, because the decision of
  whether it COULD have been a graft target is not known until then; consequence: the per-root/global
  budgets (D8 amendment) are sized against every request, not only grafted ones.
- **C.8, no stderr join between a `202` kickoff and its background continuation.** The correlation
  line fires at auth time (D8 amendment) but nothing on stderr later ties the kickoff's own request
  line to the continuation's; consequence: an operator reconstructing a kickoff's full story needs the
  exported trace (the link), not stderr alone.
- **C.8, a drain can exceed the SDK's own 2,048-slot batch queue.** A single request minting a large
  worth of spans in one go can enqueue more than the batch processor's fixed capacity; consequence:
  "flushed, never dropped" (the graft mechanism's own guarantee) holds only up to that processor-side
  capacity, not beyond it — the SDK itself drops what does not fit.
- **C.8, a second mutex lock on every `on_end`.** `GraftProcessor::on_end` locks the `aged_span_flush`
  mutex on every span end to check for sweep-queued work, even when that queue is empty; consequence:
  one avoidable lock/unlock pair on the common (non-sweep) path, in exchange for not missing a
  sweep-queued flush.
- **C.9, one `Mutex<HashMap>` per instrument KIND, process-wide.** `telemetry.rs:64-88` holds one
  lock per instrument *kind* (e.g. one lock shared by every histogram in the host), taken across
  every `.add`/`.record` call for that kind, not one lock per individual instrument; consequence:
  every histogram in the process (and, separately, every counter) contends on the same lock, so
  contention is per-*kind*, not per-instrument and not eliminated — three lock sites (one per kind
  across the three views) instead of a lock-free counter.
- **C.9, `otel`-off builds still pay the label `String` allocations.** The route/verb-kind label
  computation that feeds the three instruments runs (and allocates) even when the `otel` feature is
  compiled out and nothing consumes the result; consequence: a small, unconditional allocation cost on
  every invocation on a non-`otel` build, traded for one code path instead of two.
- **C.9, `provider` was OMITTED (not struck) from `restact.llm.calls`/`restact.llm.tokens`'s
  labels** — `provider` is a closed code enum (`REGISTERED_PROVIDERS`, `llm.rs:152`) validated
  before any record exists (`llm.rs:878`), so labeling by it is permitted, but threading the
  validated value from `dispatch` to `complete()`'s metering call was not done this task (D5's own
  row, above, states this correctly); consequence: a metrics consumer cannot break down
  `restact.llm.calls`/`.tokens` by provider today, only by outcome/direction — `restact.invoke.*`
  never had a provider label to begin with and is unaffected.
- **Process isolation's worker-side metrics.** Under `RESTACT_ISOLATION=process` the child builds no
  meter provider (D9, extended to metrics the same as traces): no `restact.invoke.duration`/`.fuel`
  instrument records a per-invocation-in-a-worker sample from inside the child; consequence: the
  parent's own record of the invocation (duration/outcome from `WireResponse`) is the only telemetry
  for a worker-executed invocation — the same boundary D9 already states for traces, extended here
  to say it applies to metrics too.
- **C.10, `restact.sse` is a dead body-allowlist entry under the fixed `INFO` ceiling.** D3's body
  allowlist (`EXPORT_BODY_TARGETS`) admits `restact.sse` and `restact.lifecycle` as targets whose
  messages carry a body when exported, but `restact.sse`'s only event (the subscribe marker,
  `lib.rs:2978`) is DEBUG-level, below C10-dec-1's fixed `INFO` export ceiling; consequence:
  `restact.sse` can never actually export at any `RESTACT_LOG` setting — raising its own level was
  deliberately declined (C10-dec-1 above: doing so would change default stderr output) rather than
  fixed, so the allowlist entry is correct but presently inert.

- ~~**Histogram percentiles were meaningless (C.9).**~~ **CLOSED 2026-09-29 (follow-up amendment).**
  Every host histogram was built with no unit and no boundaries, so the SDK's default
  `[0,5,10,…,10000]` applied to values recorded in seconds (every request under 5 s in one bucket)
  and to fuel in the millions (`+Inf`). Each histogram now carries a UCUM unit and explicit
  boundaries through the meter-provider view.
- ~~**An `https://` OTLP endpoint booted `export=ok` and then lost every send.**~~ **CLOSED
  2026-09-29 (follow-up amendment).** A non-`http` endpoint scheme is now a fatal boot refusal on
  the generic and every per-signal endpoint variable.
- ~~**`restact.events.subscribers` could export a stale value (C.9).**~~ **CLOSED 2026-09-29
  (follow-up amendment).** The count update and the push into a synchronous last-value gauge were
  not atomic together, so concurrent connects/drops could leave the export below the true count or
  nonzero after every subscriber closed. It is now an observable gauge whose callback reads the live
  atomic count at collection time (still label-free and host-wide; D5 unchanged). The other
  count-shaped instruments (`http.server.active_requests`, invoke in-flight) are up-down counters,
  which are commutative and have no such race.

`restact.llm.provider` is filed as its own follow-up row in [`DEFERRED.md`](../../DEFERRED.md)'s new
"Observability (ADR-0100)" section, not merely named here.

## Alternatives considered

- **`otel` on by default upstream** (the pre-board draft). Rejected on this repo's feature
  convention: generic capabilities ship off (`host/Cargo.toml:24-39`, and the `openbao` comment
  that ships off *while stating it costs nothing*), and the opt-in belongs in the consumer's
  manifest, where its own rules make the posture reviewable.
- **`log` + `env_logger` instead of `tracing`.** No spans, no structured fields, no context
  propagation, and the OpenTelemetry bridges are `tracing`-first. It would close the "structured
  logging" half of ADR-0022's deferral and none of the rest.
- **A hand-written `ureq` `HttpClient` adapter** (D12). Works (RA1); declined 5–1 as unlinked
  ownership of timeout, error and certificate semantics on the one unmediated outbound channel.
- **A host-side top-N route cap with an `other` bucket.** Withdrawn by its proposer once RA3
  established the SDK's own fold: it would be a second, weaker implementation of a mechanism the SDK
  already has, with an aggregate that no longer sums.
- **Route on spans only, with route rates derived by the collector's `spanmetrics`** (failed 1–5;
  the security expert's minority view, recorded at D5). Span-derived rates inherit the sampling
  ratio and cannot be tested in a CI with no collector.
- **Prometheus `/metrics` on the host.** An operational route on a push-only service, needing a
  discovery token this record declines to mint, served by a deprecated crate.
- **`traceresponse` as the response header name.** Unpublished, unregistered, placeholder document
  (RC1).
- **A long-lived SSE subscription span.** Not exported until it closes, lost on `SIGKILL` (D4).
- **The child process exporting its own spans** (D9 option A) — rejected on RA2's measured cost.
- **Child spans returned in `WireResponse`** (D9 option B) — deferred on cost and wire-schema
  growth.
- **Truncating an over-cap guest log line** instead of dropping it (D6 step 2) — a truncation lets
  the caller choose the surviving prefix, re-opening the forgery the escaper closes.
- **Widening `RESTACT_ACCESS_LOG` in place** to cover invocations (D10) — changes a shipped
  deployment's log volume and reddens count-based assertions that are correct today.
- **Storing telemetry as REST/ACT objects.** ADR-0089 chose objects where attribution needed a
  policy-governed resource; telemetry is high-volume and operator-facing, and the binding principle
  says the objects stay authoritative while telemetry stays a view.
- **A parent-based sampler honouring the inbound `sampled` flag.** A 100× amplification primitive in
  the hands of any caller (D8).

## Sequencing (four stages, and the first one carries no OpenTelemetry at all)

1. **Stage A — OTel-free hardening, its own PR, bumps independently.** D6 (guest-log escaping, the
   byte cap, the two buckets keyed on `invoker`, the drop marker) and D10 (access-log escaping,
   `path=` from the matched parameter, then the invocation extension behind
   `RESTACT_ACCESS_LOG_INVOCATIONS`, with the ADR-0028 amendment and the
   `docs/configuration.md:170` rewrite). This stage closes two live holes, adds no dependency, and
   is separable on purpose: a consumer can take it on its own pin bump while the rest is still being
   built.
2. **Stage B — the `tracing` foundation.** The `telemetry` module, `EnvFilter`, the hand-written
   `FormatEvent`, the public worker-safe `init`, the `RESTACT_WORKER` accessor, the `telemetry:`
   boot line with its bounded flush, the `env_remove` extension; the **process-level stderr snapshot
   harness lands here, before any conversion**; the tower-layer request span with semconv attributes
   and no parent, and the `spawn_blocking` carry-over. **Scope ruling (orchestrator, 2026-09-22,
   increment B.5):** D8's post-auth attachment, the local sampler with its ratio-0.01 test, no-echo,
   `parent_source`, and `TRACEPARENT` onto the worker spawn all move to stage C — every one of them
   is context ADOPTED from (or propagated to) an OpenTelemetry carrier, and stage B is, by this
   stage's own name, OTel-free; there is no `traceparent`/context to adopt, echo, sample against, or
   label the source of until stage C's SDK is in the tree. `spawn_blocking`'s carry-over stays here:
   it is pure `tracing` (a `Span`/`Dispatch` handle crossing a thread hop), needs no OTel context,
   and is exercised at B.5 by the same in-memory capture layer as the rest of stage B's span tree.
   **B.5 shipped, in this stage, every SPAN this ADR names — not just the tower-layer request
   span above:** D4's `restact.invoke`/`restact.worker`/`restact.store.op`/`restact.egress.call`/
   `restact.schedule.fire`/`restact.auth`/`restact.policy` spans, the verb lifecycle spans
   (`restact.verb.deploy`/`.property`/`.rollback`, `restact.object.delete`), and the LLM/egress
   spans, all pure `tracing::Span`s exercised by the same in-memory capture layer, none of them
   needing an OTel context or exporter to exist. Only the two things stage C actually requires an
   SDK for — D5's **metrics** and the verb lifecycle **counter** — stay deferred; see stage C below.
3. **Stage B′ — the rolling conversion lane, trailing B and never gating it.** 148 `eprintln!` sites
   → `tracing` events, one file cluster per change (`lib`, `wasm_exec`, `egress`+`llm`, `store`+`pg`,
   registrations+`events`, `management`+`invoke`, the rest), each gated by the snapshot harness and
   each holding D3's level rule.
4. **Stage C — OTLP export.** The `otel` feature with D12's exact line, the providers, the facade,
   D6's hard-coded target filter, shutdown off the runtime thread, the structural pins, the no-C-TLS
   guard, `cargo deny check` both ways; D8's post-auth parent/link attachment, the local sampler with
   its ratio-0.01 test, no-echo, `parent_source`, and `TRACEPARENT` onto the worker spawn (moved from
   stage B per the 2026-09-22 scope ruling above — this is where an actual OTel context first
   exists to adopt one from); whether the async operation's continuation should be a `follows_from`
   LINK rather than a PARENT to its kickoff request, so a `202`'s exported `http.server` span
   doesn't outlive the whole operation (documented as a stage-B behavior in D4 above, decided
   here); then D5's metrics with the route view and its `limit + 1` negative
   control (D4's invocation/worker/store/event/schedule/auth/policy spans, the verb lifecycle spans,
   and the egress/LLM spans all already shipped in stage B — see stage B above; only their METRIC
   counterparts wait on the SDK); then the verb lifecycle counter and the non-injection test, `model`
   struck. Last: `docs/configuration.md`'s `### Observability` section (Appendix A), and this ADR
   moves to
   `accepted`.
5. **Phase 3, deferred until measured need:** D11's response header (which re-decides D8), the
   worker option B re-measurement, and any client-side affordance — none of them in this program.

## Testing (acceptance criteria for the implementing changes)

Beyond each decision's own pins, four properties hold across the whole program.

1. **Every absence assertion is paired with a presence assertion over the same payload.** The
   exfiltration battery (D4) greps every exported span, metric and log record for each sentinel in
   plain, base64, percent-encoded, per-JWT-segment and prefix forms — and asserts, in the same test,
   that a value which *should* be there is.
2. **Guards are attacked, not read.** The change that adds a pin also runs the mutation that should
   defeat it — delete the escaper, inject `traceparent` on egress, bake the endpoint, make the view
   inert, break the flush check, key the limiter on `principal` — and records that the pin went red,
   with a negative control that stayed green. Mutation probes restore by writing bytes back.
3. **Process-level, not return-value-level, for every stderr grammar.** The existing audit tests
   assert a returned `String` (`host/src/egress.rs:5710`); the new harness spawns the host and reads
   its stderr, which is the surface about fifty downstream scripts actually depend on.
4. **Zero-cost CI stays zero-cost.** No upstream lane sets `OTEL_EXPORTER_OTLP_ENDPOINT` to anything
   but an in-repo stub; no lane requires a collector; `--features otel` is built and audited, not
   pointed at a network.

## Consequences if accepted

- This host gains structured, correlated diagnostics and an exporter that is absent from a default
  build, closing the older half of ADR-0022's deferral (`:114`) and turning ADR-0015's
  report-don't-gate posture into something graphable.
- Two live holes close in the first stage — a verb can no longer forge an operator-facing stderr
  line through `host.log`, and neither can a caller through a crafted object path — and the WIT's
  existing per-tenant promise becomes true.
- `tracing` becomes an unconditional dependency and the subscriber becomes part of boot: an embedder
  that wants its own subscriber must call `telemetry::init` (or accept the host's), which is a new
  embedder-visible contract.
- The access log's scope becomes operator-selectable, which is a documented behaviour change to the
  line ADR-0028 defined (amendment in Appendix B).
- reqwest `^0.13` (0.13.x) enters the workspace beside `mcp/`'s 0.12.28, with the TLS-posture
  consequences recorded and inert until TLS is enabled on this channel.
- The host acquires a second outbound HTTP channel that egress mediation does not see.

## Consequences if declined

Diagnostics stay 148 free-text `eprintln!` lines; the guest-log rate limit stays a promise in the
WIT that the implementation does not keep; the access log stays forgeable and half-scoped; and any
consumer that needs observability builds it outside the host, where it cannot see the request
pipeline, the executor seam, the worker channel or the audit lines — which is to say it builds
something weaker and duplicates the audit records rule 10 keeps authoritative. D6 and D10 are
worth landing even if every OpenTelemetry decision here is declined.

## Open questions for the upstream maintainer

1. ~~**The view's `cardinality_limit` number.**~~ **ANSWERED at C.9 (2026-09-28): kept at 500.** The
   SDK `View` ships with `attribute_keys` **and** `cardinality_limit(500)` on exactly the three named
   instruments (`restact.invoke.duration`, `restact.invoke.fuel`, `restact.verb.lifecycle`) and no
   others — `meter_provider_builder()`, `host/src/telemetry.rs` — proved by attack in
   `adr0100_c9_view.rs` (a `limit + 1`-values probe overflows at exactly the configured number,
   never the SDK's own 2000 default). Left open only if a maintainer wants to trade the "cheaper
   legibility attack" cost this buys back for a view that needs no cardinality-specific test.
2. **One crypto provider for the workspace** (D12). Should `mcp/` and this channel converge on
   `rustls-no-provider` plus an explicit `CryptoProvider::install_default()` with ring, at the time
   TLS is enabled here? This ADR records the question rather than settling it, because the answer
   binds a crate it does not own.
3. **`restact.agent.turn_id` at all, upstream.** It is accepted as an opaque, bounded, grammar-checked
   join key from a non-anonymous caller with no host meaning. A maintainer who would rather the host
   mint no span attribute from a caller-chosen header can drop it; the consumer then joins on its own
   plane only, and D4's table loses one row.
4. **Whether `telemetry::init` should also be callable *after* `run()` has started**, for an embedder
   that wants the host's subscriber but its own boot sequence. Phase 1 says "idempotent, call it
   before your first diagnostic"; a late call is currently undefined rather than refused.

## Amendments this ADR proposes to earlier records

Appended with the implementing change as dated `## Amendment (2026-09-22)` sections, each
**conditional on this ADR's acceptance** and inert while it is `proposed`:

- **[ADR-0028](0028-object-collection-listing.md)** — the access log's scope and escaping. Text in
  Appendix B.
- **[ADR-0022](0022-review-hardening-decisions.md)** — the "Still deferred" line at `:114`. Text in
  Appendix C.
- **[ADR-0087](0087-secrets-backend-and-mediated-mount.md) D8** — no amendment: this ADR keeps its
  "`world.wit` byte-unchanged" phrasing intact and is named here only so a reader does not go looking
  for a WIT delta.

## Appendix A — `docs/configuration.md` `### Observability` (lift verbatim)

A new section, placed after the existing table that ends with `RESTACT_ACCESS_LOG`
(`docs/configuration.md:170`), and a rewrite of that one row.

**A.1 — the rewritten `RESTACT_ACCESS_LOG` row:**

> | `RESTACT_ACCESS_LOG` | *(off)* | Set `1`/`true` to log access to stderr (method, path, subject, status; never object values; [ADR-0028](../spec/decisions/0028-object-collection-listing.md)). **What it covers**, precisely: the object data plane (`GET`/`PUT`/`DELETE` and accessor dispatch), the `GET /v1` collection listing, SSE subscribe (logged with the synthetic method `GET-SSE`), registration create (`POST /v1/{noun}`) and delete, and the sub-token mint (logged at `/tokens/sub`, without the `/v1` prefix the other lines carry). `path` and `subject` are escaped — every ASCII control byte (tab included), the space, and the backslash become a `\xNN` escape — so one event is exactly one line and each field is exactly one token: a value contains none of those bytes, so a parser may split the line on single ASCII spaces and read each field at its first occurrence and get the right answer. `path` is the once-decoded matched route parameter and never the raw URI, which is why the line carries no query string. Verb invocations are **not** logged unless `RESTACT_ACCESS_LOG_INVOCATIONS` is also set ([ADR-0100](../spec/decisions/0100-observability-tracing-otlp.md) D10). |
> | `RESTACT_ACCESS_LOG_INVOCATIONS` | *(off)* | With `RESTACT_ACCESS_LOG` on, extends the same `access …` line to verb invocations (one line per invocation, same grammar, `path` including the `:verb` suffix). Inert unless `RESTACT_ACCESS_LOG` is set. This is the unsampled per-route record of last resort: metric route labels fold into an overflow series past their cardinality limit, and this line does not. |

**Historical note (2026-09-22, B.6 step 0 fix round; extended 2026-09-29, C.10).** This appendix
records the wording lifted into `docs/configuration.md` at ADR acceptance; `docs/configuration.md`'s
own copy has since been corrected in place (D3's B.6 step 0 default-filter amendment above, and
C10-dec-1's "`RESTACT_LOG` does NOT gate export" amendment) and is authoritative for current
wording — this appendix is the original proposal text, not a live mirror. The `RESTACT_LOG` row's
`Default` cell below is updated to the CURRENT default only, so this ADR does not contradict itself
a few hundred lines apart; its `Effect` prose is left as originally proposed. **Two more corrections
current wording carries that this appendix's proposal text does not:** (1) A.2's prose below still
describes the pre-C.10 coupling (`RESTACT_LOG` narrowing export under `warn`) — read C10-dec-1
(D3's amendment above) for the current, decoupled behaviour. (2) A.2's `export=failed(...)` sentence
below is the ORIGINAL proposal's claim; D3(iv)'s own 2026-09-29 (M-1) amendment found it does not
hold in practice — the boot line's post-init flush has nothing queued yet, so it reads `export=ok`
even against an unreachable endpoint.

**A.2 — the new section:**

> ### Observability
>
> Diagnostics are `tracing` events and spans. By default they print to stderr exactly as before —
> one line, the message only — and nothing is exported anywhere.
>
> | Variable | Default | Effect |
> |---|---|---|
> | `RESTACT_LOG` | `warn,restact_host=info,restact.=info` | `EnvFilter` directive (`info`, `debug`, `restact_host::egress=debug`, …). It cannot reach the guest-log target, which is excluded from OTLP export structurally. |
> | `RESTACT_LOG_FORMAT` | *(unset)* | `json` switches stderr to one JSON object per line with `ts`, `level`, `target`, `trace_id`, `span_id` and the event's fields. **This is the only format in which a trace id appears on stderr** — including for isolation-worker children, which have no correlation handle in the default format. |
> | `RESTACT_GUEST_LOG_CEILING_PER_SEC` | `200` | Process-wide ceiling on verb `host.log` lines reaching stderr. |
> | `RESTACT_GUEST_LOG_RATE_PER_SEC` | `20` | Per-tenant sustained rate inside that ceiling, keyed on the invoking (root) principal — never on an elevated verb's switched owner. |
> | `RESTACT_GUEST_LOG_BURST` | `50` | Per-tenant burst. |
> | `RESTACT_GUEST_LOG_MAX_BYTES` | `4096` | Per-line cap, measured on the **whole escaped line** (the `[guest <route> log <level>] ` prefix included, not just the message). An over-cap line is dropped whole, never truncated. |
>
> A dropped line is announced on stderr at most once per window **per (tenant, route, reason)** —
> up to four lines per (tenant, route) — as `telemetry: guest log dropped route=… n=…
> reason=rate|size window=…s`, where `route` is the host-minted deployed route pattern, itself
> escaped like `path`/`subject` above — the dropped line itself never reaches stderr, so this
> marker is where the attribution lives. No subject, no principal id, no guest bytes.
>
> **Export is off unless you configure an endpoint.** With `OTEL_EXPORTER_OTLP_ENDPOINT` unset, no
> exporter is built and no socket is opened. Set it (and build the host with `--features otel`) and
> the standard `OTEL_*` variables do the rest: `OTEL_SDK_DISABLED`, `OTEL_SERVICE_NAME`,
> `OTEL_RESOURCE_ATTRIBUTES`, `OTEL_TRACES_SAMPLER` / `OTEL_TRACES_SAMPLER_ARG` (`traceidratio`,
> default `1.0`, always applied **locally** — an inbound `sampled` flag never raises this host's
> rate). OTLP is `http/json`; an `http://` endpoint is **plaintext** (an in-network collector on
> your compose network or in-cluster, never across the internet) and an `https://` endpoint is TLS,
> verified against the system CA store (2026-09-30 amendment).
>
> `OTEL_EXPORTER_OTLP_HEADERS` and its per-signal spellings are **never read by this host** — a
> backend credential belongs on the collector, which is the only process that knows your backend.
> Isolation-worker children build no exporter, and the spawn removes every endpoint and headers
> variable before exec.
>
> The server prints exactly one posture line at boot, e.g.
> `telemetry: otlp http://otel-collector:4318 traces,metrics,logs sampler=1.0 enduser=raw export=ok`
> or `telemetry: off (no OTEL_EXPORTER_OTLP_ENDPOINT)`. `export=failed(...)` means the endpoint is
> set and the first flush did not reach it — the host boots anyway, `/healthz` and `/readyz` are
> unaffected, and no request path blocks on export. `enduser=raw` states that the authenticated
> subject rides on spans and logs as-is; if you do not want it leaving your network, delete
> `enduser.id` at the collector.
>
> Nothing a verb writes is exported. Verb `host.log` output stays on stderr, escaped and
> rate-limited; the host records what it did *to* verbs (deploy, edit, rollback, delete, invoke),
> never what a verb said.

## Appendix B — the ADR-0028 amendment (lift verbatim)

> ## Amendment (2026-09-22) — the access log is escaped, and its scope is operator-selectable
>
> [ADR-0100](0100-observability-tracing-otlp.md) D10 changes two things about the `access …` line
> this ADR defined.
>
> **Escaping, unconditionally.** `path` and `subject` pass through `escape_field` (fix round 2, R8 —
> the stricter sibling of `escape_for_audit`, needed here because this line's grammar puts a
> variable-width, caller-influenced field BEFORE fixed ones) before the line is built, so one access
> event is exactly one stderr line, and one field is exactly one token: every ASCII control byte
> (tab included), the space, and the backslash become a `\xNN` escape, so a value contains none of
> those bytes. Round 1 of this amendment closed only the newline vector — a caller who could reach
> any emitting site with a crafted object path could write a newline into an operator-facing line
> and forge a second one; a tab and every non-control byte, including a literal space, still passed
> through, so a crafted path could still write a `key=value`-looking token ahead of a real field for
> any parser that splits on spaces and reads the first occurrence of each key. Fix round 2 closes
> that too: a parser MAY split the line on single ASCII spaces and read each field at its first
> occurrence, and get the right answer. `path` continues to come from the
> **matched route parameter** and never from `req.uri()` — that was already true at every call site
> and is restated here as an invariant to preserve, not as a change. The grammar —
> `access method=… path=… subject=… status=…` — is unchanged.
>
> **The scope this line actually had.** This ADR's own summary, and `docs/configuration.md`, said
> "data-plane + `GET /v1`". The emitting sites are in fact eight: the bare-object data plane, the
> `?meta=…` facet read, the accessor-dispatch exit, the `GET /v1` listing, the SSE subscribe arm
> (with a synthetic `method=GET-SSE`), registration create and delete, and the sub-token mint (at
> `/tokens/sub`, without the `/v1` prefix the others carry). Anything auditing this line's volume — including the
> downstream count-based assertions — takes that list as its baseline.
>
> **Scope, behind a second switch.** `RESTACT_ACCESS_LOG` keeps exactly those sites. A new
> `RESTACT_ACCESS_LOG_INVOCATIONS` (default off, inert unless `RESTACT_ACCESS_LOG` is on) extends
> the same line to verb invocations, one line per invocation, with `path` including the `:verb`
> suffix and **no new field**. A second switch rather than a widening, because this line's volume is
> deployed behaviour and count-based assertions exist downstream.
>
> Nothing else about the line changes: it still never logs object values, and it remains the
> unsampled record of record — ADR-0100's metric route labels fold into an overflow series past
> their cardinality limit, and this line does not.

## Appendix C — the ADR-0022 cross-reference (lift verbatim)

> ## Amendment (2026-09-22) — the structured-logging deferral is closed
>
> The "Still deferred" list above names *"structured logging/metrics + `/readyz`"*. `/readyz`
> shipped. Structured logging, metrics and traces are decided by
> [ADR-0100](0100-observability-tracing-otlp.md): `tracing` as the unconditional instrumentation
> API, OpenTelemetry export behind an `otel` Cargo feature that is off by default, and — in the same
> program and landing first — the two hardening items this review's successor found on the
> diagnostic channel itself: `host.log` escaping with the per-tenant limiter the WIT already
> promises, and the access log escaped before its scope is widened. Read that ADR's binding
> principle before treating any telemetry record as evidence: telemetry is never the system of
> record.

## Amendment (2026-09-29) — histogram units and buckets; a non-http OTLP endpoint is refused

Two defects found after the C.9/C.10 close, both fixed in one follow-up change.

1. **Every histogram now has a unit and explicit bucket boundaries.** The six histograms
   (`http.server.request.duration`, `restact.invoke.duration`, `restact.invoke.fuel`,
   `restact.worker.spawn.duration`, `restact.store.op.duration`, `restact.egress.duration`) were
   built with neither, so the OpenTelemetry SDK's default boundaries `[0,5,10,25,50,75,100,250,500,
   750,1000,2500,5000,7500,10000]` applied. Durations are recorded in seconds, so every request
   under 5 s fell into one bucket, and fuel (millions) fell into `+Inf`; any percentile computed from
   the export was wrong. The unit and boundaries now ride the same meter-provider view
   (`meter_provider_builder`, by instrument name) as D5's allowlist and cardinality limit, both of
   which are unchanged, as is every label set.

   | Instrument | Unit | Boundaries |
   |---|---|---|
   | `http.server.request.duration` | `s` | semconv advice: 0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1, 2.5, 5, 7.5, 10 |
   | `restact.invoke.duration`, `restact.worker.spawn.duration`, `restact.egress.duration` | `s` | 0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10, 30, 60 (semconv shape extended to 1 ms and to 60 s: buckets are upper-inclusive and a call cut off at the 30 s default wall ceiling records slightly more than 30 s, so 60 s keeps it in (30,60] rather than `+Inf`) |
   | `restact.store.op.duration` | `s` | 0.0001 to 60 (a local write is tens of microseconds; a Postgres round trip reaches the 30 s default `RESTACT_PG_STATEMENT_TIMEOUT_MS`; the 10 s figure is the pool-acquire timeout, not a statement bound) |
   | `restact.invoke.fuel` | `{fuel}` | 1e3 to 1e11 in decades, plus 3x steps across 1e5-1e8 (the default fuel ceiling is 100 G) |

   Every non-semconv set is justified in a comment beside `histogram_spec` in
   `host/src/telemetry/facade.rs`.
2. **A non-`http` OTLP endpoint is a fatal boot error.** The exporter is compiled with no TLS, yet an
   `https://` endpoint was accepted, the boot line said `export=ok`, and every send then failed,
   visible only as `opentelemetry_sdk` ERROR lines: silent data loss. `OTEL_EXPORTER_OTLP_ENDPOINT`
   and each per-signal `…_{TRACES,METRICS,LOGS}_ENDPOINT` whose scheme is not `http://` now refuses
   to boot, in the same place and style as the headers, userinfo and query refusals: one `fatal:`
   line naming the variable and the fix, never the endpoint value. With no endpoint set nothing
   changes. Phase 1's "no TLS backend" position (D12) is otherwise untouched. *(Superseded by the
   2026-09-30 amendment below: `https://` is now accepted and verified; only other schemes stay refused.)* The scheme is judged
   on the trimmed value, as the SDK receives it. **BREAKING (operator-visible):** a host configured
   with an `https://` endpoint used to boot (with dead telemetry) and now refuses to boot; point it at
   an `http://` collector.
3. **CLOSED: OTLP LOG exports now carry the resource (`service.name`).** `GraftLogProcessor` did not
   forward `LogProcessor::set_resource`, so every log export had `resource.attributes: []` and a
   backend filed host logs under `unknown_service` (traces and metrics were correct; the metrics
   provider takes its resource through the builder and has no wrapper, so it never had the gap).
   The resource is now applied to the batch processor in `GraftLogProcessor::new`, before the
   processor is wrapped in the `Arc` it shares with the graft sink closure (`set_resource` needs
   `&mut self`, unreachable afterwards), so the direct and the graft-buffered paths export with one
   resource. Pinned by `host/tests/adr0100_followup_log_resource.rs` (one test per path).

## Amendment (2026-09-30) — optional TLS for the OTLP exporter (`https://` endpoints)

**Requested by Chris, 2026-09-30:** "If it is an easy change, I'd like to add the ability to have it
be encrypted as an option. We can keep it unencrypted for our needs deploying it locally." It was
an easy change, and it reverses only the refusal added by the 2026-09-29 amendment's item 2.

1. **The scheme is the option; there is no new flag.** `OTEL_EXPORTER_OTLP_ENDPOINT` and each
   per-signal `…_{TRACES,METRICS,LOGS}_ENDPOINT` accept `http://` (plaintext, exactly as before)
   and `https://` (TLS). Any other scheme is still a fatal boot error naming the variable, and the
   userinfo, query/fragment and `…HEADERS` refusals are unchanged. **BREAKING in reverse:** the
   2026-09-29 "an `https://` endpoint refuses to boot" behaviour is gone; that endpoint now boots
   and exports.
2. **Mechanism.** `opentelemetry-otlp`'s `reqwest-rustls` feature forwards to reqwest 0.13's
   `rustls`, which selects the **aws-lc-rs** provider (a C build needing cmake). It is not used.
   `host/Cargo.toml` enables reqwest's **`rustls-no-provider`** (rustls, hyper-rustls, the
   `rustls-platform-verifier`) directly, and a direct `rustls` dependency on the **`ring`** provider
   the host already links through `ureq`. reqwest panics at client build when no process-wide
   provider is installed (it does so for an `http://` endpoint too), so
   `telemetry::otlp::install_tls_provider` installs `ring` before any exporter is built. This answers
   the open question the reqwest ruling's item 3 recorded (pin one provider with
   `rustls-no-provider` plus `install_default()`); it is `ring`, the one already present. The
   `otel` tree gains `reqwest`'s TLS crates only: no `aws-lc-rs`/`aws-lc-sys`, no `native-tls`,
   no `openssl`, exactly one `rustls` (0.23) version. `cargo deny check` is clean.
   `adr0100_c7a_supply_chain.rs` pin 9 is rewritten from "no TLS crate" to "no forbidden TLS
   crate, one rustls, ring present" and fails on any of those mutations.
3. **Trust roots are the system CA store**, via the platform verifier (on Linux, the
   `rustls-native-certs` store). `SSL_CERT_FILE` / `SSL_CERT_DIR` replace it, which is the
   operator's private-CA route and the test injection point. `OTEL_EXPORTER_OTLP_CERTIFICATE` is
   **not** supported: opentelemetry-otlp 0.33's http path has no CA option (only its tonic path
   does), so honouring it would mean a hand-built reqwest client; not done. A slim container base
   needs `ca-certificates` (the reqwest ruling's consequence 2 is now live).
4. **There is no skip-verify knob, anywhere.** `egress.rs`'s source scan (no `danger_accept_invalid*`
   and friends) still passes because no such call exists. Pinned by
   `host/tests/adr0100_otlp_tls.rs`: an https export to a TLS stub whose certificate is the trust
   root arrives (generic and per-signal endpoints), and the same stub under a DIFFERENT trust root
   receives a connection but zero requests, with the host still healthy.
5. **Fix round 1 (PR #161 review).**
   - **An `http://` signal never needs a CA store (B1).** reqwest builds the platform verifier at
     client build time whatever the URL scheme, and it errors when the system store is empty, so a
     plain `http://` endpoint would have refused to boot on a slim image with no `ca-certificates`.
     Each signal now gets its client by scheme: an `http://` signal gets its own blocking reqwest
     client built with `tls_certs_only(Vec::new())` (zero roots, so the verifier is never
     constructed, and any `https` redirect fails closed; still no skip-verify), built on a plain
     thread; an `https://` signal keeps the SDK-built client (platform verifier, system roots).
     Mixed per-signal endpoints therefore each get the right client. Pinned with BOTH
     `SSL_CERT_FILE` (an empty file) and `SSL_CERT_DIR=""`, because `cargo test` injects the
     system bundle otherwise.
   - **`https://` with an empty store is a distinct boot refusal (N3)**, `TelemetryError::TrustStore`,
     naming the system trust store, `ca-certificates` and `SSL_CERT_FILE`, not the URL.
     A malformed `https://` endpoint URL is a plain exporter failure
     (`TelemetryError::Exporter`), never the trust-store refusal: only an HTTP-client build
     failure on an `https://` endpoint blames the trust store.
   - **BREAKING: the client-TLS variables are refused at boot (N2):** any non-empty
     `OTEL_EXPORTER_OTLP_{,TRACES_,METRICS_,LOGS_}CERTIFICATE`, `…CLIENT_CERTIFICATE` or `…CLIENT_KEY`
     with an exporter being built is a `fatal:` naming the variable (never its value) and pointing
     at `SSL_CERT_FILE`/`SSL_CERT_DIR`, next to the `…HEADERS` refusal. They were previously ignored
     silently, so an existing deployment that set one now fails to start (remove it, or move to
   `SSL_CERT_FILE`/`SSL_CERT_DIR`).
   - `SSL_CERT_FILE`/`SSL_CERT_DIR` replace the system store; a certificate failure logs as
     `network error` (docs, N1/N8).
6. `docs/configuration.md` and the builder plugin's config cheatsheet are updated to match.

## References

- The consumer's design and the board that amended it (`cognitivegears/tabularasa`,
  `docs/futurestate/`): `observability.md` v2 (§3 design rules, §4.1–4.8 architecture, §5 the threat
  table, §6 the D1–D12 enumeration, §8 tests, §9 the phased plan, §10 rejected alternatives, §12 the
  owner's six rulings of 2026-09-22, Appendix A the configuration surface, Appendix B the collector
  pipeline); `board/board-report.md` (adopted amendments, sustained dissents — none, "Rulings by
  Chris — 2026-09-22"); `board/votes.md` §2 (the S1/S1b 3–3 record, the S2/S2b tally and the
  security expert's minority view verbatim), §3 (the corrected `opentelemetry-otlp` feature list);
  `board/debate/board-security-expert-r2.md` (E1 as quoted in D8);
  `board/research-memo-1.md` RA1–RA9 (the injected `HttpClient`, no-runtime operation and its
  measured costs, the 2000-per-instrument fold, `set_parent`/`add_link` post-creation, `http/json`
  across signals, the custom `FormatEvent`, per-field env resolution at `build()`, views and
  attribute allowlists, `force_flush` error visibility and `SIGKILL` loss); `-2.md`/`-3.md` (RB*/RC*,
  cited where used).
- [ADR-0022](0022-review-hardening-decisions.md) `:111`/`:114` — the deferral this record closes
  (amended, Appendix C); [ADR-0028](0028-object-collection-listing.md) — the access log (amended,
  Appendix B); [ADR-0015](0015-conformance-minimal-core.md) — advertise-don't-mandate, and the
  report-don't-gate posture D5 makes graphable; [ADR-0019](0019-process-isolation-backend.md) — the
  worker D9 bounds; [ADR-0030](0030-object-binding-modes.md) — the binding modes that decide whether
  a route pattern is caller-extensible (D5); [ADR-0044](0044-runs-as-owner.md) — the switched frame
  D6 must not charge; [ADR-0084](0084-identity-invoker.md) — `invoker`, the never-reassigned root
  principal D6 keys on; [ADR-0087](0087-secrets-backend-and-mediated-mount.md) D8 — the
  "`world.wit` byte-unchanged" phrasing D6 keeps, and (tranche b) the off-by-default feature comment
  D1 quotes; [ADR-0089](0089-verb-deployment-history.md) — the history objects that stay
  authoritative; [ADR-0092](0092-path-scoped-sub-tokens.md) — the sub-token principal shape D4's
  `caller.kind` reads; [ADR-0094](0094-mediated-outbound-call.md) D9 — the egress outcome taxonomy
  D4 reuses and the mediated channel D7 refuses to instrument;
  [ADR-0095](0095-typed-connectors-llm.md) — the budget ledger the binding principle keeps
  authoritative; [ADR-0050](0050-postgres-active-active-backend.md) — the `postgres` feature precedent D1 cites.
- Host sites at pin `440b8a79` (verified while drafting): `host/Cargo.toml:24-39` (the `[features]`
  block and the `openbao` comment); `deny.toml:3-8` (two scopes);
  `docs/dependency-majors-2026-09.md:43` (the reqwest 0.13 hold and its three consequences);
  `docs/configuration.md:170` (`RESTACT_ACCESS_LOG`); `wit/world.wit:46-52` (`host.log`, per-tenant
  at `:50`); `host/src/lib.rs` (`:888-889`/`:893` worker vs runtime, `:1364` `axum::serve` with no
  `ConnectInfo`, `:1379`/`:1408` `/readyz`, `:1838-1843` `expose_headers`, `:2095` +
  `:2099`/`:2102` `authenticate_request` and its mechanism branches, `:1599`/`:1634` `custom_route_handler`'s single
  resolution (the one `RouteContext::mediated_call` spends, `:1627-1633`) with its swallowed auth
  error, `:2199`/`:2616`/`:2805` the other three handlers' authorizing resolutions, `:2255`
  `access_log_enabled`, `:2264-2270` the unescaped access line and its eight callers at `:2237`,
  `:2662`, `:2698`, `:2748`, `:2783`, `host/src/registrations.rs:423`/`:527` and
  `host/src/sub_tokens.rs:328`/`:94`); `host/src/quota.rs:6`/`:8-11` (unset caps mean unlimited;
  ADR-0057 windowing);
  `host/src/auth.rs:28-48`/`:47`/`:77-79`/`:81-83` (`Principal`, `SubScope`, `is_anonymous`,
  `label`); `host/src/wasm_exec.rs` (`:582-585` the reassigned principal, `:586-592` the invoker,
  `:1019-1024` the `host.log` impl with the unescaped `eprintln!` at `:1022`, `:2044` `invoke_core`,
  `:2561`/`:2568` the executor entry and the quota key); `host/src/executors.rs:87`
  (`Executor::invoke`, the invocation-span seam); `host/src/invoke.rs:28-50`
  (`run_wasm_blocking`); `host/src/process_exec.rs:26-52` (the wire envelope), `:174-182` (the
  spawn, its four `env_remove`s at `:176-179`, inherited stderr at `:182`);
  `host/src/egress.rs:1348` (`dispatch`), `:1359-1366` (the `validate` refusal arm),
  `:1508` (`escape_for_audit`), `:1563` (`egress-audit:`), `:5710` (the return-value-level audit
  assertion); `host/src/llm.rs:233` (`requested_model`), `:775` (`llm-audit:`), `:1612-1620` (the
  test comment naming it caller-authored); `host/src/management.rs:200`/`:567`/`:622-625`/`:947`
  (the verb lifecycle sites); `host/src/secrets.rs:439-472` (the `fatal:` boot-refusal precedent);
  `host/src/site.rs:28` (`/healthz`); `host/src/discovery.rs:280-306` (tokens computed from live
  state); `spec/draft-byrd-restact-protocol-00.md:1260-1263` (the resolved-secret invariant),
  `:1467-1469` (host-asserted response-header metadata, D11's precedent).
- External, as cited by the board's research pass: `opentelemetry-otlp` 0.33 feature table and
  `src/exporter/http/mod.rs:271-276` (`no HTTP client is configured`); `opentelemetry_sdk`
  `metrics/pipeline.rs` (`DEFAULT_CARDINALITY_LIMIT = 2000`) and `metrics/internal/mod.rs`
  (`otel.metric.overflow`); `tracing-opentelemetry`'s `OpenTelemetrySpanExt`; the W3C Trace Context
  Level 2 draft and its editor's draft (`Server-Timing` `trace`); the OTel environment-variable
  context-carrier convention (`TRACEPARENT`); the stable HTTP semantic conventions.
