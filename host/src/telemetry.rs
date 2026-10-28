//! ADR-0100 — the `tracing` foundation and the OTLP exporter. It installs
//! the process's one `tracing` subscriber (an `EnvFilter` plus a
//! hand-written stderr layer) and prints the one boot line. On a build with
//! the `otel` Cargo feature (stage C, C.7a) it also builds the OTLP trace
//! and meter providers and the trace layer — only when D2's presence check
//! admits an exporter (an endpoint set, not `OTEL_SDK_DISABLED`, not a
//! `RESTACT_WORKER` child); a build without `otel` never exports.
//!
//! This is, and will remain, **the ONE module that ever knows OpenTelemetry
//! exists** (D1). No other file in this crate may spell an `OTEL_`-prefixed
//! name (T6ii's structural pin), except `process_exec.rs`'s worker-spawn
//! `env_remove` block, which is defence in depth, not the mechanism — the
//! mechanism is [`is_worker`] below, D9's single accessor.

use std::sync::Mutex;

use tracing::field::{Field, Visit};

/// ADR-0100 D4 — the attribute facade: the ONE place a `restact.`-prefixed
/// or semconv attribute key is minted. See `facade.rs`'s own header comment.
pub(crate) mod facade;

/// ADR-0100 D5 (C.9) — the metrics sink every call site records through.
/// Facade-only NAMES (`facade`'s `M_*` consts and label-key consts), MINTING
/// only here (D1's single-accessor discipline, extended from spans to
/// metrics): every function below takes a plain `&'static str` name, a
/// numeric value, and an already-built attribute list — never an
/// OpenTelemetry type or a `restact.`-prefixed literal at the call site (the
/// facade builds those and calls in here). Compiled unconditionally so a
/// call site never needs its own `#[cfg(feature = "otel")]`; the `otel`
/// build mints a real instrument (memoized behind a `OnceLock`-guarded
/// registry, one registry per instrument KIND, keyed by name) through the
/// process-global meter — `opentelemetry::global::meter` is a documented
/// no-op when no provider was ever installed (D2's "no endpoint, no
/// exporter" already covers that case, so this module never re-checks it);
/// the non-`otel` build is a set of empty no-ops with the same signatures.
pub(crate) mod metrics {
    #[cfg(feature = "otel")]
    pub(crate) use otel_impl::*;
    #[cfg(not(feature = "otel"))]
    pub(crate) use noop_impl::*;

    #[cfg(feature = "otel")]
    mod otel_impl {
        use std::collections::HashMap;
        use std::sync::{Mutex, OnceLock};

        use opentelemetry::metrics::{Counter, Histogram, Meter, ObservableGauge, UpDownCounter};
        use opentelemetry::KeyValue;

        fn meter() -> &'static Meter {
            static METER: OnceLock<Meter> = OnceLock::new();
            METER.get_or_init(|| opentelemetry::global::meter("restactd"))
        }

        fn poisoned<T>(e: std::sync::PoisonError<T>) -> T {
            e.into_inner()
        }

        fn kvs(attrs: &[(&'static str, String)]) -> Vec<KeyValue> {
            attrs.iter().map(|(k, v)| KeyValue::new(*k, v.clone())).collect()
        }

        pub(crate) fn add_counter(name: &'static str, value: u64, attrs: &[(&'static str, String)]) {
            static REG: OnceLock<Mutex<HashMap<&'static str, Counter<u64>>>> = OnceLock::new();
            let reg = REG.get_or_init(|| Mutex::new(HashMap::new()));
            let mut reg = reg.lock().unwrap_or_else(poisoned);
            reg.entry(name).or_insert_with(|| meter().u64_counter(name).build()).add(value, &kvs(attrs));
        }

        pub(crate) fn record_histogram(name: &'static str, value: f64, attrs: &[(&'static str, String)]) {
            static REG: OnceLock<Mutex<HashMap<&'static str, Histogram<f64>>>> = OnceLock::new();
            let reg = REG.get_or_init(|| Mutex::new(HashMap::new()));
            let mut reg = reg.lock().unwrap_or_else(poisoned);
            reg.entry(name).or_insert_with(|| meter().f64_histogram(name).build()).record(value, &kvs(attrs));
        }

        pub(crate) fn add_updown(name: &'static str, value: i64, attrs: &[(&'static str, String)]) {
            static REG: OnceLock<Mutex<HashMap<&'static str, UpDownCounter<i64>>>> = OnceLock::new();
            let reg = REG.get_or_init(|| Mutex::new(HashMap::new()));
            let mut reg = reg.lock().unwrap_or_else(poisoned);
            reg.entry(name).or_insert_with(|| meter().i64_up_down_counter(name).build()).add(value, &kvs(attrs));
        }

        /// Register a label-free OBSERVABLE (asynchronous) `u64` gauge whose
        /// value is `read()` at each collection. Idempotent per `name` (the
        /// instrument, and so its callback, is minted once and kept alive
        /// in a registry). The exported value is whatever `read` returns at
        /// collection time, so there is no separate record step to race
        /// against the state it mirrors.
        pub(crate) fn observe_gauge(name: &'static str, read: fn() -> u64) {
            static REG: OnceLock<Mutex<HashMap<&'static str, ObservableGauge<u64>>>> = OnceLock::new();
            let reg = REG.get_or_init(|| Mutex::new(HashMap::new()));
            let mut reg = reg.lock().unwrap_or_else(poisoned);
            reg.entry(name).or_insert_with(|| observe_gauge_on(meter(), name, read));
        }

        /// [`observe_gauge`]'s mint step against an explicit `meter` (a unit
        /// test's own provider, so it never depends on the process-global one).
        pub(crate) fn observe_gauge_on(meter: &Meter, name: &'static str, read: fn() -> u64) -> ObservableGauge<u64> {
            meter.u64_observable_gauge(name).with_callback(move |o| o.observe(read(), &[])).build()
        }
    }

    #[cfg(not(feature = "otel"))]
    mod noop_impl {
        pub(crate) fn add_counter(_name: &'static str, _value: u64, _attrs: &[(&'static str, String)]) {}
        pub(crate) fn record_histogram(_name: &'static str, _value: f64, _attrs: &[(&'static str, String)]) {}
        pub(crate) fn add_updown(_name: &'static str, _value: i64, _attrs: &[(&'static str, String)]) {}
        pub(crate) fn observe_gauge(_name: &'static str, _read: fn() -> u64) {}
    }
}

/// ADR-0100 ruling 9 (2026-09-24, security round, P-3/P-4/B-1, round-1 fix
/// B-1(a)/m-2, ROUND 2 R2-B1): the ONE place an operator-configured URL's
/// userinfo is stripped before it can reach a log line, a boot banner, or an
/// HTTP `detail`. `RESTACT_OIDC_JWKS_URL`, `RESTACT_OIDC_ISSUER` and
/// `RESTACT_SECRETS_URL` may all carry `user[:password]@` (a bearer
/// credential riding as HTTP Basic auth, or a bare token spelled as the
/// username) -- every site that ever echoed one of these verbatim now routes
/// through here.
///
/// R2-B1's decision, and ONLY this decision (the round-1 lenient hand-scan
/// fallback is DELETED -- it echoed the input, which is exactly the leak
/// this function exists to close):
/// 1. If `s` contains no `@` at all, return it UNCHANGED (`Cow::Borrowed`,
///    byte identity -- no re-serialization, no lowercasing, no dot-segment
///    resolution, even for a well-formed URL with no userinfo).
/// 2. Else parse with `url::Url` (already in the dependency tree via
///    `ureq`, at the SAME locked version, so this adds zero new crates).
///    If the parse fails outright, OR the parsed URL has an EMPTY username
///    AND no password (the `@` is unaccounted for -- e.g. `https://u/PW@host`
///    parses fine with host "u", but the whole userinfo landed in the path),
///    return the fixed literal `<unparseable url>`, NEVER any byte of `s`.
/// 3. Else splice the RAW string: cut the userinfo span out of `s` itself
///    (from just after `://` through the last `@` before the first `/`,
///    `?` or `#` that follows the authority) -- this is what keeps the
///    operator's own spelling (case, unresolved `..` segments) instead of
///    re-serializing through `url::Url` (R2-n1). Re-parse the spliced
///    result and check it equals the originally parsed URL with username
///    and password cleared; a mismatch (e.g. a raw backslash inside a
///    special-scheme authority silently shifting where the real host is)
///    also falls back to the placeholder rather than risk printing a
///    wrong-but-plausible-looking URL.
pub(crate) fn redact_url(s: &str) -> std::borrow::Cow<'_, str> {
    const PLACEHOLDER: &str = "<unparseable url>";
    if !s.contains('@') {
        return std::borrow::Cow::Borrowed(s);
    }
    let Ok(mut parsed) = url::Url::parse(s) else {
        return std::borrow::Cow::Owned(PLACEHOLDER.to_string());
    };
    if parsed.username().is_empty() && parsed.password().is_none() {
        return std::borrow::Cow::Owned(PLACEHOLDER.to_string());
    }
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    let cleared = parsed;
    match splice_userinfo(s) {
        Some(spliced) => match url::Url::parse(&spliced) {
            Ok(reparsed) if reparsed == cleared => std::borrow::Cow::Owned(spliced),
            _ => std::borrow::Cow::Owned(PLACEHOLDER.to_string()),
        },
        None => std::borrow::Cow::Owned(PLACEHOLDER.to_string()),
    }
}

/// ADR-0100 hardening ruling A3 (2026-09-25): every diagnostic line built
/// from a `RESTACT_SECRETS_URL` strips a query string or fragment in
/// ADDITION to [`redact_url`]'s userinfo strip -- a query can carry a
/// bearer token, and the OpenBao secrets surface (ADR-0087 D2/D3) has its
/// own, stricter contract than [`redact_url`]'s general-purpose JWKS
/// callers, whose pinned tests (`redact_url_strips_user_and_password` among
/// them) deliberately keep a JWKS URL's query/fragment intact -- those are
/// diagnostically useful there and are never an OpenBao concern. This is a
/// SIBLING, not an edit to `redact_url` itself, precisely so that pin never
/// moves.
///
/// A literal `?` or `#` can only begin a query or fragment once past a
/// complete authority + path (RFC 3986 forbids either occurring unescaped
/// inside an authority or a path segment), so truncating `redact_url`'s own
/// (already userinfo-scrubbed) output at the first one found is exact, not
/// a heuristic re-parse -- and the placeholder case (`redact_url` already
/// refused to disambiguate the input) passes through unchanged, since it
/// names nothing further to strip.
pub(crate) fn redact_secrets_url(url: &str) -> String {
    let redacted = redact_url(url);
    match redacted.find(['?', '#']) {
        Some(i) => redacted[..i].to_string(),
        None => redacted.into_owned(),
    }
}

/// [`redact_url`] step 3's splice: cut `s`'s userinfo span out of the RAW
/// string (preserving the operator's own spelling) rather than
/// re-serializing through `url::Url`. The span runs from just after the
/// first `://` through the LAST `@` found before the first `/`, `?` or `#`
/// that follows the authority -- the same authority-terminator set
/// `redact_url_in` uses, minus whitespace (a raw, operator-typed value has
/// no percent-encoding to protect a space with, but this function is only
/// ever reached once `url::Url` has already accepted `s`, so an unescaped
/// space cannot appear inside its authority). Returns `None` when `s` has
/// no `"://"` or the authority (as delimited above) carries no `@` --
/// [`redact_url`] treats either as the placeholder case.
fn splice_userinfo(s: &str) -> Option<String> {
    let scheme_marker = s.find("://")?;
    let authority_start = scheme_marker + 3;
    if authority_start > s.len() {
        return None;
    }
    let authority_end = s[authority_start..]
        .find(['/', '?', '#'])
        .map_or(s.len(), |i| authority_start + i);
    let authority = &s[authority_start..authority_end];
    let at = authority.rfind('@')?;
    let cut_end = authority_start + at + 1;
    let mut out = String::with_capacity(s.len());
    out.push_str(&s[..authority_start]);
    out.push_str(&s[cut_end..]);
    Some(out)
}

/// The sibling of [`redact_url`] for text that EMBEDS a URL rather than
/// being one -- `ureq`'s `Display` for a transport/status error reproduces
/// the exact request URL it was given as `url::Url`'s OWN serialization,
/// which percent-encodes the WHATWG userinfo-percent-encode set
/// (`: ; = @ [ \ ] ^ | / ?`, space, `"`, `< >`, backtick, `{ }`) -- so a
/// raw-prefix match keyed on the CONFIGURED (unencoded) userinfo misses a
/// password containing any of those bytes (review-B6-c7b-sec.md B-1).
///
/// A GENERIC scrub instead: for every `://` found in `text`, drop everything
/// from there up to the LAST `@` before the next `/`, `?`, `#`, whitespace,
/// or the end of `text` -- covering both the raw and the percent-normalized
/// spellings alike, and every embedded occurrence, not just the first.
/// `raw_url` is unused by the mechanism itself (kept for call-site
/// compatibility -- every caller already has it in hand from its own
/// request); text with no `://`, or no userinfo on any embedded URL, is
/// returned untouched (`Cow::Borrowed`).
pub(crate) fn redact_url_in<'a>(text: &'a str, _raw_url: &str) -> std::borrow::Cow<'a, str> {
    let mut cuts: Vec<(usize, usize)> = Vec::new();
    let mut cursor = 0usize;
    while cursor < text.len() {
        let Some(rel) = text[cursor..].find("://") else {
            break;
        };
        let scheme_marker = cursor + rel;
        let authority_start = scheme_marker + 3;
        if authority_start > text.len() {
            break;
        }
        let authority_end = text[authority_start..]
            .find(|c: char| c == '/' || c == '?' || c == '#' || c.is_whitespace())
            .map_or(text.len(), |i| authority_start + i);
        let authority = &text[authority_start..authority_end];
        if let Some(at) = authority.rfind('@') {
            cuts.push((authority_start, authority_start + at + 1));
        }
        cursor = if authority_end > authority_start { authority_end } else { authority_start + 1 };
    }
    if cuts.is_empty() {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut result = String::with_capacity(text.len());
    let mut last = 0usize;
    for (start, end) in cuts {
        result.push_str(&text[last..start]);
        last = end;
    }
    result.push_str(&text[last..]);
    std::borrow::Cow::Owned(result)
}

/// Sibling of [`redact_url_in`] for OpenBao's Transport-error text
/// (`secrets_openbao.rs`'s `map_ureq_err`) — ADR-0100 hardening fix round 1
/// (I-1 defence in depth, 2026-09-28,
/// `.superpowers/sdd/observability-2026-09/review-hardening.md`). Strips
/// userinfo (via [`redact_url_in`]) AND truncates any embedded URL's query
/// string or fragment, the same way [`redact_secrets_url`] extends
/// [`redact_url`] for the OpenBao domain — a query can carry a bearer
/// token, and `ureq`'s Transport-error `Display` reproduces the exact
/// dialed URL verbatim, query included.
///
/// `RESTACT_SECRETS_URL` itself can no longer carry a query or fragment
/// (`secrets.rs`'s `open_openbao_backend` refuses one at boot, I-1's
/// mechanism), so this only ever fires on a `base_url` that predates that
/// refusal or a future caller that doesn't route through it — kept as
/// defence in depth, not the mechanism.
///
/// Unlike [`redact_url_in`], this always returns an owned `String`: the
/// second pass rescans the ALREADY-stripped text (which may itself be a
/// fresh allocation), so there is no lifetime `text` and the result could
/// still borrow from — and `map_ureq_err`'s sole caller immediately
/// `format!`s the result into an `io::Error` anyway, so zero-copy buys
/// nothing here.
///
/// Its only non-test caller (`secrets_openbao.rs`'s `map_ureq_err` Transport
/// arm) is itself `#[cfg(feature = "openbao")]`-gated, so a default-features
/// build sees this as dead code from the plain (non-`cfg(test)`) lib target
/// even though the unit tests just above exercise it directly — same
/// `cfg_attr` shape as [`export_filter`]'s (hardening fix round 1, I-1).
#[cfg_attr(not(any(test, feature = "openbao")), allow(dead_code))]
pub(crate) fn redact_secrets_url_in(text: &str, raw_url: &str) -> String {
    let stripped = redact_url_in(text, raw_url);
    let s: &str = stripped.as_ref();
    let mut cuts: Vec<(usize, usize)> = Vec::new();
    let mut cursor = 0usize;
    while cursor < s.len() {
        let Some(rel) = s[cursor..].find("://") else {
            break;
        };
        let scheme_marker = cursor + rel;
        let authority_start = scheme_marker + 3;
        if authority_start > s.len() {
            break;
        }
        // The embedded URL's "word" ends at the next whitespace (or the end
        // of `text`) — `ureq`'s Transport `Display` embeds the dialed URL
        // as one unbroken token inside a longer sentence, never followed by
        // `/`, so unlike `redact_url_in`'s authority-only scan, this must
        // also cover the path to find a query/fragment appended after it.
        let word_end =
            s[authority_start..].find(char::is_whitespace).map_or(s.len(), |i| authority_start + i);
        if let Some(qi) = s[authority_start..word_end].find(['?', '#']) {
            cuts.push((authority_start + qi, word_end));
        }
        cursor = if word_end > authority_start { word_end } else { authority_start + 1 };
    }
    if cuts.is_empty() {
        return s.to_string();
    }
    let mut result = String::with_capacity(s.len());
    let mut last = 0usize;
    for (start, end) in cuts {
        result.push_str(&s[last..start]);
        last = end;
    }
    result.push_str(&s[last..]);
    result
}

use tracing::{Event, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;
#[cfg(not(feature = "otel"))]
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;
// ADR-0100 C.10 (C10-dec-1): `Layer::with_filter` is what attaches the
// stderr `EnvFilter` to the stderr layer ONLY (`install_subscriber`'s otel
// branch), instead of the whole registry — see that function's own comment.
#[cfg(feature = "otel")]
use tracing_subscriber::Layer;

/// Stderr output format (`RESTACT_LOG_FORMAT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    /// The default: exactly the event's `message` field, plus `\n`. Nothing
    /// else — no span-context prefix, no target, no level, no other fields,
    /// even inside an entered span carrying its own fields (D3, RA6).
    Text,
    /// `RESTACT_LOG_FORMAT=json`: one JSON object per line carrying `ts`,
    /// `level`, `target`, `trace_id`, `span_id` (`trace_id` is the current
    /// span's exported OTel trace id on an exporting `otel` host, else
    /// empty; `span_id` is the current `tracing` span's id, else empty) and
    /// the event's own fields, `message` included.
    Json,
}

/// Built from the process environment by [`TelemetryConfig::from_env`].
/// Every field here is read from the environment in exactly one place
/// *inside this module* — this struct — never re-read elsewhere in
/// `telemetry.rs` (D1's structural pin). `is_worker` is the one field whose
/// underlying `RESTACT_WORKER` variable IS re-read outside this module, at
/// the four pre-existing call sites D1's pin names as unchanged
/// (`lib.rs` ×2, `wasm_exec.rs` ×1, `egress.rs` ×1) — those predate this
/// struct and are untouched by it.
#[derive(Debug, Clone)]
pub struct TelemetryConfig {
    /// `RESTACT_LOG`, default [`DEFAULT_LOG_FILTER`] — an `EnvFilter`
    /// directive string. An explicit `RESTACT_LOG` is taken verbatim; only
    /// the *unset* case falls back to the crate-scoped default (D3
    /// amendment, B.6 step 0).
    pub log_filter: String,
    /// `RESTACT_LOG_FORMAT`, default [`LogFormat::Text`].
    pub format: LogFormat,
    /// Set when `OTEL_EXPORTER_OTLP_ENDPOINT` OR any per-signal
    /// `OTEL_EXPORTER_OTLP_{TRACES,METRICS,LOGS}_ENDPOINT` is a non-empty
    /// value. With the `otel` feature it is one of D2's three admission
    /// conditions; without it, only the boot line's "an endpoint is
    /// configured" cell selector.
    pub endpoint: Option<String>,
    /// `OTEL_SDK_DISABLED=true` — wins over `endpoint` unconditionally (D2).
    pub sdk_disabled: bool,
    /// Whether this process is a `RESTACT_WORKER` re-exec'd child (D9): the
    /// worker gets a subscriber (so its own diagnostics, if any, are
    /// formatted consistently) but prints no boot line and builds no
    /// exporter, ever, through the single accessor below.
    pub is_worker: bool,
}

/// The single accessor for the `RESTACT_WORKER` env var inside this module
/// (D1's structural pin (i) — this file names that variable exactly once).
/// The four pre-existing reads elsewhere (`lib.rs` ×2, `wasm_exec.rs` ×1,
/// `egress.rs` ×1) are untouched by this increment.
pub(crate) fn is_worker() -> bool {
    std::env::var_os("RESTACT_WORKER").is_some()
}

/// ADR-0100 C.8 (D9) — entered once, at the start of the `RESTACT_WORKER`
/// child's request handling (`lib.rs::run_worker`), so every span the
/// worker's own execution creates gets a real (locally-assigned) trace id
/// for stderr correlation — even though the worker builds no exporter and
/// joins no trace (D9: "inert as a trace hop in phase 1"). If the parent set
/// a well-formed `TRACEPARENT` on this child's `Command`, this span's
/// context is seeded from it BEFORE the span is ever entered (the one point
/// F1 confirms `set_parent` still works) — so every descendant span/log line
/// carries that SAME trace id, matching pin 9's "the child's stderr JSON
/// trace_id is the id its parent's spans are exported under". A malformed or
/// absent `TRACEPARENT` is ignored: a fresh, ordinary local trace id (pin
/// 9b).
///
/// Held for the lifetime of the worker's request handling; dropping it exits
/// the span.
pub struct WorkerRootGuard {
    #[cfg(feature = "otel")]
    _entered: Option<tracing::span::EnteredSpan>,
    #[cfg(not(feature = "otel"))]
    _noop: (),
}

pub fn enter_worker_root() -> WorkerRootGuard {
    #[cfg(feature = "otel")]
    {
        WorkerRootGuard { _entered: otlp::graft::enter_worker_root() }
    }
    #[cfg(not(feature = "otel"))]
    {
        WorkerRootGuard { _noop: () }
    }
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// ADR-0100 D3 (2026-09-22 amendment, B.6 step 0; corrected in the same
/// step's fix round): the DEFAULT `RESTACT_LOG` directive, used ONLY when
/// `RESTACT_LOG` is unset — an explicit value is always taken verbatim
/// ([`TelemetryConfig::from_env`] below).
///
/// Since B.4 installed the process's one `tracing` subscriber, a bare
/// `"info"` default admitted EVERY target at INFO, including third-party
/// crates' own instrumentation — e.g. `rmcp` (3.1.4, `service.rs:1342`)
/// unconditionally logs `tracing::info!(?peer_info, "Service initialized as
/// server")` on target `rmcp::service` whenever a Streamable HTTP session is
/// created. Before B.4, with no subscriber installed at all, that line went
/// nowhere — so the bare `"info"` default was itself a D3 byte-identical
/// regression the moment the subscriber existed. This default instead admits
/// this crate's own targets at `info` and every other target at `warn` —
/// **but stays byte-identical only for third-party INFO/DEBUG/TRACE events.
/// Third-party `tracing` WARN and ERROR events are STILL VISIBLE on the
/// default**, deliberately (`warn`, not `off`, so an operator keeps seeing a
/// dependency's own warnings) — see the ADR-0100 D3 amendment for the
/// residual this leaves. `log`-crate records never reach this subscriber at
/// all: `tracing-subscriber` is built without `tracing-log` (the log-bridge
/// credential-leak fix recorded in ADR-0100), so no `LogTracer` is installed.
///
/// `EnvFilter`'s directive matching is a plain `str::starts_with` on the
/// event's `target` — no separator boundary check
/// (`tracing_subscriber::filter::directive::StaticDirective::cares_about`,
/// `Directive::cares_about_target`, both just `to_check.starts_with(target)`)
/// — so this default mirrors [`export_filter`]'s own two admission shapes
/// rather than a single bare `restact` prefix (which would ALSO admit any
/// future `restact`-*named* third-party dependency, e.g. a hypothetical
/// `restactor`/`restact_x` crate, with no boundary check at all):
/// `restactd=info` admits every `::`-separated module-path target this
/// crate mints (`"restactd::…".starts_with("restactd")`), which is
/// every facade span including the router-wide `http.server` span (its
/// target is `restactd::telemetry::facade` — the span's NAME is
/// `http.server`, not its target; no facade `info_span!` overrides
/// `target:`, so a separate `http.server=info` entry admitted nothing that
/// `restactd=info` did not already cover, and is dropped here);
/// `restact.=info` (the trailing dot is significant — it IS the target,
/// parsed as a plain `str::starts_with` match against the literal target
/// `restact.`, exactly what `facade::EXPORT_TARGET_PREFIX` holds) admits
/// this crate's `.`-separated custom
/// targets (`restact.access`, `restact.sse`, `restact.worker`, …) while
/// correctly rejecting a bare `restact`-prefixed-but-no-dot target that is
/// NOT one of this crate's own module paths (e.g. `restact_other::x`).
/// `adr0100_d3_default_filter_hides_third_party_info_events` /
/// `adr0100_d3_explicit_restact_log_info_still_admits_third_party_events` /
/// `adr0100_d3_default_filter_still_admits_restact_access`
/// (`host/tests/adr0100_telemetry_boot.rs`) and
/// `default_filter_restact_dot_prefix_admits_custom_targets_rejects_non_dot_restact_prefix`
/// (this module's `tests`, below) pin this process-level and unit-level.
pub const DEFAULT_LOG_FILTER: &str = "warn,restactd=info,restact.=info";

impl TelemetryConfig {
    /// Read every ADR-0100 telemetry knob from the process environment.
    pub fn from_env() -> Self {
        let log_filter =
            env_nonempty("RESTACT_LOG").unwrap_or_else(|| DEFAULT_LOG_FILTER.to_string());
        // M8: trimmed like `RESTACT_LOG` and the endpoint vars (`env_nonempty`)
        // — `"json "` (a trailing-space typo) must still select JSON, not
        // silently fall back to text with no diagnostic.
        let format = match env_nonempty("RESTACT_LOG_FORMAT") {
            Some(v) if v.trim().eq_ignore_ascii_case("json") => LogFormat::Json,
            _ => LogFormat::Text,
        };
        let endpoint = env_nonempty("OTEL_EXPORTER_OTLP_ENDPOINT")
            .or_else(|| env_nonempty("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"))
            .or_else(|| env_nonempty("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT"))
            .or_else(|| env_nonempty("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT"));
        let sdk_disabled = std::env::var("OTEL_SDK_DISABLED")
            .ok()
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        Self {
            log_filter,
            format,
            endpoint,
            sdk_disabled,
            is_worker: is_worker(),
        }
    }
}

/// Returned by [`init`]. Owns the OTLP trace, meter and (since C.7b) logger
/// providers when (and only when) the call that returned it built them — the
/// FIRST successful call in a process with an exporter admitted by D2; every
/// other guard (an idempotent second call, a worker, a build without the
/// `otel` feature, no endpoint) owns nothing and its `Drop` is a no-op.
///
/// **Hold it until the process is done serving** — dropping it ends export.
/// Dropping it flushes and shuts the providers down, capped at 2 s
/// (ADR-0100 D12). WHERE it is dropped is not load-bearing: the
/// shutdown runs on its own plain threads and the dropping thread only
/// waits on a 2 s `recv_timeout`, and every export already runs on the
/// SDK's own threads (no tokio feature of the otlp/sdk crates is compiled
/// in), so nothing it does needs the host's runtime — dropping it inside
/// `rt.block_on(..)` would be equivalent (plan F6's deadlock is unreachable
/// by construction; review-C7a §1). [`crate::run`] drops its guard after
/// `block_on` returns anyway, and after `run_worker` returns on the worker
/// branch — so a worker that ever built an exporter would flush it, which
/// is what lets D2's worker pin catch a regression. An embedder that calls
/// [`init`] before [`crate::run`] owns the providing guard itself and must
/// keep it alive past `run` returning.
#[derive(Debug)]
#[must_use = "dropping the TelemetryGuard shuts OTLP export down; hold it until the process is done"]
pub struct TelemetryGuard {
    // Read only by `Drop`'s `otel` branch; a build without `otel` carries an
    // empty `Installed` and never reads it.
    #[cfg_attr(not(feature = "otel"), allow(dead_code))]
    installed: Installed,
}

/// What a successful install produced — the payload of the guard, plus (with
/// `otel`) the boot line the exporter cell prints. `From<()>` is the
/// "nothing built" value, so [`init_with`]'s fake installs in the unit tests
/// stay `Ok(())`.
#[derive(Debug, Default)]
struct Installed {
    #[cfg(feature = "otel")]
    otlp: Option<otlp::Exporting>,
}

impl From<()> for Installed {
    fn from((): ()) -> Self {
        Self::default()
    }
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        #[cfg(feature = "otel")]
        if let Some(exporting) = self.installed.otlp.take() {
            exporting.shutdown_bounded();
        }
    }
}

