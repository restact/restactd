//! A real isolation worker holds no compile-cache root, key or compile hand-over (ADR-0180 D3, D5): the parent
//! writes every cache entry, a request whose artifact channel is half-open is refused, and a worker without a
//! channel never compiles in-process.
//!
//! The real restactd worker runs behind a python3 proxy that forwards frames both ways and, per `mode`, edits the
//! request frame before the worker reads it, then records the type of each frame the worker sent (`types.log`: 1
//! query, 3 reply) and its exit status (`exit`).
//!
//! Needs the built host binary; each test skips with a printed reason without it.
//!
//! Run with `cargo test -p restactd --lib worker_no_cache_key`.
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly (ADR-0119 D1 pins production code)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::auth::Principal;
use crate::compile_cache::sched::Scheduler;
use crate::compile_cache::CompileCacheConfig;
use crate::compile_child::{ChildConfig, CompileMode};
use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::{fs_store_root, FsStore, Store};
use crate::tests::compile_deploy_tests::{script, wat_unique};
use crate::tests::wasi_wall_tests::wait_opts;
use crate::wasm_exec::{DeployOptions, InvokeError, Limits, VerbKind, WasmtimeExecutor};

/// `mode` (a file in OUT) picks the edit: `decoy` points any string of the request equal to the parent's cache
/// root at an empty directory the parent never uses, `dropreply` forwards queries but never the worker's reply, `strip` drops both artifact members,
/// `keynocap` zeroes the answer cap, `capnokey` drops the key.
const PROXY: &str = r#"#!/usr/bin/env python3
import json, os, struct, subprocess, sys, threading
OUT = "@OUT@"
REAL = "@REAL@"
ROOT = "@ROOT@"
try:
    os.unlink(OUT + "/reply.json")
except OSError:
    pass
mode = open(OUT + "/mode").read().strip() if os.path.exists(OUT + "/mode") else "none"
def rd(f, n):
    b = b""
    while len(b) < n:
        c = f.read(n - len(b))
        if not c:
            return None
        b += c
    return b
p = subprocess.Popen([REAL], env=os.environ.copy(), stdin=subprocess.PIPE, stdout=subprocess.PIPE)
def pump_in():
    try:
        while True:
            h = rd(sys.stdin.buffer, 4)
            if h is None:
                break
            body = rd(sys.stdin.buffer, struct.unpack(">I", h)[0])
            if body is None:
                break
            if body[0] == 0:
                req = json.loads(body[1:])
                # The worker only serves the process that spawned it, which is now this proxy.
                req["parent_pid"] = os.getpid()
                if mode == "decoy" and ROOT:
                    def redirect(v):
                        if isinstance(v, str):
                            if v == ROOT:
                                open(OUT + "/redirected", "w").write("1")
                                return OUT + "/decoy"
                            return v
                        if isinstance(v, list):
                            return [redirect(x) for x in v]
                        if isinstance(v, dict):
                            return {k: redirect(x) for k, x in v.items()}
                        return v
                    req = redirect(req)
                if mode in ("strip", "capnokey"):
                    req.pop("artifact_key_b64", None)
                if mode in ("strip", "keynocap"):
                    req["artifact_answer_cap"] = 0
                if os.path.exists(OUT + "/patch.json"):
                    for k, v in json.load(open(OUT + "/patch.json")).items():
                        if v is None:
                            req.pop(k, None)
                        else:
                            req[k] = v
                open(OUT + "/request.json", "w").write(json.dumps(req))
                body = b"\x00" + json.dumps(req).encode()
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
        if body[0] == 3:
            open(OUT + "/reply.json", "wb").write(body[1:])
            if mode == "dropreply":
                continue
        sys.stdout.buffer.write(h + body)
        sys.stdout.buffer.flush()
    rc = p.wait()
    open(OUT + "/exit", "w").write(str(rc))
except BaseException as e:
    sys.stderr.write("proxy: %r\n" % (e,))
finally:
    os._exit(rc)
"#;

