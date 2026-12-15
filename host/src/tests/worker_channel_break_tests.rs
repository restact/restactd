//! A broken artifact channel ends the worker at once (ADR-0180 D4): no more guest code runs, no write after the
//! failed fetch commits, and the worker writes no Reply, so the parent answers `internal`.
//!
//! The real restactd worker runs behind a python3 proxy that forwards frames both ways and, on request, breaks
//! the parent's n-th answer (a wrong id, or a header claiming an oversize frame). It records the type of every
//! frame the worker sent (`types.log`: 1 query, 3 reply) and the worker's exit status (`exit`).
//!
//! Needs the JS runner and the built host binary; each test skips with a printed reason without them
//! (`RESTACT_REQUIRE_JS=1` turns a missing runner into a failure).
//!
//! Run with `cargo test -p restactd --lib worker_channel_break`.
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly (ADR-0119 D1 pins production code)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::auth::Principal;
use crate::compile_cache::sched::Scheduler;
use crate::compile_cache::CompileCacheConfig;
use crate::compile_child::{ChildConfig, CompileMode};
use crate::executors::Executor;
use crate::policy::Policy;
use crate::process_exec::ProcessExecutor;
use crate::store::{fs_store_root, AttrsExt as _, FsStore, Store};
use crate::tests::compile_deploy_tests::{script, wat_unique};
use crate::wasm_exec::{DeployOptions, InvokeError, Limits, VerbKind, WasmtimeExecutor};

const PROXY: &str = r#"#!/usr/bin/env python3
import json, os, struct, subprocess, sys, threading
OUT = "@OUT@"
REAL = "@REAL@"
def rd(f, n):
    b = b""
    while len(b) < n:
        c = f.read(n - len(b))
        if not c:
            return None
        b += c
    return b
tamper = None
if os.path.exists(OUT + "/tamper"):
    kind, idx = open(OUT + "/tamper").read().strip().split(":")
    tamper = (kind, int(idx))
p = subprocess.Popen([REAL], env=os.environ.copy(), stdin=subprocess.PIPE, stdout=subprocess.PIPE)
def pump_in():
    answers = 0
    try:
        while True:
            h = rd(sys.stdin.buffer, 4)
            if h is None:
                break
            body = rd(sys.stdin.buffer, struct.unpack(">I", h)[0])
            if body is None:
                break
            if body[0] == 0:
                # The worker only serves the process that spawned it, which is now this proxy.
                req = json.loads(body[1:])
                req["parent_pid"] = os.getpid()
                body = b"\x00" + json.dumps(req).encode()
                h = struct.pack(">I", len(body))
            if body[0] == 2:
                answers += 1
                if tamper and answers == tamper[1]:
                    open(OUT + "/tampered", "w").write(tamper[0])
                    if tamper[0] == "big":
                        p.stdin.write(struct.pack(">IB", 0x7fffffff, 2))
                        p.stdin.flush()
                        continue
                    pl = body[1:]
                    jl = struct.unpack(">I", pl[:4])[0]
                    fields = json.loads(pl[4:4 + jl])
                    fields["id"] = fields["id"] + 100
                    nj = json.dumps(fields).encode()
                    body = b"\x02" + struct.pack(">I", len(nj)) + nj + pl[4 + jl:]
                    h = struct.pack(">I", len(body))
            p.stdin.write(h + body)
            p.stdin.flush()
    except (BrokenPipeError, OSError):
        pass
    try:
        p.stdin.close()
    except OSError:
        pass
threading.Thread(target=pump_in, daemon=True).start()
# Every path ends in os._exit: interpreter shutdown with pump_in blocked on stdin aborts (a core dump).
rc = 1
try:
    while True:
        h = rd(p.stdout, 4)
        if h is None:
            break
        body = rd(p.stdout, struct.unpack(">I", h)[0])
        if body is None:
            break
        open(OUT + "/types.log", "a").write(str(body[0]) + "\n")
        sys.stdout.buffer.write(h + body)
        sys.stdout.buffer.flush()
    rc = p.wait()
    open(OUT + "/exit", "w").write(str(rc))
except BaseException as e:
    sys.stderr.write("proxy: %r\n" % (e,))
finally:
    os._exit(rc)
"#;

fn skip(reason: &str) {
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but {reason}");
    }
    eprintln!("  (skip) {reason}");
}

fn js_runner() -> Option<Vec<u8>> {
    std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"),
    )
    .ok()
}