/// Why [`init`] refused to install the subscriber. Both variants are
/// boot-fatal to the caller (the `secrets.rs` precedent: print a `fatal:`
/// line to stderr and refuse to start rather than run un-instrumented and
/// un-warned).
#[derive(Debug)]
pub enum TelemetryError {
    /// `RESTACT_LOG` is not a valid `EnvFilter` directive string.
    Filter(String),
    /// `tracing_subscriber`'s global default subscriber could not be
    /// installed (defence in depth — [`init`]'s own idempotence guard
    /// should always prevent this from firing on a second call).
    SubscriberInit(String),
    /// ADR-0100 C.7a (plan F3, ruling §6-2): an `OTEL_EXPORTER_OTLP_*HEADERS`
    /// variable is set while an exporter would be built. otlp 0.33 merges
    /// those variables into every export request with no programmatic way
    /// to stop it, so "never read by this host" holds only by refusing to
    /// boot. Carries the variable's NAME — never its value.
    HeadersSet(&'static str),
    /// ADR-0100 C.7a: an endpoint variable carries URL userinfo
    /// (`user[:password]@`). Carries the variable's NAME — never its value.
    EndpointUserinfo(&'static str),
    /// ADR-0100 C.7a (review M-2): an endpoint variable carries a query
    /// string or fragment. Carries the variable's NAME — never its value.
    EndpointQuery(&'static str),
    /// ADR-0100 follow-up (2026-09-29, amended 2026-09-30): an endpoint
    /// variable's scheme is neither `http` nor `https`. (`https://` used to
    /// be refused too, while the exporter had no TLS; D12's 2026-09-30
    /// amendment made it an accepted option.) Carries the variable's NAME —
    /// never its value.
    EndpointScheme(&'static str),
    /// ADR-0100 C.7a: the OTLP exporter for `signal` could not be built from
    /// the endpoint in `var`. The SDK's own error text is deliberately NOT
    /// carried: it quotes the endpoint value back.
    Exporter {
        signal: &'static str,
        var: &'static str,
    },
    /// The exporter for an `https://` endpoint could not be built: in
    /// practice the platform verifier found no CA certificates (a slim image
    /// without `ca-certificates`, or an empty/unreadable `SSL_CERT_FILE`).
    /// Carries no endpoint value.
    TrustStore {
        signal: &'static str,
        var: &'static str,
    },
    /// One of the OTLP client-TLS variables is set. The exporter never reads
    /// them (its trust roots are the system store, `SSL_CERT_FILE`/
    /// `SSL_CERT_DIR`), so honouring them silently would export nothing.
    /// Carries the variable's NAME -- never its value.
    CertificateVarSet(&'static str),
    /// ADR-0100 C.8 ruling 1: `OTEL_TRACES_SAMPLER` is set to a value other
    /// than `always_on`, `always_off`, `traceidratio`, or is unset (which
    /// means unset is fine — this variant only fires for an explicit,
    /// unaccepted value).
    Sampler,
    /// ADR-0100 C.8 ruling 2: `OTEL_TRACES_SAMPLER_ARG` does not parse as a
    /// finite float in `[0, 1]`.
    SamplerArg,
}

impl std::fmt::Display for TelemetryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TelemetryError::Filter(e) => write!(f, "invalid RESTACT_LOG filter: {e}"),
            TelemetryError::SubscriberInit(e) => {
                write!(f, "could not install the tracing subscriber: {e}")
            }
            TelemetryError::HeadersSet(var) => write!(
                f,
                "{var} is set while an OTLP exporter would be built; this host never sends \
                 OTLP headers (a backend credential belongs on the collector) — unset {var}, \
                 or unset the OTLP endpoint"
            ),
            TelemetryError::EndpointUserinfo(var) => write!(
                f,
                "{var} carries URL userinfo (user[:password]@); credentials never ride in the \
                 OTLP endpoint — put them on the collector"
            ),
            TelemetryError::EndpointQuery(var) => write!(
                f,
                "{var} carries a query string or fragment (`?`/`#`); an OTLP endpoint is a plain \
                 URL — credentials belong on the collector"
            ),
            TelemetryError::EndpointScheme(var) => write!(
                f,
                "{var} must be an http:// or https:// URL (https:// verifies the collector's \
                 certificate against the system CA store; http:// is plaintext, for a collector \
                 on a trusted network)"
            ),
            TelemetryError::Exporter { signal, var } => write!(
                f,
                "could not build the OTLP {signal} exporter from {var} (is it an http:// or https:// URL?)"
            ),
            TelemetryError::TrustStore { signal, var } => write!(
                f,
                "could not build the OTLP {signal} exporter from {var}: an https:// endpoint \
                 verifies the collector's certificate against the system trust store, and none \
                 could be loaded (empty or unreadable). Install the ca-certificates package, or \
                 point SSL_CERT_FILE at a PEM bundle that holds the collector's CA (it REPLACES \
                 the system store)"
            ),
            TelemetryError::CertificateVarSet(var) => write!(
                f,
                "{var} is set while an OTLP exporter would be built, but it is not \
                 supported by this host: an https:// endpoint is verified against the system trust store \
                 only (no client certificates). Unset {var}; to trust a private CA use \
                 SSL_CERT_FILE / SSL_CERT_DIR"
            ),
            TelemetryError::Sampler => write!(
                f,
                "OTEL_TRACES_SAMPLER must be always_on, always_off, traceidratio, or unset \
                 (parentbased_*/jaeger_remote/xray and any other value are refused — this host \
                 decides sampling locally, ADR-0100 D8)"
            ),
            TelemetryError::SamplerArg => write!(
                f,
                "OTEL_TRACES_SAMPLER_ARG must be a finite number between 0 and 1 (or unset)"
            ),
        }
    }
}

impl std::error::Error for TelemetryError {}

/// `false` until an install has actually SUCCEEDED (R-B4-2 / review I3).
/// Held as a `Mutex`, not a `OnceLock<()>`, so the WHOLE install — filter
/// parse through `try_init()` — runs under the lock: two concurrent first
/// callers serialize on it, the loser blocks until the winner has either
/// installed (and set the flag) or failed (leaving it unset, so the loser
/// gets its own real attempt), and neither can observe `Ok` before an
/// install has actually happened.
static INIT_CLAIMED: Mutex<bool> = Mutex::new(false);

/// Install the process's one `tracing` subscriber — public because an
/// embedder prints its own boot diagnostics *before* calling
/// [`crate::run`], so a subscriber installed only inside `run` would miss
/// them (D1). [`crate::run`] also calls this itself, first thing, so an
/// embedder that never calls `init` still gets the subscriber and the boot
/// line, and an embedder that already called it gets this idempotent
/// no-op.
///
/// **Idempotent**: only the first call in a process installs anything; every
/// later call — including the re-exec'd `RESTACT_WORKER` child's own call,
/// which runs the same `main` — returns `Ok` with a guard that owns
/// nothing. One subscriber, ever, per process.
///
/// **Claims only on success** (R-B4-2 / review I3): a failed call — e.g. an
/// invalid `RESTACT_LOG` filter — never marks the latch, so the NEXT call
/// (typically `run()`'s own) gets a real install attempt instead of a
/// silent `Ok` with nothing installed. Two threads racing the first call
/// are fully serialized (see [`INIT_CLAIMED`]), so the loser can never
/// return `Ok` before the winner's install has completed.
///
/// No `unwrap`/`expect`: a failure is returned, never panicked, matching
/// `secrets.rs`'s precedent for a boot-fatal misconfiguration.
pub fn init(config: TelemetryConfig) -> Result<TelemetryGuard, TelemetryError> {
    init_with(&INIT_CLAIMED, config, install_subscriber)
}

/// ADR-0100 C.8 (D7/D9, ruling §6-7): the graft-aware W3C `traceparent` an
/// embedder may put on its OWN trusted hop (D.11) — in a server, the current
/// request's context AFTER the R2 graft decision (the inbound trace id for an
/// adopted parent, else the local one); in a `RESTACT_WORKER` child, the
/// strictly-parsed `TRACEPARENT` it inherited. `None` when there is no
/// context.
pub fn outbound_traceparent() -> Option<String> {
    #[cfg(feature = "otel")]
    {
        otlp::graft::outbound_traceparent()
    }
    #[cfg(not(feature = "otel"))]
    {
        None
    }
}

/// ADR-0100 D7/D8 — a strictly-parsed W3C `traceparent` header value: exactly
/// `00-<32 lowercase hex>-<16 lowercase hex>-<2 hex>`, neither id all-zero,
/// no trailing data. Feature-independent (plain string grammar, no
/// OpenTelemetry type touched) so every call site in `lib.rs` can validate a
/// header without itself naming an OTel type (D1).
#[cfg_attr(not(feature = "otel"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InboundTraceparent {
    /// 32 lowercase hex chars.
    pub(crate) trace_id: String,
    /// 16 lowercase hex chars.
    pub(crate) span_id: String,
    /// The raw two-hex-digit flags byte (bit 0 is W3C `sampled`).
    pub(crate) flags: u8,
}

#[cfg_attr(not(feature = "otel"), allow(dead_code))]
fn is_lower_hex(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg_attr(not(feature = "otel"), allow(dead_code))]
fn not_all_zero(s: &str) -> bool {
    s.bytes().any(|b| b != b'0')
}

/// D8 (vi) / D7: strict parse — version `00` only, lowercase hex only,
/// neither id all-zero, exactly four `-`-separated fields of the fixed
/// lengths, no trailing bytes. `tracestate`/`baggage` are never read by any
/// caller of this parser (D7) — that is enforced by this crate simply never
/// calling anything else on those header values, not by this function.
#[cfg_attr(not(feature = "otel"), allow(dead_code))]
pub(crate) fn parse_traceparent(value: &str) -> Option<InboundTraceparent> {
    let parts: Vec<&str> = value.split('-').collect();
    if parts.len() != 4 {
        return None;
    }
    let [version, trace_id, span_id, flags] = [parts[0], parts[1], parts[2], parts[3]];
    if version != "00" || trace_id.len() != 32 || span_id.len() != 16 || flags.len() != 2 {
        return None;
    }
    if !is_lower_hex(trace_id) || !is_lower_hex(span_id) || !is_lower_hex(flags) {
        return None;
    }
    if !not_all_zero(trace_id) || !not_all_zero(span_id) {
        return None;
    }
    let flags = u8::from_str_radix(flags, 16).ok()?;
    Some(InboundTraceparent {
        trace_id: trace_id.to_string(),
        span_id: span_id.to_string(),
        flags,
    })
}

/// ADR-0100 C.8 — D8's per-site decision, called ONLY from the four deciding
/// `authenticate_request` call sites (ruling 3: every other authenticating
/// call site in this crate never calls this at all, so its requests are
/// never grafted or linked). `header` is the raw, unparsed `traceparent`
/// header value (or absent); `authenticated` is
/// `!principal.is_anonymous()`. A malformed header is silently ignored
/// (D8 (vi)) — this function does nothing for it, exactly as for an absent
/// header.
/// ADR-0100 C.8 pin 10 — `invoke.rs::start_async`'s kickoff/continuation
/// split: the returned span is a NEW ROOT (never a child of the kickoff)
/// that already carries a LOCAL→LOCAL link to the kickoff's current context
/// (added before the span is ever entered, so pin 10c's local-link sampler
/// rule can see it). Must be called while the kickoff's `http.server` (or a
/// descendant) is still the current span.
pub(crate) fn new_async_root_linked_to_kickoff() -> tracing::Span {
    #[cfg(feature = "otel")]
    {
        otlp::graft::new_async_root_linked_to_kickoff()
    }
    #[cfg(not(feature = "otel"))]
    {
        facade::async_continuation_span()
    }
}

pub(crate) fn decide_graft(header: Option<&str>, authenticated: bool) {
    #[cfg(feature = "otel")]
    {
        let Some(tp) = header.and_then(parse_traceparent) else {
            return;
        };
        otlp::graft::decide(tp, authenticated);
    }
    #[cfg(not(feature = "otel"))]
    {
        let _ = (header, authenticated);
    }
}

/// The stderr sink every subscriber in this crate writes through: the server's, and the one
/// `restactd reown` installs (ADR-0131 D6). Never stdout (ADR-0100 rule 6).
pub(crate) fn stderr_layer<S>(json: bool) -> impl tracing_subscriber::Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    tracing_subscriber::fmt::layer()
        .event_format(StderrFormat { json })
        .with_writer(std::io::stderr)
}

/// The real subscriber install: `EnvFilter` parse, then the stderr layer,
/// then `try_init()`. Split out of [`init`] so [`init_with`]'s claim-ordering
/// and race-serialization logic can be unit-tested against a fake `install`
/// closure and a LOCAL `Mutex`, never the real process-global subscriber
/// (which can only ever be installed once per test binary).
fn install_subscriber(config: &TelemetryConfig) -> Result<Installed, TelemetryError> {
    // D2/D9: the single decision point for whether an exporter is built. It
    // lives INSIDE the once-guarded install (review B4-r2 N1), so the
    // exporter is built at most once per process and never on the idempotent
    // second `init` call whose guard owns nothing. All three conditions are
    // checked here, BEFORE any SDK builder's `.build()` runs (D2/RA7: the
    // crate's env resolvers run during `.build()`, so "no endpoint, no SDK"
    // is this check's property, never the SDK's).
    let otel_export_admitted =
        config.endpoint.is_some() && !config.sdk_disabled && !config.is_worker;

    let filter = EnvFilter::try_new(&config.log_filter)
        .map_err(|e| TelemetryError::Filter(e.to_string()))?;
    let layer = stderr_layer(config.format == LogFormat::Json);

    #[cfg(not(feature = "otel"))]
    {
        let _ = otel_export_admitted;
        tracing_subscriber::registry()
            .with(filter)
            .with(layer)
            .try_init()
            .map_err(|e| TelemetryError::SubscriberInit(e.to_string()))?;
        Ok(Installed::default())
    }

    #[cfg(feature = "otel")]
    {
        // The boot refusals and the providers, BEFORE the subscriber: a
        // refused boot installs nothing and builds nothing.
        let exporting = if otel_export_admitted {
            Some(otlp::Exporting::build(config)?)
        } else {
            None
        };
        // ADR-0100 C.8 (D9): a `RESTACT_WORKER` child builds no exporter, but
        // still gets a REAL (unexported) tracer purely so its spans are
        // assigned real trace/span ids — stderr JSON correlation (D9) has
        // nothing to read otherwise. `graft::worker_tracer` attaches no
        // processor at all (nothing to export to, nothing retained).
        let worker_tracer = (config.is_worker && exporting.is_none()).then(otlp::graft::worker_tracer);
        let trace_layer = exporting
            .as_ref()
            .and_then(otlp::Exporting::tracer)
            .or(worker_tracer)
            .map(otlp::trace_layer);
        // ADR-0100 ruling 9 (C.7b): the hand-written log appender, gated by
        // the SAME `export_filter()` D6 gives the trace layer above (applied
        // inside `otlp::log_layer` itself, alongside D6's guest exclusion).
        let log_layer = exporting.as_ref().and_then(otlp::Exporting::logger).map(otlp::log_layer);
        // ADR-0100 C.10 (C10-dec-1): `filter` (RESTACT_LOG) is attached to
        // the STDERR layer ONLY, via `.with_filter()`, never as a bare
        // `.with(filter)` on the whole registry. `tracing_subscriber`'s
        // per-layer filtering combines callsite interest as the UNION of
        // every layer's own filter — a bare EnvFilter layer instead acts as
        // a GLOBAL gate whose decision the whole subscriber shares, which is
        // exactly what R2-1 (C.7b review round 2) proved live: under
        // `RESTACT_LOG=warn`, the INFO `http.server`/`restact.auth` request
        // spans were never CREATED at all, so `trace_layer`'s own
        // `export_filter()` (which would have admitted them by target) never
        // got a chance to see them, and a WARN/ERROR log record on some
        // other admitted target exported with no trace id, no span id and
        // none of D4's span-context attributes — raising stderr verbosity
        // must never narrow what leaves the box, and lowering it must never
        // widen it either. With every layer per-layer-filtered, `trace_layer`
        // and `log_layer` see spans/events on `export_filter()`'s OWN fixed
        // INFO ceiling, wholly independent of whatever `RESTACT_LOG` says.
        let dispatch = tracing::Dispatch::new(
            tracing_subscriber::registry()
                .with(layer.with_filter(filter))
                .with(trace_layer)
                .with(log_layer),
        );
        if let Err(e) = tracing::dispatcher::set_global_default(dispatch.clone()) {
            if let Some(exporting) = exporting {
                exporting.shutdown_bounded();
            }
            return Err(TelemetryError::SubscriberInit(e.to_string()));
        }
        otlp::remember_dispatch(dispatch);
        Ok(Installed { otlp: exporting })
    }
}

/// The module path of every span the facade (`telemetry::facade`) mints —
/// none of its `info_span!` invocations overrides `target:`, so each one's
/// target is simply the module path of its call site, evaluated HERE, in the
/// PARENT module (`restactd::telemetry`). Hoisted out of
/// [`export_filter`] (ADR-0100 ruling 9, C.7b) so the log appender
/// (`otlp::log_layer`, below) can identify a facade-minted span by the SAME
/// constant, never a second `concat!` spelling.
const FACADE_TARGET: &str = concat!(module_path!(), "::facade");

/// ADR-0100 D4 — the EXPORT-time target allowlist (ADR-0100 D4
/// ruling): admits ONLY this crate's own instrumentation, rejecting every
/// third-party crate's spans/events regardless of level. Two shapes are
/// admitted: (1) every span the facade (`telemetry::facade`) mints — none of
/// its `info_span!` invocations overrides `target:`, so each one's target is
/// simply the module path of its call site, `concat!(module_path!(),
/// "::facade")` evaluated here in the PARENT module, `restactd::telemetry`
/// — and (2) any event explicitly targeted at `restact.<area>` (today
/// `restact.access`, `lib.rs`'s `TARGET_ACCESS`, and `restact.sse`,
/// `lib.rs`'s `TARGET_SSE`; stage C will add more under the same prefix) —
/// EXCEPT the reserved guest-log target (`facade::TARGET_GUEST`), excluded
/// BY NAME even though it is `restact.`-prefixed (D6: the guest-log target
/// must be excluded structurally ahead of stage C ever minting it, never
/// merely by relying on the generic prefix rule to happen not to admit it).
/// Nothing else passes: `rmcp`
/// (3.1.4, `service.rs:1535`)
/// emits `tracing::debug!(%id, ?request, …)` on target `rmcp::service`,
/// carrying a tool call's raw arguments — under the OLD `install_capture()`
/// `LevelFilter::INFO` floor (reverted by an earlier change) that line would
/// have been silently absent from every capture at the default level, but a
/// host run with `RESTACT_LOG=debug` would have hung it straight off stage
/// C's future exporter. This filter closes that gap at the SOURCE (the
/// target, not the level) rather than relying on an operator never raising
/// `RESTACT_LOG`. The `otel` trace layer (`otlp::trace_layer`) wraps this
/// SAME filter rather than inventing its own allowlist, and
/// `spans_tests.rs`'s `install_capture()` exercises it in tests, so a
/// third-party target showing up in a captured test means this allowlist —
/// not a test assertion — is stale. The `allow(dead_code)` applies only to
/// a non-test build WITHOUT `otel`, which has no caller.
///
/// **ADR-0100 C.10 (C10-dec-1): this TARGET allowlist is deliberately kept
/// level-agnostic — the fixed `INFO` export ceiling is NOT folded in here.
/// It is a bare `tracing_subscriber::filter::LevelFilter::INFO`, composed
/// with THIS function via `.and(...)` as a SEPARATE combinator, only at the
/// two export layer call sites (`otlp::trace_layer`/`otlp::log_layer`) —
/// there is no separate named `export_level_ceiling` function; the ceiling
/// is that inline `LevelFilter::INFO` at each call site.** Reusing this
/// exact function is also what `spans_tests.rs`'s `install_capture()` does
/// to exercise facade SHAPE (span tree, event fields) in-process, with no
/// export layer and no `RESTACT_LOG` interaction at all — deliberately
/// reusing a level floor here (as the `install_capture()` doc comment above
/// already explains for its OWN historical `LevelFilter::INFO` reversion)
/// would silently change what that harness can see, for a reason that has
/// nothing to do with export. See `otlp::trace_layer`/`otlp::log_layer`'s
/// own doc comments for the R2-1 mechanism this splits away from the target
/// check.
#[cfg_attr(not(any(test, feature = "otel")), allow(dead_code))]
pub(crate) fn export_filter<S>() -> impl tracing_subscriber::layer::Filter<S> {
    tracing_subscriber::filter::FilterFn::new(|meta: &tracing::Metadata<'_>| {
        let target = meta.target();
        // D6: the reserved guest-log target is
        // excluded BY NAME, checked FIRST, before the generic prefix rule
        // below ever gets a chance to admit it — `facade::TARGET_GUEST`,
        // never the literal spelled again here. Widened to also exclude any
        // SUB-target under the guest-log
        // namespace, under either separator form — `facade::TARGET_GUEST_
        // DOT_PREFIX`/`_UNDERSCORE_PREFIX`, never the literals spelled
        // again here either.
        if target == facade::TARGET_GUEST
            || target.starts_with(facade::TARGET_GUEST_DOT_PREFIX)
            || target.starts_with(facade::TARGET_GUEST_UNDERSCORE_PREFIX)
        {
            return false;
        }
        // `facade::EXPORT_TARGET_PREFIX`, never the literal spelled again
        // here — this file is not the facade's one exemption from the
        // dotted-literal structural pin.
        target == FACADE_TARGET || target.starts_with(facade::EXPORT_TARGET_PREFIX)
    })
}

// ADR-0100 C.10 (C10-dec-1) — the export layers' FIXED `INFO` level
// ceiling, wholly independent of `RESTACT_LOG` in EITHER direction. R2-1
// (C.7b review round 2) proved that a bare `RESTACT_LOG=warn` `EnvFilter`
// layer, mixed into the same registry as the export layers' own per-layer
// `Filtered` layers, acted as a GLOBAL gate on `tracing`'s callsite-interest
// cache — it silently suppressed the INFO request spans `export_filter()`
// would otherwise have admitted, so raising stderr verbosity narrowed
// export too. `install_subscriber` now attaches `RESTACT_LOG` to the
// stderr layer ONLY via `.with_filter()`, so every layer in the registry is
// per-layer-filtered and callsite interest is the UNION of all of them —
// this combinator is what then keeps export's OWN verbosity fixed, in
// EITHER direction: a target `export_filter()` admits still exports at
// `RESTACT_LOG=warn` (unaffected by stderr's own narrower filter), and a
// DEBUG-level event on an admitted target still does NOT export at
// `RESTACT_LOG=debug` (stderr shows it; export does not) — an operator
// raising verbosity for their own terminal must never also widen what
// leaves the box. A span is unaffected in practice: every facade span is
// minted at `info_span!`, so this ceiling changes nothing for a span; it
// matters only for a raw `restact.<area>` event, some of which (e.g.
// `restact.sse`'s subscribe marker) are DEBUG in production. Applied ONLY
// at the two export layer call sites (`trace_layer`/`log_layer`, below,
// via [`tracing_subscriber::filter::LevelFilter::INFO`], which itself
// implements [`tracing_subscriber::layer::Filter`]) — never folded into
// `export_filter()` itself, which `install_capture()` (`spans_tests.rs`)
// also uses for a purpose (facade shape) this level ceiling has nothing to
// do with. (No standalone helper function: `LevelFilter::INFO` is a plain
// value, not something that needs constructing per call site.)

/// ADR-0100 stage C (C.7a): the OTLP exporter body — trace and meter
/// providers, the trace layer, the boot refusals, the JSON `trace_id` source
/// and the bounded shutdown. Compiled only under the `otel` feature, and
/// inline in THIS file on purpose: `telemetry.rs` is the one module that
/// may name an OpenTelemetry crate or spell an `OTEL_` variable (D1; T6ii
/// and `adr0100_c7a_d1_confinement.rs` pin both). ADR-0100 C.7b (ruling 9)
/// adds the log signal HERE too: a hand-written appender layer
/// (`log_layer`/`LogAppenderLayer`, below) — never
/// `opentelemetry-appender-tracing`, which D1's 2026-09-24 amendment
/// declines because its bridge copies every event field and the message body
/// verbatim, and the SDK's own `SdkLogRecord` offers no removal.
#[cfg(feature = "otel")]
mod otlp {
    use std::sync::{mpsc, OnceLock};
    use std::time::{Duration, Instant};

    use opentelemetry::logs::{
        LogRecord as _, Logger as _, LoggerProvider as _, Severity as LogSeverity,
    };
    use opentelemetry::trace::{TraceContextExt as _, TracerProvider as _};
    use opentelemetry::Key;
    use opentelemetry_otlp::{Protocol, WithExportConfig as _};
    use opentelemetry_sdk::logs::{BatchLogProcessor, SdkLogger, SdkLoggerProvider};
    use opentelemetry_sdk::metrics::SdkMeterProvider;
    use opentelemetry_sdk::trace::{BatchSpanProcessor, SdkTracer, SdkTracerProvider};
    use tracing::field::{Field, Visit};
    use tracing::{Level, Subscriber};
    use tracing_subscriber::filter::FilterExt as _;
    use tracing_subscriber::layer::Context as LayerContext;
    use tracing_subscriber::registry::LookupSpan;
    use tracing_subscriber::Layer;

