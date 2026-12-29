//! Two boot refusals, black-box against the real `restactd` binary.
//!
//! restact#568: `RESTACT_ISOLATION=process` with neither `RESTACT_DATA_DIR` nor
//! `RESTACT_DATABASE_URL` is refused at boot (exit 1, one stderr line naming all three variables),
//! the way the host refuses other settings it cannot honour. It must not warn and run in-process.
//!
//! restact#555: a `RESTACT_BIND` host name that resolves to more than one address is refused at
//! boot (exit 1, a line naming `RESTACT_BIND` and asking for an IP literal). A name that resolves
//! to one address and every IP literal are unchanged.
//!
//! No case uses a fixed port. A case where the host must bind asks for port 0 and reads the port off
//! the boot line; a refusal case reserves an OS-assigned port, and the case that needs `[::1]` held
//! holds an ephemeral listener there. Run with `cargo test -p restactd --test boot_config -- boot_refusals_568_555::`.

use crate::drained;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A port free on IPv4 loopback, from the OS; the listener is dropped so the host can bind it.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").expect("reserve a port").local_addr().unwrap().port()
}

/// A port free on both loopback families, with the `[::1]` listener still held (None where IPv6 loopback is
/// unavailable), so `localhost:PORT` can bind either and a lost race cannot read as "no IPv6".
fn free_dual_port() -> (u16, Option<TcpListener>) {
    for _ in 0..50 {
        let Ok(l) = TcpListener::bind("[::1]:0") else { return (free_port(), None) };
        let port = l.local_addr().unwrap().port();
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return (port, Some(l));
        }
    }
    panic!("no port free on both 127.0.0.1 and [::1]");
}

/// The port the host announced on its boot line, once `settle` has seen it serving.
fn boot_port(p: &Proc) -> u16 {
    let out = text(&p.stdout);
    let line = out
        .lines()
        .find(|l| l.starts_with("REST:ACT host on http://"))
        .unwrap_or_else(|| panic!("no boot line:\n{out}"));
    line.rsplit(':')
        .next()
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or_else(|| panic!("no port in boot line: {line}"))
}

type Log = Arc<Mutex<Vec<u8>>>;

fn text(l: &Log) -> String {
    String::from_utf8_lossy(&l.lock().unwrap()).into_owned()
}

