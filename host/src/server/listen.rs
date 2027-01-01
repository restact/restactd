//! The owned accept loop: a cap on open connections (reset at accept), a header-read deadline that
//! also closes idle keep-alive connections, a send-stall deadline, the request-head limit, the
//! open-file plan that backs the cap, and the two-loop shutdown contract. axum's own loop reaches
//! none of hyper's connection options, so this one builds the HTTP/1 connection itself (ADR-0166).

use crate::response_budget::SEND_BUFFER_VAR;
use crate::telemetry::facade::TARGET_BOOT;
use axum::Router;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};
use tokio::time::Sleep;

/// A head (request line plus headers) still incomplete once this much is buffered is a bare `431`.
/// Not configurable: the per-connection memory bound derives from it.
pub(crate) const MAX_REQUEST_HEAD_BYTES: usize = 128 * 1024;
/// Doubles as the keep-alive idle close; the pooled clients' idle timeout sits well under it.
pub(crate) const DEFAULT_HEADER_READ_TIMEOUT_MS: u64 = 75_000;
const DEFAULT_SEND_TIMEOUT_MS: u64 = 60_000;
const DEFAULT_MAX_CONNECTIONS: u64 = 1024;
const MIN_DEADLINE_MS: u64 = 1000;
/// hyper computes `now + timeout`, and a huge `Duration` overflows `Instant`.
const MAX_DEADLINE_MS: u64 = 86_400_000;
/// Descriptors the cap does not account for: store, blob, cache and log files plus the listener.
const BASE_HEADROOM: u64 = 1024;
const WORKER_FDS_PER_PERMIT: u64 = 4;
/// The probe listener's own 8 connections and its listener.
const PROBE_FDS: u64 = 9;
const REFUSAL_LOG_SECS: u64 = 10;

const MAX_CONNECTIONS_VAR: &str = "RESTACT_MAX_CONNECTIONS";
const MAX_PER_SOURCE_VAR: &str = "RESTACT_MAX_CONNECTIONS_PER_SOURCE";
const HEADER_VAR: &str = "RESTACT_HEADER_READ_TIMEOUT_MS";
const SEND_VAR: &str = "RESTACT_SEND_TIMEOUT_MS";

// ------------------------------------------------------------------ parsing

/// `unset` is the default, `off` or `0` no cap, a whole number up to the semaphore ceiling that cap.
pub(crate) fn parse_max_connections(raw: Option<&str>) -> Result<Option<usize>, String> {
    if raw.is_some_and(|r| r.trim() == "off") {
        return Ok(None);
    }
    match crate::boot::parse_count_strict(MAX_CONNECTIONS_VAR, raw, DEFAULT_MAX_CONNECTIONS)? {
        0 => Ok(None),
        n => Ok(Some(n)),
    }
}

/// `unset`, `off` or `0` no share; otherwise a whole number, at most the global cap when that is on (a larger
/// share could never bind and is a typo).
pub(crate) fn parse_max_connections_per_source(
    raw: Option<&str>,
    global: Option<usize>,
) -> Result<Option<usize>, String> {
    if raw.is_none() || raw.is_some_and(|r| r.trim() == "off") {
        return Ok(None);
    }
    match crate::boot::parse_count_strict(MAX_PER_SOURCE_VAR, raw, 0)? {
        0 => Ok(None),
        n => match global {
            Some(g) if n > g => Err(format!(
                "{MAX_PER_SOURCE_VAR}={n} is above the connection cap of {g} ({MAX_CONNECTIONS_VAR}, {DEFAULT_MAX_CONNECTIONS} by default), so the share could never bind; refusing to start"
            )),
            _ => Ok(Some(n)),
        },
    }
}

/// `off` or `0` no deadline; otherwise milliseconds in `1000..=86_400_000`.
pub(crate) fn parse_deadline_ms(key: &str, raw: Option<&str>, default_ms: u64) -> Result<Option<Duration>, String> {
    if raw.is_some_and(|r| r.trim() == "off") {
        return Ok(None);
    }
    match crate::boot::parse_u64_strict(key, raw, default_ms)? {
        0 => Ok(None),
        n if n < MIN_DEADLINE_MS => Err(format!(
            "{key}={n} is in milliseconds; below {MIN_DEADLINE_MS} would close connections before a request can arrive; refusing to start"
        )),
        n if n > MAX_DEADLINE_MS => {
            Err(format!("{key}={n} is above {MAX_DEADLINE_MS} (24 hours); use `off` for no deadline; refusing to start"))
        }
        n => Ok(Some(Duration::from_millis(n))),
    }
}

