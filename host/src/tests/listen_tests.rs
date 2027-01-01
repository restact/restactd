//! The owned accept loop and its bounds: a cap on open connections, a header-read deadline, a
//! send-stall deadline, a request-head limit, the open-file plan, the probe-bind parser and the
//! two-loop shutdown. Paused-time cells (`start_paused`) wait on server-side counters in a
//! `yield_now` loop bounded by a real-time `Instant`, arm no virtual timer of their own during
//! setup, and leave no IO in flight that the outcome depends on: with auto-advance, an idle runtime
//! jumps the clock to the next timer after a zero-timeout IO poll, so a loopback delivery the
//! kernel has deferred could otherwise lose a race to a deadline. Cells that need real IO to land
//! in time run in real time with deadlines of at least 2 s.
use crate::server::listen::{
    cap_below_limits_warning, headroom, nofile_plan, parse_deadline_ms, parse_max_connections,
    parse_max_connections_per_source, parse_probe_bind, probe_limits, serve_listeners, serve_with_limits, source_key,
    when_set, ConnLimits, ConnStats, Ended, RefusalLog, SendStallGuard, ShareGuard, ShareMap,
    DEFAULT_HEADER_READ_TIMEOUT_MS, MAX_REQUEST_HEAD_BYTES,
};
use crate::server::serve::drain_deadline;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Path, State};
use axum::routing::{get, post};
use axum::Router;
use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Notify};
use tokio::time::{sleep, timeout};

const HEADER_VAR: &str = "RESTACT_HEADER_READ_TIMEOUT_MS";
const SEND_VAR: &str = "RESTACT_SEND_TIMEOUT_MS";
const BIG_LEN: usize = 32 * 1024 * 1024;
const REAL_BOUND: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------- pure cells

fn p1_max_connections_parse() {
    const VAR: &str = "RESTACT_MAX_CONNECTIONS";
    assert_eq!(parse_max_connections(None), Ok(Some(1024)));
    for off in ["off", "0", "000", " 0 ", " off "] {
        assert_eq!(parse_max_connections(Some(off)), Ok(None), "{off:?}");
    }
    assert_eq!(parse_max_connections(Some("1")), Ok(Some(1)));
    assert_eq!(parse_max_connections(Some(" 64 ")), Ok(Some(64)));
    let max = tokio::sync::Semaphore::MAX_PERMITS;
    assert_eq!(parse_max_connections(Some(&max.to_string())), Ok(Some(max)));
    let above = (max as u64 + 1).to_string();
    for raw in [
        "",
        "  ",
        "-1",
        "+5",
        "1.0",
        "1e3",
        "0x10",
        "1_000",
        "1k",
        "OFF",
        "Off",
        "18446744073709551616",
        &above,
        "\x1b[31m",
        "7\nx",
    ] {
        let e = parse_max_connections(Some(raw)).expect_err(raw);
        assert!(e.contains(VAR) && e.ends_with("refusing to start"), "{raw:?}: {e}");
        assert!(!e.contains('\x1b') && !e.contains('\n'), "the raw value must appear escaped: {e:?}");
    }
}

fn p2_deadline_parse_for_both_variables() {
    for (key, default_ms) in [(HEADER_VAR, 75_000u64), (SEND_VAR, 60_000u64)] {
        assert_eq!(parse_deadline_ms(key, None, default_ms), Ok(Some(Duration::from_millis(default_ms))));
        assert_eq!(parse_deadline_ms(key, Some("off"), default_ms), Ok(None));
        assert_eq!(parse_deadline_ms(key, Some("0"), default_ms), Ok(None));
        assert_eq!(parse_deadline_ms(key, Some("1000"), default_ms), Ok(Some(Duration::from_secs(1))));
        assert_eq!(parse_deadline_ms(key, Some("86400000"), default_ms), Ok(Some(Duration::from_secs(86_400))));
        for raw in ["999", "86400001", "1.5", "75s", "", "18446744073709551616"] {
            let e = parse_deadline_ms(key, Some(raw), default_ms).expect_err(raw);
            assert!(e.contains(key) && e.ends_with("refusing to start"), "{key} {raw:?}: {e}");
        }
        let e = parse_deadline_ms(key, Some("999"), default_ms).expect_err("999");
        assert!(e.contains("milliseconds"), "a units hint for a value below 1000: {e}");
    }
}

fn p3_nofile_plan() {
    // The raise passes the hard limit back exactly as read.
    let p = nofile_plan(Some(1024), Some(524_288), 1024, 1024);
    assert_eq!((p.raise_to, p.hard, p.effective_cap), (Some(2048), Some(524_288), 1024));
    let p = nofile_plan(Some(4096), Some(524_288), 1024, 1024);
    assert_eq!((p.raise_to, p.effective_cap), (None, 1024));
    // Short of `needed` even after the raise: the cap clamps and the warning says EMFILE can still come first.
    let floor_warning =
        |w: &[String], nums: &[&str]| w.iter().any(|w| nums.iter().all(|n| w.contains(n)) && w.contains("EMFILE"));
    let p = nofile_plan(Some(256), Some(512), 1024, 1024);
    assert_eq!((p.raise_to, p.effective_cap), (Some(512), 256));
    assert!(floor_warning(&p.warnings, &["1024", "256", "512"]), "{:?}", p.warnings);
    let p = nofile_plan(Some(1024), Some(1024), 1024, 1024);
    assert_eq!((p.raise_to, p.effective_cap), (None, 512));
    assert!(floor_warning(&p.warnings, &["512"]), "{:?}", p.warnings);
    // An unlimited hard limit is passed back as unlimited; an unlimited soft limit changes nothing.
    let p = nofile_plan(Some(1024), None, 1024, 1024);
    assert_eq!((p.raise_to, p.hard, p.effective_cap), (Some(2048), None, 1024));
    let p = nofile_plan(None, None, 1024, 1024);
    assert_eq!((p.raise_to, p.effective_cap), (None, 1024));
    // Never lowers.
    let p = nofile_plan(Some(8192), Some(8192), 1024, 1024);
    assert_eq!((p.raise_to, p.effective_cap), (None, 1024));
    // Saturating arithmetic: no panic on extreme inputs.
    let huge = usize::MAX / 2;
    let p = nofile_plan(Some(1024), Some(u64::MAX / 2), huge, u64::MAX - 5);
    assert!(p.effective_cap <= huge);
    let p = nofile_plan(Some(0), Some(0), huge, u64::MAX);
    assert!(p.effective_cap <= huge);
}

fn p3_headroom() {
    assert_eq!(headroom(false, 256, false).0, 1024, "in-process");
    assert_eq!(headroom(true, 256, false).0, 1024 + 4 * 256, "process isolation adds 4 fds per wasm permit");
    let (n, warnings) = headroom(true, 0, false);
    assert_eq!(n, 1024, "unbounded workers add nothing to the sum");
    assert!(!warnings.is_empty(), "unbounded workers have no bound to add: boot warns");
    assert_eq!(headroom(false, 256, true).0, 1024 + 9, "the probe listener and its 8 connections");
    assert!(headroom(true, u64::MAX, true).0 >= 1024, "a huge permit count saturates");
}

#[test]
fn p1_max_connections_parse_plan_cases() {
    crate::tests::test_support::run_cases!(
        p1_max_connections_parse,
        p2_deadline_parse_for_both_variables,
        p3_nofile_plan,
        p3_headroom,
    );
}

fn p4_cap_below_limits_warning() {
    let w = cap_below_limits_warning(100, 256, 0).expect("cap 100 under inflight 256");
    assert!(w.contains("RESTACT_MAX_CONNECTIONS"), "{w}");
    assert_eq!(cap_below_limits_warning(1024, 256, 256), None);
    assert!(cap_below_limits_warning(256, 256, 256).is_some(), "the clamped (effective) cap is what is judged");
    assert_eq!(cap_below_limits_warning(100, 0, 0), None, "a limit that is off counts as 0");
    assert!(cap_below_limits_warning(100, 0, 256).is_some());
    assert_eq!(cap_below_limits_warning(300, 0, 256), None);
}

fn p5_refusal_log_is_throttled() {
    let log = RefusalLog::default();
    assert_eq!(log.note(0), Some(1), "the first refusal logs at once");
    for t in 1..=9 {
        assert_eq!(log.note(t), None, "inside the 10 s window at {t}");
    }
    assert_eq!(log.note(10), Some(10), "the next line carries every refusal since the last one");
    assert_eq!(log.note(11), None);
    // Token verification passes wall-clock time, so a clock set back must not silence the log.
    assert_eq!(log.note(5), None, "a step back inside the window");
    assert_eq!(log.note(0), Some(3), "a step back by the window");
}

async fn p6_send_stall_guard_forwards_vectored_writes() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let c = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
    let guard = SendStallGuard::new(c, Duration::from_secs(1));
    assert!(AsyncWrite::is_write_vectored(&guard), "without it hyper flattens every response body into its buffer");
}