    use super::facade;
    use super::{export_filter, redact_url, InboundTraceparent, TelemetryConfig, TelemetryError, FACADE_TARGET};

    /// ADR-0100 C.8 — D8's R2 mechanism ("graft at export"): `tracing-
    /// opentelemetry` 0.34 starts the OTel span at the first enter or first
    /// child (F1), so `set_parent` always returns `AlreadyStarted` by the
    /// time an auth decision is known. Instead, a `SpanProcessor`/
    /// `LogProcessor` pair buffers a pending root's descendants until the
    /// root ends, then rewrites the WHOLE batch's trace id at once (a
    /// parent grant), adds a link (an anonymous/overflow fallback), or
    /// forwards it unmodified (no inbound context at all) — see
    /// `GraftTable`'s doc comment for the state machine.
    pub(super) mod graft {
        use std::collections::{HashMap, VecDeque};
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
        use std::sync::{Mutex, OnceLock};
        use std::time::{Duration, Instant};

        use opentelemetry::logs::LogRecord as _;
        use opentelemetry::trace::{
            Link, SpanContext, SpanId, SpanKind, TraceContextExt as _, TraceFlags, TraceId, TraceState,
        };
        use opentelemetry::{Context, InstrumentationScope, KeyValue};
        use opentelemetry_sdk::logs::{LogProcessor, SdkLogRecord};
        use opentelemetry_sdk::trace::{
            Sampler, SamplingDecision, SamplingResult, SdkTracer, SdkTracerProvider, ShouldSample,
            Span as SdkSpan, SpanData, SpanProcessor,
        };
        use opentelemetry_sdk::Resource;

        use tracing_subscriber::registry::{LookupSpan, Registry};

        use super::super::facade;
        use super::{InboundTraceparent, RouteSubjectExt, TelemetryError};

        /// C.8a's proposed per-root cap (spans + logs together): comfortably
        /// under a normal request's span count, well under the bounds pin's
        /// `WRITES = 400` floor.
        const MAX_ITEMS_PER_ROOT: usize = 256;
        /// C.8a's proposed global cap across every pending root at once.
        const GLOBAL_ITEM_BUDGET: usize = 65_536;
        /// A hard ceiling on CONCURRENT pending roots — beyond this a new
        /// root is simply never tracked (its request behaves exactly as it
        /// did before C.8: no graft, no link, `parent_source` absent).
        const MAX_ROOTS: usize = 4096;
        /// The tombstone FIFO's cap — bounds memory for late (post-root-end)
        /// stragglers that still need their link rewritten (the async
        /// continuation case).
        const TOMBSTONE_CAP: usize = 4096;
        /// A root (its `http.server` span) that never ends — a long-lived
        /// SSE stream is the live case — is evicted after this age so its
        /// buffer cannot hold memory forever.
        const ROOT_MAX_AGE: Duration = Duration::from_secs(300);
        /// R2's "sharded ... lock" requirement (ruling 4): the pending-root
        /// map is striped across this many independently-locked shards.
        const SHARDS: usize = 16;

        /// D8's per-root outcome, decided at most once per root (`decide`
        /// only ever transitions `Unknown`).
        #[derive(Clone, Copy, Debug)]
        enum Decision {
            /// No decision made yet (or ever) — resolves to `Local` at
            /// root end if it never changes.
            Unknown,
            /// No inbound context, or the per-root/global budget was
            /// overflowed before any auth decision was even reachable —
            /// forward unmodified, `parent_source=local`, no link.
            Local,
            /// An anonymous caller's inbound context, or a Remote grant
            /// downgraded by an R2 overflow (ruling 4's fallback) —
            /// forward unmodified plus ONE link, `parent_source=local`.
            Link { trace_id: TraceId, span_id: SpanId, flags: TraceFlags },
            /// A non-anonymous caller's inbound context, adopted as the
            /// root's parent — every span of the trace is rewritten onto
            /// `trace_id`, `parent_source=remote`.
            Remote { trace_id: TraceId, span_id: SpanId, flags: TraceFlags },
        }

        /// Why a root stopped buffering before a decision resolved it — the
        /// fix round 2 correlation line (ruling 1, review-C8-r2.md) needs to
        /// say WHICH, since the two read very differently to an operator: a
        /// `Budget` overflow means the request itself wrote a lot; `Aged`
        /// means the root's own `http.server` simply hasn't ended in over
        /// `ROOT_MAX_AGE`.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum OverflowReason {
            Budget,
            Aged,
        }

        struct PendingRoot {
            decision: Decision,
            /// Every non-root span of this trace that has already ended,
            /// held until the root itself ends (R2: the whole batch is
            /// rewritten — or not — together, never split).
            buffered_spans: Vec<SpanData>,
            /// Log records emitted while the decision was still `Unknown`
            /// (C.8a Q3) — once a decision is known, a later record is
            /// rewritten-or-passed-through immediately, no buffering.
            buffered_logs: Vec<(SdkLogRecord, InstrumentationScope)>,
            /// `Some` once this root's per-root/global budget has been
            /// exhausted (or it aged out) — every later span of this root
            /// passes straight through unmodified (R2 never re-buffers
            /// after giving up). The reason is read back by `decide`'s
            /// caller (fix round 2, ruling 1) to word the correlation line
            /// accurately.
            overflowed: Option<OverflowReason>,
            started_at: Instant,
        }

        #[derive(Default)]
        struct Shard {
            pending: HashMap<TraceId, PendingRoot>,
        }

        type LogSink = dyn Fn(SdkLogRecord, InstrumentationScope) + Send + Sync;

        /// The R2 mechanism's whole state, one instance per process (the
        /// trace `SpanProcessor` and the log `LogProcessor` share it, so a
        /// decision made while processing a span is visible to that root's
        /// buffered log records and vice versa).
        struct GraftTable {
            shards: Vec<Mutex<Shard>>,
            /// local trace id -> the remote (grafted) trace id it was
            /// finally exported under — read by a late (post-root-end)
            /// span or log record whose LINK still names the local id (the
            /// async continuation case), and by the stderr JSON formatter.
            tombstone: Mutex<(HashMap<TraceId, TraceId>, VecDeque<TraceId>)>,
            /// Spans that ended carrying a link into a trace that was
            /// STILL pending at that moment — released (and re-driven
            /// through `on_span_end`) once that trace's root resolves, or
            /// evicted by the SAME age rule as a pending root (ruling 5c)
            /// if its target kickoff never finalizes — the `Instant` is
            /// each entry's OWN first-park time, never refreshed by a later
            /// arrival, so a waiter cannot out-live `ROOT_MAX_AGE` merely
            /// because siblings keep parking behind it.
            link_waiters: Mutex<HashMap<TraceId, (Instant, Vec<SpanData>)>>,
            /// Spans flushed off an AGED-OUT root (ruling 5b) or an
            /// evicted [`Self::link_waiters`] entry (ruling 5c) — there is
            /// no synchronous return path from the background sweep thread
            /// back to the real exporter, so these wait here for the NEXT
            /// real [`GraftProcessor`] call (`on_end`/`force_flush`/
            /// `shutdown_with_timeout`, all of which drain this queue
            /// first) to actually forward them.
            aged_span_flush: Mutex<Vec<SpanData>>,
            global_items: AtomicUsize,
            roots: AtomicUsize,
            /// R2's required drop/overflow counter (ruling 4) — no metric
            /// name is ruled yet (C.9 owns metric names), so this is
            /// exposed only for the in-process unit tests below.
            drops: AtomicU64,
            log_sink: OnceLock<Box<LogSink>>,
            max_items_per_root: usize,
            global_item_budget: usize,
            max_roots: usize,
            tombstone_cap: usize,
        }

        impl GraftTable {
            fn new() -> Self {
                Self::with_limits(MAX_ITEMS_PER_ROOT, GLOBAL_ITEM_BUDGET, MAX_ROOTS, TOMBSTONE_CAP)
            }

            /// The production constants are fixed; a unit test shrinks them
            /// so the bounds/overflow/sharding machinery is exercised
            /// without allocating tens of thousands of fake spans.
            fn with_limits(
                max_items_per_root: usize,
                global_item_budget: usize,
                max_roots: usize,
                tombstone_cap: usize,
            ) -> Self {
                Self {
                    shards: (0..SHARDS).map(|_| Mutex::new(Shard::default())).collect(),
                    tombstone: Mutex::new((HashMap::new(), VecDeque::new())),
                    link_waiters: Mutex::new(HashMap::new()),
                    aged_span_flush: Mutex::new(Vec::new()),
                    global_items: AtomicUsize::new(0),
                    roots: AtomicUsize::new(0),
                    drops: AtomicU64::new(0),
                    log_sink: OnceLock::new(),
                    max_items_per_root,
                    global_item_budget,
                    max_roots,
                    tombstone_cap,
                }
            }

            fn shard_for(&self, id: TraceId) -> &Mutex<Shard> {
                let b = id.to_bytes();
                let idx = usize::from(b[15]) % self.shards.len();
                &self.shards[idx]
            }

            fn poisoned<T>(e: std::sync::PoisonError<T>) -> T {
                e.into_inner()
            }

            fn set_log_sink<F>(&self, f: F)
            where
                F: Fn(SdkLogRecord, InstrumentationScope) + Send + Sync + 'static,
            {
                let _ = self.log_sink.set(Box::new(f));
            }

            fn emit_via_sink(&self, rec: SdkLogRecord, scope: InstrumentationScope) {
                if let Some(sink) = self.log_sink.get() {
                    sink(rec, scope);
                }
            }

            #[cfg(test)]
            fn drop_count(&self) -> u64 {
                self.drops.load(Ordering::Relaxed)
            }

            #[cfg(test)]
            fn pending_root_count(&self) -> usize {
                self.roots.load(Ordering::Relaxed)
            }

            #[cfg(test)]
            fn global_item_count(&self) -> usize {
                self.global_items.load(Ordering::Relaxed)
            }

            /// Drains every span the age sweep (ruling 5b) or a
            /// [`Self::link_waiters`] eviction (ruling 5c) has queued since
            /// the last drain — the ONLY way those spans ever reach the
            /// real exporter, since the background sweep thread holds no
            /// processor handle of its own.
            fn drain_aged_span_flush(&self) -> Vec<SpanData> {
                std::mem::take(&mut *self.aged_span_flush.lock().unwrap_or_else(Self::poisoned))
            }

            /// `on_start` of a candidate root: tracked only under the
            /// concurrent-root budget (ruling 4) — beyond it a root is
            /// simply never registered, and every later call for its trace
            /// id is a plain, harmless no-op (untracked passthrough).
            fn start_root(&self, id: TraceId) -> bool {
                if self.roots.load(Ordering::Relaxed) >= self.max_roots {
                    return false;
                }
                let mut shard = self.shard_for(id).lock().unwrap_or_else(Self::poisoned);
                if shard.pending.contains_key(&id) {
                    return true;
                }
                shard.pending.insert(
                    id,
                    PendingRoot {
                        decision: Decision::Unknown,
                        buffered_spans: Vec::new(),
                        buffered_logs: Vec::new(),
                        overflowed: None,
                        started_at: Instant::now(),
                    },
                );
                self.roots.fetch_add(1, Ordering::Relaxed);
                true
            }

            fn is_pending(&self, id: TraceId) -> bool {
                let shard = self.shard_for(id).lock().unwrap_or_else(Self::poisoned);
                shard.pending.contains_key(&id)
            }

            /// D8's per-site decision (ruling 3: called only from the four
            /// deciding sites) — only ever moves a root OUT of `Unknown`,
            /// and downgrades a `Remote` grant to a `Link` if this root has
            /// already overflowed (ruling 4's fallback applies to a
            /// decision made AFTER the overflow too, not only one made
            /// before it).
            /// Returns the decision actually RECORDED (which may be a
            /// downgrade of `decision`, per the overflow fallback above)
            /// plus WHY, when it was already overflowed before this call —
            /// or `None` when `id` is not a tracked root at all — untracked
            /// because it was never started (the concurrent-root budget was
            /// full), or because it already ended. The caller (ruling 7,
            /// fix round 1; reworded fix round 2 ruling 1) uses this to tell
            /// an actual graft from one that never happened, and a
            /// budget-downgrade from an age-downgrade, so the correlation
            /// line never claims more than what actually happened.
            fn decide(&self, id: TraceId, decision: Decision) -> Option<(Decision, Option<OverflowReason>)> {
                let mut shard = self.shard_for(id).lock().unwrap_or_else(Self::poisoned);
                let root = shard.pending.get_mut(&id)?;
                let reason = root.overflowed;
                if matches!(root.decision, Decision::Unknown) {
                    root.decision = if reason.is_some() {
                        match decision {
                            Decision::Remote { trace_id, span_id, flags } => {
                                Decision::Link { trace_id, span_id, flags }
                            }
                            other => other,
                        }
                    } else {
                        decision
                    };
                }
                Some((root.decision, reason))
            }

            fn tombstone_lookup(&self, id: TraceId) -> Option<TraceId> {
                let t = self.tombstone.lock().unwrap_or_else(Self::poisoned);
                t.0.get(&id).copied()
            }

            fn tombstone_insert(&self, local: TraceId, remote: TraceId) {
                let mut t = self.tombstone.lock().unwrap_or_else(Self::poisoned);
                t.0.insert(local, remote);
                t.1.push_back(local);
                while t.1.len() > self.tombstone_cap {
                    if let Some(old) = t.1.pop_front() {
                        t.0.remove(&old);
                    }
                }
            }

            fn stamp_parent_source(sd: &mut SpanData, value: &'static str) {
                sd.attributes.push(KeyValue::new(facade::PARENT_SOURCE, value));
            }

            fn rewrite_span_trace_id(sd: &mut SpanData, new_trace: TraceId) {
                let sc = &sd.span_context;
                sd.span_context =
                    SpanContext::new(new_trace, sc.span_id(), sc.trace_flags(), sc.is_remote(), sc.trace_state().clone());
            }

            /// Rewrites every link of `sd` whose target trace is already
            /// tombstoned; returns the trace id of a STILL-PENDING link
            /// target, if any (the caller must park `sd` on it rather than
            /// process it further this round).
            fn rewrite_or_find_park_target(&self, sd: &mut SpanData) -> Option<TraceId> {
                let mut park: Option<TraceId> = None;
                for link in sd.links.links.iter_mut() {
                    let ltid = link.span_context.trace_id();
                    if let Some(remote) = self.tombstone_lookup(ltid) {
                        link.span_context = SpanContext::new(
                            remote,
                            link.span_context.span_id(),
                            link.span_context.trace_flags(),
                            link.span_context.is_remote(),
                            link.span_context.trace_state().clone(),
                        );
                    } else if park.is_none() && self.is_pending(ltid) {
                        park = Some(ltid);
                    }
                }
                park
            }

            /// The whole R2 span pipeline. Returns the spans to forward to
            /// the inner (real) processor NOW — empty (buffered/parked),
            /// one (an ordinary rewrite-or-passthrough), or many (a root's
            /// finalization releasing its whole buffer at once).
            fn on_span_end(&self, mut sd: SpanData) -> Vec<SpanData> {
                if let Some(target) = self.rewrite_or_find_park_target(&mut sd) {
                    let mut w = self.link_waiters.lock().unwrap_or_else(Self::poisoned);
                    w.entry(target).or_insert_with(|| (Instant::now(), Vec::new())).1.push(sd);
                    return Vec::new();
                }
                let tid = sd.span_context.trace_id();
                if let Some(remote) = self.tombstone_lookup(tid) {
                    Self::rewrite_span_trace_id(&mut sd, remote);
                    return vec![sd];
                }
                let is_root = sd.parent_span_id == SpanId::INVALID;
                let shard_mutex = self.shard_for(tid);
                let mut shard = shard_mutex.lock().unwrap_or_else(Self::poisoned);
                if is_root {
                    let Some(root) = shard.pending.remove(&tid) else {
                        return vec![sd];
                    };
                    drop(shard);
                    // Fix round 2 (m5, review-C8-r2.md): an AGED-out root
                    // already had its concurrent-root slot freed by
                    // `sweep_aged` at age-out time — freeing it again here
                    // would double-decrement `self.roots` (eventually
                    // underflowing it and wedging `start_root`'s gate shut
                    // for every future request). Any other ending (still
                    // `Unknown`, or a `Budget` overflow, which never touches
                    // `self.roots` early) frees it exactly once, here, as
                    // before.
                    if root.overflowed != Some(OverflowReason::Aged) {
                        self.roots.fetch_sub(1, Ordering::Relaxed);
                    }
                    self.global_items.fetch_sub(
                        root.buffered_spans.len() + root.buffered_logs.len(),
                        Ordering::Relaxed,
                    );
                    return self.finalize_root(tid, root, sd);
                }
                let Some(root) = shard.pending.get_mut(&tid) else {
                    return vec![sd];
                };
                if root.overflowed.is_some() {
                    return vec![sd];
                }
                root.buffered_spans.push(sd);
                // Fix round 2 (m2, review-C8-r2.md): the per-root check
                // counts spans AND logs together against the SAME
                // `max_items_per_root` budget (the ADR's "256 spans+logs"),
                // matching the log side's own `total_here` below — before
                // this fix a root could hold up to `max_items_per_root`
                // spans PLUS `max_items_per_root` logs (511 items at the
                // production limit) before overflowing.
                let buffered_here = root.buffered_spans.len() + root.buffered_logs.len();
                let global_now = self.global_items.fetch_add(1, Ordering::Relaxed) + 1;
                if buffered_here > self.max_items_per_root || global_now > self.global_item_budget {
                    root.overflowed = Some(OverflowReason::Budget);
                    if let Decision::Remote { trace_id, span_id, flags } = root.decision {
                        root.decision = Decision::Link { trace_id, span_id, flags };
                    }
                    let flushed = std::mem::take(&mut root.buffered_spans);
                    drop(shard);
                    self.global_items.fetch_sub(flushed.len(), Ordering::Relaxed);
                    self.drops.fetch_add(1, Ordering::Relaxed);
                    return flushed;
                }
                Vec::new()
            }

            fn finalize_root(&self, tid: TraceId, root: PendingRoot, mut sd: SpanData) -> Vec<SpanData> {
                let decision = match root.decision {
                    Decision::Unknown => Decision::Local,
                    other => other,
                };
                let mut out = Vec::with_capacity(root.buffered_spans.len() + 1);
                match decision {
                    Decision::Local => {
                        Self::stamp_parent_source(&mut sd, facade::PARENT_SOURCE_LOCAL);
                        out.push(sd);
                        out.extend(root.buffered_spans);
                    }
                    Decision::Link { trace_id, span_id, flags } => {
                        Self::stamp_parent_source(&mut sd, facade::PARENT_SOURCE_LOCAL);
                        sd.links.links.push(Link::new(
                            SpanContext::new(trace_id, span_id, flags, true, TraceState::default()),
                            Vec::new(),
                            0,
                        ));
                        out.push(sd);
                        out.extend(root.buffered_spans);
                    }
                    Decision::Remote { trace_id, span_id, .. } => {
                        Self::stamp_parent_source(&mut sd, facade::PARENT_SOURCE_REMOTE);
                        sd.parent_span_id = span_id;
                        sd.parent_span_is_remote = true;
                        Self::rewrite_span_trace_id(&mut sd, trace_id);
                        out.push(sd);
                        for mut child in root.buffered_spans {
                            Self::rewrite_span_trace_id(&mut child, trace_id);
                            out.push(child);
                        }
                        self.tombstone_insert(tid, trace_id);
                    }
                    Decision::Unknown => unreachable!("resolved to Local just above"),
                }
                // Flush any log records that were still buffered when the
                // decision resolved (C.8a Q3).
                let final_remote = match decision {
                    Decision::Remote { trace_id, .. } => Some(trace_id),
                    _ => None,
                };
                for (mut rec, scope) in root.buffered_logs {
                    if let Some(remote) = final_remote {
                        if let Some(tc) = rec.trace_context().cloned() {
                            rec.set_trace_context(remote, tc.span_id, tc.trace_flags);
                        }
                    }
                    self.emit_via_sink(rec, scope);
                }
                // Wake anything parked on THIS trace id (the async
                // continuation's link, most likely).
                let waiters = {
                    let mut w = self.link_waiters.lock().unwrap_or_else(Self::poisoned);
                    w.remove(&tid)
                };
                if let Some((_, waiters)) = waiters {
                    for parked in waiters {
                        out.extend(self.on_span_end(parked));
                    }
                }
                out
            }

            /// The log side (C.8a Q3): buffer only while the root's
            /// decision is still `Unknown` (no bounds test exercises log
            /// buffering the way the span side's `WRITES=400` pin does, so
            /// this stays the simpler of the two: once a decision is known
            /// a record is rewritten-or-passed-through immediately, never
            /// held). Ruling 5a (fix round 1, review-C8.md): a buffered LOG
            /// record counts against the SAME per-root/global item budgets
            /// a buffered SPAN does (the ADR's "256 spans+logs"), degrading
            /// to an unmodified flush plus a link fallback exactly like the
            /// span side's overflow — and, once a root has overflowed
            /// (from EITHER side), a log record for it is never buffered
            /// again, matching [`Self::on_span_end`]'s own
            /// `if root.overflowed` short-circuit. Returns `true` when the
            /// caller should forward `data` itself right now.
            fn on_log_emit(&self, data: &mut SdkLogRecord, scope: &InstrumentationScope) -> bool {
                let Some(tc) = data.trace_context().cloned() else {
                    return true;
                };
                if let Some(remote) = self.tombstone_lookup(tc.trace_id) {
                    data.set_trace_context(remote, tc.span_id, tc.trace_flags);
                    return true;
                }
                let shard = self.shard_for(tc.trace_id);
                let mut g = shard.lock().unwrap_or_else(Self::poisoned);
                let Some(root) = g.pending.get_mut(&tc.trace_id) else {
                    return true;
                };
                if root.overflowed.is_some() {
                    return true;
                }
                match root.decision {
                    Decision::Remote { trace_id, .. } => {
                        drop(g);
                        data.set_trace_context(trace_id, tc.span_id, tc.trace_flags);
                        true
                    }
                    Decision::Local | Decision::Link { .. } => true,
                    Decision::Unknown => {
                        root.buffered_logs.push((data.clone(), scope.clone()));
                        let total_here = root.buffered_spans.len() + root.buffered_logs.len();
                        let global_now = self.global_items.fetch_add(1, Ordering::Relaxed) + 1;
                        if total_here <= self.max_items_per_root && global_now <= self.global_item_budget {
                            return false;
                        }
                        root.overflowed = Some(OverflowReason::Budget);
                        if let Decision::Remote { trace_id, span_id, flags } = root.decision {
                            root.decision = Decision::Link { trace_id, span_id, flags };
                        }
                        let flushed_spans = std::mem::take(&mut root.buffered_spans);
                        let flushed_logs = std::mem::take(&mut root.buffered_logs);
                        drop(g);
                        self.global_items.fetch_sub(
                            flushed_spans.len() + flushed_logs.len(),
                            Ordering::Relaxed,
                        );
                        self.drops.fetch_add(1, Ordering::Relaxed);
                        if !flushed_spans.is_empty() {
                            let mut q = self.aged_span_flush.lock().unwrap_or_else(Self::poisoned);
                            q.extend(flushed_spans);
                        }
                        for (rec, sc) in flushed_logs {
                            self.emit_via_sink(rec, sc);
                        }
                        // `data` itself was already flushed above (it is the
                        // last entry of `flushed_logs`) — the caller must
                        // not forward it a second time.
                        false
                    }
                }
            }

            /// The stderr JSON formatter's graft-aware read (pin 11): the
            /// LIVE in-memory span context is never mutated (only the
            /// EXPORTED copy is, at `on_end`), so a line printed before the
            /// decision naturally shows the local id and one printed after
            /// shows the resolved one — this is the ONLY place that
            /// distinction is computed.
            fn resolved_display_trace_id(&self, local: TraceId) -> TraceId {
                {
                    let shard = self.shard_for(local).lock().unwrap_or_else(Self::poisoned);
                    if let Some(root) = shard.pending.get(&local) {
                        return match root.decision {
                            Decision::Remote { trace_id, .. } => trace_id,
                            _ => local,
                        };
                    }
                }
                self.tombstone_lookup(local).unwrap_or(local)
            }

            /// Ruling 5b (fix round 1, review-C8.md 2(c)), amended by fix
            /// round 2 (m5, review-C8-r2.md): a root older than `max_age`
            /// whose `http.server` span never ended (a slow upload with no
            /// body timeout is the realistic case — the ADR's own
            /// "long-lived SSE stream" example is wrong, D4 gives an SSE
            /// request no long-lived span) is treated like an OVERFLOWED
            /// root, never dropped outright: its buffer is flushed
            /// UNMODIFIED (queued for [`Self::drain_aged_span_flush`] on the
            /// span side, sent immediately on the log side) and a desired
            /// `Remote` grant is downgraded to a `Link` fallback. The shard
            /// entry ITSELF is kept — the root's own span has not ended yet,
            /// and when it finally does, `on_span_end` still finds this
            /// (now-overflowed) entry so `finalize_root` can stamp the link
            /// fallback onto the root itself, rather than exporting it with
            /// no parent, no link and no `parent_source` at all — but its
            /// [`Self::roots`] CONCURRENT-ROOT budget slot is freed right
            /// here, immediately, acting as a tombstone so a request whose
            /// root never closes cannot hold that slot forever (review
            /// finding m5: "4,096 such roots turn adoption off until the
            /// host restarts"); `on_span_end`'s eventual (possibly much
            /// later) real removal of this entry checks the SAME
            /// `OverflowReason::Aged` marker and skips freeing the slot a
            /// second time. [`Self::link_waiters`] entries whose kickoff
            /// never finalizes are evicted by the SAME age rule (ruling 5c)
            /// and their parked spans join the same flush queue, never
            /// silently dropped. Returns the number of pending-root buffers
            /// flushed this pass (link-waiter evictions are counted
            /// separately, via [`Self::drop_count`]).
            fn sweep_aged(&self, max_age: Duration) -> usize {
                let mut flushed_roots = 0usize;
                for shard_mutex in &self.shards {
                    let mut spans_to_flush: Vec<SpanData> = Vec::new();
                    let mut logs_to_flush: Vec<(SdkLogRecord, InstrumentationScope)> = Vec::new();
                    {
                        let mut shard = shard_mutex.lock().unwrap_or_else(Self::poisoned);
                        for root in shard.pending.values_mut() {
                            if root.overflowed.is_some() || root.started_at.elapsed() <= max_age {
                                continue;
                            }
                            root.overflowed = Some(OverflowReason::Aged);
                            // m5: free the concurrent-root slot NOW — this
                            // root is not removed from `shard.pending` (its
                            // own span hasn't ended), so this is the only
                            // place that ever will until it does.
                            self.roots.fetch_sub(1, Ordering::Relaxed);
                            if let Decision::Remote { trace_id, span_id, flags } = root.decision {
                                root.decision = Decision::Link { trace_id, span_id, flags };
                            }
                            let rs = std::mem::take(&mut root.buffered_spans);
                            let rl = std::mem::take(&mut root.buffered_logs);
                            self.global_items.fetch_sub(rs.len() + rl.len(), Ordering::Relaxed);
                            spans_to_flush.extend(rs);
                            logs_to_flush.extend(rl);
                            self.drops.fetch_add(1, Ordering::Relaxed);
                            flushed_roots += 1;
                        }
                    }
                    if !spans_to_flush.is_empty() {
                        let mut q = self.aged_span_flush.lock().unwrap_or_else(Self::poisoned);
                        q.extend(spans_to_flush);
                    }
                    for (rec, scope) in logs_to_flush {
                        self.emit_via_sink(rec, scope);
                    }
                }
                // Ruling 5c: a link_waiters entry whose target kickoff never
                // finalizes is evicted by this SAME age rule — its parked
                // spans are flushed unmodified too, never lost.
                let stale_waiters: Vec<TraceId> = {
                    let w = self.link_waiters.lock().unwrap_or_else(Self::poisoned);
                    w.iter().filter(|(_, (started, _))| started.elapsed() > max_age).map(|(k, _)| *k).collect()
                };
                if !stale_waiters.is_empty() {
                    let mut w = self.link_waiters.lock().unwrap_or_else(Self::poisoned);
                    let mut parked_to_flush: Vec<SpanData> = Vec::new();
                    for tid in stale_waiters {
                        if let Some((_, parked)) = w.remove(&tid) {
                            self.drops.fetch_add(1, Ordering::Relaxed);
                            parked_to_flush.extend(parked);
                        }
                    }
                    drop(w);
                    if !parked_to_flush.is_empty() {
                        let mut q = self.aged_span_flush.lock().unwrap_or_else(Self::poisoned);
                        q.extend(parked_to_flush);
                    }
                }
                flushed_roots
            }
        }

