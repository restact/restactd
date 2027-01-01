//! F-PORT harness: spawn the real `restactd` binary with a LITERAL
//! `RESTACT_BIND` string (e.g. `"127.0.0.1:0"`) and read the port the OS
//! actually chose off the post-bind boot line on stdout — never a port this
//! harness guessed itself.
//!
//! `support/c7a_host.rs`'s OLD `free_port()`/`start_in` pattern (bind `:0`,
//! read the port back, drop the listener, then hand THAT port to the child
//! as an explicit `RESTACT_BIND=127.0.0.1:{port}`) existed only because
//! nothing on the child's stdout/stderr carried the RESOLVED address for an
//! as-yet-unchosen port BEFORE ADR-0100 hardening ruling B landed — see that
//! file's header comment. This helper is the other side of that gap: it
//! hands the child a literal `:0` and trusts the boot line to report the
//! real bound port — possible since ruling B (`lib.rs`'s
//! `println!("REST:ACT host on http://{bound_addr}")` prints
//! `listener.local_addr()`, the address the OS actually bound, not the
//! configured string).
//!
//! I-4 migration status (hardening fix round 1, 2026-09-28) of the 10
//! reserve-and-drop harnesses named in that review: migrated to
//! `RESTACT_BIND=127.0.0.1:0` + [`wait_for_bound_port`] —
//! `adr0100_span_stderr_unchanged.rs`, `adr0100_b6_c1_registrations_events.rs`,
//! `adr0100_b6_c5_wasm_guest.rs` (both `HostProc` and `PipedHostProc`),
//! `adr0100_b6_c7b_final_sites.rs`, `adr0100_guestlog_accesslog.rs`,
//! `adr0100_b6_c34_mgmt_invoke_egress_llm.rs`'s `HostProc`,
//! `adr0100_b6_c6_lib_boot.rs`'s `HostProc`/`start_without_data_dir`/
//! `PipedHostProc`, `adr0100_b6_c2_store_pg.rs`, `adr0100_telemetry_boot.rs`'s
//! `HostProc`. Migrated to a literal `:0` with NO boot-line wait (the child
//! is expected to exit before ever binding, so there is no line to read) —
//! `adr0100_b6_c34_mgmt_invoke_egress_llm.rs`'s `run_to_exit`,
//! `adr0100_b6_c6_lib_boot.rs`'s `run_to_exit`,
//! `adr0100_telemetry_boot.rs`'s `spawn_expect_fast_exit`.
//!
//! F-PORT, 2026-09-29 (ADR-0100 C.10): `support/c7a_host.rs`'s
//! `HostProc::start_in` and `spawn_expect_exit` — then the last two
//! reserve-and-drop callers in that file — are migrated too, `start_in` via
//! THIS file's [`wait_for_bound_port`] (nesting this module via
//! `#[path = "bound_port.rs"] mod bound_port;`), `spawn_expect_exit` via a
//! bare literal `:0` with no boot-line wait (it expects the child to exit
//! before ever binding, the same shape as the "NO boot-line wait" group
//! above).
//!
//! **Review round 1 correction (N-1, 2026-09-29): the C.10
//! commit's own "no reserve-and-drop harness remains" claim was false.**
//! Migrated in this round, the same way (`RESTACT_BIND=127.0.0.1:0` + THIS
//! file's [`wait_for_bound_port`], nesting this module):
//! `adr0100_b6_c7a_secrets_bootstrap.rs`'s `HostProc::start`,
//! `adr0100_b6_sec_log_hygiene.rs`'s `HostProc::start_at`,
//! `adr0100_logbridge_credential_leak.rs`'s `HostProc::start`. Left alone,
//! each file's own pre-bind `run_to_exit` (the child is expected to exit
//! before ever binding, so a reserved-then-dropped port is harmless — the
//! same "NO boot-line wait" shape as the group above, at
//! `adr0100_b6_c7a_secrets_bootstrap.rs:434` and
//! `adr0100_b6_sec_log_hygiene.rs:428`).
//!
//! `no_builtin_site.rs`'s `HostProc::start`,
//! `worker_confinement_1512.rs`, `parent_dumpable_1517.rs` and
//! `worker_phase_timing_1798.rs` bind `127.0.0.1:0` too and read the port
//! off the boot line through THIS file (restact#465). `free_port()` stays for
//! a `RESTACT_WORKER` child's `RESTACT_BIND`, which a worker never binds; a
//! port that must refuse connections is `closed_port()`.
#![allow(dead_code)]

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use std::io::Read;
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A port that was free a moment ago. Another process can take it before the host binds it, so a caller that needs
/// the bind to succeed tries again with another one.
pub fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port to reserve one");
    l.local_addr().expect("local_addr").port()
}