fn p7_head_envelope_stays_within_seven_eighths_of_the_limit() {
    // hyper 1.12 proto/h1/role.rs:34 (MAX_URI_LEN = u16::MAX - 1); the wire check is the
    // hyper-cap cell. 20 = a 7-byte method, two spaces, `HTTP/1.1`, CRLF. 36 KiB is the largest
    // legitimate header block on any route (bearer 16, trusted identity headers 8, cookies 8, rest 4).
    const HYPER_MAX_URI_LEN: usize = 65_534;
    const REQUEST_LINE_FRAMING: usize = 20;
    const HEADER_BLOCK_BUDGET: usize = 36 * 1024;
    const {
        assert!(
            HYPER_MAX_URI_LEN + REQUEST_LINE_FRAMING + HEADER_BLOCK_BUDGET + 2 <= MAX_REQUEST_HEAD_BYTES * 7 / 8,
            "the largest servable head must stay within 7/8 of the head limit"
        )
    };
}

fn p8_probe_bind_parse() {
    const VAR: &str = "RESTACT_PROBE_BIND";
    let main = "0.0.0.0:8080";
    assert_eq!(parse_probe_bind(None, main), Ok(None));
    for off in ["off", " off "] {
        assert_eq!(parse_probe_bind(Some(off), main), Ok(None), "{off:?}");
    }
    for ok in ["127.0.0.1:8081", "127.0.0.2:8081", "[::1]:8081"] {
        assert_eq!(parse_probe_bind(Some(ok), main), Ok(Some(ok.parse().unwrap())), "{ok}");
    }
    for bad in [
        "0.0.0.0:8081",
        "[::]:8081",
        "10.0.0.1:8081",
        "[::ffff:127.0.0.1]:8081",
        "localhost:8081",
        "127.0.0.1:0",
        "127.0.0.1",
        "",
        "OFF",
        "junk",
    ] {
        let e = parse_probe_bind(Some(bad), main).expect_err(bad);
        assert!(e.contains(VAR) && e.contains("loopback") && e.ends_with("refusing to start"), "{bad:?}: {e}");
    }
    for main in ["0.0.0.0:8080", "127.0.0.1:8080"] {
        let e = parse_probe_bind(Some("127.0.0.1:8080"), main).expect_err("the probe port equals the main port");
        assert!(e.contains(VAR) && e.contains("RESTACT_BIND"), "names both variables: {e}");
    }
}

#[test]
fn p4_cap_below_throttled_envelope_bind_cases() {
    crate::tests::test_support::run_cases!(
        p4_cap_below_limits_warning,
        p5_refusal_log_is_throttled,
        p7_head_envelope_stays_within_seven_eighths_of_the_limit,
        p8_probe_bind_parse,
    );
}

// ------------------------------------------------- send-stall guard on duplex (paused)

/// Writes 32 MiB through a guard on the server half of a 64 KiB duplex pipe; returns the write
/// result and the virtual time it took.
fn spawn_guarded_writer(
    server_half: tokio::io::DuplexStream,
    deadline: Duration,
) -> tokio::task::JoinHandle<(std::io::Result<()>, Duration)> {
    tokio::spawn(async move {
        let t0 = tokio::time::Instant::now();
        let mut g = SendStallGuard::new(server_half, deadline);
        let r = g.write_all(&vec![b'x'; BIG_LEN]).await;
        (r, t0.elapsed())
    })
}

/// A client that reads 64 KiB, sleeps `pause`, and repeats until EOF; returns the bytes read.
fn spawn_pausing_reader(mut client_half: tokio::io::DuplexStream, pause: Duration) -> tokio::task::JoinHandle<usize> {
    tokio::spawn(async move {
        let mut total = 0;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match client_half.read(&mut buf).await {
                Ok(0) | Err(_) => return total,
                Ok(n) => total += n,
            }
            sleep(pause).await;
        }
    })
}

async fn l14d_a_client_that_reads_nothing_is_cut_at_the_send_deadline() {
    let (server_half, _client_half) = tokio::io::duplex(64 * 1024);
    let (r, took) = spawn_guarded_writer(server_half, Duration::from_secs(1)).await.unwrap();
    assert_eq!(r.expect_err("a stalled write").kind(), std::io::ErrorKind::TimedOut);
    assert!(took >= Duration::from_secs(1), "cut early, after {took:?}");
    assert!(took <= Duration::from_secs(2), "cut late, after {took:?}");
}

async fn l14e_a_pause_longer_than_the_deadline_is_a_stall_even_between_reads() {
    let (server_half, client_half) = tokio::io::duplex(64 * 1024);
    let reader = spawn_pausing_reader(client_half, Duration::from_secs(6));
    let (r, _) = spawn_guarded_writer(server_half, Duration::from_secs(5)).await.unwrap();
    assert_eq!(r.expect_err("a stalled write").kind(), std::io::ErrorKind::TimedOut);
    reader.abort();
}

async fn l15d_a_reading_client_is_not_cut() {
    let (server_half, client_half) = tokio::io::duplex(64 * 1024);
    let reader = spawn_pausing_reader(client_half, Duration::from_secs(1));
    let (r, _) = spawn_guarded_writer(server_half, Duration::from_secs(5)).await.unwrap();
    r.expect("a client that keeps reading is never a stall");
    assert_eq!(reader.await.unwrap(), BIG_LEN);
}

async fn l15e_each_read_is_progress_and_restarts_the_timer() {
    let (server_half, client_half) = tokio::io::duplex(64 * 1024);
    let reader = spawn_pausing_reader(client_half, Duration::from_secs(4));
    let (r, _) = spawn_guarded_writer(server_half, Duration::from_secs(5)).await.unwrap();
    r.expect("four seconds between reads is under the five second deadline");
    assert_eq!(reader.await.unwrap(), BIG_LEN);
}

/// Each case runs on its own paused-clock runtime: their timers and clock advances must not meet.
#[test]
fn l14d_a_client_pause_reading_read_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        paused;
        l14d_a_client_that_reads_nothing_is_cut_at_the_send_deadline,
        l14e_a_pause_longer_than_the_deadline_is_a_stall_even_between_reads,
        l15d_a_reading_client_is_not_cut,
        l15e_each_read_is_progress_and_restarts_the_timer,
    );
}

// ---------------------------------------------------------------- loop fixtures

#[derive(Default)]
struct Hooks {
    gate_entered: AtomicUsize,
    big_entered: AtomicUsize,
    /// `notify_one` stores a permit, so a release sent before the handler parks is never lost.
    release: Notify,
}

fn router(h: Arc<Hooks>) -> Router {
    async fn ok() -> &'static str {
        "ok"
    }
    async fn sleep_ms(Path(ms): Path<u64>) -> &'static str {
        sleep(Duration::from_millis(ms)).await;
        "slept"
    }
    async fn stream() -> Body {
        Body::from_stream(futures_util::stream::unfold(0u32, |i| async move {
            if i >= 10 {
                return None;
            }
            sleep(Duration::from_millis(500)).await;
            Some((Ok::<Bytes, Infallible>(Bytes::from_static(b"chunk\n")), i + 1))
        }))
    }
    async fn big(State(h): State<Arc<Hooks>>) -> impl axum::response::IntoResponse {
        h.big_entered.fetch_add(1, Ordering::SeqCst);
        let chunks = (0..BIG_LEN / 65_536).map(|_| Ok::<Bytes, Infallible>(Bytes::from(vec![b'x'; 65_536])));
        ([(axum::http::header::CONTENT_LENGTH, BIG_LEN.to_string())], Body::from_stream(tokio_stream::iter(chunks)))
    }
    async fn gate(State(h): State<Arc<Hooks>>) -> String {
        h.gate_entered.fetch_add(1, Ordering::SeqCst);
        h.release.notified().await;
        "g".repeat(64)
    }
    async fn boom() -> &'static str {
        panic!("a handler panic stays inside its connection")
    }
    async fn peer(ConnectInfo(a): ConnectInfo<SocketAddr>) -> String {
        a.to_string()
    }
    async fn echo(body: Bytes) -> Bytes {
        body
    }
    Router::new()
        .route("/ok", get(ok))
        .route("/sleep/{ms}", get(sleep_ms))
        .route("/stream", get(stream))
        .route("/big", get(big))
        .route("/gate", get(gate))
        .route("/panic", get(boom))
        .route("/peer", get(peer))
        .route("/echo", post(echo))
        .with_state(h)
}

fn limits(max: Option<usize>, header: Option<Duration>, send: Option<Duration>) -> ConnLimits {
    ConnLimits {
        max_connections: max,
        max_per_source: None,
        header_read: header,
        send_stall: send,
        head_bytes: MAX_REQUEST_HEAD_BYTES,
        drain: None,
        send_buffer: None,
    }
}

