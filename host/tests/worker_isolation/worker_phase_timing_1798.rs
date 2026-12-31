//! `RESTACT_WORKER_PHASE_TIMING` (restactd#1798): off, an isolating host writes no `restact-phase` line and
//! answers as it always did; on, the parent and the worker each log one parseable line per phase as an `INFO`
//! event on `restact.phase`, to stderr and never to stdout, in the text and the JSON log formats, and the answer
//! is the same bytes.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::bound_port;
use crate::drained;

const VAR: &str = "RESTACT_WORKER_PHASE_TIMING";

struct Host {
    child: KillOnDrop,
    port: u16,
    dir: tempfile::TempDir,
    stdout: Arc<Mutex<Vec<u8>>>,
    stdout_reader: Option<std::thread::JoinHandle<()>>,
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

    /// Stops the host, then reads stdout to EOF, so a line wrongly written there cannot still be in the pipe.
    fn stopped_stdout(&mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        drained::finish(&mut self.stdout_reader, &self.stdout, "stdout");
        String::from_utf8_lossy(&self.stdout.lock().unwrap()).into_owned()
    }
}

fn get(port: u16, path: &str) -> Option<(u16, Vec<u8>)> {
    request(port, "GET", path, "", &[])
}

fn request(port: u16, method: &str, path: &str, content_type: &str, body: &[u8]) -> Option<(u16, Vec<u8>)> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(60))).ok()?;
    let ct = if content_type.is_empty() { String::new() } else { format!("Content-Type: {content_type}\r\n") };
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n{ct}Content-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).ok()?;
    s.write_all(body).ok()?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).ok()?;
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status = head.split(' ').nth(1)?.parse().ok()?;
    Some((status, raw[split + 4..].to_vec()))
}

/// An isolating host over a fresh data directory, with the demo native verbs so a call needs no component.
fn start(timing: Option<&str>) -> Host {
    start_with(timing, &[])
}

