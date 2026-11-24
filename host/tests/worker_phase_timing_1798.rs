//! `RESTACT_WORKER_PHASE_TIMING` (restactd#1798): off, an isolating host writes no `restact-phase` line and
//! answers as it always did; on, the parent and the worker each write one parseable line per phase to stderr,
//! never to stdout, and the answer is the same bytes.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const VAR: &str = "RESTACT_WORKER_PHASE_TIMING";

struct Host {
    child: Child,
    port: u16,
    dir: tempfile::TempDir,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Host {
    fn log(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn get(port: u16, path: &str) -> Option<(u16, Vec<u8>)> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(30))).ok()?;
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n").as_bytes()).ok()?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).ok()?;
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status = head.split(' ').nth(1)?.parse().ok()?;
    Some((status, raw[split + 4..].to_vec()))
}

/// An isolating host over a fresh data directory, with the demo native verbs so a call needs no component.
fn start(timing: Option<&str>) -> Host {
    let port = free_port();
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RESTACT_BIND", format!("127.0.0.1:{port}"))
        .env("RESTACT_DATA_DIR", dir.path().join("data"))
        .env("RESTACT_COMPILE_CACHE_DIR", dir.path().join("cc"))
        .env("RESTACT_ISOLATION", "process")
        .env("RESTACT_WORKER_CONFINEMENT", "off")
        .env("RESTACT_DEMO_NATIVE", "1")
        .stdout(std::fs::File::create(dir.path().join("host.out")).unwrap())
        .stderr(std::fs::File::create(dir.path().join("host.err")).unwrap());
    if let Some(v) = timing {
        cmd.env(VAR, v);
    }
    let mut host = Host { child: cmd.spawn().expect("spawn restactd"), port, dir };
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(st) = host.child.try_wait().unwrap() {
            panic!("host exited early ({st}): {}", host.log("host.err"));
        }
        if get(port, "/healthz").is_some_and(|(s, _)| s == 200) {
            return host;
        }
        assert!(Instant::now() < end, "host never answered /healthz: {}", host.log("host.err"));
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// One isolated call, then the host's stderr and stdout.
fn call(host: &Host) -> (Vec<u8>, String, String) {
    let (status, body) = get(host.port, "/v1/sys:objects").expect("the call answers");
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    // The worker's last lines are written before the parent returns; the parent's `settle` line goes at its return.
    std::thread::sleep(Duration::from_millis(300));
    (body, host.log("host.err"), host.log("host.out"))
}

struct Line {
    side: String,
    worker: u32,
    phase: String,
    at_us: u64,
    extra: BTreeMap<String, String>,
}

fn parse(text: &str) -> Vec<Line> {
    text.lines()
        .filter(|l| l.starts_with("restact-phase "))
        .map(|l| {
            let kv: BTreeMap<String, String> = l.split(' ').skip(1).map(|p| {
                let (k, v) = p.split_once('=').unwrap_or_else(|| panic!("not key=value: {p:?} in {l:?}"));
                (k.to_string(), v.to_string())
            }).collect();
            let num = |k: &str| kv.get(k).unwrap_or_else(|| panic!("no {k} in {l:?}")).parse::<u64>().unwrap_or_else(|_| panic!("{k} is not a number in {l:?}"));
            let mut extra = kv.clone();
            for k in ["side", "worker", "phase", "at_us", "dur_us"] {
                extra.remove(k);
            }
            num("dur_us");
            Line { side: kv["side"].clone(), worker: num("worker") as u32, phase: kv["phase"].clone(), at_us: num("at_us"), extra }
        })
        .collect()
}

#[test]
fn off_an_isolated_call_writes_no_phase_line() {
    let host = start(None);
    let (body, err, out) = call(&host);
    assert!(!body.is_empty());
    assert!(!err.contains("restact-phase"), "stderr carries a phase line with the switch off:\n{err}");
    assert!(!out.contains("restact-phase"), "stdout carries a phase line with the switch off:\n{out}");
}

#[test]
fn a_value_other_than_one_or_true_is_off() {
    let host = start(Some("0"));
    let (_, err, _) = call(&host);
    assert!(!err.contains("restact-phase"), "{err}");
}

#[test]
fn on_each_side_writes_one_parseable_line_per_phase_on_stderr_only_and_the_answer_is_unchanged() {
    let off = start(None);
    let (off_body, _, _) = call(&off);
    let on = start(Some("1"));
    let (on_body, err, out) = call(&on);
    assert_eq!(on_body, off_body, "the switch changes the answer");
    assert!(!out.contains("restact-phase"), "a phase line reached stdout:\n{out}");

    let lines = parse(&err);
    let pid = lines.iter().find(|l| l.side == "worker").expect("a worker line").worker;
    let mine: Vec<&Line> = lines.iter().filter(|l| l.worker == pid).collect();
    for (side, phases) in [
        ("parent", &["prepare", "command", "spawn", "request_write", "exchange", "exit_wait", "settle"][..]),
        ("worker", &["total", "read_request", "confine", "store_open", "store_manifests", "store_index", "engine_init", "registry_list", "registry_restore", "registry_blob_read", "executor_build", "invoke", "reply"][..]),
    ] {
        for phase in phases {
            let n = mine.iter().filter(|l| l.side == side && l.phase == *phase).count();
            assert_eq!(n, 1, "{side} phase {phase} appears {n} times for worker {pid}:\n{err}");
        }
    }
    // The line names what it counted.
    let index = mine.iter().find(|l| l.phase == "store_index").unwrap();
    assert!(index.extra.contains_key("objects"), "{:?}", index.extra);
    let restore = mine.iter().find(|l| l.phase == "registry_blob_read").unwrap();
    assert!(restore.extra.contains_key("n") && restore.extra.contains_key("bytes"), "{:?}", restore.extra);
    let total = mine.iter().find(|l| l.side == "worker" && l.phase == "total").unwrap();
    assert!(total.extra.get("peak_rss_kb").is_some_and(|v| v.parse::<u64>().is_ok_and(|kb| kb > 0)), "{:?}", total.extra);
    // The parent starts its spawn before the worker reads its request.
    let spawn = mine.iter().find(|l| l.side == "parent" && l.phase == "spawn").unwrap();
    let read = mine.iter().find(|l| l.side == "worker" && l.phase == "read_request").unwrap();
    assert!(read.at_us >= spawn.at_us, "the worker started before the parent spawned it");
}