struct Srv {
    addr: SocketAddr,
    stats: Arc<ConnStats>,
    hooks: Arc<Hooks>,
    stop: Arc<Notify>,
    /// Set `true` for the second signal.
    hurry: watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
}

async fn spawn_srv(l: ConnLimits) -> Srv {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stats, hooks, stop) = (Arc::new(ConnStats::default()), Arc::new(Hooks::default()), Arc::new(Notify::new()));
    let (stats2, stop2) = (stats.clone(), stop.clone());
    let app = router(hooks.clone());
    let (hurry, hurried) = watch::channel(false);
    let handle = tokio::spawn(async move {
        serve_with_limits(listener, app, l, stats2, async move { stop2.notified().await }, when_set(hurried)).await;
    });
    Srv { addr, stats, hooks, stop, hurry, handle }
}

/// A shutdown future that resolves once the watch holds `true`; the sender's drop also ends it.
async fn when_stopped(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|v| *v).await;
}

struct Conn {
    s: TcpStream,
    buf: Vec<u8>,
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

impl Conn {
    async fn new(addr: SocketAddr) -> Conn {
        Conn { s: TcpStream::connect(addr).await.unwrap(), buf: Vec::new() }
    }
    async fn send(&mut self, bytes: &[u8]) {
        self.s.write_all(bytes).await.unwrap();
    }
    async fn more(&mut self) -> bool {
        let mut t = vec![0u8; 65_536];
        match timeout(Duration::from_secs(60), self.s.read(&mut t)).await {
            Ok(Ok(n)) if n > 0 => {
                self.buf.extend_from_slice(&t[..n]);
                true
            }
            Ok(_) => false,
            Err(_) => panic!("no bytes within 60 s; saw {:?}", String::from_utf8_lossy(&self.buf)),
        }
    }
    /// One complete response: its head and its `Content-Length` body.
    async fn response(&mut self) -> (String, Vec<u8>) {
        loop {
            if let Some(i) = find(&self.buf, b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&self.buf[..i]).to_string();
                let len = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
                    })
                    .unwrap_or(0);
                let end = i + 4 + len;
                while self.buf.len() < end {
                    assert!(self.more().await, "closed mid-body");
                }
                let body = self.buf[i + 4..end].to_vec();
                self.buf.drain(..end);
                return (head, body);
            }
            assert!(self.more().await, "closed before a complete head: {:?}", String::from_utf8_lossy(&self.buf));
        }
    }
    async fn get(&mut self, path: &str) -> (String, Vec<u8>) {
        self.send(get_req(path, "").as_bytes()).await;
        self.response().await
    }
}

fn get_req(path: &str, extra: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{extra}\r\n")
}

/// Reads until the peer closes or resets; asserts that happens within `bound`.
async fn read_until_closed(s: &mut TcpStream, bound: Duration) -> Vec<u8> {
    let mut seen = Vec::new();
    let closed = timeout(bound, async {
        let mut buf = vec![0u8; 8192];
        loop {
            match s.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => seen.extend_from_slice(&buf[..n]),
            }
        }
    })
    .await
    .is_ok();
    assert!(closed, "the connection was still open after {bound:?}; saw {} bytes", seen.len());
    seen
}

async fn poll_until(what: &str, bound: Duration, mut cond: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !cond() {
        assert!(t0.elapsed() < bound, "timed out after {bound:?} waiting for {what}");
        sleep(Duration::from_millis(20)).await;
    }
}

/// Paused-time wait: a yield loop never lets the runtime idle, so the virtual clock does not move.
async fn settle(what: &str, mut cond: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !cond() {
        assert!(t0.elapsed() < REAL_BOUND, "timed out waiting for {what}");
        tokio::task::yield_now().await;
    }
}

async fn assert_refusing(addr: SocketAddr) {
    let t0 = Instant::now();
    loop {
        match TcpStream::connect(addr).await {
            Err(_) => return,
            Ok(s) => drop(s),
        }
        assert!(t0.elapsed() < REAL_BOUND, "{addr} still accepts connections");
        sleep(Duration::from_millis(50)).await;
    }
}

fn pad_head(headers: usize) -> Vec<u8> {
    let mut h = String::from("GET /ok HTTP/1.1\r\nHost: 127.0.0.1\r\n");
    for i in 0..headers {
        h.push_str(&format!("X-Pad-{i}: {}\r\n", "a".repeat(8192)));
    }
    h.push_str("\r\n");
    h.into_bytes()
}

/// Sends a head of `headers` 8 KiB padding headers. The write runs in its own task because a refused
/// head is answered and reset before it is fully written; the response bytes are read afterwards.
async fn pad_head_response(addr: SocketAddr, headers: usize) -> Vec<u8> {
    let (mut r, mut w) = TcpStream::connect(addr).await.unwrap().into_split();
    let head = pad_head(headers);
    let writer = tokio::spawn(async move {
        let _ = w.write_all(&head).await;
        w
    });
    let mut seen = Vec::new();
    let closed_or_done = timeout(Duration::from_secs(20), async {
        let mut buf = vec![0u8; 8192];
        loop {
            match r.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    seen.extend_from_slice(&buf[..n]);
                    // A served response keeps the connection open; stop at the end of its body.
                    if seen.starts_with(b"HTTP/1.1 200") && seen.ends_with(b"ok") {
                        break;
                    }
                }
            }
        }
    })
    .await;
    assert!(closed_or_done.is_ok(), "no response to the padded head");
    drop(writer);
    seen
}

fn small_rcvbuf_client(addr: SocketAddr) -> TcpStream {
    let sock = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    sock.set_recv_buffer_size(4096).unwrap();
    sock.connect(&addr.into()).unwrap();
    sock.set_nonblocking(true).unwrap();
    TcpStream::from_std(sock.into()).unwrap()
}

fn default_limits() -> ConnLimits {
    limits(Some(1024), None, None)
}

// ---------------------------------------------------------------- loop cells

async fn l1_the_cap_holds_and_the_overflow_gets_a_reset_with_no_bytes() {
    let srv = spawn_srv(limits(Some(2), None, None)).await;
    let _a = TcpStream::connect(srv.addr).await.unwrap();
    let _b = TcpStream::connect(srv.addr).await.unwrap();
    poll_until("two open connections", REAL_BOUND, || srv.stats.open() == 2).await;
    let mut third = TcpStream::connect(srv.addr).await.unwrap();
    let seen = read_until_closed(&mut third, REAL_BOUND).await;
    assert!(seen.is_empty(), "a refused connection gets no HTTP bytes: {seen:?}");
    poll_until("one refusal counted", REAL_BOUND, || srv.stats.refused() == 1).await;
    assert_eq!(srv.stats.open(), 2);
}

async fn l2_counted_connections_are_served() {
    let srv = spawn_srv(limits(Some(2), None, None)).await;
    let mut a = Conn::new(srv.addr).await;
    let _b = TcpStream::connect(srv.addr).await.unwrap();
    poll_until("two open", REAL_BOUND, || srv.stats.open() == 2).await;
    let (head, body) = a.get("/ok").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body, b"ok");
}

async fn l3_a_closed_holder_frees_its_permit() {
    let srv = spawn_srv(limits(Some(2), None, None)).await;
    let a = TcpStream::connect(srv.addr).await.unwrap();
    let _b = TcpStream::connect(srv.addr).await.unwrap();
    poll_until("two open", REAL_BOUND, || srv.stats.open() == 2).await;
    drop(a);
    poll_until("one open", REAL_BOUND, || srv.stats.open() == 1).await;
    let (head, _) = Conn::new(srv.addr).await.get("/ok").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
}

#[test]
fn p6_send_stall_holds_connections_closed_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        p6_send_stall_guard_forwards_vectored_writes,
        l1_the_cap_holds_and_the_overflow_gets_a_reset_with_no_bytes,
        l2_counted_connections_are_served,
        l3_a_closed_holder_frees_its_permit,
    );
}

