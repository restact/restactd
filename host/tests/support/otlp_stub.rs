//! ADR-0100 C.7a — the in-repo stub OTLP `http/json` receiver.
//!
//! D2's residual and D12's test list both say the export path is exercised
//! against an in-repo stub, never a real backend, so upstream CI never opens a
//! socket to a collector. This is that stub: a plain `std::net` HTTP/1.1
//! server bound to `127.0.0.1:0` (an ephemeral port, so parallel tests never
//! collide), one thread per connection, keep-alive aware (the SDK's `reqwest`
//! client reuses connections), recording every request's method, path,
//! headers and body. A body that parses as JSON is kept parsed too, because
//! D12 pins the codec to `http/json` so the pins can read it.
//!
//! TLS (ADR-0100 D12, optional `https://` exporter):
//! [`OtlpStub::start_tls`] serves the same recorder behind rustls, with a
//! fresh self-signed certificate for `127.0.0.1`/`localhost` whose PEM the
//! stub writes to a file ([`OtlpStub::ca_file`]) so a test can hand it to the
//! host as `SSL_CERT_FILE` (the system-store override the exporter's platform
//! verifier honours) -- or hand it a DIFFERENT stub's file, to prove an
//! untrusted certificate is rejected.
//!
//! Two modes:
//! - [`OtlpStub::start`] answers every request `200 {}` (a valid, empty
//!   `Export*ServiceResponse`).
//! - [`OtlpStub::start_hanging`] records each request and then NEVER
//!   answers, holding the connection open — a hung collector, for pin 7's
//!   bounded-flush check.
//!
//! Included from each `adr0100_c7a_*.rs` file via
//! `#[path = "support/otlp_stub.rs"] mod otlp_stub;` (a file under
//! `tests/support/` is not compiled as its own test binary). Every file uses
//! a different subset of this API, hence the module-level `dead_code` allow.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// One request the stub received.
#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    /// Header names lowercased, values verbatim.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// `Some` when the body parsed as JSON.
    pub json: Option<serde_json::Value>,
}

impl Recorded {
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers.iter().find(|(k, _)| *k == name).map(|(_, v)| v.as_str())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Answer,
    Hang,
}

pub struct OtlpStub {
    port: u16,
    records: Arc<Mutex<Vec<Recorded>>>,
    connections: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    tls: Option<TlsMaterial>,
}

/// The TLS stub's certificate, kept alive (its temp dir) with the stub.
struct TlsMaterial {
    _dir: tempfile::TempDir,
    ca_file: PathBuf,
}

impl OtlpStub {
    /// A stub that answers every request `200 {}`.
    pub fn start() -> Self {
        Self::start_mode(Mode::Answer)
    }

    /// A stub that records each request and never answers it.
    pub fn start_hanging() -> Self {
        Self::start_mode(Mode::Hang)
    }

    /// Bind a SPECIFIC address (best effort) — used only by D2 (i), which
    /// listens on the SDK's own default endpoint (`localhost:4318`) to catch
    /// an exporter built with no endpoint configured. `None` when the port is
    /// taken.
    pub fn try_start_on(addr: &str) -> Option<Self> {
        let listener = TcpListener::bind(addr).ok()?;
        Some(Self::from_listener(listener, Mode::Answer, None))
    }