/// The probe listener's address: a literal loopback IP and a nonzero port, never the main port.
pub(crate) fn parse_probe_bind(raw: Option<&str>, main_bind: &str) -> Result<Option<SocketAddr>, String> {
    const VAR: &str = "RESTACT_PROBE_BIND";
    let Some(raw) = raw else { return Ok(None) };
    let v = raw.trim();
    if v == "off" {
        return Ok(None);
    }
    let bad = || {
        format!(
            "{VAR}='{}' is not a loopback IP address with a nonzero port; the probe listener is loopback-only; refusing to start",
            crate::egress::escape_field(raw)
        )
    };
    let addr: SocketAddr = v.parse().map_err(|_| bad())?;
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err(bad());
    }
    let main_port = main_bind.rsplit(':').next().and_then(|p| p.parse::<u16>().ok());
    if main_port == Some(addr.port()) {
        return Err(format!(
            "{VAR} port {} is the port of RESTACT_BIND; the probe listener needs its own port; refusing to start",
            addr.port()
        ));
    }
    Ok(Some(addr))
}

// ------------------------------------------------------------ open-file plan

/// What the boot should do about the open-file limit, computed without touching the process.
#[derive(Debug)]
pub(crate) struct NofilePlan {
    /// The new soft limit, when one is needed and the hard limit allows a higher one.
    pub raise_to: Option<u64>,
    /// The hard limit as read (`None` is unlimited); passed back unchanged to `setrlimit`.
    pub hard: Option<u64>,
    pub effective_cap: usize,
    pub warnings: Vec<String>,
}

/// Descriptors the host needs besides the connections, and a warning for a bound the sum lacks.
pub(crate) fn headroom(isolation: bool, wasm_permits: u64, probe: bool) -> (u64, Vec<String>) {
    let mut n = BASE_HEADROOM;
    let mut warnings = Vec::new();
    if isolation {
        if wasm_permits == 0 {
            warnings.push(
                "warning: RESTACT_ISOLATION=process with RESTACT_MAX_WASM_INFLIGHT=0 runs unbounded workers, so the open-file allowance for their pipes is not counted"
                    .to_string(),
            );
        } else {
            n = n.saturating_add(WORKER_FDS_PER_PERMIT.saturating_mul(wasm_permits));
        }
    }
    if probe {
        n = n.saturating_add(PROBE_FDS);
    }
    (n, warnings)
}

/// Plans the raise of the soft open-file limit to `cap + headroom` and clamps the cap when even the
/// raised limit falls short, so the cap binds before `EMFILE`. All arithmetic saturates.
pub(crate) fn nofile_plan(soft: Option<u64>, hard: Option<u64>, cap: usize, headroom: u64) -> NofilePlan {
    let unchanged = |effective_cap| NofilePlan { raise_to: None, hard, effective_cap, warnings: Vec::new() };
    let needed = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(headroom);
    let Some(soft) = soft else { return unchanged(cap) };
    if soft >= needed {
        return unchanged(cap);
    }
    let target = hard.map_or(needed, |h| h.min(needed));
    let raise_to = (target > soft).then_some(target);
    let soft_after = soft.max(target);
    if soft_after >= needed {
        return NofilePlan { raise_to, hard, effective_cap: cap, warnings: Vec::new() };
    }
    let by_headroom = soft_after.saturating_sub(headroom);
    let floor = soft_after / 2;
    let effective = usize::try_from(by_headroom.max(floor)).unwrap_or(usize::MAX).min(cap).max(1);
    let hard_text = hard.map_or_else(|| "unlimited".to_string(), |h| h.to_string());
    let mut warning = format!(
        "warning: {MAX_CONNECTIONS_VAR}={cap} needs about {needed} open files but the soft limit is {soft_after} (hard limit {hard_text}); the effective cap is {effective}. Raise the hard limit (LimitNOFILE= in systemd, docker run --ulimit nofile=, ulimit -Hn) to serve the configured cap"
    );
    if floor > by_headroom {
        warning.push_str(&format!(
            "; the soft limit is below twice the {headroom} descriptors the host needs besides connections, so EMFILE can still come before the cap"
        ));
    }
    NofilePlan { raise_to, hard, effective_cap: effective, warnings: vec![warning] }
}

