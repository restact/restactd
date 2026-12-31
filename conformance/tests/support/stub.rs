//! A tiny in-process HTTP stub standing in for "any REST:ACT server", plus a helper that runs the
//! real `restact-conformance` binary against it and parses its report.
//!
//! The runner's verdict lines look like `  PASS CORE/DISC-03  §Discovery` (ANSI colours stripped here).
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub struct Req {
    pub method: String,
    /// Path plus query, as sent.
    pub target: String,
    pub body: Vec<u8>,
    /// Request headers, names lower-cased.
    pub headers: HashMap<String, String>,
}

impl Req {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }
    /// A percent-decoded query parameter (`+` is a space, as a form decoder reads it).
    pub fn query(&self, key: &str) -> Option<String> {
        let q = self.target.split_once('?')?.1;
        q.split('&').find_map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (k == key).then(|| percent_decode(v))
        })
    }
}

pub struct Reply {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
    pub location: Option<String>,
    /// Further response headers, written as given.
    pub headers: Vec<(String, String)>,
}

impl Reply {
    pub fn json(status: u16, body: serde_json::Value) -> Self {
        Reply { status, content_type: "application/json", body: body.to_string(), location: None, headers: Vec::new() }
    }
    pub fn located(status: u16, location: &str, body: serde_json::Value) -> Self {
        Reply { location: Some(location.to_string()), ..Reply::json(status, body) }
    }
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }
    pub fn empty(status: u16) -> Self {
        Reply { status, content_type: "application/json", body: String::new(), location: None, headers: Vec::new() }
    }
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub struct Stub {
    pub base: String,
    stop: Arc<AtomicBool>,
    addr: std::net::SocketAddr,
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
    }
}

/// Decode a chunked body, reading past the ending chunk and its trailer.
fn read_chunked(reader: &mut impl BufRead) -> Vec<u8> {
    let mut body = Vec::new();
    loop {
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
        let size = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
        if size == 0 {
            break;
        }
        let mut chunk = vec![0u8; size + 2];
        if reader.read_exact(&mut chunk).is_err() {
            return body;
        }
        body.extend_from_slice(&chunk[..size]);
    }
    let mut trailer = String::new();
    while reader.read_line(&mut trailer).unwrap_or(0) > 0 && !trailer.trim_end().is_empty() {
        trailer.clear();
    }
    body
}

fn handle(mut stream: TcpStream, handler: &(dyn Fn(&Req) -> Reply + Send + Sync)) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let mut headers: HashMap<String, String> = HashMap::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    // Closing with a part of the request unread resets the connection, which can discard the answer.
    let body = if headers.get("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        read_chunked(&mut reader)
    } else {
        let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
        let mut body = vec![0u8; len];
        let _ = reader.read_exact(&mut body);
        body
    };
    let reply = handler(&Req { method, target, body, headers });
    let location = reply.location.as_ref().map(|l| format!("location: {l}\r\n")).unwrap_or_default();
    let extra: String = reply.headers.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
    let answer = format!(
        "HTTP/1.1 {} X\r\ncontent-type: {}\r\n{location}{extra}content-length: {}\r\nconnection: close\r\n\r\n{}",
        reply.status,
        reply.content_type,
        reply.body.len(),
        reply.body
    );
    let _ = stream.write_all(answer.as_bytes());
}

pub fn serve(handler: impl Fn(&Req) -> Reply + Send + Sync + 'static) -> Stub {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub");
    let addr = listener.local_addr().expect("addr");
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let handler: Arc<dyn Fn(&Req) -> Reply + Send + Sync> = Arc::new(handler);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            if stop2.load(Ordering::SeqCst) {
                break;
            }
            if let Ok(s) = conn {
                let h = handler.clone();
                std::thread::spawn(move || handle(s, h.as_ref()));
            }
        }
    });
    Stub { base: format!("http://{addr}"), stop, addr }
}

pub struct Report {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    /// `id -> (tag, rest of line)`, tag one of PASS/FAIL/SKIP/WARN.
    pub verdicts: HashMap<String, (String, String)>,
}

impl Report {
    pub fn tag(&self, id: &str) -> &str {
        self.verdicts.get(id).map(|(t, _)| t.as_str()).unwrap_or("MISSING")
    }
    pub fn detail(&self, id: &str) -> &str {
        self.verdicts.get(id).map(|(_, d)| d.as_str()).unwrap_or("")
    }
    pub fn dump(&self) -> String {
        format!("exit={:?}\nstdout:\n{}\nstderr:\n{}", self.code, self.stdout, self.stderr)
    }
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for n in chars.by_ref() {
                if n == 'm' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Run the conformance binary against `base`. `env` is added to a clean baseline (every
/// `RESTACT_*` knob the runner reads is removed first).
pub fn run_conformance(base: &str, env: &[(&str, &str)]) -> Report {
    run_conformance_args(base, env, &[])
}

/// `run_conformance` with command-line arguments (e.g. `--profile core`).
pub fn run_conformance_args(base: &str, env: &[(&str, &str)], args: &[&str]) -> Report {
    report_from(run_conformance_raw(base, env, args))
}

/// `run_conformance_args` without parsing: stdout exactly as the runner wrote it to a pipe.
pub fn run_conformance_raw(base: &str, env: &[(&str, &str)], args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restact-conformance"));
    for k in [
        "RESTACT_CONFORMANCE_TOKEN",
        "RESTACT_CONFORMANCE_NO_SETUP",
        "RESTACT_CONFORMANCE_REQUIRE_FEATURES",
        "RESTACT_CONFORMANCE_ONLY",
        "RESTACT_CONFORMANCE_TIMING",
        "RESTACT_CONFORMANCE_NORMALIZED_PATHS",
        "RESTACT_FIX_DEMO",
        "RESTACT_FIX_WC",
        "RESTACT_FIX_NET",
        "RESTACT_FIX_COUNTER",
        "RESTACT_TOKEN_ALICE",
        "RESTACT_TOKEN_BOB",
        "RESTACT_TOKEN_GROUPS",
        "RESTACT_TOKEN_CLIENT",
        "RESTACT_TOKEN_OPERATOR",
        "RESTACT_CONFORMANCE_LLM_PORT",
        "NO_COLOR",
    ] {
        cmd.env_remove(k);
    }
    cmd.args(args);
    cmd.env("RESTACT_BASE_URL", base);
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("run restact-conformance")
}

pub fn report_from(out: std::process::Output) -> Report {
    let stdout = strip_ansi(&String::from_utf8_lossy(&out.stdout));
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let mut verdicts = HashMap::new();
    for line in stdout.lines() {
        let mut it = line.split_whitespace();
        if let (Some(tag @ ("PASS" | "FAIL" | "SKIP" | "WARN")), Some(id)) = (it.next(), it.next()) {
            let rest = line.split_once(id).map(|(_, r)| r.trim().to_string()).unwrap_or_default();
            verdicts.insert(id.to_string(), (tag.to_string(), rest));
        }
    }
    Report { code: out.status.code(), stdout, stderr, verdicts }
}

/// A scratch file standing in for a wasm fixture the stub never inspects.
pub fn dummy_fixture(dir: &std::path::Path, name: &str) -> String {
    let p = dir.join(name);
    std::fs::write(&p, b"\0asm\x0d\0\x01\0").expect("write fixture");
    p.to_string_lossy().into_owned()
}