        /// ADR-0100 C.8 ruling 4: the graft table's global budget, age
        /// sweep, sharding and drop counter — written and run BEFORE any of
        /// this file's C.8 production code existed (commit order: this
        /// file's diff lands as the FIRST commit of the C.8 change).
        #[cfg(test)]
        mod graft_table_tests {
            use super::*;

            fn tid(n: u128) -> TraceId {
                TraceId::from_bytes((n + 1).to_be_bytes())
            }

            fn sid(n: u64) -> SpanId {
                SpanId::from_bytes((n + 1).to_be_bytes())
            }

            fn fake_span(trace: TraceId, span: SpanId, parent: SpanId) -> SpanData {
                SpanData {
                    span_context: SpanContext::new(trace, span, TraceFlags::SAMPLED, false, TraceState::default()),
                    parent_span_id: parent,
                    parent_span_is_remote: false,
                    span_kind: SpanKind::Internal,
                    name: "test.span".into(),
                    start_time: std::time::SystemTime::UNIX_EPOCH,
                    end_time: std::time::SystemTime::UNIX_EPOCH,
                    attributes: Vec::new(),
                    dropped_attributes_count: 0,
                    events: Default::default(),
                    links: Default::default(),
                    status: Default::default(),
                    instrumentation_scope: opentelemetry::InstrumentationScope::builder("test").build(),
                }
            }

            fn fake_root(trace: TraceId, span: SpanId) -> SpanData {
                fake_span(trace, span, SpanId::INVALID)
            }

            /// Per-root item budget: buffering past it degrades to an
            /// unmodified flush plus (when a parent was desired) a link
            /// fallback, and it is counted — memory never grows past the
            /// bound.
            #[test]
            fn per_root_overflow_degrades_to_link_and_is_counted() {
                let t = test_table_with_limits(4, 1_000, 100, 100);
                let root = tid(1);
                assert!(t.start_root(root));
                t.decide(root, Decision::Remote { trace_id: tid(99), span_id: sid(99), flags: TraceFlags::SAMPLED });
                let mut released = Vec::new();
                for i in 0..6 {
                    released.extend(t.on_span_end(fake_span(root, sid(i + 1), sid(0))));
                }
                assert_eq!(t.drop_count(), 1, "exactly one overflow must be counted");
                assert!(released.len() >= 4, "the buffered items must be flushed, not lost");
                for s in &released {
                    assert_eq!(s.span_context.trace_id(), root, "an overflowed root's children stay LOCAL, unmodified");
                }
                let out = t.on_span_end(fake_root(root, sid(999)));
                assert!(
                    out.iter().any(|s| !s.links.links.is_empty()),
                    "overflow must downgrade the desired Remote grant to a LINK fallback"
                );
                assert_eq!(t.pending_root_count(), 0, "the root must no longer be tracked after it ends");
            }

            /// The GLOBAL item budget bounds memory across every pending
            /// root combined, independent of any one root's own budget.
            #[test]
            fn global_budget_overflow_is_counted_and_bounded() {
                let t = test_table_with_limits(1_000, 2, 100, 100);
                let a = tid(1);
                let b = tid(2);
                assert!(t.start_root(a));
                assert!(t.start_root(b));
                t.on_span_end(fake_span(a, sid(1), sid(0)));
                t.on_span_end(fake_span(b, sid(2), sid(0)));
                // The third buffered item crosses the global budget of 2,
                // even though NEITHER root's own (much larger) per-root
                // budget was reached.
                t.on_span_end(fake_span(a, sid(3), sid(0)));
                assert!(t.global_item_count() <= 2, "the global item count must never exceed the budget");
                assert!(t.drop_count() >= 1, "a global-budget overflow must be counted");
            }

            /// Fix round 2 (m2, review-C8-r2.md): the per-root check counts
            /// SPANS and LOGS together against the SAME budget (the ADR's
            /// "256 spans+logs") — before this fix the SPAN side compared
            /// only `buffered_spans.len()`, so a root could hold up to
            /// `max_items_per_root` spans PLUS `max_items_per_root` logs
            /// (511 items at the production limit) before overflowing. Logs
            /// are buffered FIRST here specifically because the log side's
            /// own check already counted both together before this fix — a
            /// test that buffers spans first and logs second would pass
            /// even with the span-side bug present, since the log side's
            /// pre-existing combined check would catch the overflow anyway.
            #[test]
            fn per_root_budget_counts_spans_and_logs_together() {
                use opentelemetry::logs::{Logger as _, LoggerProvider as _};
                use opentelemetry_sdk::logs::SdkLoggerProvider;

                let provider = SdkLoggerProvider::builder().build();
                let logger = provider.logger("test");
                let scope = InstrumentationScope::builder("test").build();
                let t = test_table_with_limits(256, 10_000, 100, 100);
                let root = tid(1);
                assert!(t.start_root(root));
                for i in 0..200u64 {
                    let mut rec = logger.create_log_record();
                    rec.set_trace_context(root, sid(i + 1), Some(TraceFlags::SAMPLED));
                    let forwarded = t.on_log_emit(&mut rec, &scope);
                    assert!(!forwarded, "harness: the decision is still Unknown, so every log must buffer");
                }
                assert_eq!(t.drop_count(), 0, "harness: 200 logs alone must not overflow a 256-item root");
                // 60 more SPANS: 200 + 60 = 260, past the 256-item budget —
                // but a SPANS-ONLY count (the m2 bug) sees only 60 <= 256
                // and misses it entirely.
                for i in 0..60u64 {
                    t.on_span_end(fake_span(root, sid(300 + i), sid(0)));
                }
                assert!(
                    t.drop_count() >= 1,
                    "m2: 200 buffered logs plus 60 more spans (260 total, past the 256-item budget) must \
                     overflow when spans and logs are counted TOGETHER — a spans-only count would miss this"
                );
            }

            /// The concurrent-root budget: beyond it, a new root is simply
            /// never tracked — its trace behaves exactly as it did before
            /// C.8 (no graft, no link, no `parent_source`).
            #[test]
            fn root_count_budget_stops_tracking_new_roots() {
                let t = test_table_with_limits(10, 10_000, 2, 100);
                assert!(t.start_root(tid(1)));
                assert!(t.start_root(tid(2)));
                assert!(!t.start_root(tid(3)), "a third concurrent root must be refused once the budget is full");
                assert_eq!(t.pending_root_count(), 2);
            }

            /// Ruling 5b (fix round 1, review-C8.md 2(c)), amended by fix
            /// round 2 (m5, review-C8-r2.md): an age-sweep FLUSHES a root's
            /// buffer whose `http.server` span never ends in time (a slow
            /// upload with no body timeout is the realistic case) —
            /// unmodified, never dropped — and downgrades a desired `Remote`
            /// grant to a `Link` fallback, exactly like the per-root/global
            /// overflow path. The shard entry itself is kept (the root's own
            /// span has not ended, so there is no root `SpanData` yet to
            /// stamp the link fallback onto — that happens later, normally,
            /// when the root finally DOES end and `finalize_root` finds this
            /// (now-overflowed) entry still present), but its CONCURRENT-ROOT
            /// budget slot is freed immediately, not held until the root
            /// actually ends — a root whose `http.server` never closes must
            /// not hold that slot forever (review finding m5: "4,096 such
            /// roots turn adoption off until the host restarts"). Superseded
            /// round 1's assertion that the slot stayed held until the root
            /// actually ended — that shape is exactly the m5 defect the
            /// round-2 review found.
            #[test]
            fn age_sweep_flushes_a_root_that_never_ends_and_marks_it_overflowed() {
                let t = test_table_with_limits(1_000, 1_000, 100, 100);
                let root = tid(1);
                assert!(t.start_root(root));
                t.decide(root, Decision::Remote { trace_id: tid(99), span_id: sid(99), flags: TraceFlags::SAMPLED });
                t.on_span_end(fake_span(root, sid(1), sid(0)));
                assert_eq!(t.pending_root_count(), 1);
                std::thread::sleep(Duration::from_millis(5));
                let flushed_roots = t.sweep_aged(Duration::from_millis(1));
                assert_eq!(flushed_roots, 1);
                assert_eq!(
                    t.pending_root_count(),
                    0,
                    "m5: an aged-out root must free its concurrent-root slot immediately, not hold it until \
                     it actually ends"
                );
                assert!(t.drop_count() >= 1, "an age-sweep flush must be counted too");
                let drained = t.drain_aged_span_flush();
                assert_eq!(drained.len(), 1, "the buffered child span must be FLUSHED, not dropped");
                assert_eq!(
                    drained[0].span_context.trace_id(),
                    root,
                    "flushed UNMODIFIED — still under the LOCAL trace id, never rewritten"
                );
                // The root itself finally ends, very late: it must still
                // get the link fallback, never nothing, and must NOT
                // double-free the slot it already gave up above.
                let out = t.on_span_end(fake_root(root, sid(999)));
                assert!(
                    out.iter().any(|s| !s.links.links.is_empty()),
                    "the aged-out root's eventual end must still carry the link fallback, not export with \
                     no parent, no link and no parent_source at all"
                );
                assert_eq!(
                    t.pending_root_count(),
                    0,
                    "the slot was already freed at age-out; the root's eventual real end must not \
                     decrement it a second time"
                );
            }

            /// m5's whole point: freeing the slot at age-out (not at the
            /// root's eventual real end, which may never come) lets a NEW
            /// root actually start once the concurrent-root budget would
            /// otherwise be full.
            #[test]
            fn age_sweep_freeing_the_slot_lets_a_new_root_start() {
                let t = test_table_with_limits(1_000, 1_000, 1, 100);
                let stuck = tid(1);
                assert!(t.start_root(stuck), "the only slot must be free at the start");
                let fresh = tid(2);
                assert!(
                    !t.start_root(fresh),
                    "harness: with max_roots=1 a second root must be refused while the first is still live"
                );
                std::thread::sleep(Duration::from_millis(5));
                t.sweep_aged(Duration::from_millis(1));
                assert!(
                    t.start_root(fresh),
                    "m5: once the stuck root ages out its slot must be free for a NEW root to take"
                );
                assert_eq!(t.pending_root_count(), 1);
            }

            /// Ruling 5c: a [`link_waiters`] entry — a span parked because
            /// its link target trace was still pending — is evicted by the
            /// SAME age rule when that target never finalizes, and its
            /// parked span is flushed (never silently lost) exactly like an
            /// aged-out root's buffer.
            #[test]
            fn link_waiters_entry_is_evicted_by_the_same_age_rule_when_its_kickoff_never_finalizes() {
                let t = test_table_with_limits(1_000, 1_000, 100, 100);
                let kickoff = tid(1);
                assert!(t.start_root(kickoff));
                let continuation_root = tid(2);
                let mut parked = fake_root(continuation_root, sid(1));
                parked.links.links.push(Link::new(
                    SpanContext::new(kickoff, sid(2), TraceFlags::SAMPLED, false, TraceState::default()),
                    Vec::new(),
                    0,
                ));
                let out = t.on_span_end(parked);
                assert!(out.is_empty(), "a span linking to a STILL-PENDING trace must be parked, not forwarded");
                std::thread::sleep(Duration::from_millis(5));
                t.sweep_aged(Duration::from_millis(1));
                let drained = t.drain_aged_span_flush();
                assert!(
                    drained.iter().any(|s| s.span_context.trace_id() == continuation_root),
                    "a link_waiters entry whose kickoff never finalizes must be evicted (flushed, not lost) \
                     by the same age rule; drained: {:?}",
                    drained.iter().map(|s| s.span_context.trace_id()).collect::<Vec<_>>()
                );
            }

            /// Ruling 5a: a buffered LOG record counts against the SAME
            /// per-root/global item budgets a buffered SPAN does (the
            /// ADR's "256 spans+logs") — overflowing via logs alone
            /// degrades to an unmodified flush plus a link fallback, and is
            /// counted, exactly like the span side.
            #[test]
            fn buffered_logs_count_against_the_per_root_budget_and_overflow_the_same_way() {
                use opentelemetry::logs::{Logger as _, LoggerProvider as _};
                use opentelemetry_sdk::logs::SdkLoggerProvider;

                let provider = SdkLoggerProvider::builder().build();
                let logger = provider.logger("test");
                let scope = InstrumentationScope::builder("test").build();
                let t = test_table_with_limits(4, 1_000, 100, 100);
                let root = tid(1);
                assert!(t.start_root(root));
                // The log side only ever buffers while the decision is
                // still `Unknown` (unchanged, pre-existing design) — so a
                // PURE log overflow happens with no decision made yet.
                let mut forwarded = 0usize;
                for _ in 0..6 {
                    let mut rec = logger.create_log_record();
                    rec.set_trace_context(root, sid(1), Some(TraceFlags::SAMPLED));
                    if t.on_log_emit(&mut rec, &scope) {
                        forwarded += 1;
                    }
                }
                assert_eq!(t.drop_count(), 1, "exactly one overflow must be counted");
                assert_eq!(
                    forwarded, 1,
                    "the first 5 records are buffered-then-flushed-via-sink (never returned to the caller); \
                     only the 6th, arriving AFTER `overflowed` was set, is forwarded directly"
                );
                // m6 (review-C8-r2.md): the global budget counter must
                // return to its starting value — every buffered-then-flushed
                // record was counted going in and must be uncounted coming
                // out, or a log-only overflow would leak budget forever.
                assert_eq!(
                    t.global_item_count(),
                    0,
                    "the global item counter must return to 0 once the overflowed root's buffer is flushed"
                );
                // A decision made AFTER a log-only overflow must still be
                // downgraded to a Link fallback — the SAME pre-existing
                // `GraftTable::decide` fallback a span-triggered overflow
                // already relies on; this proves the log side's `overflowed`
                // flag feeds that same mechanism.
                t.decide(root, Decision::Remote { trace_id: tid(99), span_id: sid(99), flags: TraceFlags::SAMPLED });
                let out = t.on_span_end(fake_root(root, sid(999)));
                assert!(
                    out.iter().any(|s| !s.links.links.is_empty()),
                    "a log-triggered overflow must downgrade a LATER-decided Remote grant to a LINK \
                     fallback too"
                );
            }

            /// Sharding: many concurrently-pending roots, deliberately
            /// chosen to land in different shards (`shard_for` keys on the
            /// trace id's low byte), all resolve independently and
            /// correctly — no cross-shard interference.
            #[test]
            fn sharded_roots_resolve_independently() {
                let t = test_table_with_limits(10, 10_000, 1_000, 100);
                let roots: Vec<TraceId> = (0..(SHARDS as u128 * 2)).map(tid).collect();
                for r in &roots {
                    assert!(t.start_root(*r));
                }
                assert_eq!(t.pending_root_count(), roots.len());
                for (i, r) in roots.iter().enumerate() {
                    if i % 2 == 0 {
                        t.decide(
                            *r,
                            Decision::Remote { trace_id: tid(9000 + i as u128), span_id: sid(9000 + i as u64), flags: TraceFlags::SAMPLED },
                        );
                    }
                }
                for (i, r) in roots.iter().enumerate() {
                    let root_span_id = sid(9990 + i as u64);
                    let out = t.on_span_end(fake_root(*r, root_span_id));
                    let root_span = out
                        .iter()
                        .find(|s| s.span_context.span_id() == root_span_id)
                        .expect("root present");
                    if i % 2 == 0 {
                        assert_eq!(root_span.span_context.trace_id(), tid(9000 + i as u128));
                        assert!(root_span.parent_span_is_remote);
                    } else {
                        assert_eq!(root_span.span_context.trace_id(), *r);
                        assert!(!root_span.parent_span_is_remote);
                    }
                }
                assert_eq!(t.pending_root_count(), 0);
            }
        }