async fn l4_the_permit_returns_on_every_path_and_never_twice() {
    let srv = spawn_srv(limits(Some(3), Some(Duration::from_secs(2)), Some(Duration::from_secs(2)))).await;
    let drained = |what: &'static str| {
        let stats = srv.stats.clone();
        async move { poll_until(what, Duration::from_secs(30), || stats.open() == 0).await }
    };
    // A handler panic.
    let mut c = TcpStream::connect(srv.addr).await.unwrap();
    c.write_all(get_req("/panic", "").as_bytes()).await.unwrap();
    read_until_closed(&mut c, Duration::from_secs(20)).await;
    drained("the panicking connection's permit").await;
    // A header timeout.
    let idle = TcpStream::connect(srv.addr).await.unwrap();
    drained("the header-timeout permit").await;
    drop(idle);
    // A 431.
    let resp = pad_head_response(srv.addr, 34).await;
    assert!(resp.starts_with(b"HTTP/1.1 431"), "{:?}", String::from_utf8_lossy(&resp[..resp.len().min(40)]));
    drained("the 431 permit").await;
    // A client reset mid-head.
    let mut c = TcpStream::connect(srv.addr).await.unwrap();
    c.write_all(b"GET /ok HT").await.unwrap();
    socket2::SockRef::from(&c).set_linger(Some(Duration::ZERO)).unwrap();
    drop(c);
    drained("the reset permit").await;
    // A send stall.
    let mut c = small_rcvbuf_client(srv.addr);
    c.write_all(get_req("/big", "").as_bytes()).await.unwrap();
    poll_until("/big entered", REAL_BOUND, || srv.hooks.big_entered.load(Ordering::SeqCst) == 1).await;
    drained("the send-stall permit").await;
    drop(c);
    // No over-release: the cap still holds at exactly 3.
    let mut holders = Vec::new();
    for _ in 0..3 {
        holders.push(TcpStream::connect(srv.addr).await.unwrap());
    }
    poll_until("three open", REAL_BOUND, || srv.stats.open() == 3).await;
    let mut fourth = TcpStream::connect(srv.addr).await.unwrap();
    assert!(read_until_closed(&mut fourth, REAL_BOUND).await.is_empty());
    poll_until("the fourth refused", REAL_BOUND, || srv.stats.refused() == 1).await;
}

async fn l5_a_zero_byte_connection_is_cut_at_the_header_deadline() {
    let srv = spawn_srv(limits(None, Some(Duration::from_secs(1)), None)).await;
    let mut c = TcpStream::connect(srv.addr).await.unwrap();
    settle("the connection to be counted", || srv.stats.open() == 1).await;
    sleep(Duration::from_millis(500)).await;
    assert_eq!(srv.stats.open(), 1, "cut before the deadline");
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(srv.stats.open(), 0, "still open at virtual 2 s");
    let mut buf = [0u8; 16];
    assert!(matches!(c.read(&mut buf).await, Ok(0) | Err(_)));
}

async fn l6_a_slowloris_head_is_cut_without_a_response() {
    let srv = spawn_srv(limits(None, Some(Duration::from_secs(1)), None)).await;
    let (mut r, mut w) = TcpStream::connect(srv.addr).await.unwrap().into_split();
    let writer = tokio::spawn(async move {
        let _ = w.write_all(b"GET /ok HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Slow: ").await;
        for _ in 0..50 {
            if w.write_all(b"a").await.is_err() {
                break;
            }
            sleep(Duration::from_millis(200)).await;
        }
        w
    });
    let mut seen = Vec::new();
    let closed = timeout(REAL_BOUND, async {
        let mut buf = [0u8; 1024];
        loop {
            match r.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => seen.extend_from_slice(&buf[..n]),
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "a trickled head was not cut");
    assert!(seen.is_empty(), "no response bytes: {seen:?}");
    drop(writer);
}

async fn l7_an_idle_keep_alive_connection_is_closed() {
    let srv = spawn_srv(limits(None, Some(Duration::from_secs(2)), None)).await;
    let mut c = Conn::new(srv.addr).await;
    let (head, _) = c.get("/ok").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    read_until_closed(&mut c.s, Duration::from_secs(20)).await;
}

async fn l8_a_slow_handler_is_not_cut_by_the_head_deadline() {
    let srv = spawn_srv(limits(None, Some(Duration::from_secs(2)), None)).await;
    let (head, body) = Conn::new(srv.addr).await.get("/sleep/5000").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body, b"slept");
}

#[test]
fn l4_the_permit_slowloris_idle_slow_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        l4_the_permit_returns_on_every_path_and_never_twice,
        l6_a_slowloris_head_is_cut_without_a_response,
        l7_an_idle_keep_alive_connection_is_closed,
        l8_a_slow_handler_is_not_cut_by_the_head_deadline,
    );
}

async fn l9_a_streaming_response_is_not_cut_by_the_head_deadline() {
    let srv = spawn_srv(limits(None, Some(Duration::from_secs(2)), None)).await;
    let mut c = Conn::new(srv.addr).await;
    c.send(get_req("/stream", "").as_bytes()).await;
    while !c.buf.ends_with(b"0\r\n\r\n") {
        assert!(c.more().await, "the stream was cut: {:?}", String::from_utf8_lossy(&c.buf));
    }
    let text = String::from_utf8_lossy(&c.buf);
    assert_eq!(text.matches("chunk\n").count(), 10, "every chunk");
}

async fn l10_a_slow_body_is_not_cut_by_the_head_deadline() {
    let srv = spawn_srv(limits(None, Some(Duration::from_secs(2)), None)).await;
    let mut c = Conn::new(srv.addr).await;
    c.send(b"POST /echo HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 100\r\n\r\n").await;
    for _ in 0..100 {
        c.send(b"b").await;
        sleep(Duration::from_millis(50)).await;
    }
    let (head, body) = c.response().await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body, vec![b'b'; 100]);
}

async fn l11_the_head_limit() {
    let srv = spawn_srv(default_limits()).await;
    let served = pad_head_response(srv.addr, 15).await;
    assert!(served.starts_with(b"HTTP/1.1 200"), "a head of about 120 KiB is served");
    // About 272 KiB: above twice the limit, so refused whatever the read boundaries.
    let refused = pad_head_response(srv.addr, 34).await;
    assert!(
        refused.starts_with(b"HTTP/1.1 431"),
        "got {:?}",
        String::from_utf8_lossy(&refused[..refused.len().min(40)])
    );
}

async fn l12_an_h2_preface_is_refused_by_the_http1_connection() {
    let srv = spawn_srv(default_limits()).await;
    let mut c = TcpStream::connect(srv.addr).await.unwrap();
    c.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n").await.unwrap();
    let seen = read_until_closed(&mut c, REAL_BOUND).await;
    assert!(seen.is_empty() || seen.starts_with(b"HTTP/1.1 "), "never an h2 frame: {seen:?}");
}

#[test]
fn l9_a_streaming_slow_head_preface_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        l9_a_streaming_response_is_not_cut_by_the_head_deadline,
        l10_a_slow_body_is_not_cut_by_the_head_deadline,
        l11_the_head_limit,
        l12_an_h2_preface_is_refused_by_the_http1_connection,
    );
}

async fn l13_connect_info_carries_the_peer_address() {
    let srv = spawn_srv(default_limits()).await;
    let mut c = Conn::new(srv.addr).await;
    let local = c.s.local_addr().unwrap().to_string();
    let (_, body) = c.get("/peer").await;
    assert_eq!(String::from_utf8_lossy(&body), local);
}

async fn l14_a_stalled_socket_is_cut_at_the_send_deadline() {
    let srv = spawn_srv(limits(None, None, Some(Duration::from_secs(1)))).await;
    let mut c = small_rcvbuf_client(srv.addr);
    c.write_all(get_req("/big", "").as_bytes()).await.unwrap();
    settle("/big to start", || srv.hooks.big_entered.load(Ordering::SeqCst) == 1).await;
    let mut cut = false;
    for _ in 0..200 {
        if srv.stats.open() == 0 {
            cut = true;
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }
    assert!(cut, "the stalled connection was still open after virtual 10 s");
    // The server has closed, so these reads cannot hang.
    let (mut total, mut buf) = (0usize, vec![0u8; 65_536]);
    loop {
        match c.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => total += n,
        }
    }
    assert!(total < BIG_LEN, "the response was cut short, read {total}");
}

/// Real-time legs read their response in bursts: sustained reading is not a stall.
fn burst_bytes() -> usize {
    let wmem_max = std::fs::read_to_string("/proc/sys/net/ipv4/tcp_wmem")
        .ok()
        .and_then(|t| t.split_whitespace().nth(2).and_then(|x| x.parse::<usize>().ok()))
        .unwrap_or(0);
    wmem_max.max(4 << 20)
}

async fn l15r_a_client_that_keeps_reading_is_not_cut() {
    let srv = spawn_srv(limits(None, None, Some(Duration::from_secs(10)))).await;
    let mut c = TcpStream::connect(srv.addr).await.unwrap();
    c.write_all(get_req("/big", "Connection: close\r\n").as_bytes()).await.unwrap();
    let (burst, mut total, mut buf) = (burst_bytes(), 0usize, vec![0u8; 1 << 20]);
    'done: loop {
        let mut got = 0;
        while got < burst {
            match c.read(&mut buf).await {
                Ok(0) => break 'done,
                Ok(n) => {
                    got += n;
                    total += n;
                }
                Err(e) => panic!("a reading client was reset after {total} bytes: {e}"),
            }
        }
        sleep(Duration::from_secs(1)).await;
    }
    assert!(total >= BIG_LEN, "all 32 MiB arrive, got {total}");
}