    /// A stub that answers every request `200 {}` over TLS (rustls, ring),
    /// with a fresh self-signed certificate valid for `127.0.0.1`/`localhost`.
    pub fn start_tls() -> Self {
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string(), "localhost".to_string()])
            .expect("self-signed certificate");
        let dir = tempfile::tempdir().expect("tempdir");
        let ca_file = dir.path().join("ca.pem");
        std::fs::write(&ca_file, cert.cert.pem()).expect("write CA pem");
        // ring stays the provider (ADR-0133 decision 3); rustls 0.23.48 deprecates it for lacking post-quantum key exchange (restactd#1993).
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::pki_types::CertificateDer::from(cert.cert.der().to_vec())],
                rustls::pki_types::PrivateKeyDer::try_from(cert.signing_key.serialize_der()).expect("key"),
            )
            .expect("server config");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub OTLP receiver on :0");
        let mut stub = Self::from_listener(listener, Mode::Answer, Some(Arc::new(cfg)));
        stub.tls = Some(TlsMaterial { _dir: dir, ca_file });
        stub
    }

    /// The TLS stub's certificate as a PEM file. Panics for a plaintext stub.
    pub fn ca_file(&self) -> &std::path::Path {
        &self.tls.as_ref().expect("a TLS stub").ca_file
    }

    fn start_mode(mode: Mode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub OTLP receiver on :0");
        Self::from_listener(listener, mode, None)
    }

    fn from_listener(listener: TcpListener, mode: Mode, tls: Option<Arc<rustls::ServerConfig>>) -> Self {
        let port = listener.local_addr().expect("stub local_addr").port();
        let records = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (r2, c2, s2) = (records.clone(), connections.clone(), stop.clone());
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if s2.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = conn else { continue };
                c2.fetch_add(1, Ordering::SeqCst);
                let (r3, s3, t3) = (r2.clone(), s2.clone(), tls.clone());
                std::thread::spawn(move || match t3 {
                    None => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
                        serve_connection(stream, &r3, &s3, mode);
                    }
                    Some(cfg) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
                        let Ok(conn) = rustls::ServerConnection::new(cfg) else { return };
                        serve_connection(rustls::StreamOwned::new(conn, stream), &r3, &s3, mode);
                    }
                });
            }
        });
        Self { port, records, connections, stop, tls: None }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// `http://127.0.0.1:<port>` (`https://` for a TLS stub) — a base URL, no path.
    pub fn base_url(&self) -> String {
        let scheme = if self.tls.is_some() { "https" } else { "http" };
        format!("{scheme}://127.0.0.1:{}", self.port)
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.records.lock().expect("stub records mutex").clone()
    }

    pub fn request_count(&self) -> usize {
        self.records.lock().expect("stub records mutex").len()
    }

    /// TCP connections accepted — counts a client that connected but never
    /// completed a request, which `request_count` would miss.
    pub fn connection_count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    /// Poll (every 50 ms, bounded) until `pred` holds over the requests so
    /// far. Returns whether it held before `timeout`.
    pub fn wait_for(&self, timeout: Duration, pred: impl Fn(&[Recorded]) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if pred(&self.requests()) {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A one-line-per-request summary for failure messages (never a body).
    pub fn summary(&self) -> String {
        let reqs = self.requests();
        if reqs.is_empty() {
            return format!("<no requests; {} connection(s) accepted>", self.connection_count());
        }
        reqs.iter()
            .map(|r| format!("{} {} ({} body bytes)", r.method, r.path, r.body.len()))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Drop for OtlpStub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Unblock the accept loop.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn serve_connection<S: Read + Write>(stream: S, records: &Mutex<Vec<Recorded>>, stop: &AtomicBool, mode: Mode) {
    let mut reader = BufReader::new(stream);
    loop {
        let Some(rec) = read_request(&mut reader) else { return };
        records.lock().expect("stub records mutex").push(rec);
        match mode {
            Mode::Answer => {
                let body = b"{}";
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                let writer = reader.get_mut();
                if writer.write_all(head.as_bytes()).is_err() || writer.write_all(body).is_err() {
                    return;
                }
                let _ = writer.flush();
            }
            Mode::Hang => {
                // Hold the connection open, never answering, until the stub is
                // dropped (bounded so a leaked thread cannot outlive the run).
                let deadline = Instant::now() + Duration::from_secs(120);
                while !stop.load(Ordering::SeqCst) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(50));
                }
                return;
            }
        }
    }
}

fn read_request<S: Read>(reader: &mut BufReader<S>) -> Option<Recorded> {
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let mut parts = line.trim_end().splitn(3, ' ');
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).ok()? == 0 {
            return None;
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    let find = |n: &str| headers.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
    let body = if find("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        read_chunked(reader)?
    } else {
        let len: usize = find("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
        let mut body = vec![0u8; len];
        reader.read_exact(&mut body).ok()?;
        body
    };
    let json = serde_json::from_slice(&body).ok();
    Some(Recorded { method, path, headers, body, json })
}

fn read_chunked<S: Read>(reader: &mut BufReader<S>) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let mut size_line = String::new();
        reader.read_line(&mut size_line).ok()?;
        let size = usize::from_str_radix(size_line.trim().split(';').next()?.trim(), 16).ok()?;
        if size == 0 {
            // Trailers (if any) end with an empty line.
            loop {
                let mut t = String::new();
                reader.read_line(&mut t).ok()?;
                if t.trim_end().is_empty() {
                    break;
                }
            }
            return Some(body);
        }
        let mut chunk = vec![0u8; size];
        reader.read_exact(&mut chunk).ok()?;
        body.extend_from_slice(&chunk);
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).ok()?;
    }
}

