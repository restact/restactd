//! The charge ceiling at a deploy, the entry overhead and the old entry format. The cells that use the census
//! API live in `compile_charge_census_tests.rs`.
//!
//! The over and under shapes are a verb padded with one unused core module of distinct 16-parameter types,
//! so the upload is a real verb (it passes the verb-world check) and its charge is set by the pad count. The
//! pair is adjacent: `PAD_UNDER` types are charged at or under the ceiling and one more is charged over it.
//!
//! Run with `cargo test -p restactd --lib compile_charge_ceiling`.
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly (ADR-0119 D1 pins production code)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use hmac::{Hmac, KeyInit, Mac};
use restact_cwasm::{CacheKey, Fingerprint};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::compile_cache::sched::{RequestDeadline, Scheduler};
use crate::compile_cache::{CompileCacheConfig, CompileCacheStats};
use crate::compile_child::{drive, write_ok_header, ChildConfig, Class, CompileMode, DriveOptions, FrameState};
use crate::policy::Policy;
use crate::store::{FsStore, MemStore};
use crate::tests::grants_tests::{token, SECRET};
use crate::wasm_exec::component_charge::{census_of, charge, CEILING};
use crate::wasm_exec::{DeployOptions, Limits, VerbKind, WasmtimeExecutor};

const MIB: u64 = 1 << 20;

/// Padded types charged at or under the ceiling, with the verb around them; one more is charged over it.
pub(crate) const PAD_UNDER: usize = 32_759;

/// D8's fixed detail for a deploy whose charge exceeds the ceiling.
pub(crate) fn d8_detail() -> String {
    format!("the compiled component needs more memory to keep loaded than this host allows ({CEILING} bytes)")
}

// ---------------------------------------------------------------- fixtures

/// A real verb plus one unused core module of `pad` distinct types of 16 parameters, distinct by the bits of
/// the index (so none interns with another), each charged about 4 KiB.
pub(crate) fn padded_verb(pad: usize) -> Vec<u8> {
    let mut wat = crate::tests::invocation_memory_tests::verb_wat(0, 1, 0);
    let ty = |i: usize| {
        let vals: String = (0..16).map(|b| if (i >> b) & 1 == 1 { " i32" } else { " i64" }).collect();
        format!("(type (func (param{vals})))")
    };
    let module: String = (0..pad).map(ty).collect();
    // The verb's text ends with the component's closing parenthesis.
    assert!(wat.ends_with(')'));
    wat.pop();
    wat += &format!("\n  (core module $pad {module})\n)");
    wat::parse_str(&wat).expect("wat")
}

/// The charge of `bytes` as the compile computes it: the census of the component's own artifact, with the
/// artifact's length as the image.
fn charged(bytes: &[u8]) -> u64 {
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    let component = exec.compile(bytes).expect("the fixture compiles");
    let artifact = component.serialize().expect("serialize");
    charge(artifact.len() as u64, &census_of(&artifact).expect("census"))
}

pub(crate) fn real_exe() -> PathBuf {
    crate::tests::delegation_stamp_tests::host_binary().expect("the restactd binary builds; a child test never skips")
}

pub(crate) fn cache_in(dir: &Path) -> CompileCacheConfig {
    let root = dir.join("cc");
    let lookup = move |k: &str| (k == "RESTACT_COMPILE_CACHE_DIR").then(|| root.to_string_lossy().into_owned());
    CompileCacheConfig::resolve(lookup).expect("not fatal").expect("a fresh private root enables the cache")
}

pub(crate) fn cwasm_files(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "cwasm") {
                out.push(p);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, &mut out);
    out
}