/// [`start`] with extra environment, such as a log format or filter.
fn start_with(timing: Option<&str>, extra: &[(&str, &str)]) -> Host {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", dir.path().join("data"))
        .env("RESTACT_COMPILE_CACHE_DIR", dir.path().join("cc"))
        .env("RESTACT_ISOLATION", "process")
        .env("RESTACT_WORKER_CONFINEMENT", "off")
        .env("RESTACT_DEMO_NATIVE", "1")
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(dir.path().join("host.err")).unwrap());
    if let Some(v) = timing {
        cmd.env(VAR, v);
    }
    for (k, v) in extra {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn_owned().expect("spawn restactd");
    // The port is the one the OS bound, read off the boot line; the drain also keeps stdout for the tests that assert on it.
    let (stdout, reader) = bound_port::spawn_reader(child.stdout.take().unwrap());
    let port = bound_port::wait_for_bound_port_logged(
        &mut child,
        &stdout,
        &dir.path().join("host.err"),
        Duration::from_secs(60),
    );
    let mut host = Host { child, port, dir, stdout, stdout_reader: Some(reader) };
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

/// One isolated call, then the host's stderr. Both sides' lines are written before the answer, and stderr is a file.
fn call(host: &Host) -> (Vec<u8>, String) {
    let (status, body) = get(host.port, "/act/sys:objects").expect("the call answers");
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    (body, host.log("host.err"))
}

struct Line {
    side: String,
    worker: u32,
    phase: String,
    at_us: u64,
    extra: BTreeMap<String, String>,
}

/// Every parsed line, and the lines that mention the prefix but are not exactly one intact line.
fn parse(text: &str) -> (Vec<Line>, Vec<String>) {
    let mut lines = Vec::new();
    let mut bad = Vec::new();
    for l in text.lines().filter(|l| l.contains("restact-phase")) {
        let ok = l.starts_with("restact-phase ") && l.matches("restact-phase").count() == 1;
        let kv: Option<BTreeMap<String, String>> =
            l.split(' ').skip(1).map(|p| p.split_once('=').map(|(k, v)| (k.to_string(), v.to_string()))).collect();
        match (ok, kv) {
            (true, Some(kv))
                if ["side", "worker", "phase", "at_us", "dur_us"]
                    .iter()
                    .all(|k| kv.get(*k).is_some_and(|v| v.parse::<u64>().is_ok() || *k == "side" || *k == "phase")) =>
            {
                let num = |k: &str| kv[k].parse::<u64>().unwrap_or(0);
                let mut extra = kv.clone();
                for k in ["side", "worker", "phase", "at_us", "dur_us"] {
                    extra.remove(k);
                }
                lines.push(Line {
                    side: kv["side"].clone(),
                    worker: num("worker") as u32,
                    phase: kv["phase"].clone(),
                    at_us: num("at_us"),
                    extra,
                });
            }
            _ => bad.push(l.to_string()),
        }
    }
    (lines, bad)
}

const PARENT_PHASES: &[&str] =
    &["prepare", "command", "spawn", "request_write", "exchange", "exit_wait", "reap", "settle"];
const WORKER_PHASES: &[&str] = &[
    "total",
    "read_request",
    "confine",
    "store_open",
    "store_manifests",
    "store_index",
    "engine_init",
    "registry_list",
    "registry_restore",
    "registry_blob_read",
    "executor_build",
    "invoke",
    "code_check_read",
    "reply",
];

/// Every worker pid in the log has each listed phase once on its side.
fn assert_each_phase_once_per_worker(lines: &[Line], extra_worker: &[&str], err: &str) -> usize {
    let pids: std::collections::BTreeSet<u32> = lines.iter().filter(|l| l.side == "worker").map(|l| l.worker).collect();
    assert!(!pids.is_empty(), "no worker line:\n{err}");
    for pid in &pids {
        let mine: Vec<&Line> = lines.iter().filter(|l| l.worker == *pid).collect();
        for (side, phases) in [("parent", PARENT_PHASES), ("worker", WORKER_PHASES)] {
            for phase in phases.iter().chain(if side == "worker" { extra_worker.iter() } else { [].iter() }) {
                let n = mine.iter().filter(|l| l.side == side && l.phase == *phase).count();
                assert_eq!(n, 1, "{side} phase {phase} appears {n} times for worker {pid}:\n{err}");
            }
        }
    }
    pids.len()
}

fn off_an_isolated_call_writes_no_phase_line() {
    let mut host = start(None);
    let (body, err) = call(&host);
    let out = host.stopped_stdout();
    assert!(!body.is_empty());
    assert!(!err.contains("restact-phase"), "stderr carries a phase line with the switch off:\n{err}");
    assert!(!out.contains("restact-phase"), "stdout carries a phase line with the switch off:\n{out}");
}

fn a_value_other_than_one_or_true_is_off() {
    let host = start(Some("0"));
    let (_, err) = call(&host);
    assert!(!err.contains("restact-phase"), "{err}");
}

fn on_each_side_writes_one_parseable_line_per_phase_on_stderr_only_and_the_answer_is_unchanged() {
    let off = start(None);
    let (off_body, _) = call(&off);
    let mut on = start(Some("1"));
    let (on_body, err) = call(&on);
    let out = on.stopped_stdout();
    assert_eq!(on_body, off_body, "the switch changes the answer");
    assert!(!out.contains("restact-phase"), "a phase line reached stdout:\n{out}");

    let (lines, bad) = parse(&err);
    assert!(bad.is_empty(), "unparseable phase lines: {bad:?}");
    assert_eq!(assert_each_phase_once_per_worker(&lines, &[], &err), 1);
    let pid = lines.iter().find(|l| l.side == "worker").unwrap().worker;
    let mine: Vec<&Line> = lines.iter().filter(|l| l.worker == pid).collect();
    assert!(!err.contains("object index at its first use"), "the index was read while the verb ran:\n{err}");
    // The line names what it counted.
    let index = mine.iter().find(|l| l.phase == "store_index").unwrap();
    assert!(index.extra.contains_key("objects"), "{:?}", index.extra);
    let restore = mine.iter().find(|l| l.phase == "registry_blob_read").unwrap();
    assert!(restore.extra.contains_key("n") && restore.extra.contains_key("bytes"), "{:?}", restore.extra);
    let total = mine.iter().find(|l| l.side == "worker" && l.phase == "total").unwrap();
    assert!(
        total.extra.get("peak_rss_kb").is_some_and(|v| v.parse::<u64>().is_ok_and(|kb| kb > 0)),
        "{:?}",
        total.extra
    );
    // The parent starts its spawn before the worker reads its request.
    let spawn = mine.iter().find(|l| l.side == "parent" && l.phase == "spawn").unwrap();
    let read = mine.iter().find(|l| l.side == "worker" && l.phase == "read_request").unwrap();
    assert!(read.at_us >= spawn.at_us, "the worker started before the parent spawned it");
}

/// In the JSON log format each phase is one whole JSON object on `restact.phase` at `INFO`, carrying the same line.
fn in_the_json_log_format_each_phase_is_one_object_whose_message_is_the_line() {
    let mut host = start_with(Some("1"), &[("RESTACT_LOG_FORMAT", "json")]);
    let (_, err) = call(&host);
    let out = host.stopped_stdout();
    assert!(!out.contains("restact-phase"), "a phase line reached stdout:\n{out}");
    let mut messages = Vec::new();
    for l in err.lines().filter(|l| l.contains("restact-phase")) {
        let ev: serde_json::Value =
            serde_json::from_str(l).unwrap_or_else(|e| panic!("not one JSON object ({e}): {l}"));
        assert_eq!(ev["target"], "restact.phase", "{l}");
        assert_eq!(ev["level"], "INFO", "{l}");
        messages.push(ev["message"].as_str().unwrap_or_else(|| panic!("no message: {l}")).to_string());
    }
    let text = messages.join("\n");
    let (lines, bad) = parse(&text);
    assert!(bad.is_empty(), "unparseable phase messages: {bad:?}");
    assert_eq!(assert_each_phase_once_per_worker(&lines, &[], &text), 1);
}

/// The lines are log events, so `RESTACT_LOG` decides whether they print: a filter that drops `restact.` at
/// `INFO` hides them, and naming the target brings them back.
fn a_narrower_log_filter_hides_the_lines_unless_it_names_restact_phase() {
    let quiet = start_with(Some("1"), &[("RESTACT_LOG", "warn")]);
    let (_, err) = call(&quiet);
    assert!(!err.contains("restact-phase"), "RESTACT_LOG=warn still printed phase lines:\n{err}");
    let named = start_with(Some("1"), &[("RESTACT_LOG", "warn,restact.phase=info")]);
    let (_, err) = call(&named);
    let (lines, bad) = parse(&err);
    assert!(bad.is_empty(), "{bad:?}");
    assert_eq!(assert_each_phase_once_per_worker(&lines, &[], &err), 1);
}

/// Workers share one stderr; a line must land whole whatever else is writing.
fn concurrent_isolated_calls_write_whole_lines_and_every_worker_has_every_phase_once() {
    let host = start(Some("1"));
    let port = host.port;
    let threads: Vec<_> = (0..8)
        .map(|_| {
            std::thread::spawn(move || {
                for _ in 0..4 {
                    let (status, _) = get(port, "/act/sys:objects").expect("the call answers");
                    assert_eq!(status, 200);
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let err = host.log("host.err");
    let (lines, bad) = parse(&err);
    assert!(bad.is_empty(), "{} interleaved or malformed phase lines, first: {:?}", bad.len(), bad.first());
    let workers = assert_each_phase_once_per_worker(&lines, &[], &err);
    assert_eq!(workers, 32, "one worker per call");
}

/// The component path the benchmark measures: a deployed Wasm verb asks the parent for its artifact.
fn a_component_verb_reports_the_artifact_phases_on_both_sides() {
    let wasm = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/word-count-sdk/target/wasm32-wasip2/release/word_count_sdk.wasm");
    let Ok(bytes) = std::fs::read(&wasm) else {
        eprintln!("skipped: {} is not built", wasm.display());
        return;
    };
    let host = start(Some("1"));
    let (status, body) =
        request(host.port, "POST", "/act/modules?verb=bench:a&kind=action", "application/wasm", &bytes)
            .expect("deploy answers");
    assert_eq!(status, 201, "{}", String::from_utf8_lossy(&body));
    let mut answer = Vec::new();
    for _ in 0..2 {
        let (status, body) = request(host.port, "POST", "/act/bench:a", "text/plain", b"a b c").expect("call answers");
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        answer = body;
    }
    assert!(!answer.is_empty());
    let err = host.log("host.err");
    let (lines, bad) = parse(&err);
    assert!(bad.is_empty(), "{bad:?}");
    // The first call may compile or find the deploy's entry; either way every worker asked and the parent answered.
    let workers: Vec<_> = lines.iter().filter(|l| l.side == "worker" && l.phase == "total").map(|l| l.worker).collect();
    assert!(workers.len() >= 2, "a total line for each of the two calls:\n{err}");
    for pid in workers {
        let mine: Vec<&Line> = lines.iter().filter(|l| l.worker == pid).collect();
        for (side, phase) in [("worker", "artifact_ask"), ("worker", "artifact_open"), ("parent", "artifact_answer")] {
            let n = mine.iter().filter(|l| l.side == side && l.phase == phase).count();
            assert_eq!(n, 1, "{side} {phase} appears {n} times for worker {pid}:\n{err}");
        }
        // The verb touches no object, so its worker never loads the object index.
        assert!(!mine.iter().any(|l| l.phase == "store_index"), "worker {pid} loaded the object index:\n{err}");
        let answer = mine.iter().find(|l| l.phase == "artifact_answer").unwrap();
        assert!(matches!(answer.extra.get("cache").map(String::as_str), Some("hit" | "miss")), "{:?}", answer.extra);
        let ask = mine.iter().find(|l| l.phase == "artifact_ask").unwrap();
        assert!(ask.extra.get("bytes").is_some_and(|b| b.parse::<u64>().is_ok_and(|b| b > 0)), "{:?}", ask.extra);
        // A deployed component's record carries its kind, so the restore reads no blob and the call reads its own (#1816).
        let restore = mine.iter().find(|l| l.phase == "registry_blob_read").unwrap();
        assert_eq!(restore.extra.get("n").map(String::as_str), Some("0"), "{:?}", restore.extra);
        let read = mine.iter().find(|l| l.phase == "code_check_read").unwrap();
        assert!(read.extra.get("n").is_some_and(|n| n.parse::<u64>().is_ok_and(|n| n >= 1)), "{:?}", read.extra);
    }
}

#[test]
fn worker_phase_timing_1798_batch_01() {
    batch!(
        off_an_isolated_call_writes_no_phase_line,
        a_value_other_than_one_or_true_is_off,
        on_each_side_writes_one_parseable_line_per_phase_on_stderr_only_and_the_answer_is_unchanged,
    );
}

#[test]
fn worker_phase_timing_1798_batch_02() {
    batch!(
        in_the_json_log_format_each_phase_is_one_object_whose_message_is_the_line,
        a_narrower_log_filter_hides_the_lines_unless_it_names_restact_phase,
        concurrent_isolated_calls_write_whole_lines_and_every_worker_has_every_phase_once,
    );
}

#[test]
fn worker_phase_timing_1798_batch_03() {
    batch!(a_component_verb_reports_the_artifact_phases_on_both_sides,);
}
