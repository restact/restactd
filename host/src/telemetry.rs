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

        use opentelemetry::metrics::{Counter, Gauge, Histogram, Meter, UpDownCounter};
        use opentelemetry::KeyValue;

        fn meter() -> &'static Meter {
            static METER: OnceLock<Meter> = OnceLock::new();
            METER.get_or_init(|| opentelemetry::global::meter("restact-host"))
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

        pub(crate) fn record_gauge(name: &'static str, value: u64, attrs: &[(&'static str, String)]) {
            static REG: OnceLock<Mutex<HashMap<&'static str, Gauge<u64>>>> = OnceLock::new();
            let reg = REG.get_or_init(|| Mutex::new(HashMap::new()));
            let mut reg = reg.lock().unwrap_or_else(poisoned);
            reg.entry(name).or_insert_with(|| meter().u64_gauge(name).build()).record(value, &kvs(attrs));
        }
    }

    #[cfg(not(feature = "otel"))]
    mod noop_impl {
        pub(crate) fn add_counter(_name: &'static str, _value: u64, _attrs: &[(&'static str, String)]) {}
        pub(crate) fn record_histogram(_name: &'static str, _value: f64, _attrs: &[(&'static str, String)]) {}
        pub(crate) fn add_updown(_name: &'static str, _value: i64, _attrs: &[(&'static str, String)]) {}
        pub(crate) fn record_gauge(_name: &'static str, _value: u64, _attrs: &[(&'static str, String)]) {}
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
/// `restact_host=info` admits every `::`-separated module-path target this
/// crate mints (`"restact_host::…".starts_with("restact_host")`), which is
/// every facade span including the router-wide `http.server` span (its
/// target is `restact_host::telemetry::facade` — the span's NAME is
/// `http.server`, not its target; no facade `info_span!` overrides
/// `target:`, so a separate `http.server=info` entry admitted nothing that
/// `restact_host=info` did not already cover, and is dropped here);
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
pub const DEFAULT_LOG_FILTER: &str = "warn,restact_host=info,restact.=info";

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
/// (ADR-0100 ruling 7). WHERE it is dropped is not load-bearing: the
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
    /// ADR-0100 C.7a: the OTLP exporter for `signal` could not be built from
    /// the endpoint in `var`. The SDK's own error text is deliberately NOT
    /// carried: it quotes the endpoint value back.
    Exporter {
        signal: &'static str,
        var: &'static str,
    },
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
            TelemetryError::Exporter { signal, var } => write!(
                f,
                "could not build the OTLP {signal} exporter from {var} (is it an http:// URL?)"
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
///
/// **C.8 phase-1 COMPILE-ONLY STUB (test-engineer, RED pins):** returns `None`
/// unconditionally so `host/tests/adr0100_c8_outbound_traceparent.rs`
/// compiles and fails on BEHAVIOUR. The C.8 implementer replaces this body.
pub fn outbound_traceparent() -> Option<String> {
    None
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
    let layer = tracing_subscriber::fmt::layer()
        .event_format(StderrFormat {
            json: config.format == LogFormat::Json,
        })
        .with_writer(std::io::stderr);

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
        let trace_layer = exporting
            .as_ref()
            .and_then(otlp::Exporting::tracer)
            .map(otlp::trace_layer);
        // ADR-0100 ruling 9 (C.7b): the hand-written log appender, gated by
        // the SAME `export_filter()` D6 gives the trace layer above (applied
        // inside `otlp::log_layer` itself, alongside D6's guest exclusion).
        let log_layer = exporting.as_ref().and_then(otlp::Exporting::logger).map(otlp::log_layer);
        let dispatch = tracing::Dispatch::new(
            tracing_subscriber::registry()
                .with(filter)
                .with(layer)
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
/// PARENT module (`restact_host::telemetry`). Hoisted out of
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
/// "::facade")` evaluated here in the PARENT module, `restact_host::telemetry`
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
/// `LevelFilter::INFO` floor (reverted by this same change) that line would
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
    use opentelemetry_sdk::logs::{SdkLogger, SdkLoggerProvider};
    use opentelemetry_sdk::metrics::SdkMeterProvider;
    use opentelemetry_sdk::trace::{Sampler, SdkTracer, SdkTracerProvider};
    use tracing::field::{Field, Visit};
    use tracing::{Level, Subscriber};
    use tracing_subscriber::filter::FilterExt as _;
    use tracing_subscriber::layer::Context as LayerContext;
    use tracing_subscriber::registry::LookupSpan;
    use tracing_subscriber::Layer;

    use super::facade;
    use super::{export_filter, redact_url, TelemetryConfig, TelemetryError, FACADE_TARGET};

    /// ADR-0100 ruling 7: the exporter's own request timeout, set
    /// programmatically so no `OTEL_EXPORTER_OTLP_TIMEOUT` read decides it.
    const EXPORT_TIMEOUT: Duration = Duration::from_secs(10);
    /// ADR-0100 ruling 7: flush + shutdown together never hold the exit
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
        sc.is_valid().then(|| sc.trace_id().to_string())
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
            .with_filter(export_filter().and(spans_only))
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
    /// D5 ruling 7: an explicit `attribute_keys` allowlist (RA8) plus
    /// `cardinality_limit(500)`, on exactly the three named instruments and
    /// no others — the list is enumerated here, in the record, because views
    /// match by instrument name: an instrument added later with no view
    /// silently degrades to the SDK's own default (2000), never to
    /// unbounded, but not to this bound either. `facade::metrics` owns the
    /// three name consts and each instrument's allowed-key list (D5's
    /// per-row transcription), so this function names no `restact`-prefixed
    /// literal itself.
    pub(super) fn meter_provider_builder() -> opentelemetry_sdk::metrics::MeterProviderBuilder {
        use opentelemetry_sdk::metrics::{Instrument, Stream};

        SdkMeterProvider::builder().with_view(|i: &Instrument| {
            let allowed = facade::view_allowed_keys(i.name())?;
            Stream::builder()
                .with_allowed_attribute_keys(allowed.iter().copied().map(opentelemetry::Key::from))
                .with_cardinality_limit(facade::VIEW_CARDINALITY_LIMIT)
                .build()
                .ok()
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
            // F3 / ruling §6-2: refuse before ANY builder runs, so the
            // headers are never read into a request.
            for var in HEADER_VARS {
                if std::env::var_os(var).is_some() {
                    return Err(TelemetryError::HeadersSet(var));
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
            }

            // `OTEL_SERVICE_NAME` / `OTEL_RESOURCE_ATTRIBUTES` are honoured
            // through the SDK's default resource detectors.
            let resource = opentelemetry_sdk::Resource::builder().build();

            let tracer_provider = match signal_endpoint(TRACES_ENDPOINT, "/v1/traces") {
                Some((endpoint, var)) => {
                    let exporter = opentelemetry_otlp::SpanExporter::builder()
                        .with_http()
                        .with_protocol(Protocol::HttpJson)
                        .with_endpoint(endpoint)
                        .with_timeout(EXPORT_TIMEOUT)
                        .build()
                        .map_err(|_| TelemetryError::Exporter { signal: "traces", var })?;
                    // F5: the sampler is set in code; `OTEL_TRACES_SAMPLER`
                    // is never honoured (a local ratio arrives with C.8).
                    let provider = SdkTracerProvider::builder()
                        .with_batch_exporter(exporter)
                        .with_sampler(Sampler::AlwaysOn)
                        .with_resource(resource.clone())
                        .build();
                    Some(provider)
                }
                None => None,
            };
            let meter_provider = match signal_endpoint(METRICS_ENDPOINT, "/v1/metrics") {
                Some((endpoint, var)) => {
                    let exporter = opentelemetry_otlp::MetricExporter::builder()
                        .with_http()
                        .with_protocol(Protocol::HttpJson)
                        .with_endpoint(endpoint)
                        .with_timeout(EXPORT_TIMEOUT)
                        .build()
                        .map_err(|_| TelemetryError::Exporter { signal: "metrics", var })?;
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
            // shutdown as the other two signals (ruling 7).
            let log_provider = match signal_endpoint(LOGS_ENDPOINT, "/v1/logs") {
                Some((endpoint, var)) => {
                    let exporter = opentelemetry_otlp::LogExporter::builder()
                        .with_http()
                        .with_protocol(Protocol::HttpJson)
                        .with_endpoint(endpoint)
                        .with_timeout(EXPORT_TIMEOUT)
                        .build()
                        .map_err(|_| TelemetryError::Exporter { signal: "logs", var })?;
                    let provider = SdkLoggerProvider::builder()
                        .with_batch_exporter(exporter)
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
                "telemetry: otlp {} {signals} sampler=1.0 enduser=raw export={export}",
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
                .map(|p| p.tracer("restact-host"))
        }

        /// ADR-0100 ruling 9 (C.7b): the `SdkLogger` [`log_layer`] emits
        /// through — one per process, mirroring [`Self::tracer`]'s pattern.
        pub(super) fn logger(&self) -> Option<SdkLogger> {
            self.log_provider
                .as_ref()
                .map(|p| p.logger("restact-host"))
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
    /// processor exports nothing — in C.7a `export=` is therefore always
    /// `ok` and says nothing about whether the collector is reachable;
    /// `failed(…)` is effectively unreachable until a real reachability
    /// probe (D3's test (iv), C.10). `<class>` is a closed enum, never an
    /// error string: `timeout` or `error`.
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
                for sp in scope {
                    let ext = sp.extensions();
                    if let Some(rs) = ext.get::<RouteSubjectExt>() {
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
            }

            self.logger.emit(record);
        }
    }

    /// Builds the log appender layer, with D6's SAME `export_filter()`
    /// applied per-layer (the guest exclusion and the restact-only
    /// allowlist) — the mechanism [`super::export_filter`]'s own doc comment
    /// describes, reused rather than a second allowlist invented here.
    pub(super) fn log_layer<S>(logger: SdkLogger) -> impl Layer<S>
    where
        S: Subscriber + for<'lt> LookupSpan<'lt>,
    {
        LogAppenderLayer { logger }.with_filter(export_filter())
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
    }

    /// The latest cumulative export, flattened.
    #[derive(Clone, Debug, Default)]
    struct Sink(Arc<Mutex<Vec<Point>>>);

    fn flatten(metrics: &ResourceMetrics) -> Vec<Point> {
        fn attrs<'a>(it: impl Iterator<Item = &'a KeyValue>) -> BTreeMap<String, String> {
            it.map(|kv| (kv.key.as_str().to_string(), kv.value.as_str().into_owned()))
                .collect()
        }
        fn points<T>(name: &str, data: &MetricData<T>, out: &mut Vec<Point>) {
            let mut push = |a: BTreeMap<String, String>| {
                out.push(Point { instrument: name.to_string(), attrs: a });
            };
            match data {
                MetricData::Histogram(h) => h.data_points().for_each(|p| push(attrs(p.attributes()))),
                MetricData::Sum(s) => s.data_points().for_each(|p| push(attrs(p.attributes()))),
                MetricData::Gauge(g) => g.data_points().for_each(|p| push(attrs(p.attributes()))),
                MetricData::ExponentialHistogram(h) => {
                    h.data_points().for_each(|p| push(attrs(p.attributes())));
                }
            }
        }
        let mut out = Vec::new();
        for scope in metrics.scope_metrics() {
            for m in scope.metrics() {
                match m.data() {
                    AggregatedMetrics::F64(d) => points(m.name(), d, &mut out),
                    AggregatedMetrics::U64(d) => points(m.name(), d, &mut out),
                    AggregatedMetrics::I64(d) => points(m.name(), d, &mut out),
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
        assert_eq!(v["target"], "restact_host::telemetry::tests");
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
            v["target"], "restact_host::telemetry::tests",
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
    /// stop being admitted — `restact_host=info`'s module-path prefix does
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
             \"restact.\" prefix match should pass, and restact_host=info does not cover it \
             either (it starts with \"restact_host\", not \"restact_other\"): {text:?}"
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