pub(crate) fn deploy_opts() -> DeployOptions {
    DeployOptions {
        http: None,
        kind: VerbKind::Action,
        limits: Limits::default(),
        allowed_calls: HashSet::new(),
        source_media_type: "application/wasm".to_string(),
        policy: Policy::default_for("anonymous"),
        grant_compose: true,
        grant_data: true,
        grant_event: true,
        grant_llm: true,
        produces: Some("text/plain".to_string()),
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

// ------------------------------------------------ the fixtures straddle the ceiling

/// Guards the other cells: if a Wasmtime or coefficient change moves the pair, this names the fixture, so no cell
/// below passes or fails for a shape that stopped being on its side of the ceiling.
#[test]
fn the_padded_pair_straddles_the_ceiling() {
    let (under, over) = (charged(&padded_verb(PAD_UNDER)), charged(&padded_verb(PAD_UNDER + 1)));
    eprintln!(
        "padded verb: {PAD_UNDER} types charged {under}, {} types charged {over}, ceiling {CEILING}",
        PAD_UNDER + 1
    );
    assert!(under <= CEILING, "{PAD_UNDER} padded types must be charged at or under the ceiling: {under}");
    assert!(over > CEILING, "{} padded types must be charged over the ceiling: {over}", PAD_UNDER + 1);
}

// ------------------------------------------------------------ the ceiling at a deploy

pub(crate) struct Rig {
    pub(crate) st: Arc<AppState>,
    pub(crate) dir: tempfile::TempDir,
}

/// A host whose deploys compile in a child (`child`) or in this process, with the disk cache on, so a refused
/// deploy that stored something shows as an entry.
fn rig(child: bool) -> Rig {
    rig_with(child, |_| {})
}

pub(crate) fn rig_with(child: bool, tweak: impl FnOnce(&mut WasmtimeExecutor)) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let mut exec = WasmtimeExecutor::new_with_compile_cache(Arc::new(MemStore::new()), Some(cache_in(dir.path())))
        .expect("executor");
    if child {
        let cfg = ChildConfig::new(real_exe()).memory_mb(1024).cpu_seconds(120).deadline(Duration::from_secs(120));
        exec.set_compile_mode(CompileMode::Child(cfg));
        exec.set_compile_scheduler(Scheduler::new(1, 120));
    }
    tweak(&mut exec);
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.wasm_limiter = Arc::new(tokio::sync::Semaphore::new(256));
    Rig { st: Arc::new(st), dir }
}

pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) text: String,
}

pub(crate) async fn deploy(st: &Arc<AppState>, verb: &str, bytes: &[u8]) -> Reply {
    let mut req = Request::builder()
        .method("POST")
        .uri(format!("/act/modules?verb={verb}&kind=action&wall_ms=30000"))
        .header(header::CONTENT_TYPE, "application/wasm")
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .body(Body::from(bytes.to_vec()))
        .unwrap();
    req.extensions_mut().insert(RequestDeadline(Instant::now() + Duration::from_secs(120)));
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    let status = resp.status();
    let b = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    Reply { status, text: String::from_utf8_lossy(&b).into_owned() }
}