        fn table() -> &'static GraftTable {
            static TABLE: OnceLock<GraftTable> = OnceLock::new();
            static SWEEPER: OnceLock<()> = OnceLock::new();
            let t = TABLE.get_or_init(GraftTable::new);
            SWEEPER.get_or_init(|| {
                let _ = std::thread::Builder::new().name("otel-graft-sweep".into()).spawn(|| loop {
                    std::thread::sleep(Duration::from_secs(30));
                    table().sweep_aged(ROOT_MAX_AGE);
                });
            });
            t
        }

        #[cfg(test)]
        fn test_table_with_limits(
            max_items_per_root: usize,
            global_item_budget: usize,
            max_roots: usize,
            tombstone_cap: usize,
        ) -> GraftTable {
            GraftTable::with_limits(max_items_per_root, global_item_budget, max_roots, tombstone_cap)
        }

        /// The trace id of the currently-entered `tracing` span's OTel
        /// context, if any.
        fn current_trace_id() -> Option<TraceId> {
            use tracing_opentelemetry::OpenTelemetrySpanExt as _;
            let cx = tracing::Span::current().context();
            let sc = cx.span().span_context().clone();
            sc.is_valid().then(|| sc.trace_id())
        }

        fn to_trace_id(hex: &str) -> TraceId {
            TraceId::from_hex(hex).unwrap_or(TraceId::INVALID)
        }

        fn to_span_id(hex: &str) -> SpanId {
            SpanId::from_hex(hex).unwrap_or(SpanId::INVALID)
        }

        /// Fix round 2 (ruling 1, review-C8-r2.md B1): the correlation
        /// line's exact text, as a PURE function of `decide`'s outcome —
        /// pinned directly by the unit tests below, independent of the
        /// tracing/log-format plumbing. It describes the AUTH-TIME
        /// decision, never the eventual export shape: `outcome` is the
        /// `Decision` [`GraftTable::decide`] actually recorded (`None` when
        /// the root was never tracked at all, live or in a unit test);
        /// `reason` is `Some` only when that decision is a `Link`
        /// DOWNGRADED from an attempted `Remote` grant because the root had
        /// already overflowed before this decision landed — `Budget` for a
        /// per-root/global item crossing, `Aged` for a root that outlived
        /// `ROOT_MAX_AGE` with no end yet — and is always `None` for an
        /// anonymous caller's own (never-downgraded) `Link` or a fresh
        /// `Remote` grant. A grant that only APPEARS to succeed here can
        /// still be downgraded LATER, after this line is written, by a
        /// post-decision overflow in `on_span_end`/`on_log_emit` — this
        /// function never claims otherwise.
        fn correlation_text(local: TraceId, remote: TraceId, outcome: Option<Decision>, reason: Option<OverflowReason>) -> String {
            match outcome {
                Some(Decision::Remote { .. }) => format!(
                    "trace {local} granted adoption under inbound trace {remote} (export falls back to a \
                     link if the per-root budget overflows)"
                ),
                Some(Decision::Link { .. }) if reason == Some(OverflowReason::Aged) => format!(
                    "trace {local} linked to (not adopted from) inbound trace {remote}: its root aged out \
                     (over {}s with no end) before this decision could take effect",
                    ROOT_MAX_AGE.as_secs()
                ),
                Some(Decision::Link { .. }) => format!(
                    "trace {local} linked to (not adopted from) inbound trace {remote}: its root already \
                     overflowed the graft table's per-root/global budget"
                ),
                _ => format!(
                    "trace {local} not grafted under inbound trace {remote}: its root is not tracked \
                     (never sampled/recorded, or the concurrent-root budget was full)"
                ),
            }
        }

        /// Fix round 2 (ruling 1, review-C8-r2.md): every correlation-line
        /// text, pinned by driving the PURE `correlation_text` function
        /// directly — no host process, no tracing subscriber, no timing.
        #[cfg(test)]
        mod correlation_text_tests {
            use super::*;

            fn tid(n: u128) -> TraceId {
                TraceId::from_bytes((n + 1).to_be_bytes())
            }

            fn sid(n: u64) -> SpanId {
                SpanId::from_bytes((n + 1).to_be_bytes())
            }

            const L: u128 = 1;
            const R: u128 = 2;

            #[test]
            fn remote_says_granted_adoption_never_adopted() {
                let msg = correlation_text(
                    tid(L),
                    tid(R),
                    Some(Decision::Remote { trace_id: tid(R), span_id: sid(1), flags: TraceFlags::SAMPLED }),
                    None,
                );
                assert!(
                    msg.contains("granted adoption"),
                    "a fresh Remote grant must say adoption was GRANTED (the auth-time decision), not that \
                     it already exported that way; got {msg:?}"
                );
                assert!(!msg.contains("adopted"), "must never claim the export already happened; got {msg:?}");
                assert!(
                    msg.contains("falls back to a link") && msg.contains("overflows"),
                    "must name the later downgrade condition; got {msg:?}"
                );
            }

            #[test]
            fn link_with_no_reason_or_budget_reason_blames_the_budget() {
                for reason in [None, Some(OverflowReason::Budget)] {
                    let msg = correlation_text(
                        tid(L),
                        tid(R),
                        Some(Decision::Link { trace_id: tid(R), span_id: sid(1), flags: TraceFlags::SAMPLED }),
                        reason,
                    );
                    assert!(
                        msg.contains("not adopted") && msg.contains("per-root/global budget"),
                        "reason={reason:?}: must blame the budget, not age; got {msg:?}"
                    );
                    assert!(!msg.contains("aged out"), "reason={reason:?}: must not blame age; got {msg:?}");
                }
            }

            #[test]
            fn link_with_aged_reason_blames_age_not_budget() {
                let msg = correlation_text(
                    tid(L),
                    tid(R),
                    Some(Decision::Link { trace_id: tid(R), span_id: sid(1), flags: TraceFlags::SAMPLED }),
                    Some(OverflowReason::Aged),
                );
                assert!(
                    msg.contains("not adopted") && msg.contains("aged out"),
                    "an age-out downgrade must blame AGE; got {msg:?}"
                );
                assert!(
                    msg.contains(&ROOT_MAX_AGE.as_secs().to_string()),
                    "must name the actual age bound, not a hand-typed number; got {msg:?}"
                );
                assert!(!msg.contains("budget"), "must not also blame the budget; got {msg:?}");
            }

            #[test]
            fn untracked_says_not_grafted() {
                let msg = correlation_text(tid(L), tid(R), None, None);
                assert!(
                    msg.contains("not grafted") && msg.contains("not tracked"),
                    "an untracked root (never started, or already ended) must say so; got {msg:?}"
                );
            }
        }

        /// D8's per-site call (ruling 3): `authenticated` decides parent
        /// (non-anonymous) vs. link (anonymous) — `tp` was already
        /// strictly parsed by [`super::super::parse_traceparent`], so
        /// nothing here re-validates it.
        pub(crate) fn decide(tp: InboundTraceparent, authenticated: bool) {
            let Some(local) = current_trace_id() else {
                return;
            };
            let remote_trace = to_trace_id(&tp.trace_id);
            let remote_span = to_span_id(&tp.span_id);
            if remote_trace == TraceId::INVALID || remote_span == SpanId::INVALID {
                return;
            }
            let flags = TraceFlags::new(tp.flags);
            if authenticated {
                // ADR-0100 C.8 ruling 5: a PRE-DECISION event (the local id
                // only) BEFORE the table is touched, then the correlation
                // event (both ids) right after — `resolved_display_trace_id`
                // makes the first show the local id and the second (and
                // everything after) show the grafted one. Both fire on the
                // DECLARED `facade::TARGET_GRAFT` (fix round 1, B1) — never
                // the module's default target — so pin 11's stderr fixture
                // can match the pre-decision line by target+message alone,
                // never by an incidental id collision with another crate's
                // own diagnostic (e.g. `opentelemetry_sdk`'s lazy
                // first-instrument notice, which also happens to carry a
                // `trace_id` field).
                tracing::debug!(target: facade::TARGET_GRAFT, local_trace_id = %local, "{}", facade::MSG_PRE_GRAFT_DECISION);
                let outcome =
                    table().decide(local, Decision::Remote { trace_id: remote_trace, span_id: remote_span, flags });
                // Ruling 7 (fix round 1), reworded ruling 1 (fix round 2):
                // the correlation line describes the AUTH-TIME decision,
                // truthfully, never the eventual export shape —
                // `correlation_text` is the single pinned source of its
                // wording; see its own doc comment for what each outcome
                // means.
                let (decision, reason) = match outcome {
                    Some((d, r)) => (Some(d), r),
                    None => (None, None),
                };
                tracing::debug!(
                    target: facade::TARGET_GRAFT,
                    local_trace_id = %local,
                    remote_trace_id = %remote_trace,
                    "{}",
                    correlation_text(local, remote_trace, decision, reason)
                );
            } else {
                table().decide(local, Decision::Link { trace_id: remote_trace, span_id: remote_span, flags });
            }
        }

        /// [`super::trace_id_of`]'s graft-aware read.
        pub(super) fn resolved_trace_id_for_display(local: TraceId) -> TraceId {
            table().resolved_display_trace_id(local)
        }

        /// ADR-0100 C.8 pin 10 — see [`super::super::new_async_root_linked_to_kickoff`].
        /// The link is added to the freshly-created span BEFORE it is ever
        /// entered (F1: `add_link`, like `set_parent`, is only ever visible
        /// to the sampler pre-start — this is exactly pin 10c's
        /// requirement), targeting the KICKOFF's own current local context
        /// (never its eventual grafted id — a later R2 finalize of the
        /// kickoff rewrites this SAME link via the tombstone mechanism, C.8a
        /// c2/c3).
        pub(crate) fn new_async_root_linked_to_kickoff() -> tracing::Span {
            use tracing_opentelemetry::OpenTelemetrySpanExt as _;
            let kickoff_cx = tracing::Span::current().context();
            let kickoff_sc = kickoff_cx.span().span_context().clone();
            let span = facade::async_continuation_span();
            if kickoff_sc.is_valid() {
                let link_sc = SpanContext::new(
                    kickoff_sc.trace_id(),
                    kickoff_sc.span_id(),
                    kickoff_sc.trace_flags(),
                    false,
                    TraceState::default(),
                );
                span.add_link(link_sc);
            }
            // Fix round 1, item 6 (review-C8.md check-list 4a): the
            // continuation is a NEW ROOT, never a child of the kickoff, so
            // `LogAppenderLayer::on_event`'s ancestor walk
            // (`ctx.event_scope`) finds no `http.server`/`restact.auth`
            // above it and its log records lose `http.route`/`enduser.id`.
            // Seed the new root's OWN `RouteSubjectExt` with whatever the
            // SAME walk would have found starting from the kickoff, so a
            // log record inside the continuation carries the identical
            // route/subject a log record inside the kickoff itself would.
            if let Some(ext) = current_route_subject_ext() {
                set_route_subject_ext(&span, ext);
            }
            span
        }

        /// Walks the CURRENT span's ancestor chain (self included, nearest
        /// first) merging every [`RouteSubjectExt`] field found — the exact
        /// same "nearest wins, stop once everything is filled" rule
        /// `LogAppenderLayer::on_event`'s own walk uses — so this reads
        /// precisely what an event fired directly under the current span
        /// would see. `None` outside any span, or if the base
        /// `tracing_subscriber::registry::Registry` subscriber (what
        /// `telemetry::init` always builds on) cannot be reached through
        /// the active dispatcher.
        fn current_route_subject_ext() -> Option<RouteSubjectExt> {
            let id = tracing::Span::current().id()?;
            tracing::dispatcher::get_default(|dispatch| {
                let registry = dispatch.downcast_ref::<Registry>()?;
                let span = registry.span(&id)?;
                let mut merged = RouteSubjectExt::default();
                for s in span.scope() {
                    let ext = s.extensions();
                    if let Some(rs) = ext.get::<RouteSubjectExt>() {
                        if merged.http_route.is_none() {
                            merged.http_route = rs.http_route.clone();
                        }
                        if merged.verb_route.is_none() {
                            merged.verb_route = rs.verb_route.clone();
                        }
                        if merged.enduser_id.is_none() {
                            merged.enduser_id = rs.enduser_id.clone();
                        }
                        if merged.auth_actor.is_none() {
                            merged.auth_actor = rs.auth_actor.clone();
                        }
                        if merged.auth_grant_id.is_none() {
                            merged.auth_grant_id = rs.auth_grant_id.clone();
                        }
                    }
                    if merged.http_route.is_some() && merged.verb_route.is_some() && merged.enduser_id.is_some() {
                        break;
                    }
                }
                Some(merged)
            })
        }

        /// Writes `ext` onto `span`'s OWN extensions — used only to seed
        /// the async continuation's new root (above) with the kickoff's
        /// merged [`RouteSubjectExt`], since it is a new root with no
        /// ancestors of its own for `on_event`'s walk to find anything on.
        /// Fix round 2 (m1, review-C8-r2.md): `ExtensionsMut::insert` PANICS
        /// if the type is already present (tracing-subscriber 0.3.23,
        /// `extensions.rs:84-87`) — safe today because this is only ever
        /// called once, immediately after the continuation span is minted,
        /// but replace-or-merge like the other four `extensions_mut` call
        /// sites in this file so a second call is a harmless overwrite, not
        /// a panic.
        fn set_route_subject_ext(span: &tracing::Span, ext: RouteSubjectExt) {
            let Some(id) = span.id() else { return };
            let mut ext = Some(ext);
            tracing::dispatcher::get_default(|dispatch| {
                if let Some(registry) = dispatch.downcast_ref::<Registry>() {
                    if let Some(span_ref) = registry.span(&id) {
                        if let Some(ext) = ext.take() {
                            let mut extensions = span_ref.extensions_mut();
                            if let Some(existing) = extensions.get_mut::<RouteSubjectExt>() {
                                *existing = ext;
                            } else {
                                extensions.insert(ext);
                            }
                        }
                    }
                }
            });
        }

        #[cfg(test)]
        fn route_subject_ext_of(span: &tracing::Span) -> Option<RouteSubjectExt> {
            let id = span.id()?;
            tracing::dispatcher::get_default(|dispatch| {
                let registry = dispatch.downcast_ref::<Registry>()?;
                let span_ref = registry.span(&id)?;
                let ext = span_ref.extensions();
                ext.get::<RouteSubjectExt>().cloned()
            })
        }

        /// Fix round 1, item 6: the async continuation's new root must
        /// carry the kickoff's `RouteSubjectExt`, in process — a live-host
        /// pin would depend on SOME log event happening to fire inside the
        /// continuation's own execution (none does on the happy path today,
        /// which is itself unrelated to this mechanism), where this test
        /// drives the exact function the mechanism lives in directly.
        #[cfg(test)]
        mod route_subject_ext_tests {
            use super::*;

            #[test]
            fn continuation_root_inherits_the_kickoffs_route_subject_ext() {
                let registry = tracing_subscriber::registry();
                tracing::subscriber::with_default(registry, || {
                    let kickoff = tracing::info_span!("fake_kickoff");
                    let _entered = kickoff.enter();
                    set_route_subject_ext(
                        &tracing::Span::current(),
                        RouteSubjectExt {
                            http_route: Some("/v1/{*path}".to_string()),
                            verb_route: Some("c8pinten/a:spin".to_string()),
                            enduser_id: Some("subject-x".to_string()),
                            auth_actor: Some("actor-x".to_string()),
                            auth_grant_id: Some("grant-x".to_string()),
                        },
                    );
                    let cont = new_async_root_linked_to_kickoff();
                    let got = route_subject_ext_of(&cont)
                        .expect("the continuation's new root must carry a copied RouteSubjectExt");
                    assert_eq!(got.http_route.as_deref(), Some("/v1/{*path}"));
                    assert_eq!(got.verb_route.as_deref(), Some("c8pinten/a:spin"));
                    assert_eq!(got.enduser_id.as_deref(), Some("subject-x"));
                    // ADR-0109 D9: the delegated actor and grant id are carried too.
                    assert_eq!(got.auth_actor.as_deref(), Some("actor-x"));
                    assert_eq!(got.auth_grant_id.as_deref(), Some("grant-x"));
                });
            }

            /// The merge walks ancestors nearest-first and never overwrites
            /// a field already found — mirroring `on_event`'s own rule —
            /// so a `verb_route` set on a CHILD of the kickoff (the shape
            /// `on_new_span` actually uses: `restact.invoke`, a descendant
            /// of `http.server`) is still found by the walk that seeds the
            /// continuation.
            #[test]
            fn the_walk_reaches_a_field_set_on_an_ancestor_further_up() {
                let registry = tracing_subscriber::registry();
                tracing::subscriber::with_default(registry, || {
                    let root = tracing::info_span!("fake_http_server");
                    let _r = root.enter();
                    set_route_subject_ext(
                        &tracing::Span::current(),
                        RouteSubjectExt { http_route: Some("/v1/{*path}".to_string()), ..Default::default() },
                    );
                    let child = tracing::info_span!("fake_invoke");
                    let _c = child.enter();
                    set_route_subject_ext(
                        &tracing::Span::current(),
                        RouteSubjectExt { verb_route: Some("c8pinten/a:spin".to_string()), ..Default::default() },
                    );
                    let cont = new_async_root_linked_to_kickoff();
                    let got = route_subject_ext_of(&cont)
                        .expect("the continuation's new root must carry a copied RouteSubjectExt");
                    assert_eq!(got.http_route.as_deref(), Some("/v1/{*path}"));
                    assert_eq!(got.verb_route.as_deref(), Some("c8pinten/a:spin"));
                });
            }

            /// Fix round 2 (m1, review-C8-r2.md): calling
            /// `set_route_subject_ext` twice on the SAME span must not
            /// panic (the raw `ExtensionsMut::insert` it used to call does,
            /// once the type is already present) — the second call replaces
            /// the first's value entirely.
            #[test]
            fn setting_it_twice_on_the_same_span_replaces_rather_than_panics() {
                let registry = tracing_subscriber::registry();
                tracing::subscriber::with_default(registry, || {
                    let span = tracing::info_span!("fake_span");
                    set_route_subject_ext(
                        &span,
                        RouteSubjectExt { http_route: Some("/v1/first".to_string()), ..Default::default() },
                    );
                    set_route_subject_ext(
                        &span,
                        RouteSubjectExt { http_route: Some("/v1/second".to_string()), ..Default::default() },
                    );
                    let got = route_subject_ext_of(&span).expect("the second call must still leave a value");
                    assert_eq!(
                        got.http_route.as_deref(),
                        Some("/v1/second"),
                        "the second call must replace the first's value, not panic or be ignored"
                    );
                });
            }
        }

        /// R2's local-link sampling boost (D8: "or sampled when a LOCAL
        /// (`!is_remote`) sampled link is present at start") wrapping
        /// whichever base [`Sampler`] `OTEL_TRACES_SAMPLER`/`_ARG` resolved
        /// to. The base samplers this host ever builds
        /// (`AlwaysOn`/`AlwaysOff`/`TraceIdRatioBased`) all decide purely
        /// from `trace_id` — never `parent_context` — so a remote parent
        /// context (never attached to the ambient OTel context by this
        /// host in the first place — R2 grafts at EXPORT, never earlier)
        /// could not influence the ratio even without this wrapper; this
        /// wrapper only ever WIDENS sampling, for a link this host itself
        /// added (D8 (x)/pin 10c).
        #[derive(Clone, Debug)]
        pub(super) struct RestactSampler {
            inner: Sampler,
        }

        impl RestactSampler {
            pub(super) fn new(inner: Sampler) -> Self {
                Self { inner }
            }
        }

        impl ShouldSample for RestactSampler {
            fn should_sample(
                &self,
                parent_context: Option<&Context>,
                trace_id: TraceId,
                name: &str,
                span_kind: &SpanKind,
                attributes: &[KeyValue],
                links: &[Link],
            ) -> SamplingResult {
                let local_sampled_link = links
                    .iter()
                    .any(|l| !l.span_context.is_remote() && l.span_context.is_sampled());
                if local_sampled_link {
                    return SamplingResult {
                        decision: SamplingDecision::RecordAndSample,
                        attributes: Vec::new(),
                        trace_state: parent_context
                            .map(|c| c.span().span_context().trace_state().clone())
                            .unwrap_or_default(),
                    };
                }
                self.inner.should_sample(parent_context, trace_id, name, span_kind, attributes, links)
            }
        }

        /// ADR-0100 C.8 rulings 1/2: the local sampler, resolved from
        /// `OTEL_TRACES_SAMPLER`/`_ARG` — called ONLY while building an
        /// EXPORTING host's provider (ruling 2: a build with no exporter
        /// never reaches this at all). Returns the sampler AND the ratio
        /// the boot line prints (`f64` `Debug` form).
        pub(super) fn resolve_sampler() -> Result<(Sampler, f64), TelemetryError> {
            resolve_sampler_from(
                std::env::var("OTEL_TRACES_SAMPLER").ok().as_deref(),
                std::env::var("OTEL_TRACES_SAMPLER_ARG").ok().as_deref(),
            )
        }

        /// The pure decision core of [`resolve_sampler`] — split out (fix
        /// round 1, S1) so the Round-2 unit gaps ruling 1 asked for
        /// (traceidratio with the ARG unset; the ARG set with
        /// always_on/always_off; an empty ARG) can be pinned directly,
        /// without mutating process env (this crate's `--lib` tests share
        /// one process and may run in parallel; an env-var test would race
        /// every other one reading `OTEL_TRACES_SAMPLER*`).
        fn resolve_sampler_from(sampler: Option<&str>, arg: Option<&str>) -> Result<(Sampler, f64), TelemetryError> {
            let raw = sampler.filter(|v| !v.trim().is_empty());
            match raw.map(str::trim) {
                None => Ok((Sampler::TraceIdRatioBased(1.0), 1.0)),
                Some("always_on") => Ok((Sampler::AlwaysOn, 1.0)),
                Some("always_off") => Ok((Sampler::AlwaysOff, 0.0)),
                Some("traceidratio") => {
                    let ratio = parse_sampler_arg_from(arg)?;
                    Ok((Sampler::TraceIdRatioBased(ratio), ratio))
                }
                Some(_) => Err(TelemetryError::Sampler),
            }
        }

        fn parse_sampler_arg_from(arg: Option<&str>) -> Result<f64, TelemetryError> {
            let raw = arg.filter(|v| !v.trim().is_empty());
            let Some(raw) = raw else {
                return Ok(1.0);
            };
            match raw.trim().parse::<f64>() {
                Ok(v) if v.is_finite() && (0.0..=1.0).contains(&v) => Ok(v),
                _ => Err(TelemetryError::SamplerArg),
            }
        }

        /// ADR-0100 C.8 ruling 1's last bullet, dropped in the original
        /// round (S1, review-C8.md) — the behaviour was always correct
        /// (confirmed live by the reviewer's own boot probes); only the
        /// pins were missing.
        #[cfg(test)]
        mod sampler_unit_tests {
            use super::*;

            #[test]
            fn traceidratio_with_arg_unset_defaults_to_1() {
                assert_eq!(parse_sampler_arg_from(None).unwrap(), 1.0);
                let (sampler, ratio) = resolve_sampler_from(Some("traceidratio"), None).unwrap();
                assert_eq!(ratio, 1.0);
                assert!(matches!(sampler, Sampler::TraceIdRatioBased(r) if r == 1.0));
            }

            #[test]
            fn arg_is_ignored_for_always_on_and_always_off() {
                let (sampler, ratio) = resolve_sampler_from(Some("always_on"), Some("not-a-number")).unwrap();
                assert!(matches!(sampler, Sampler::AlwaysOn));
                assert_eq!(ratio, 1.0);
                let (sampler, ratio) = resolve_sampler_from(Some("always_off"), Some("2.5")).unwrap();
                assert!(matches!(sampler, Sampler::AlwaysOff));
                assert_eq!(ratio, 0.0);
            }

            #[test]
            fn an_empty_arg_counts_as_unset() {
                assert_eq!(parse_sampler_arg_from(Some("")).unwrap(), 1.0);
                assert_eq!(parse_sampler_arg_from(Some("   ")).unwrap(), 1.0);
                let (_, ratio) = resolve_sampler_from(Some("traceidratio"), Some("")).unwrap();
                assert_eq!(ratio, 1.0);
            }
        }

        /// ADR-0100 C.8 (D8's `SpanProcessor`/`SpanProcessor` pair, R2):
        /// wraps the real batch processor `P`, deciding at `on_start`
        /// whether a span is a candidate root (`http.server`, no parent)
        /// and at `on_end` running the whole state machine above.
        #[derive(Debug)]
        pub(super) struct GraftProcessor<P> {
            inner: P,
        }

        impl<P: SpanProcessor> GraftProcessor<P> {
            pub(super) fn new(inner: P) -> Self {
                Self { inner }
            }
        }

        impl<P: SpanProcessor> SpanProcessor for GraftProcessor<P> {
            fn on_start(&self, span: &mut SdkSpan, _cx: &Context) {
                use opentelemetry::trace::Span as _;
                if let Some(data) = span.exported_data() {
                    if data.name == facade::SPAN_HTTP_SERVER && data.parent_span_id == SpanId::INVALID {
                        table().start_root(span.span_context().trace_id());
                    }
                }
            }

            fn on_end(&self, sd: SpanData) {
                for out in table().on_span_end(sd) {
                    self.inner.on_end(out);
                }
                // Ruling 5b/5c: anything the background age sweep queued
                // since the last call rides out on the NEXT real span end —
                // this is the only path back to the real exporter it has.
                for out in table().drain_aged_span_flush() {
                    self.inner.on_end(out);
                }
            }

            fn force_flush(&self) -> opentelemetry_sdk::error::OTelSdkResult {
                for out in table().drain_aged_span_flush() {
                    self.inner.on_end(out);
                }
                self.inner.force_flush()
            }

            fn shutdown_with_timeout(&self, timeout: Duration) -> opentelemetry_sdk::error::OTelSdkResult {
                for out in table().drain_aged_span_flush() {
                    self.inner.on_end(out);
                }
                self.inner.shutdown_with_timeout(timeout)
            }

            fn set_resource(&mut self, resource: &Resource) {
                self.inner.set_resource(resource);
            }
        }

        /// The log-side counterpart: `emit` decides whether `data` goes
        /// straight to `inner` or gets buffered inside the SAME
        /// [`GraftTable`] the span side uses, keyed by the record's own
        /// trace context.
        #[derive(Debug)]
        pub(super) struct GraftLogProcessor<P> {
            inner: std::sync::Arc<P>,
        }

        impl<P: LogProcessor + 'static> GraftLogProcessor<P> {
            /// The provider's `Resource` is applied to `inner` HERE, before
            /// it is wrapped: `LogProcessor::set_resource` takes `&mut
            /// self`, but `inner` is immediately shared (`Arc`) with the
            /// graft sink closure, so the provider's own `set_resource`
            /// call on this wrapper could not reach it (the default is a
            /// no-op, which shipped log exports with an empty resource —
            /// `unknown_service` in a backend). Setting it on the sole
            /// owner first means the direct path and the sink-buffered path
            /// export through the SAME already-resourced processor.
            pub(super) fn new(mut inner: P, resource: &Resource) -> Self {
                inner.set_resource(resource);
                let inner = std::sync::Arc::new(inner);
                let sink = inner.clone();
                table().set_log_sink(move |mut rec, scope| {
                    sink.emit(&mut rec, &scope);
                });
                Self { inner }
            }
        }

        impl<P: LogProcessor> LogProcessor for GraftLogProcessor<P> {
            fn emit(&self, data: &mut SdkLogRecord, instrumentation: &InstrumentationScope) {
                if table().on_log_emit(data, instrumentation) {
                    self.inner.emit(data, instrumentation);
                }
            }

            fn force_flush(&self) -> opentelemetry_sdk::error::OTelSdkResult {
                self.inner.force_flush()
            }

            fn shutdown_with_timeout(&self, timeout: Duration) -> opentelemetry_sdk::error::OTelSdkResult {
                self.inner.shutdown_with_timeout(timeout)
            }
        }

        /// ADR-0100 C.8 (D9): a tracer that assigns real ids but is wired
        /// to NO span processor at all — nothing it produces is ever held
        /// or exported. Built once per `RESTACT_WORKER` child (never in the
        /// parent) purely so the worker's own spans get a trace id for
        /// stderr correlation.
        pub(crate) fn worker_tracer() -> SdkTracer {
            use opentelemetry::trace::TracerProvider as _;
            SdkTracerProvider::builder()
                .with_sampler(Sampler::AlwaysOn)
                .build()
                .tracer("restactd")
        }

        /// The `TRACEPARENT` a `RESTACT_WORKER` child inherited, parsed
        /// ONCE (a worker never re-execs itself). `None` for an absent or
        /// malformed value (pin 9b: ignored, not an error) — carries both
        /// the raw string ([`super::super::outbound_traceparent`]'s
        /// server-side worker-branch return value must be byte-identical
        /// to what the parent set) and the parsed [`Context`] (to seed the
        /// worker's own root span's parent, D9).
        fn worker_inherited() -> &'static Option<(String, Context)> {
            static INHERITED: OnceLock<Option<(String, Context)>> = OnceLock::new();
            INHERITED.get_or_init(|| {
                let raw = std::env::var("TRACEPARENT").ok()?;
                let tp = super::super::parse_traceparent(&raw)?;
                let sc = SpanContext::new(
                    to_trace_id(&tp.trace_id),
                    to_span_id(&tp.span_id),
                    TraceFlags::new(tp.flags),
                    true,
                    TraceState::default(),
                );
                Some((raw, Context::new().with_remote_span_context(sc)))
            })
        }

        /// ADR-0100 C.8 §6-7: inside a `RESTACT_WORKER` child, returns
        /// exactly the inherited `TRACEPARENT` (the parent already built it
        /// correctly) — `None` when it was absent or malformed. In the
        /// PARENT process (building a worker's `Command`, or an embedder's
        /// own trusted-hop code, D.11), returns the CURRENT request's
        /// context after the R2 graft decision: the inbound trace id for an
        /// adopted parent, else the local one — never a link's target
        /// (D7: a link is not adoption).
        pub(crate) fn outbound_traceparent() -> Option<String> {
            if super::super::is_worker() {
                return worker_inherited().as_ref().map(|(raw, _)| raw.clone());
            }
            use tracing_opentelemetry::OpenTelemetrySpanExt as _;
            let cx = tracing::Span::current().context();
            let sc = cx.span().span_context().clone();
            if !sc.is_valid() {
                return None;
            }
            let trace_id = table().resolved_display_trace_id(sc.trace_id());
            let flags = if sc.is_sampled() { 1u8 } else { 0u8 };
            Some(format!("00-{trace_id}-{}-{flags:02x}", sc.span_id()))
        }

        /// Entered once at the start of a worker's request handling
        /// (D9) — seeds the span's parent from the inherited
        /// `TRACEPARENT` (F1: `set_parent` works before the span is ever
        /// entered) when one validated; otherwise the span starts a fresh,
        /// ordinary local trace.
        pub(crate) fn enter_worker_root() -> Option<tracing::span::EnteredSpan> {
            use tracing_opentelemetry::OpenTelemetrySpanExt as _;
            let span = facade::worker_root_span();
            if let Some((_, cx)) = worker_inherited() {
                let _ = span.set_parent(cx.clone());
            }
            Some(span.entered())
        }
    }

    /// ADR-0100 D12: the exporter's own request timeout, set
    /// programmatically so no `OTEL_EXPORTER_OTLP_TIMEOUT` read decides it.
    const EXPORT_TIMEOUT: Duration = Duration::from_secs(10);
    /// ADR-0100 D12: flush + shutdown together never hold the exit
    /// longer than this — a hung collector included.
    const SHUTDOWN_BOUND: Duration = Duration::from_secs(2);
    /// D3: the boot-time `force_flush` behind `export=` is bounded the same.
    const BOOT_FLUSH_BOUND: Duration = Duration::from_secs(2);

    const ENDPOINT: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";
    const TRACES_ENDPOINT: &str = "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT";
    const METRICS_ENDPOINT: &str = "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT";
    const LOGS_ENDPOINT: &str = "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT";
    /// Plan F3: otlp 0.33's `build_client` merges these into every request
    /// from the environment, unconditionally.
    const HEADER_VARS: [&str; 4] = [
        "OTEL_EXPORTER_OTLP_HEADERS",
        "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
        "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
        "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
    ];

    /// The OTLP client-TLS variables the SDK would read (or an operator would
    /// expect honoured) that this host does NOT support: refused at boot when
    /// non-empty, like `HEADER_VARS`.
    const CERTIFICATE_VARS: [&str; 12] = [
        "OTEL_EXPORTER_OTLP_CERTIFICATE",
        "OTEL_EXPORTER_OTLP_TRACES_CERTIFICATE",
        "OTEL_EXPORTER_OTLP_METRICS_CERTIFICATE",
        "OTEL_EXPORTER_OTLP_LOGS_CERTIFICATE",
        "OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE",
        "OTEL_EXPORTER_OTLP_TRACES_CLIENT_CERTIFICATE",
        "OTEL_EXPORTER_OTLP_METRICS_CLIENT_CERTIFICATE",
        "OTEL_EXPORTER_OTLP_LOGS_CLIENT_CERTIFICATE",
        "OTEL_EXPORTER_OTLP_CLIENT_KEY",
        "OTEL_EXPORTER_OTLP_TRACES_CLIENT_KEY",
        "OTEL_EXPORTER_OTLP_METRICS_CLIENT_KEY",
        "OTEL_EXPORTER_OTLP_LOGS_CLIENT_KEY",
    ];

    /// The one subscriber this process installed, kept so the stderr JSON
    /// formatter can resolve a span's OTel context. A nested `get_default`
    /// inside an event's own dispatch cannot be relied on to return the real
    /// subscriber, so the formatter reads this instead.
    static DISPATCH: OnceLock<tracing::Dispatch> = OnceLock::new();

    pub(super) fn remember_dispatch(dispatch: tracing::Dispatch) {
        let _ = DISPATCH.set(dispatch);
    }

    /// The OTel trace id of span `id`, as 32 lowercase hex, when this
    /// process's subscriber carries the trace layer and the span has a
    /// valid context; `None` otherwise (the JSON line then keeps `""`).
    pub(super) fn trace_id_of(id: &tracing::span::Id) -> Option<String> {
        let dispatch = DISPATCH.get()?;
        let cx = tracing_opentelemetry::get_otel_context(id, dispatch)?;
        let span = cx.span();
        let sc = span.span_context();
        if !sc.is_valid() {
            return None;
        }
        // ADR-0100 C.8 pin 11: the LIVE span context is never mutated (only
        // the exported copy is, in `GraftProcessor::on_end`, once the span
        // actually ends) — so a line printed before a graft decision is
        // known naturally reads the local id, and one printed after reads
        // the resolved one, simply by consulting the SAME table the export
        // path uses.
        Some(graft::resolved_trace_id_for_display(sc.trace_id()).to_string())
    }

    /// The trace layer (plan F2): SPANS ONLY — events never become span
    /// events (a second body route) — with every enrichment switch off, and
    /// the D4 `export_filter` target allowlist applied per-layer, so only
    /// this crate's facade spans ever reach the exporter.
    pub(super) fn trace_layer<S>(tracer: SdkTracer) -> impl Layer<S>
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        let spans_only =
            tracing_subscriber::filter::filter_fn(|meta: &tracing::Metadata<'_>| meta.is_span());
        tracing_opentelemetry::layer()
            .with_tracer(tracer)
            .with_location(false)
            .with_threads(false)
            .with_tracked_inactivity(false)
            .with_level(false)
            .with_target(false)
            .with_error_fields_to_exceptions(false)
            .with_error_events_to_exceptions(false)
            .with_error_records_to_exceptions(false)
            .with_error_events_to_status(false)
            // ADR-0100 C.10 (C10-dec-1): the fixed INFO ceiling, wholly
            // independent of `RESTACT_LOG` — see `export_filter`'s doc
            // comment for why this is a SEPARATE combinator rather than a
            // level check inside `export_filter` itself. A no-op today
            // (every facade span is `info_span!`), kept for the same
            // "fixed, not `RESTACT_LOG`-derived" verbosity ceiling D3(iv)/D4
            // give the log layer below.
            .with_filter(export_filter().and(spans_only).and(tracing_subscriber::filter::LevelFilter::INFO))
    }

    /// Plan F4: a programmatic endpoint is used verbatim by the SDK, so the
    /// signal path is appended HERE to the generic base URL, as a path
    /// segment (no `//`, a base path kept); a per-signal variable is used
    /// verbatim. Returns the endpoint and the variable it came from.
    fn signal_endpoint(
        per_signal_var: &'static str,
        path: &str,
    ) -> Option<(String, &'static str)> {
        if let Some(v) = super::env_nonempty(per_signal_var) {
            return Some((v.trim().to_string(), per_signal_var));
        }
        let base = super::env_nonempty(ENDPOINT)?;
        let base = base.trim().trim_end_matches('/');
        Some((format!("{base}{path}"), ENDPOINT))
    }

    /// True when `url` starts with `https://` (ASCII case-insensitive).
    fn is_https(url: &str) -> bool {
        url.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    }

    /// Give a plaintext (`http://`) signal its OWN HTTP client, built with
    /// zero TLS roots (`tls_certs_only(Vec::new())`): reqwest then never
    /// constructs the platform verifier, so an `http://` endpoint boots on a
    /// host with no CA trust store exactly as before TLS existed (PR #161
    /// review B1), and any `https` hop such as a redirect fails closed. There
    /// is no skip-verify. An `https://` signal keeps the SDK-built client
    /// (platform verifier, system roots). Built on a plain thread, as the SDK
    /// does, because `reqwest::blocking` panics inside a tokio context.
    fn with_scheme_client<B: opentelemetry_otlp::WithHttpConfig>(
        builder: B,
        endpoint: &str,
    ) -> Result<B, ()> {
        if is_https(endpoint) {
            return Ok(builder);
        }
        let client = std::thread::Builder::new()
            .spawn(|| {
                reqwest::blocking::Client::builder()
                    .timeout(EXPORT_TIMEOUT)
                    .tls_certs_only(Vec::new())
                    .build()
            })
            .map_err(|_| ())?
            .join()
            .map_err(|_| ())?
            .map_err(|_| ())?;
        Ok(builder.with_http_client(client))
    }

    /// The build-failure error for `endpoint`'s scheme and the SDK's failure
    /// kind. An `InvalidConfiguration` (a malformed endpoint URL, a bad header)
    /// is a plain exporter failure whatever the scheme: blaming the trust
    /// store for a typo'd `https://` URL would send the operator the wrong
    /// way. Only an `https://` `InternalFailure` (the HTTP client could not be
    /// built, i.e. the system trust store is unusable) is a trust-store error.
    fn exporter_error(
        endpoint: &str,
        err: &opentelemetry_otlp::ExporterBuildError,
        signal: &'static str,
        var: &'static str,
    ) -> TelemetryError {
        if is_https(endpoint)
            && !matches!(
                err,
                opentelemetry_otlp::ExporterBuildError::InvalidConfiguration(_)
            )
        {
            TelemetryError::TrustStore { signal, var }
        } else {
            TelemetryError::Exporter { signal, var }
        }
    }

    /// True when `url` starts with the `http://` or `https://` scheme (ASCII
    /// case-insensitive, per RFC 3986 §3.1).
    fn is_http_or_https_scheme(url: &str) -> bool {
        url.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://"))
            || url.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    }

    /// Install `ring` as the process-wide rustls provider. reqwest (built
    /// with `rustls-no-provider`, so that no second provider such as aws-lc
    /// is compiled) panics at client build without one -- for an `http://`
    /// endpoint too. `ring` is the provider the host already links via
    /// `ureq`. Idempotent: `Err` means a provider is already installed,
    /// which is fine.
    fn install_tls_provider() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }

    /// True when `url`'s authority carries userinfo. Conservative on
    /// purpose: ANY `@` before the first `/`, `?` or `#` after the scheme
    /// separator (or anywhere before them in a scheme-less value) refuses.
    fn has_userinfo(url: &str) -> bool {
        let rest = url.split_once("://").map_or(url, |(_, r)| r);
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        rest[..end].contains('@')
    }

    /// ADR-0100 D5 (C.9): the ONE meter-provider builder — the host's
    /// exporting provider (`Exporting::build`) and the in-memory
    /// [`super::metrics_probe`] must both start from it, so a pin driven
    /// through the probe exercises the view set the host really uses
    /// (`adr0100_c9_view.rs` pins that `SdkMeterProvider::builder()` is
    /// spelled exactly once in this file).
    ///
    /// D5: an explicit `attribute_keys` allowlist plus
    /// `cardinality_limit(500)`, on exactly the three named instruments and
    /// no others — the list is enumerated here, in the record, because views
    /// match by instrument name: an instrument added later with no view
    /// silently degrades to the SDK's own default (2000), never to
    /// unbounded, but not to this bound either. `facade::metrics` owns the
    /// three name consts and each instrument's allowed-key list (D5's
    /// per-row transcription), so this function names no `restact`-prefixed
    /// literal itself.
    pub(super) fn meter_provider_builder() -> opentelemetry_sdk::metrics::MeterProviderBuilder {
        use opentelemetry_sdk::metrics::{Aggregation, Instrument, Stream};

        SdkMeterProvider::builder().with_view(|i: &Instrument| {
            let allowed = facade::view_allowed_keys(i.name());
            let spec = facade::histogram_spec(i.name());
            if allowed.is_none() && spec.is_none() {
                return None;
            }
            let mut stream = Stream::builder();
            if let Some(keys) = allowed {
                stream = stream
                    .with_allowed_attribute_keys(keys.iter().copied().map(opentelemetry::Key::from))
                    .with_cardinality_limit(facade::VIEW_CARDINALITY_LIMIT);
            }
            // Follow-up (2026-09-29): a unit and explicit boundaries on every
            // histogram (the SDK default is fitted to milliseconds).
            if let Some((unit, boundaries)) = spec {
                stream = stream.with_unit(unit).with_aggregation(Aggregation::ExplicitBucketHistogram {
                    boundaries: boundaries.to_vec(),
                    record_min_max: true,
                });
            }
            stream.build().ok()
        })
    }

    /// The providers this process exports through, plus the boot line.
    #[derive(Debug)]
    pub(super) struct Exporting {
        tracer_provider: Option<SdkTracerProvider>,
        meter_provider: Option<SdkMeterProvider>,
        log_provider: Option<SdkLoggerProvider>,
        boot_line: String,
    }

    impl Exporting {
        /// The boot refusals, then the providers. Called only when D2 has
        /// already admitted an exporter (endpoint set, not disabled, not a
        /// worker).
        pub(super) fn build(config: &TelemetryConfig) -> Result<Self, TelemetryError> {
            // ADR-0100 C.8 ruling 1/2: the sampler is resolved and validated
            // BEFORE any provider is built — only an EXPORTING host (this
            // function is only ever called when D2 has already admitted one)
            // refuses a bad value; a build with no exporter never reaches
            // here at all (pin 1d).
            let (sampler, ratio) = graft::resolve_sampler()?;
            // F3 / ruling §6-2: refuse before ANY builder runs, so the
            // headers are never read into a request.
            for var in HEADER_VARS {
                if std::env::var_os(var).is_some() {
                    return Err(TelemetryError::HeadersSet(var));
                }
            }
            // N2 (PR #161 review): the client-TLS variables are never read, so
            // a non-empty one is refused rather than silently ignored.
            for var in CERTIFICATE_VARS {
                if super::env_nonempty(var).is_some() {
                    return Err(TelemetryError::CertificateVarSet(var));
                }
            }
            for var in [ENDPOINT, TRACES_ENDPOINT, METRICS_ENDPOINT, LOGS_ENDPOINT] {
                let Some(v) = super::env_nonempty(var) else {
                    continue;
                };
                if has_userinfo(&v) {
                    return Err(TelemetryError::EndpointUserinfo(var));
                }
                // C.7a review M-2 (orchestrator ruling): a query string or
                // fragment can carry a token too, `redact_url` would not strip
                // it, and F4's path append would land after it — refused
                // like userinfo, naming the variable only.
                if v.contains(['?', '#']) {
                    return Err(TelemetryError::EndpointQuery(var));
                }
                // Follow-up (2026-09-29), amended 2026-09-30: only `http://`
                // and `https://` are exporter endpoints (TLS is the optional
                // `https://`); anything else would export nothing while the
                // boot line said `export=ok`. Refused, naming the variable
                // only. Judged on the TRIMMED value, exactly as
                // `signal_endpoint` hands it to the SDK (`env_nonempty` does
                // not trim).
                if !is_http_or_https_scheme(v.trim()) {
                    return Err(TelemetryError::EndpointScheme(var));
                }
            }

            // Before any exporter builds its HTTP client (see the fn's note).
            install_tls_provider();

            // `OTEL_SERVICE_NAME` / `OTEL_RESOURCE_ATTRIBUTES` are honoured
            // through the SDK's default resource detectors.
            let resource = opentelemetry_sdk::Resource::builder().build();

            let tracer_provider = match signal_endpoint(TRACES_ENDPOINT, "/v1/traces") {
                Some((endpoint, var)) => {
                    let builder = opentelemetry_otlp::SpanExporter::builder()
                        .with_http()
                        .with_protocol(Protocol::HttpJson)
                        .with_endpoint(endpoint.clone())
                        .with_timeout(EXPORT_TIMEOUT);
                    let exporter = with_scheme_client(builder, &endpoint)
                        .map_err(|()| TelemetryError::Exporter { signal: "traces", var })?
                        .build()
                        .map_err(|e| exporter_error(&endpoint, &e, "traces", var))?;
                    // ADR-0100 C.8 (D8): the local ratio sampler, wrapped by
                    // R2's graft processor (buffers a pending root's spans
                    // until its parent/link decision is known, then rewrites
                    // trace ids at export — `set_parent` cannot be used
                    // post-start, F1) and the local-link sampling boost
                    // (pin 10c).
                    let graft_span_processor =
                        graft::GraftProcessor::new(BatchSpanProcessor::builder(exporter).build());
                    let provider = SdkTracerProvider::builder()
                        .with_span_processor(graft_span_processor)
                        .with_sampler(graft::RestactSampler::new(sampler))
                        .with_resource(resource.clone())
                        .build();
                    Some(provider)
                }
                None => None,
            };
            let meter_provider = match signal_endpoint(METRICS_ENDPOINT, "/v1/metrics") {
                Some((endpoint, var)) => {
                    let builder = opentelemetry_otlp::MetricExporter::builder()
                        .with_http()
                        .with_protocol(Protocol::HttpJson)
                        .with_endpoint(endpoint.clone())
                        .with_timeout(EXPORT_TIMEOUT);
                    let exporter = with_scheme_client(builder, &endpoint)
                        .map_err(|()| TelemetryError::Exporter { signal: "metrics", var })?
                        .build()
                        .map_err(|e| exporter_error(&endpoint, &e, "metrics", var))?;
                    let provider = meter_provider_builder()
                        .with_periodic_exporter(exporter)
                        .with_resource(resource.clone())
                        .build();
                    opentelemetry::global::set_meter_provider(provider.clone());
                    Some(provider)
                }
                None => None,
            };
            // ADR-0100 ruling 9 (C.7b): the log signal — a batch processor
            // over the hand-written appender's own records (never
            // `opentelemetry-appender-tracing`), with the SAME 2 s bounded
            // shutdown as the other two signals (ADR-0100 D12).
            let log_provider = match signal_endpoint(LOGS_ENDPOINT, "/v1/logs") {
                Some((endpoint, var)) => {
                    let builder = opentelemetry_otlp::LogExporter::builder()
                        .with_http()
                        .with_protocol(Protocol::HttpJson)
                        .with_endpoint(endpoint.clone())
                        .with_timeout(EXPORT_TIMEOUT);
                    let exporter = with_scheme_client(builder, &endpoint)
                        .map_err(|()| TelemetryError::Exporter { signal: "logs", var })?
                        .build()
                        .map_err(|e| exporter_error(&endpoint, &e, "logs", var))?;
                    // ADR-0100 C.8 (C.8a Q3): the log signal is regrafted
                    // the SAME way — a pending root's log records are
                    // buffered alongside its spans and restamped at flush
                    // (never re-stamped once already flushed, so a record
                    // made before the decision stays local — C.8a's own
                    // constraint).
                    let graft_log_processor = graft::GraftLogProcessor::new(
                        BatchLogProcessor::builder(exporter).build(),
                        &resource,
                    );
                    let provider = SdkLoggerProvider::builder()
                        .with_log_processor(graft_log_processor)
                        .with_resource(resource)
                        .build();
                    Some(provider)
                }
                None => None,
            };

            let mut signals = Vec::new();
            if tracer_provider.is_some() {
                signals.push("traces");
            }
            if meter_provider.is_some() {
                signals.push("metrics");
            }
            if log_provider.is_some() {
                signals.push("logs");
            }
            let signals = if signals.is_empty() {
                // D2 only reaches `build` when `config.endpoint.is_some()`,
                // but `signal_endpoint` (below) resolves each signal from
                // the OTEL_EXPORTER_OTLP_* environment ONLY, never from
                // `config.endpoint` itself — so this arm IS reachable: a
                // caller of the public `TelemetryConfig { endpoint: Some(..),
                // .. }` constructor (bypassing `from_env`) with no matching
                // env var set admits an exporter build that then builds none.
                "none".to_string()
            } else {
                signals.join(",")
            };
            let export = boot_flush(tracer_provider.as_ref());
            // `endpoint` is the operator's own configured value (userinfo
            // already refused above); still printed only through
            // `redact_url`, the one path an operator URL takes to a log line.
            let shown = config.endpoint.as_deref().unwrap_or_default();
            let boot_line = format!(
                "telemetry: otlp {} {signals} sampler={ratio:?} enduser=raw export={export}",
                redact_url(shown)
            );
            Ok(Self {
                tracer_provider,
                meter_provider,
                log_provider,
                boot_line,
            })
        }

        pub(super) fn tracer(&self) -> Option<SdkTracer> {
            self.tracer_provider
                .as_ref()
                .map(|p| p.tracer("restactd"))
        }

        /// ADR-0100 ruling 9 (C.7b): the `SdkLogger` [`log_layer`] emits
        /// through — one per process, mirroring [`Self::tracer`]'s pattern.
        pub(super) fn logger(&self) -> Option<SdkLogger> {
            self.log_provider
                .as_ref()
                .map(|p| p.logger("restactd"))
        }

        pub(super) fn boot_line(&self) -> &str {
            &self.boot_line
        }

        /// Flush and shut every configured provider down CONCURRENTLY (trace,
        /// meter and, since C.7b, logger — up to three), each on its own
        /// plain thread (never a tokio thread — plan F6), and return once
        /// they all finish or [`SHUTDOWN_BOUND`] expires, whichever is first. A
        /// hung collector therefore costs at most the bound: the SDK's own
        /// meter shutdown ignores its timeout argument, and an export in
        /// flight holds its 10 s request timeout, so the bound is enforced
        /// HERE by abandoning the threads (the process is exiting) rather
        /// than trusted to the SDK.
        pub(super) fn shutdown_bounded(self) {
            let deadline = Instant::now() + SHUTDOWN_BOUND;
            let (tx, rx) = mpsc::channel::<()>();
            let mut pending = 0usize;
            if let Some(p) = self.tracer_provider {
                let tx = tx.clone();
                if std::thread::Builder::new()
                    .name("otel-trace-shutdown".into())
                    .spawn(move || {
                        let _ = p.shutdown_with_timeout(SHUTDOWN_BOUND);
                        let _ = tx.send(());
                    })
                    .is_ok()
                {
                    pending += 1;
                }
            }
            if let Some(p) = self.meter_provider {
                let tx = tx.clone();
                if std::thread::Builder::new()
                    .name("otel-meter-shutdown".into())
                    .spawn(move || {
                        let _ = p.shutdown_with_timeout(SHUTDOWN_BOUND);
                        let _ = tx.send(());
                    })
                    .is_ok()
                {
                    pending += 1;
                }
            }
            if let Some(p) = self.log_provider {
                let tx = tx.clone();
                if std::thread::Builder::new()
                    .name("otel-log-shutdown".into())
                    .spawn(move || {
                        let _ = p.shutdown_with_timeout(SHUTDOWN_BOUND);
                        let _ = tx.send(());
                    })
                    .is_ok()
                {
                    pending += 1;
                }
            }
            drop(tx);
            while pending > 0 {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() || rx.recv_timeout(left).is_err() {
                    break;
                }
                pending -= 1;
            }
        }
    }

    /// D3's `export=` term: a bounded, non-fatal `force_flush` right after
    /// the providers are built. Honest limit: it runs BEFORE the trace layer
    /// is installed, so the span queue is ALWAYS empty and the batch
    /// processor exports nothing — `export=` is therefore always `ok` and
    /// says nothing about whether the collector is reachable; `failed(…)`
    /// is UNREACHABLE from this call site (M-1, ADR-0100 C.10, 2026-09-29):
    /// D3(iv)'s misconfigured-endpoint control proved this live against a
    /// closed port, and this ADR's C.10 ruling explicitly declined to add a
    /// reachability probe to make `failed(…)` reachable here — see D3(iv)'s
    /// own amendment for the operator-visible consequence. `<class>` is a
    /// closed enum, never an error string: `timeout` or `error`.
    fn boot_flush(provider: Option<&SdkTracerProvider>) -> &'static str {
        let Some(p) = provider.cloned() else {
            return "ok";
        };
        let (tx, rx) = mpsc::channel();
        if std::thread::Builder::new()
            .name("otel-boot-flush".into())
            .spawn(move || {
                let _ = tx.send(p.force_flush().is_ok());
            })
            .is_err()
        {
            return "failed(error)";
        }
        match rx.recv_timeout(BOOT_FLUSH_BOUND) {
            Ok(true) => "ok",
            Ok(false) => "failed(error)",
            Err(_) => "failed(timeout)",
        }
    }

    /// ADR-0100 ruling 9 (C.7b), §6-3/§6-6/D6 amendment — the log appender's
    /// facade-owned span extension. Carries `http.route`/`restact.verb.route`/
    /// `enduser.id` up to wherever a log event needs them, WITHOUT the
    /// appender ever reading a span's own `tracing` FIELDS directly — only
    /// this extension, and only this layer's own `on_new_span`/`on_record`
    /// hooks ever write to it, on the three facade spans named below. A
    /// non-facade span (even one that happens to declare a field literally
    /// named `"http.route"`) never gets one of these inserted, so its fields
    /// can never leak onto a log record — proven by
    /// `adr0100_c7b_inproc_appender.rs`'s non-facade-span pins.
    #[derive(Clone, Debug, Default)]
    struct RouteSubjectExt {
        http_route: Option<String>,
        verb_route: Option<String>,
        enduser_id: Option<String>,
        /// ADR-0109 D9: the delegated actor and grant id, carried from the
        /// `restact.auth` span like `enduser_id`. Log records only; never a
        /// metric attribute.
        auth_actor: Option<String>,
        auth_grant_id: Option<String>,
    }

    /// Extracts ONE named field's rendered text and ignores every other
    /// field — the log appender never reads an arbitrary field (§6-3): the
    /// only fields it EVER inspects are the three facade span fields, one at
    /// a time, by exact name, via this visitor. A `%value`/`?value`-wrapped
    /// field (span creation's `{ FIELD } = %x` shape) is recorded via
    /// `record_debug`, whose `Debug` impl forwards to the wrapped value's own
    /// `Display` (the SAME forwarding [`FieldVisitor`]'s doc comment
    /// documents for the event `message` field); a plain `span.record(KEY,
    /// &str)` call is recorded via `record_str`. Both are handled so either
    /// recording shape is captured identically.
    struct NamedFieldVisitor<'a> {
        name: &'a str,
        value: Option<String>,
    }

    impl<'a> NamedFieldVisitor<'a> {
        fn new(name: &'a str) -> Self {
            Self { name, value: None }
        }
    }

    impl Visit for NamedFieldVisitor<'_> {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == self.name {
                self.value = Some(format!("{value:?}"));
            }
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            if field.name() == self.name {
                self.value = Some(value.to_string());
            }
        }
    }

    /// The nearest ancestor of `span` (self included) named `http.server` —
    /// the request-root span shape the access log's `enduser.id` must
    /// survive onto once its own `restact.auth` span has closed (§6-6: "the
    /// extension must carry it onto the request span when auth records
    /// it"). `restact.auth` is minted only on the `/v1/{*path}` dispatch
    /// path and by `upload_module`, both of which nest under `http.server` —
    /// review C.7b m-2: this no longer also matches
    /// `restact.mcp.call_tool`, because `restact.auth` is never minted
    /// under it (MCP authenticates directly on the call-tool span itself),
    /// so that branch never matched anything; see the `on_record` comment
    /// below for the full scope note (carried to C.8).
    fn find_request_root<'a, S>(
        span: &tracing_subscriber::registry::SpanRef<'a, S>,
    ) -> Option<tracing_subscriber::registry::SpanRef<'a, S>>
    where
        S: for<'lt> LookupSpan<'lt>,
    {
        span.scope()
            .find(|s| s.metadata().target() == FACADE_TARGET && s.metadata().name() == facade::SPAN_HTTP_SERVER)
    }

    /// `tracing::Level` → OTel `Severity`, the base value of each range
    /// (TRACE=1, DEBUG=5, INFO=9, WARN=13, ERROR=17) — the same mapping
    /// `opentelemetry-appender-tracing`'s own `severity_of_level` uses.
    fn severity_of_level(level: &Level) -> LogSeverity {
        match *level {
            Level::TRACE => LogSeverity::Trace,
            Level::DEBUG => LogSeverity::Debug,
            Level::INFO => LogSeverity::Info,
            Level::WARN => LogSeverity::Warn,
            Level::ERROR => LogSeverity::Error,
        }
    }

    /// ADR-0100 ruling 9 (C.7b), P-2 option A — the hand-written OTLP log
    /// appender (D1 deviation: see this module's own header comment). Every
    /// EVENT this layer sees (after the SAME `export_filter()` D6 gives the
    /// trace layer, applied by [`log_layer`] below) becomes exactly one log
    /// record: severity, target (`set_target`, which the SDK's OTLP
    /// transform uses to group records by `scopeLogs[].scope.name` —
    /// `adr0100_c7b_p2_exfiltration.rs`'s stub reads it that way), and the
    /// trace/span context of `opentelemetry::Context::current()` (populated
    /// by the trace layer's own `on_enter`/`on_exit`, including across the
    /// B.5 `spawn_blocking` carry — `SdkLogger::emit` fills it in
    /// automatically from the ambient context when the record doesn't
    /// already carry one, so this layer never has to read a span id itself).
    ///
    /// **The body** (§3 of the D6 amendment) is set if and only if the
    /// event's target is an EXACT entry of `facade::EXPORT_BODY_TARGETS` —
    /// default-deny, `==` only, never `starts_with`.
    ///
    /// **The attributes** (§6-3/§6-6) are NEVER the event's own fields.  The
    /// only three keys this layer ever writes are `http.route`,
    /// `restact.verb.route` and `enduser.id`, each copied from the nearest
    /// ancestor span's [`RouteSubjectExt`] — never read from a span's own
    /// `tracing` fields directly.
    ///
    /// The SAME `export_filter()` also governs whether THIS layer's own
    /// `on_new_span`/`on_record` hooks fire for a given span (D6's guest
    /// exclusion applies identically, though no guest span exists), so a
    /// facade span (whose target is always [`super::FACADE_TARGET`]) is
    /// always visible to them.
    struct LogAppenderLayer {
        logger: SdkLogger,
    }

    impl<S> Layer<S> for LogAppenderLayer
    where
        S: Subscriber + for<'lt> LookupSpan<'lt>,
    {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            id: &tracing::span::Id,
            ctx: LayerContext<'_, S>,
        ) {
            // `restact.verb.route` is set ONLY at `invoke_span` creation
            // (never re-recorded afterward), so it is captured here, from
            // the span's OWN creation attributes, and stored on ITS OWN
            // extension — no cross-span propagation needed. Gated on BOTH
            // the target (facade-minted spans only — never a non-facade span
            // that happens to share a name) and the name, matching
            // `record_auth_success`'s own debug-assertion posture.
            if attrs.metadata().target() != FACADE_TARGET || attrs.metadata().name() != facade::SPAN_INVOKE {
                return;
            }
            let mut v = NamedFieldVisitor::new(facade::VERB_ROUTE);
            attrs.record(&mut v);
            let Some(value) = v.value else { return };
            let Some(span) = ctx.span(id) else { return };
            let mut ext = span.extensions_mut();
            if let Some(rs) = ext.get_mut::<RouteSubjectExt>() {
                rs.verb_route = Some(value);
            } else {
                ext.insert(RouteSubjectExt {
                    verb_route: Some(value),
                    ..Default::default()
                });
            }
        }

        fn on_record(
            &self,
            id: &tracing::span::Id,
            values: &tracing::span::Record<'_>,
            ctx: LayerContext<'_, S>,
        ) {
            let Some(span) = ctx.span(id) else { return };
            // Facade-minted spans only (see `on_new_span`'s matching gate) —
            // a non-facade span sharing one of these NAMES (impossible today,
            // since the name literals only exist inside `facade.rs`, but
            // checked anyway as defence in depth) is never treated as a
            // source of `http.route`/`enduser.id`.
            if span.metadata().target() != FACADE_TARGET {
                return;
            }
            let name = span.metadata().name();

            // `http.route` is recorded directly onto the `http.server` span
            // itself (`facade::record_http_route`) — no propagation needed.
            if name == facade::SPAN_HTTP_SERVER {
                let mut v = NamedFieldVisitor::new(facade::HTTP_ROUTE);
                values.record(&mut v);
                if let Some(value) = v.value {
                    let mut ext = span.extensions_mut();
                    if let Some(rs) = ext.get_mut::<RouteSubjectExt>() {
                        rs.http_route = Some(value);
                    } else {
                        ext.insert(RouteSubjectExt {
                            http_route: Some(value),
                            ..Default::default()
                        });
                    }
                }
            }

            // `enduser.id` is recorded on `restact.auth` (a child that
            // closes before the access-log event fires), carried onto the
            // nearest request-root ancestor (self included) so it outlives
            // the span that first recorded it (§6-6).
            //
            // Review C.7b m-2 (2026-09-25): this used to also match
            // `SPAN_HTTP_SERVER` and `SPAN_MCP_CALL_TOOL`, for
            // `record_auth_success`'s other two "current span" shapes — the
            // router-wide ambient `http.server` case (a static/custom route
            // with no dedicated `restact.auth` span) and the MCP transport
            // (which authenticates directly on `restact.mcp.call_tool`,
            // again with no dedicated `restact.auth` span). Both arms were
            // DEAD: neither `http_server_span` nor `mcp_call_tool_span`
            // (facade.rs) declares an `ENDUSER_ID` field, so
            // `record_auth_success`'s `span.record(ENDUSER_ID, ..)` on
            // either is a documented no-op (facade.rs's own comment on that
            // function), and this hook's `NamedFieldVisitor` never saw a
            // value from them. Removed rather than fixed here: an MCP tool
            // call or a static/custom route's access-log records carry no
            // `enduser.id` in this change. C.8, which owns those
            // authenticate call sites, carries the fix (declare the field
            // on those spans, or hoist auth through a dedicated
            // `restact.auth` span the way `upload_module` already was).
            if name == facade::SPAN_AUTH {
                let mut v = NamedFieldVisitor::new(facade::ENDUSER_ID);
                values.record(&mut v);
                if let Some(value) = v.value {
                    if let Some(root) = find_request_root(&span) {
                        let mut ext = root.extensions_mut();
                        if let Some(rs) = ext.get_mut::<RouteSubjectExt>() {
                            rs.enduser_id = Some(value);
                        } else {
                            ext.insert(RouteSubjectExt {
                                enduser_id: Some(value),
                                ..Default::default()
                            });
                        }
                    }
                }
            }

            // ADR-0109 D9: the delegated actor and grant id ride the same way.
            if name == facade::SPAN_AUTH {
                let mut actor = NamedFieldVisitor::new(facade::AUTH_ACTOR);
                values.record(&mut actor);
                let mut grant = NamedFieldVisitor::new(facade::AUTH_GRANT_ID);
                values.record(&mut grant);
                if actor.value.is_some() || grant.value.is_some() {
                    if let Some(root) = find_request_root(&span) {
                        let mut ext = root.extensions_mut();
                        if ext.get_mut::<RouteSubjectExt>().is_none() {
                            ext.insert(RouteSubjectExt::default());
                        }
                        if let Some(rs) = ext.get_mut::<RouteSubjectExt>() {
                            if actor.value.is_some() {
                                rs.auth_actor = actor.value;
                            }
                            if grant.value.is_some() {
                                rs.auth_grant_id = grant.value;
                            }
                        }
                    }
                }
            }

            // ADR-0100 C.8 (ruling 3, C.7b carry m-2): MCP authenticates
            // DIRECTLY under `restact.mcp.call_tool` (no dedicated
            // `restact.auth` child to carry FROM), so `record_auth_success`'s
            // `enduser.id` lands on THIS span itself — recorded onto its OWN
            // extension (never an ancestor walk; this span already outlives
            // every log event inside the tool call).
            if name == facade::SPAN_MCP_CALL_TOOL {
                let mut v = NamedFieldVisitor::new(facade::ENDUSER_ID);
                values.record(&mut v);
                if let Some(value) = v.value {
                    let mut ext = span.extensions_mut();
                    if let Some(rs) = ext.get_mut::<RouteSubjectExt>() {
                        rs.enduser_id = Some(value);
                    } else {
                        ext.insert(RouteSubjectExt {
                            enduser_id: Some(value),
                            ..Default::default()
                        });
                    }
                }
            }
        }

        fn on_event(&self, event: &tracing::Event<'_>, ctx: LayerContext<'_, S>) {
            let meta = event.metadata();
            let mut record = self.logger.create_log_record();
            record.set_target(meta.target());
            // Review C.7b m-1: the event's own timestamp, not just the SDK's
            // separate `observedTimeUnixNano` (which `emit()` fills in on
            // its own) — the two differ only by however long this hook and
            // the batch queue take, but a backend ordering by
            // `timeUnixNano` must see a real value, never `0`.
            record.set_timestamp(std::time::SystemTime::now());
            record.set_severity_number(severity_of_level(meta.level()));
            record.set_severity_text(meta.level().as_str());

            // §3: the body, if and only if the target is an EXACT entry of
            // the allowlist — never `starts_with`.
            if facade::EXPORT_BODY_TARGETS.contains(&meta.target()) {
                let mut visitor = super::FieldVisitor::default();
                event.record(&mut visitor);
                if !visitor.message.is_empty() {
                    record.set_body(visitor.message.into());
                }
            }

            // §6-3/§6-6: the three route/subject keys, from the nearest
            // ancestor's facade-owned extension only — never an event field.
            if let Some(scope) = ctx.event_scope(event) {
                let mut http_route = None;
                let mut verb_route = None;
                let mut enduser_id = None;
                let mut auth_actor = None;
                let mut auth_grant_id = None;
                for sp in scope {
                    let ext = sp.extensions();
                    if let Some(rs) = ext.get::<RouteSubjectExt>() {
                        if auth_actor.is_none() {
                            auth_actor = rs.auth_actor.clone();
                        }
                        if auth_grant_id.is_none() {
                            auth_grant_id = rs.auth_grant_id.clone();
                        }
                        if http_route.is_none() {
                            http_route = rs.http_route.clone();
                        }
                        if verb_route.is_none() {
                            verb_route = rs.verb_route.clone();
                        }
                        if enduser_id.is_none() {
                            enduser_id = rs.enduser_id.clone();
                        }
                    }
                    if http_route.is_some() && verb_route.is_some() && enduser_id.is_some() {
                        break;
                    }
                }
                if let Some(v) = http_route {
                    record.add_attribute(Key::from_static_str(facade::HTTP_ROUTE), v);
                }
                if let Some(v) = verb_route {
                    record.add_attribute(Key::from_static_str(facade::VERB_ROUTE), v);
                }
                if let Some(v) = enduser_id {
                    record.add_attribute(Key::from_static_str(facade::ENDUSER_ID), v);
                }
                if let Some(v) = auth_actor {
                    record.add_attribute(Key::from_static_str(facade::AUTH_ACTOR), v);
                }
                if let Some(v) = auth_grant_id {
                    record.add_attribute(Key::from_static_str(facade::AUTH_GRANT_ID), v);
                }
            }

            self.logger.emit(record);
        }
    }

    /// Builds the log appender layer, with D6's SAME `export_filter()`
    /// applied per-layer (the guest exclusion and the restact-only
    /// allowlist) — the mechanism [`super::export_filter`]'s own doc comment
    /// describes, reused rather than a second allowlist invented here — PLUS
    /// ADR-0100 C.10 (C10-dec-1)'s fixed INFO level ceiling, a SEPARATE
    /// combinator (never folded into `export_filter()` itself, which
    /// `spans_tests.rs`'s `install_capture()` also uses for an unrelated,
    /// level-agnostic purpose): this is what keeps a DEBUG-level admitted
    /// event (e.g. `restact.sse`'s subscribe marker) off the log signal even
    /// under an explicit `RESTACT_LOG=debug`.
    pub(super) fn log_layer<S>(logger: SdkLogger) -> impl Layer<S>
    where
        S: Subscriber + for<'lt> LookupSpan<'lt>,
    {
        LogAppenderLayer { logger }.with_filter(export_filter().and(tracing_subscriber::filter::LevelFilter::INFO))
    }
}

