//! ADR-0100 — the `tracing` foundation. Stage B (this increment, B.4) is
//! **OTel-free**: it installs the process's one `tracing` subscriber (an
//! `EnvFilter` plus a hand-written stderr layer) and prints the one boot
//! line, but builds no exporter under any input — there is nothing to
//! build yet. Stage C adds the `otel` Cargo feature and the exporter body
//! behind the presence check this stage already establishes (D2/D9).
//!
//! This is, and will remain, **the ONE module that ever knows OpenTelemetry
//! exists** (D1). No other file in this crate may spell an `OTEL_`-prefixed
//! name (T6ii's structural pin), except `process_exec.rs`'s worker-spawn
//! `env_remove` block, which is defence in depth, not the mechanism — the
//! mechanism is [`is_worker`] below, D9's single accessor.

use std::sync::OnceLock;

use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;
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
    /// `level`, `target`, `trace_id`, `span_id` (empty strings in stage B —
    /// there is no OTel context to carry them) and the event's own fields,
    /// `message` included.
    Json,
}

/// Built from the process environment by [`TelemetryConfig::from_env`].
/// Every field here is read from the environment in exactly one place —
/// this struct — never re-read elsewhere (D1's structural pin).
#[derive(Debug, Clone)]
pub struct TelemetryConfig {
    /// `RESTACT_LOG`, default `info` — an `EnvFilter` directive string.
    pub log_filter: String,
    /// `RESTACT_LOG_FORMAT`, default [`LogFormat::Text`].
    pub format: LogFormat,
    /// Set when `OTEL_EXPORTER_OTLP_ENDPOINT` OR any per-signal
    /// `OTEL_EXPORTER_OTLP_{TRACES,METRICS,LOGS}_ENDPOINT` is a non-empty
    /// value. Stage B never builds an exporter regardless (D2) — this is
    /// only the boot line's "an endpoint is configured" cell selector.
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

impl TelemetryConfig {
    /// Read every ADR-0100 telemetry knob from the process environment.
    pub fn from_env() -> Self {
        let log_filter = env_nonempty("RESTACT_LOG").unwrap_or_else(|| "info".to_string());
        let format = match std::env::var("RESTACT_LOG_FORMAT").ok() {
            Some(v) if v.eq_ignore_ascii_case("json") => LogFormat::Json,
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

/// Returned by [`init`]. Owns nothing in stage B — `Drop` is the implicit
/// no-op. Stage C's provider shutdown, run **off** the runtime's main task
/// (a shutdown on the runtime thread can deadlock, D1), lands here.
pub struct TelemetryGuard {
    _private: (),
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
}

impl std::fmt::Display for TelemetryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TelemetryError::Filter(e) => write!(f, "invalid RESTACT_LOG filter: {e}"),
            TelemetryError::SubscriberInit(e) => {
                write!(f, "could not install the tracing subscriber: {e}")
            }
        }
    }
}

impl std::error::Error for TelemetryError {}

static INITIALIZED: OnceLock<()> = OnceLock::new();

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
/// No `unwrap`/`expect`: a failure is returned, never panicked, matching
/// `secrets.rs`'s precedent for a boot-fatal misconfiguration.
pub fn init(config: TelemetryConfig) -> Result<TelemetryGuard, TelemetryError> {
    if INITIALIZED.set(()).is_err() {
        return Ok(TelemetryGuard { _private: () });
    }

    let filter = EnvFilter::try_new(&config.log_filter)
        .map_err(|e| TelemetryError::Filter(e.to_string()))?;
    let layer = tracing_subscriber::fmt::layer()
        .event_format(StderrFormat {
            json: config.format == LogFormat::Json,
        })
        .with_writer(std::io::stderr);
    tracing_subscriber::registry()
        .with(filter)
        .with(layer)
        .try_init()
        .map_err(|e| TelemetryError::SubscriberInit(e.to_string()))?;

    // D2/D9: the single decision point for whether an exporter would be
    // built. Stage B builds one under NO input — there is nothing to build
    // — so this value is computed and discarded; stage C adds only the
    // branch BODY here, never moves where the decision is made.
    let _otel_export_admitted =
        config.endpoint.is_some() && !config.sdk_disabled && !config.is_worker;

    // D3: exactly one boot line, server process only, opened `telemetry:`
    // and never `warning:`/`notice:`. Printed via a raw `eprintln!` — not a
    // `tracing` event — so it is unconditional and unaffected by
    // `RESTACT_LOG`/`RESTACT_LOG_FORMAT`, and stays plain text in every
    // format (the one line JSON mode does not wrap).
    if !config.is_worker {
        eprintln!("{}", boot_line(&config));
    }

    Ok(TelemetryGuard { _private: () })
}

/// D3's stage-B grammar: exactly one of the three `telemetry: off (…)`
/// cells. `OTEL_SDK_DISABLED=true` wins over an endpoint being set (D2).
/// Stage C adds the `telemetry: otlp … export=<ok|failed(...)>` cells;
/// this function grows a branch, never a rewrite, when it does.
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
struct StderrFormat {
    json: bool,
}

impl<S, N> FormatEvent<S, N> for StderrFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let mut visitor = FieldVisitor::default();
        event.record(&mut visitor);

        if self.json {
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
            // Stage B mints no OTel trace/span id (D2/D9) — always present,
            // always empty, so a consumer's schema never has to branch on
            // whether the keys exist.
            obj.insert(
                "trace_id".to_string(),
                serde_json::Value::String(String::new()),
            );
            obj.insert(
                "span_id".to_string(),
                serde_json::Value::String(String::new()),
            );
            obj.insert(
                "message".to_string(),
                serde_json::Value::String(visitor.message),
            );
            for (k, v) in visitor.fields {
                obj.insert(k, v);
            }
            let line = serde_json::to_string(&serde_json::Value::Object(obj))
                .unwrap_or_else(|_| "{}".to_string());
            write!(writer, "{line}")?;
        } else {
            // Exactly the message field, nothing else.
            write!(writer, "{}", visitor.message)?;
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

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
    /// carrying `level`/`target`/`message` plus the event's own fields.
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
        assert_eq!(v["answer"], 42);
        assert_eq!(v["trace_id"], "");
        assert_eq!(v["span_id"], "");
    }
}