/// The plan applied to this process: reads the limits, raises the soft one, and returns the
/// effective cap with the log lines (info, warnings).
#[cfg(unix)]
fn apply_nofile_limit(cap: usize, headroom: u64) -> (usize, Vec<String>, Vec<String>) {
    use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};
    let read = getrlimit(Resource::Nofile);
    let mut plan = nofile_plan(read.current, read.maximum, cap, headroom);
    let mut infos = Vec::new();
    if let Some(new) = plan.raise_to {
        let limit = Rlimit { current: Some(new), maximum: plan.hard };
        match setrlimit(Resource::Nofile, limit) {
            Ok(()) => {
                let old = read.current.map_or_else(|| "unlimited".to_string(), |v| v.to_string());
                let hard = read.maximum.map_or_else(|| "unlimited".to_string(), |v| v.to_string());
                infos.push(format!(
                    "open-file limit raised from {old} to {new} (hard limit {hard}) for {cap} connections"
                ));
            }
            Err(e) => {
                plan = nofile_plan(read.current, read.current, cap, headroom);
                plan.warnings.push(format!("warning: could not raise the open-file limit to {new}: {e}"));
            }
        }
    }
    (plan.effective_cap, infos, plan.warnings)
}

#[cfg(not(unix))]
fn apply_nofile_limit(cap: usize, _headroom: u64) -> (usize, Vec<String>, Vec<String>) {
    (cap, Vec::new(), Vec::new())
}

/// A warning when the cap binds before the in-flight and SSE limits can fill; `0` is a limit that is off.
pub(crate) fn cap_below_limits_warning(
    effective_cap: usize,
    max_inflight: usize,
    sse_streams: usize,
) -> Option<String> {
    let wanted = max_inflight.saturating_add(sse_streams);
    (effective_cap < wanted).then(|| {
        format!(
            "warning: {MAX_CONNECTIONS_VAR}={effective_cap} is below RESTACT_MAX_INFLIGHT ({max_inflight}) plus RESTACT_MAX_SSE_STREAMS ({sse_streams}); the connection cap binds before those limits can fill"
        )
    })
}

// ------------------------------------------------------------------ limits

#[derive(Clone, Copy, Debug)]
pub(crate) struct ConnLimits {
    /// `None` is no cap.
    pub max_connections: Option<usize>,
    /// The most open connections one source may hold; `None` is no share (ADR-0166).
    pub max_per_source: Option<usize>,
    pub header_read: Option<Duration>,
    pub send_stall: Option<Duration>,
    pub head_bytes: usize,
    /// How long the connections still open at shutdown may take to finish, from the signal; `None` is no bound.
    pub drain: Option<Duration>,
    /// The `SO_SNDBUF` set on each accepted socket; `None` leaves the kernel to autotune (ADR-0169).
    pub send_buffer: Option<usize>,
}

fn raw_env(key: &str) -> Option<String> {
    std::env::var_os(key).map(|v| v.to_string_lossy().into_owned())
}

fn ms_text(d: Option<Duration>) -> String {
    d.map_or_else(|| "off".to_string(), |d| format!("{} ms", d.as_millis()))
}

