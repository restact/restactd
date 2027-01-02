//! Shared test-only helpers (restact#1030).
//!
//! The lib test binary runs every `#[cfg(test)]` test in one process, in parallel, and several
//! tests spawn the `restactd` binary as a child. A child inherits the parent's environment at
//! spawn time, so a spawned host must never see configuration it was not given explicitly.

use std::net::SocketAddr;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::telemetry::OPENTELEMETRY_ENV_PREFIX;

/// `RESTACT_*` variables a spawned host legitimately receives from the test environment (CI
/// legs set them): the PostgreSQL backend, the runner / example artifact paths and the
/// "require the artifact" switches. Everything else under `RESTACT_*` and the OpenTelemetry
/// prefix ([`OPENTELEMETRY_ENV_PREFIX`]) is removed.
const FORWARD: &[&str] = &[
    "RESTACT_DATABASE_URL",
    "RESTACT_TEST_REQUIRE_PG",
    "RESTACT_JS_RUNNER_WASM",
    "RESTACT_PY_RUNNER_WASM",
    "RESTACT_REQUIRE_JS",
    "RESTACT_REQUIRE_PY",
    "RESTACT_REQUIRE_DEMO",
    "RESTACT_REQUIRE_SDK",
];

/// Whether `line` opens an inline module at column 0, whatever its visibility. The integration tests' twin is
/// `opens_inline_mod` in `host/tests/common/site_pin.rs`.
pub(crate) fn opens_inline_mod(line: &str) -> bool {
    let decl = match line.strip_prefix("pub") {
        Some(rest) if rest.starts_with('(') => rest.split_once(')').map_or("", |(_, d)| d).trim_start(),
        Some(rest) => rest.trim_start(),
        None => line,
    };
    decl.starts_with("mod ") && line.trim_end().ends_with('{')
}

/// Registers an action at `route` on a stub worker's parent: it resolves a call before it spawns a worker, so
/// the stubbed reply is reached only for a route it holds.
pub(crate) fn register_stub_route(inner: &crate::wasm_exec::WasmtimeExecutor, route: &str) {
    let spec = crate::wasm_exec::NativeVerbSpec::new(
        crate::wasm_exec::VerbKind::Action,
        crate::policy::Policy::default_for("stub"),
    );
    inner.register_native_verb(route, spec, Arc::new(|_| Ok(Vec::new())));
}

/// Declares `members` on every object `route` binds, readable only by `read` (a stub verb carries the declaration).
pub(crate) fn declare_members(
    exec: &crate::wasm_exec::WasmtimeExecutor,
    route: &str,
    members: &[&str],
    read: Vec<crate::policy::Subject>,
) {
    declare(exec, route, members, read, false, None);
}

/// [`declare_members`] for members an object takes from its ancestors, else from `default`.
pub(crate) fn declare_inherited(
    exec: &crate::wasm_exec::WasmtimeExecutor,
    route: &str,
    members: &[&str],
    read: crate::policy::Subject,
    default: Option<&str>,
) {
    declare(exec, route, members, vec![read], true, default);
}

fn declare(
    exec: &crate::wasm_exec::WasmtimeExecutor,
    route: &str,
    members: &[&str],
    read: Vec<crate::policy::Subject>,
    inherit: bool,
    default: Option<&str>,
) {
    let mut spec = crate::wasm_exec::NativeVerbSpec::new(
        crate::wasm_exec::VerbKind::Action,
        crate::policy::Policy::default_for("alice"),
    );
    spec.data_properties = members
        .iter()
        .map(|name| crate::policy::PropertyDef {
            name: name.to_string(),
            scope: crate::policy::PropScope::Instance,
            final_: false,
            ty: None,
            default: default.map(serde_json::Value::from),
            max_bytes: None,
            inherit,
            acl: crate::policy::PropAcl { read: read.clone(), write: vec![crate::policy::Subject::Owner] },
        })
        .collect();
    exec.register_native_verb(route, spec, Arc::new(|_| Ok(Vec::new())));
}

/// Runs `f` and returns its result with every log event it raised, as `(target, message)`.
pub(crate) fn logged<T>(f: impl FnOnce() -> T) -> (T, Vec<(String, String)>) {
    use tracing_subscriber::layer::SubscriberExt as _;
    crate::telemetry::test_capture::keep_callsite_registry_in_many_mode();
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let out = tracing::subscriber::with_default(tracing_subscriber::registry().with(layer.clone()), || {
        tracing::callsite::rebuild_interest_cache();
        f()
    });
    let events =
        layer.events().into_iter().map(|e| (e.target, e.fields.get("message").cloned().unwrap_or_default())).collect();
    (out, events)
}

/// A `PUT` of the secret `name`'s value, for a test whose subject is not that request. No token sends it anonymously.
pub(crate) fn put_secret_request(
    token: Option<&str>,
    name: &str,
    value: &str,
) -> axum::http::Request<axum::body::Body> {
    let mut req = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("/secrets/{name}"))
        .header(axum::http::header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        req = req.header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"));
    }
    req.body(axum::body::Body::from(serde_json::json!({ "value": value }).to_string())).expect("secret request")
}