async fn over_is_refused_and_under_is_accepted(child: bool) {
    let r = rig(child);
    let over = deploy(&r.st, "k1over:run", &padded_verb(PAD_UNDER + 1)).await;
    assert_eq!(over.status, StatusCode::BAD_REQUEST, "a shape charged over the ceiling is a 400: {}", over.text);
    let body: serde_json::Value =
        serde_json::from_str(&over.text).unwrap_or_else(|e| panic!("a problem body ({e}): {}", over.text));
    assert_eq!(body["restact_code"], "invalid-component", "{}", over.text);
    assert!(over.text.contains(&d8_detail()), "D8's fixed detail, naming the ceiling: {}", over.text);
    assert!(!over.text.contains("verb world"), "refused for its charge, not its shape: {}", over.text);
    assert!(cwasm_files(&r.dir.path().join("cc")).is_empty(), "a refused charge stores no cache entry");

    let under = deploy(&r.st, "k1under:run", &padded_verb(PAD_UNDER)).await;
    assert_eq!(under.status, StatusCode::CREATED, "a shape charged at or under the ceiling deploys: {}", under.text);
    assert_eq!(
        cwasm_files(&r.dir.path().join("cc")).len(),
        1,
        "and its entry is stored, so the refusal above was the charge's"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn k1_a_shape_charged_over_the_ceiling_is_refused_in_child_mode_and_one_just_under_deploys() {
    over_is_refused_and_under_is_accepted(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn k1_a_shape_charged_over_the_ceiling_is_refused_in_process_and_one_just_under_deploys() {
    over_is_refused_and_under_is_accepted(false).await;
}

// ------------------------------------- a child frame of the refused class with reason byte 6

/// A child that ignores its input and answers one refused frame: reason byte 6, with `message`.
/// Writes an executable script and returns once it can be exec'd. A fork in another test thread can hold the
/// just-written file's descriptor open until its own exec, and exec of a file open for writing is ETXTBSY.
pub(crate) fn write_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..500 {
        match std::process::Command::new(path).arg("-").stdin(std::process::Stdio::null()).output() {
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(10)),
            _ => return,
        }
    }
    panic!("{} stayed busy for exec", path.display());
}

fn charge_frame_exe(dir: &Path, message: &str) -> PathBuf {
    assert!(message.len() < 256 && message.is_ascii() && !message.contains('\''));
    let exe = dir.join("charge-frame.sh");
    let len = format!("\\{:03o}\\000", message.len());
    write_script(&exe, &format!("#!/bin/sh\nprintf 'RACR1\\n\\002\\006{len}{message}'\n"));
    exe
}

#[test]
fn k1_a_refused_frame_with_reason_byte_6_is_read_and_carries_its_message() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cmd = std::process::Command::new(charge_frame_exe(tmp.path(), "words"));
    cmd.arg("-");
    let d = drive(cmd, b"", DriveOptions::new(Duration::from_secs(10), 30, 64 * MIB));
    assert!(
        matches!(&d.frame, FrameState::Refused(_, m) if m == "words"),
        "reason byte 6 is a known refusal reason, not a malformed frame: {:?}",
        d.frame
    );
    assert_eq!(d.class(), Class::Refused, "{:?}", d.frame);
}

#[test]
fn k1_the_parent_writes_the_detail_from_its_own_ceiling_whatever_the_frame_says() {
    let tmp = tempfile::tempdir().unwrap();
    let mode = CompileMode::Child(ChildConfig::new(charge_frame_exe(tmp.path(), "the childs own words")));
    let engine =
        WasmtimeExecutor::new(Arc::new(MemStore::new())).unwrap().compile(&padded_verb(0)).unwrap().engine().clone();
    let f = crate::compile_cache::load_component_with(&mode, None, &engine, &padded_verb(0))
        .expect_err("a refused frame refuses the compile");
    assert_eq!(f.class, Class::Refused, "{f:?}");
    assert_eq!(f.detail, d8_detail(), "the parent's sentence, not the frame's message");
    assert!(!f.detail.contains("childs"), "{f:?}");
}

// ------------------------------------------------------- the entry overhead

/// A stub child that writes an ok header declaring `declared` bytes, then `payload` zero bytes.
fn framing_stub(declared: u64, payload: u64) -> std::process::Command {
    let mut header = Vec::new();
    write_ok_header(&mut header, declared).expect("header");
    let esc: String = header.iter().map(|b| format!("\\{b:03o}")).collect();
    let mut c = std::process::Command::new("sh");
    c.arg("-c").arg(format!("printf '{esc}'; head -c {payload} /dev/zero"));
    c
}

/// A sealed entry is the header (8), the tag (32), the census length (2) and the census (at most 1,024), so the
/// frame takes an artifact of exactly the cap and 1,066 bytes more, and not one byte beyond.
#[test]
fn c4_a_frame_of_the_cap_plus_the_entry_overhead_of_1066_is_read_and_one_byte_more_is_not() {
    let cap = MIB;
    let mut o = DriveOptions::new(Duration::from_secs(10), 30, cap);
    o.artifact_cap = cap;
    let d = drive(framing_stub(cap + 1066, cap + 1066), b"", o);
    assert!(
        matches!(d.frame, FrameState::Ok(ref b) if b.len() as u64 == cap + 1066),
        "the largest sealed entry crosses the frame: {:?}",
        d.class()
    );
    assert_eq!(d.class(), Class::Ok);

    let mut o = DriveOptions::new(Duration::from_secs(10), 30, cap);
    o.artifact_cap = cap;
    let d = drive(framing_stub(cap + 1067, cap + 1067), b"", o);
    assert!(!matches!(d.frame, FrameState::Ok(_)), "one byte past the overhead is a protocol violation");
    assert_eq!(d.class(), Class::Crash);
}

fn parent_engine_and_len(bytes: &[u8]) -> (wasmtime::Engine, u64) {
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    let c = exec.compile(bytes).expect("the parent compiles in-process");
    let len = c.serialize().expect("serialize").len() as u64;
    (c.engine().clone(), len)
}

/// With the cap at the artifact's exact length the whole path passes: the image check, the sealed-length check
/// (which carries the census), the frame, the store and the open. One byte under is refused for the artifact.
#[test]
fn c4_an_artifact_of_exactly_the_cap_is_compiled_stored_and_opened_and_one_byte_more_is_refused() {
    let wasm = padded_verb(3);
    let (engine, len) = parent_engine_and_len(&wasm);
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cache_in(tmp.path());
    let cache = crate::compile_cache::CompileCache::for_engine(cfg.clone(), &engine);
    let mode = |cap: u64| {
        CompileMode::Child(
            ChildConfig::new(real_exe()).memory_mb(1024).artifact_cap(cap).deadline(Duration::from_secs(60)),
        )
    };

    let exact = crate::compile_cache::load_component_with(&mode(len), Some(&cache), &engine, &wasm);
    assert!(exact.is_ok(), "an artifact of exactly the cap passes: {:?}", exact.err());
    assert_eq!(cwasm_files(cfg.root()).len(), 1, "and its sealed entry, census included, was stored");
    let entry_len = std::fs::metadata(&cwasm_files(cfg.root())[0]).unwrap().len();
    assert!(
        entry_len > len,
        "the stored entry is larger than its artifact by the header, the tag and the census: {entry_len} vs {len}"
    );

    let tmp2 = tempfile::tempdir().unwrap();
    let over = crate::compile_cache::load_component_with(&mode(len - 1), None, &engine, &wasm);
    let f = over.expect_err("one byte past the cap is refused");
    assert_eq!((f.class, f.detail.contains("larger than this host allows")), (Class::Refused, true), "{f:?}");
    assert!(cwasm_files(&tmp2.path().join("cc")).is_empty());
}

/// The same exact-cap load with the cache's own entry cap at the artifact's length: the store and the open's read
/// both allow the artifact plus the entry overhead, so the entry is written and then read back as a hit.
#[test]
fn c4_the_stores_and_the_opens_entry_caps_allow_the_artifact_plus_the_overhead() {
    let wasm = padded_verb(3);
    let (engine, len) = parent_engine_and_len(&wasm);
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cache_in(tmp.path()).with_max_entry_bytes(len);
    let cache = crate::compile_cache::CompileCache::for_engine(cfg.clone(), &engine);
    let mode = CompileMode::Child(
        ChildConfig::new(real_exe()).memory_mb(1024).artifact_cap(len).deadline(Duration::from_secs(60)),
    );
    crate::compile_cache::load_component_with(&mode, Some(&cache), &engine, &wasm).expect("compiles at the exact cap");
    assert_eq!(cwasm_files(cfg.root()).len(), 1, "the store wrote the entry past the artifact cap by the overhead");
    let again = crate::compile_cache::load_component_with(&mode, Some(&cache), &engine, &wasm);
    assert!(again.is_ok(), "{:?}", again.err());
    assert_eq!(cache.stats().hits, 1, "the open's read accepted it: {:?}", cache.stats());
}

// ------------------------------------------------------- the old entry format recompiles

fn stats(e: &WasmtimeExecutor) -> CompileCacheStats {
    e.compile_cache_stats()
}

/// An entry in the format the host sealed before the census: `RACWCC1\n`, the tag over the label, the
/// fingerprint, the digest and the artifact, then the artifact. Built here by hand, so the cell does not depend
/// on the seal function's signature.
fn legacy_entry(key: &CacheKey, fp: &Fingerprint, digest: &[u8; 32], artifact: &[u8]) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key.as_bytes()).expect("key");
    mac.update(b"restact-compile-cache-v1");
    mac.update(fp.as_bytes());
    mac.update(digest);
    mac.update(artifact);
    let tag = mac.finalize().into_bytes();
    [b"RACWCC1\n".as_slice(), &tag, artifact].concat()
}