async fn l16_graceful_shutdown_delivers_the_in_flight_response() {
    let mut srv = spawn_srv(default_limits()).await;
    let mut a = Conn::new(srv.addr).await;
    assert!(a.get("/ok").await.0.starts_with("HTTP/1.1 200"));
    let mut b = Conn::new(srv.addr).await;
    b.send(get_req("/gate", "").as_bytes()).await;
    poll_until("/gate entered", REAL_BOUND, || srv.hooks.gate_entered.load(Ordering::SeqCst) == 1).await;
    srv.stop.notify_one();
    // The loop must not return while a response is undelivered.
    assert!(timeout(Duration::from_secs(1), &mut srv.handle).await.is_err(), "returned with a request in flight");
    assert!(!srv.stats.finished());
    assert_refusing(srv.addr).await;
    read_until_closed(&mut a.s, REAL_BOUND).await;
    srv.hooks.release.notify_one();
    let (head, body) = b.response().await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body.len(), 64);
    timeout(REAL_BOUND, &mut srv.handle).await.expect("the loop returns after the drain").unwrap();
    assert!(srv.stats.finished());
}

async fn l17_off_means_no_timer_of_any_kind() {
    let header = parse_deadline_ms(HEADER_VAR, Some("off"), DEFAULT_HEADER_READ_TIMEOUT_MS).unwrap();
    let send = parse_deadline_ms(SEND_VAR, Some("off"), 60_000).unwrap();
    assert_eq!((header, send), (None, None));
    let srv = spawn_srv(limits(None, header, send)).await;
    let _zero = TcpStream::connect(srv.addr).await.unwrap();
    let mut keep = TcpStream::connect(srv.addr).await.unwrap();
    keep.write_all(get_req("/ok", "").as_bytes()).await.unwrap();
    let mut stalled = small_rcvbuf_client(srv.addr);
    stalled.write_all(get_req("/big", "").as_bytes()).await.unwrap();
    let mut seen = Vec::new();
    let mut buf = [0u8; 1024];
    settle("setup", || {
        if let Ok(n) = keep.try_read(&mut buf) {
            seen.extend_from_slice(&buf[..n]);
        }
        seen.ends_with(b"ok") && srv.stats.open() == 3 && srv.hooks.big_entered.load(Ordering::SeqCst) == 1
    })
    .await;
    sleep(Duration::from_secs(3600)).await;
    assert_eq!(srv.stats.open(), 3, "a default deadline survived `off`");
}

/// Each case runs on its own paused-clock runtime: their timers and clock advances must not meet.
#[test]
fn l5_l14_l17_deadline_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        paused;
        l5_a_zero_byte_connection_is_cut_at_the_header_deadline,
        l14_a_stalled_socket_is_cut_at_the_send_deadline,
        l17_off_means_no_timer_of_any_kind,
    );
}

async fn l18_pipelined_requests_are_answered_in_order() {
    let srv = spawn_srv(default_limits()).await;
    let mut c = Conn::new(srv.addr).await;
    let two = format!("{}{}", get_req("/ok", ""), get_req("/ok", ""));
    c.send(two.as_bytes()).await;
    for _ in 0..2 {
        let (head, body) = c.response().await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert_eq!(body, b"ok");
    }
}

#[test]
fn l13_connect_info_client_shutdown_requests_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        l13_connect_info_carries_the_peer_address,
        l15r_a_client_that_keeps_reading_is_not_cut,
        l16_graceful_shutdown_delivers_the_in_flight_response,
        l18_pipelined_requests_are_answered_in_order,
    );
}

async fn l19_an_upgrade_request_is_answered_as_a_plain_request() {
    let srv = spawn_srv(default_limits()).await;
    let mut c = Conn::new(srv.addr).await;
    c.send(get_req("/ok", "Connection: Upgrade\r\nUpgrade: websocket\r\n").as_bytes()).await;
    assert!(c.response().await.0.starts_with("HTTP/1.1 200"));
    assert!(c.get("/ok").await.0.starts_with("HTTP/1.1 200"), "the connection serves a second request");
}

async fn l20_http10_keep_alive_is_honoured() {
    let srv = spawn_srv(default_limits()).await;
    let mut c = Conn::new(srv.addr).await;
    let req = "GET /ok HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n";
    c.send(req.as_bytes()).await;
    let (head, _) = c.response().await;
    assert!(head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200"), "{head}");
    assert!(head.to_ascii_lowercase().contains("connection: keep-alive"), "{head}");
    c.send(req.as_bytes()).await;
    assert!(c.response().await.0.contains(" 200"), "a second request on the same connection");
}

async fn l21_expect_100_continue_is_honoured() {
    let srv = spawn_srv(default_limits()).await;
    let mut c = Conn::new(srv.addr).await;
    c.send(b"POST /echo HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 5\r\nExpect: 100-continue\r\n\r\n").await;
    let (interim, _) = c.response().await;
    assert!(interim.starts_with("HTTP/1.1 100"), "{interim}");
    c.send(b"hello").await;
    let (head, body) = c.response().await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body, b"hello");
}

// ------------------------------------------------------------ two loops, one shutdown

struct Two {
    main_addr: SocketAddr,
    probe_addr: SocketAddr,
    main_hooks: Arc<Hooks>,
    probe_hooks: Arc<Hooks>,
    main_stats: Arc<ConnStats>,
    probe_stats: Arc<ConnStats>,
    signal: Arc<Notify>,
    on_stop_calls: Arc<AtomicUsize>,
    handle: tokio::task::JoinHandle<Ended>,
}

/// What stands in for one of the two loops: a real loop, or a future that ends when the test says.
enum Side {
    Real,
    Fault(tokio::sync::oneshot::Receiver<()>),
}

async fn spawn_two(main: Side, probe: Side) -> Two {
    let (stop_tx, _keep) = watch::channel(false);
    let signal = Arc::new(Notify::new());
    let on_stop_calls = Arc::new(AtomicUsize::new(0));
    let mut parts = Vec::new();
    for side in [main, probe] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stats, hooks) = (Arc::new(ConnStats::default()), Arc::new(Hooks::default()));
        let fut: std::pin::Pin<Box<dyn Future<Output = ()> + Send>> = match side {
            Side::Real => Box::pin(serve_with_limits(
                listener,
                router(hooks.clone()),
                default_limits(),
                stats.clone(),
                when_stopped(stop_tx.subscribe()),
                std::future::pending(),
            )),
            Side::Fault(rx) => Box::pin(async move {
                let _ = rx.await;
            }),
        };
        parts.push((addr, stats, hooks, fut));
    }
    let (probe_part, main_part) = (parts.pop().unwrap(), parts.pop().unwrap());
    let (main_addr, main_stats, main_hooks, main_fut) = main_part;
    let (probe_addr, probe_stats, probe_hooks, probe_fut) = probe_part;
    let (sig, calls) = (signal.clone(), on_stop_calls.clone());
    let handle = tokio::spawn(async move {
        serve_listeners(main_fut, Some(probe_fut), stop_tx, async move { sig.notified().await }, move || {
            calls.fetch_add(1, Ordering::SeqCst);
        })
        .await
    });
    Two { main_addr, probe_addr, main_hooks, probe_hooks, main_stats, probe_stats, signal, on_stop_calls, handle }
}

async fn l23_the_probe_loop_finishing_first_does_not_end_the_main_drain() {
    let mut t = spawn_two(Side::Real, Side::Real).await;
    let mut held = Conn::new(t.main_addr).await;
    held.send(get_req("/gate", "").as_bytes()).await;
    poll_until("main /gate entered", REAL_BOUND, || t.main_hooks.gate_entered.load(Ordering::SeqCst) == 1).await;
    t.signal.notify_one();
    assert_refusing(t.probe_addr).await;
    assert_refusing(t.main_addr).await;
    poll_until("the probe loop to finish", REAL_BOUND, || t.probe_stats.finished()).await;
    assert!(timeout(Duration::from_secs(1), &mut t.handle).await.is_err(), "ended while the main loop drains");
    assert!(!t.main_stats.finished());
    t.main_hooks.release.notify_one();
    let (head, body) = held.response().await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body.len(), 64);
    let ended = timeout(REAL_BOUND, &mut t.handle).await.expect("returns after both drains").unwrap();
    assert_eq!(ended.faulted, None);
    assert_eq!(t.on_stop_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn l19_an_upgrade_keep_continue_probe_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        l19_an_upgrade_request_is_answered_as_a_plain_request,
        l20_http10_keep_alive_is_honoured,
        l21_expect_100_continue_is_honoured,
        l23_the_probe_loop_finishing_first_does_not_end_the_main_drain,
    );
}