/// Sends [`put_secret_request`].
pub(crate) async fn put_secret(
    app: &Arc<crate::AppState>,
    token: Option<&str>,
    name: &str,
    value: &str,
) -> (axum::http::StatusCode, String) {
    let router = crate::build_router(app.clone(), Vec::new());
    let resp = tower::ServiceExt::oneshot(router, put_secret_request(token, name, value)).await.expect("router");
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    (status, String::from_utf8_lossy(&body).into_owned())
}

type IsolatedCase = (&'static str, fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>);

/// A case's panic payload as text.
fn panic_text(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "(non-string panic)".to_string())
}

fn report_failures(total: usize, failed: Vec<(&'static str, String)>) {
    if failed.is_empty() {
        return;
    }
    let mut msg = format!("{} of {total} cases failed:\n", failed.len());
    for (name, why) in &failed {
        msg.push_str(&format!("  - {name}: {why}\n"));
    }
    panic!("{msg}");
}

/// Runs every case in order, each on a fresh thread named after it, so no thread-local counter, override or armed
/// seam one case leaves behind reaches the next; process-wide state (environment, statics) still carries over
/// from case to case. Fails once at the end naming each case that panicked, instead of stopping at the first and
/// hiding the rest. Use `run_cases!`.
pub(crate) fn run_each(cases: &[(&'static str, fn())]) {
    let mut failed = Vec::new();
    for (name, case) in cases {
        let case = *case;
        let joined =
            std::thread::Builder::new().name((*name).to_string()).spawn(case).expect("a thread for the case").join();
        if let Err(p) = joined {
            failed.push((*name, panic_text(&*p)));
        }
    }
    report_failures(cases.len(), failed);
}

pub(crate) type LocalCase<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>>;

/// The async twin of [`run_each`] for a multi-thread runtime, where a task hops threads and thread-locals mean nothing: the
/// cases run one after another in the caller's runtime and task. A case that needs a runtime of its own uses
/// `run_isolated_async_cases!`. Use `run_async_cases!`.
pub(crate) async fn run_each_async(cases: Vec<(&'static str, LocalCase<'_>)>) {
    let total = cases.len();
    let mut failed = Vec::new();
    for (name, mut case) in cases {
        let outcome = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| case.as_mut().poll(cx))) {
                Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
                Ok(std::task::Poll::Ready(())) => std::task::Poll::Ready(Ok(())),
                Err(p) => std::task::Poll::Ready(Err(p)),
            }
        })
        .await;
        if let Err(p) = outcome {
            failed.push((name, panic_text(&*p)));
        }
    }
    report_failures(total, failed);
}

/// `run_cases!(a, b, c)`: calls each `fn a()` in order and reports every one that panics, by name.
macro_rules! run_cases {
    ($($f:path),+ $(,)?) => {
        $crate::tests::test_support::run_each(&[$((stringify!($f), (|| $f()) as fn())),+])
    };
}
pub(crate) use run_cases;

/// `run_async_cases!(a, b, c)`: awaits each `async fn a()` in order and reports every one that panics, by name.
macro_rules! run_async_cases {
    ($($f:path),+ $(,)?) => {
        $crate::tests::test_support::run_each_async(vec![$((
            stringify!($f),
            ::std::boxed::Box::pin($f()) as ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = ()> + '_>>,
        )),+])
        .await
    };
}
pub(crate) use run_async_cases;

/// Runs each case on its own thread, on a fresh current-thread runtime (clock paused when `start_paused`), so no
/// case sees a sibling's timers, paused-clock advances or spawned tasks, and reports every failing case by name.
/// For cases whose invariants assume a runtime of their own. Use `run_isolated_async_cases!`.
pub(crate) fn run_each_isolated(start_paused: bool, cases: &[IsolatedCase]) {
    let mut failed = Vec::new();
    for (name, case) in cases {
        let case = *case;
        let joined = std::thread::Builder::new()
            .name((*name).to_string())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .start_paused(start_paused)
                    .build()
                    .expect("a test runtime");
                rt.block_on(case());
            })
            .expect("a thread for the case")
            .join();
        if let Err(p) = joined {
            failed.push((*name, panic_text(&*p)));
        }
    }
    report_failures(cases.len(), failed);
}

/// `run_isolated_async_cases!(paused; a, b)` (or `unpaused`): each `async fn` on its own runtime, by name on failure.
macro_rules! run_isolated_async_cases {
    (paused; $($f:path),+ $(,)?) => { $crate::tests::test_support::run_isolated_async_cases!(@ true; $($f),+) };
    (unpaused; $($f:path),+ $(,)?) => { $crate::tests::test_support::run_isolated_async_cases!(@ false; $($f),+) };
    (@ $paused:literal; $($f:path),+) => {
        $crate::tests::test_support::run_each_isolated($paused, &[$((
            stringify!($f),
            (|| ::std::boxed::Box::pin($f()) as ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = ()>>>) as fn() -> ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = ()>>>,
        )),+])
    };
}
pub(crate) use run_isolated_async_cases;

/// Seed the repository bundles `rels` (paths under the repository root) the way boot does: plan every manifest, then
/// apply (ADR-0193). A refused plan or a failed required entry panics; an optional entry that does not apply only warns,
/// so a caller asserts the state it needs afterwards.
pub(crate) fn seed_bundles(st: &crate::AppState, rels: &[&str]) {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let dirs: Vec<std::path::PathBuf> = rels.iter().map(|r| root.join(r)).collect();
    let plan =
        crate::seed::plan(&crate::write_rules::WriteRules::from_state(st), &dirs).expect("the seed plan is accepted");
    crate::seed::apply(st, &plan).expect("the seed applies");
}