/// ADR-0100 D5 (C.9): an in-memory metrics reader over the PRODUCTION
/// meter-provider builder (`otlp::meter_provider_builder`, the view set the
/// host itself exports through). Test support only — it lives here, not in
/// `tests/`, because this is the one module that may name an OpenTelemetry
/// crate (D1). It never touches the global provider and nothing in the host
/// constructs it.
///
/// A pin mints an instrument by NAME through [`MetricsProbe::record`] — views
/// match by instrument name, so this is exactly what a view sees from a
/// facade-minted instrument of the same name and kind — and reads back every
/// exported data point's attribute set through [`MetricsProbe::collect`].
#[cfg(feature = "otel")]
#[doc(hidden)]
pub mod metrics_probe {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry::KeyValue;
    use opentelemetry_sdk::error::OTelSdkResult;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics};
    use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
    use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider, Temporality};

    /// The instrument kinds the D5 viewed instruments use.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Kind {
        /// `restact.invoke.duration` (seconds).
        F64Histogram,
        /// `restact.invoke.fuel`.
        U64Histogram,
        /// `restact.verb.lifecycle`.
        U64Counter,
    }

    /// One exported data point: its instrument and its attribute set
    /// (values rendered as strings; the overflow point's `true` is `"true"`).
    #[derive(Clone, Debug)]
    pub struct Point {
        pub instrument: String,
        pub attrs: BTreeMap<String, String>,
        /// The exported instrument unit (`""` when none).
        pub unit: String,
        /// Explicit bucket boundaries (histograms only; empty otherwise).
        pub bounds: Vec<f64>,
        /// Per-bucket counts (histograms only; `bounds.len() + 1` entries).
        pub bucket_counts: Vec<u64>,
        /// The exported value (`Sum` and `Gauge` points only; `None` for
        /// histograms).
        pub value: Option<f64>,
    }

    /// Lossy widening of the three numeric point types to `f64`, for
    /// [`Point::value`].
    trait AsF64: Copy {
        fn as_f64(self) -> f64;
    }
    impl AsF64 for f64 {
        fn as_f64(self) -> f64 {
            self
        }
    }
    impl AsF64 for u64 {
        fn as_f64(self) -> f64 {
            self as f64
        }
    }
    impl AsF64 for i64 {
        fn as_f64(self) -> f64 {
            self as f64
        }
    }

    /// The latest cumulative export, flattened.
    #[derive(Clone, Debug, Default)]
    struct Sink(Arc<Mutex<Vec<Point>>>);

    fn flatten(metrics: &ResourceMetrics) -> Vec<Point> {
        fn attrs<'a>(it: impl Iterator<Item = &'a KeyValue>) -> BTreeMap<String, String> {
            it.map(|kv| (kv.key.as_str().to_string(), kv.value.as_str().into_owned()))
                .collect()
        }
        fn points<T: AsF64>(name: &str, unit: &str, data: &MetricData<T>, out: &mut Vec<Point>) {
            let mut push = |a: BTreeMap<String, String>, bounds: Vec<f64>, bucket_counts: Vec<u64>, value: Option<f64>| {
                out.push(Point {
                    instrument: name.to_string(),
                    attrs: a,
                    unit: unit.to_string(),
                    bounds,
                    bucket_counts,
                    value,
                });
            };
            match data {
                MetricData::Histogram(h) => h.data_points().for_each(|p| {
                    push(attrs(p.attributes()), p.bounds().collect(), p.bucket_counts().collect(), None);
                }),
                MetricData::Sum(s) => s.data_points().for_each(|p| {
                    push(attrs(p.attributes()), Vec::new(), Vec::new(), Some(p.value().as_f64()));
                }),
                MetricData::Gauge(g) => g.data_points().for_each(|p| {
                    push(attrs(p.attributes()), Vec::new(), Vec::new(), Some(p.value().as_f64()));
                }),
                MetricData::ExponentialHistogram(h) => {
                    h.data_points()
                        .for_each(|p| push(attrs(p.attributes()), Vec::new(), Vec::new(), None));
                }
            }
        }
        let mut out = Vec::new();
        for scope in metrics.scope_metrics() {
            for m in scope.metrics() {
                match m.data() {
                    AggregatedMetrics::F64(d) => points(m.name(), m.unit(), d, &mut out),
                    AggregatedMetrics::U64(d) => points(m.name(), m.unit(), d, &mut out),
                    AggregatedMetrics::I64(d) => points(m.name(), m.unit(), d, &mut out),
                }
            }
        }
        out
    }

    impl PushMetricExporter for Sink {
        async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
            let flat = flatten(metrics);
            *self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = flat;
            Ok(())
        }
        fn force_flush(&self) -> OTelSdkResult {
            Ok(())
        }
        fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
            Ok(())
        }
        fn temporality(&self) -> Temporality {
            Temporality::Cumulative
        }
    }

    /// An in-memory meter provider built from the production builder.
    #[derive(Debug)]
    pub struct MetricsProbe {
        provider: SdkMeterProvider,
        sink: Sink,
    }

    impl Default for MetricsProbe {
        fn default() -> Self {
            Self::new()
        }
    }

    impl MetricsProbe {
        pub fn new() -> Self {
            let sink = Sink::default();
            // A reader that exports only when `collect` flushes it.
            let reader = PeriodicReader::builder(sink.clone())
                .with_interval(Duration::from_secs(3600))
                .build();
            let provider = super::otlp::meter_provider_builder().with_reader(reader).build();
            Self { provider, sink }
        }

        /// Record one measurement (value 1) per attribute set on the
        /// instrument named `instrument`, of kind `kind`.
        pub fn record(&self, instrument: &str, kind: Kind, attr_sets: &[Vec<(String, String)>]) {
            let meter = self.provider.meter("c9-probe");
            let kvs = |a: &Vec<(String, String)>| -> Vec<KeyValue> {
                a.iter().map(|(k, v)| KeyValue::new(k.clone(), v.clone())).collect()
            };
            let name = instrument.to_string();
            match kind {
                Kind::F64Histogram => {
                    let h = meter.f64_histogram(name).build();
                    attr_sets.iter().for_each(|a| h.record(1.0, &kvs(a)));
                }
                Kind::U64Histogram => {
                    let h = meter.u64_histogram(name).build();
                    attr_sets.iter().for_each(|a| h.record(1, &kvs(a)));
                }
                Kind::U64Counter => {
                    let c = meter.u64_counter(name).build();
                    attr_sets.iter().for_each(|a| c.add(1, &kvs(a)));
                }
            }
        }

        /// Record ONE `value` on the histogram `instrument` (an `f64`
        /// histogram; a `u64` one for `Kind::U64Histogram`, value truncated)
        /// under `attrs` — for pins on where a representative value lands.
        pub fn record_value(&self, instrument: &str, kind: Kind, value: f64, attrs: &[(String, String)]) {
            let meter = self.provider.meter("followup-probe");
            let kvs: Vec<KeyValue> = attrs.iter().map(|(k, v)| KeyValue::new(k.clone(), v.clone())).collect();
            match kind {
                Kind::U64Histogram => meter.u64_histogram(instrument.to_string()).build().record(value as u64, &kvs),
                _ => meter.f64_histogram(instrument.to_string()).build().record(value, &kvs),
            }
        }

        /// A meter on this probe's own provider, for a unit test that mints
        /// an instrument itself (never the process-global provider, which
        /// other lib tests share).
        #[cfg(test)]
        pub(crate) fn meter(&self) -> opentelemetry::metrics::Meter {
            self.provider.meter("facade-unit-test")
        }

        /// Flush and return every data point of the (cumulative) export.
        pub fn collect(&self) -> Vec<Point> {
            let _ = self.provider.force_flush();
            self.sink.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
        }
    }
}

