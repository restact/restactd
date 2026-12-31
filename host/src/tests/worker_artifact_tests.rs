//! The worker's side of the artifact query (ADR-0180 D2, D3): an isolation worker holds no compile-cache key.
//! It asks the parent for a component's entry, opens it under the per-boot key K_b, charges its own cache to the
//! request's principal like an in-process load, and never reads the blob or compiles.
//!
//! The executor is built as the worker builds it, with an artifact channel instead of a compile cache. The seam
//! the implementation provides, in `wasm_exec.rs`:
//!
//! ```text
//! pub(crate) type ArtifactAsk = dyn Fn(&str, &Fingerprint) -> Result<frames::DecodedAnswer, frames::FrameError> + Send + Sync;
//! WasmtimeExecutor::set_artifact_channel(&mut self, boot_key: CacheKey, ask: Arc<ArtifactAsk>)
//! ```
//!
//! `ask(sha, fp)` is what the worker sends as `{kind: "artifact", sha, fp, left_ms}` (`fp` is its engine's fingerprint,
//! `left_ms` its time left, which the closure adds);
//! the production closure is `frames::ask` over stdio. A channel error is the worker's exit, not a verb error;
//! the one cell whose stand-in returns one checks the executor still fails cleanly. With the channel set, `pre_for_sha_linked` takes neither the compile child path
//! nor the in-process one, and `compile()` and deploys answer an error.
//!
//! Run with `cargo test -p restactd --lib worker_artifact`.
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly (ADR-0119 D1 pins production code)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::tests::BlobUnbounded;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use restact_cwasm::{seal, CacheKey, Fingerprint};
use serde_json::json;
use sha2::{Digest, Sha256};
use wasmtime::component::Component;

use crate::auth::Principal;
use crate::compile_cache::sched::Scheduler;
use crate::compile_child::{ChildConfig, CompileMode};
use crate::frames::{DecodedAnswer, FrameError, Tail};
use crate::store::{MemStore, Store};
use crate::tests::compile_deploy_tests::wat_unique;
use crate::tests::compile_lazy_tests::stub_exe;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::wasi_wall_tests::wait_opts;
use crate::wasm_exec::component_charge::CensusPolicy;
use crate::wasm_exec::{DeployOptions, InvokeError, Limits, VerbKind, WasmtimeExecutor};

type Ask = dyn Fn(&str, &Fingerprint) -> Result<DecodedAnswer, FrameError> + Send + Sync;

fn key(n: u8) -> CacheKey {
    CacheKey::from_bytes(&[n; 32]).unwrap()
}

/// K, the cache key the worker must never hold; K_b, the one it is handed.
const K: u8 = 1;
const K_B: u8 = 2;