/// A port that refuses connections and STAYS reserved while the guard lives
/// (restact#605). `free_port()` releases its port, so a parallel test's local
/// server can take it before the dial and answer where the test expects a
/// refusal. The guard owns one socket that is bound but never `listen()`ed:
/// Linux refuses the connect and no other bind on that port succeeds. The
/// socket is a dual-stack `[::]:0` one, so the port is held on 127.0.0.1, ::1
/// and every other local address; where AF_INET6 is unavailable it is a
/// `127.0.0.1:0` socket and holds IPv4 loopback only. Keep the guard in a
/// named binding across the host run; it formats as the port number.
pub struct ClosedPort {
    port: u16,
    _socket: socket2::Socket,
}

impl std::fmt::Display for ClosedPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.port.fmt(f)
    }
}

pub fn closed_port() -> ClosedPort {
    use socket2::{Domain, Protocol, Socket, Type};
    let dual = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP)).ok().and_then(|s| {
        s.set_only_v6(false).ok()?;
        let any: std::net::SocketAddr = "[::]:0".parse().ok()?;
        s.bind(&any.into()).ok()?;
        Some(s)
    });
    let socket = dual.unwrap_or_else(|| {
        let s = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).expect("socket");
        let addr: std::net::SocketAddr = "127.0.0.1:0".parse().expect("loopback addr");
        s.bind(&addr.into()).expect("bind ephemeral port to hold it closed");
        s
    });
    let port = socket.local_addr().expect("local_addr").as_socket().expect("inet addr").port();
    ClosedPort { port, _socket: socket }
}

/// Poll a live-growing stdout buffer (from a child spawned with
/// `RESTACT_BIND=127.0.0.1:0` and piped stdout) for the
/// `"REST:ACT host on http://..."` boot line, and return the REAL
/// port the OS bound — never a port a harness reserved-and-dropped itself
/// (hardening fix round 1, I-4, 2026-09-28). This is the ONE shared home
/// for that parsing: every `adr0100_*` harness in this suite that boots a
/// real host and then dials it (a `HostProc`/`PipedHostProc`-shaped struct)
/// calls this instead of copying the loop. Panics, with both captured
/// streams, if the child exits before printing the line or if `timeout`
/// elapses first — a harness bug, not the behavior under test. A caller
/// whose child is expected to exit *before* ever binding (a pre-bind fatal
/// refusal) must not call this at all; `RESTACT_BIND=127.0.0.1:0` is still
/// the right literal for it (a syntactically valid address that is never
/// actually bound), just with no boot-line wait — see
/// `adr0100_b6_c34_mgmt_invoke_egress_llm.rs`'s `run_to_exit` and its
/// siblings for that shape.
pub fn wait_for_bound_port(
    child: &mut Child,
    stdout_log: &Arc<Mutex<Vec<u8>>>,
    stderr_log: &Arc<Mutex<Vec<u8>>>,
    timeout: Duration,
) -> u16 {
    let deadline = Instant::now() + timeout;
    loop {
        let text = String::from_utf8_lossy(&stdout_log.lock().expect("stdout mutex")).into_owned();
        if let Some(line) = text.lines().find(|l| l.starts_with("REST:ACT host on http://")) {
            if let Some(port) = line.rsplit(':').next().and_then(|tail| tail.parse::<u16>().ok()) {
                return port;
            }
            let _ = child.kill();
            let _ = child.wait();
            panic!("boot line carried no parseable port: {line:?}");
        }
        if let Ok(Some(st)) = child.try_wait() {
            let err = String::from_utf8_lossy(&stderr_log.lock().expect("stderr mutex")).into_owned();
            panic!("restactd exited ({st}) before printing its boot line; stdout:\n{text}\nstderr:\n{err}");
        }
        if Instant::now() > deadline {
            // Kill and reap this child (by its own pid, never by name) before reading what it wrote.
            let _ = child.kill();
            let _ = child.wait();
            let err = String::from_utf8_lossy(&stderr_log.lock().expect("stderr mutex")).into_owned();
            panic!(
                "restactd never printed its boot line within {timeout:?}; stdout so far:\n{text}\nstderr so far:\n{err}"
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// [`wait_for_bound_port`] for a child whose stderr goes straight to a log file (a test reads that file back,
/// so a drain thread must not sit between the child and the file): the file's text joins the panic.
pub fn wait_for_bound_port_logged(
    child: &mut Child,
    stdout_log: &Arc<Mutex<Vec<u8>>>,
    stderr_path: &std::path::Path,
    timeout: Duration,
) -> u16 {
    let none = Arc::new(Mutex::new(Vec::new()));
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| wait_for_bound_port(child, stdout_log, &none, timeout)))
        .unwrap_or_else(|cause| {
            let _ = child.kill();
            let _ = child.wait();
            let why = cause
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| cause.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            panic!("{why}\nstderr log:\n{}", std::fs::read_to_string(stderr_path).unwrap_or_default())
        })
}

/// Drain a child's piped stream into a shared buffer so the child never blocks on a full pipe.
pub fn spawn_reader(mut stream: impl Read + Send + 'static) -> (Arc<Mutex<Vec<u8>>>, std::thread::JoinHandle<()>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    let h = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log2.lock().expect("log mutex").extend_from_slice(&buf[..n]),
            }
        }
    });
    (log, h)
}