/// The claim-only-on-success, race-serialized core of [`init`] (R-B4-2).
/// Holding `state`'s lock across the WHOLE `install` call is the mechanism:
/// it is what makes "claim after success" atomic with "no other caller can
/// be mid-install at the same time" — a `compare_exchange`-style
/// check-then-set without holding the lock through `install` would still let
/// two first callers both start installing.
fn init_with<I: Into<Installed>>(
    state: &Mutex<bool>,
    config: TelemetryConfig,
    install: impl FnOnce(&TelemetryConfig) -> Result<I, TelemetryError>,
) -> Result<TelemetryGuard, TelemetryError> {
    let mut claimed = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if *claimed {
        return Ok(TelemetryGuard {
            installed: Installed::default(),
        });
    }

    let installed: Installed = install(&config)?.into();
    *claimed = true;
    drop(claimed);

    // D3: exactly one boot line, server process only, opened `telemetry:`
    // and never `warning:`/`notice:`. Printed via a raw `eprintln!` — not a
    // `tracing` event — so it is unconditional and unaffected by
    // `RESTACT_LOG`/`RESTACT_LOG_FORMAT`, and stays plain text in every
    // format (the one line JSON mode does not wrap). Reached only on the
    // call whose `install` just succeeded — an idempotent no-op call never
    // gets here (it returned above), so this still prints exactly once.
    // With `otel`, the exporter cell (`telemetry: otlp …`) replaces the
    // `off (…)` cells whenever this install built an exporter — still ONE
    // print site, so still exactly one line.
    if !config.is_worker {
        #[cfg(feature = "otel")]
        let line = installed
            .otlp
            .as_ref()
            .map_or_else(|| boot_line(&config), |e| e.boot_line().to_string());
        #[cfg(not(feature = "otel"))]
        let line = boot_line(&config);
        eprintln!("{line}");
    }

    Ok(TelemetryGuard { installed })
}

/// D3's stage-B grammar: exactly one of the three `telemetry: off (…)`
/// cells. `OTEL_SDK_DISABLED=true` wins over an endpoint being set (D2).
/// The `telemetry: otlp … export=<ok|failed(...)>` cell (stage C, `otel`
/// builds) is `otlp::Exporting::boot_line`, printed instead of this one
/// whenever an exporter was built — so on an `otel` build the "endpoint set"
/// cell below is reachable only if an admitted endpoint built nothing, which
/// `Exporting::build` never returns.
fn boot_line(config: &TelemetryConfig) -> String {
    if config.sdk_disabled {
        "telemetry: off (OTEL_SDK_DISABLED)".to_string()
    } else if config.endpoint.is_some() {
        "telemetry: off (otel feature not compiled)".to_string()
    } else {
        "telemetry: off (no OTEL_EXPORTER_OTLP_ENDPOINT)".to_string()
    }
}

/// Collects only what the stderr layer needs from an event's fields: the
/// `message` field's rendered text, and (JSON mode only) every other field
/// as a `serde_json::Value`.
#[derive(Default)]
struct FieldVisitor {
    message: String,
    fields: serde_json::Map<String, serde_json::Value>,
}