fn digest_of(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// The entry for `bytes` sealed under `key`, as the parent's compile child and `reseal` leave it.
fn sealed(bytes: &[u8], key: &CacheKey) -> Vec<u8> {
    let engine = crate::compile_child::child_engine(false).expect("engine");
    let comp = Component::new(&engine, bytes).expect("component");
    seal(key, &Fingerprint::of(&engine), &digest_of(bytes), &comp, |a| {
        CensusPolicy::default().check_artifact(a).map(|c| c.encode())
    })
    .expect("seal")
}

fn entry_answer(entry: Vec<u8>) -> DecodedAnswer {
    DecodedAnswer::Ok { id: 1, fields: json!({"id": 1, "ok": true, "outcome": "entry"}), tail: entry.into() }
}

fn failed_answer(class: &str, detail: &str, retry_after: u64, charge: bool) -> DecodedAnswer {
    let mut f =
        json!({"id": 1, "ok": true, "outcome": "failed", "class": class, "detail": detail, "retry_after": retry_after});
    if charge {
        f["charge"] = true.into();
    }
    DecodedAnswer::Ok { id: 1, fields: f, tail: Tail::default() }
}

fn missing_answer() -> DecodedAnswer {
    DecodedAnswer::Ok { id: 1, fields: json!({"id": 1, "ok": true, "outcome": "missing"}), tail: Tail::default() }
}

fn opts() -> DeployOptions {
    DeployOptions { limits: Limits { wall_clock_ms: 60_000, ..Limits::default() }, ..wait_opts() }
}

/// A store holding one deployed verb, as a host that restarted over it has: nothing compiled in this process.
struct Seed {
    store: Arc<dyn Store>,
    route: String,
    bytes: Vec<u8>,
}

impl Seed {
    fn new(n: usize) -> Seed {
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let route = format!("wa{}:run", crate::tests::grants_tests::uniq("v").replace('-', ""));
        let bytes = wat_unique(n);
        let exec = WasmtimeExecutor::new_with_compile_cache(store.clone(), None).expect("seed executor");
        exec.deploy(&route, &bytes, opts()).unwrap_or_else(|e| panic!("seed deploy: {e:?}"));
        Seed { store, route, bytes }
    }

    fn sha(&self) -> String {
        crate::store::sha256_hex(&self.bytes)
    }

    /// A worker-built executor over `store`: it asks `ask` for any component it needs and holds K_b.
    fn worker(&self, store: Arc<dyn Store>, ask: Arc<Ask>) -> WasmtimeExecutor {
        let mut e = WasmtimeExecutor::new_with_compile_cache(store, None).expect("worker executor");
        e.set_artifact_channel(key(K_B), ask);
        e
    }

    fn invoke(&self, e: &WasmtimeExecutor, who: Option<&str>) -> Result<Vec<u8>, InvokeError> {
        let p = Principal { subject: who.map(str::to_string), ..Principal::anonymous() };
        e.invoke(&self.route, Some(VerbKind::Action), &p, Vec::new())
    }
}

/// An ask that always answers with `answer()`, counting its calls and recording the fingerprints it was given.
fn answering(
    answer: impl Fn() -> DecodedAnswer + Send + Sync + 'static,
) -> (Arc<Ask>, Arc<AtomicUsize>, Arc<Mutex<Vec<Fingerprint>>>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let fps = Arc::new(Mutex::new(Vec::new()));
    let (c, f) = (calls.clone(), fps.clone());
    let ask: Arc<Ask> = Arc::new(move |_sha: &str, fp: &Fingerprint| {
        c.fetch_add(1, Ordering::SeqCst);
        f.lock().unwrap().push(*fp);
        Ok(answer())
    });
    (ask, calls, fps)
}

fn serving(bytes: &[u8], under: u8) -> (Arc<Ask>, Arc<AtomicUsize>, Arc<Mutex<Vec<Fingerprint>>>) {
    let entry = sealed(bytes, &key(under));
    answering(move || entry_answer(entry.clone()))
}

// ---------------------------------------------------------------------------------------------- B17

#[test]
fn a_worker_reads_no_blob_for_a_component_it_asks_for() {
    let s = Seed::new(1);
    // Control: the in-process path reads the blob, so the counter is live.
    let probe = FaultStore::new(s.store.clone());
    let inproc = WasmtimeExecutor::new_with_compile_cache(probe.clone(), None).unwrap();
    let before = probe.blob_reads();
    s.invoke(&inproc, Some("alice")).expect("in-process control runs the verb");
    assert!(probe.blob_reads() > before, "control: an in-process first use reads the blob");

    let tripwire = FaultStore::new(s.store.clone());
    let (ask, calls, _) = serving(&s.bytes, K_B);
    let w = s.worker(tripwire.clone(), ask);
    let before = tripwire.blob_reads();
    s.invoke(&w, Some("alice")).expect("the verb runs from the parent's answer");
    s.invoke(&w, Some("alice")).expect("and again from memory");
    assert_eq!(tripwire.blob_reads(), before, "a worker never reads a component's blob");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "one ask for two calls: the second is served from the worker's cache");
}

// ---------------------------------------------------------------------------------------------- B15

