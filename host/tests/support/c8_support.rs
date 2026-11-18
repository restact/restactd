//! ADR-0100 C.8 — helpers every `adr0100_c8_*.rs` pin shares, on top of the
//! C.7a harness (`c7a_host.rs`: the real `restactd` child, accepted only
//! once its OWN stdout prints the post-bind line) and the in-repo OTLP
//! `http/json` stub (`otlp_stub.rs`).
//!
//! What lives here:
//! - HS256 bearer minting (a copy of `host/src/auth.rs`'s test `mint` —
//!   `tests/*.rs` is a separate crate, the same reason
//!   `adr0100_logbridge_credential_leak.rs` copies it);
//! - W3C `traceparent` fixtures: every id is chosen per test so a pin can
//!   find "its" spans by trace id without relying on export order;
//! - a raw request helper that returns status, EVERY response header and the
//!   body (pin 5 searches all three for echoed ids);
//! - OTLP/JSON span readers the C.7a stub does not have (parent, links,
//!   flags, string/int attributes, start/end times);
//! - `collect`: SIGTERM the host (whose `TelemetryGuard` drop flushes all
//!   three providers, bounded at 2 s — C.7a pin 7), wait for the exit, and
//!   return everything the stub holds. Every pin reads the stub only after
//!   this, so an absence assertion is never racing a batch schedule.
#![allow(dead_code)]

use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use super::c7a_host::HostProc;
use super::otlp_stub::{span_name, spans, trace_id, OtlpStub, Recorded};

type HmacSha256 = Hmac<Sha256>;

/// The HS256 secret every C.8 host is started with (`RESTACT_JWT_SECRET`).
pub const JWT_SECRET: &str = "c8-traceparent-pins-jwt-secret-do-not-reuse";
/// The subject every valid bearer carries — raw on `enduser.id`.
pub const SUBJECT: &str = "c8-alice";

/// OTLP `SpanFlags`: bit 8 says whether bit 9 is meaningful, bit 9 says the
/// PARENT (for a span) or the linked context (for a link) is remote
/// (`opentelemetry-proto` 0.33 `transform/trace.rs::build_span_flags`).
pub const FLAG_HAS_IS_REMOTE: u64 = 0x100;
pub const FLAG_IS_REMOTE: u64 = 0x200;

pub const EXPORT_WAIT: Duration = Duration::from_secs(20);

// ── bearer tokens ────────────────────────────────────────────────────────

