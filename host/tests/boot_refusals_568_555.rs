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
//! Ports 9300-9303 are fixed (the cases need a port the test can probe or hold); the cases take an
//! in-process lock, and the `fixed-port` nextest group (.config/nextest.toml) is what serializes them
//! across the per-test processes nextest runs. Run with `cargo test -p restactd --test boot_refusals_568_555`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/drained.rs"]
mod drained;
#[path = "common/private_tempdir.rs"]
mod private_tempdir;

use std::io::Read;
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static PORTS: Mutex<()> = Mutex::new(());

const P568: u16 = 9300;
const P555_REFUSE: u16 = 9301;
const P555_V4: u16 = 9302;
const P555_V6: u16 = 9303;

type Log = Arc<Mutex<Vec<u8>>>;

fn drain(mut s: impl Read + Send + 'static) -> Log {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let l2 = log.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match s.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => l2.lock().unwrap().extend_from_slice(&buf[..n]),
            }
        }
    });
    log
}

fn text(l: &Log) -> String {
    String::from_utf8_lossy(&l.lock().unwrap()).into_owned()
}

struct Proc {
    child: Child,
    stdout: Log,
    stderr: Log,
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
    let mut child = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("spawn restactd");
    let stdout = drain(child.stdout.take().unwrap());
    let stderr = drain(child.stderr.take().unwrap());
    Proc { child, stdout, stderr }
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
            drained::drained(&p.stdout, drained::DRAIN_WITHIN);
            drained::drained(&p.stderr, drained::DRAIN_WITHIN);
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

#[test]
fn isolation_process_without_a_durable_store_is_refused_at_boot() {
    let _g = PORTS.lock().unwrap_or_else(|e| e.into_inner());
    let bind = format!("127.0.0.1:{P568}");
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
        .find(|l| l.contains("RESTACT_ISOLATION") && l.contains("RESTACT_DATA_DIR") && l.contains("RESTACT_DATABASE_URL"))
        .unwrap_or_else(|| panic!("no stderr line names RESTACT_ISOLATION, RESTACT_DATA_DIR and RESTACT_DATABASE_URL:\n{err}"));
    assert!(
        !line.to_lowercase().contains("using in-process"),
        "the refusal must not describe a fallback: {line}"
    );
    assert!(!text(&p.stdout).contains("REST:ACT host on"), "nothing may be announced: {}", text(&p.stdout));
    assert!(!listening(format!("127.0.0.1:{P568}").parse().unwrap()), "nothing may listen on the port");
}

/// Green pin: the same setting with a data directory still boots.
#[test]
fn isolation_process_with_a_data_dir_still_boots() {
    let _g = PORTS.lock().unwrap_or_else(|e| e.into_inner());
    let d = private_tempdir::private_tempdir();
    let bind = format!("127.0.0.1:{P568}");
    let mut p = spawn(&[
        ("RESTACT_ISOLATION", "process"),
        ("RESTACT_BIND", &bind),
        ("RESTACT_DATA_DIR", d.path().to_str().unwrap()),
    ]);
    match settle(&mut p) {
        Result_::Serving => {}
        Result_::Exited(c) => panic!("a process-isolation host with a data dir must boot; exit {c:?}\n{}", text(&p.stderr)),
    }
    assert!(listening(format!("127.0.0.1:{P568}").parse().unwrap()));
}

/// An unknown `RESTACT_ISOLATION` value is refused at boot (exit 1, one line naming the variable
/// and the accepted value) instead of silently running in-process.
#[test]
fn unknown_isolation_value_is_refused_at_boot() {
    let _g = PORTS.lock().unwrap_or_else(|e| e.into_inner());
    let d = private_tempdir::private_tempdir();
    let bind = format!("127.0.0.1:{P568}");
    for bogus in ["Process", "processs", "inproc"] {
        let mut p = spawn(&[
            ("RESTACT_ISOLATION", bogus),
            ("RESTACT_BIND", &bind),
            ("RESTACT_DATA_DIR", d.path().to_str().unwrap()),
        ]);
        let outcome = settle(&mut p);
        let err = text(&p.stderr);
        match outcome {
            Result_::Serving => panic!("RESTACT_ISOLATION={bogus} booted and served in-process instead of exiting 1\nstderr: {err}"),
            Result_::Exited(code) => assert_eq!(code, Some(1), "exit code for {bogus}; stderr: {err}"),
        }
        let line = err
            .lines()
            .find(|l| l.contains("RESTACT_ISOLATION") && l.contains("process"))
            .unwrap_or_else(|| panic!("no stderr line names RESTACT_ISOLATION and the accepted value `process`:\n{err}"));
        assert!(line.contains(bogus), "the line should echo the refused value: {line}");
        assert!(!text(&p.stdout).contains("REST:ACT host on"));
    }
}

/// An empty `RESTACT_ISOLATION` is a set-but-blank value, refused like the other settings; only
/// an unset variable runs in-process.
#[test]
fn empty_isolation_value_is_refused_at_boot() {
    let _g = PORTS.lock().unwrap_or_else(|e| e.into_inner());
    let d = private_tempdir::private_tempdir();
    let bind = format!("127.0.0.1:{P568}");
    let mut p = spawn(&[
        ("RESTACT_ISOLATION", ""),
        ("RESTACT_BIND", &bind),
        ("RESTACT_DATA_DIR", d.path().to_str().unwrap()),
    ]);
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

#[test]
fn bind_name_resolving_to_several_addresses_is_refused() {
    let _g = PORTS.lock().unwrap_or_else(|e| e.into_inner());
    let n = localhost_addrs(P555_REFUSE).len();
    if n < 2 {
        eprintln!("SKIP: localhost resolves to {n} address(es) here; the multi-address refusal cannot be exercised");
        return;
    }
    let bind = format!("localhost:{P555_REFUSE}");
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
    assert!(!listening(format!("127.0.0.1:{P555_REFUSE}").parse().unwrap()));
}

/// The reported failure: another process holds `[::1]:PORT`, and `localhost:PORT` used to bind
/// `127.0.0.1:PORT` and start. It must stop startup.
#[test]
fn bind_name_never_skips_an_address_another_process_holds() {
    let _g = PORTS.lock().unwrap_or_else(|e| e.into_inner());
    if localhost_addrs(P555_REFUSE).len() < 2 {
        eprintln!("SKIP: localhost does not resolve to two addresses here");
        return;
    }
    let Ok(_held) = TcpListener::bind(format!("[::1]:{P555_REFUSE}")) else {
        eprintln!("SKIP: IPv6 loopback is not available here");
        return;
    };
    let bind = format!("localhost:{P555_REFUSE}");
    let mut p = spawn(&[("RESTACT_BIND", &bind)]);
    match settle(&mut p) {
        Result_::Serving => panic!(
            "#555: with [::1]:{P555_REFUSE} held by another process, RESTACT_BIND={bind} started anyway: {}",
            text(&p.stdout)
        ),
        Result_::Exited(code) => assert_eq!(code, Some(1), "stderr: {}", text(&p.stderr)),
    }
}

/// Green pin: an IPv4 literal boots.
#[test]
fn bind_ipv4_literal_boots() {
    let _g = PORTS.lock().unwrap_or_else(|e| e.into_inner());
    let bind = format!("127.0.0.1:{P555_V4}");
    let mut p = spawn(&[("RESTACT_BIND", &bind)]);
    match settle(&mut p) {
        Result_::Serving => {}
        Result_::Exited(c) => panic!("exit {c:?}\n{}", text(&p.stderr)),
    }
    assert!(text(&p.stdout).contains(&format!("http://127.0.0.1:{P555_V4}")), "{}", text(&p.stdout));
}

/// Green pin: an IPv6 loopback literal boots where IPv6 loopback exists.
#[test]
fn bind_ipv6_literal_boots_when_available() {
    let _g = PORTS.lock().unwrap_or_else(|e| e.into_inner());
    match TcpListener::bind(format!("[::1]:{P555_V6}")) {
        Ok(l) => drop(l),
        Err(_) => {
            eprintln!("SKIP: IPv6 loopback is not available here");
            return;
        }
    }
    let bind = format!("[::1]:{P555_V6}");
    let mut p = spawn(&[("RESTACT_BIND", &bind)]);
    match settle(&mut p) {
        Result_::Serving => {}
        Result_::Exited(c) => panic!("exit {c:?}\n{}", text(&p.stderr)),
    }
    assert!(text(&p.stdout).contains(&format!("http://[::1]:{P555_V6}")), "{}", text(&p.stdout));
}