/// Parses the three variables (a bad value refuses to start), applies the open-file plan and logs
/// the boot lines. `max_inflight` and `sse_streams` are 0 when off.
pub(crate) fn limits_from_env(
    process_isolation: bool,
    wasm_permits: usize,
    max_inflight: usize,
    sse_streams: usize,
    probe: Option<SocketAddr>,
) -> Result<ConnLimits, String> {
    let configured = parse_max_connections(raw_env(MAX_CONNECTIONS_VAR).as_deref())?;
    let max_per_source = parse_max_connections_per_source(raw_env(MAX_PER_SOURCE_VAR).as_deref(), configured)?;
    let header_read = parse_deadline_ms(HEADER_VAR, raw_env(HEADER_VAR).as_deref(), DEFAULT_HEADER_READ_TIMEOUT_MS)?;
    let send_stall = parse_deadline_ms(SEND_VAR, raw_env(SEND_VAR).as_deref(), DEFAULT_SEND_TIMEOUT_MS)?;
    let send_buffer = crate::response_budget::parse_send_buffer(raw_env(SEND_BUFFER_VAR).as_deref())?;

    let mut infos = Vec::new();
    let mut warnings = Vec::new();
    let mut open_files = String::new();
    let max_connections = match configured {
        None => {
            warnings.push(format!(
                "warning: {MAX_CONNECTIONS_VAR} is off; open connections are bounded only by the process's descriptor limit, and a flood can exhaust it"
            ));
            None
        }
        Some(cap) => {
            let (head, head_warnings) =
                headroom(process_isolation, u64::try_from(wasm_permits).unwrap_or(u64::MAX), probe.is_some());
            warnings.extend(head_warnings);
            let (effective, nofile_infos, nofile_warnings) = apply_nofile_limit(cap, head);
            infos.extend(nofile_infos);
            warnings.extend(nofile_warnings);
            warnings.extend(cap_below_limits_warning(effective, max_inflight, sse_streams));
            #[cfg(unix)]
            {
                let now = rustix::process::getrlimit(rustix::process::Resource::Nofile);
                let show = |v: Option<u64>| v.map_or_else(|| "unlimited".to_string(), |v| v.to_string());
                open_files = format!(", open files {}/{} (soft/hard)", show(now.current), show(now.maximum));
            }
            Some(effective)
        }
    };
    if header_read.is_none() {
        warnings.push(format!(
            "warning: {HEADER_VAR} is off; idle and slow clients hold connections until the cap, and a client that never sends keeps one forever"
        ));
    }
    if send_stall.is_none() {
        warnings.push(format!(
            "warning: {SEND_VAR} is off; a client that stops reading a response holds its connection and the response body until it disconnects"
        ));
    }
    match send_buffer {
        Some(want) => {
            let (got, warning) = probe_send_buffer(want)?;
            infos.push(format!("send buffer: requested {want} bytes, kernel reports {got}"));
            warnings.extend(warning);
        }
        None => {
            infos.push("send buffer: kernel default (autotuning)".to_string());
            warnings.push(format!(
                "warning: {SEND_BUFFER_VAR} is off; each connection's kernel send queue is bounded only by net.ipv4.tcp_wmem"
            ));
        }
    }
    let cap_text = match (configured, max_connections) {
        (Some(c), Some(e)) if c != e => format!("{e} (effective; configured {c})"),
        (_, Some(e)) => e.to_string(),
        _ => "off".to_string(),
    };
    let probe_text = probe.map_or_else(|| "off".to_string(), |a| format!("on {a}"));
    tracing::info!(
        target: TARGET_BOOT,
        "connection limits: max connections {cap_text}, header-read timeout {}, send timeout {}, head limit {} bytes{open_files}, probe listener {probe_text}",
        ms_text(header_read),
        ms_text(send_stall),
        MAX_REQUEST_HEAD_BYTES,
    );
    if let Some(n) = max_per_source {
        tracing::info!(target: TARGET_BOOT, "{MAX_PER_SOURCE_VAR}={n}: one source (an IPv4 address, or an IPv6 /64) may hold at most {n} open connections");
    }
    for line in infos {
        tracing::info!(target: TARGET_BOOT, "{line}");
    }
    for line in warnings {
        tracing::warn!(target: TARGET_BOOT, "{line}");
    }
    Ok(ConnLimits {
        max_connections,
        max_per_source,
        header_read,
        send_stall,
        head_bytes: MAX_REQUEST_HEAD_BYTES,
        // The request timeout sets it, and `serve` knows that one.
        drain: None,
        send_buffer,
    })
}

/// Sets `SO_SNDBUF` on an unconnected socket and reads it back, so a platform that cannot set it fails once at
/// boot. Returns the kernel's value and a warning when it is below what the request should give: the request
/// itself, or on Linux twice it (the kernel doubles it, silently capped by `net.core.wmem_max`).
pub(crate) fn probe_send_buffer(want: usize) -> Result<(usize, Option<String>), String> {
    let fatal = |e: io::Error| {
        format!(
            "{SEND_BUFFER_VAR}={want}: the kernel refused the send buffer on a test socket ({e}); refusing to start"
        )
    };
    let sock = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).map_err(fatal)?;
    sock.set_send_buffer_size(want).map_err(fatal)?;
    let got = sock.send_buffer_size().map_err(fatal)?;
    // Linux doubles the request but clamps the stored value to i32::MAX / 2 before doubling (ADR-0169).
    let expect = if cfg!(target_os = "linux") { want.min(i32::MAX as usize / 2) * 2 } else { want };
    let warning = (got < expect).then(|| {
        format!("warning: the kernel reports a send buffer of {got} bytes for {SEND_BUFFER_VAR}={want}, below the {expect} expected; net.core.wmem_max may cap it")
    });
    Ok((got, warning))
}