pub struct BoundHost {
    child: KillOnDrop,
    /// Held so the directory lives as long as the host; `Drop` reaps the child before any field is dropped.
    data: tempfile::TempDir,
    /// The literal `RESTACT_BIND` value this host was started with —
    /// carried for assertion messages, not parsed.
    pub bind_literal: String,
    /// The exact `"REST:ACT host on http://..."` line, once seen.
    pub boot_line: String,
    /// The REAL port parsed out of `boot_line`'s own text — `None` if the
    /// line never carried a `:<digits>` suffix at all (a harness failure,
    /// not the behavior under test).
    pub port: Option<u16>,
    stdout: Arc<Mutex<Vec<u8>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    stdout_reader: Option<std::thread::JoinHandle<()>>,
    stderr_reader: Option<std::thread::JoinHandle<()>>,
}

impl BoundHost {
    /// Spawn `restactd` with `RESTACT_BIND=<bind_literal>` (passed
    /// through byte-for-byte — `"127.0.0.1:0"` for the `:0` pins,
    /// `"127.0.0.1:<n>"` for the fixed-port control) and block (bounded)
    /// until the boot line appears on stdout.
    pub fn start(bind_literal: &str, extra_env: &[(&str, &str)]) -> Self {
        Self::try_start(bind_literal, extra_env).unwrap_or_else(|exit| panic!("{exit}"))
    }

    /// Like [`BoundHost::start`], but a host that exits before its boot line is an `Err` holding its status and output.
    pub fn try_start(bind_literal: &str, extra_env: &[(&str, &str)]) -> Result<Self, String> {
        let data = crate::private_tempdir::private_tempdir();
        // no-first-compile-lock: BoundHost only tests port binding (never loads a script runner)
        let bin = env!("CARGO_BIN_EXE_restactd");
        let mut cmd = Command::new(bin);
        cmd.env("RESTACT_BIND", bind_literal)
            .env("RESTACT_DATA_DIR", data.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn_owned().expect("spawn restactd");
        let (stdout, stdout_reader) = spawn_reader(child.stdout.take().expect("piped stdout"));
        let (stderr, stderr_reader) = spawn_reader(child.stderr.take().expect("piped stderr"));

        let deadline = Instant::now() + Duration::from_secs(30);
        let boot_line = loop {
            let text = String::from_utf8_lossy(&stdout.lock().expect("stdout mutex")).into_owned();
            if let Some(line) = text.lines().find(|l| l.starts_with("REST:ACT host on http://")) {
                break line.to_string();
            }
            if let Ok(Some(st)) = child.try_wait() {
                let _ = (stdout_reader.join(), stderr_reader.join());
                let out = String::from_utf8_lossy(&stdout.lock().expect("stdout mutex")).into_owned();
                let err = String::from_utf8_lossy(&stderr.lock().expect("stderr mutex")).into_owned();
                return Err(format!(
                    "restactd exited ({st}) before printing its boot line \
                     (RESTACT_BIND={bind_literal}); stdout:\n{out}\nstderr:\n{err}"
                ));
            }
            if Instant::now() > deadline {
                let out = String::from_utf8_lossy(&stdout.lock().expect("stdout mutex")).into_owned();
                let err = String::from_utf8_lossy(&stderr.lock().expect("stderr mutex")).into_owned();
                panic!(
                    "restactd never printed its boot line within 30s \
                     (RESTACT_BIND={bind_literal}); stdout:\n{out}\nstderr:\n{err}"
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let port = boot_line.rsplit(':').next().and_then(|tail| tail.parse::<u16>().ok());
        Ok(Self {
            child,
            data,
            bind_literal: bind_literal.to_string(),
            boot_line,
            port,
            stdout,
            stderr,
            stdout_reader: Some(stdout_reader),
            stderr_reader: Some(stderr_reader),
        })
    }

    /// The host's own data directory, unused when `extra_env` set `RESTACT_DATA_DIR`.
    pub fn data_dir(&self) -> &std::path::Path {
        self.data.path()
    }

    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout.lock().expect("stdout mutex")).into_owned()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr.lock().expect("stderr mutex")).into_owned()
    }
}

impl Drop for BoundHost {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(h) = self.stdout_reader.take() {
            let _ = h.join();
        }
        if let Some(h) = self.stderr_reader.take() {
            let _ = h.join();
        }
    }
}