async fn l23b_the_main_loop_finishing_first_does_not_end_the_probe_drain() {
    let mut t = spawn_two(Side::Real, Side::Real).await;
    let mut held = Conn::new(t.probe_addr).await;
    held.send(get_req("/gate", "").as_bytes()).await;
    poll_until("probe /gate entered", REAL_BOUND, || t.probe_hooks.gate_entered.load(Ordering::SeqCst) == 1).await;
    t.signal.notify_one();
    poll_until("the main loop to finish", REAL_BOUND, || t.main_stats.finished()).await;
    assert_refusing(t.main_addr).await;
    assert_refusing(t.probe_addr).await;
    assert!(timeout(Duration::from_secs(1), &mut t.handle).await.is_err(), "ended while the probe loop drains");
    assert!(!t.probe_stats.finished());
    t.probe_hooks.release.notify_one();
    let (head, body) = held.response().await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body.len(), 64);
    let ended = timeout(REAL_BOUND, &mut t.handle).await.expect("returns after both drains").unwrap();
    assert_eq!(ended.faulted, None);
    assert_eq!(t.on_stop_calls.load(Ordering::SeqCst), 1);
}

async fn l25_a_probe_loop_that_ends_early_takes_the_normal_shutdown_path() {
    let (fault_tx, fault_rx) = tokio::sync::oneshot::channel();
    let mut t = spawn_two(Side::Real, Side::Fault(fault_rx)).await;
    let mut held = Conn::new(t.main_addr).await;
    held.send(get_req("/gate", "").as_bytes()).await;
    poll_until("main /gate entered", REAL_BOUND, || t.main_hooks.gate_entered.load(Ordering::SeqCst) == 1).await;
    let _ = fault_tx.send(());
    poll_until("on_stop to run", REAL_BOUND, || t.on_stop_calls.load(Ordering::SeqCst) == 1).await;
    assert_refusing(t.main_addr).await;
    t.signal.notify_one();
    assert!(timeout(Duration::from_secs(1), &mut t.handle).await.is_err(), "ended while the main drain is held");
    assert_eq!(t.on_stop_calls.load(Ordering::SeqCst), 1, "the signal is not a second trigger");
    t.main_hooks.release.notify_one();
    let (head, body) = held.response().await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body.len(), 64);
    let ended = timeout(REAL_BOUND, &mut t.handle).await.expect("returns after the drain").unwrap();
    assert_eq!(ended.faulted, Some("probe"), "a later signal must not overwrite the fault");
}

async fn l25_a_main_loop_that_ends_early_takes_the_normal_shutdown_path() {
    let (fault_tx, fault_rx) = tokio::sync::oneshot::channel();
    let mut t = spawn_two(Side::Fault(fault_rx), Side::Real).await;
    let mut held = Conn::new(t.probe_addr).await;
    held.send(get_req("/gate", "").as_bytes()).await;
    poll_until("probe /gate entered", REAL_BOUND, || t.probe_hooks.gate_entered.load(Ordering::SeqCst) == 1).await;
    let _ = fault_tx.send(());
    poll_until("on_stop to run", REAL_BOUND, || t.on_stop_calls.load(Ordering::SeqCst) == 1).await;
    assert_refusing(t.probe_addr).await;
    t.signal.notify_one();
    assert!(timeout(Duration::from_secs(1), &mut t.handle).await.is_err(), "ended while the probe drain is held");
    assert!(!t.probe_stats.finished());
    assert_eq!(t.on_stop_calls.load(Ordering::SeqCst), 1, "the signal is not a second trigger");
    t.probe_hooks.release.notify_one();
    let (head, body) = held.response().await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body.len(), 64);
    let ended = timeout(REAL_BOUND, &mut t.handle).await.expect("returns after the drain").unwrap();
    assert_eq!(ended.faulted, Some("main"));
}

#[test]
fn l23b_the_main_probe_loop_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        l23b_the_main_loop_finishing_first_does_not_end_the_probe_drain,
        l25_a_probe_loop_that_ends_early_takes_the_normal_shutdown_path,
        l25_a_main_loop_that_ends_early_takes_the_normal_shutdown_path,
    );
}

/// ADR-0169: the boot read-back expects the kernel's doubled value on Linux and warns, naming the sysctl,
/// when a request above `wmem_max` is clamped.
#[cfg(target_os = "linux")]
#[test]
fn p9_send_buffer_read_back_expects_the_doubled_value_and_warns_when_clamped() {
    use crate::server::listen::probe_send_buffer;
    let (got, warning) = probe_send_buffer(65_536).expect("probe");
    assert_eq!((got, warning), (131_072, None));
    let Some(max) =
        std::fs::read_to_string("/proc/sys/net/core/wmem_max").ok().and_then(|s| s.trim().parse::<usize>().ok())
    else {
        return;
    };
    if max + 4096 > 1_073_741_824 {
        return;
    }
    let (got, warning) = probe_send_buffer(max + 4096).expect("probe");
    assert!(got < 2 * (max + 4096), "the kernel clamps a request above wmem_max: {got}");
    let w = warning.expect("a clamped request warns");
    assert!(w.contains("net.core.wmem_max"), "{w}");
}

// ---------------------------------------------------------------- per-source share

const SOURCE_VAR: &str = "RESTACT_MAX_CONNECTIONS_PER_SOURCE";

fn share_limits(global: Option<usize>, per_source: usize) -> ConnLimits {
    ConnLimits { max_per_source: Some(per_source), ..limits(global, None, None) }
}

fn s1_per_source_parse() {
    assert_eq!(parse_max_connections_per_source(None, Some(1024)), Ok(None));
    for off in ["off", "0", "000", " 0 ", " off "] {
        assert_eq!(parse_max_connections_per_source(Some(off), Some(1024)), Ok(None), "{off:?}");
    }
    assert_eq!(parse_max_connections_per_source(Some("4"), Some(1024)), Ok(Some(4)));
    assert_eq!(parse_max_connections_per_source(Some(" 64 "), Some(1024)), Ok(Some(64)));
    assert_eq!(
        parse_max_connections_per_source(Some("1024"), Some(1024)),
        Ok(Some(1024)),
        "equal to the cap is allowed"
    );
    assert_eq!(
        parse_max_connections_per_source(Some("5000"), None),
        Ok(Some(5000)),
        "any positive value with the cap off"
    );
    for raw in ["", "  ", "-1", "+5", "1.0", "1e3", "0x10", "1k", "OFF", "18446744073709551616", "\x1b[31m", "7\nx"] {
        let e = parse_max_connections_per_source(Some(raw), Some(1024)).expect_err(raw);
        assert!(e.contains(SOURCE_VAR) && e.ends_with("refusing to start"), "{raw:?}: {e}");
        assert!(!e.contains('\x1b') && !e.contains('\n'), "the raw value must appear escaped: {e:?}");
    }
    let e = parse_max_connections_per_source(Some("1025"), Some(1024)).expect_err("above the global cap");
    assert!(e.contains(SOURCE_VAR) && e.contains("RESTACT_MAX_CONNECTIONS") && e.ends_with("refusing to start"), "{e}");
}

fn s2_source_key_groups_addresses() {
    let k = |s: &str| source_key(s.parse().unwrap());
    assert_ne!(k("10.0.0.1"), k("10.0.0.2"));
    assert_eq!(k("10.0.0.1"), k("10.0.0.1"));
    assert_eq!(k("::ffff:1.2.3.4"), k("1.2.3.4"), "an IPv4-mapped address is that IPv4 address");
    assert_ne!(k("::ffff:1.2.3.4"), k("1.2.3.5"));
    assert_eq!(k("2001:db8:1:2:aaaa::1"), k("2001:db8:1:2:bbbb:cccc:dddd:eeee"), "one /64 shares a key");
    assert_ne!(k("2001:db8:1:2::1"), k("2001:db8:1:3::1"), "different /64s differ");
    assert_ne!(k("2001:db8:1:2::1"), k("2001:db8:2:2::1"));
    assert_ne!(k("::1"), k("127.0.0.1"));
}

fn s9_share_entries_are_removed_when_the_last_connection_drops() {
    let map = ShareMap::default();
    let (a, b) = (source_key("10.0.0.1".parse().unwrap()), source_key("10.0.0.2".parse().unwrap()));
    let a1 = ShareGuard::try_take(&map, a, 2).expect("first of A");
    let a2 = ShareGuard::try_take(&map, a, 2).expect("second of A");
    assert!(ShareGuard::try_take(&map, a, 2).is_none(), "a third of A is over the share");
    let b1 = ShareGuard::try_take(&map, b, 2).expect("first of B");
    assert_eq!(ShareGuard::entries(&map), 2);
    drop(a1);
    assert_eq!(ShareGuard::entries(&map), 2, "A still holds one");
    drop(a2);
    assert_eq!(ShareGuard::entries(&map), 1, "A's entry goes with its last connection");
    drop(b1);
    assert_eq!(ShareGuard::entries(&map), 0, "the map holds no more entries than open connections");
}

fn s9_a_zero_share_leaves_no_entry() {
    let map = ShareMap::default();
    assert!(ShareGuard::try_take(&map, source_key("10.0.0.1".parse().unwrap()), 0).is_none());
    assert_eq!(ShareGuard::entries(&map), 0);
}