/// Applies the configured send buffer to an accepted socket (ADR-0169). Set per socket rather than relying on
/// the listener's value being inherited.
pub(crate) fn apply_send_buffer(stream: &TcpStream, bytes: Option<usize>) -> io::Result<()> {
    match bytes {
        Some(n) => socket2::SockRef::from(stream).set_send_buffer_size(n),
        None => Ok(()),
    }
}

/// The probe listener's fixed bounds: its own 8 connections, never counted in the main cap.
pub(crate) fn probe_limits(send_buffer: Option<usize>) -> ConnLimits {
    let five = Some(Duration::from_secs(5));
    ConnLimits {
        max_connections: Some(8),
        max_per_source: None,
        header_read: five,
        send_stall: five,
        head_bytes: 16 * 1024,
        drain: five,
        send_buffer,
    }
}

/// The probe listener's address from the environment, or `None` when it is off.
pub(crate) fn probe_bind_from_env(main_bind: &str) -> Result<Option<SocketAddr>, String> {
    parse_probe_bind(raw_env("RESTACT_PROBE_BIND").as_deref(), main_bind)
}

// ------------------------------------------------------------ stats and log

/// Throttles the refusal line: the first refusal logs at once, then at most one line per 10 s
/// carrying every refusal since the last. Atomics only, on a monotonic seconds value.
#[derive(Default)]
pub(crate) struct RefusalLog {
    pending: AtomicU64,
    /// Seconds of the last line plus one; 0 means none yet.
    last: AtomicU64,
    base: OnceLock<Instant>,
}

impl RefusalLog {
    /// Records a refusal at `now` seconds; returns the count to log when a line is due.
    pub(crate) fn note(&self, now: u64) -> Option<u64> {
        self.note_within(now, REFUSAL_LOG_SECS)
    }

    /// [`Self::note`] with a window of `window` seconds. `now` may be wall-clock time: a clock set back by
    /// the window or more makes a line due, so it cannot silence the log.
    pub(crate) fn note_within(&self, now: u64, window: u64) -> Option<u64> {
        self.pending.fetch_add(1, Ordering::AcqRel);
        let last = self.last.load(Ordering::Acquire);
        if last != 0 && now.abs_diff(last - 1) < window {
            return None;
        }
        // Losing the exchange means another refusal took the line.
        self.last.compare_exchange(last, now.saturating_add(1), Ordering::AcqRel, Ordering::Acquire).ok()?;
        Some(self.pending.swap(0, Ordering::AcqRel))
    }

    fn note_now(&self) -> Option<u64> {
        let base = *self.base.get_or_init(Instant::now);
        self.note(base.elapsed().as_secs())
    }
}

/// Counters one loop keeps; the tests and the refusal line read them.
#[derive(Default)]
pub(crate) struct ConnStats {
    open: AtomicUsize,
    refused: AtomicUsize,
    finished: AtomicBool,
    refusals: RefusalLog,
    /// Connections reset because the send buffer could not be set, throttled apart from the cap's refusals.
    send_buffer_refusals: RefusalLog,
    /// Connections reset because `TCP_NODELAY` could not be set, throttled the same way.
    nodelay_refusals: RefusalLog,
    /// Accepted sockets that read back `TCP_NODELAY` on when hyper takes them.
    #[cfg(test)]
    nodelay: AtomicUsize,
    /// Connections reset by the per-source share, throttled apart from the global cap's line.
    share_refusals: RefusalLog,
}

impl ConnStats {
    pub(crate) fn open(&self) -> usize {
        self.open.load(Ordering::Acquire)
    }
    #[cfg(test)]
    pub(crate) fn refused(&self) -> usize {
        self.refused.load(Ordering::Acquire)
    }
    #[cfg(test)]
    pub(crate) fn nodelay(&self) -> usize {
        self.nodelay.load(Ordering::Acquire)
    }
    /// True once the loop has drained every connection and is about to return.
    #[cfg(test)]
    pub(crate) fn finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }
}