/// A worker executable for a test that must hand the real worker a request the parent would never build: the
/// proxy merges `<out>/patch.json` into each request (a null member removes it) and keeps the worker's last reply
/// frame in `<out>/reply.json`. The parent stays the real one, so the worker still gets its artifact channel.
pub(crate) fn patching_worker(dir: &Path, host: &Path) -> (PathBuf, PathBuf) {
    let out = dir.join("patching-out");
    std::fs::create_dir_all(&out).unwrap();
    let exe = dir.join("patching-proxy.py");
    script(
        &exe,
        &PROXY
            .replace("@OUT@", &out.to_string_lossy())
            .replace("@REAL@", &host.to_string_lossy())
            .replace("@ROOT@", ""),
    );
    (exe, out)
}

fn opts() -> DeployOptions {
    DeployOptions { limits: Limits { wall_clock_ms: 60_000, ..Limits::default() }, ..wait_opts() }
}

struct Rig {
    _dir: tempfile::TempDir,
    out: PathBuf,
    root: PathBuf,
    pe: ProcessExecutor,
    cache: Arc<crate::compile_cache::CompileCache>,
    route: String,
}

impl Rig {
    /// `None` after printing why the test skips. The parent compiles in a child, so it serves artifacts and the
    /// request carries a channel; `mode` is what the proxy does to the request.
    fn new(mode: &str) -> Option<Rig> {
        let Some(host) = crate::tests::delegation_stamp_tests::host_binary() else {
            eprintln!("  (skip) restactd binary not built");
            return None;
        };
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("mode"), mode).unwrap();
        // 0700 like the real root, so a worker that still honoured a cache root would use it.
        std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700)
            .create(out.join("decoy"))
            .unwrap();
        let store = Arc::new(FsStore::open(fs_store_root(dir.path())).unwrap());
        let rootstr = dir.path().join("cc").to_string_lossy().into_owned();
        let cfg = CompileCacheConfig::resolve(move |k| (k == "RESTACT_COMPILE_CACHE_DIR").then(|| rootstr.clone()))
            .expect("not fatal")
            .expect("enabled");
        let root = cfg.root().to_path_buf();
        let mut inner = WasmtimeExecutor::new_with_compile_cache(store as Arc<dyn Store>, Some(cfg)).unwrap();
        let cache = inner.compile_cache_handle().expect("the cache is on");
        let child = ChildConfig::new(host.clone()).memory_mb(512).cpu_seconds(60).deadline(Duration::from_secs(120));
        inner.set_compile_mode(CompileMode::Child(child));
        inner.set_compile_scheduler(Scheduler::new(1, 60));
        let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        let proxy = dir.path().join("proxy.py");
        script(
            &proxy,
            &PROXY
                .replace("@OUT@", &out.to_string_lossy())
                .replace("@REAL@", &host.to_string_lossy())
                .replace("@ROOT@", &root.to_string_lossy()),
        );
        pe.set_exe(proxy);
        pe.set_worker_timeout_ms(60_000);
        let route = format!("{}:run", crate::tests::grants_tests::uniq("nk").replace('-', ""));
        pe.deploy(&route, &wat_unique(7100), opts()).expect("deploy the verb");
        Some(Rig { _dir: dir, out, root, pe, cache, route })
    }

    fn invoke(&self) -> Result<Vec<u8>, InvokeError> {
        self.pe.invoke(&self.route, Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
    }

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

/// Every regular file under `dir`, relative.
fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                found.push(p.strip_prefix(dir).unwrap().to_path_buf());
            }
        }
    }
    found
}

fn is_internal(e: &InvokeError) -> bool {
    matches!(e, InvokeError::Internal(_))
        || matches!(e, InvokeError::Remote { status: 500, code, .. } if code == "internal")
}

#[test]
fn control_an_unedited_request_runs_the_verb_and_replies() {
    let Some(r) = Rig::new("none") else { return };
    r.invoke().unwrap_or_else(|e| panic!("{e:?}"));
    assert!(r.types().contains(&3), "control: the worker replied: {:?}", r.types());
    assert_eq!(r.exit_status(), Some(0), "control: the worker exits cleanly");
}