// ── OTLP/JSON readers ────────────────────────────────────────────────────

/// Every span in every `/v1/traces`-shaped body the stub holds
/// (`resourceSpans[].scopeSpans[].spans[]`), regardless of request path —
/// pin 2 checks the path separately.
pub fn spans(reqs: &[Recorded]) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    for r in reqs {
        let Some(j) = &r.json else { continue };
        for rs in j.get("resourceSpans").and_then(|v| v.as_array()).into_iter().flatten() {
            for ss in rs.get("scopeSpans").and_then(|v| v.as_array()).into_iter().flatten() {
                for sp in ss.get("spans").and_then(|v| v.as_array()).into_iter().flatten() {
                    out.push(sp.clone());
                }
            }
        }
    }
    out
}

pub fn span_name(span: &serde_json::Value) -> &str {
    span.get("name").and_then(|v| v.as_str()).unwrap_or("")
}

/// The span's attribute keys (`attributes[].key`).
pub fn attr_keys(span: &serde_json::Value) -> Vec<String> {
    span.get("attributes")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|a| a.get("key").and_then(|k| k.as_str()).map(str::to_string))
        .collect()
}

/// `traceId` as lowercase hex (OTLP/JSON encodes trace and span ids as hex
/// strings, not base64 — the OTLP spec's JSON-mapping exception).
pub fn trace_id(span: &serde_json::Value) -> String {
    span.get("traceId").and_then(|v| v.as_str()).unwrap_or("").to_ascii_lowercase()
}

pub fn has_span_named(reqs: &[Recorded], name: &str) -> bool {
    spans(reqs).iter().any(|s| span_name(s) == name)
}

// ── OTLP/JSON log readers (ADR-0100 C.7b) ────────────────────────────────

/// One exported log record, with the instrumentation-scope name it was
/// grouped under. The SDK's OTLP transform (`opentelemetry-proto` 0.33,
/// `transform/logs.rs`) groups records by `SdkLogRecord::target()` into a
/// scope NAMED after the target, so on the wire an event's `tracing` target
/// is `scopeLogs[].scope.name` — the only place a record can carry it
/// without an attribute key (and attribute keys are pinned to the three
/// keys of ADR-0100 D6).
#[derive(Clone, Debug)]
pub struct LogRec {
    /// Request path the record arrived on (`/v1/logs` under F4).
    pub path: String,
    /// `scopeLogs[].scope.name` — the event's target.
    pub scope: String,
    /// The raw `logRecords[]` element.
    pub rec: serde_json::Value,
    /// The enclosing `resourceLogs[].resource` object (empty attributes
    /// when the exporter's resource never got set).
    pub resource: serde_json::Value,
}