/// Counts one open connection for as long as it lives, on every exit path.
struct OpenGuard(Arc<ConnStats>);

impl OpenGuard {
    fn new(stats: &Arc<ConnStats>) -> Self {
        stats.open.fetch_add(1, Ordering::AcqRel);
        Self(stats.clone())
    }
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::AcqRel);
    }
}

// ------------------------------------------------------------ per-source share

/// What counts as one source: an IPv4 address (an IPv4-mapped IPv6 one folds into it) or an IPv6 /64.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SourceKey {
    V4(std::net::Ipv4Addr),
    V6Prefix(u64),
}

pub(crate) fn source_key(ip: std::net::IpAddr) -> SourceKey {
    match ip.to_canonical() {
        std::net::IpAddr::V4(a) => SourceKey::V4(a),
        std::net::IpAddr::V6(a) => {
            let o = a.octets();
            SourceKey::V6Prefix(u64::from_be_bytes([o[0], o[1], o[2], o[3], o[4], o[5], o[6], o[7]]))
        }
    }
}

/// Open connections per source; an entry is removed when its count reaches 0, so the map is bounded by the
/// open connections. The lock is never held across an await.
pub(crate) type ShareMap = Arc<std::sync::Mutex<std::collections::HashMap<SourceKey, usize>>>;

/// One counted connection of a source, released on every exit path.
pub(crate) struct ShareGuard {
    map: ShareMap,
    key: SourceKey,
}

impl ShareGuard {
    /// `None` when the source already holds `max` connections.
    pub(crate) fn try_take(map: &ShareMap, key: SourceKey, max: usize) -> Option<Self> {
        let mut m = map.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Checked before the insert, so a refused source leaves no entry behind.
        if m.get(&key).copied().unwrap_or(0) >= max {
            return None;
        }
        *m.entry(key).or_insert(0) += 1;
        Some(Self { map: map.clone(), key })
    }

    #[cfg(test)]
    pub(crate) fn entries(map: &ShareMap) -> usize {
        map.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len()
    }
}

impl Drop for ShareGuard {
    fn drop(&mut self) {
        let mut m = self.map.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(n) = m.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.key);
            }
        }
    }
}

// ----------------------------------------------------------- send-stall guard

/// An IO that can drop its queued data with a reset when closed.
pub(crate) trait ResetOnClose {
    fn reset_on_close(&mut self);
}

impl ResetOnClose for TcpStream {
    fn reset_on_close(&mut self) {
        let _ = self.set_zero_linger();
    }
}

#[cfg(test)]
impl ResetOnClose for tokio::io::DuplexStream {
    fn reset_on_close(&mut self) {}
}

/// Cuts a connection whose writes make no progress for the deadline: a client that stopped reading.
/// The timer runs only while a write is `Pending`, so a slow handler or a stream to a reading client
/// never trips it.
pub(crate) struct SendStallGuard<T> {
    io: T,
    deadline: Option<Duration>,
    stall: Option<Pin<Box<Sleep>>>,
}

impl<T> SendStallGuard<T> {
    pub(crate) fn new(io: T, deadline: Duration) -> Self {
        Self { io, deadline: Some(deadline), stall: None }
    }

    /// The same IO type with no deadline, for `off`.
    fn unbounded(io: T) -> Self {
        Self { io, deadline: None, stall: None }
    }
}

impl<T: ResetOnClose> SendStallGuard<T> {
    fn track<R>(&mut self, cx: &mut Context<'_>, r: Poll<io::Result<R>>) -> Poll<io::Result<R>> {
        let Some(deadline) = self.deadline else { return r };
        match r {
            Poll::Pending => {
                let sleep = self.stall.get_or_insert_with(|| Box::pin(tokio::time::sleep(deadline)));
                if sleep.as_mut().poll(cx).is_ready() {
                    self.stall = None;
                    self.io.reset_on_close();
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "send stalled: the client stopped reading",
                    )));
                }
                Poll::Pending
            }
            done => {
                self.stall = None;
                done
            }
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for SendStallGuard<T> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin + ResetOnClose> AsyncWrite for SendStallGuard<T> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.io).poll_write(cx, buf);
        this.track(cx, r)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.io).poll_write_vectored(cx, bufs);
        this.track(cx, r)
    }

    /// Without this hyper would flatten every response body into its write buffer.
    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