/// Seed only the playground's example scripts: the manifest entries of `examples/restact-seed.json` that name
/// `playground/examples/*`, with their files, in a scratch bundle. The scripting-tier tests need these six verbs, not the
/// demo and renderer components the whole `examples` bundle adds (each a compile).
pub(crate) fn seed_playground_scripts(st: &crate::AppState) {
    const PREFIX: &str = "playground/examples/";
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples");
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.join("restact-seed.json")).expect("the examples manifest reads"))
            .expect("the examples manifest parses");
    let entries: Vec<serde_json::Value> = manifest["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .filter(|e| e["module"].as_str().is_some_and(|m| m.starts_with(PREFIX)))
        .cloned()
        .collect();
    assert!(!entries.is_empty(), "the examples manifest names no playground script");
    let dir = tempfile::tempdir().expect("scratch bundle");
    for e in &entries {
        let module = e["module"].as_str().expect("module");
        std::fs::create_dir_all(dir.path().join(PREFIX)).expect("scratch dir");
        std::fs::copy(root.join(module), dir.path().join(module)).expect("copy the script");
    }
    let scratch = serde_json::json!({ "restact_seed": 1, "entries": entries });
    std::fs::write(dir.path().join("restact-seed.json"), serde_json::to_vec(&scratch).expect("serialize"))
        .expect("write the manifest");
    let plan = crate::seed::plan(&crate::write_rules::WriteRules::from_state(st), &[dir.path().to_path_buf()])
        .expect("the seed plan is accepted");
    crate::seed::apply(st, &plan).expect("the seed applies");
}

/// A port that refuses connections and stays reserved while the guard lives: one socket that is
/// bound but never `listen()`ed, so on Linux the kernel answers a connect with RST and no bind (std or
/// `:0`) can take the port. It is dual-stack (`[::]:0`) so `127.0.0.1`, `::1` and therefore
/// `localhost` are all held; where AF_INET6 is unavailable it holds IPv4 loopback only. Keep it
/// in a named binding THROUGH the dial (restact#605, restact#1045).
pub(crate) struct ClosedPort {
    port: u16,
    _socket: socket2::Socket,
}

impl ClosedPort {
    pub(crate) fn bind() -> Self {
        use socket2::{Domain, Protocol, Socket, Type};
        let dual = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP)).ok().and_then(|s| {
            s.set_only_v6(false).ok()?;
            let any: SocketAddr = "[::]:0".parse().ok()?;
            s.bind(&any.into()).ok()?;
            Some(s)
        });
        let socket = dual.unwrap_or_else(|| {
            let s = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).expect("socket");
            let addr: SocketAddr = "127.0.0.1:0".parse().expect("loopback addr");
            s.bind(&addr.into()).expect("bind an ephemeral port to hold it closed");
            s
        });
        let port = socket.local_addr().expect("local_addr").as_socket().expect("inet addr").port();
        Self { port, _socket: socket }
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }
}

/// One listening socket, followed by its inode: once it closes, its port may still be held by a child process's copy
/// until its `exec` (restactd#2326) or by another test's socket (restact#1093), so the port alone says too little.
pub(crate) struct ListeningSocket {
    addr: SocketAddr,
    inode: Option<String>,
}

impl ListeningSocket {
    pub(crate) fn of(listener: &std::net::TcpListener) -> Self {
        Self { addr: listener.local_addr().expect("addr"), inode: socket_inode(listener) }
    }