#[test]
fn a_worker_opens_components_only_under_the_boot_key() {
    let s = Seed::new(2);
    // Control: an entry under K_b runs, so the refusals below are the key's doing.
    let (ask, calls, _) = serving(&s.bytes, K_B);
    s.invoke(&s.worker(s.store.clone(), ask), Some("alice")).expect("a K_b entry opens");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let good = sealed(&s.bytes, &key(K_B));
    let mut flipped_tag = good.clone();
    flipped_tag[8] ^= 1;
    let mut flipped_tail = good.clone();
    *flipped_tail.last_mut().unwrap() ^= 1;
    let other = wat_unique(902);
    let cells: Vec<(&str, Vec<u8>)> = vec![
        ("an entry sealed under the cache key K", sealed(&s.bytes, &key(K))),
        ("a K_b entry with a flipped tag byte", flipped_tag),
        ("a K_b entry with a flipped artifact byte", flipped_tail),
        ("a K_b entry for another component's digest", sealed(&other, &key(K_B))),
        ("an empty tail", Vec::new()),
    ];
    for (what, entry) in cells {
        let (ask, calls, _) = answering(move || entry_answer(entry.clone()));
        let w = s.worker(s.store.clone(), ask);
        match s.invoke(&w, Some("alice")) {
            Err(InvokeError::Internal(_)) => {}
            other => panic!("{what}: expected internal, got {other:?}"),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{what}: the entry was asked for and refused, not skipped");
        assert_eq!(w.loaded_stats().entries, 0, "{what}: nothing was cached from it");
    }
}

// ---------------------------------------------------------------------------------------------- B16

#[test]
fn a_worker_charges_its_own_cache_to_the_requests_principal() {
    let s = Seed::new(3);
    let inproc = WasmtimeExecutor::new_with_compile_cache(s.store.clone(), None).unwrap();
    s.invoke(&inproc, Some("alice")).unwrap();
    let want = inproc.loaded_stats();
    assert!(want.principal_bytes > 0, "control: an in-process load is charged to the principal");

    let (ask, calls, _) = serving(&s.bytes, K_B);
    let w = s.worker(s.store.clone(), ask);
    s.invoke(&w, Some("alice")).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the component came from the parent's answer");
    let got = w.loaded_stats();
    assert_eq!(
        got.principal_bytes, want.principal_bytes,
        "the worker's charge equals the in-process one, to the caller"
    );
    assert_eq!((got.anonymous_bytes, got.host_bytes), (0, 0), "and to no other key class: {got:?}");

    let (ask, _, _) = serving(&s.bytes, K_B);
    let w = s.worker(s.store.clone(), ask);
    s.invoke(&w, None).unwrap();
    let got = w.loaded_stats();
    assert_eq!(
        (got.anonymous_bytes > 0, got.principal_bytes, got.host_bytes),
        (true, 0, 0),
        "an anonymous caller is the anonymous key: {got:?}"
    );
}

// ---------------------------------------------------------------------------------------------- B18

#[test]
fn parent_and_worker_engines_share_a_fingerprint() {
    let s = Seed::new(4);
    let parent = WasmtimeExecutor::new_with_compile_cache(s.store.clone(), None).unwrap();
    let compile_child = Fingerprint::of(&crate::compile_child::child_engine(false).unwrap());
    let (ask, _, fps) = serving(&s.bytes, K_B);
    let w = s.worker(s.store.clone(), ask);
    s.invoke(&w, Some("alice")).unwrap();
    let sent = fps.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "the worker asked once");
    assert_eq!(
        sent[0].as_bytes(),
        parent.engine_fingerprint().as_bytes(),
        "the query carries the print of the parent's engine"
    );
    assert_eq!(sent[0].as_bytes(), compile_child.as_bytes(), "and of the compile child's");
    assert_eq!(sent[0].as_bytes(), w.engine_fingerprint().as_bytes(), "and is the worker engine's own");
}

// ---------------------------------------------------------------------------------------------- never compiles

#[test]
fn a_worker_never_compiles_or_stores_a_component() {
    let s = Seed::new(5);
    let (ask, calls, _) = answering(missing_answer);
    let w = s.worker(s.store.clone(), ask);
    let other = wat_unique(903);
    assert!(w.deploy("wa-never:run", &other, opts()).is_err(), "a deploy compiles, which a worker does not");
    assert_eq!(s.store.blob_unbounded(&crate::store::sha256_hex(&other)).unwrap(), None, "and stores nothing");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "a deploy asks the parent for nothing");
}

// ---------------------------------------------------------------------------------------------- the same errors as in-process

/// What the in-process executor answers for a first use whose compile ends as `mode` (a stub child script's mode),
/// under `ceiling`, or when the request deadline passes while a gated child hangs.
fn in_process(s: &Seed, mode: &str, ceiling: Option<u64>, gated: bool) -> InvokeError {
    let dir = tempfile::tempdir().unwrap();
    let mut e = WasmtimeExecutor::new_with_compile_cache(s.store.clone(), None).unwrap();
    let child = ChildConfig::new(stub_exe(dir.path())).memory_mb(128).cpu_seconds(2).deadline(Duration::from_secs(120));
    e.set_compile_mode(CompileMode::Child(child));
    e.set_compile_scheduler(Scheduler::new(1, 2));
    if let Some(c) = ceiling {
        e.set_charge_ceiling(c);
    }
    std::fs::write(dir.path().join("mode"), mode).unwrap();
    if gated {
        std::fs::write(dir.path().join("gate.1"), "").unwrap();
    }
    let run = || s.invoke(&e, Some("alice"));
    let r = if gated {
        crate::wasm_exec::with_request_deadline(Some(Instant::now() + Duration::from_millis(1500)), run)
    } else {
        run()
    };
    r.expect_err("the in-process reference refuses")
}