// ------------------------------------------------------------------ the loop

/// Resolves once the watch holds `true` (or its sender is gone).
pub(crate) async fn when_stopped(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|v| *v).await;
}

fn is_connection_error(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset
    )
}

/// Resolves once the watch holds `true`. A dropped sender is not that.
pub(crate) async fn when_set(mut rx: watch::Receiver<bool>) {
    let gone = rx.wait_for(|v| *v).await.is_err();
    if gone {
        std::future::pending::<()>().await;
    }
}

/// Accepts connections until `shutdown`, then stops accepting and returns once every connection has
/// finished. `limits.drain` after the shutdown, or when `hurry` resolves, the ones still open are closed.
/// Over the cap a connection is reset before any byte is read or written.
pub(crate) async fn serve_with_limits(
    listener: TcpListener,
    app: Router,
    limits: ConnLimits,
    stats: Arc<ConnStats>,
    shutdown: impl Future<Output = ()>,
    hurry: impl Future<Output = ()>,
) {
    let mut builder = http1::Builder::new();
    // `off` passes `None` on purpose: with a timer set, hyper's default is 30 s.
    builder.timer(TokioTimer::new()).header_read_timeout(limits.header_read).max_buf_size(limits.head_bytes);
    // hyper copies each response frame into its own buffer unless its writes are vectored, which would hold a
    // second copy of every body the response budget already charges (ADR-0169).
    builder.writev(true);
    let permits = limits.max_connections.map(|n| Arc::new(Semaphore::new(n)));
    let shares: ShareMap = ShareMap::default();
    let mut make_svc = app.into_make_service_with_connect_info::<SocketAddr>();
    let graceful = GracefulShutdown::new();
    let (cut_tx, cut_rx) = watch::channel(false);
    tokio::pin!(shutdown);
    loop {
        let accepted = tokio::select! {
            biased;
            () = &mut shutdown => break,
            r = listener.accept() => r,
        };
        let (stream, peer) = match accepted {
            Ok(x) => x,
            Err(e) if is_connection_error(&e) => continue,
            Err(e) => {
                tracing::error!(target: TARGET_BOOT, "accept failed: {e}; backing off 1s");
                tokio::select! {
                    biased;
                    () = &mut shutdown => break,
                    () = tokio::time::sleep(Duration::from_secs(1)) => continue,
                }
            }
        };
        // Before the global permit, so a source over its share never holds a slot the others could use.
        let share = match limits.max_per_source {
            None => None,
            Some(max) => match ShareGuard::try_take(&shares, source_key(peer.ip()), max) {
                Some(g) => Some(g),
                None => {
                    let _ = stream.set_zero_linger();
                    drop(stream);
                    stats.refused.fetch_add(1, Ordering::AcqRel);
                    if let Some(n) = stats.share_refusals.note_now() {
                        tracing::warn!(
                            target: crate::telemetry::facade::TARGET_CONNECTIONS,
                            "warning: per-source connection share reached ({MAX_PER_SOURCE_VAR}={max}): refused {n} connection(s) since the last report"
                        );
                    }
                    continue;
                }
            },
        };
        let permit = match &permits {
            None => None,
            Some(sem) => match sem.clone().try_acquire_owned() {
                Ok(p) => Some(p),
                Err(_) => {
                    let _ = stream.set_zero_linger();
                    drop(stream);
                    stats.refused.fetch_add(1, Ordering::AcqRel);
                    if let Some(n) = stats.refusals.note_now() {
                        let cap = limits.max_connections.unwrap_or(0);
                        let open = stats.open();
                        tracing::warn!(
                            target: crate::telemetry::facade::TARGET_CONNECTIONS,
                            "warning: connection cap reached ({MAX_CONNECTIONS_VAR}={cap}): refused {n} connection(s) since the last report, {open} open"
                        );
                    }
                    continue;
                }
            },
        };
        if let Err(e) = apply_send_buffer(&stream, limits.send_buffer) {
            let _ = stream.set_zero_linger();
            drop(stream);
            if let Some(n) = stats.send_buffer_refusals.note_now() {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_CONNECTIONS,
                    "warning: could not set {SEND_BUFFER_VAR} on an accepted connection ({e}): refused {n} connection(s) since the last report"
                );
            }
            continue;
        }
        // Nagle's algorithm would hold a small write (an event frame, a chunk) until the client's delayed ACK.
        if let Err(e) = stream.set_nodelay(true) {
            let _ = stream.set_zero_linger();
            drop(stream);
            if let Some(n) = stats.nodelay_refusals.note_now() {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_CONNECTIONS,
                    "warning: could not set TCP_NODELAY on an accepted connection ({e}): refused {n} connection(s) since the last report"
                );
            }
            continue;
        }
        #[cfg(test)]
        if stream.nodelay().unwrap_or(false) {
            stats.nodelay.fetch_add(1, Ordering::AcqRel);
        }
        let open = OpenGuard::new(&stats);
        // axum's per-connection service is always ready; the call only attaches the peer address.
        let Ok(()) = std::future::poll_fn(|cx| tower::Service::<SocketAddr>::poll_ready(&mut make_svc, cx)).await;
        let Ok(svc) = tower::Service::<SocketAddr>::call(&mut make_svc, peer).await;
        let io = match limits.send_stall {
            Some(d) => SendStallGuard::new(stream, d),
            None => SendStallGuard::unbounded(stream),
        };
        let conn = builder.serve_connection(TokioIo::new(io), TowerToHyperService::new(svc));
        let watcher = graceful.watcher();
        let cut = when_set(cut_rx.clone());
        tokio::spawn(async move {
            // Dropped when the task ends, on every path: close, timeout, 431, stall, reset, panic.
            let _hold = (permit, open, share);
            tokio::select! {
                r = watcher.watch(conn) => {
                    if let Err(e) = r {
                        tracing::debug!(target: crate::telemetry::facade::TARGET_CONNECTIONS, "connection ended: {e}");
                    }
                }
                () = cut => {}
            }
        });
    }
    drop(listener);
    let drained = graceful.shutdown();
    let deadline = async {
        match limits.drain {
            Some(d) => tokio::time::sleep(d).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(drained);
    let cut_by = tokio::select! {
        biased;
        () = &mut drained => None,
        () = deadline => Some("the drain deadline passed"),
        () = hurry => Some("a second shutdown signal arrived"),
    };
    if let Some(why) = cut_by {
        let open = stats.open();
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_CONNECTIONS,
            "warning: {why}: closing {open} connection(s) still open"
        );
        let _ = cut_tx.send(true);
        drained.await;
    }
    stats.finished.store(true, Ordering::Release);
}

