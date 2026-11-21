//! ADR-0100 C.8 pin 9 — D7/D9: under `RESTACT_ISOLATION=process` the worker
//! `Command` (`process_exec.rs:282`) carries a graft-aware `TRACEPARENT` and
//! no exporter variable, and the child's stderr JSON `trace_id` is the id
//! its parent's spans are EXPORTED under (D9 "stderr correlation"; the
//! `TRACEPARENT` carrier is inert as a trace hop in phase 1).
//!
//! "Graft-aware" (ADR-0100 D7): for a bearer request carrying an inbound
//! `traceparent`, the child's `TRACEPARENT` names the INBOUND trace id (the
//! id the request is exported under after the R2 graft), never the local id
//! the request's spans started with; its span id is a span of that exported
//! trace. For a request with no adopted context it names the local trace.
//!
//! How the child's environment is read: the pin polls `/proc` for a process
//! whose parent is the host and whose `environ` carries `RESTACT_WORKER=1`,
//! while the invocation is in flight. A process-isolated worker compiles the
//! js-runner at start (no module cache), so it lives for seconds — the poll
//! (every 5 ms) cannot miss it. `/proc/<pid>/environ` is the environment the
//! child was EXECUTED with, i.e. exactly what the `Command` set.
//!
//! RED before C.8: the worker's environment has no `TRACEPARENT`, and its
//! JSON lines carry `trace_id: ""` (the worker has no trace layer).
//! Mutation → RED (plan): drop `TRACEPARENT` → this pin.
#![cfg(feature = "otel")]
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;
#[path = "support/c7a_host.rs"]
mod c7a_host;
#[path = "support/c8_support.rs"]
mod c8_support;
#[path = "support/otlp_stub.rs"]
mod otlp_stub;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use c8_support::{
    base_env, bearer, collect, deploy_js, dump, is_trace_id, jstr, json_lines, send, span_id,
    spans_in, start_js_host, Tp,
};
use otlp_stub::{span_name, spans, trace_id, OtlpStub};

/// `ppid` of `/proc/<pid>/stat` (the field after the `)`-terminated comm).
/// One observed worker child: `(pid, environment)`.
type Seen = (u32, BTreeMap<String, String>);

fn ppid_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

fn environ_of(pid: u32) -> Option<BTreeMap<String, String>> {
    let raw = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    Some(
        raw.split(|b| *b == 0)
            .filter(|kv| !kv.is_empty())
            .filter_map(|kv| {
                let s = String::from_utf8_lossy(kv).into_owned();
                let (k, v) = s.split_once('=')?;
                Some((k.to_string(), v.to_string()))
            })
            .collect(),
    )
}

/// Every direct child of `parent` whose environment carries
/// `RESTACT_WORKER=1`, as `(pid, env)`.
fn worker_children(parent: u32) -> Vec<(u32, BTreeMap<String, String>)> {
    let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
    dir.filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| ppid_of(*pid) == Some(parent))
        .filter_map(|pid| {
            let env = environ_of(pid)?;
            (env.get("RESTACT_WORKER").map(String::as_str) == Some("1")).then_some((pid, env))
        })
        .collect()
}

/// `00-<32 hex>-<16 hex>-<2 hex>`, both ids non-zero → `(trace, span)`.
fn parse_tp(v: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = v.split('-').collect();
    if parts.len() != 4 || parts[0] != "00" || parts[1].len() != 32 || parts[2].len() != 16 || parts[3].len() != 2 {
        return None;
    }
    let hex = |s: &str| s.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
    if !parts.iter().all(|p| hex(p)) || parts[1].chars().all(|c| c == '0') || parts[2].chars().all(|c| c == '0') {
        return None;
    }
    Some((parts[1].to_string(), parts[2].to_string()))
}