struct Proc {
    child: KillOnDrop,
    stdout: Log,
    stderr: Log,
    stdout_reader: Option<std::thread::JoinHandle<()>>,
    stderr_reader: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn(env: &[(&str, &str)]) -> Proc {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for v in [
        "RESTACT_DATA_DIR",
        "RESTACT_DATABASE_URL",
        "RESTACT_ISOLATION",
        "RESTACT_BIND",
        "RESTACT_ALLOWED_HOSTS",
        "RESTACT_JWT_SECRET",
    ] {
        c.env_remove(v);
    }
    for (k, v) in env {
        c.env(k, v);
    }
    let mut child =
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn_owned().expect("spawn restactd");
    let (stdout, stdout_reader) = drained::spawn_reader(child.stdout.take().unwrap());
    let (stderr, stderr_reader) = drained::spawn_reader(child.stderr.take().unwrap());
    Proc { child, stdout, stderr, stdout_reader, stderr_reader }
}

enum Result_ {
    Exited(Option<i32>),
    Serving,
}

/// Wait until the host exits or prints its boot line (then it is serving).
fn settle(p: &mut Proc) -> Result_ {
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(st) = p.child.try_wait().unwrap() {
            drained::finish(&mut p.stdout_reader, &p.stdout, "stdout");
            drained::finish(&mut p.stderr_reader, &p.stderr, "stderr");
            return Result_::Exited(st.code());
        }
        if text(&p.stdout).contains("REST:ACT host on http://") {
            return Result_::Serving;
        }
        assert!(Instant::now() < end, "restactd neither exited nor served in 60s\nstderr: {}", text(&p.stderr));
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn listening(addr: SocketAddr) -> bool {
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

// ---- #568 ---------------------------------------------------------------------------------------

fn isolation_process_without_a_durable_store_is_refused_at_boot() {
    let port = free_port();
    let bind = format!("127.0.0.1:{port}");
    let mut p = spawn(&[("RESTACT_ISOLATION", "process"), ("RESTACT_BIND", &bind)]);
    let outcome = settle(&mut p);
    let err = text(&p.stderr);
    match outcome {
        Result_::Serving => panic!(
            "#568: RESTACT_ISOLATION=process with no RESTACT_DATA_DIR or RESTACT_DATABASE_URL booted and served \
             (in-process fallback) instead of exiting 1\nstderr: {err}"
        ),
        Result_::Exited(code) => assert_eq!(code, Some(1), "exit code; stderr: {err}"),
    }
    let line = err
        .lines()
        .find(|l| {
            l.contains("RESTACT_ISOLATION") && l.contains("RESTACT_DATA_DIR") && l.contains("RESTACT_DATABASE_URL")
        })
        .unwrap_or_else(|| {
            panic!("no stderr line names RESTACT_ISOLATION, RESTACT_DATA_DIR and RESTACT_DATABASE_URL:\n{err}")
        });
    assert!(!line.to_lowercase().contains("using in-process"), "the refusal must not describe a fallback: {line}");
    assert!(!text(&p.stdout).contains("REST:ACT host on"), "nothing may be announced: {}", text(&p.stdout));
    assert!(!listening(format!("127.0.0.1:{port}").parse().unwrap()), "nothing may listen on the port");
}

/// Green pin: the same setting with a data directory still boots.
fn isolation_process_with_a_data_dir_still_boots() {
    let d = private_tempdir::private_tempdir();
    let mut p = spawn(&[
        ("RESTACT_ISOLATION", "process"),
        ("RESTACT_BIND", "127.0.0.1:0"),
        ("RESTACT_DATA_DIR", d.path().to_str().unwrap()),
    ]);
    match settle(&mut p) {
        Result_::Serving => {}
        Result_::Exited(c) => {
            panic!("a process-isolation host with a data dir must boot; exit {c:?}\n{}", text(&p.stderr))
        }
    }
    let port = boot_port(&p);
    assert!(listening(format!("127.0.0.1:{port}").parse().unwrap()));
}

/// An unknown `RESTACT_ISOLATION` value is refused at boot (exit 1, one line naming the variable
/// and the accepted value) instead of silently running in-process.
fn unknown_isolation_value_is_refused_at_boot() {
    let d = private_tempdir::private_tempdir();
    let port = free_port();
    let bind = format!("127.0.0.1:{port}");
    for bogus in ["Process", "processs", "inproc"] {
        let mut p = spawn(&[
            ("RESTACT_ISOLATION", bogus),
            ("RESTACT_BIND", &bind),
            ("RESTACT_DATA_DIR", d.path().to_str().unwrap()),
        ]);
        let outcome = settle(&mut p);
        let err = text(&p.stderr);
        match outcome {
            Result_::Serving => {
                panic!("RESTACT_ISOLATION={bogus} booted and served in-process instead of exiting 1\nstderr: {err}")
            }
            Result_::Exited(code) => assert_eq!(code, Some(1), "exit code for {bogus}; stderr: {err}"),
        }
        let line =
            err.lines().find(|l| l.contains("RESTACT_ISOLATION") && l.contains("process")).unwrap_or_else(|| {
                panic!("no stderr line names RESTACT_ISOLATION and the accepted value `process`:\n{err}")
            });
        assert!(line.contains(bogus), "the line should echo the refused value: {line}");
        assert!(!text(&p.stdout).contains("REST:ACT host on"));
    }
}

/// An empty `RESTACT_ISOLATION` is a set-but-blank value, refused like the other settings; only
/// an unset variable runs in-process.
fn empty_isolation_value_is_refused_at_boot() {
    let d = private_tempdir::private_tempdir();
    let port = free_port();
    let bind = format!("127.0.0.1:{port}");
    let mut p =
        spawn(&[("RESTACT_ISOLATION", ""), ("RESTACT_BIND", &bind), ("RESTACT_DATA_DIR", d.path().to_str().unwrap())]);
    let outcome = settle(&mut p);
    let err = text(&p.stderr);
    match outcome {
        Result_::Serving => panic!("an empty RESTACT_ISOLATION booted instead of exiting 1\nstderr: {err}"),
        Result_::Exited(code) => assert_eq!(code, Some(1), "exit code; stderr: {err}"),
    }
    assert!(
        err.lines().any(|l| l.contains("RESTACT_ISOLATION") && l.contains("empty")),
        "no stderr line says RESTACT_ISOLATION is set but empty:\n{err}"
    );
}

// ---- #555 ---------------------------------------------------------------------------------------

fn localhost_addrs(port: u16) -> Vec<SocketAddr> {
    format!("localhost:{port}").to_socket_addrs().map(|i| i.collect()).unwrap_or_default()
}

fn assert_refusal_line(err: &str) {
    let line = err
        .lines()
        .find(|l| l.contains("RESTACT_BIND"))
        .unwrap_or_else(|| panic!("no stderr line names RESTACT_BIND:\n{err}"));
    assert!(
        line.contains("IP") || line.to_lowercase().contains("ip literal") || line.to_lowercase().contains("ip address"),
        "the line must ask for an IP literal: {line}"
    );
    assert!(line.contains("127.0.0.1") || line.contains("[::1]"), "the line should give an example literal: {line}");
}

fn bind_name_resolving_to_several_addresses_is_refused() {
    let (port, _) = free_dual_port();
    let n = localhost_addrs(port).len();
    if n < 2 {
        eprintln!("SKIP: localhost resolves to {n} address(es) here; the multi-address refusal cannot be exercised");
        return;
    }
    let bind = format!("localhost:{port}");
    let mut p = spawn(&[("RESTACT_BIND", &bind)]);
    match settle(&mut p) {
        Result_::Serving => panic!(
            "#555: RESTACT_BIND={bind} (resolves to {n} addresses) booted instead of exiting 1\n{}",
            text(&p.stdout)
        ),
        Result_::Exited(code) => assert_eq!(code, Some(1), "exit code; stderr: {}", text(&p.stderr)),
    }
    assert_refusal_line(&text(&p.stderr));
    assert!(!text(&p.stdout).contains("REST:ACT host on"));
    assert!(!listening(format!("127.0.0.1:{port}").parse().unwrap()));
}

/// The reported failure: another process holds `[::1]:PORT`, and `localhost:PORT` used to bind
/// `127.0.0.1:PORT` and start. It must stop startup.
fn bind_name_never_skips_an_address_another_process_holds() {
    let (port, held) = free_dual_port();
    if localhost_addrs(port).len() < 2 {
        eprintln!("SKIP: localhost does not resolve to two addresses here");
        return;
    }
    let Some(_held) = held else {
        eprintln!("SKIP: IPv6 loopback is not available here");
        return;
    };
    let bind = format!("localhost:{port}");
    let mut p = spawn(&[("RESTACT_BIND", &bind)]);
    match settle(&mut p) {
        Result_::Serving => panic!(
            "#555: with [::1]:{port} held by another process, RESTACT_BIND={bind} started anyway: {}",
            text(&p.stdout)
        ),
        Result_::Exited(code) => assert_eq!(code, Some(1), "stderr: {}", text(&p.stderr)),
    }
}

/// Green pin: an IPv4 literal boots.
fn bind_ipv4_literal_boots() {
    let mut p = spawn(&[("RESTACT_BIND", "127.0.0.1:0")]);
    match settle(&mut p) {
        Result_::Serving => {}
        Result_::Exited(c) => panic!("exit {c:?}\n{}", text(&p.stderr)),
    }
    let port = boot_port(&p);
    assert!(listening(format!("127.0.0.1:{port}").parse().unwrap()), "the announced port accepts connections");
    assert!(text(&p.stdout).contains(&format!("http://127.0.0.1:{port}")), "{}", text(&p.stdout));
}

/// Green pin: an IPv6 loopback literal boots where IPv6 loopback exists.
fn bind_ipv6_literal_boots_when_available() {
    if TcpListener::bind("[::1]:0").is_err() {
        eprintln!("SKIP: IPv6 loopback is not available here");
        return;
    }
    let mut p = spawn(&[("RESTACT_BIND", "[::1]:0")]);
    match settle(&mut p) {
        Result_::Serving => {}
        Result_::Exited(c) => panic!("exit {c:?}\n{}", text(&p.stderr)),
    }
    let port = boot_port(&p);
    assert!(listening(format!("[::1]:{port}").parse().unwrap()), "the announced port accepts connections");
    assert!(text(&p.stdout).contains(&format!("http://[::1]:{port}")), "{}", text(&p.stdout));
}

#[test]
fn boot_refusals_568_555_batch_01() {
    batch!(
        isolation_process_without_a_durable_store_is_refused_at_boot,
        isolation_process_with_a_data_dir_still_boots,
        unknown_isolation_value_is_refused_at_boot,
        empty_isolation_value_is_refused_at_boot,
    );
}

#[test]
fn boot_refusals_568_555_batch_02() {
    batch!(
        bind_name_resolving_to_several_addresses_is_refused,
        bind_name_never_skips_an_address_another_process_holds,
        bind_ipv4_literal_boots,
        bind_ipv6_literal_boots_when_available,
    );
}