// ------------------------------------------------------------ two loops, one stop

/// How `serve_listeners` ended: `faulted` names a loop that returned before any stop.
#[derive(Debug)]
pub(crate) struct Ended {
    pub faulted: Option<&'static str>,
}

/// Runs the main loop and the optional probe loop on the calling task under one shutdown. The signal
/// and both loops are polled together, by reference, so none is dropped mid-drain. Whichever comes
/// first (the signal, or a loop returning, which is a fault) runs `on_stop` once and sets the watch;
/// then every loop still running drains together. Returns once both loops have returned.
pub(crate) async fn serve_listeners<M, P, S>(
    main: M,
    probe: Option<P>,
    stop: watch::Sender<bool>,
    signal: S,
    on_stop: impl FnOnce(),
) -> Ended
where
    M: Future<Output = ()>,
    P: Future<Output = ()>,
    S: Future<Output = ()>,
{
    let probe_off = probe.is_none();
    let probe = async {
        match probe {
            Some(p) => p.await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(main, probe, signal);
    let (mut main_done, mut probe_done) = (false, probe_off);
    let faulted = tokio::select! {
        () = &mut signal => None,
        () = &mut main, if !main_done => { main_done = true; Some("main") }
        () = &mut probe, if !probe_done => { probe_done = true; Some("probe") }
    };
    if let Some(which) = faulted {
        tracing::error!(target: TARGET_BOOT, "the {which} accept loop ended before shutdown; stopping the host");
    }
    on_stop();
    let _ = stop.send(true);
    tokio::join!(
        async {
            if !main_done {
                main.as_mut().await
            }
        },
        async {
            if !probe_done {
                probe.as_mut().await
            }
        },
    );
    Ended { faulted }
}