/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into an `Err` that drops the body), and no proxy variable is honoured.
pub fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn mint_with(secret: &[u8], sub: &str) -> String {
    let h = b64(br#"{"alg":"HS256","typ":"JWT"}"#);
    let exp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 86_400;
    let p = b64(format!(r#"{{"sub":"{sub}","exp":{exp}}}"#).as_bytes());
    let mut mac = HmacSha256::new_from_slice(secret).expect("hmac key");
    mac.update(format!("{h}.{p}").as_bytes());
    let sig = b64(&mac.finalize().into_bytes());
    format!("{h}.{p}.{sig}")
}

/// A bearer the host verifies (`JWT_SECRET`), for `SUBJECT`.
pub fn bearer() -> String {
    mint_with(JWT_SECRET.as_bytes(), SUBJECT)
}

/// A well-formed HS256 JWT signed with the WRONG secret: the host's
/// `authenticate_request` returns an ERROR for it (never a principal).
pub fn forged_bearer() -> String {
    mint_with(b"not-the-host-secret-c8", SUBJECT)
}

/// The host env every C.8 pin starts from: the stub endpoint plus the HS256
/// secret (so a bearer resolves to a non-anonymous principal, and an anonymous
/// caller stays anonymous).
pub fn base_env(stub: &OtlpStub) -> Vec<(String, String)> {
    vec![
        ("OTEL_EXPORTER_OTLP_ENDPOINT".to_string(), stub.base_url()),
        ("RESTACT_JWT_SECRET".to_string(), JWT_SECRET.to_string()),
        // An auth host defaults to strict object binding (restact#282). These pins test trace
        // context, not binding, and deploy onto absent objects, so they stay implicit.
        ("RESTACT_OBJECT_BINDING".to_string(), "implicit".to_string()),
    ]
}

/// Serializes host BOOTS inside one test binary. A host with the js-runner
/// configured compiles `js_runner.wasm` at boot (no module cache), measured
/// at ~23 s alone on a debug build at load 31; three of them compiling at
/// once blew `c7a_host`'s shared 45 s health deadline. Only the boot is
/// serialized — the tests' traffic still runs in parallel.
static BOOT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The mutex plus an advisory file lock: under cargo-nextest every test is its own process, so the
/// mutex alone no longer serializes anything (#874). Both drop together when the boot returns.
fn boot_guard() -> (std::sync::MutexGuard<'static, ()>, std::fs::File) {
    let m = BOOT_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("restactd-c8-boot.lock"))
        .expect("open the boot lock file");
    f.lock().expect("take the boot file lock");
    (m, f)
}

pub fn start_host(env: &[(String, String)]) -> HostProc {
    let refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let _boot = boot_guard();
    HostProc::start(&refs)
}

/// [`start_host`] plus the js-runner (`RESTACT_JS_RUNNER_WASM`), or `None`
/// when the artifact is missing and `RESTACT_REQUIRE_JS` is not set (a hard
/// failure when it is — `c7a_host::require_js_runner`).
pub fn start_js_host(mut env: Vec<(String, String)>) -> Option<HostProc> {
    let runner = super::c7a_host::require_js_runner()?;
    env.push(("RESTACT_JS_RUNNER_WASM".to_string(), runner.to_string_lossy().into_owned()));
    Some(start_host(&env))
}

/// [`start_js_host`] with the data dir on tmpfs, for a test whose many durable writes would
/// otherwise wait on disk fsync.
pub fn start_js_host_fast(mut env: Vec<(String, String)>) -> Option<HostProc> {
    let runner = super::c7a_host::require_js_runner()?;
    env.push(("RESTACT_JS_RUNNER_WASM".to_string(), runner.to_string_lossy().into_owned()));
    let refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let _boot = boot_guard();
    Some(HostProc::start_fast(&refs))
}

// ── traceparent fixtures ─────────────────────────────────────────────────

/// One inbound W3C context. `trace`/`span` are lowercase hex; `header()` is
/// the `traceparent` value (`00-<trace>-<span>-01`, sampled).
#[derive(Clone, Debug)]
pub struct Tp {
    pub trace: String,
    pub span: String,
}

impl Tp {
    /// A context unique to `(pin, n)`. The trace id's LOW 64 bits are `1`,
    /// so `opentelemetry_sdk` 0.33's `TraceIdRatioBased` (which samples iff
    /// `low64 >> 1 < ratio * 2^63`, `trace/sampler.rs:259`) would ALWAYS
    /// sample it at any ratio > 0 — the "naive ratio sampler" pin 1 must
    /// never let near a remote id.
    pub fn new(pin: u16, n: u32) -> Self {
        let hi: u64 = 0xc8c8_0000_0000_0000 | (u64::from(pin) << 32) | u64::from(n);
        Self {
            trace: format!("{hi:016x}{:016x}", 1u64),
            span: format!("{:016x}", 0x5a5a_0000_0000_0000u64 | (u64::from(pin) << 32) | u64::from(n)),
        }
    }

    pub fn header(&self) -> String {
        format!("00-{}-{}-01", self.trace, self.span)
    }
}

// ── raw HTTP with response headers ───────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Resp {
    pub status: u16,
    /// Every response header, name lowercased, value verbatim.
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Resp {
    pub fn header(&self, name: &str) -> Option<&str> {
        let n = name.to_ascii_lowercase();
        self.headers.iter().find(|(k, _)| *k == n).map(|(_, v)| v.as_str())
    }

    /// The whole response as one searchable text: every header line and the
    /// body.
    pub fn text(&self) -> String {
        let mut s = String::new();
        for (k, v) in &self.headers {
            s.push_str(k);
            s.push_str(": ");
            s.push_str(v);
            s.push('\n');
        }
        s.push('\n');
        s.push_str(&self.body);
        s
    }
}

fn into_resp(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Resp {
    let resp = match r {
        Ok(resp) => resp,
        Err(e) => panic!("request failed to even get a status: {e}"),
    };
    let status = resp.status().as_u16();
    let headers = resp
        .headers()
        .iter()
        .filter_map(|(n, v)| v.to_str().ok().map(|v| (n.as_str().to_ascii_lowercase(), v.to_string())))
        .collect();
    let body = resp.into_body().read_to_string().unwrap_or_default();
    Resp { status, headers, body }
}

/// Send `method url` with `headers` (and `body` when `Some`), returning the
/// full response whatever its status.
pub fn send(method: &str, url: &str, headers: &[(&str, &str)], body: Option<&str>) -> Resp {
    let mut req = ureq::http::Request::builder().method(method).uri(url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let req = req.body(body.unwrap_or("").to_string()).expect("a well-formed test request");
    into_resp(http().run(req))
}

/// `Authorization: Bearer <tok>` + `traceparent` header pairs, as owned
/// strings the caller borrows from.
pub fn hdrs(bearer: Option<&str>, tp: Option<&Tp>) -> Vec<(String, String)> {
    let mut v = Vec::new();
    if let Some(b) = bearer {
        v.push(("Authorization".to_string(), format!("Bearer {b}")));
    }
    if let Some(t) = tp {
        v.push(("traceparent".to_string(), t.header()));
    }
    v
}

pub fn as_refs(v: &[(String, String)]) -> Vec<(&str, &str)> {
    v.iter().map(|(k, val)| (k.as_str(), val.as_str())).collect()
}

/// POST a JS verb to `/v1/modules` as `bearer` with `extra` query pairs after the fixed
/// `verb`/`kind`/`lang` ones, and assert the deploy succeeded. `what` names the deploy in
/// the failure message. Returns the status.
fn deploy_js_query(base: &str, bearer: &str, route: &str, kind: &str, what: &str, extra: &[(&str, &str)], src: &str) -> u16 {
    let mut req = http().post(&format!("{base}/v1/modules"))
        .header("Authorization", &format!("Bearer {bearer}"))
        .header("Content-Type", "text/javascript")
        .query("verb", route)
        .query("kind", kind)
        .query("lang", "text/javascript");
    for (k, v) in extra {
        req = req.query(k, v);
    }
    let r = into_resp(req.send(src));
    assert!(
        (200..300).contains(&r.status),
        "harness: deploying {route} ({what}) must succeed; got {} {}",
        r.status,
        r.body
    );
    r.status
}

/// Deploy a JS verb as `bearer` (a non-anonymous caller is required on an
/// auth-configured host). Returns the status.
// restact#342: not a timing test; the 2 s default 504s on a loaded runner.
pub fn deploy_js(base: &str, bearer: &str, route: &str, kind: &str, src: &str) -> u16 {
    deploy_js_query(base, bearer, route, kind, kind, &[("wall_ms", "30000")], src)
}

/// Like [`deploy_js`], but with an explicit `wall_ms` grant. An uploader who
/// leaves `wall_ms` unset gets `Limits::default()`'s wall-clock budget
/// (2,000 ms, `wasm_exec/types.rs`) — plenty for an ordinary verb, but a
/// heavy synchronous-write loop (`adr0100_c8_bounds.rs`'s `WRITES=400`) has
/// no margin left over shared-box/CI scheduling noise (measured: even a
/// PLAIN 400-write loop with NO tracing at all ranged 435 ms – 2.3 s across
/// 12 rounds on a contended box — orchestrator-requested timing
/// decomposition, 2026-09-29). The ceiling stays `DEFAULT_MAX_VERB_WALL_MS`
/// (30 s) regardless of what is requested here.
pub fn deploy_js_with_wall_ms(base: &str, bearer: &str, route: &str, kind: &str, wall_ms: u64, src: &str) -> u16 {
    let w = wall_ms.to_string();
    deploy_js_query(base, bearer, route, kind, &format!("{kind}, wall_ms={wall_ms}"), &[("wall_ms", &w)], src)
}

/// Like [`deploy_js`], but with an explicit `fuel` grant. Fuel counts only guest
/// instructions, so a verb that busy-waits on a wall-clock deadline burns more of it the
/// faster the host's clock call is: a quicker host runs more loop iterations per second, and
/// the default 200 M fuel can run out well before a 1.5 s spin finishes (about 270 ms
/// measured). Such a verb ends itself at its own `Date.now()` deadline (the wall budget only
/// caps it), so grant fuel enough that the verb's own deadline, not fuel exhaustion, ends it.
pub fn deploy_js_with_fuel(base: &str, bearer: &str, route: &str, kind: &str, fuel: u64, src: &str) -> u16 {
    let f = fuel.to_string();
    // restact#342: the 1.5 s spin must not race the 2 s default wall budget under load.
    deploy_js_query(base, bearer, route, kind, &format!("{kind}, fuel={fuel}"), &[("fuel", &f), ("wall_ms", "30000")], src)
}

// ── OTLP/JSON span readers ───────────────────────────────────────────────

fn hex_field(span: &serde_json::Value, key: &str) -> String {
    let s = span.get(key).and_then(|v| v.as_str()).unwrap_or("").to_ascii_lowercase();
    if s.chars().all(|c| c == '0') {
        String::new()
    } else {
        s
    }
}

pub fn span_id(span: &serde_json::Value) -> String {
    hex_field(span, "spanId")
}

/// `parentSpanId`, `""` when absent or all zeros (a root).
pub fn parent_span_id(span: &serde_json::Value) -> String {
    hex_field(span, "parentSpanId")
}

/// OTLP JSON encodes `fixed32` `flags` as a number.
pub fn flags(v: &serde_json::Value) -> u64 {
    v.get("flags")
        .and_then(|f| f.as_u64().or_else(|| f.as_str().and_then(|s| s.parse().ok())))
        .unwrap_or(0)
}

/// OTLP JSON encodes `fixed64` times as decimal strings.
fn nanos(span: &serde_json::Value, key: &str) -> u64 {
    span.get(key)
        .and_then(|v| v.as_str().and_then(|s| s.parse().ok()).or_else(|| v.as_u64()))
        .unwrap_or(0)
}

pub fn start_ns(span: &serde_json::Value) -> u64 {
    nanos(span, "startTimeUnixNano")
}

pub fn end_ns(span: &serde_json::Value) -> u64 {
    nanos(span, "endTimeUnixNano")
}

fn attr_value<'a>(span: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    span.get("attributes")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .find(|a| a.get("key").and_then(|k| k.as_str()) == Some(key))
        .and_then(|a| a.get("value"))
}

pub fn attr_str(span: &serde_json::Value, key: &str) -> Option<String> {
    attr_value(span, key)
        .and_then(|v| v.get("stringValue"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// `intValue` is an int64, which OTLP JSON encodes as a decimal STRING.
/// An integer-valued attribute, whichever OTLP encoding carries it: today
/// the host records `http.response.status_code` through `tracing`'s Display
/// path, so it is exported as a `stringValue` ("202"), not an `intValue`.
/// The pins read the number, not the encoding.
pub fn attr_int(span: &serde_json::Value, key: &str) -> Option<i64> {
    let a = attr_value(span, key)?;
    let v = a.get("intValue").or_else(|| a.get("stringValue"))?;
    v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

/// One exported link: `(traceId, spanId, flags)`, ids lowercase hex.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub trace: String,
    pub span: String,
    pub flags: u64,
}

pub fn links(span: &serde_json::Value) -> Vec<Link> {
    span.get("links")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .map(|l| Link {
            trace: hex_field(l, "traceId"),
            span: hex_field(l, "spanId"),
            flags: flags(l),
        })
        .collect()
}

/// Every exported span in trace `tid`.
pub fn spans_in(reqs: &[Recorded], tid: &str) -> Vec<serde_json::Value> {
    spans(reqs).into_iter().filter(|s| trace_id(s) == tid).collect()
}

/// Every exported span carrying a link into trace `tid`.
pub fn spans_linking_to(reqs: &[Recorded], tid: &str) -> Vec<serde_json::Value> {
    spans(reqs)
        .into_iter()
        .filter(|s| links(s).iter().any(|l| l.trace == tid))
        .collect()
}

pub fn named<'a>(all: &'a [serde_json::Value], name: &str) -> Vec<&'a serde_json::Value> {
    all.iter().filter(|s| span_name(s) == name).collect()
}

/// The `traceId` of every exported log record whose scope (= the event's
/// `tracing` target, C.7b) is `scope`.
pub fn log_trace_ids(reqs: &[Recorded], scope: &str) -> Vec<String> {
    super::otlp_stub::log_records(reqs)
        .into_iter()
        .filter(|r| r.scope == scope)
        .map(|r| r.trace_id())
        .collect()
}

/// A compact one-line-per-span dump for failure messages: name, trace,
/// span, parent, flags, parent_source, links.
pub fn dump(all: &[serde_json::Value]) -> String {
    if all.is_empty() {
        return "<no spans>".to_string();
    }
    all.iter()
        .map(|s| {
            format!(
                "{} status={:?} trace={} span={} parent={:?} flags={:#x} parent_source={:?} links={:?}",
                span_name(s),
                attr_value(s, "http.response.status_code"),
                trace_id(s),
                span_id(s),
                parent_span_id(s),
                flags(s),
                attr_str(s, "restact.trace.parent_source"),
                links(s).iter().map(|l| format!("{}/{}", l.trace, l.span)).collect::<Vec<_>>()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Is `tid` a real (32-hex, non-zero) trace id?
pub fn is_trace_id(tid: &str) -> bool {
    tid.len() == 32 && tid.chars().all(|c| c.is_ascii_hexdigit()) && tid.chars().any(|c| c != '0')
}

/// SIGTERM the host, wait (bounded) for it to exit — its `TelemetryGuard`
/// drop flushes traces, metrics and logs within ADR-0100 D12's 2 s bound — then
/// return every request the stub received. Every pin reads the stub through
/// this, AFTER the host is gone, so no absence assertion races a batch
/// schedule and no presence assertion depends on one.
pub fn collect(stub: &OtlpStub, host: &mut HostProc) -> Vec<Recorded> {
    host.sigterm();
    let exited = host.wait_exit(Duration::from_secs(30));
    assert!(
        exited.is_some(),
        "harness: the host did not exit within 30 s of SIGTERM; stderr:\n{}",
        host.stderr_text()
    );
    // Let the stub's per-connection threads record the final export bodies.
    std::thread::sleep(Duration::from_millis(500));
    stub.requests()
}

/// The JSON stderr lines of `stderr` (non-JSON lines skipped).
pub fn json_lines(stderr: &str) -> Vec<serde_json::Value> {
    stderr
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(serde_json::Value::is_object)
        .collect()
}

pub fn jstr<'a>(line: &'a serde_json::Value, key: &str) -> &'a str {
    line.get(key).and_then(|v| v.as_str()).unwrap_or("")
}

/// Every 32-hex run in `text` (a crude id scanner for the correlation line).
pub fn hex32_runs(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_hexdigit() {
            let start = i;
            while i < b.len() && b[i].is_ascii_hexdigit() {
                i += 1;
            }
            if i - start == 32 {
                out.push(text[start..i].to_ascii_lowercase());
            }
        } else {
            i += 1;
        }
    }
    out
}

// ── driving a RESTACT_WORKER child directly ──────────────────────────────

/// Deploy `src` at `route` into the data dir `data` through a short-lived,
/// no-endpoint, anonymous-open host (the C.7a D2 (iii) seeding pattern), then
/// stop it so a directly-driven worker owns the dir alone. `None` = the
/// js-runner is missing and `RESTACT_REQUIRE_JS` is unset (a skip).
pub fn seed_js_verb(data: &std::path::Path, route: &str, kind: &str, src: &str) -> Option<()> {
    let runner = super::c7a_host::require_js_runner()?;
    let runner = runner.to_string_lossy().into_owned();
    let mut seed = {
        let _boot = boot_guard();
        HostProc::start_in(data, &[("RESTACT_JS_RUNNER_WASM", runner.as_str())])
    };
    let st = seed.deploy_js(route, kind, src);
    assert!((200..300).contains(&st), "harness: seeding {route} answered {st}");
    seed.sigterm();
    assert!(seed.wait_exit(Duration::from_secs(20)).is_some(), "harness: the seed host must stop");
    Some(())
}

/// One directly-driven worker run.
pub struct WorkerRun {
    pub status: std::process::ExitStatus,
    /// The raw stdout: one `reply` frame (u32 big-endian length, type byte 3, the `WireResponse` JSON).
    pub stdout_raw: Vec<u8>,
    /// `stdout_raw` for a message, lossy.
    pub stdout: String,
    pub stderr: String,
}

impl WorkerRun {
    /// The `WireResponse` in the worker's one `reply` frame, if stdout is exactly that frame.
    pub fn response(&self) -> Option<serde_json::Value> {
        let b = &self.stdout_raw;
        let len = u32::from_be_bytes(b.get(..4)?.try_into().ok()?) as usize;
        (b.len() == 4 + len && b.get(4) == Some(&3)).then(|| serde_json::from_slice(&b[5..]).ok()).flatten()
    }
    pub fn ok(&self) -> bool {
        self.response().and_then(|r| r.get("ok").and_then(serde_json::Value::as_bool)) == Some(true)
    }
}

/// Run the REAL binary as a `RESTACT_WORKER=1` child over `data` — a real
/// `WireRequest` for `root` with `input` on stdin, `extra_env` in its OWN
/// environment (every OTEL_*/RESTACT_* knob `c7a_host::STRIPPED_ENV` lists is
/// removed first, so the child sees only what the pin sets) — and wait for it
/// (bounded, 120 s: it compiles the js-runner itself).
pub fn run_worker(data: &std::path::Path, extra_env: &[(&str, &str)], root: &str, input: &str) -> WorkerRun {
    use std::io::Write as _;
    let runner = super::c7a_host::require_js_runner().expect("run_worker needs the js-runner");
    super::c7a_host::seed_stripe_key(data);
    let mut cmd = super::c7a_host::base_command(data, super::c7a_host::free_port());
    cmd.env_remove("TRACEPARENT")
        .env("RESTACT_WORKER", "1")
        .env("RESTACT_QUOTA_OBJECTS", "off")
        .env("RESTACT_QUOTA_STORAGE_BYTES", "off")
        .env("RESTACT_ANCESTRY_GUARD", "off")
        .envs(super::c7a_host::WASI_CAP_ENV)
        .env("RESTACT_JS_RUNNER_WASM", &runner)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn restactd as a worker");
    let wire = serde_json::json!({
        "root": root,
        "input_b64": base64::engine::general_purpose::STANDARD.encode(input.as_bytes()),
        "principal": null,
        "required": null,
        "parent_pid": std::process::id(),
        "confinement": "skip",
    });
    // One `request` frame: u32 big-endian length (type byte plus payload), type byte 0, the JSON.
    let payload = wire.to_string();
    let mut frame = (payload.len() as u32 + 1).to_be_bytes().to_vec();
    frame.push(0);
    frame.extend_from_slice(payload.as_bytes());
    child.stdin.take().expect("worker stdin").write_all(&frame).expect("write the request frame");
    // Drain both pipes on threads so a chatty child never blocks on a full pipe.
    let mut out_pipe = child.stdout.take().expect("stdout");
    let mut err_pipe = child.stderr.take().expect("stderr");
    let out_t = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = std::io::Read::read_to_end(&mut out_pipe, &mut b);
        b
    });
    let err_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut err_pipe, &mut s);
        s
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(st) = child.try_wait().expect("try_wait") {
            break st;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            break child.wait().expect("wait after kill");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stdout_raw = out_t.join().unwrap_or_default();
    WorkerRun { status, stdout: String::from_utf8_lossy(&stdout_raw).into_owned(), stdout_raw, stderr: err_t.join().unwrap_or_default() }
}