    /// Has the socket stopped listening, within `within`? With an inode nothing is dialled, so another test's one-shot
    /// listener is not used up (restact#1033); without `/proc` one refused connect counts as released.
    pub(crate) fn released(&self, within: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + within;
        let mut absent = 0;
        let mut probed = false;
        loop {
            if std::net::TcpListener::bind(self.addr).is_ok() {
                return true;
            }
            match &self.inode {
                // A table read while other sockets come and go can miss a row, so one absence is not enough.
                Some(inode) if inode_listens(inode) => absent = 0,
                Some(_) => absent += 1,
                None if !probed => {
                    probed = true;
                    let probe = std::net::TcpStream::connect_timeout(&self.addr, std::time::Duration::from_millis(200));
                    if probe.is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused) {
                        return true;
                    }
                }
                None => {}
            }
            if absent >= 2 {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Panic unless the socket is released within 5 s.
    pub(crate) fn assert_released(&self) {
        assert!(
            self.released(std::time::Duration::from_secs(5)),
            "the port is free after Drop: the server's own socket still listens on {}",
            self.addr
        );
    }
}

/// The inode in `/proc/self/fd/<n>` (`socket:[<inode>]`), or `None` where there is no such link.
fn socket_inode(listener: &std::net::TcpListener) -> Option<String> {
    use std::os::fd::AsRawFd as _;
    let link = std::fs::read_link(format!("/proc/self/fd/{}", listener.as_raw_fd())).ok()?;
    Some(link.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')?.to_string())
}

/// Does a socket with this inode listen, by the kernel's table (state `0A` in field 3, the inode in field 9)? An
/// unreadable IPv4 table counts as listening, so it can't hide a leak; the IPv6 one is missing where IPv6 is off.
fn inode_listens(inode: &str) -> bool {
    let Ok(v4) = std::fs::read_to_string("/proc/net/tcp") else { return true };
    let v6 = std::fs::read_to_string("/proc/net/tcp6").unwrap_or_default();
    v4.lines().chain(v6.lines()).any(|row| {
        let fields: Vec<&str> = row.split_whitespace().collect();
        fields.get(3) == Some(&"0A") && fields.get(9) == Some(&inode)
    })
}

/// The core of every one-shot loopback test server (restact#1054): the egress, LLM, wasm_exec and
/// TLS listeners differ only in how they handle a connection, which each passes in as `serve`.
///
/// - It binds the first address its spec resolves to and records it until `Drop`. The egress
///   resolver's test hook answers `localhost` on that port with it ([`listener_on_port`]), so a
///   later lookup that lists `::1` and `127.0.0.1` in the other order still dials this listener.
/// - It keeps a clone of the listening socket until `Drop` (restact#1033), so after `serve` returns
///   the OS cannot hand the port to another test's listener.
/// - `Drop` sets the stop flag, then connects to wake a `serve` blocked in `accept`. That wake-up
///   lands on this server (the port is still held) and [`Incoming::next`] never yields it.
pub(crate) struct LoopbackServer {
    /// Fixed: `Drop` removes the `LISTENERS` entry that holds it.
    pub(crate) addr: SocketAddr,
    pub(crate) port: u16,
    pub(crate) handle: Option<std::thread::JoinHandle<()>>,
    /// Set by `Drop` before its wake-up connect.
    stop: Arc<AtomicBool>,
    /// A clone of the listening socket, held until `Drop` so the port stays bound.
    _keep_bound: std::net::TcpListener,
}

/// What `serve` accepts from: the listening socket and `Drop`'s stop flag.
pub(crate) struct Incoming {
    listener: std::net::TcpListener,
    stop: Arc<AtomicBool>,
}

impl Incoming {
    /// The next connection, or `None` once `Drop` has begun (its wake-up connect included) or
    /// the accept fails.
    pub(crate) fn next(&self) -> Option<std::net::TcpStream> {
        let (sock, _) = self.listener.accept().ok()?;
        (!self.stopped()).then_some(sock)
    }

    /// `Drop` has begun: a handler that blocks again after accepting (a read) checks this before
    /// it serves.
    pub(crate) fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
}

/// Every live [`LoopbackServer`]: the thread that started it and the address it holds.
static LISTENERS: std::sync::Mutex<Vec<(std::thread::ThreadId, SocketAddr)>> = std::sync::Mutex::new(Vec::new());

/// The live test listener on `port`: the calling thread's own if it has exactly one there, else the
/// only one in the process (a call may dial from a pool thread). `None` when that is ambiguous.
pub(crate) fn listener_on_port(port: u16) -> Option<SocketAddr> {
    let live = LISTENERS.lock().unwrap_or_else(|e| e.into_inner());
    let me = std::thread::current().id();
    let sole = |own: bool| {
        let mut on_port = live.iter().filter(|(t, a)| a.port() == port && (!own || *t == me)).map(|(_, a)| *a);
        on_port.next().filter(|_| on_port.next().is_none())
    };
    sole(true).or_else(|| sole(false))
}

impl LoopbackServer {
    /// Bind `bind_spec` (e.g. `localhost:0`, `127.0.0.2:0`) and run `serve` on its own thread.
    pub(crate) fn start(bind_spec: &str, serve: impl FnOnce(Incoming) + Send + 'static) -> Self {
        use std::net::ToSocketAddrs as _;
        let bind_to =
            bind_spec.to_socket_addrs().expect("resolve the bind address").next().expect("at least one address");
        let listener = std::net::TcpListener::bind(bind_to).expect("bind a loopback listener");
        Self::from_listener(listener, serve)
    }

    /// Run `serve` on an already-bound listener, so a caller that must pick the port itself (see
    /// [`bind_same_port_pair`]) holds it from the moment it is chosen.
    pub(crate) fn from_listener(
        listener: std::net::TcpListener,
        serve: impl FnOnce(Incoming) + Send + 'static,
    ) -> Self {
        let addr = listener.local_addr().expect("addr");
        let keep_bound = listener.try_clone().expect("clone the listening socket");
        let stop = Arc::new(AtomicBool::new(false));
        let incoming = Incoming { listener, stop: stop.clone() };
        let handle = std::thread::spawn(move || serve(incoming));
        LISTENERS.lock().unwrap_or_else(|e| e.into_inner()).push((std::thread::current().id(), addr));
        Self { addr, port: addr.port(), handle: Some(handle), stop, _keep_bound: keep_bound }
    }
}

/// A one-shot TLS origin on loopback, serving a self-signed certificate for
/// `cert_name`. The point is the NAME: the host verifies the certificate
/// against the connector's DECLARED host, so a certificate for anything else
/// must be rejected — the argument part 3 could only make in prose.
///
/// Its bind, keep-bound, stop and wake-up core is `test_support::LoopbackServer`
/// (restact#1033, restact#1054).
pub(crate) struct TlsListener {
    server: LoopbackServer,
    /// The serving thread's report on the one connection (restact#1045).
    saw: std::sync::mpsc::Receiver<TlsSaw>,
}

impl std::ops::Deref for TlsListener {
    type Target = LoopbackServer;
    fn deref(&self) -> &Self::Target {
        &self.server
    }
}

/// What the TLS server saw of its one connection. A refused, misrouted, reset or plaintext
/// connection never yields a parsed ClientHello, so `sni.is_some()` proves a TLS client
/// really began a handshake with this listener.
#[derive(Debug, Default)]
pub(crate) struct TlsSaw {
    /// A complete ClientHello was parsed.
    pub(crate) client_hello: bool,
    /// Its server_name (SNI), if it carried one.
    pub(crate) sni: Option<String>,
    /// The handshake finished and the request was read.
    pub(crate) completed: bool,
}

impl TlsListener {
    /// The serving thread's report. Bounded, so a dial that never reaches the listener fails
    /// the test instead of hanging it: no report in time reads as "saw nothing".
    pub(crate) fn server_saw(&self) -> TlsSaw {
        self.saw.recv_timeout(std::time::Duration::from_secs(5)).unwrap_or_default()
    }

    pub(crate) fn start(cert_name: &str) -> Self {
        use std::io::{Read, Write};
        let cert = rcgen::generate_simple_self_signed(vec![cert_name.to_string()]).expect("self-signed certificate");
        let der = cert.cert.der().to_vec();
        let key = cert.signing_key.serialize_der();
        // ring stays the provider (ADR-0133 decision 3); rustls 0.23.48 deprecates it for lacking post-quantum key exchange (restactd#1993).
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::pki_types::CertificateDer::from(der)],
                rustls::pki_types::PrivateKeyDer::try_from(key).expect("key"),
            )
            .expect("server config");
        let cfg = Arc::new(cfg);
        let (tx, saw) = std::sync::mpsc::channel();
        // Bound to `localhost` because callers dial that name.
        let server = LoopbackServer::start("localhost:0", move |incoming| {
            let Some(mut sock) = incoming.next() else {
                return;
            };
            // Parse the ClientHello first, so the SNI is recorded even if the client then
            // abandons the handshake over the certificate.
            let mut acceptor = rustls::server::Acceptor::default();
            sock.set_read_timeout(Some(std::time::Duration::from_secs(5))).ok();
            let accepted = loop {
                match acceptor.read_tls(&mut sock) {
                    Ok(0) | Err(_) => {
                        let _ = tx.send(TlsSaw::default());
                        return;
                    }
                    Ok(_) => {}
                }
                match acceptor.accept() {
                    Ok(Some(accepted)) => break accepted,
                    Ok(None) => {}
                    Err(_) => {
                        let _ = tx.send(TlsSaw::default());
                        return;
                    }
                }
            };
            let mut saw = TlsSaw {
                client_hello: true,
                sni: accepted.client_hello().server_name().map(str::to_string),
                completed: false,
            };
            let Ok(mut conn) = accepted.into_connection(cfg) else {
                let _ = tx.send(saw);
                return;
            };
            let mut tls = rustls::Stream::new(&mut conn, &mut sock);
            let mut buf = [0u8; 8192];
            // A handshake failure ends here, which is the point of the
            // wrong-name case: nothing is ever served.
            if tls.read(&mut buf).is_err() {
                let _ = tx.send(saw);
                return;
            }
            saw.completed = true;
            let _ = tx.send(saw);
            let body = r#"{"tls":"ok"}"#;
            let _ = tls.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
            let _ = tls.flush();
        });
        Self { server, saw }
    }
}

/// Two bound listeners on one port: `127.0.0.2` and `127.0.0.1`. The kernel proves a port free
/// on one address only, so the second bind can lose to another process; that retries with a fresh
/// port. `first` is the first `127.0.0.2` candidate (a test injects one whose port is taken).
pub(crate) fn bind_same_port_pair(
    first: Option<std::net::TcpListener>,
) -> (std::net::TcpListener, std::net::TcpListener) {
    let mut first = first;
    loop {
        let a = first.take().unwrap_or_else(|| std::net::TcpListener::bind("127.0.0.2:0").expect("bind 127.0.0.2"));
        let port = a.local_addr().expect("addr").port();
        match std::net::TcpListener::bind(("127.0.0.1", port)) {
            Ok(b) => return (a, b),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => continue,
            Err(e) => panic!("bind 127.0.0.1:{port}: {e}"),
        }
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        // Its address is unique while the socket is held, whichever thread drops it.
        LISTENERS.lock().unwrap_or_else(|e| e.into_inner()).retain(|(_, a)| *a != self.addr);
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
const PROXY_KEYS: [&str; 6] = ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy", "HTTPS_PROXY", "https_proxy"];
const NO_PROXY_KEYS: [&str; 2] = ["NO_PROXY", "no_proxy"];

/// Points every proxy variable at `proxy_url` and clears `NO_PROXY` (ureq 3 honours it, so a
/// covering value would hide a missing `.proxy(None)`), under one process-wide lock shared by every
/// test that sets them. Restores the previous values on drop, even on panic.
pub(crate) struct ProxyEnv {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl ProxyEnv {
    pub(crate) fn route_all_to(proxy_url: &str) -> Self {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = PROXY_KEYS.iter().chain(NO_PROXY_KEYS.iter()).map(|k| (*k, std::env::var_os(k))).collect();
        for k in PROXY_KEYS {
            std::env::set_var(k, proxy_url);
        }
        for k in NO_PROXY_KEYS {
            std::env::remove_var(k);
        }
        Self { saved, _lock }
    }
}

impl Drop for ProxyEnv {
    fn drop(&mut self) {
        for (k, v) in self.saved.drain(..) {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
}

/// Proxy variables a spawned host's HTTP client would honour.
const PROXY: &[&str] = &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy", "HTTPS_PROXY", "https_proxy"];

/// The subset of `inherited` names to strip: every `RESTACT_*`, OpenTelemetry or proxy name that
/// is not forwarded. Pure, so the selection is testable on synthetic names.
fn keys_to_scrub<'a>(inherited: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    inherited
        .filter(|k| {
            ((k.starts_with("RESTACT_") || k.starts_with(OPENTELEMETRY_ENV_PREFIX)) && !FORWARD.contains(k))
                || PROXY.contains(k)
        })
        .collect()
}

/// Whether [`scrub_inherited_env`] strips `name` from a spawned host. The worker command reads the
/// process environment itself, so it asks this instead of removing names after the fact.
pub(crate) fn is_scrubbed(name: &str) -> bool {
    !keys_to_scrub(std::iter::once(name)).is_empty()
}

/// Remove every inherited `RESTACT_*`, OpenTelemetry and proxy variable that is not in [`FORWARD`]
/// from `cmd`. A `Command` captures the parent's environment at `spawn()`, so this strips what
/// is present when it is called (a variable a parallel test sets later is still inherited);
/// the lib tests mutate only variables a child does not act on (the proxy tests set the
/// proxy variables via [`ProxyEnv`], and no lib-test child makes an outbound HTTP call). Call it BEFORE setting the
/// variables the test means the child to see.
pub(crate) fn scrub_inherited_env(cmd: &mut Command) {
    let inherited: Vec<String> = std::env::vars_os().filter_map(|(k, _)| k.into_string().ok()).collect();
    for k in keys_to_scrub(inherited.iter().map(String::as_str)) {
        cmd.env_remove(k);
    }
    // `RESTACT_PG_ALLOW_PLAINTEXT` is flipped by the `pg` tests and no spawned child opens
    // PostgreSQL, so never inherit the live value.
    cmd.env_remove("RESTACT_PG_ALLOW_PLAINTEXT");
}

/// A `Command` for the built `restactd` binary with a scrubbed inherited environment.
pub(crate) fn host_command(bin: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(bin);
    scrub_inherited_env(&mut cmd);
    cmd
}

/// Records bus events in arrival order (restact#1020). The first non-`onDelete` event after arming starts
/// `delete` on another thread, then waits long enough for that delete to take the object's lock if the writer
/// has released it, so an event published inside the writer's critical section lands BEFORE the `onDelete`.
pub(crate) struct OrderProbe {
    pub(crate) armed: AtomicBool,
    pub(crate) delete: std::sync::OnceLock<Arc<dyn Fn() + Send + Sync>>,
    pub(crate) order: std::sync::Mutex<Vec<String>>,
    pub(crate) deleter: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl crate::events::EventTransport for OrderProbe {
    fn publish(&self, _topic: &str, name: &str, _data: &str, _pre: Option<&crate::policy::PreDeleteRead>) -> u64 {
        if name != "onDelete" && self.armed.swap(false, Ordering::SeqCst) {
            let d = self.delete.get().expect("deleter installed").clone();
            *self.deleter.lock().unwrap() = Some(std::thread::spawn(move || d()));
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let mut order = self.order.lock().unwrap();
        order.push(name.to_string());
        order.len() as u64
    }
    fn replay(&self, _t: &str, _a: u64, _e: usize, _b: usize) -> (Vec<crate::events::Event>, bool) {
        (Vec::new(), false)
    }
    fn replay_mark(&self) -> Option<(String, u64)> {
        Some(("test".to_string(), 0))
    }
    fn deleted_since(&self, _topics: &[String], _mark: u64) -> Option<Vec<String>> {
        Some(Vec::new())
    }
    fn deleted_after(&self, _topic: &str, _seq: u64) -> bool {
        false
    }
}

/// The name a verb owned by `owner` sees for `subject` under the key this test store holds (ADR-0173 D2).
/// A test computes the expected value with it rather than comparing against the real subject.
pub(crate) fn pw(store: &dyn crate::store::Store, owner: &str, subject: &str) -> String {
    let key = store.load_identity_key().expect("identity key readable").expect("the test executor stored a key");
    crate::identity::pairwise(&key, owner, subject)
}

/// What a verb that reads its caller must see: 43 characters of unpadded base64url, never the real name.
pub(crate) fn assert_pairwise_shape(seen: &str, real: &str, what: &str) {
    assert_eq!(seen.len(), 43, "{what}: a pairwise subject is 43 characters, got {seen:?}");
    assert!(
        seen.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "{what}: base64url alphabet: {seen:?}"
    );
    assert_ne!(seen, real, "{what}: the real subject must not reach the verb");
}

/// A stored upload as the registry holds it, inserted past the deploy gate.
pub(crate) fn uploaded(props: Vec<crate::policy::PropertyDef>) -> crate::registry::DeployedVerb {
    use crate::registry::{CodeWriter, DeployedVerb};
    DeployedVerb {
        call_owners: Default::default(),
        declared: Default::default(),
        owner_authored: false,
        code_writer: CodeWriter::NotOwner,
        anonymous_code: false,
        http: None,
        sha256: "deadbeef".into(),
        kind: crate::VerbKind::Action,
        limits: crate::Limits::default(),
        imports: vec![],
        allowed_calls: Default::default(),
        action_calls: Default::default(),
        policy: crate::tests::secrets_rig::public_policy("mallory"),
        granted_compose: false,
        granted_data: false,
        granted_event: false,
        granted_llm: false,
        source_media_type: "application/wasm".into(),
        source_sha256: None,
        produces: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        data_properties: props.into_iter().map(Into::into).collect(),
        runs_as_owner: false,
        invoker_grant: false,
        invoker_via: Vec::new(),
        elevated: None,
        paused: false,
        code_fault: None,
        native: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_to_scrub_strips_restact_otel_and_proxy_but_keeps_forwarded_and_unrelated() {
        let otel_x = format!("{OPENTELEMETRY_ENV_PREFIX}X_1030");
        let otel_endpoint = format!("{OPENTELEMETRY_ENV_PREFIX}EXPORTER_OTLP_ENDPOINT");
        let names = [
            "RESTACT_X_1030",
            "RESTACT_SECRETS_URL",
            otel_x.as_str(),
            otel_endpoint.as_str(),
            "HTTP_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "RESTACT_DATABASE_URL",
            "RESTACT_JS_RUNNER_WASM",
            "RESTACT_REQUIRE_JS",
            "PATH",
            "HOME",
            "MY_RESTACT_X",
        ];
        let got = keys_to_scrub(names.iter().copied());
        assert_eq!(
            got,
            [
                "RESTACT_X_1030",
                "RESTACT_SECRETS_URL",
                otel_x.as_str(),
                otel_endpoint.as_str(),
                "HTTP_PROXY",
                "https_proxy",
                "ALL_PROXY"
            ]
        );
    }

    #[test]
    fn scrub_marks_inherited_names_removed_on_the_command() {
        // No environment mutation: whatever the process holds, the plain-text opt-out is
        // always marked removed, and no forwarded name is ever marked.
        let cmd = host_command("true");
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs.iter().any(|(k, v)| *k == "RESTACT_PG_ALLOW_PLAINTEXT" && v.is_none()));
        assert!(envs.iter().all(|(k, _)| !FORWARD.iter().any(|f| *k == *f)));
    }

    /// Runs `f` on a thread and fails if it has not returned within 10 s, so a `Drop` that never
    /// wakes its accept thread fails the test instead of hanging the suite.
    fn within_10s(f: impl FnOnce() + Send + 'static) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            f();
            let _ = tx.send(());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(()) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!("did not return within 10 s"),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panic!("panicked"),
        }
    }

    /// A listener on a loopback port below every common ephemeral range (Linux 32768+, macOS 49152+). Once freed, no
    /// other test's `:0` bind or outgoing connect can be handed the port (restact#1093).
    fn non_ephemeral_listener() -> std::net::TcpListener {
        let seed = std::process::id()
            ^ std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock").subsec_nanos();
        (0..200)
            .map(|i| 20_000 + (seed % 10_000 + i) % 10_000)
            .find_map(|p| std::net::TcpListener::bind(("127.0.0.1", p as u16)).ok())
            .expect("a free port in 20000..30000")
    }

    /// Retries `bind` for up to 5 s: a freed port stays held while a child another test is starting has a copy of
    /// its socket (restactd#2326).
    fn bind_freed<T>(mut bind: impl FnMut() -> std::io::Result<T>) -> T {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match bind() {
                Ok(bound) => return bound,
                Err(e) if std::time::Instant::now() >= deadline => panic!("the freed port cannot be bound: {e}"),
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        }
    }

    /// The pair helper moves to a fresh port when the first candidate's port is taken on 127.0.0.1.
    #[test]
    fn a_taken_port_on_the_second_address_gets_a_fresh_pair() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").expect("hold 127.0.0.1");
        let taken = held.local_addr().expect("addr").port();
        let candidate = std::net::TcpListener::bind(("127.0.0.2", taken)).expect("bind 127.0.0.2 on the same port");
        let (a, b) = bind_same_port_pair(Some(candidate));
        let (pa, pb) = (a.local_addr().expect("a").port(), b.local_addr().expect("b").port());
        assert_ne!(pa, taken, "the taken port is not reused");
        assert_eq!(pa, pb, "one port on both addresses");
        assert_eq!(a.local_addr().expect("a").ip().to_string(), "127.0.0.2");
        assert_eq!(b.local_addr().expect("b").ip().to_string(), "127.0.0.1");
    }

    /// restact#1033, held once for every one-shot listener (restact#1054): after the handler has
    /// returned, the port stays bound until `Drop`, then is free. The port is non-ephemeral so the
    /// "then is free" half is exact.
    #[test]
    fn a_served_server_keeps_its_port_bound_until_drop() {
        use std::io::{Read, Write};
        let s = LoopbackServer::from_listener(non_ephemeral_listener(), |incoming| {
            if let Some(mut sock) = incoming.next() {
                let mut buf = [0u8; 256];
                let _ = sock.read(&mut buf);
                let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            }
        });
        let addr = s.addr;
        let mut c = std::net::TcpStream::connect(addr).expect("connect");
        c.write_all(b"GET / HTTP/1.1\r\n\r\n").expect("write");
        let mut buf = [0u8; 256];
        let _ = c.read(&mut buf);
        let start = std::time::Instant::now();
        while !s.handle.as_ref().expect("handle").is_finished() {
            assert!(start.elapsed() < std::time::Duration::from_secs(10), "the handler never returned");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let err = std::net::TcpListener::bind(addr).expect_err("the port must still be held");
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
        let socket = ListeningSocket::of(&s._keep_bound);
        drop(s);
        socket.assert_released();
    }

    /// restact#1093: a socket that is bound but does not listen can take a freed port. The rebind then fails with
    /// AddrInUse although the listener is gone, so the release check must still pass.
    #[test]
    fn a_port_held_by_a_socket_that_does_not_listen_counts_as_released() {
        use socket2::{Domain, Protocol, Socket, Type};
        let l = non_ephemeral_listener();
        let (socket, addr) = (ListeningSocket::of(&l), l.local_addr().expect("addr"));
        drop(l);
        socket.assert_released();
        let holder = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).expect("socket");
        bind_freed(|| holder.bind(&addr.into()));
        let err = std::net::TcpListener::bind(addr).expect_err("the holder keeps the port bound");
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
        assert!(socket.released(std::time::Duration::from_secs(5)), "no listener holds the port");
    }

    /// The release check fails while the listener itself is still open.
    #[test]
    fn a_port_with_a_live_listener_is_not_released() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let socket = ListeningSocket::of(&l);
        assert!(!socket.released(std::time::Duration::from_millis(300)), "the listener holds the port");
        drop(l);
    }

    /// restactd#2326: a child another test is starting holds a copy of the listening socket until its `exec`, so the
    /// port still accepts after `Drop`. The check waits for the copy to close.
    #[test]
    fn a_copy_of_the_socket_that_closes_soon_counts_as_released() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let (socket, copy) = (ListeningSocket::of(&l), l.try_clone().expect("copy the descriptor"));
        drop(l);
        let addr = copy.local_addr().expect("addr");
        std::net::TcpStream::connect(addr).expect("the port still accepts through the copy");
        let closer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(copy);
        });
        socket.assert_released();
        closer.join().expect("the copy closes");
    }

    /// restactd#2326: another test's listener on the freed port is not the dropped server's, and the check must not
    /// use up its one connection (restact#1033). Only the kernel's socket table can tell the two apart.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_unrelated_listener_on_the_freed_port_counts_as_released_and_is_not_dialled() {
        let l = non_ephemeral_listener();
        let (socket, addr) = (ListeningSocket::of(&l), l.local_addr().expect("addr"));
        drop(l);
        socket.assert_released();
        let other = bind_freed(|| std::net::TcpListener::bind(addr));
        assert!(socket.released(std::time::Duration::from_secs(5)), "the listener there is another one");
        other.set_nonblocking(true).expect("nonblocking");
        let err = other.accept().expect_err("the check dialled the unrelated listener");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    }

