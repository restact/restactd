//! The parent's answer to a worker's `artifact` query (ADR-0180 D2, D3): the protocol faults, the outcomes, the
//! class and ring key the parent derives itself, and K_b, the only key a worker is handed.
//!
//! A scripted worker (a python3 stub spawned in place of the restactd binary) sends the queries a scenario file
//! lists and records every answer it reads, plus the request frame it was handed. The parent is a real
//! `ProcessExecutor` over a real filesystem store, compile cache, scheduler and stub compile child, so what is
//! asserted is what a worker would see on the pipe. Child spawns are counted by the stub child script itself.
//!
//! Seams the implementation provides (test-only ones are in `wasm_exec.rs` and `process_exec.rs`):
//! `ProcessExecutor::compile_scheduler()` and `WasmtimeExecutor::compile_scheduler()`.
//!
//! Run with `cargo test -p restactd --lib process_artifact`.
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly (ADR-0119 D1 pins production code)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use restact_cwasm::{open, CacheKey, Error, Fingerprint};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::auth::Principal;
use crate::compile_cache::CompileCacheConfig;
use crate::compile_child::ChildConfig;
use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::{fs_store_root, FsStore, Store};
use crate::tests::compile_deploy_tests::{read_lines, script, wat_unique};
use crate::tests::compile_lazy_tests::stub_exe;
use crate::tests::fault_store_tests::FaultStore;
use crate::wasm_exec::{VerbKind, WasmtimeExecutor};

const STORED_DETAIL: &str = "the stored component could not be compiled within this host's compile limits";

/// The worker stub: reads the request frame, sends each step of the scenario, records each answer, replies.
const WORKER: &str = r#"#!/usr/bin/env python3
import hashlib, json, os, struct, sys, time
OUT = "@OUT@"
def rd(n):
    b = b""
    while len(b) < n:
        c = sys.stdin.buffer.read(n - len(b))
        if not c:
            sys.exit(3)
        b += c
    return b
def frame(ty, payload):
    sys.stdout.buffer.write(struct.pack(">IB", len(payload) + 1, ty) + payload)
    sys.stdout.buffer.flush()
n = struct.unpack(">I", rd(4))[0]
body = rd(n)
open(OUT + "/pid", "w").write(str(os.getpid()))
open(OUT + "/request.json", "wb").write(body[1:])
scn = json.load(open(OUT + "/scn.json"))
for i, step in enumerate(scn["steps"]):
    if "wait_file" in step:
        while not os.path.exists(OUT + "/" + step["wait_file"]):
            time.sleep(0.02)
        continue
    frame(1, json.dumps(step["send"]).encode())
    raw = rd(struct.unpack(">I", rd(4))[0])
    ty, payload = raw[0], raw[1:]
    jl = struct.unpack(">I", payload[:4])[0]
    fields = json.loads(payload[4:4 + jl])
    tail = payload[4 + jl:]
    with open(OUT + "/answers.jsonl", "a") as f:
        f.write(json.dumps({"ty": ty, "fields": fields, "tail_len": len(tail), "tail_sha": hashlib.sha256(tail).hexdigest()}) + "\n")
    if tail:
        open(OUT + "/tail." + str(len(open(OUT + "/answers.jsonl").read().splitlines())), "wb").write(tail)
frame(3, json.dumps({"ok": True, "output_b64": "", "status": None, "code": None, "detail": None}).encode())
"#;

struct Rig {
    _dir: tempfile::TempDir,
    child_dir: tempfile::TempDir,
    out: PathBuf,
    root: PathBuf,
    store: Arc<FsStore>,
    pe: ProcessExecutor,
    fp: Fingerprint,
    engine: wasmtime::Engine,
    fault: Option<Arc<FaultStore>>,
}

fn cache_cfg(dir: &Path) -> CompileCacheConfig {
    let root = dir.join("cc").to_string_lossy().into_owned();
    CompileCacheConfig::resolve(move |k| (k == "RESTACT_COMPILE_CACHE_DIR").then(|| root.clone()))
        .expect("not fatal")
        .expect("enabled")
}

impl Rig {
    fn new(slots: usize) -> Rig {
        Rig::build(slots, true, None)
    }

    fn build(slots: usize, cache: bool, ceiling: Option<u64>) -> Rig {
        Rig::build_over(slots, cache, ceiling, false, 2)
    }

    /// A parent whose compile CPU limit is `cpu_seconds`.
    fn with_cpu(cpu_seconds: u32) -> Rig {
        Rig::build_over(1, true, None, false, cpu_seconds)
    }

    /// The parent's executor reads blobs through a [`FaultStore`] over the real one.
    fn faulty() -> Rig {
        Rig::build_over(1, true, None, true, 2)
    }