impl LogRec {
    /// The string value of RESOURCE attribute `key`, if present.
    pub fn resource_attr_str(&self, key: &str) -> Option<String> {
        self.resource
            .get("attributes")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .find(|a| a.get("key").and_then(|k| k.as_str()) == Some(key))
            .and_then(|a| a.get("value"))
            .and_then(|v| v.get("stringValue"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    }

    /// `body.stringValue`, `None` when the record carries no body at all
    /// (absent, `null`, or an empty `AnyValue`). A body of any OTHER
    /// `AnyValue` kind is returned as its JSON text so a pin never mistakes
    /// it for "no body".
    pub fn body(&self) -> Option<String> {
        let b = self.rec.get("body")?;
        if b.is_null() {
            return None;
        }
        if let Some(s) = b.get("stringValue").and_then(|v| v.as_str()) {
            return Some(s.to_string());
        }
        match b.as_object() {
            Some(o) if o.is_empty() => None,
            _ => Some(b.to_string()),
        }
    }

    pub fn severity_number(&self) -> i64 {
        self.rec.get("severityNumber").and_then(serde_json::Value::as_i64).unwrap_or(0)
    }

    /// `timeUnixNano`, parsed as `u64` (`0` when absent or unparsable — OTLP
    /// JSON encodes this `fixed64` field as a decimal STRING, never a JSON
    /// number, hence the `as_str` parse rather than `as_u64`).
    pub fn time_unix_nano(&self) -> u64 {
        self.rec.get("timeUnixNano").and_then(|v| v.as_str()).and_then(|s| s.parse().ok()).unwrap_or(0)
    }

    /// `traceId`, lowercase hex ("" when absent).
    pub fn trace_id(&self) -> String {
        self.rec.get("traceId").and_then(|v| v.as_str()).unwrap_or("").to_ascii_lowercase()
    }

    /// Every attribute key, in order.
    pub fn attr_keys(&self) -> Vec<String> {
        attr_keys(&self.rec)
    }

    /// The string value of attribute `key`, if present.
    pub fn attr_str(&self, key: &str) -> Option<String> {
        self.rec
            .get("attributes")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .find(|a| a.get("key").and_then(|k| k.as_str()) == Some(key))
            .and_then(|a| a.get("value"))
            .and_then(|v| v.get("stringValue"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    }
}

/// Every log record in every `/v1/logs`-shaped body the stub holds
/// (`resourceLogs[].scopeLogs[].logRecords[]`), regardless of request path.
pub fn log_records(reqs: &[Recorded]) -> Vec<LogRec> {
    let mut out = Vec::new();
    for r in reqs {
        let Some(j) = &r.json else { continue };
        for rl in j.get("resourceLogs").and_then(|v| v.as_array()).into_iter().flatten() {
            for sl in rl.get("scopeLogs").and_then(|v| v.as_array()).into_iter().flatten() {
                let scope =
                    sl.get("scope").and_then(|s| s.get("name")).and_then(|n| n.as_str()).unwrap_or("").to_string();
                for rec in sl.get("logRecords").and_then(|v| v.as_array()).into_iter().flatten() {
                    out.push(LogRec {
                        path: r.path.clone(),
                        scope: scope.clone(),
                        rec: rec.clone(),
                        resource: rl.get("resource").cloned().unwrap_or_default(),
                    });
                }
            }
        }
    }
    out
}

/// OTLP `SeverityNumber` for a `tracing` level name (the spec's base value
/// of each range: TRACE=1, DEBUG=5, INFO=9, WARN=13, ERROR=17).
pub fn severity_for(level: &str) -> i64 {
    match level.to_ascii_uppercase().as_str() {
        "TRACE" => 1,
        "DEBUG" => 5,
        "INFO" => 9,
        "WARN" => 13,
        "ERROR" => 17,
        other => panic!("severity_for: unknown level {other:?}"),
    }
}

/// Every searchable form of `needle`: plain, percent-encoded (lower and
/// upper hex), standard and URL-safe base64 (padded and not), and the
/// 12-char prefix — the C.7a pin 6 set, shared here for the C.7b pins.
pub fn needle_forms(needle: &str) -> Vec<String> {
    use base64::Engine as _;
    let pct: String = needle.bytes().map(|b| format!("%{b:02x}")).collect();
    let b64 = base64::engine::general_purpose::STANDARD.encode(needle);
    let b64u = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(needle);
    vec![
        needle.to_string(),
        pct.clone(),
        pct.to_ascii_uppercase(),
        b64.clone(),
        b64.trim_end_matches('=').to_string(),
        b64u,
        needle.chars().take(12).collect(),
    ]
}

/// One failure line per (request, form) where any form of `needle` occurs
/// in the RAW body of any request the stub received — every signal, body
/// and attributes alike, since the raw bytes are searched.
pub fn needle_hits(reqs: &[Recorded], needle: &str) -> Vec<String> {
    let mut out = Vec::new();
    for r in reqs {
        let body = String::from_utf8_lossy(&r.body);
        for form in needle_forms(needle) {
            if body.contains(&form) {
                out.push(format!("{} {}: {needle:?} reached the exporter as {form:?}", r.method, r.path));
            }
        }
    }
    out
}

// ── OTLP/JSON metric readers (ADR-0100 C.9) ──────────────────────────────

/// One exported metric data point. OTLP/JSON: `resourceMetrics[].
/// scopeMetrics[].metrics[]`, each metric carrying exactly one of
/// `histogram` / `sum` / `gauge` / `exponentialHistogram`, whose
/// `dataPoints[]` carry `attributes[]`.
#[derive(Clone, Debug)]
pub struct MetricPoint {
    /// Request path the point arrived on (`/v1/metrics` under F4).
    pub path: String,
    /// Index of the stub request it came from (arrival order).
    pub req_index: usize,
    /// `metrics[].name`.
    pub name: String,
    /// `histogram`, `sum`, `gauge` or `exponentialHistogram`.
    pub kind: String,
    /// `sum.isMonotonic` (absent in JSON means `false`); `None` for a
    /// non-sum.
    pub monotonic: Option<bool>,
    /// Attribute key → value rendered as a string (`stringValue`,
    /// `boolValue`, `intValue`, `doubleValue`).
    pub attrs: std::collections::BTreeMap<String, String>,
    /// A sum/gauge point's value (`asInt` — a decimal STRING in OTLP/JSON —
    /// or `asDouble`); a histogram point's `count`.
    pub value: f64,
}

impl MetricPoint {
    /// The D5 "type" this point's wire shape encodes: `histogram`,
    /// `counter` (monotonic sum), `updown` (non-monotonic sum), `gauge`.
    pub fn d5_type(&self) -> &'static str {
        match (self.kind.as_str(), self.monotonic) {
            ("histogram" | "exponentialHistogram", _) => "histogram",
            ("sum", Some(true)) => "counter",
            ("sum", _) => "updown",
            ("gauge", _) => "gauge",
            _ => "unknown",
        }
    }
}

fn any_value_string(v: &serde_json::Value) -> String {
    for k in ["stringValue", "intValue", "doubleValue"] {
        if let Some(x) = v.get(k) {
            return x.as_str().map_or_else(|| x.to_string(), str::to_string);
        }
    }
    if let Some(b) = v.get("boolValue").and_then(serde_json::Value::as_bool) {
        return b.to_string();
    }
    v.to_string()
}

fn num(v: Option<&serde_json::Value>) -> f64 {
    match v {
        Some(serde_json::Value::String(s)) => s.parse().unwrap_or(0.0),
        Some(x) => x.as_f64().unwrap_or(0.0),
        None => 0.0,
    }
}

/// Every metric data point in every `resourceMetrics`-shaped body the stub
/// holds, in arrival order, regardless of request path.
pub fn metric_points(reqs: &[Recorded]) -> Vec<MetricPoint> {
    let mut out = Vec::new();
    for (i, r) in reqs.iter().enumerate() {
        let Some(j) = &r.json else { continue };
        for rm in j.get("resourceMetrics").and_then(|v| v.as_array()).into_iter().flatten() {
            for sm in rm.get("scopeMetrics").and_then(|v| v.as_array()).into_iter().flatten() {
                for m in sm.get("metrics").and_then(|v| v.as_array()).into_iter().flatten() {
                    let name = m.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    for kind in ["histogram", "sum", "gauge", "exponentialHistogram"] {
                        let Some(body) = m.get(kind) else { continue };
                        let monotonic = (kind == "sum")
                            .then(|| body.get("isMonotonic").and_then(serde_json::Value::as_bool).unwrap_or(false));
                        for dp in body.get("dataPoints").and_then(|v| v.as_array()).into_iter().flatten() {
                            let attrs = dp
                                .get("attributes")
                                .and_then(|v| v.as_array())
                                .into_iter()
                                .flatten()
                                .filter_map(|a| {
                                    let k = a.get("key")?.as_str()?.to_string();
                                    Some((k, a.get("value").map(any_value_string).unwrap_or_default()))
                                })
                                .collect();
                            let value = if kind == "histogram" || kind == "exponentialHistogram" {
                                num(dp.get("count"))
                            } else {
                                num(dp.get("asInt").or_else(|| dp.get("asDouble")))
                            };
                            out.push(MetricPoint {
                                path: r.path.clone(),
                                req_index: i,
                                name: name.clone(),
                                kind: kind.to_string(),
                                monotonic,
                                attrs,
                                value,
                            });
                        }
                    }
                }
            }
        }
    }
    out
}

/// The points of each metric from the LAST request that carried it — under
/// cumulative temporality (the OTLP exporter's default) that export is the
/// metric's full state, and earlier exports are its prefixes.
pub fn latest_metric_points(reqs: &[Recorded]) -> Vec<MetricPoint> {
    let all = metric_points(reqs);
    let mut last: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for p in &all {
        let e = last.entry(p.name.clone()).or_insert(p.req_index);
        *e = (*e).max(p.req_index);
    }
    all.into_iter().filter(|p| last.get(&p.name) == Some(&p.req_index)).collect()
}

/// Only the requests that arrived on `/v1/metrics`.
pub fn metrics_requests(reqs: &[Recorded]) -> Vec<Recorded> {
    reqs.iter().filter(|r| r.path == "/v1/metrics").cloned().collect()
}

/// A one-line-per-point rendering for failure messages.
pub fn describe_points(points: &[MetricPoint]) -> String {
    if points.is_empty() {
        return "<no metric data points exported>".to_string();
    }
    points
        .iter()
        .map(|p| format!("{} [{}] value={} attrs={:?}", p.name, p.d5_type(), p.value, p.attrs))
        .collect::<Vec<_>>()
        .join("\n")
}