#[test]
fn s1_per_source_groups_entries_zero_cases() {
    crate::tests::test_support::run_cases!(
        s1_per_source_parse,
        s2_source_key_groups_addresses,
        s9_share_entries_are_removed_when_the_last_connection_drops,
        s9_a_zero_share_leaves_no_entry,
    );
}

/// A client socket bound to `from` before it connects, or None when the address cannot be bound here.
async fn connect_from(from: &str, to: SocketAddr) -> Option<TcpStream> {
    let sock = tokio::net::TcpSocket::new_v4().unwrap();
    sock.bind(format!("{from}:0").parse().unwrap()).ok()?;
    Some(sock.connect(to).await.unwrap())
}

async fn served(c: &mut Conn) {
    let (head, body) = c.get("/ok").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body, b"ok");
}

async fn s3_a_source_over_its_share_is_reset_with_no_bytes() {
    let srv = spawn_srv(share_limits(Some(16), 3)).await;
    let mut held = Vec::new();
    for _ in 0..3 {
        held.push(Conn::new(srv.addr).await);
    }
    for c in &mut held {
        served(c).await;
    }
    let mut over = TcpStream::connect(srv.addr).await.unwrap();
    let seen = read_until_closed(&mut over, REAL_BOUND).await;
    assert!(seen.is_empty(), "a refused connection gets no HTTP bytes: {seen:?}");
    poll_until("the refusal counted", REAL_BOUND, || srv.stats.refused() == 1).await;
    assert_eq!(srv.stats.open(), 3, "the refused connection never counted as open");
    served(&mut held[0]).await;
}

async fn s4_closing_a_connection_frees_the_source_a_slot() {
    let srv = spawn_srv(share_limits(Some(16), 2)).await;
    let a = TcpStream::connect(srv.addr).await.unwrap();
    let _b = TcpStream::connect(srv.addr).await.unwrap();
    poll_until("two open", REAL_BOUND, || srv.stats.open() == 2).await;
    let mut over = TcpStream::connect(srv.addr).await.unwrap();
    assert!(read_until_closed(&mut over, REAL_BOUND).await.is_empty());
    drop(a);
    poll_until("one open", REAL_BOUND, || srv.stats.open() == 1).await;
    served(&mut Conn::new(srv.addr).await).await;
}

async fn s5_another_source_is_served_while_the_first_is_at_its_share() {
    let srv = spawn_srv(share_limits(Some(16), 2)).await;
    let _a = TcpStream::connect(srv.addr).await.unwrap();
    let _b = TcpStream::connect(srv.addr).await.unwrap();
    poll_until("two open", REAL_BOUND, || srv.stats.open() == 2).await;
    let Some(other) = connect_from("127.0.0.2", srv.addr).await else {
        eprintln!("skipped: 127.0.0.2 cannot be bound here");
        return;
    };
    let mut other = Conn { s: other, buf: Vec::new() };
    served(&mut other).await;
    let mut over = TcpStream::connect(srv.addr).await.unwrap();
    assert!(read_until_closed(&mut over, REAL_BOUND).await.is_empty(), "the first source is still at its share");
}

#[test]
fn s3_a_source_connection_served_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        s3_a_source_over_its_share_is_reset_with_no_bytes,
        s4_closing_a_connection_frees_the_source_a_slot,
        s5_another_source_is_served_while_the_first_is_at_its_share,
    );
}

async fn s6_a_refused_source_holds_no_global_slot() {
    // Global cap 4, share 2: after repeated refusals of A, B can still fill the other two slots.
    let srv = spawn_srv(share_limits(Some(4), 2)).await;
    let _a1 = TcpStream::connect(srv.addr).await.unwrap();
    let _a2 = TcpStream::connect(srv.addr).await.unwrap();
    poll_until("two open", REAL_BOUND, || srv.stats.open() == 2).await;
    for _ in 0..4 {
        let mut over = TcpStream::connect(srv.addr).await.unwrap();
        assert!(read_until_closed(&mut over, REAL_BOUND).await.is_empty());
    }
    poll_until("four refusals", REAL_BOUND, || srv.stats.refused() == 4).await;
    let (Some(b1), Some(b2)) = (connect_from("127.0.0.2", srv.addr).await, connect_from("127.0.0.2", srv.addr).await)
    else {
        eprintln!("skipped: 127.0.0.2 cannot be bound here");
        return;
    };
    let (mut b1, mut b2) = (Conn { s: b1, buf: Vec::new() }, Conn { s: b2, buf: Vec::new() });
    served(&mut b1).await;
    served(&mut b2).await;
    assert_eq!(srv.stats.open(), 4);
    assert_eq!(srv.stats.refused(), 4, "B was never refused");
}

async fn s7_the_share_is_checked_before_the_global_permit() {
    // Global cap 2 is full of A's two connections; A's third is over its share, so the per-source
    // line is the one logged and the global-cap line is not.
    crate::telemetry::test_capture::keep_callsite_registry_in_many_mode();
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let _g = tracing::subscriber::set_default(tracing_subscriber::layer::SubscriberExt::with(
        tracing_subscriber::registry(),
        layer.clone(),
    ));
    let srv = spawn_srv(share_limits(Some(2), 2)).await;
    let _a = TcpStream::connect(srv.addr).await.unwrap();
    let _b = TcpStream::connect(srv.addr).await.unwrap();
    poll_until("two open", REAL_BOUND, || srv.stats.open() == 2).await;
    let mut over = TcpStream::connect(srv.addr).await.unwrap();
    assert!(read_until_closed(&mut over, REAL_BOUND).await.is_empty());
    poll_until("the refusal counted", REAL_BOUND, || srv.stats.refused() == 1).await;
    let lines: Vec<String> = layer.events().iter().filter_map(|e| e.fields.get("message").cloned()).collect();
    assert!(lines.iter().any(|m| m.contains(SOURCE_VAR)), "the share refusal is logged: {lines:?}");
    assert!(
        !lines.iter().any(|m| m.contains("connection cap reached")),
        "the global cap was never consulted for it: {lines:?}"
    );
}

async fn s8_the_share_warning_names_the_variable_and_never_the_peer() {
    crate::telemetry::test_capture::keep_callsite_registry_in_many_mode();
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let _g = tracing::subscriber::set_default(tracing_subscriber::layer::SubscriberExt::with(
        tracing_subscriber::registry(),
        layer.clone(),
    ));
    let srv = spawn_srv(share_limits(Some(16), 1)).await;
    let _a = TcpStream::connect(srv.addr).await.unwrap();
    poll_until("one open", REAL_BOUND, || srv.stats.open() == 1).await;
    let mut over = TcpStream::connect(srv.addr).await.unwrap();
    let peer = over.local_addr().unwrap();
    assert!(read_until_closed(&mut over, REAL_BOUND).await.is_empty());
    poll_until("the refusal counted", REAL_BOUND, || srv.stats.refused() == 1).await;
    let mut over2 = TcpStream::connect(srv.addr).await.unwrap();
    assert!(read_until_closed(&mut over2, REAL_BOUND).await.is_empty());
    poll_until("two refusals", REAL_BOUND, || srv.stats.refused() == 2).await;
    let ev: Vec<_> = layer
        .events()
        .into_iter()
        .filter(|e| e.target == crate::telemetry::facade::TARGET_CONNECTIONS && e.level == "WARN")
        .collect();
    let lines: Vec<String> = ev.iter().filter_map(|e| e.fields.get("message").cloned()).collect();
    assert_eq!(lines.len(), 1, "the first refusal logs and the second is throttled: {lines:?}");
    assert!(lines[0].contains(SOURCE_VAR) && lines[0].contains('1'), "{lines:?}");
    let all = ev.iter().flat_map(|e| e.fields.values().cloned()).collect::<Vec<_>>().join(" ");
    assert!(!all.contains("127.0.0.1") && !all.contains(&peer.port().to_string()), "the line names no source: {all}");
}

#[test]
fn s6_a_refused_share_warning_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        s6_a_refused_source_holds_no_global_slot,
        s7_the_share_is_checked_before_the_global_permit,
        s8_the_share_warning_names_the_variable_and_never_the_peer,
    );
}

// ---------------------------------------------------------------- the drain deadline

const PARTIAL_HEAD: &[u8] = b"GET /ok HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Slow: ";

fn drain_limits(drain: Option<Duration>) -> ConnLimits {
    ConnLimits { drain, ..default_limits() }
}

/// A connection that is part way through a request head, counted by the server.
async fn partial_head(srv: &Srv) -> TcpStream {
    let mut c = TcpStream::connect(srv.addr).await.unwrap();
    c.write_all(PARTIAL_HEAD).await.unwrap();
    poll_until("the connection counted", REAL_BOUND, || srv.stats.open() == 1).await;
    // Let the server read the bytes before the signal.
    sleep(Duration::from_millis(200)).await;
    c
}