    fn build_over(slots: usize, cache: bool, ceiling: Option<u64>, faulty: bool, cpu_seconds: u32) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let child_dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir_all(&out).unwrap();
        let store = Arc::new(FsStore::open(fs_store_root(dir.path())).unwrap());
        let fault = faulty.then(|| FaultStore::new(store.clone()));
        let seen: Arc<dyn Store> = match &fault {
            Some(f) => f.clone(),
            None => store.clone(),
        };
        let mut inner = WasmtimeExecutor::new_with_compile_cache(seen, cache.then(|| cache_cfg(dir.path()))).unwrap();
        let child = ChildConfig::new(stub_exe(child_dir.path()))
            .memory_mb(128)
            .cpu_seconds(cpu_seconds)
            .deadline(Duration::from_secs(120));
        inner.set_compile_mode(crate::compile_child::CompileMode::Child(child));
        inner.set_compile_scheduler(crate::compile_cache::sched::Scheduler::new(slots, cpu_seconds));
        if let Some(c) = ceiling {
            inner.set_charge_ceiling(c);
        }
        crate::tests::test_support::register_stub_route(&inner, "any:thing");
        let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        let worker = dir.path().join("worker.py");
        script(&worker, &WORKER.replace("@OUT@", &out.to_string_lossy()));
        pe.set_exe(worker);
        pe.set_worker_timeout_ms(60_000);
        // The child's own engine settings, so its fingerprint is the cache's.
        let engine = crate::compile_child::child_engine(false).expect("engine");
        let fp = Fingerprint::of(&engine);
        Rig { root: dir.path().join("cc"), _dir: dir, child_dir, out, store, pe, fp, engine, fault }
    }

    fn spawned(&self) -> usize {
        read_lines(&self.child_dir.path().join("COUNT"))
    }

    fn flag(&self, name: &str, body: &str) {
        std::fs::write(self.child_dir.path().join(name), body).unwrap();
    }

    /// Put `bytes` in the store and give back its sha.
    fn blob(&self, bytes: &[u8]) -> String {
        let sha = crate::store::sha256_hex(bytes);
        self.store.put_blob(&sha, bytes).unwrap();
        sha
    }

    fn fp_hex(&self) -> String {
        self.fp.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
    }

    fn query(&self, id: usize, sha: &str) -> Value {
        json!({"id": id, "kind": "artifact", "sha": sha, "fp": self.fp_hex(), "left_ms": 60_000})
    }

    fn scenario(&self, steps: Vec<Value>) {
        std::fs::write(self.out.join("scn.json"), json!({"steps": steps}).to_string()).unwrap();
    }

    fn sends(&self, queries: Vec<Value>) {
        self.scenario(queries.into_iter().map(|q| json!({"send": q})).collect());
    }

    fn invoke(&self, subject: &str) -> Result<Vec<u8>, crate::wasm_exec::InvokeError> {
        let p = Principal { subject: Some(subject.to_string()), ..Principal::anonymous() };
        self.pe.invoke("any:thing", Some(VerbKind::Action), &p, Vec::new())
    }

    fn answers(&self) -> Vec<Value> {
        std::fs::read_to_string(self.out.join("answers.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn tail(&self, n: usize) -> Vec<u8> {
        std::fs::read(self.out.join(format!("tail.{n}"))).unwrap_or_default()
    }

    fn request(&self) -> Value {
        let raw = std::fs::read(self.out.join("request.json")).expect("the worker captured its request frame");
        serde_json::from_slice(&raw).unwrap()
    }

    /// K, the cache key the parent alone holds.
    fn k(&self) -> Vec<u8> {
        std::fs::read(self.root.join("key")).expect("the cache key file")
    }

    fn entry_path(&self, sha: &str) -> PathBuf {
        self.root.join("v1").join(self.fp.prefix()).join(format!("{sha}.cwasm"))
    }

    fn opens(&self, key: &[u8], bytes: &[u8], entry: &[u8]) -> Result<(), Error> {
        let key = CacheKey::from_bytes(key).unwrap();
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        open(&self.engine, &key, &self.fp, &digest, entry, |_, _| Ok::<_, String>(())).map(|_| ())
    }

    /// The K_b the request frame handed the worker.
    fn boot_key(&self) -> Vec<u8> {
        let b64 =
            self.request()["artifact_key_b64"].as_str().expect("the request carries `artifact_key_b64`").to_string();
        base64::engine::general_purpose::STANDARD.decode(b64).unwrap()
    }
}

fn is_failed(a: &Value) -> bool {
    a["fields"]["ok"] == json!(true) && a["fields"]["outcome"] == json!("failed")
}

// ------------------------------------------------------------------------------------------ K_b on the wire

fn the_request_hands_the_worker_the_boot_key_and_never_the_cache_key() {
    let r = Rig::new(1);
    r.scenario(vec![]);
    r.invoke("alice").expect("a worker that asks nothing replies");
    let req = r.request();
    let kb = r.boot_key();
    assert_eq!(kb.len(), 32, "K_b is 32 bytes");
    let k = r.k();
    assert_ne!(kb, k, "the worker's key is not the cache key");
    let raw = std::fs::read(r.out.join("request.json")).unwrap();
    let k_b64 = base64::engine::general_purpose::STANDARD.encode(&k);
    assert!(!String::from_utf8_lossy(&raw).contains(&k_b64), "the cache key K is nowhere in the request");
    assert!(req.get("compile_cache_key_b64").is_none(), "the cache key member is gone: {req}");
    // Per exchange the same boot key is handed again: it is per boot, not per request.
    let first = kb;
    std::fs::remove_file(r.out.join("request.json")).unwrap();
    r.invoke("bob").unwrap();
    assert_eq!(r.boot_key(), first, "K_b is drawn once per boot");
}

fn the_request_carries_the_artifact_answer_cap() {
    let r = Rig::new(1);
    r.scenario(vec![]);
    r.invoke("alice").unwrap();
    let cap = r.request()["artifact_answer_cap"].as_u64().expect("the request carries `artifact_answer_cap`");
    // One entry at its largest, plus the answer's JSON head (ADR-0177 D9).
    let want = crate::compile_cache::MAX_ENTRY_BYTES
        + crate::compile_child::ENTRY_OVERHEAD
        + crate::compile_cache::artifact::ANSWER_HEAD_MAX as u64;
    assert_eq!(cap, want, "the cap is max entry + entry overhead + answer head");
}

fn without_a_compile_cache_a_worker_is_handed_no_boot_key() {
    let r = Rig::build(1, false, None);
    r.scenario(vec![]);
    r.invoke("alice").unwrap();
    let req = r.request();
    assert!(req.get("artifact_key_b64").is_none_or(Value::is_null), "no cache, no artifact server, no K_b: {req}");
    assert_eq!(req["artifact_answer_cap"].as_u64(), Some(0), "no server, no answers: {req}");
}

// ------------------------------------------------------------------------------------------ hit and miss

fn an_artifact_ask_is_answered_with_boot_key_bytes_the_worker_can_open() {
    let r = Rig::new(2);
    let bytes = wat_unique(300);
    let sha = r.blob(&bytes);
    r.sends(vec![r.query(1, &sha), r.query(2, &sha)]);
    r.invoke("alice").expect("the exchange completes");
    let a = r.answers();
    assert_eq!(a.len(), 2, "both asks were answered: {a:?}");
    for (i, ans) in a.iter().enumerate() {
        assert_eq!(ans["fields"]["ok"], json!(true), "ask {i}: {ans}");
        assert_eq!(ans["fields"]["outcome"], json!("entry"), "ask {i}: {ans}");
        assert!(ans["tail_len"].as_u64().unwrap() > 0, "ask {i} carries the entry as its tail: {ans}");
        let entry = r.tail(i + 1);
        assert_eq!(
            r.opens(&r.boot_key(), &bytes, &entry),
            Ok(()),
            "ask {i}: the entry opens under the K_b the request carried"
        );
        assert_eq!(r.opens(&r.k(), &bytes, &entry), Err(Error::Tag), "ask {i}: and never under K");
    }
    assert_eq!(r.spawned(), 1, "one compile for two asks: the second is a hit");
    let on_disk = std::fs::read(r.entry_path(&sha)).expect("the parent stored the entry");
    assert_eq!(r.opens(&r.k(), &bytes, &on_disk), Ok(()), "stored under K");
}

// ------------------------------------------------------------------------------------------ protocol faults

fn a_malformed_query_is_a_protocol_fault_decided_before_any_compile() {
    let r = Rig::new(1);
    let bytes = wat_unique(301);
    let sha = r.blob(&bytes);
    let good_fp = r.fp_hex();
    let mut wrong_fp = good_fp.clone();
    wrong_fp.replace_range(..1, if good_fp.starts_with('0') { "1" } else { "0" });
    let q = |sha: Value, fp: Value| json!({"kind": "artifact", "sha": sha, "fp": fp, "left_ms": 60_000});
    let bad = vec![
        ("a 63-digit sha", q(json!(&sha[..63]), json!(good_fp))),
        ("a 65-digit sha", q(json!(format!("{sha}0")), json!(good_fp))),
        ("an upper-case sha", q(json!(sha.to_uppercase()), json!(good_fp))),
        ("a non-hex sha", q(json!("g".repeat(64)), json!(good_fp))),
        ("an empty sha", q(json!(""), json!(good_fp))),
        ("a numeric sha", q(json!(7), json!(good_fp))),
        ("no sha", json!({"kind": "artifact", "fp": good_fp, "left_ms": 60_000})),
        ("no fp", json!({"kind": "artifact", "sha": sha, "left_ms": 60_000})),
        ("a numeric fp", q(json!(&sha), json!(7))),
        ("a short fp", q(json!(&sha), json!(&good_fp[..16]))),
        ("a fp that is not the parent's", q(json!(&sha), json!(wrong_fp))),
    ];
    let n = bad.len();
    r.sends(
        bad.into_iter()
            .enumerate()
            .map(|(i, (_, mut q))| {
                q["id"] = json!(i + 1);
                q
            })
            .collect(),
    );
    r.invoke("alice").expect("a fault is an answer, the exchange goes on");
    let a = r.answers();
    assert_eq!(a.len(), n, "every query was answered: {a:?}");
    for (i, ans) in a.iter().enumerate() {
        assert_eq!(ans["fields"]["ok"], json!(false), "query {i} is a protocol fault: {ans}");
        assert_eq!(ans["fields"]["code"], json!("internal"), "query {i}: {ans}");
        assert_eq!(ans["tail_len"], json!(0), "query {i}");
    }
    assert_eq!(r.spawned(), 0, "no fault reached the compile child");
    assert!(!r.entry_path(&sha).exists(), "and none stored an entry");
}

fn a_query_without_a_well_formed_left_ms_is_a_protocol_fault() {
    let r = Rig::new(1);
    let sha = r.blob(&wat_unique(303));
    let bad = [
        ("missing", None),
        ("a string", Some(json!("60000"))),
        ("negative", Some(json!(-1))),
        ("fractional", Some(json!(1.5))),
        ("null", Some(Value::Null)),
    ];
    let queries = bad
        .iter()
        .enumerate()
        .map(|(i, (_, left))| {
            let mut q = r.query(i + 1, &sha);
            match left {
                Some(v) => q["left_ms"] = v.clone(),
                None => {
                    q.as_object_mut().unwrap().remove("left_ms");
                }
            }
            q
        })
        .collect();
    r.sends(queries);
    r.invoke("alice").expect("a fault is an answer, the exchange goes on");
    let a = r.answers();
    assert_eq!(a.len(), bad.len(), "every query was answered: {a:?}");
    for ((what, _), ans) in bad.iter().zip(&a) {
        assert_eq!(ans["fields"]["ok"], json!(false), "left_ms {what} is a protocol fault: {ans}");
        assert_eq!(ans["fields"]["code"], json!("internal"), "left_ms {what}: {ans}");
    }
    assert_eq!(r.spawned(), 0, "no fault reached the compile child");
}

/// Holds the parent's one slot, lets the fake worker ask, and returns how long the ask waited and its answer. A wait
/// past `give_up` frees the slot, so a parent that waits too long still ends the cell.
fn ask_with_the_slot_held(r: Rig, left_ms: u64, deadline: Option<Duration>, give_up: Duration) -> (Duration, Value) {
    let sha = r.blob(&wat_unique(304));
    let mut q = r.query(1, &sha);
    q["left_ms"] = json!(left_ms);
    r.sends(vec![q]);
    let sched = r.pe.compile_scheduler().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let mut lease = Some(rt.block_on(sched.acquire_lazy(None)).expect("the free slot"));
    let r = Arc::new(r);
    let run = {
        let r = r.clone();
        std::thread::spawn(move || {
            let deadline = deadline.map(|d| Instant::now() + d);
            crate::wasm_exec::with_request_deadline(deadline, || r.invoke("alice")).expect("the exchange completes")
        })
    };
    let (mut first, mut last) = (None, None);
    while !run.is_finished() {
        if sched.priority_waiters() > 0 {
            let now = Instant::now();
            last = Some(now);
            if now - *first.get_or_insert(now) > give_up {
                lease.take();
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    run.join().unwrap();
    let waited = match (first, last) {
        (Some(a), Some(b)) => b - a,
        _ => Duration::ZERO,
    };
    let mut answers = r.answers();
    assert_eq!(answers.len(), 1, "{answers:?}");
    (waited, answers.remove(0))
}

fn the_parent_waits_by_the_workers_time_left_when_it_is_the_smaller() {
    let (waited, a) = ask_with_the_slot_held(Rig::with_cpu(30), 4_000, None, Duration::from_secs(10));
    assert!(
        waited >= Duration::from_millis(1500) && waited < Duration::from_millis(3500),
        "about half of the worker's 4 s, got {waited:?}: {a}"
    );
    assert_eq!(a["fields"]["class"], json!("busy"), "{a}");
}

/// The parent's own deadline still bounds a worker that claims more time, without an overflow.
fn the_parent_waits_by_its_own_deadline_when_it_is_the_smaller() {
    let (waited, a) =
        ask_with_the_slot_held(Rig::with_cpu(30), u64::MAX, Some(Duration::from_secs(8)), Duration::from_secs(20));
    assert!(
        waited >= Duration::from_secs(2) && waited < Duration::from_secs(8),
        "about half of the parent's 8 s, got {waited:?}: {a}"
    );
    assert_eq!(a["fields"]["class"], json!("busy"), "{a}");
}

fn a_fingerprint_mismatch_fails_internal_and_logs_both_prints() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let r = Rig::new(1);
    let sha = r.blob(&wat_unique(302));
    let theirs = "ab".repeat(32);
    let mut q = r.query(1, &sha);
    q["fp"] = json!(theirs);
    r.sends(vec![q]);
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    r.invoke("alice").unwrap();
    let a = r.answers();
    assert_eq!(
        (a[0]["fields"]["ok"].clone(), a[0]["fields"]["code"].clone()),
        (json!(false), json!("internal")),
        "{a:?}"
    );
    let (mine, theirs8) = (r.fp.prefix(), &theirs[..16]);
    let logged = layer.events().into_iter().any(|e| {
        let all = e.fields.values().cloned().collect::<Vec<_>>().join(" ");
        e.level == "WARN" && all.contains(&mine) && all.contains(theirs8)
    });
    assert!(logged, "one warn line names the parent's print {mine} and the worker's {theirs8}: {:?}", layer.events());
    assert_eq!(r.spawned(), 0, "no compile for a mismatched engine");
}

// ------------------------------------------------------------------------------------------ outcomes

fn a_missing_blob_answers_missing_not_failed_and_compiles_nothing() {
    let r = Rig::new(1);
    let sha = crate::store::sha256_hex(&wat_unique(303));
    r.sends(vec![r.query(1, &sha)]);
    r.invoke("alice").unwrap();
    let a = r.answers();
    assert_eq!(a.len(), 1, "{a:?}");
    assert_eq!(
        (a[0]["fields"]["ok"].clone(), a[0]["fields"]["outcome"].clone()),
        (json!(true), json!("missing")),
        "{a:?}"
    );
    assert_eq!(a[0]["tail_len"], json!(0));
    assert_eq!(r.spawned(), 0);
}

/// One cell per compile outcome that produces no component: ok:true, outcome failed, the class, the parent's own
/// detail (naming no principal) and `retry_after`, no entry, no tail.
fn a_failed_compile_answers_with_the_in_process_status() {
    // (stub child mode, class name, detail check, retry_after check)
    type Cell = (&'static str, &'static str, fn(&str) -> bool, fn(u64) -> bool);
    let cells: [Cell; 4] = [
        ("refused", "refused", |d| d == STORED_DETAIL, |r| r == 0),
        ("abrt", "memory", |d| d == STORED_DETAIL, |r| r == 0),
        ("xcpu", "cpu", |d| d.contains("CPU"), |_| true),
        ("busy", "busy", |d| !d.is_empty(), |r| r == 1),
    ];
    for (i, (mode, class, detail_ok, retry_ok)) in cells.iter().enumerate() {
        let r = Rig::new(1);
        r.flag("mode", mode);
        let sha = r.blob(&wat_unique(310 + i));
        r.sends(vec![r.query(1, &sha)]);
        r.invoke("alice").unwrap_or_else(|e| panic!("[{mode}] the exchange completes: {e:?}"));
        let a = r.answers();
        assert_eq!(a.len(), 1, "[{mode}] {a:?}");
        assert!(is_failed(&a[0]), "[{mode}] ok:true with outcome failed: {a:?}");
        let f = &a[0]["fields"];
        assert_eq!(f["class"], json!(class), "[{mode}] {f}");
        if *mode == "refused" {
            assert!(f.get("charge").is_none(), "[{mode}] a compile-limit refusal carries no charge member: {f}");
        }
        let detail = f["detail"].as_str().unwrap_or_default();
        assert!(detail_ok(detail), "[{mode}] detail {detail:?}");
        assert!(!detail.contains("alice"), "[{mode}] the detail names no principal: {detail:?}");
        assert!(retry_ok(f["retry_after"].as_u64().unwrap_or(u64::MAX)), "[{mode}] retry_after {}", f["retry_after"]);
        assert_eq!(a[0]["tail_len"], json!(0), "[{mode}] a failure carries no entry");
        assert!(!r.entry_path(&sha).exists(), "[{mode}] nothing was stored");
    }
}

fn a_compile_past_the_request_deadline_answers_failed_deadline() {
    let r = Rig::new(1);
    // The child waits for a go file that never comes, so only the request deadline ends the compile.
    r.flag("gate.1", "");
    let sha = r.blob(&wat_unique(320));
    r.sends(vec![r.query(1, &sha)]);
    let t = Instant::now();
    crate::wasm_exec::with_request_deadline(Some(Instant::now() + Duration::from_millis(1500)), || {
        r.invoke("alice").expect("the exchange outlives the compile: the worker timeout is 60 s")
    });
    let a = r.answers();
    assert_eq!(a.len(), 1, "{a:?}");
    assert!(is_failed(&a[0]), "{a:?}");
    assert_eq!(a[0]["fields"]["class"], json!("deadline"), "{a:?}");
    assert!(t.elapsed() < Duration::from_secs(30), "cut at the request deadline, not the worker's: {:?}", t.elapsed());
}

fn a_charge_refusal_is_remembered_so_a_second_ask_spawns_no_child() {
    // A ceiling under any component's charge: the child compiles, the parent refuses the compiled form.
    let r = Rig::build(1, true, Some(1));
    let sha = r.blob(&wat_unique(330));
    r.sends(vec![r.query(1, &sha), r.query(2, &sha)]);
    r.invoke("alice").unwrap();
    // A later exchange asks again too.
    r.invoke("alice").unwrap();
    let a = r.answers();
    assert_eq!(a.len(), 4, "{a:?}");
    for (i, ans) in a.iter().enumerate() {
        assert!(is_failed(ans), "ask {i}: {ans}");
        assert_eq!(ans["fields"]["class"], json!("refused"), "ask {i}");
        assert_eq!(
            ans["fields"]["charge"],
            json!(true),
            "ask {i}: the worker can tell a charge refusal from a compile limit"
        );
        assert_eq!(
            ans["fields"]["detail"].as_str().unwrap_or_default(),
            crate::wasm_exec::component_charge::ceiling_detail(1),
            "ask {i}: the charge detail"
        );
    }
    assert_eq!(r.spawned(), 1, "one compile for four asks: the executor's charge cache answers the rest, a worker cannot make the parent recompile");
    assert!(!r.entry_path(&sha).exists(), "a refused form is never stored");
}

// ------------------------------------------------------------------------------------------ the class and the ring key

/// Ask for `sha`, then (once the entry is gone and the only compile slot is held) ask again. The second ask is a
/// reload, so it queues in the scheduler's ring under the key the parent chose; a first ask would wait for the
/// slot outside the ring. `claims` are members the worker adds to its second query.
fn second_ask_queues_as(claims: Value, subject: &str) -> Vec<String> {
    let r = Rig::new(1);
    let bytes = wat_unique(340);
    let sha = r.blob(&bytes);
    let mut again = r.query(2, &sha);
    for (k, v) in claims.as_object().unwrap() {
        again[k] = v.clone();
    }
    r.scenario(vec![json!({"send": r.query(1, &sha)}), json!({"wait_file": "go"}), json!({"send": again})]);
    let sched = r.pe.compile_scheduler().expect("the parent's compile scheduler");
    let rr = Arc::new(r);
    let run = {
        let (rr, subject) = (rr.clone(), subject.to_string());
        std::thread::spawn(move || rr.invoke(&subject))
    };
    let end = Instant::now() + Duration::from_secs(20);
    while rr.answers().is_empty() {
        assert!(Instant::now() < end, "the first ask was never answered");
        std::thread::sleep(Duration::from_millis(20));
    }
    // The entry is gone, so the next ask must compile; the slot is held, so it waits.
    std::fs::remove_file(rr.entry_path(&sha)).expect("the first ask stored the entry");
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let lease = rt.block_on(sched.acquire_lazy(None)).expect("the free slot");
    std::fs::write(rr.out.join("go"), "").unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    while sched.queued_keys().is_empty() {
        assert!(Instant::now() < end, "the second ask never queued in the ring: the parent did not treat a repeat as a reload (or the intercept did not fire)");
        std::thread::sleep(Duration::from_millis(20));
    }
    let queued = sched.queued_keys();
    drop(lease);
    run.join().unwrap().expect("the exchange completes once the slot frees");
    let a = rr.answers();
    assert_eq!(a.len(), 2, "{a:?}");
    assert_eq!(a[1]["fields"]["ok"], json!(true), "{a:?}");
    assert_eq!(rr.opens(&rr.boot_key(), &bytes, &rr.tail(2)), Ok(()), "the reload's answer opens under K_b");
    queued
}

fn a_second_ask_in_one_exchange_is_a_reload() {
    // The worker claims a first load; the parent derived the class from the exchange, so it queues in the ring.
    let queued = second_ask_queues_as(json!({"class": "first", "reload": false}), "alice");
    assert_eq!(queued, vec!["alice".to_string()]);
}

fn a_reload_takes_the_requests_principals_ring_turn_whatever_the_query_names() {
    let queued = second_ask_queues_as(
        json!({"principal": "mallory", "subject": "mallory", "ring_key": "mallory", "key": "mallory"}),
        "alice",
    );
    assert_eq!(
        queued,
        vec!["alice".to_string()],
        "the ring key is `pre_cache::ring_key(load_key_of(principal))`, never a member of the query"
    );
}

fn a_first_ask_cannot_claim_the_reload_class() {
    // One ask, entry absent, slot held: a first load waits for the slot outside the ring even if it claims a reload.
    let r = Rig::new(1);
    let sha = r.blob(&wat_unique(341));
    let mut q = r.query(1, &sha);
    q["class"] = json!("reload");
    q["reload"] = json!(true);
    r.sends(vec![q]);
    let sched = r.pe.compile_scheduler().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let lease = rt.block_on(sched.acquire_lazy(None)).expect("the free slot");
    let rr = Arc::new(r);
    let run = {
        let rr = rr.clone();
        std::thread::spawn(move || rr.invoke("alice"))
    };
    // Positive evidence the ask is waiting for the slot in the priority class, not just slow to start.
    let end = Instant::now() + Duration::from_secs(20);
    while sched.priority_waiters() == 0 {
        assert!(Instant::now() < end, "the first ask never waited in the priority class (the intercept did not fire)");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(sched.priority_waiters(), 1);
    assert!(
        sched.queued_keys().is_empty(),
        "a first ask takes its own turn, not a ring turn: {:?}",
        sched.queued_keys()
    );
    drop(lease);
    run.join().unwrap().expect("the first ask compiles once the slot frees");
    assert_eq!(rr.answers().len(), 1);
}

// ------------------------------------------------------------------------------------------ the count

fn the_257th_artifact_query_fails_internal_and_reaps_the_worker() {
    let r = Rig::new(1);
    // A fault each: cheap to answer, and every one is charged to the per-kind count.
    let qs = (1..=257).map(|i| json!({"id": i, "kind": "artifact", "sha": "x", "fp": r.fp_hex()})).collect();
    r.sends(qs);
    let t = Instant::now();
    let err = r.invoke("alice").expect_err("the 257th query ends the exchange");
    assert!(
        matches!(&err, crate::wasm_exec::InvokeError::Remote { status: 500, code, .. } if code == "internal"),
        "{err:?}"
    );
    assert_eq!(r.answers().len(), 256, "256 queries were answered, the 257th was not");
    assert!(t.elapsed() < Duration::from_secs(30), "{:?}", t.elapsed());
    let pid: u32 = std::fs::read_to_string(r.out.join("pid")).unwrap().trim().parse().unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while Path::new(&format!("/proc/{pid}")).exists() {
        assert!(Instant::now() < end, "the worker {pid} was not reaped");
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ------------------------------------------------------------------------------------------ the memo

fn a_pinned_runner_is_served_from_the_memo_after_its_file_is_gone() {
    let r = Rig::new(1);
    let bytes = wat_unique(350);
    let sha = r.blob(&bytes);
    // Seed the entry through one exchange, then pin it the way a runner is pinned.
    r.sends(vec![r.query(1, &sha)]);
    r.invoke("alice").unwrap();
    r.pe.pin_runner(&sha);
    // The ask that follows memoizes; the file is then removed and later asks, from another principal, still answer.
    r.sends(vec![r.query(1, &sha)]);
    r.invoke("alice").unwrap();
    std::fs::remove_file(r.entry_path(&sha)).unwrap();
    r.sends(vec![r.query(1, &sha)]);
    r.invoke("bob").unwrap();
    let a = r.answers();
    assert_eq!(a.len(), 3, "{a:?}");
    assert_eq!(a[2]["fields"]["ok"], json!(true), "{a:?}");
    assert_eq!(a[2]["fields"]["outcome"], json!("entry"), "{a:?}");
    assert_eq!(a[1]["tail_sha"], a[2]["tail_sha"], "the same K_b bytes");
    assert_eq!(r.spawned(), 1, "only the first ask compiled: the memo served the last with the file gone");
}

fn a_hung_compile_without_a_request_deadline_ends_at_the_exchange_deadline() {
    let mut r = Rig::new(1);
    r.pe.set_worker_timeout_ms(3_000);
    // The child hangs until released; its own deadline is 120 s, so only the exchange's deadline can end this.
    r.flag("gate.1", "");
    let sha = r.blob(&wat_unique(360));
    r.sends(vec![r.query(1, &sha)]);
    let t = Instant::now();
    let res = r.invoke("alice");
    let took = t.elapsed();
    std::fs::write(r.child_dir.path().join("go.1"), "").unwrap();
    assert!(took < Duration::from_secs(20), "ended at the exchange deadline, not the compile child's own: {took:?}");
    match res {
        Err(crate::wasm_exec::InvokeError::Timeout) => {}
        Ok(_) => {
            let a = r.answers();
            assert!(is_failed(&a[0]) && a[0]["fields"]["class"] == json!("deadline"), "{a:?}");
        }
        Err(e) => panic!("a timeout or a deadline answer, got {e:?}"),
    }
}

/// A valid component padded with a trailing custom section to exactly `total` bytes.
fn padded_to(base: &[u8], total: usize) -> Vec<u8> {
    // id 0, a 4-byte (non-minimal) size, a one-byte name, then the padding.
    let size = total - base.len() - 5;
    let mut out = base.to_vec();
    out.push(0);
    out.extend([
        0x80 | (size & 0x7f) as u8,
        0x80 | ((size >> 7) & 0x7f) as u8,
        0x80 | ((size >> 14) & 0x7f) as u8,
        ((size >> 21) & 0x7f) as u8,
    ]);
    out.extend([1, b'x']);
    out.resize(total, 0);
    assert_eq!(out.len(), total);
    out
}

/// The parent's miss-path blob read is bounded by the cap a component upload is held to (`MAX_MODULE_BYTES`,
/// lib.rs, enforced at deploy in management.rs): a larger blob is refused from its size, before it is read.
fn an_oversized_blob_is_refused_before_it_is_read() {
    let cap = crate::MAX_MODULE_BYTES;
    let r = Rig::new(1);
    // A sparse file one GiB long under a name no content hashes to: a read would be slow and then miss on the
    // content address, so `failed`/`refused` can only come from the size check.
    let sha = crate::store::sha256_hex(b"an oversized blob");
    let path = crate::store::fs_store_root(r._dir.path()).join("blobs").join(format!("{sha}.wasm"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let f = std::fs::File::create(&path).unwrap();
    f.set_len(1 << 30).unwrap();
    drop(f);
    assert!(
        std::fs::metadata(&path).unwrap().len() > cap as u64,
        "the planted blob is over the cap (the blob path is the store's)"
    );
    r.sends(vec![r.query(1, &sha)]);
    let t = Instant::now();
    r.invoke("alice").unwrap();
    let a = r.answers();
    assert_eq!(a.len(), 1, "{a:?}");
    assert!(is_failed(&a[0]), "ok:true with outcome failed: {a:?}");
    assert_eq!(a[0]["fields"]["class"], json!("refused"), "{a:?}");
    let detail = a[0]["fields"]["detail"].as_str().unwrap_or_default();
    assert!(
        !detail.is_empty() && !detail.contains("alice") && !detail.contains(&sha),
        "a fixed detail naming no principal or path: {detail:?}"
    );
    assert_eq!(a[0]["tail_len"], json!(0));
    assert_eq!(r.spawned(), 0, "no compile child");
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
}

fn a_blob_exactly_at_the_cap_is_still_compiled_and_served() {
    let cap = crate::MAX_MODULE_BYTES;
    let r = Rig::new(1);
    let bytes = padded_to(&wat_unique(370), cap);
    let sha = r.blob(&bytes);
    r.sends(vec![r.query(1, &sha)]);
    r.invoke("alice").unwrap();
    let a = r.answers();
    assert_eq!(
        a[0]["fields"]["outcome"],
        json!("entry"),
        "a blob of exactly {cap} bytes is served: {}",
        a[0]["fields"]
    );
    assert_eq!(r.opens(&r.boot_key(), &bytes, &r.tail(1)), Ok(()));
    assert_eq!(r.spawned(), 1);
}

/// A store whose blob read fails answers `missing` (the worker maps it like the in-process `Trap` for an unreadable
/// blob), compiles nothing, and the operator sees one warn.
fn a_blob_read_error_answers_missing_and_logs_one_warn() {
    use tracing_subscriber::layer::SubscriberExt as _;
    let r = Rig::faulty();
    let bytes = wat_unique(340);
    let sha = r.blob(&bytes);
    let fault = r.fault.as_ref().expect("the faulty rig");
    fault.fail_get_blob(&sha);
    r.sends(vec![r.query(1, &sha)]);
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    r.invoke("alice").expect("a read error is an answer, the exchange goes on");
    assert!(fault.injected() > 0, "the armed read error fired, so this cell is not vacuous");
    let a = r.answers();
    assert_eq!(a.len(), 1, "{a:?}");
    assert_eq!(
        (a[0]["fields"]["ok"].clone(), a[0]["fields"]["outcome"].clone()),
        (json!(true), json!("missing")),
        "{a:?}"
    );
    assert_eq!(a[0]["tail_len"], json!(0));
    assert_eq!(r.spawned(), 0, "nothing compiled");
    assert!(!r.entry_path(&sha).exists(), "nothing stored");
    let warns: Vec<_> = layer
        .events()
        .into_iter()
        .filter(|e| e.level == "WARN" && e.fields.values().any(|v| v.contains("could not be read")))
        .collect();
    assert_eq!(warns.len(), 1, "one warn names the unreadable blob: {:?}", layer.events());
    assert!(!warns[0].fields.values().any(|v| v.contains("alice")), "and names no principal: {warns:?}");
}

/// The component goes away between the parent's first read and the grant of the slot it waits for.
fn a_component_gone_while_the_parent_waits_answers_missing_and_leaves_nothing() {
    use crate::tests::compile_lazy_tests::{
        assert_every_first_use_place_is_free, break_blob, remove_blob, replace_blob,
    };
    for (what, fault) in
        [("removed", remove_blob as fn(&FaultStore, &str)), ("replaced", replace_blob), ("unreadable", break_blob)]
    {
        let r = Rig::build_over(1, true, None, true, 30);
        let sha = r.blob(&wat_unique(341));
        let fs = r.fault.clone().expect("the faulty rig");
        let sched = r.pe.compile_scheduler().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let lease = rt.block_on(sched.acquire_lazy(None)).expect("the free slot");
        r.sends(vec![r.query(1, &sha)]);
        std::thread::scope(|s| {
            let run = s.spawn(|| r.invoke("alice").expect("the exchange completes"));
            let end = Instant::now() + Duration::from_secs(60);
            while sched.priority_waiters() == 0 {
                assert!(!run.is_finished() && Instant::now() < end, "[{what}] the parent never waited for a slot");
                std::thread::sleep(Duration::from_millis(10));
            }
            fault(&fs, &sha);
            drop(lease);
            run.join().unwrap();
        });
        assert!(fs.injected() > 0, "[{what}] the fault never reached a read");
        let a = r.answers();
        assert_eq!(a.len(), 1, "[{what}] {a:?}");
        assert_eq!(
            (a[0]["fields"]["ok"].clone(), a[0]["fields"]["outcome"].clone()),
            (json!(true), json!("missing")),
            "[{what}] {a:?}"
        );
        assert_eq!(a[0]["tail_len"], json!(0), "[{what}]");
        assert_eq!(r.spawned(), 0, "[{what}] nothing is compiled");
        assert!(!r.entry_path(&sha).exists(), "[{what}] nothing is stored");
        assert_eq!((sched.running(), sched.priority_waiters()), (0, 0), "[{what}] the slot is free");
        rt.block_on(assert_every_first_use_place_is_free(&sched));

        fs.heal();
        r.invoke("alice").expect("the exchange completes");
        let a = r.answers();
        assert_eq!(a.len(), 2, "[{what}] {a:?}");
        assert_eq!(a[1]["fields"]["outcome"], json!("entry"), "[{what}] restored, the next ask succeeds: {a:?}");
        assert_eq!(r.spawned(), 1, "[{what}]");
    }
}

#[test]
fn process_artifact_gone_while_waiting_cases() {
    crate::tests::test_support::run_cases!(a_component_gone_while_the_parent_waits_answers_missing_and_leaves_nothing);
}

#[test]
fn process_artifact_boot_key_cap_and_query_protocol_cases() {
    crate::tests::test_support::run_cases!(
        the_request_hands_the_worker_the_boot_key_and_never_the_cache_key,
        the_request_carries_the_artifact_answer_cap,
        without_a_compile_cache_a_worker_is_handed_no_boot_key,
        an_artifact_ask_is_answered_with_boot_key_bytes_the_worker_can_open,
        a_malformed_query_is_a_protocol_fault_decided_before_any_compile,
        a_fingerprint_mismatch_fails_internal_and_logs_both_prints,
        a_query_without_a_well_formed_left_ms_is_a_protocol_fault,
    );
}

#[test]
fn process_artifact_time_left_cases() {
    crate::tests::test_support::run_cases!(
        the_parent_waits_by_the_workers_time_left_when_it_is_the_smaller,
        the_parent_waits_by_its_own_deadline_when_it_is_the_smaller,
    );
}

#[test]
fn process_artifact_missing_compile_deadline_and_charge_cases() {
    crate::tests::test_support::run_cases!(
        a_missing_blob_answers_missing_not_failed_and_compiles_nothing,
        a_failed_compile_answers_with_the_in_process_status,
        a_compile_past_the_request_deadline_answers_failed_deadline,
        a_charge_refusal_is_remembered_so_a_second_ask_spawns_no_child,
    );
}

#[test]
fn process_artifact_reload_ring_and_query_limit_cases() {
    crate::tests::test_support::run_cases!(
        a_second_ask_in_one_exchange_is_a_reload,
        a_reload_takes_the_requests_principals_ring_turn_whatever_the_query_names,
        a_first_ask_cannot_claim_the_reload_class,
        the_257th_artifact_query_fails_internal_and_reaps_the_worker,
        a_pinned_runner_is_served_from_the_memo_after_its_file_is_gone,
    );
}

#[test]
fn process_artifact_exchange_deadline_and_blob_bounds_cases() {
    crate::tests::test_support::run_cases!(
        a_hung_compile_without_a_request_deadline_ends_at_the_exchange_deadline,
        an_oversized_blob_is_refused_before_it_is_read,
        a_blob_exactly_at_the_cap_is_still_compiled_and_served,
        a_blob_read_error_answers_missing_and_logs_one_warn,
    );
}