    /// `Drop` wakes a handler blocked in `accept`, and its wake-up connect is never handed to the
    /// handler as a connection.
    #[test]
    fn drop_wakes_a_waiting_handler_without_handing_it_the_wake_up() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let handed = Arc::new(AtomicUsize::new(0));
        let handed_w = handed.clone();
        let s = LoopbackServer::start("localhost:0", move |incoming| {
            while incoming.next().is_some() {
                handed_w.fetch_add(1, Ordering::SeqCst);
            }
        });
        within_10s(move || drop(s));
        assert_eq!(handed.load(Ordering::SeqCst), 0, "the wake-up connect reached the handler");
    }

    /// `stopped()` is false while the server runs and true once `Drop` has begun (egress checks it
    /// again after its read).
    #[test]
    fn the_handler_sees_stopped_once_drop_begins() {
        let (tx, rx) = std::sync::mpsc::channel();
        let s = LoopbackServer::start("localhost:0", move |incoming| {
            let _ = tx.send(incoming.stopped());
            while incoming.next().is_some() {}
            let _ = tx.send(incoming.stopped());
        });
        let first = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("first report");
        within_10s(move || drop(s));
        let last = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("last report");
        assert!(!first && last, "stopped() was {first} before Drop and {last} after");
    }

    /// The server binds the FIRST address its spec resolves to: the production resolver pins
    /// `localhost`'s first address, which is `::1` before `127.0.0.1` on some hosts.
    #[test]
    fn the_server_binds_the_first_resolved_address() {
        use std::net::ToSocketAddrs as _;
        let first = "localhost:0".to_socket_addrs().expect("resolve").next().expect("an address");
        let s = LoopbackServer::start("localhost:0", |_| {});
        assert_eq!(s.addr.ip(), first.ip());
        assert_eq!(s.port, s.addr.port());
        assert_ne!(s.port, 0);
    }
}