impl Visit for FieldVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        // `tracing`'s message field is always recorded through this method
        // (it carries a `format_args!` value, whose `Debug` impl forwards to
        // `Display`), so `{value:?}` renders identically to `{value}` for
        // the `message` field.
        let rendered = format!("{value:?}");
        if field.name() == "message" {
            self.message = rendered;
        } else {
            self.fields.insert(
                field.name().to_string(),
                serde_json::Value::String(rendered),
            );
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields.insert(
                field.name().to_string(),
                serde_json::Value::String(value.to_string()),
            );
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields
            .insert(field.name().to_string(), serde_json::Value::from(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields
            .insert(field.name().to_string(), serde_json::Value::from(value));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.fields
            .insert(field.name().to_string(), serde_json::Value::from(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        if let Some(n) = serde_json::Number::from_f64(value) {
            self.fields
                .insert(field.name().to_string(), serde_json::Value::Number(n));
        }
    }
}

/// Renders a field value for the M1 `key=value` text-mode fallback: a
/// string renders unquoted (matching how it was recorded — `record_str`
/// stores the raw text), anything else via its `Display`-equivalent JSON
/// rendering.
fn field_value_as_text(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The stderr event formatter (D3). **Hand-written, never a built-in
/// formatter** — RA6 compiled and ran the alternatives (`without_time()`,
/// `with_target(false)`, `with_level(false)`, `.compact()`, even a custom
/// `fmt_fields` writing only `message`) and found that no configuration of
/// `tracing_subscriber`'s `Format<Full>`/`Format<Compact>` suppresses the
/// span-context prefix (`myspan: `) those formatters write unconditionally
/// whenever an event has an entered-span scope. This formatter never reads
/// `ctx` (the span context) or delegates to an `N: FormatFields` at all — it
/// visits only the event's own fields via [`FieldVisitor`] — so there is no
/// prefix to suppress in the first place.
// B-2 (review B6-c34.md): `pub(crate)` (widened from private) so another
// file's own `#[cfg(test)] mod tests` (e.g. `llm.rs`'s, for its in-crate
// `llm-audit:` byte pin) can drive the REAL formatter this crate ships,
// rather than a hand-rolled stand-in that could drift from it — same-crate
// visibility only, never `pub`, so nothing outside this crate is exposed.
pub(crate) struct StderrFormat {
    pub(crate) json: bool,
}

impl<S, N> FormatEvent<S, N> for StderrFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let mut visitor = FieldVisitor::default();
        event.record(&mut visitor);

        if self.json {
            // R-B4-2 (review I1): the object's top-level keys are EXACTLY
            // `ts`, `level`, `target`, `trace_id`, `span_id`, `message` and
            // `fields` — the event's own fields nest UNDER `fields` and are
            // never merged into the top level, so a field literally named
            // `level`/`target`/`ts`/`trace_id`/`span_id` can never shadow
            // the canonical value (the D3 conversion example's
            // `target = %escaped_target` lands at `fields.target`, not at
            // the top-level `target` this layer itself sets).
            let mut obj = serde_json::Map::new();
            obj.insert("ts".to_string(), serde_json::Value::String(now_rfc3339()));
            obj.insert(
                "level".to_string(),
                serde_json::Value::String(event.metadata().level().to_string()),
            );
            obj.insert(
                "target".to_string(),
                serde_json::Value::String(event.metadata().target().to_string()),
            );
            // `trace_id` is always present, so a consumer's schema never has
            // to branch on whether the key exists. It is the OTel trace id of
            // the event's current span (32 lowercase hex, the SAME id that
            // span is exported under) when — and only when — this process
            // built an exporter (stage C, `otel`, D2 admitted); otherwise it
            // is empty, exactly as throughout stage B (no endpoint, a worker,
            // `OTEL_SDK_DISABLED`, or a build without `otel`). `span_id`
            // (B.5) is filled from the CURRENT `tracing` span's own id
            // whenever the event was emitted inside one — hex of
            // `Id::into_u64()`, never an OTel-format id — and stays empty
            // outside any span.
            #[cfg(feature = "otel")]
            let trace_id = ctx
                .lookup_current()
                .and_then(|span| otlp::trace_id_of(&span.id()))
                .unwrap_or_default();
            #[cfg(not(feature = "otel"))]
            let trace_id = String::new();
            obj.insert(
                "trace_id".to_string(),
                serde_json::Value::String(trace_id),
            );
            let span_id = ctx
                .lookup_current()
                .map(|span| format!("{:x}", span.id().into_u64()))
                .unwrap_or_default();
            obj.insert("span_id".to_string(), serde_json::Value::String(span_id));
            obj.insert(
                "message".to_string(),
                serde_json::Value::String(visitor.message),
            );
            obj.insert(
                "fields".to_string(),
                serde_json::Value::Object(visitor.fields),
            );
            let line = serde_json::to_string(&serde_json::Value::Object(obj))
                .unwrap_or_else(|_| "{}".to_string());
            write!(writer, "{line}")?;
        } else if !visitor.message.is_empty() {
            // Exactly the message field, nothing else (D3, RA6) — unchanged
            // for every message-carrying event, which is every pinned
            // baseline grammar (T3).
            write!(writer, "{}", visitor.message)?;
        } else if !visitor.fields.is_empty() {
            // M1: a message-less event (e.g. `tracing::info!(a = 1)`) has no
            // `message` field for the grammar above to write. Falling
            // through to writing nothing would emit a bare blank line — no
            // `eprintln!` predecessor ever produced one, and nothing reading
            // this stream expects one. Render the fields as space-joined
            // `key=value` pairs instead (alphabetical — `serde_json::Map`
            // without the `preserve_order` feature is a `BTreeMap`, so this
            // is deterministic).
            let rendered: Vec<String> = visitor
                .fields
                .iter()
                .map(|(k, v)| format!("{k}={}", field_value_as_text(v)))
                .collect();
            write!(writer, "{}", rendered.join(" "))?;
        }
        // A truly field-less, message-less event writes nothing before the
        // trailing newline below; no `tracing` call site in this codebase
        // produces one (every event records at least a `message` field
        // unless it explicitly carries other fields).
        writeln!(writer)
    }
}

/// A hand-rolled RFC 3339 UTC timestamp, millisecond precision, `std` only —
/// this increment adds no crate beyond `tracing`/`tracing-subscriber`, and
/// `serde_json` (already an unconditional host dependency) has no clock. The
/// calendar arithmetic is Howard Hinnant's well-known `civil_from_days`.
fn now_rfc3339() -> String {
    let dur = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs() as i64;
    let millis = dur.subsec_millis();

    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let min = (secs_of_day % 3_600) / 60;
    let sec = secs_of_day % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

/// ADR-0100 B.5 — the in-memory capture `Layer` router-level span-tree tests
/// compose alongside a real subscriber (`tracing_subscriber::registry().with(...)`).
/// `#[cfg(test)]`-gated at this declaration, exactly like `lib.rs`'s own
/// `#[cfg(test)] mod http_tests;` — never compiled into a non-test build.
/// `allow(dead_code)` at the module boundary (not inside the pinned file
/// itself, which this task's brief holds unedited): `parent`/`parent_name`
/// are read-back surface this RED-pinned harness ships ahead of every B.5
/// test that will walk a parent chain (the span tree grows deeper), not
/// dead scaffolding to trim.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod test_capture;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// A `MakeWriter` over a shared buffer, for driving a scoped (not
    /// global) subscriber via `tracing::subscriber::with_default` — so
    /// these tests never touch the process-global subscriber `init`
    /// installs, and can run alongside the idempotence test below without
    /// interfering with it.
    #[derive(Clone)]
    struct BufWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for BufWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("buf mutex").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn captured_text(buf: &Arc<Mutex<Vec<u8>>>) -> String {
        String::from_utf8(buf.lock().expect("buf mutex").clone()).expect("utf8")
    }

    /// `init` is idempotent: two calls both succeed, and only the FIRST
    /// actually installs the process-global subscriber (the second no-ops
    /// per D1 — "one subscriber, ever"). `is_worker: true` on both configs
    /// so neither call prints a boot line into the test binary's own
    /// stderr.
    #[test]
    fn init_is_idempotent_one_subscriber_ever() {
        let cfg = |filter: &str| TelemetryConfig {
            log_filter: filter.to_string(),
            format: LogFormat::Text,
            endpoint: None,
            sdk_disabled: false,
            is_worker: true,
        };
        let first = init(cfg("info"));
        assert!(
            first.is_ok(),
            "first init() call must succeed: {first:?}",
            first = first.err()
        );
        // A second call — even with a different filter directive — must
        // still succeed (idempotent no-op), never error and never install a
        // second subscriber.
        let second = init(cfg("debug"));
        assert!(
            second.is_ok(),
            "second init() call must be an idempotent no-op, not an error"
        );
    }

    /// D3/RA6: the stderr text formatter writes EXACTLY the message field
    /// plus `\n`, even for an event recorded inside an entered span that
    /// itself carries a field — no `myspan: ` prefix, no other fields.
    #[test]
    fn format_event_text_mode_is_byte_exact_inside_an_entered_span_with_fields() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let make_writer = {
            let buf = buf.clone();
            move || BufWriter(buf.clone())
        };
        let layer = tracing_subscriber::fmt::layer()
            .event_format(StderrFormat { json: false })
            .with_writer(make_writer);
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("myspan", span_field = "sf");
            let _entered = span.enter();
            tracing::info!(event_field = "ef", "hello world");
        });
        assert_eq!(captured_text(&buf), "hello world\n");
    }

    /// `RESTACT_LOG_FORMAT=json`: one parseable JSON object per line,
    /// carrying `level`/`target`/`message` at the top level and the event's
    /// own fields NESTED under `fields` (R-B4-1 / review I1 — the field
    /// used to be merged into the top level, which let it shadow a
    /// canonical key; see the shadowing test below for that regression).
    #[test]
    fn format_event_json_mode_produces_one_parseable_line_with_fields() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let make_writer = {
            let buf = buf.clone();
            move || BufWriter(buf.clone())
        };
        let layer = tracing_subscriber::fmt::layer()
            .event_format(StderrFormat { json: true })
            .with_writer(make_writer);
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(answer = 42, "hello world");
        });
        let text = captured_text(&buf);
        let line = text.trim_end_matches('\n');
        assert_eq!(text.matches('\n').count(), 1, "exactly one line: {text:?}");
        let v: serde_json::Value = serde_json::from_str(line).expect("valid JSON line");
        assert_eq!(v["message"], "hello world");
        assert_eq!(v["level"], "INFO");
        assert_eq!(v["target"], "restactd::telemetry::tests");
        assert_eq!(v["fields"]["answer"], 42);
        assert_eq!(v["trace_id"], "");
        assert_eq!(v["span_id"], "");
        assert_eq!(
            v.as_object().expect("object").len(),
            7,
            "exactly the seven canonical top-level keys, nothing else: {v}"
        );
    }

    /// R-B4-1 (review I1): an event field named `level`, `target`, `ts`,
    /// `trace_id` or `span_id` must NEVER shadow the canonical value — it
    /// must show up under `fields` instead. This is exactly the mutation
    /// the review executed live to prove the old (top-level-merge) code was
    /// broken; kept as a permanent regression pin.
    #[test]
    fn format_event_json_mode_event_field_named_like_a_canonical_key_cannot_shadow_it() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let make_writer = {
            let buf = buf.clone();
            move || BufWriter(buf.clone())
        };
        let layer = tracing_subscriber::fmt::layer()
            .event_format(StderrFormat { json: true })
            .with_writer(make_writer);
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                ts = "SHADOW_TS",
                trace_id = "SHADOW_TID",
                span_id = "SHADOW_SID",
                level = "SHADOW_LVL",
                target = "SHADOW_TGT",
                "m"
            );
        });
        let text = captured_text(&buf);
        let line = text.trim_end_matches('\n');
        let v: serde_json::Value = serde_json::from_str(line).expect("valid JSON line");
        // Canonical top-level values must be the REAL ones, untouched.
        assert_eq!(v["level"], "INFO", "real level must survive: {v}");
        assert_eq!(
            v["target"], "restactd::telemetry::tests",
            "real target must survive: {v}"
        );
        assert_ne!(
            v["ts"], "SHADOW_TS",
            "canonical ts must not be shadowed: {v}"
        );
        assert_eq!(
            v["trace_id"], "",
            "canonical trace_id must not be shadowed: {v}"
        );
        assert_eq!(
            v["span_id"], "",
            "canonical span_id must not be shadowed: {v}"
        );
        // The colliding names must still be VISIBLE, just nested.
        assert_eq!(v["fields"]["ts"], "SHADOW_TS");
        assert_eq!(v["fields"]["trace_id"], "SHADOW_TID");
        assert_eq!(v["fields"]["span_id"], "SHADOW_SID");
        assert_eq!(v["fields"]["level"], "SHADOW_LVL");
        assert_eq!(v["fields"]["target"], "SHADOW_TGT");
    }

    /// R-B4-6 (review M1): a message-less event must never print a bare
    /// blank line in text mode — it prints its fields as space-joined
    /// `key=value` pairs instead.
    #[test]
    fn format_event_text_mode_message_less_event_prints_fields_not_a_blank_line() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let make_writer = {
            let buf = buf.clone();
            move || BufWriter(buf.clone())
        };
        let layer = tracing_subscriber::fmt::layer()
            .event_format(StderrFormat { json: false })
            .with_writer(make_writer);
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(a = 1, b = "two");
        });
        let text = captured_text(&buf);
        assert_ne!(text, "\n", "must not be a bare blank line: {text:?}");
        assert_eq!(text, "a=1 b=two\n");
    }

    /// R-B4-2 (review I3): a FAILED install must never claim the latch — the
    /// call after it (real production shape: `run()`'s own `init` call
    /// after an embedder's failed one) must still get a genuine install
    /// attempt, not a silent `Ok` with nothing installed. Exercised against
    /// [`init_with`] directly with a LOCAL `Mutex` and a fake `install`, so
    /// this never touches the real process-global subscriber (which only
    /// installs once, ever, per test binary — see `init_is_idempotent…`
    /// above for that test).
    #[test]
    fn init_with_a_failed_first_install_does_not_claim_the_latch() {
        let state = Mutex::new(false);
        let calls = Arc::new(Mutex::new(0u32));
        let cfg = || TelemetryConfig {
            log_filter: "info".to_string(),
            format: LogFormat::Text,
            endpoint: None,
            sdk_disabled: false,
            is_worker: true,
        };

        let calls_for_first = calls.clone();
        let first = init_with(&state, cfg(), move |_| {
            *calls_for_first.lock().expect("calls mutex") += 1;
            Err::<(), _>(TelemetryError::SubscriberInit("boom".to_string()))
        });
        assert!(
            first.is_err(),
            "a failing install must surface its error: {first:?}"
        );
        assert!(
            !*state.lock().expect("state mutex"),
            "a failed install must leave the latch UNCLAIMED"
        );

        let calls_for_second = calls.clone();
        let second = init_with(&state, cfg(), move |_| {
            *calls_for_second.lock().expect("calls mutex") += 1;
            Ok(())
        });
        assert!(
            second.is_ok(),
            "the call after a failed one must get a REAL install attempt: {second:?}"
        );
        assert!(
            *state.lock().expect("state mutex"),
            "a succeeded install must claim the latch"
        );
        assert_eq!(
            *calls.lock().expect("calls mutex"),
            2,
            "both calls must have actually invoked install — the second must not have been \
             skipped by a falsely-claimed latch"
        );
    }

    /// R-B4-2 (review I3): two THREADS racing the first call must serialize
    /// on the lock, so the install runs exactly once across the whole race,
    /// and every returning `Ok` observes the latch already claimed — no
    /// loser may return `Ok` before the winner's install has completed
    /// (which would drop any event that loser emits in the gap).
    #[test]
    fn init_with_concurrent_first_calls_are_serialized_no_loser_returns_early() {
        let state = Arc::new(Mutex::new(false));
        let install_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let saw_unclaimed_on_ok = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cfg = || TelemetryConfig {
            log_filter: "info".to_string(),
            format: LogFormat::Text,
            endpoint: None,
            sdk_disabled: false,
            is_worker: true,
        };

        let handles: Vec<_> = (0..8)
            .map(|_| {
                let state = state.clone();
                let install_count = install_count.clone();
                let saw_unclaimed_on_ok = saw_unclaimed_on_ok.clone();
                std::thread::spawn(move || {
                    let result = init_with(&state, cfg(), |_| {
                        std::thread::sleep(Duration::from_millis(5));
                        install_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    });
                    if result.is_ok() && !*state.lock().expect("state mutex") {
                        saw_unclaimed_on_ok.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    result
                })
            })
            .collect();
        let results: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().expect("thread join"))
            .collect();

        assert!(
            results.iter().all(|r| r.is_ok()),
            "every racing first call must succeed: {results:?}"
        );
        assert_eq!(
            install_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "install must run EXACTLY ONCE across the whole race — a loser that started its \
             own install before observing the winner's claim would fail this"
        );
        assert!(
            !saw_unclaimed_on_ok.load(std::sync::atomic::Ordering::SeqCst),
            "every thread that got Ok back must find the latch already claimed — a loser \
             returning Ok before the winner installed would fail this"
        );
    }

    /// I-1 (B.6 step 0 fix round): `DEFAULT_LOG_FILTER`'s `restact.=info`
    /// entry is a TARGET-PREFIX directive parsed by `EnvFilter` — the
    /// trailing dot is part of the target string it matches with a plain
    /// `str::starts_with`, so it admits every one of this crate's
    /// `.`-separated custom targets (`restact.access`, `restact.sse`,
    /// `restact.worker`, …, `facade::EXPORT_TARGET_PREFIX`) while correctly
    /// REJECTING a target that merely starts with the five letters
    /// `restact` but is not this crate's own module path and carries no dot
    /// — e.g. a hypothetical `restact_other` dependency's own
    /// `restact_other::x`. Direct `EnvFilter` unit pin, no host process:
    /// scoped `tracing::subscriber::with_default`, never the process-global
    /// subscriber `init` installs (same isolation as the tests above).
    /// Mutation: drop `restact.=info` from `DEFAULT_LOG_FILTER` and this
    /// goes RED, because `restact.access`/`restact.sse`/`restact.worker`
    /// stop being admitted — `restactd=info`'s module-path prefix does
    /// not cover a `.`-separated custom target.
    #[test]
    fn default_filter_restact_dot_prefix_admits_custom_targets_rejects_non_dot_restact_prefix() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let make_writer = {
            let buf = buf.clone();
            move || BufWriter(buf.clone())
        };
        let filter = EnvFilter::try_new(DEFAULT_LOG_FILTER).expect("DEFAULT_LOG_FILTER must parse");
        let layer = tracing_subscriber::fmt::layer()
            .event_format(StderrFormat { json: false })
            .with_writer(make_writer);
        let subscriber = tracing_subscriber::registry().with(filter).with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "restact.access", "dot-prefixed-access-admitted");
            tracing::debug!(target: "restact.sse", "dot-prefixed-sse-NOT-admitted-at-debug");
            tracing::warn!(target: "restact.worker", "dot-prefixed-worker-admitted");
            tracing::info!(
                target: "restact_other::x",
                "bare-restact-prefix-no-dot-must-be-rejected"
            );
        });
        let text = captured_text(&buf);
        assert!(
            text.contains("dot-prefixed-access-admitted"),
            "restact.access at info must be admitted by restact.=info: {text:?}"
        );
        assert!(
            text.contains("dot-prefixed-worker-admitted"),
            "restact.worker at warn must be admitted (restact.=info admits every level AT and \
             above info, and warn > info): {text:?}"
        );
        // restact.sse is emitted at DEBUG in production (`lib.rs`'s
        // `TARGET_SSE` read), below the `restact.=info` floor — included
        // here only to show the floor is real, not a rubber-stamp target
        // match with no level component.
        assert!(
            !text.contains("dot-prefixed-sse-NOT-admitted-at-debug"),
            "restact.sse at DEBUG must stay below the restact.=info floor: {text:?}"
        );
        assert!(
            !text.contains("bare-restact-prefix-no-dot-must-be-rejected"),
            "a target that merely starts with the letters \"restact\" but has no dot and is not \
             this crate's own module path must NOT be admitted by restact.=info — only a literal \
             \"restact.\" prefix match should pass, and restactd=info does not cover it \
             either (it starts with \"restactd\", not \"restact_other\"): {text:?}"
        );
    }

    // ── ADR-0100 ruling 9 (2026-09-24): redact_url / redact_url_in ─────────

    #[test]
    fn redact_url_strips_user_and_password() {
        assert_eq!(
            redact_url("https://u:p@host.example:8443/a/b?q=1#f"),
            "https://host.example:8443/a/b?q=1#f"
        );
    }

    #[test]
    fn redact_url_strips_a_user_only_userinfo() {
        assert_eq!(redact_url("http://tok@127.0.0.1/x"), "http://127.0.0.1/x");
    }

    #[test]
    fn redact_url_is_a_no_op_and_borrowed_with_no_userinfo() {
        let url = "https://host.example/keys/jwks";
        assert!(matches!(redact_url(url), std::borrow::Cow::Borrowed(_)));
        assert_eq!(redact_url(url), url);
    }

    #[test]
    fn redact_url_handles_a_password_containing_at() {
        // The LAST `@` before the path is the authority boundary.
        assert_eq!(
            redact_url("https://u:p@ss@host.example/x"),
            "https://host.example/x"
        );
    }

    // ── ADR-0100 hardening fix round 1 (I-1/I-2, 2026-09-28): direct unit
    // pins on redact_secrets_url / redact_secrets_url_in, the two functions
    // review-hardening.md's I-2 flagged as guarded only through a process
    // boot that I-1 now makes impossible to construct with a query or
    // fragment in RESTACT_SECRETS_URL at all (it refuses at the front
    // door). These test the pure functions directly, bypassing that
    // refusal entirely, so the redaction itself stays guarded even though
    // no live boot can any longer exercise it end to end. ────────────────

    #[test]
    fn redact_secrets_url_strips_userinfo_query_and_fragment() {
        assert_eq!(
            redact_secrets_url("http://u:SENTINELPW@host.example:8200/secret?tok=SENTINELQ#SENTINELF"),
            "http://host.example:8200/secret"
        );
    }

    #[test]
    fn redact_secrets_url_strips_a_query_with_no_userinfo() {
        assert_eq!(
            redact_secrets_url("http://127.0.0.1:8200/secret?tok=SENTINELQ"),
            "http://127.0.0.1:8200/secret"
        );
    }

    #[test]
    fn redact_secrets_url_strips_a_bare_fragment_with_no_userinfo() {
        assert_eq!(
            redact_secrets_url("http://127.0.0.1:8200/secret#SENTINELF"),
            "http://127.0.0.1:8200/secret"
        );
    }

    #[test]
    fn redact_secrets_url_is_a_no_op_with_neither_userinfo_nor_query_nor_fragment() {
        let url = "http://127.0.0.1:8200/secret";
        assert_eq!(redact_secrets_url(url), url);
    }

    #[test]
    fn redact_secrets_url_in_strips_userinfo_query_and_fragment_from_embedded_text() {
        let raw = "http://u:SENTINELPW@127.0.0.1:1/secret?tok=SENTINELQ#SENTINELF";
        let text = format!("openbao: {raw}: Connection Failed");
        let out = redact_secrets_url_in(&text, raw);
        assert!(!out.contains("SENTINELPW"), "{out:?}");
        assert!(!out.contains("SENTINELQ"), "{out:?}");
        assert!(!out.contains("SENTINELF"), "{out:?}");
        assert!(out.contains("127.0.0.1:1"), "the host:port must survive: {out:?}");
    }

    #[test]
    fn redact_secrets_url_in_strips_a_query_with_no_userinfo_from_embedded_text() {
        let raw = "http://127.0.0.1:1/secret?tok=SENTINELQ";
        let text = format!("openbao: {raw}: Connection Failed");
        let out = redact_secrets_url_in(&text, raw);
        assert!(!out.contains("SENTINELQ"), "{out:?}");
        assert!(out.contains("127.0.0.1:1"), "the host:port must survive: {out:?}");
    }

    #[test]
    fn redact_secrets_url_in_is_a_no_op_with_no_userinfo_query_or_fragment() {
        let raw = "http://127.0.0.1:1/secret";
        let text = format!("openbao: {raw}: Connection Failed");
        assert_eq!(redact_secrets_url_in(&text, raw), text);
    }

    #[test]
    fn redact_url_in_strips_every_occurrence_of_the_known_urls_userinfo() {
        let raw = "http://u:SENTINEL@127.0.0.1:1/secret";
        let text = format!("fetch: {raw}: connection refused (retried {raw})");
        let out = redact_url_in(&text, raw);
        assert!(!out.contains("SENTINEL"), "{out:?}");
        assert!(out.contains("127.0.0.1:1/secret"), "{out:?}");
    }

    #[test]
    fn redact_url_in_is_a_no_op_and_borrowed_when_the_known_url_has_no_userinfo() {
        let raw = "http://127.0.0.1:1/secret";
        let text = format!("fetch: {raw}: connection refused");
        assert!(matches!(
            redact_url_in(&text, raw),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    // ── B-1(b) (2026-09-24, round-1 fix): redact_url_in is a GENERIC scrub —
    // structural (find the authority's last `@`), never a known-prefix
    // `.replace()` of `_raw_url`'s own userinfo. These pin that genericity
    // directly; every one already passes against the round-1 implementation
    // above (GREEN by design, per the brief's Phase A convention — the
    // structural scan never special-cases `_raw_url`'s spelling, so a
    // percent-encoded or differently-spelled userinfo scrubs the same way).

    #[test]
    fn redact_url_in_strips_a_percent_encoded_userinfo_the_raw_url_never_names() {
        // `_raw_url` names a DIFFERENT (unencoded) userinfo; the text under
        // scrub carries a percent-encoded one instead. A known-prefix
        // `.replace()` of `_raw_url`'s own userinfo would miss this entirely.
        let raw = "http://tok@127.0.0.1:1/secret";
        let text = "fetch: http://user%3Aname%40x:p%3Dss@127.0.0.1:1/secret: refused";
        let out = redact_url_in(text, raw);
        assert!(!out.contains("user%3Aname%40x"), "{out:?}");
        assert!(!out.contains("p%3Dss"), "{out:?}");
        assert!(out.contains("127.0.0.1:1/secret"), "{out:?}");
    }

    #[test]
    fn redact_url_in_strips_userinfo_from_two_differently_spelled_urls_in_one_text() {
        let raw = "http://ignored@example.invalid/unused";
        let text = "first http://a:SECRET1@host-one/x then http://SECRET2@host-two/y";
        let out = redact_url_in(text, raw);
        assert!(!out.contains("SECRET1"), "{out:?}");
        assert!(!out.contains("SECRET2"), "{out:?}");
        assert!(out.contains("host-one/x"), "{out:?}");
        assert!(out.contains("host-two/y"), "{out:?}");
    }

    #[test]
    fn redact_url_in_leaves_an_at_sign_after_the_authority_untouched() {
        // `@` here is in the path/query, past the authority boundary (the
        // first `/`/`?`/`#`/whitespace after `://`) — never userinfo.
        let raw = "http://h/p?a=b@c";
        let text = "fetch: http://h/p?a=b@c: refused";
        assert!(matches!(
            redact_url_in(text, raw),
            std::borrow::Cow::Borrowed(_)
        ));
        assert_eq!(redact_url_in(text, raw), text);
    }

    #[test]
    fn redact_url_in_is_byte_identical_when_the_text_has_no_scheme_separator_at_all() {
        let raw = "http://tok@127.0.0.1:1/secret";
        let text = "fetch failed: connection refused, no URL in this message";
        assert!(matches!(
            redact_url_in(text, raw),
            std::borrow::Cow::Borrowed(_)
        ));
        assert_eq!(redact_url_in(text, raw), text);
    }

    // ── review-B6-c7b-sec.md Round 2, R2-B1 (2026-09-24): the lenient hand-
    // scan fallback is DELETED. `redact_url`'s decision is EXACTLY: (1) no
    // `@` in raw -> return raw unchanged; (2) parse fails, OR the parsed URL
    // has empty username AND no password despite raw carrying an `@` (the
    // `@` is unaccounted for) -> the fixed literal `<unparseable url>`,
    // NEVER any of the input; (3) else splice the RAW string (preserving
    // the operator's own spelling) and verify the splice by re-parsing it
    // and comparing to the parsed URL with credentials cleared -- a mismatch
    // also falls back to the placeholder. These are the cheap (`--lib`,
    // no process) direct pins; `adr0100_b6_sec_log_hygiene.rs` pins the
    // live surfaces (banner/error-line/secrets-fatal) for a subset of the
    // same repros.

    #[test]
    fn redact_url_returns_the_placeholder_for_an_unencoded_slash_in_the_password() {
        // `url::Url::parse` rejects this outright (InvalidPort: the
        // authority is cut at the raw, unencoded `/`, leaving "u:SENT" as an
        // invalid host:port).
        assert_eq!(
            redact_url("https://u:SENT/PW@host.example/jwks"),
            "<unparseable url>"
        );
    }

    #[test]
    fn redact_url_returns_the_placeholder_for_a_missing_scheme_colon() {
        // No "://" at all -> url::Url::parse fails (RelativeUrlWithoutBase).
        assert_eq!(
            redact_url("https//u:SENTPW@host.example/jwks"),
            "<unparseable url>"
        );
    }

    #[test]
    fn redact_url_returns_the_placeholder_for_a_single_slash_after_the_scheme() {
        // `vault+https` is not a WHATWG special scheme, so "vault+https:/…"
        // parses as cannot-be-a-base with NO host -- the '@' inside it is
        // never recognized as userinfo (unaccounted for).
        assert_eq!(
            redact_url("vault+https:/c7ru:SENTPW@bao/x"),
            "<unparseable url>"
        );
    }

    #[test]
    fn redact_url_returns_the_placeholder_for_an_unencoded_slash_in_an_s3_password() {
        assert_eq!(
            redact_url("s3://c7ru:SENT/PW@bucket/key"),
            "<unparseable url>"
        );
    }

    #[test]
    fn redact_url_returns_the_placeholder_when_the_at_sign_is_unaccounted_for() {
        // The ruling's own example: "u" parses as the whole authority (host
        // "u"), so username/password are both empty even though raw carries
        // an '@' -- it landed in the path ("/SENTPW@host"), never userinfo.
        assert_eq!(redact_url("https://u/SENTPW@host"), "<unparseable url>");
    }

    #[test]
    fn redact_url_returns_the_placeholder_for_a_raw_hash_in_the_userinfo() {
        // review-B6-c7b-sec.md m-2's original repro, re-pinned to the R2-B1
        // ruling: an unencoded '#' inside the userinfo is InvalidPort, same
        // family as the slash case above.
        assert_eq!(
            redact_url("https://u:SENTINEL#PW@jwks.c7s.example/keys/jwks"),
            "<unparseable url>"
        );
    }

    #[test]
    fn redact_url_returns_the_placeholder_for_a_raw_question_mark_in_the_userinfo() {
        assert_eq!(
            redact_url("https://u:SENTINEL?PW@jwks.c7s.example/keys/jwks"),
            "<unparseable url>"
        );
    }

    #[test]
    fn redact_url_returns_the_placeholder_for_a_scheme_less_url() {
        // "c7ru:SENTINEL@…" has no "//" -> cannot-be-a-base, no host; the
        // '@' is unaccounted for, same family as the vault+https case.
        assert_eq!(
            redact_url("c7ru:SENTINEL@jwks.c7s.example/keys/jwks"),
            "<unparseable url>"
        );
    }

    #[test]
    fn redact_url_returns_the_placeholder_when_a_raw_backslash_would_mismatch_the_splice() {
        // A backslash terminates the AUTHORITY for a special scheme
        // (WHATWG) exactly like '/', but the ruling's own splice boundary
        // ("through the last '@' before the first '/', '?', or '#'") is
        // spelled only in terms of those three bytes. A raw scan that
        // forgets the backslash would keep looking past it, misidentify
        // "host\u:p@" as the userinfo span to cut, and silently rewrite the
        // REAL host ("host") to the attacker-chosen one after the '@'
        // ("evil.example") -- exactly the host-confusion the step-3
        // re-parse-and-compare check exists to catch (the mismatch forces
        // the placeholder instead of a wrong-but-plausible-looking URL).
        let out = redact_url("https://host\\u:p@evil.example/x");
        assert_eq!(out, "<unparseable url>");
        assert!(
            !out.contains("evil.example"),
            "must never silently swap in the wrong host: {out:?}"
        );
    }

    #[test]
    fn redact_url_with_no_at_sign_is_byte_identical_uppercase_host_included() {
        // No '@' at all -> step 1 returns raw UNCHANGED without ever calling
        // url::Url::parse -- no lowercasing, no dot-segment resolution.
        let url = "http://Host.Example:443/a/../keys";
        assert!(matches!(redact_url(url), std::borrow::Cow::Borrowed(_)));
        assert_eq!(redact_url(url), url);
    }

    #[test]
    fn redact_url_with_no_at_sign_is_byte_identical_trailing_dot_included() {
        let url = "http://host.example./a";
        assert!(matches!(redact_url(url), std::borrow::Cow::Borrowed(_)));
        assert_eq!(redact_url(url), url);
    }

    #[test]
    fn redact_url_returns_the_placeholder_for_a_second_at_sign_past_a_backslash_host_confusion() {
        // ROUND 2 GAP (self-found in Phase B mutation verification, not in
        // the review): every OTHER placeholder pin above happens to be
        // caught at step 2 (parse fails, or username/password both empty)
        // -- none of them actually reaches step 3's re-parse-and-compare
        // check, so skipping that check entirely left every existing pin
        // GREEN (a masked mutation). This input is engineered to reach
        // step 3 with parsed username "u"/password "SENTINEL" both
        // non-empty (a backslash terminates the AUTHORITY for a special
        // scheme, same as '/', at "ho", so url::Url::parse succeeds with
        // host "ho"), while the naive raw splice -- whose own authority
        // terminator set is only '/'/'?'/'#', never backslash -- keeps
        // scanning past the backslash and finds a SECOND, later '@' as
        // "the last one", cutting through "ho\x@" instead of "u:SENTINEL@"
        // and silently returning "https://evil.example/path" -- the WRONG
        // host -- if the equality check is skipped. The step-3 check
        // catches the mismatch and forces the placeholder instead.
        assert_eq!(
            redact_url("https://u:SENTINEL@ho\\x@evil.example/path"),
            "<unparseable url>"
        );
    }

    #[test]
    fn redact_url_returns_the_placeholder_for_a_credential_retention_shape_review_b6_c7b_sec_r3_m2() {
        // review-B6-c7b-sec.md R3-m2 / MUT-L (weakening this file's step-3
        // check from full `Url` equality to `host_str() == host_str()`):
        // every OTHER pin here happens to reach step 3 through a host-SHIFT
        // shape (the splice cuts a DIFFERENT span than the real userinfo, so
        // the reparsed host itself changes) -- none of them exercises a
        // CREDENTIAL-RETENTION shape, where the splice cuts the WRONG span
        // but the host is untouched either way, so a host-only comparison
        // wrongly agrees.
        //
        // This input has no `//` after its scheme (`https:u:SENTINEL@…`),
        // which `url::Url::parse` still accepts for a special scheme (WHATWG
        // leniency) with username "u"/password "SENTINEL"/host
        // "host.example" -- but the RAW textual scan in `splice_userinfo`
        // finds its "authority" at the FIRST literal `"://"` in the whole
        // string, which here is the query's OWN embedded URL
        // (`r=http://a@b`), not the real scheme separator. It then treats
        // `"a@b"` as a userinfo span and cuts `"a@"`, leaving the REAL
        // `"u:SENTINEL@"` untouched in the splice result
        // (`"https:u:SENTINEL@host.example/x?r=http://b"`). Reparsing that
        // result yields the credential BACK (username "u", password
        // "SENTINEL" again, both non-empty) -- so it fails a full-equality
        // compare against `cleared` (empty username/password) correctly,
        // but its HOST ("host.example") still matches `cleared`'s host,
        // because the host was never touched by either splice. A
        // host-only step-3 check therefore wrongly accepts the spliced
        // result, and the credential reaches the caller verbatim --
        // empirically confirmed live against this exact input with the
        // MUT-L mutation applied (mutation table, close-out brief R3-m2).
        assert_eq!(
            redact_url("https:u:SENTINEL@host.example/x?r=http://a@b"),
            "<unparseable url>"
        );
    }

    #[test]
    fn redact_url_returns_the_placeholder_for_an_at_sign_outside_the_authority_review_b6_c7b_sec_r3_n1() {
        // review-B6-c7b-sec.md R3-n1 (RULED accepted cost, pinned here): an
        // ordinary URL with a literal `@` in its PATH or QUERY -- never
        // userinfo at all -- is syntactically indistinguishable from
        // `scheme://user[:pass]@host` at the point `url::Url::parse` has
        // already consumed it (`https://host/a@b` parses with an EMPTY
        // username and no password, the SAME shape `redact_url` step 2
        // uses to detect "the `@` is unaccounted for"). The ruling prefers
        // returning the placeholder over ANY risk of instead printing a
        // wrongly-scrubbed (or entirely unscrubbed) URL that turns out to
        // carry a real credential -- so an ordinary `@`-bearing path or
        // query is mangled to the placeholder too, a known and accepted
        // cost, not a bug.
        assert_eq!(redact_url("https://host.example/a@b/jwks"), "<unparseable url>");
        assert_eq!(redact_url("https://host.example/jwks?tenant=a@b"), "<unparseable url>");
    }

    #[test]
    fn redact_url_preserves_the_operators_own_spelling_case_and_path_bytes() {
        // R2-n1: redact_url must NOT re-serialize through url::Url (which
        // lowercases the host and resolves ".." segments) -- only the
        // userinfo span is cut from the RAW string; the operator's own
        // case and an unresolved ".." segment both survive byte for byte.
        assert_eq!(
            redact_url("https://u:p@Host.Example:8443/a/../keys"),
            "https://Host.Example:8443/a/../keys"
        );
    }
}
