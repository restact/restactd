//! F-PORT harness: spawn the real `restact-host` binary with a LITERAL
//! `RESTACT_BIND` string (e.g. `"127.0.0.1:0"`) and read the port the OS
//! actually chose off the post-bind boot line on stdout — never a port this
//! harness guessed itself.
//!
//! `support/c7a_host.rs`'s `free_port()`/`start_in` pattern (bind `:0`,
//! read the port back, drop the listener, then hand THAT port to the child
//! as an explicit `RESTACT_BIND=127.0.0.1:{port}`) exists only because,
//! today, nothing on the child's stdout/stderr carries the RESOLVED address
//! for an as-yet-unchosen port — see that file's header comment, "The ONLY
//! thing that would need a host change...". This helper is the other side
//! of that gap: it hands the child a literal `:0` and trusts the boot line
//! to report the real bound port, which is exactly the behavior F-PORT
//! pins as currently broken (`lib.rs`'s `println!("REST/ACT host (spike)
//! on http://{addr}")` prints the CONFIGURED string today, not
//! `listener.local_addr()`).
#![allow(dead_code)]

use std::io::Read;
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Reserve-and-drop an ephemeral port, the same TOCTOU-accepting reservation
/// `support/c7a_host.rs::free_port` uses — needed here only for the
/// fixed-port control pin (F-PORT's third bullet), never for the `:0` pins
/// themselves.
pub fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port to reserve one");
    l.local_addr().expect("local_addr").port()
}

fn spawn_reader(mut stream: impl Read + Send + 'static) -> (Arc<Mutex<Vec<u8>>>, std::thread::JoinHandle<()>) {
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
    child: Child,
    /// The literal `RESTACT_BIND` value this host was started with —
    /// carried for assertion messages, not parsed.
    pub bind_literal: String,
    /// The exact `"REST/ACT host (spike) on http://..."` line, once seen.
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
    /// Spawn `restact-host` with `RESTACT_BIND=<bind_literal>` (passed
    /// through byte-for-byte — `"127.0.0.1:0"` for the `:0` pins,
    /// `"127.0.0.1:<n>"` for the fixed-port control) and block (bounded)
    /// until the boot line appears on stdout.
    pub fn start(bind_literal: &str, extra_env: &[(&str, &str)]) -> Self {
        let data = tempfile::tempdir().expect("tempdir");
        let bin = env!("CARGO_BIN_EXE_restact-host");
        let mut cmd = Command::new(bin);
        cmd.env("RESTACT_BIND", bind_literal)
            .env("RESTACT_DATA_DIR", data.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn restact-host");
        let (stdout, stdout_reader) = spawn_reader(child.stdout.take().expect("piped stdout"));
        let (stderr, stderr_reader) = spawn_reader(child.stderr.take().expect("piped stderr"));

        let deadline = Instant::now() + Duration::from_secs(30);
        let boot_line = loop {
            let text = String::from_utf8_lossy(&stdout.lock().expect("stdout mutex")).into_owned();
            if let Some(line) = text.lines().find(|l| l.starts_with("REST/ACT host (spike) on http://")) {
                break line.to_string();
            }
            if let Ok(Some(st)) = child.try_wait() {
                let out = String::from_utf8_lossy(&stdout.lock().expect("stdout mutex")).into_owned();
                let err = String::from_utf8_lossy(&stderr.lock().expect("stderr mutex")).into_owned();
                panic!(
                    "restact-host exited ({st}) before printing its boot line \
                     (RESTACT_BIND={bind_literal}); stdout:\n{out}\nstderr:\n{err}"
                );
            }
            if Instant::now() > deadline {
                let out = String::from_utf8_lossy(&stdout.lock().expect("stdout mutex")).into_owned();
                let err = String::from_utf8_lossy(&stderr.lock().expect("stderr mutex")).into_owned();
                panic!(
                    "restact-host never printed its boot line within 30s \
                     (RESTACT_BIND={bind_literal}); stdout:\n{out}\nstderr:\n{err}"
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let port = boot_line
            .rsplit(':')
            .next()
            .and_then(|tail| tail.parse::<u16>().ok());
        Self {
            child,
            bind_literal: bind_literal.to_string(),
            boot_line,
            port,
            stdout,
            stderr,
            stdout_reader: Some(stdout_reader),
            stderr_reader: Some(stderr_reader),
        }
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