fn opts(js: bool, child: Option<&str>, data: bool) -> DeployOptions {
    DeployOptions {
        http: None,
        kind: VerbKind::Action,
        limits: Limits { wall_clock_ms: 30_000, ..Limits::default() },
        allowed_calls: child.map(str::to_string).into_iter().collect::<HashSet<_>>(),
        source_media_type: if js { "text/javascript" } else { "application/wasm" }.to_string(),
        policy: Policy::default_for("anonymous"),
        grant_compose: child.is_some(),
        grant_data: data,
        grant_event: false,
        grant_llm: false,
        produces: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        deployed_by: None,
        stamp: Default::default(),
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    out: PathBuf,
    store: Arc<FsStore>,
    pe: ProcessExecutor,
    parent: String,
    mark: String,
}

impl Rig {
    /// `None` after printing why the test skips. The parent verb composes a WebAssembly child (a component the
    /// worker must ask for after the runner's), catches any failure, then writes `mark.seen`.
    fn new(tamper: Option<&str>) -> Option<Rig> {
        let Some(runner) = js_runner() else {
            skip("js-runner.wasm unavailable");
            return None;
        };
        let Some(host) = crate::tests::delegation_stamp_tests::host_binary() else {
            skip("restactd binary not built");
            return None;
        };
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir_all(&out).unwrap();
        if let Some(t) = tamper {
            std::fs::write(out.join("tamper"), t).unwrap();
        }
        let store = Arc::new(FsStore::open(fs_store_root(dir.path())).unwrap());
        let root = dir.path().join("cc").to_string_lossy().into_owned();
        let cfg = CompileCacheConfig::resolve(move |k| (k == "RESTACT_COMPILE_CACHE_DIR").then(|| root.clone()))
            .expect("not fatal")
            .expect("enabled");
        let mut inner = WasmtimeExecutor::new_with_compile_cache(store.clone() as Arc<dyn Store>, Some(cfg)).unwrap();
        // A compile child makes the parent serve artifacts, so the worker is handed a channel and no cache key.
        let child = ChildConfig::new(host.clone()).memory_mb(512).cpu_seconds(60).deadline(Duration::from_secs(120));
        inner.set_compile_mode(CompileMode::Child(child));
        inner.set_compile_scheduler(Scheduler::new(1, 60));
        let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        let proxy = dir.path().join("proxy.py");
        script(&proxy, &PROXY.replace("@OUT@", &out.to_string_lossy()).replace("@REAL@", &host.to_string_lossy()));
        pe.set_exe(proxy);
        pe.set_worker_timeout_ms(60_000);
        pe.register_script_runtime("text/javascript", &runner).expect("register the js runner");
        let tag = crate::tests::grants_tests::uniq("cb").replace('-', "");
        let (child, parent, mark) = (format!("{tag}c:run"), format!("{tag}p:run"), format!("{tag}m"));
        pe.deploy(&child, &wat_unique(7000), opts(false, None, false)).expect("deploy the child");
        let src = format!(
            r#"function invoke(i){{ var r = "composed"; try {{ compose("{child}", ""); }} catch (e) {{ r = "caught"; }} obj.setAt("{mark}", "seen", r); return r; }}"#
        );
        pe.deploy_source(&parent, src.as_bytes(), opts(true, Some(&child), true)).expect("deploy the parent");
        Some(Rig { _dir: dir, out, store, pe, parent, mark })
    }

    fn invoke(&self) -> Result<Vec<u8>, InvokeError> {
        self.pe.invoke(&self.parent, Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
    }

    fn seen(&self) -> Option<String> {
        self.store.get_attrs(&self.mark).ok().and_then(|a| a.str_of("seen").map(str::to_string))
    }

    /// The type byte of every frame the worker sent, in order.
    fn types(&self) -> Vec<u8> {
        std::fs::read_to_string(self.out.join("types.log"))
            .unwrap_or_default()
            .lines()
            .map(|l| l.trim().parse().unwrap())
            .collect()
    }

    fn exit_status(&self) -> Option<i32> {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(s) = std::fs::read_to_string(self.out.join("exit")) {
                return s.trim().parse().ok();
            }
            if Instant::now() > end {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn is_internal(e: &InvokeError) -> bool {
    matches!(e, InvokeError::Internal(_))
        || matches!(e, InvokeError::Remote { status: 500, code, .. } if code == "internal")
}

#[test]
fn control_an_unbroken_channel_composes_and_writes() {
    let Some(r) = Rig::new(None) else { return };
    let out = r.invoke().unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(String::from_utf8_lossy(&out), "composed");
    assert_eq!(r.seen().as_deref(), Some("composed"), "control: the verb's write lands");
    assert_eq!(
        r.types().iter().filter(|t| **t == 1).count(),
        2,
        "control: the worker asked for the runner and the child"
    );
    assert_eq!(r.types().last(), Some(&3), "control: the worker replied");
}

/// A composed child's component answer is broken: the worker ends at once, so the composing verb cannot catch the
/// failure and write; nothing it would have written is committed.
#[test]
fn a_broken_channel_during_a_compose_ends_the_tree_before_any_later_write() {
    for what in ["id", "big"] {
        let Some(r) = Rig::new(Some(&format!("{what}:2"))) else { return };
        let err = r.invoke().expect_err("the invocation fails");
        assert!(
            std::fs::read_to_string(r.out.join("tampered")).is_ok_and(|t| t == what),
            "[{what}] the proxy broke the second answer (the intercept fired)"
        );
        assert!(is_internal(&err), "[{what}] the caller gets internal: {err:?}");
        assert_eq!(r.seen(), None, "[{what}] a write after the failed fetch must not commit");
    }
}

/// The worker never writes a Reply after the exchange broke, and exits non-zero, for a wrong id and for an
/// oversize header, on the first ask and on a later one.
#[test]
fn a_broken_channel_leaves_no_reply_and_a_failing_exit() {
    for (what, n) in [("id", 1), ("big", 1), ("id", 2), ("big", 2)] {
        let Some(r) = Rig::new(Some(&format!("{what}:{n}"))) else { return };
        let err = r.invoke().expect_err("the invocation fails");
        assert!(r.out.join("tampered").exists(), "[{what}:{n}] the proxy broke an answer (the intercept fired)");
        assert!(is_internal(&err), "[{what}:{n}] the request answers internal: {err:?}");
        assert!(!r.types().contains(&3), "[{what}:{n}] no Reply frame after a broken channel: {:?}", r.types());
        assert!(r.exit_status().is_some_and(|c| c != 0), "[{what}:{n}] the worker exits non-zero");
    }
}