fn detail_and_retry(e: &InvokeError) -> (String, u64) {
    match e {
        InvokeError::Trap(d) | InvokeError::Internal(d) => (d.clone(), 0),
        InvokeError::Busy { detail, retry_after_secs } => (detail.clone(), *retry_after_secs),
        _ => (String::new(), 0),
    }
}

/// The error the worker answers for `answer`.
fn in_worker(s: &Seed, store: Arc<dyn Store>, answer: DecodedAnswer) -> (InvokeError, usize) {
    let answer = Arc::new(Mutex::new(Some(answer)));
    let a = answer.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let ask: Arc<Ask> = Arc::new(move |_: &str, _: &Fingerprint| {
        c.fetch_add(1, Ordering::SeqCst);
        // `DecodedAnswer` is not `Clone`: rebuild it from the held one's parts.
        let g = a.lock().unwrap();
        Ok(match g.as_ref().unwrap() {
            DecodedAnswer::Ok { id, fields, tail } => {
                DecodedAnswer::Ok { id: *id, fields: fields.clone(), tail: tail.clone() }
            }
            DecodedAnswer::Err { id, code } => DecodedAnswer::Err { id: *id, code: code.clone() },
        })
    });
    let w = s.worker(store, ask);
    (s.invoke(&w, Some("alice")).expect_err("the worker refuses"), calls.load(Ordering::SeqCst))
}

/// One cell per refusal: the worker's answer to the parent's `failed` outcome is the in-process executor's, in
/// status, code and `Retry-After`, because both come out of the same `InvokeError`.
#[test]
fn a_failed_answer_becomes_the_in_process_error_for_the_same_refusal() {
    // (name, stub mode, charge ceiling, gated, wire class, wire charge member)
    type Cell = (&'static str, &'static str, Option<u64>, bool, &'static str, bool);
    let cells: [Cell; 6] = [
        ("charge", "real", Some(1), false, "refused", true),
        ("refused", "refused", None, false, "refused", false),
        ("memory", "abrt", None, false, "memory", false),
        ("cpu", "xcpu", None, false, "cpu", false),
        ("busy", "busy", None, false, "busy", false),
        ("deadline", "real", None, true, "deadline", false),
    ];
    for (i, (name, mode, ceiling, gated, class, charge)) in cells.into_iter().enumerate() {
        let s = Seed::new(10 + i);
        let reference = in_process(&s, mode, ceiling, gated);
        let (detail, retry) = detail_and_retry(&reference);
        let (got, calls) = in_worker(&s, s.store.clone(), failed_answer(class, &detail, retry, charge));
        assert_eq!(calls, 1, "[{name}] the worker asked the parent");
        assert_eq!(format!("{got:?}"), format!("{reference:?}"), "[{name}] the worker's error is the in-process one");
        let shape = match name {
            "charge" => matches!(got, InvokeError::Trap(_)),
            "refused" | "memory" => matches!(got, InvokeError::Internal(_)),
            "cpu" | "busy" => matches!(got, InvokeError::Busy { .. }),
            _ => matches!(got, InvokeError::Timeout),
        };
        assert!(shape, "[{name}] the variant is the in-process mapping: {got:?}");
    }
}

#[test]
fn a_charge_refusal_is_remembered_so_the_worker_asks_once() {
    let s = Seed::new(20);
    let answer = failed_answer("refused", "the component is over this host's loaded-component ceiling", 0, true);
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let ask: Arc<Ask> = Arc::new(move |_: &str, _: &Fingerprint| {
        c.fetch_add(1, Ordering::SeqCst);
        let DecodedAnswer::Ok { id, fields, tail } = &answer else { unreachable!() };
        Ok(DecodedAnswer::Ok { id: *id, fields: fields.clone(), tail: tail.clone() })
    });
    let w = s.worker(s.store.clone(), ask);
    let first = s.invoke(&w, Some("alice")).expect_err("refused");
    let second = s.invoke(&w, Some("alice")).expect_err("refused again");
    assert!(matches!(first, InvokeError::Trap(_)), "{first:?}");
    assert_eq!(format!("{first:?}"), format!("{second:?}"), "the same refusal");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a repeat is answered from compile_negative, as in-process, without asking again"
    );
}