/// A valid entry in the old format is a rejected entry: the load recompiles it and writes the new format over
/// it, and the verb still runs. Rejection is the cache's own count of an entry that failed a check.
#[test]
fn c3_an_entry_in_the_old_format_is_rejected_recompiled_and_rewritten() {
    let wasm = padded_verb(2);
    let tmp = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let cfg = cache_in(tmp.path());
    let mk = || {
        let store = Arc::new(FsStore::open(data.path()).unwrap());
        WasmtimeExecutor::new_with_compile_cache(store, Some(cfg.clone())).unwrap()
    };
    let e1 = mk();
    e1.deploy("c3:old", &wasm, deploy_opts()).expect("deploy");
    let digest: [u8; 32] = Sha256::digest(&wasm).into();
    let files = cwasm_files(cfg.root());
    assert_eq!(files.len(), 1, "one entry after the deploy");
    let path = files[0].clone();

    let engine = e1.compile(&wasm).unwrap().engine().clone();
    let artifact = e1.compile(&wasm).unwrap().serialize().unwrap();
    let old = legacy_entry(cfg.key(), &Fingerprint::of(&engine), &digest, &artifact);
    std::fs::write(&path, &old).unwrap();

    let e2 = mk();
    let r = e2.invoke("c3:old", Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
    assert!(r.is_ok(), "the verb still runs after the recompile: {:?}", r.err());
    let s = stats(&e2);
    assert_eq!((s.hits, s.rejected), (0, 1), "the old format is a rejected entry, not a hit: {s:?}");
    let now = std::fs::read(&path).unwrap();
    assert_ne!(now, old, "and the recompile rewrote it");
    assert_eq!(&now[..8], b"RACWCC2\n", "in the new format");
}

/// The black-box suite pads the demo component with the same generator; its pair must straddle the ceiling too.
#[test]
fn the_black_box_suites_padded_demo_pair_straddles_the_ceiling() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf();
    let base = root.join("examples/demo/target/wasm32-wasip1/release/demo.wasm");
    if !base.is_file() {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "demo.wasm");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let make = |n: usize| {
        let out = dir.path().join(format!("pad{n}.wasm"));
        let st = std::process::Command::new("python3")
            .args(["-I"])
            .arg(root.join("scripts/fixtures/compile_ceiling_shapes.py"))
            .args(["padded"])
            .arg(&out)
            .arg(n.to_string())
            .env("CEILING_BASE", &base)
            .status()
            .expect("python3");
        assert!(st.success());
        charged(&std::fs::read(&out).unwrap())
    };
    // `scripts/compile-ceiling-test.sh` uses these two counts. Each sits 2 MiB of charge (about 490 types) clear of
    // the ceiling, so a compiled image a few KiB different (another CPU or demo build) cannot move a shape across it.
    let (nu, no) = (32_000, 33_000);
    let (under, over) = (make(nu), make(no));
    assert!(under <= CEILING, "the under shape ({nu} padded types) is charged {under}, over the ceiling {CEILING}");
    assert!(over > CEILING, "the over shape ({no} padded types) is charged {over}, not over the ceiling {CEILING}");
    assert!(
        CEILING - under >= 1 << 20 && over - CEILING >= 1 << 20,
        "the pair keeps 1 MiB clear of the ceiling: under {under}, over {over}, ceiling {CEILING}"
    );
}