/// The loop returns within `bound` and leaves nothing open.
async fn ends_within(srv: &mut Srv, bound: Duration, what: &str) {
    timeout(bound, &mut srv.handle).await.unwrap_or_else(|_| panic!("{what}: still draining after {bound:?}")).unwrap();
    assert!(srv.stats.finished(), "{what}");
    assert_eq!(srv.stats.open(), 0, "{what}");
}

async fn still_draining(srv: &mut Srv, for_how_long: Duration, what: &str) {
    assert!(timeout(for_how_long, &mut srv.handle).await.is_err(), "{what}: the loop returned early");
    assert!(!srv.stats.finished(), "{what}");
}

async fn l26_a_partial_head_is_closed_at_the_drain_deadline() {
    crate::telemetry::test_capture::keep_callsite_registry_in_many_mode();
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let _g = tracing::subscriber::set_default(tracing_subscriber::layer::SubscriberExt::with(
        tracing_subscriber::registry(),
        layer.clone(),
    ));
    let mut srv = spawn_srv(drain_limits(Some(Duration::from_secs(2)))).await;
    let mut c = partial_head(&srv).await;
    let peer = c.local_addr().unwrap();
    let t0 = Instant::now();
    srv.stop.notify_one();
    still_draining(&mut srv, Duration::from_secs(1), "before the deadline").await;
    read_until_closed(&mut c, REAL_BOUND).await;
    assert!(t0.elapsed() >= Duration::from_secs(2), "closed before the deadline: {:?}", t0.elapsed());
    ends_within(&mut srv, REAL_BOUND, "after the forced close").await;
    let warns: Vec<_> = layer
        .events()
        .into_iter()
        .filter(|e| e.target == crate::telemetry::facade::TARGET_CONNECTIONS && e.level == "WARN")
        .collect();
    assert_eq!(warns.len(), 1, "one warning for the forced close");
    let all = warns[0].fields.values().cloned().collect::<Vec<_>>().join(" ");
    assert!(all.contains("closing 1 connection"), "it counts what was closed: {all}");
    assert!(!all.contains("127.0.0.1") && !all.contains(&peer.port().to_string()), "it names no peer: {all}");
}

async fn l27_a_client_that_stops_reading_is_closed_at_the_drain_deadline() {
    let mut srv = spawn_srv(drain_limits(Some(Duration::from_secs(2)))).await;
    let mut c = small_rcvbuf_client(srv.addr);
    c.write_all(get_req("/big", "").as_bytes()).await.unwrap();
    poll_until("/big entered", REAL_BOUND, || srv.hooks.big_entered.load(Ordering::SeqCst) == 1).await;
    srv.stop.notify_one();
    still_draining(&mut srv, Duration::from_secs(1), "while the response is stalled").await;
    ends_within(&mut srv, REAL_BOUND, "a stalled reader").await;
    drop(c);
}

async fn l28_a_request_released_before_the_deadline_is_delivered_and_ends_the_drain_early() {
    let mut srv = spawn_srv(drain_limits(Some(Duration::from_secs(60)))).await;
    let mut held = Conn::new(srv.addr).await;
    held.send(get_req("/gate", "").as_bytes()).await;
    poll_until("/gate entered", REAL_BOUND, || srv.hooks.gate_entered.load(Ordering::SeqCst) == 1).await;
    srv.stop.notify_one();
    still_draining(&mut srv, Duration::from_millis(500), "with a request in progress").await;
    srv.hooks.release.notify_one();
    let (head, body) = held.response().await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body.len(), 64);
    ends_within(&mut srv, Duration::from_secs(5), "once the request finished").await;
}

async fn l29_the_second_signal_cuts_the_drain_short() {
    let mut srv = spawn_srv(drain_limits(Some(Duration::from_secs(60)))).await;
    let mut c = partial_head(&srv).await;
    srv.stop.notify_one();
    still_draining(&mut srv, Duration::from_millis(500), "after the first signal").await;
    srv.hurry.send(true).unwrap();
    read_until_closed(&mut c, Duration::from_secs(5)).await;
    ends_within(&mut srv, Duration::from_secs(5), "after the second signal").await;
}

async fn l30_a_dropped_second_signal_sender_is_no_second_signal() {
    let (tx, rx) = watch::channel(false);
    drop(tx);
    assert!(timeout(Duration::from_millis(300), when_set(rx)).await.is_err(), "a dropped sender resolved the wait");
    let (tx, rx) = watch::channel(false);
    tx.send(true).unwrap();
    timeout(REAL_BOUND, when_set(rx)).await.expect("a set value resolves");

    let mut srv = spawn_srv(drain_limits(Some(Duration::from_secs(60)))).await;
    let _c = partial_head(&srv).await;
    drop(std::mem::replace(&mut srv.hurry, watch::channel(false).0));
    srv.stop.notify_one();
    still_draining(&mut srv, Duration::from_secs(1), "with the second-signal sender gone").await;
}

async fn l31_an_idle_keep_alive_connection_still_closes_at_once() {
    let mut srv = spawn_srv(drain_limits(Some(Duration::from_secs(60)))).await;
    let mut c = Conn::new(srv.addr).await;
    let (head, _) = c.get("/ok").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    srv.stop.notify_one();
    read_until_closed(&mut c.s, Duration::from_secs(5)).await;
    ends_within(&mut srv, Duration::from_secs(5), "with only an idle connection").await;
}

async fn l32_without_a_drain_deadline_the_loop_waits() {
    let mut srv = spawn_srv(drain_limits(None)).await;
    let mut held = Conn::new(srv.addr).await;
    held.send(get_req("/gate", "").as_bytes()).await;
    poll_until("/gate entered", REAL_BOUND, || srv.hooks.gate_entered.load(Ordering::SeqCst) == 1).await;
    srv.stop.notify_one();
    still_draining(&mut srv, Duration::from_secs(2), "with no deadline").await;
    srv.hooks.release.notify_one();
    let (head, _) = held.response().await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    ends_within(&mut srv, REAL_BOUND, "once the request finished").await;
}

/// The header deadline is off here, so only the probe listener's own drain can close the connection.
async fn l33_the_probe_listeners_limits_bound_its_drain() {
    let limits = ConnLimits { header_read: None, ..probe_limits(None) };
    assert_eq!(limits.drain, Some(Duration::from_secs(5)));
    let mut srv = spawn_srv(limits).await;
    let _c = partial_head(&srv).await;
    srv.stop.notify_one();
    ends_within(&mut srv, REAL_BOUND, "a partial head on the probe listener").await;
}

/// Read back in the accept loop, just before hyper takes the socket: a client cannot see the server's option.
#[tokio::test]
async fn l34_every_accepted_connection_has_nagle_off_on_both_listeners() {
    let main = limits(Some(8), Some(REAL_BOUND), Some(REAL_BOUND));
    for (which, l) in [
        ("main", main),
        ("main with a send buffer", ConnLimits { send_buffer: Some(65_536), ..main }),
        ("probe", probe_limits(None)),
    ] {
        let srv = spawn_srv(l).await;
        for n in 1..=2 {
            let (head, _) = Conn::new(srv.addr).await.get("/ok").await;
            assert!(head.starts_with("HTTP/1.1 200"), "{which}: {head}");
            assert_eq!(srv.stats.nodelay(), n, "{which}: connection {n} was served without TCP_NODELAY");
        }
    }
}

fn p9_the_drain_deadline_is_the_request_timeout_and_five_seconds() {
    assert_eq!(drain_deadline(60_000), Duration::from_secs(65));
    assert_eq!(drain_deadline(1_000), Duration::from_secs(6));
    assert_eq!(drain_deadline(0), Duration::from_secs(65), "with the timeout off its default stands in");
    // Accepted operations start until the verb wall-clock ceiling before it.
    use crate::server::serve::start_window;
    assert_eq!(start_window(60_000, 30_000), Duration::from_secs(35));
    assert_eq!(start_window(1_000, 30_000), Duration::ZERO);
}

#[test]
fn p9_drain_deadline_cases() {
    crate::tests::test_support::run_cases!(p9_the_drain_deadline_is_the_request_timeout_and_five_seconds,);
}

#[test]
fn l26_drain_deadline_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        l26_a_partial_head_is_closed_at_the_drain_deadline,
        l27_a_client_that_stops_reading_is_closed_at_the_drain_deadline,
        l28_a_request_released_before_the_deadline_is_delivered_and_ends_the_drain_early,
        l29_the_second_signal_cuts_the_drain_short,
    );
}

#[test]
fn l30_drain_signal_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        l30_a_dropped_second_signal_sender_is_no_second_signal,
        l31_an_idle_keep_alive_connection_still_closes_at_once,
        l32_without_a_drain_deadline_the_loop_waits,
        l33_the_probe_listeners_limits_bound_its_drain,
    );
}