#[test]
fn a_busy_answer_never_asks_a_caller_to_retry_in_zero_seconds() {
    let s = Seed::new(21);
    let (got, _) = in_worker(&s, s.store.clone(), failed_answer("busy", "the compile queue is full", 0, false));
    match got {
        InvokeError::Busy { retry_after_secs, .. } => {
            assert_eq!(retry_after_secs, 1, "a zero hint is one second, as in-process")
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_missing_answer_is_the_error_an_unreadable_blob_gives_in_process() {
    let s = Seed::new(22);
    let hidden = FaultStore::new(s.store.clone());
    let inproc = WasmtimeExecutor::new_with_compile_cache(hidden.clone(), None).unwrap();
    // Armed after the executor indexed its verbs, so the route resolves and only the first use finds the blob gone.
    hidden.hide_blob(&s.sha());
    let reference = s.invoke(&inproc, Some("alice")).expect_err("the blob is gone in-process");
    assert!(matches!(reference, InvokeError::Trap(_)), "control: {reference:?}");
    let (got, calls) = in_worker(&s, s.store.clone(), missing_answer());
    assert_eq!(calls, 1);
    assert_eq!(format!("{got:?}"), format!("{reference:?}"), "the worker answers `missing` as `load_blob` does");
}

#[test]
fn an_ok_false_answer_fails_the_verb_internal_and_runs_nothing() {
    let s = Seed::new(23);
    let (got, calls) = in_worker(&s, s.store.clone(), DecodedAnswer::Err { id: 1, code: "internal".into() });
    assert_eq!(calls, 1);
    assert!(matches!(got, InvokeError::Internal(_)), "a protocol fault is internal: {got:?}");
}

/// What a worker's refusal detail may carry: nothing of the caller (the parent writes it, and the worker adds none).
#[test]
fn a_refusal_names_no_principal() {
    let s = Seed::new(24);
    let (got, _) = in_worker(
        &s,
        s.store.clone(),
        failed_answer(
            "refused",
            "the stored component could not be compiled within this host's compile limits",
            0,
            false,
        ),
    );
    let (detail, _) = detail_and_retry(&got);
    assert!(!detail.contains("alice"), "{detail}");
}

// ---------------------------------------------------------------------------------------------- one flight per sha

/// Runs `n` threads calling the verb at once; each result comes back over a channel so a hang fails the test.
fn stampede(s: &Arc<Seed>, w: &Arc<WasmtimeExecutor>, n: usize) -> Vec<Result<Vec<u8>, InvokeError>> {
    let start = Arc::new(std::sync::Barrier::new(n));
    let (tx, rx) = std::sync::mpsc::channel();
    for _ in 0..n {
        let (s, w, start, tx) = (s.clone(), w.clone(), start.clone(), tx.clone());
        std::thread::spawn(move || {
            start.wait();
            let _ = tx.send(s.invoke(&w, Some("alice")));
        });
    }
    (0..n).map(|_| rx.recv_timeout(Duration::from_secs(60)).expect("a caller hung")).collect()
}

#[test]
fn concurrent_first_uses_of_one_sha_ask_the_parent_once() {
    let s = Arc::new(Seed::new(30));
    let entry = sealed(&s.bytes, &key(K_B));
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    // The ask holds long enough that every other thread has joined the flight before it answers.
    let ask: Arc<Ask> = Arc::new(move |_: &str, _: &Fingerprint| {
        c.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(500));
        Ok(entry_answer(entry.clone()))
    });
    let w = Arc::new(s.worker(s.store.clone(), ask));
    let results = stampede(&s, &w, 8);
    for r in &results {
        assert!(r.is_ok(), "every caller runs the verb: {r:?}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1, "eight concurrent first uses share one ask");
}

/// A failed ask leaves no thread waiting: each caller gets an error, none hangs.
#[test]
fn a_failed_ask_fails_every_concurrent_caller_without_a_hang() {
    let s = Arc::new(Seed::new(31));
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let ask: Arc<Ask> = Arc::new(move |_: &str, _: &Fingerprint| {
        c.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(200));
        Err(FrameError::Malformed("the artifact channel failed"))
    });
    let w = Arc::new(s.worker(s.store.clone(), ask));
    let results = stampede(&s, &w, 8);
    assert!(calls.load(Ordering::SeqCst) >= 1, "the ask was made (the stand-in fired)");
    for r in &results {
        assert!(matches!(r, Err(InvokeError::Internal(_))), "every caller gets internal: {r:?}");
    }
}