/// The proxy points every string of the request that equals the parent's cache root at a directory the parent
/// never uses. The request must name no root, the worker must create nothing in that directory, and the entry the
/// verb needed must be in the parent's root: the parent counted the miss, compiled, wrote it and answered the
/// worker's query.
#[test]
fn a_worker_never_writes_the_compile_cache_directory() {
    let Some(r) = Rig::new("decoy") else { return };
    // The deploy may have left an entry; remove it so the invocation is a miss.
    for e in files_under(&r.root).into_iter().filter(|p| p.extension().is_some_and(|x| x == "cwasm")) {
        std::fs::remove_file(r.root.join(e)).unwrap();
    }
    let before = r.cache.stats();
    r.invoke().unwrap_or_else(|e| panic!("{e:?}"));
    let after = r.cache.stats();
    let served = r.pe.artifact_stats().expect("the executor serves artifacts");
    assert!(served.compiles >= 1, "the artifact server answered the worker's ask with a compile: {served:?}");
    assert!(r.out.join("request.json").exists(), "the proxy saw the request (the intercept fired)");
    assert!(!r.out.join("redirected").exists(), "no string of the request names the cache root");
    let entries: Vec<PathBuf> =
        files_under(&r.root).into_iter().filter(|p| p.extension().is_some_and(|x| x == "cwasm")).collect();
    assert!(
        !entries.is_empty(),
        "the verb's component has an entry in the parent's root (the miss happened there): {:?}",
        files_under(&r.root)
    );
    assert!(after.misses > before.misses, "the parent counted the miss: {before:?} -> {after:?}");
    assert_eq!(
        after.refused_writes, before.refused_writes,
        "the parent's write of the entry was not refused: {after:?}"
    );
    assert!(r.types().contains(&1), "the worker asked the parent for its component: {:?}", r.types());
    assert!(r.types().contains(&3), "and replied after it was answered: {:?}", r.types());
    assert!(std::fs::read_dir(r.out.join("decoy")).unwrap().next().is_none(), "the worker wrote under a cache root");
    let refused: Vec<PathBuf> = files_under(&r.root.join("refused"));
    assert!(refused.is_empty(), "no refusal marker anywhere: {refused:?}");
    // Nothing holds a compile slot once the invocation ended, so a worker did not take one and leak it.
    let slots: Vec<PathBuf> = files_under(&r.root)
        .into_iter()
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("compile-")))
        .collect();
    assert!(!slots.is_empty(), "the scan found the parent's compile slot files: {:?}", files_under(&r.root));
    for p in slots {
        let f = std::fs::OpenOptions::new().write(true).open(r.root.join(&p)).unwrap();
        rustix::fs::flock(&f, rustix::fs::FlockOperation::NonBlockingLockExclusive)
            .unwrap_or_else(|e| panic!("{} is held after the invocation: {e}", p.display()));
    }
}

/// ADR-0180 D5: a request with half an artifact channel is a broken request, not a keyless one. The worker exits
/// non-zero without a reply, so the parent answers internal; it must not run the verb without a channel.
#[test]
fn a_half_open_artifact_channel_is_refused_by_the_worker() {
    for mode in ["keynocap", "capnokey"] {
        let Some(r) = Rig::new(mode) else { return };
        let err = r.invoke().expect_err(&format!("[{mode}] the invocation fails"));
        assert!(r.out.join("request.json").exists(), "[{mode}] the proxy saw the request (the intercept fired)");
        assert!(is_internal(&err), "[{mode}] the caller gets internal: {err:?}");
        assert!(!r.types().contains(&3), "[{mode}] no Reply frame: {:?}", r.types());
        assert!(r.exit_status().is_some_and(|c| c != 0), "[{mode}] the worker exits non-zero");
    }
}

/// ADR-0180 D5: a worker with no channel at all answers a component load internal and never compiles in-process.
#[test]
fn a_worker_without_an_artifact_channel_never_compiles() {
    let Some(r) = Rig::new("strip") else { return };
    let err = r.invoke().expect_err("the verb must not run");
    assert!(r.out.join("request.json").exists(), "the proxy saw the request (the intercept fired)");
    assert!(is_internal(&err), "internal, not a verb result: {err:?}");
}

/// ADR-0180 D5: an executor marked as a worker refuses to compile even before its channel is open.
#[test]
fn a_channel_less_worker_executor_refuses_to_compile() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(FsStore::open(fs_store_root(dir.path())).unwrap());
    let mut e = WasmtimeExecutor::new(store as Arc<dyn Store>).unwrap();
    e.compile_code(&wat_unique(7101)).unwrap_or_else(|e| panic!("control: a host executor compiles: {e:?}"));
    e.require_artifact_channel();
    assert!(
        matches!(e.compile_code(&wat_unique(7101)), Err(crate::wasm_exec::DeployError::Internal(_))),
        "a worker never compiles"
    );
}