#[test]
fn c8_pin9_worker_traceparent_is_graft_aware_and_no_exporter_var_reaches_the_child() {
    let stub = OtlpStub::start();
    let mut env = base_env(&stub);
    env.push(("RESTACT_ISOLATION".into(), "process".into()));
    // Dumpable workers, so the pin can read each worker's environ.
    env.push(("RESTACT_PARENT_DUMPABLE".into(), "1".into()));
    env.push(("RESTACT_LOG_FORMAT".into(), "json".into()));
    // A worker compiles the js-runner at start; under load that alone can
    // approach the 30 s default kill.
    env.push(("RESTACT_WORKER_TIMEOUT_MS".into(), "180000".into()));
    let Some(mut host) = start_js_host(env) else { return };
    let tok = bearer();
    deploy_js(&host.base, &tok, "c8pinnine/{id}:log", "action", r#"function invoke(i){ log("c8w-marker-" + i); return "ok"; }"#);

    // Watch the host's children for the whole traffic window.
    let host_pid = host.pid();
    let stop = Arc::new(AtomicBool::new(false));
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::new(Mutex::new(Vec::new()));
    let watcher = {
        let (stop, seen) = (stop.clone(), seen.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                for (pid, env) in worker_children(host_pid) {
                    let mut s = seen.lock().unwrap();
                    if !s.iter().any(|(p, _)| *p == pid) {
                        s.push((pid, env));
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };

    let grafted = Tp::new(9, 1);
    let r = send(
        "POST",
        &format!("{}/v1/c8pinnine/w:log", host.base),
        &[("Authorization", &format!("Bearer {tok}")), ("traceparent", &grafted.header())],
        Some("grafted"),
    );
    assert_eq!(r.status, 200, "harness: the process-isolated verb must run (grafted request); body: {}", r.body);
    let r = send(
        "POST",
        &format!("{}/v1/c8pinnine/w:log", host.base),
        &[("Authorization", &format!("Bearer {tok}"))],
        Some("plain"),
    );
    assert_eq!(r.status, 200, "harness: the process-isolated verb must run (plain request); body: {}", r.body);
    stop.store(true, Ordering::SeqCst);
    watcher.join().unwrap();
    let workers = seen.lock().unwrap().clone();
    let stderr = host.stderr_text();
    let reqs = collect(&stub, &mut host);

    assert_eq!(
        workers.len(),
        2,
        "harness: the /proc watcher must observe exactly the two workers (one per invocation); saw \
         pids {:?}",
        workers.iter().map(|(p, _)| p).collect::<Vec<_>>()
    );
    let mut failures = Vec::new();
    for (i, (_, wenv)) in workers.iter().enumerate() {
        // Positive control for the env reader: the variables the Command
        // DOES set are there.
        if !wenv.contains_key("RESTACT_DATA_DIR") {
            failures.push(format!("worker {i}: env-reader control — RESTACT_DATA_DIR (set by the Command) is missing"));
        }
        let leaked: Vec<&String> = wenv.keys().filter(|k| k.starts_with("OTEL_EXPORTER_OTLP") || *k == "OTEL_SDK_DISABLED").collect();
        if !leaked.is_empty() {
            failures.push(format!("worker {i}: exporter variable(s) reached the child (D9): {leaked:?}"));
        }
    }
    let lines = json_lines(&stderr);
    let line_tid = |marker: &str| {
        lines
            .iter()
            .find(|l| jstr(l, "message").contains(marker))
            .map(|l| jstr(l, "trace_id").to_string())
    };

    // Worker 0 = the grafted request.
    match workers[0].1.get("TRACEPARENT").map(|v| (v.clone(), parse_tp(v))) {
        None => failures.push(format!(
            "grafted request: the worker's environment has NO `TRACEPARENT` (D7/D9: the Command sets \
             the graft-aware carrier); worker env keys: {:?}",
            workers[0].1.keys().collect::<Vec<_>>()
        )),
        Some((raw, None)) => failures.push(format!("grafted request: TRACEPARENT {raw:?} is not a strict W3C `00` value")),
        Some((raw, Some((t, s)))) => {
            if t != grafted.trace {
                failures.push(format!(
                    "grafted request: TRACEPARENT {raw:?} must name the GRAFTED (inbound) trace {} — \
                     the id the request is exported under — never the pre-graft local id",
                    grafted.trace
                ));
            }
            let in_t = spans_in(&reqs, &grafted.trace);
            if !in_t.iter().any(|sp| span_id(sp) == s) {
                failures.push(format!(
                    "grafted request: TRACEPARENT's span id {s} must be a span exported in the grafted \
                     trace; spans there:\n{}",
                    dump(&in_t)
                ));
            }
        }
    }
    match line_tid("c8w-marker-grafted") {
        None => failures.push(format!("harness: the grafted worker's guest-log JSON line is not on stderr:\n{stderr}")),
        Some(tid) if tid != grafted.trace => failures.push(format!(
            "grafted request: the CHILD's stderr JSON trace_id must be the exported (grafted) trace id \
             {} (D9 stderr correlation); got {tid:?}",
            grafted.trace
        )),
        Some(_) => {}
    }

    // Worker 1 = the plain bearer request: TRACEPARENT names its LOCAL
    // exported trace (and so, necessarily, not the other request's).
    match workers[1].1.get("TRACEPARENT").and_then(|v| parse_tp(v)) {
        None => failures.push(format!(
            "plain request: the worker's environment must carry a strict `TRACEPARENT`; got {:?}",
            workers[1].1.get("TRACEPARENT")
        )),
        Some((t, s)) => {
            let owner = spans(&reqs).into_iter().find(|sp| span_id(sp) == s);
            match owner {
                Some(sp) if trace_id(&sp) == t && t != grafted.trace => {
                    let tree = spans_in(&reqs, &t);
                    if !tree.iter().any(|x| span_name(x) == "http.server") {
                        failures.push(format!("plain request: TRACEPARENT's trace {t} holds no exported `http.server`"));
                    }
                    match line_tid("c8w-marker-plain") {
                        Some(tid) if tid == t => {}
                        other => failures.push(format!(
                            "plain request: the child's stderr JSON trace_id must equal its TRACEPARENT \
                             trace {t}; got {other:?}"
                        )),
                    }
                }
                other => failures.push(format!(
                    "plain request: TRACEPARENT span {s} (trace {t}) must be an exported span of that \
                     local trace; found {:?}",
                    other.map(|sp| (span_name(&sp).to_string(), trace_id(&sp)))
                )),
            }
        }
    }
    if !is_trace_id(&grafted.trace) {
        failures.push("fixture: the inbound trace id is not a valid id".into());
    }
    assert!(failures.is_empty(), "pin 9 failures:\n{}", failures.join("\n"));
}
