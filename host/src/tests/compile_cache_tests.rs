//! ADR-0119 D1-D6, D8 -- the host-owned verified compile cache, in process.
//!
//! These tests name an API that does not exist yet (compile-red until HE-2 creates
//! `crate::compile_cache` and the `restact-cwasm` crate). The names, fixed here:
//!
//! - `crate::compile_cache::CompileCacheConfig` -- `Clone`;
//!   `CompileCacheConfig::resolve(lookup: impl Fn(&str) -> Option<String>)
//!   -> Result<Option<CompileCacheConfig>, String>` (Err = fatal boot, Ok(None) = disk
//!   cache off with a warning; resolve does the disk work: it creates the root 0700 and the
//!   default key file 0600, and applies the D2/D3 ownership and mode checks);
//!   `.root() -> &Path`, `.key() -> &restact_cwasm::CacheKey`, `.max_bytes() -> u64`;
//!   `CompileCacheConfig::sweep(&self, current: &restact_cwasm::Fingerprint)` (D6).
//! - `crate::compile_cache::CompileCacheStats { hits, misses, rejected }` (`u64` fields,
//!   `Debug + Clone + Copy`): a hit is a verified entry loaded; a miss is no entry, compiled;
//!   `rejected` is an entry that failed any check (header, size, tag, deserialize) and was
//!   recompiled and overwritten (D5).
//! - `WasmtimeExecutor::new_with_compile_cache(store, Option<CompileCacheConfig>)`
//!   (`#[cfg(test)]`, like `new`; `new` and `with_backends` use ONE shared test cache under the checkout's
//!   `target/test-compile-cache`, so process-isolation tests do not cold-compile in every
//!   worker; the cache tests here build their own roots) and `WasmtimeExecutor::compile_cache_stats() -> CompileCacheStats`
//!   (this executor's own counters).
//! - `WasmtimeExecutor::compile(bytes)` (existing, the deploy-time compile) and the lazy
//!   compile in `pre_for_sha` both go through `ExecCtx::load_component` (D1).
//! - The `host` crate depends on `restact-cwasm` (`CacheKey`, `Fingerprint`, `seal`, `open`).
//!
//! Run with `CARGO_BUILD_JOBS=3 cargo test -p restactd compile_cache`.
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly (ADR-0119 D1 pins production code)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use crate::auth::Principal;
use crate::compile_cache::{CompileCacheConfig, CompileCacheStats};
use crate::policy::Policy;
use crate::store::FsStore;
use crate::wasm_exec::{DeployOptions, InvokeError, Limits, VerbKind, WasmtimeExecutor};

// ---------------------------------------------------------------- fixtures

fn repo_file(rel: &str) -> Option<Vec<u8>> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).parent()?.join(rel);
    std::fs::read(p).ok()
}

fn demo_bytes() -> Option<Vec<u8>> {
    repo_file("examples/demo/target/wasm32-wasip1/release/demo.wasm")
}

fn wc_bytes() -> Option<Vec<u8>> {
    repo_file("examples/word-count/target/wasm32-wasip1/release/word_count.wasm")
}

fn opts() -> DeployOptions {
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

/// A tiny valid component whose single export is `name` (distinct bytes per name).
fn tiny(name: &str) -> Vec<u8> {
    wat::parse_str(format!(
        r#"(component
            (core module $m (func (export "f")))
            (core instance $i (instantiate $m))
            (func (export "{name}") (canon lift (core func $i "f"))))"#
    ))
    .expect("wat")
}

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn sha_raw(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let m: HashMap<String, String> =
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    move |k| m.get(k).cloned()
}

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

/// A temp cache root (not yet created: resolve creates it 0700) and its config.
fn cfg_in(dir: &Path) -> CompileCacheConfig {
    let root = dir.join("cc");
    CompileCacheConfig::resolve(env_of(&[("RESTACT_COMPILE_CACHE_DIR", root.to_str().unwrap())]))
        .expect("resolve is not fatal")
        .expect("a fresh private root enables the disk cache")
}

fn executor(data: &Path, cfg: &CompileCacheConfig) -> WasmtimeExecutor {
    let store = Arc::new(FsStore::open(data).unwrap());
    WasmtimeExecutor::new_with_compile_cache(store, Some(cfg.clone())).unwrap()
}

/// The single `v1/<fingerprint prefix>` directory under the root.
fn fp_dir(root: &Path) -> PathBuf {
    let dirs: Vec<PathBuf> = std::fs::read_dir(root.join("v1"))
        .expect("v1 exists once something was compiled")
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    assert_eq!(dirs.len(), 1, "exactly one fingerprint directory: {dirs:?}");
    dirs.into_iter().next().unwrap()
}

fn entry_path(root: &Path, bytes: &[u8]) -> PathBuf {
    fp_dir(root).join(format!("{}.cwasm", sha_hex(bytes)))
}

fn stats(e: &WasmtimeExecutor) -> CompileCacheStats {
    e.compile_cache_stats()
}

fn out_of(r: Result<Vec<u8>, InvokeError>) -> String {
    match r {
        Ok(b) => format!("ok:{}", String::from_utf8_lossy(&b)),
        Err(e) => format!("err:{e:?}"),
    }
}

// ------------------------------------------------- T1: layout, modes (D2, D3, D4)

#[test]
fn first_load_writes_a_private_entry_under_a_private_root_with_a_32_byte_key() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cfg_in(tmp.path());
    let root = cfg.root().to_path_buf();
    // resolve (boot) already made the root and the default key.
    assert_eq!(mode(&root), 0o700, "root is 0700");
    let key = root.join("key");
    assert_eq!(mode(&key), 0o600, "default key is 0600");
    assert_eq!(std::fs::metadata(&key).unwrap().len(), 32, "default key is 32 bytes");
    assert_eq!(std::fs::metadata(&key).unwrap().uid(), unsafe_free_euid(), "owned by us");

    let data = tempfile::tempdir().unwrap();
    let exec = executor(data.path(), &cfg);
    let wasm = tiny("alpha");
    exec.compile(&wasm).expect("compiles");

    let v1 = root.join("v1");
    let fp = fp_dir(&root);
    let entry = fp.join(format!("{}.cwasm", sha_hex(&wasm)));
    assert!(entry.is_file(), "entry at <root>/v1/<fingerprint prefix>/<sha256>.cwasm: {entry:?}");
    assert_eq!(mode(&entry), 0o600, "entries are 0600");
    assert_eq!(mode(&v1), 0o700);
    assert_eq!(mode(&fp), 0o700);
    // Beside the entry sit exactly the bound's lock file and its in-flight directory (ADR-0172 D2),
    // the directory empty once the write settled; no temporary file is left.
    let names: Vec<String> = std::fs::read_dir(&fp)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names.iter().all(|n| n.ends_with(".cwasm") || n == "bound" || n == "inflight"),
        "no stray temp files: {names:?}"
    );
    let bound = fp.join("bound");
    assert!(bound.is_file() && mode(&bound) == 0o600, "the bound file is a 0600 regular file: {names:?}");
    let inflight = fp.join("inflight");
    assert!(inflight.is_dir() && mode(&inflight) == 0o700, "the in-flight directory is 0700: {names:?}");
    assert_eq!(std::fs::read_dir(&inflight).unwrap().count(), 0, "nothing is left in flight");
    let s = stats(&exec);
    assert_eq!((s.hits, s.misses, s.rejected), (0, 1, 0), "first load is a miss");

    // The entry is a sealed entry under the host's key (D4) and opens through the crate.
    let comp = exec.compile(&wasm).unwrap();
    let engine = comp.engine().clone();
    let fpr = restact_cwasm::Fingerprint::of(&engine);
    restact_cwasm::open(&engine, cfg.key(), &fpr, &sha_raw(&wasm), &std::fs::read(&entry).unwrap(), |_, _| Ok::<_, String>(()))
        .expect("the stored entry verifies under the resolved key");
}

/// The effective uid without `unsafe`: the owner of a file we just created.
fn unsafe_free_euid() -> u32 {
    let t = tempfile::NamedTempFile::new().unwrap();
    std::fs::metadata(t.path()).unwrap().uid()
}

// ------------------------------------------------------ T2: a second ctx hits

#[test]
fn a_second_executor_on_the_same_root_loads_from_cache_without_touching_the_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cfg_in(tmp.path());
    let wasm = tiny("alpha");
    let d1 = tempfile::tempdir().unwrap();
    executor(d1.path(), &cfg).compile(&wasm).unwrap();
    let path = entry_path(cfg.root(), &wasm);
    let before = std::fs::read(&path).unwrap();
    let mtime_before = std::fs::metadata(&path).unwrap().modified().unwrap();
    std::thread::sleep(Duration::from_millis(30));

    let d2 = tempfile::tempdir().unwrap();
    let second = executor(d2.path(), &cfg);
    second.compile(&wasm).expect("loads");
    let s = stats(&second);
    assert_eq!((s.hits, s.misses, s.rejected), (1, 0, 0), "a verified entry is a hit");
    assert_eq!(std::fs::read(&path).unwrap(), before, "a hit does not rewrite the entry");
    assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), mtime_before);
}

// ---------------------------------- T3: tampering recompiles, never loads (D5)

#[test]
fn every_kind_of_tampered_entry_is_rejected_recompiled_and_rewritten() {
    type Mutation = (&'static str, fn(Vec<u8>) -> Vec<u8>);
    let mutations: Vec<Mutation> = vec![
        ("flip the first byte", |mut b| { b[0] ^= 1; b }),
        ("flip a byte in the tag area", |mut b| { let i = 20.min(b.len() - 1); b[i] ^= 1; b }),
        ("flip a byte in the middle", |mut b| { let i = b.len() / 2; b[i] ^= 1; b }),
        ("flip the last byte", |mut b| { let i = b.len() - 1; b[i] ^= 1; b }),
        ("truncate to half", |mut b| { let n = b.len() / 2; b.truncate(n); b }),
        ("truncate to empty", |_| Vec::new()),
        ("append a byte", |mut b| { b.push(0); b }),
        ("replace with 100 bytes of 0xFF", |_| vec![0xFF; 100]),
    ];
    for (label, mutate) in mutations {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_in(tmp.path());
        let wasm = tiny("alpha");
        let d1 = tempfile::tempdir().unwrap();
        executor(d1.path(), &cfg).compile(&wasm).unwrap();
        let path = entry_path(cfg.root(), &wasm);
        let good = std::fs::read(&path).unwrap();
        let bad = mutate(good.clone());
        assert_ne!(bad, good, "{label}: the mutation changed the entry");
        std::fs::write(&path, &bad).unwrap();

        let d2 = tempfile::tempdir().unwrap();
        let second = executor(d2.path(), &cfg);
        let comp = second.compile(&wasm).unwrap_or_else(|e| panic!("{label}: must still compile: {e}"));
        assert_eq!(
            comp.component_type().exports(comp.engine()).map(|(n, _)| n.to_string()).collect::<Vec<_>>(),
            vec!["alpha".to_string()],
            "{label}: the recompiled component is the right one"
        );
        let s = stats(&second);
        assert_eq!((s.hits, s.rejected), (0, 1), "{label}: rejected, not loaded");
        let after = std::fs::read(&path).unwrap();
        assert_ne!(after, bad, "{label}: the bad entry was overwritten");

        let d3 = tempfile::tempdir().unwrap();
        let third = executor(d3.path(), &cfg);
        third.compile(&wasm).unwrap();
        let s3 = stats(&third);
        assert_eq!((s3.hits, s3.rejected), (1, 0), "{label}: the rewritten entry verifies");
    }
}

#[test]
fn a_tampered_entry_for_a_deployed_verb_still_returns_the_right_output() {
    let Some(demo) = demo_bytes() else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "demo.wasm");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cfg_in(tmp.path());
    let data = tempfile::tempdir().unwrap();
    {
        let e1 = executor(data.path(), &cfg);
        e1.deploy("cc:echo", &demo, opts()).expect("deploy");
        assert!(out_of(e1.invoke("cc:echo", Some(VerbKind::Action), &Principal::anonymous(), b"echo hi".to_vec()))
            .contains("hi"));
    }
    let path = entry_path(cfg.root(), &demo);
    let mut bytes = std::fs::read(&path).unwrap();
    let i = bytes.len() - 1;
    bytes[i] ^= 0xFF;
    std::fs::write(&path, &bytes).unwrap();

    // A restart over the same durable store: the lazy compile in pre_for_sha hits the bad entry.
    let e2 = executor(data.path(), &cfg);
    let out = out_of(e2.invoke("cc:echo", Some(VerbKind::Action), &Principal::anonymous(), b"echo hi".to_vec()));
    assert!(out.starts_with("ok:") && out.contains("hi"), "verb still works: {out}");
    assert_eq!(stats(&e2).rejected, 1, "the lazy compile path verified and rejected the entry");
    assert_ne!(std::fs::read(&path).unwrap(), bytes, "and rewrote it");
}

// -------------------------------------------- T4: substitution between components

#[test]
fn an_entry_for_component_b_planted_at_component_as_path_never_runs_as_a() {
    let (Some(a), Some(b)) = (demo_bytes(), wc_bytes()) else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "demo.wasm / word_count.wasm");
        return;
    };
    assert_ne!(sha_hex(&a), sha_hex(&b));
    let anon = Principal::anonymous();
    for variant in ["copy B's valid entry file over A's", "re-seal B's artifact under the real key at A's path"] {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_in(tmp.path());
        let data = tempfile::tempdir().unwrap();
        let baseline_a;
        let baseline_b;
        {
            let e1 = executor(data.path(), &cfg);
            e1.deploy("sub:a", &a, opts()).expect("deploy a");
            e1.deploy("sub:b", &b, opts()).expect("deploy b");
            baseline_a = out_of(e1.invoke("sub:a", None, &anon, b"echo hi".to_vec()));
            baseline_b = out_of(e1.invoke("sub:b", None, &anon, b"echo hi".to_vec()));
        }
        assert_ne!(baseline_a, baseline_b, "the fixture is sensitive: A and B answer differently");
        let (pa, pb) = (entry_path(cfg.root(), &a), entry_path(cfg.root(), &b));
        if variant.starts_with("copy") {
            std::fs::copy(&pb, &pa).unwrap();
        } else {
            let engine = executor(tempfile::tempdir().unwrap().path(), &cfg).compile(&b).unwrap().engine().clone();
            let comp_b = wasmtime::component::Component::from_binary(&engine, &b).unwrap();
            let fpr = restact_cwasm::Fingerprint::of(&engine);
            let sealed = restact_cwasm::seal(cfg.key(), &fpr, &sha_raw(&b), &comp_b, |a| crate::wasm_exec::component_charge::census_of(a).map(|c| c.encode())).unwrap();
            std::fs::write(&pa, sealed).unwrap();
        }
        let e2 = executor(data.path(), &cfg);
        let got = out_of(e2.invoke("sub:a", None, &anon, b"echo hi".to_vec()));
        assert_eq!(got, baseline_a, "{variant}: A still answers as A");
        assert_ne!(got, baseline_b, "{variant}: never B's output");
        assert!(stats(&e2).rejected >= 1, "{variant}: the substituted entry was rejected");
    }
}

// -------------------------- T5: foreign key, and a valid tag over a bad artifact

#[test]
fn an_entry_sealed_under_another_key_is_rejected_and_recompiled() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cfg_in(tmp.path());
    let wasm = tiny("alpha");
    let d1 = tempfile::tempdir().unwrap();
    let comp = executor(d1.path(), &cfg).compile(&wasm).unwrap();
    let engine = comp.engine().clone();
    let fpr = restact_cwasm::Fingerprint::of(&engine);
    let attacker: Vec<u8> = (0..32u8).map(|i| i.wrapping_mul(13).wrapping_add(1)).collect();
    let attacker = restact_cwasm::CacheKey::from_bytes(&attacker).unwrap();
    let planted = restact_cwasm::seal(&attacker, &fpr, &sha_raw(&wasm), &comp, |a| crate::wasm_exec::component_charge::census_of(a).map(|c| c.encode())).unwrap();
    let path = entry_path(cfg.root(), &wasm);
    std::fs::write(&path, &planted).unwrap();

    let d2 = tempfile::tempdir().unwrap();
    let second = executor(d2.path(), &cfg);
    second.compile(&wasm).unwrap();
    let s = stats(&second);
    assert_eq!((s.hits, s.rejected), (0, 1), "a foreign-key entry is not loaded");
    assert_ne!(std::fs::read(&path).unwrap(), planted, "and is overwritten with a host-sealed one");
}

#[test]
fn a_good_tag_over_an_artifact_wasmtime_refuses_is_rejected_not_fatal() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cfg_in(tmp.path());
    let wasm = tiny("alpha");
    let d1 = tempfile::tempdir().unwrap();
    let comp = executor(d1.path(), &cfg).compile(&wasm).unwrap();
    let fpr = restact_cwasm::Fingerprint::of(comp.engine());
    // `seal` only takes a Component now, so a good tag over garbage is built by hand, as a key
    // holder writing the file directly would (inside the trust boundary, ADR-0119).
    let sealed = {
        use hmac::{Hmac, KeyInit, Mac};
        let garbage = b"not a serialized component";
        let mut mac = <Hmac<sha2::Sha256> as KeyInit>::new_from_slice(cfg.key().as_bytes()).unwrap();
        // A census the host admits, so wasmtime is what refuses the artifact.
        let census = crate::wasm_exec::component_charge::census_of(&comp.serialize().unwrap()).unwrap().encode();
        let len = (census.len() as u16).to_le_bytes();
        mac.update(b"RACWCC2\n");
        mac.update(b"restact-compile-cache-v2");
        mac.update(fpr.as_bytes());
        mac.update(&sha_raw(&wasm));
        mac.update(&len);
        mac.update(&census);
        mac.update(garbage);
        let mut v = b"RACWCC2\n".to_vec();
        v.extend_from_slice(&mac.finalize().into_bytes());
        v.extend_from_slice(&len);
        v.extend_from_slice(&census);
        v.extend_from_slice(garbage);
        v
    };
    // Prove the forgery is what the test claims: the tag verifies, the host's admit accepts the census, and only
    // the artifact is refused.
    let admit = crate::wasm_exec::component_charge::CensusPolicy::default();
    assert!(
        matches!(
            restact_cwasm::open(comp.engine(), cfg.key(), &fpr, &sha_raw(&wasm), &sealed, |c, n| admit.admit(c, n).map(|_| ())),
            Err(restact_cwasm::Error::Artifact(_))
        ),
        "the hand-forged entry must pass the tag check and fail in wasmtime"
    );
    let path = entry_path(cfg.root(), &wasm);
    std::fs::write(&path, sealed).unwrap();

    let d2 = tempfile::tempdir().unwrap();
    let second = executor(d2.path(), &cfg);
    second.compile(&wasm).expect("D5: a deserialize error after a good tag recompiles, never fatal");
    assert_eq!(stats(&second).rejected, 1);
}

// ----------------------------------------------------------- T6: key file (D3)

#[test]
fn an_operator_key_file_that_is_missing_or_the_wrong_size_is_a_fatal_resolve_error() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("cc");
    let kf = tmp.path().join("operator.key");
    let resolve = |kf: &Path| {
        CompileCacheConfig::resolve(env_of(&[
            ("RESTACT_COMPILE_CACHE_DIR", root.to_str().unwrap()),
            ("RESTACT_COMPILE_CACHE_KEY_FILE", kf.to_str().unwrap()),
        ]))
    };
    let err = resolve(&kf).expect_err("missing key file is fatal, never a quiet fallback to the default key");
    assert!(err.contains("RESTACT_COMPILE_CACHE_KEY_FILE"), "names the variable: {err}");
    for (len, ok) in [(0usize, false), (31, false), (32, true), (4096, true), (4097, false)] {
        std::fs::write(&kf, vec![0x5Au8; len]).unwrap();
        let r = resolve(&kf);
        if ok {
            assert!(matches!(r, Ok(Some(_))), "{len} bytes is accepted: {r:?}");
        } else {
            let e = r.expect_err(&format!("{len} bytes is fatal"));
            assert!(e.contains("RESTACT_COMPILE_CACHE_KEY_FILE"), "{len}: names the variable: {e}");
        }
    }
}

#[test]
fn an_operator_key_is_used_instead_of_the_default_and_no_default_key_is_created() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("cc");
    let kf = tmp.path().join("operator.key");
    std::fs::write(&kf, (0..64u8).collect::<Vec<_>>()).unwrap();
    let cfg = CompileCacheConfig::resolve(env_of(&[
        ("RESTACT_COMPILE_CACHE_DIR", root.to_str().unwrap()),
        ("RESTACT_COMPILE_CACHE_KEY_FILE", kf.to_str().unwrap()),
    ]))
    .unwrap()
    .unwrap();
    assert!(!root.join("key").exists(), "an operator key means no key file beside the cache");
    // The entries it writes verify under THAT key.
    let wasm = tiny("alpha");
    let comp = executor(tempfile::tempdir().unwrap().path(), &cfg).compile(&wasm).unwrap();
    let fpr = restact_cwasm::Fingerprint::of(comp.engine());
    let entry = std::fs::read(entry_path(&root, &wasm)).unwrap();
    let operator = restact_cwasm::CacheKey::from_bytes(&(0..64u8).collect::<Vec<_>>()).unwrap();
    restact_cwasm::open(comp.engine(), &operator, &fpr, &sha_raw(&wasm), &entry, |_, _| Ok::<_, String>(())).expect("sealed under the operator key");
}

#[test]
fn an_operator_key_file_readable_by_group_or_other_is_still_used() {
    let tmp = tempfile::tempdir().unwrap();
    let kf = tmp.path().join("operator.key");
    std::fs::write(&kf, vec![0x33u8; 32]).unwrap();
    std::fs::set_permissions(&kf, std::fs::Permissions::from_mode(0o644)).unwrap();
    let r = CompileCacheConfig::resolve(env_of(&[
        ("RESTACT_COMPILE_CACHE_DIR", tmp.path().join("cc").to_str().unwrap()),
        ("RESTACT_COMPILE_CACHE_KEY_FILE", kf.to_str().unwrap()),
    ]));
    assert!(matches!(r, Ok(Some(_))), "D3: used, with a warning: {r:?}");
}

// ------------------------------- T7: unsafe default key or root -> cache off

fn resolve_dir(root: &Path) -> Result<Option<CompileCacheConfig>, String> {
    CompileCacheConfig::resolve(env_of(&[("RESTACT_COMPILE_CACHE_DIR", root.to_str().unwrap())]))
}

#[test]
fn a_default_key_file_with_loose_mode_turns_the_disk_cache_off_and_is_not_regenerated() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("cc");
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let key = root.join("key");
    std::fs::write(&key, vec![0x44u8; 32]).unwrap();
    for loose in [0o644u32, 0o640, 0o604, 0o660] {
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(loose)).unwrap();
        assert!(matches!(resolve_dir(&root), Ok(None)), "mode {loose:o} must turn the cache off");
        assert_eq!(std::fs::read(&key).unwrap(), vec![0x44u8; 32], "never regenerated in place");
        assert_eq!(mode(&key), loose, "and not chmod-ed behind the operator's back");
    }
    // A strict mode is accepted.
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o400)).unwrap();
    assert!(matches!(resolve_dir(&root), Ok(Some(_))), "0400 is stricter than 0600 and fine");
}

#[test]
fn a_default_key_file_of_the_wrong_size_or_type_turns_the_disk_cache_off() {
    for (label, setup) in [
        ("31 bytes", Box::new(|k: &Path| std::fs::write(k, vec![1u8; 31]).unwrap()) as Box<dyn Fn(&Path)>),
        ("33 bytes", Box::new(|k: &Path| std::fs::write(k, vec![1u8; 33]).unwrap())),
        ("a directory", Box::new(|k: &Path| std::fs::create_dir(k).unwrap())),
        ("a symlink to a good key", Box::new(|k: &Path| {
            let real = k.parent().unwrap().join("real-key");
            std::fs::write(&real, vec![1u8; 32]).unwrap();
            std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::os::unix::fs::symlink(&real, k).unwrap();
        })),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("cc");
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let key = root.join("key");
        setup(&key);
        if key.is_file() && !key.is_symlink() {
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(matches!(resolve_dir(&root), Ok(None)), "{label}: cache off, not fatal, not regenerated");
    }
}

#[test]
fn a_root_with_a_group_or_other_write_bit_turns_the_disk_cache_off() {
    for bad in [0o770u32, 0o720, 0o707, 0o702, 0o777] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("cc");
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(bad)).unwrap();
        assert!(matches!(resolve_dir(&root), Ok(None)), "root mode {bad:o} must turn the cache off");
        assert!(!root.join("key").exists(), "and no key is created inside an untrusted root");
    }
    // Not writable by others is fine, even if world-readable (D2 asks only for no write bit).
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("cc");
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(resolve_dir(&root), Ok(Some(_))));
}

#[test]
fn a_root_that_is_not_a_directory_turns_the_disk_cache_off() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("cc");
    std::fs::write(&root, b"a file, not a directory").unwrap();
    assert!(matches!(resolve_dir(&root), Ok(None)));
}

#[test]
fn two_hosts_resolving_one_new_root_at_once_agree_on_one_key() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("cc");
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let root = root.clone();
            std::thread::spawn(move || resolve_dir(&root).unwrap().expect("enabled"))
        })
        .collect();
    let cfgs: Vec<CompileCacheConfig> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    // Same key <=> identical HMAC over a fixed input.
    let engine = wasmtime::Engine::default();
    let fpr = restact_cwasm::Fingerprint::of(&engine);
    let comp = wasmtime::component::Component::from_binary(&engine, &tiny("probe")).unwrap();
    let probe = |c: &CompileCacheConfig| restact_cwasm::seal(c.key(), &fpr, &[9u8; 32], &comp, |a| crate::wasm_exec::component_charge::census_of(a).map(|c| c.encode())).unwrap();
    let first = probe(&cfgs[0]);
    assert!(cfgs.iter().all(|c| probe(c) == first), "the loser reads the winner's key file");
    let mut names: Vec<String> = std::fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert!(names.iter().all(|n| n == "key" || n == "v1"), "no temporary key files left behind: {names:?}");
    assert_eq!(std::fs::metadata(root.join("key")).unwrap().len(), 32);
}

// ---------------------------------------------- T8: location (D2)

#[test]
fn cache_dir_off_and_no_home_or_xdg_disable_the_disk_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().to_str().unwrap();
    let r = CompileCacheConfig::resolve(env_of(&[("RESTACT_COMPILE_CACHE_DIR", "off"), ("HOME", home)]));
    assert!(matches!(r, Ok(None)), "RESTACT_COMPILE_CACHE_DIR=off disables, even with HOME set");
    assert!(matches!(CompileCacheConfig::resolve(env_of(&[])), Ok(None)), "neither HOME nor XDG_CACHE_HOME");
    assert!(!tmp.path().join(".cache").exists(), "nothing was created anywhere");
}

#[test]
fn the_default_root_is_xdg_cache_home_when_absolute_else_home_dot_cache() {
    // Absolute XDG_CACHE_HOME wins.
    let tmp = tempfile::tempdir().unwrap();
    let xdg = tmp.path().join("xdg");
    std::fs::create_dir(&xdg).unwrap();
    std::fs::set_permissions(&xdg, std::fs::Permissions::from_mode(0o700)).unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let cfg = CompileCacheConfig::resolve(env_of(&[
        ("XDG_CACHE_HOME", xdg.to_str().unwrap()),
        ("HOME", home.to_str().unwrap()),
    ]))
    .unwrap()
    .unwrap();
    assert_eq!(cfg.root(), xdg.join("restactd"));
    assert!(!home.join(".cache").exists());

    // A relative XDG_CACHE_HOME is ignored; HOME/.cache/restactd is used.
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let cfg = CompileCacheConfig::resolve(env_of(&[
        ("XDG_CACHE_HOME", "relative/cache"),
        ("HOME", home.to_str().unwrap()),
    ]))
    .unwrap()
    .unwrap();
    assert_eq!(cfg.root(), home.join(".cache").join("restactd"));
    assert_eq!(mode(&home.join(".cache").join("restactd")), 0o700, "created 0700 (D2)");
    assert!(!Path::new("relative").exists());

    // XDG_CACHE_HOME alone (no HOME) is enough.
    let tmp = tempfile::tempdir().unwrap();
    let cfg = CompileCacheConfig::resolve(env_of(&[("XDG_CACHE_HOME", tmp.path().to_str().unwrap())])).unwrap();
    assert!(cfg.is_some(), "an absolute XDG_CACHE_HOME suffices");
    // A relative XDG_CACHE_HOME with no HOME: off.
    assert!(matches!(CompileCacheConfig::resolve(env_of(&[("XDG_CACHE_HOME", "rel")])), Ok(None)));
}

#[test]
fn max_bytes_defaults_to_two_gib_and_honours_the_variable() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("cc");
    let r = root.to_str().unwrap();
    let d = CompileCacheConfig::resolve(env_of(&[("RESTACT_COMPILE_CACHE_DIR", r)])).unwrap().unwrap();
    assert_eq!(d.max_bytes(), 2u64 << 30);
    let c = CompileCacheConfig::resolve(env_of(&[
        ("RESTACT_COMPILE_CACHE_DIR", r),
        ("RESTACT_COMPILE_CACHE_MAX_BYTES", "123456"),
    ]))
    .unwrap()
    .unwrap();
    assert_eq!(c.max_bytes(), 123_456);
}

// -------------------- the disk cache OFF: compiles still work, nothing is written

#[test]
fn with_the_disk_cache_off_compiles_work_and_nothing_is_written() {
    // Everything the default resolution could write to (HOME/.cache/restactd, XDG_CACHE_HOME/restactd)
    // lives under `tmp`; with `off` the walk of `tmp` must find no cache artefact at all.
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let xdg = tmp.path().join("xdg");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&xdg).unwrap();
    let cfg = CompileCacheConfig::resolve(env_of(&[
        ("RESTACT_COMPILE_CACHE_DIR", "off"),
        ("HOME", home.to_str().unwrap()),
        ("XDG_CACHE_HOME", xdg.to_str().unwrap()),
    ]))
    .expect("off is not fatal");
    assert!(cfg.is_none(), "off resolves to no disk cache");
    let data = tmp.path().join("data");
    let store = Arc::new(FsStore::open(&data).unwrap());
    let exec = WasmtimeExecutor::new_with_compile_cache(store, cfg).unwrap();
    exec.compile(&tiny("alpha")).expect("compiles without a cache");
    let s = stats(&exec);
    assert_eq!((s.hits, s.misses, s.rejected), (0, 0, 0));
    let mut stack = vec![tmp.path().to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            assert!(
                name != "restactd" && name != ".cache" && name != "v1" && name != "key" && !name.ends_with(".cwasm"),
                "nothing the cache could write exists with the disk cache off: {p:?}"
            );
            if e.file_type().unwrap().is_dir() {
                stack.push(p);
            }
        }
    }
}

// ----------------------------------------------- T12: boot sweep (D6)

fn age(p: &Path, days: u64) {
    let t = SystemTime::now() - Duration::from_secs(days * 86_400);
    std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
}

fn fake_entry(dir: &Path, n: u8, size: usize, days_old: u64) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let p = dir.join(format!("{}.cwasm", format!("{n:02x}").repeat(32)));
    std::fs::write(&p, vec![n; size]).unwrap();
    age(&p, days_old);
    p
}

fn sweep_fixture(max_bytes: &str) -> (tempfile::TempDir, CompileCacheConfig, restact_cwasm::Fingerprint, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("cc");
    let cfg = CompileCacheConfig::resolve(env_of(&[
        ("RESTACT_COMPILE_CACHE_DIR", root.to_str().unwrap()),
        ("RESTACT_COMPILE_CACHE_MAX_BYTES", max_bytes),
    ]))
    .unwrap()
    .unwrap();
    // A real entry creates the CURRENT fingerprint directory.
    let wasm = tiny("alpha");
    let comp = executor(tempfile::tempdir().unwrap().path(), &cfg).compile(&wasm).unwrap();
    let fpr = restact_cwasm::Fingerprint::of(comp.engine());
    let cur = fp_dir(&root);
    (tmp, cfg, fpr, cur)
}

#[test]
fn the_sweep_removes_stale_other_fingerprint_directories_only() {
    let (_tmp, cfg, fpr, cur) = sweep_fixture("1073741824");
    let v1 = cfg.root().join("v1");
    let stale = v1.join("0000000000000000");
    fake_entry(&stale, 1, 100, 31);
    fake_entry(&stale, 2, 100, 45);
    let recent = v1.join("1111111111111111");
    fake_entry(&recent, 3, 100, 29);
    let mixed = v1.join("2222222222222222");
    fake_entry(&mixed, 4, 100, 90);
    fake_entry(&mixed, 5, 100, 1); // the NEWEST entry decides: this directory stays
    // The current fingerprint's directory is never swept for age, however old.
    age(&entry_in(&cur), 60);

    cfg.sweep(&fpr);

    assert!(!stale.exists(), "a foreign fingerprint dir whose newest entry is over 30 days old is removed");
    assert!(recent.exists(), "29 days is within the window");
    assert!(mixed.exists(), "judged by its newest entry");
    assert!(cur.exists() && entry_in(&cur).exists(), "the current fingerprint is never aged out");
    assert!(cfg.root().join("key").is_file(), "the key is never swept");
}

fn entry_in(dir: &Path) -> PathBuf {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "cwasm"))
        .expect("an entry")
}

#[test]
fn over_the_cap_the_sweep_deletes_oldest_first_down_to_three_quarters() {
    // 6 fake entries of 100_000 bytes + the one small real entry; cap 500_000 => target 375_000.
    // Total ~600k+: delete the 3 oldest (leaves ~300k+real); two would leave ~400k+, still over.
    let (_tmp, cfg, fpr, cur) = sweep_fixture("500000");
    let real = entry_in(&cur);
    assert!(std::fs::metadata(&real).unwrap().len() < 50_000, "the real fixture entry is small");
    let fakes: Vec<PathBuf> = (1..=6u8).map(|n| fake_entry(&cur, 0x10 + n, 100_000, 7 - u64::from(n))).collect();
    // ages: n=1 -> 6 days old (oldest) ... n=6 -> 1 day old (newest fake); the real entry is newest.

    cfg.sweep(&fpr);

    let alive: Vec<bool> = fakes.iter().map(|p| p.exists()).collect();
    assert_eq!(alive, vec![false, false, false, true, true, true], "the oldest three go, the rest stay");
    assert!(real.exists(), "the newest entry survives");
    let total: u64 = std::fs::read_dir(&cur).unwrap().map(|e| e.unwrap().metadata().unwrap().len()).sum();
    assert!(total <= 375_000, "at most three quarters of the cap remain: {total}");
    assert!(total > 300_000 - 1, "and it stopped deleting as soon as it got there: {total}");
    assert!(cfg.root().join("key").is_file());
}

#[test]
fn under_the_cap_the_sweep_deletes_nothing_from_the_current_fingerprint() {
    let (_tmp, cfg, fpr, cur) = sweep_fixture("1073741824");
    let fakes: Vec<PathBuf> = (1..=3u8).map(|n| fake_entry(&cur, 0x20 + n, 10_000, 100)).collect();
    cfg.sweep(&fpr);
    assert!(fakes.iter().all(|p| p.exists()));
}

/// `levels` nested directories named `a` below `top`, built with `mkdirat` on a held handle.
fn deep_chain(top: &Path, levels: usize) {
    use rustix::fs::{mkdirat, openat, Mode, OFlags, CWD};
    let flags = OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let mut cur = openat(CWD, top, flags, Mode::empty()).expect("open the chain's top");
    for _ in 0..levels {
        mkdirat(&cur, "a", Mode::RWXU).expect("mkdirat");
        cur = openat(&cur, "a", flags, Mode::empty()).expect("open the new level");
    }
}

#[test]
fn the_sweep_never_recurses_into_a_deep_tree_in_a_stale_fingerprint_dir() {
    // The no-recursion proof. A confined container (AppArmor path mediation) refuses a chain
    // deeper than about 4,090 one-character levels, so the proof cannot rely on a huge depth: it
    // runs the sweep on a thread with a 128 KiB stack over 3,000 levels. Any recursive walk needs
    // over 128 KiB at that depth (a frame over 45 bytes) and overflows, aborting the process; the
    // non-recursive sweep uses a few KiB.
    const LEVELS: usize = 3_000;
    const STACK: usize = 128 * 1024;
    // Removes the tree with `rm -r`, which walks with descriptors, even if the test panics.
    // tempfile's drop is std's `remove_dir_all`, which recurses and holds one fd per level.
    struct RmOnDrop(PathBuf);
    impl Drop for RmOnDrop {
        fn drop(&mut self) {
            let _ = std::process::Command::new("rm").arg("-rf").arg(&self.0).status();
        }
    }
    let (tmp, cfg, fpr, _cur) = sweep_fixture("1073741824");
    let _rm = RmOnDrop(tmp.path().to_path_buf());
    let stale = cfg.root().join("v1/0000000000000000");
    let leftover = fake_entry(&stale, 7, 100, 45);
    std::fs::create_dir(stale.join("a")).unwrap();
    deep_chain(&stale.join("a"), LEVELS);
    age_dir(&stale.join("a"), 45);
    age_dir(&stale, 45);

    std::thread::Builder::new()
        .name("small-stack-sweep".into())
        .stack_size(STACK)
        .spawn(move || cfg.sweep(&fpr))
        .unwrap()
        .join()
        .expect("the sweep finished on a small stack");

    assert!(!leftover.exists(), "the regular files of the stale directory were unlinked");
    assert!(stale.join("a").is_dir(), "the subdirectory is left alone, never recursed into");
}

// -------------------------- D8 / process isolation lives in process_exec tests

// ------------------------------------------------------------------------------------------
// Review findings on the sweep and the file handling (restact#323). The threat model is an
// attacker who can plant files in the cache directory: nothing the host does with the root may
// reach outside it, and no planted file may hang or stop the host (D2).
// ------------------------------------------------------------------------------------------

use std::os::unix::fs::symlink;

fn age_dir(p: &Path, days: u64) {
    let t = SystemTime::now() - Duration::from_secs(days * 86_400);
    std::fs::File::open(p).unwrap().set_modified(t).unwrap();
}

/// A directory OUTSIDE any cache root: `olddir/old.bin` (40 days old, so is `olddir`) and a
/// fresh file. A sweep that follows a link into it would delete `olddir`.
struct Victim {
    dir: PathBuf,
    olddir: PathBuf,
    old_file: PathBuf,
    fresh: PathBuf,
}

fn victim_in(tmp: &Path) -> Victim {
    let dir = tmp.join("victim");
    let olddir = dir.join("olddir");
    std::fs::create_dir_all(&olddir).unwrap();
    let old_file = olddir.join("old.bin");
    std::fs::write(&old_file, b"precious").unwrap();
    age(&old_file, 40);
    age_dir(&olddir, 40);
    let fresh = dir.join("fresh.txt");
    std::fs::write(&fresh, b"precious").unwrap();
    Victim { dir, olddir, old_file, fresh }
}

impl Victim {
    fn assert_untouched(&self, why: &str) {
        assert!(self.olddir.is_dir() && self.old_file.is_file(), "{why}: the old directory outside the root was deleted");
        assert!(self.fresh.is_file(), "{why}: the fresh file outside the root was deleted");
    }
}

fn plain_root(tmp: &Path, max_bytes: &str) -> (PathBuf, CompileCacheConfig, restact_cwasm::Fingerprint) {
    let root = tmp.join("cc");
    let cfg = CompileCacheConfig::resolve(env_of(&[
        ("RESTACT_COMPILE_CACHE_DIR", root.to_str().unwrap()),
        ("RESTACT_COMPILE_CACHE_MAX_BYTES", max_bytes),
    ]))
    .unwrap()
    .expect("a fresh private root enables the disk cache");
    let fpr = restact_cwasm::Fingerprint::of(&wasmtime::Engine::default());
    (root, cfg, fpr)
}

#[test]
fn a_symlinked_v1_makes_the_sweep_leave_the_link_target_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, cfg, fpr) = plain_root(tmp.path(), "1073741824");
    let victim = victim_in(tmp.path());
    symlink(&victim.dir, root.join("v1")).unwrap();
    cfg.sweep(&fpr);
    victim.assert_untouched("<root>/v1 is a symlink");
}

#[test]
fn a_symlinked_foreign_fingerprint_dir_makes_the_sweep_leave_the_link_target_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, cfg, fpr) = plain_root(tmp.path(), "1073741824");
    let victim = victim_in(tmp.path());
    // Everything in the victim is old, so a sweep that judges the link's target by its contents
    // finds it stale. It must neither follow the link nor delete through it.
    age(&victim.fresh, 40);
    std::fs::create_dir_all(root.join("v1")).unwrap();
    symlink(&victim.dir, root.join("v1").join("0000000000000000")).unwrap();
    cfg.sweep(&fpr);
    assert!(victim.olddir.is_dir() && victim.old_file.is_file() && victim.fresh.is_file(), "link target intact");
}

#[test]
fn a_symlinked_current_fingerprint_dir_makes_the_sweep_trim_nothing_through_it() {
    let tmp = tempfile::tempdir().unwrap();
    // A cap of 1000 bytes forces trimming of anything the sweep believes is the current directory.
    let (root, cfg, fpr) = plain_root(tmp.path(), "1000");
    let victim = victim_in(tmp.path());
    let big: Vec<PathBuf> = (1..=3u8).map(|n| fake_entry(&victim.dir, 0x40 + n, 100_000, 3)).collect();
    let tmp_file = victim.dir.join(".leftover.tmp");
    std::fs::write(&tmp_file, b"x").unwrap();
    age(&tmp_file, 5);
    std::fs::create_dir_all(root.join("v1")).unwrap();
    symlink(&victim.dir, root.join("v1").join(fpr.prefix())).unwrap();
    cfg.sweep(&fpr);
    assert!(big.iter().all(|p| p.is_file()), "no *.cwasm outside the root was trimmed");
    assert!(tmp_file.is_file(), "no stale *.tmp outside the root was removed");
    victim.assert_untouched("<root>/v1/<current> is a symlink");
}

#[test]
fn a_symlinked_root_turns_the_disk_cache_off_and_touches_nothing_behind_the_link() {
    // Decision (ADR-0119 D2: "a directory owned by the effective uid"): the root is checked
    // WITHOUT following a final symlink. A link there means the directory is not the one the
    // operator created, so the disk cache is off with a warning (Ok(None), not fatal), and no key
    // or directory is created behind the link.
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real-root");
    std::fs::create_dir(&real).unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
    let stale = real.join("v1/0000000000000000");
    std::fs::create_dir_all(&stale).unwrap();
    let entry = fake_entry(&stale, 7, 10, 40);
    let link = tmp.path().join("link-root");
    symlink(&real, &link).unwrap();
    let r = CompileCacheConfig::resolve(env_of(&[("RESTACT_COMPILE_CACHE_DIR", link.to_str().unwrap())]));
    assert!(matches!(r, Ok(None)), "a symlinked root disables the disk cache, not fatal: {r:?}");
    assert!(!real.join("key").exists(), "no key is created behind the link");
    assert!(entry.exists(), "nothing behind the link was touched");
}

// ---------------------------------------------------------- FIFOs never hang anything

fn mkfifo(path: &Path) {
    let st = std::process::Command::new("mkfifo").arg(path).status().expect("mkfifo is on PATH");
    assert!(st.success(), "mkfifo {path:?}");
}

/// Run `f` on a thread and wait at most 10 s. On a timeout the FIFO at `release` is opened for
/// writing so the stuck thread can finish, then the test fails (it never hangs).
fn within_10s<T: Send + 'static>(what: &str, release: &Path, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(v) => v,
        Err(_) => {
            let _ = std::fs::OpenOptions::new().read(true).write(true).open(release);
            panic!("{what}: still blocked after 10 s (a FIFO must be rejected without being opened blocking)");
        }
    }
}

#[test]
fn a_fifo_at_an_entry_path_is_rejected_and_the_component_still_loads() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cfg_in(tmp.path());
    let wasm = tiny("alpha");
    executor(tempfile::tempdir().unwrap().path(), &cfg).compile(&wasm).unwrap();
    let entry = entry_path(cfg.root(), &wasm);
    std::fs::remove_file(&entry).unwrap();
    mkfifo(&entry);

    let data = tempfile::tempdir().unwrap();
    let exec = executor(data.path(), &cfg);
    let bytes = wasm.clone();
    let (ok, s) = within_10s("loading a component whose entry path is a FIFO", &entry, move || {
        let ok = exec.compile(&bytes).is_ok();
        (ok, stats(&exec))
    });
    assert!(ok, "the component is still returned (recompiled)");
    assert_eq!(s.hits, 0, "a FIFO is never a hit");
    assert_eq!(s.hits + s.misses + s.rejected, 1, "exactly one lookup outcome: {s:?}");
    assert!(s.rejected + s.misses == 1, "rejected (not a regular file) or recompiled: {s:?}");
}

#[test]
fn a_fifo_at_the_default_key_path_disables_the_cache_promptly() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("cc");
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let key = root.join("key");
    mkfifo(&key);
    let r2 = root.clone();
    let r = within_10s("resolving with a FIFO at <root>/key", &key, move || {
        CompileCacheConfig::resolve(env_of(&[("RESTACT_COMPILE_CACHE_DIR", r2.to_str().unwrap())])).map(|c| c.is_some())
    });
    assert_eq!(r, Ok(false), "D3: a default key that is not a regular file turns the disk cache off (not fatal)");
}

#[test]
fn a_fifo_as_the_operator_key_file_is_a_prompt_fatal_error() {
    let tmp = tempfile::tempdir().unwrap();
    let kf = tmp.path().join("operator.key");
    mkfifo(&kf);
    let root = tmp.path().join("cc");
    let (kf2, root2) = (kf.clone(), root.clone());
    let r = within_10s("resolving with a FIFO as RESTACT_COMPILE_CACHE_KEY_FILE", &kf, move || {
        CompileCacheConfig::resolve(env_of(&[
            ("RESTACT_COMPILE_CACHE_DIR", root2.to_str().unwrap()),
            ("RESTACT_COMPILE_CACHE_KEY_FILE", kf2.to_str().unwrap()),
        ]))
        .map(|c| c.is_some())
    });
    let e = r.expect_err("an operator key that is not a regular file is fatal (D3), and does not hang");
    assert!(e.contains("RESTACT_COMPILE_CACHE_KEY_FILE"), "names the variable: {e}");
}

// ---------------------------------------------------------- the write-side size cap (D4)

/// A component whose compiled artifact exceeds a small TEST entry cap (the config seam
/// `with_max_entry_bytes`): a core module with a `data_len`-byte non-zero data segment,
/// hand-encoded. (It used to be sized past the real 160 MiB cap, about 0.7 GB peak.)
fn huge_component(data_len: usize) -> Vec<u8> {
    fn leb(mut n: usize, out: &mut Vec<u8>) {
        loop {
            let b = (n & 0x7f) as u8;
            n >>= 7;
            if n == 0 {
                out.push(b);
                return;
            }
            out.push(b | 0x80);
        }
    }
    let mut module = b"\0asm\x01\0\0\0".to_vec();
    // memory section: one memory, no max, min pages
    let pages = data_len.div_ceil(65_536) + 1;
    let mut mem = vec![1u8, 0x00];
    leb(pages, &mut mem);
    module.push(5);
    leb(mem.len(), &mut module);
    module.extend_from_slice(&mem);
    // data section: one active segment at offset 0
    let mut data = vec![1u8, 0x00, 0x41, 0x00, 0x0b];
    leb(data_len, &mut data);
    data.extend(std::iter::repeat_n(0xA5u8, data_len));
    module.push(11);
    leb(data.len(), &mut module);
    module.extend_from_slice(&data);
    let mut comp = b"\0asm\x0d\0\x01\0".to_vec();
    comp.push(1); // core module section
    leb(module.len(), &mut comp);
    comp.extend_from_slice(&module);
    comp
}

#[test]
fn an_entry_larger_than_the_entry_cap_is_never_written() {
    const ENTRY_CAP: usize = 1024 * 1024; // the test cap, set through `with_max_entry_bytes`
    let wasm = huge_component(ENTRY_CAP + (ENTRY_CAP / 16));
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cfg_in(tmp.path()).with_max_entry_bytes(ENTRY_CAP as u64);
    let data = tempfile::tempdir().unwrap();
    let exec = executor(data.path(), &cfg);
    let comp = exec.compile(&wasm).expect("the oversized component still compiles and loads");
    // Guard against a vacuous pass: the sealed entry would really exceed the cap.
    assert!(comp.serialize().unwrap().len() > ENTRY_CAP, "the fixture's artifact exceeds the entry cap");
    let on_disk: Vec<PathBuf> = std::fs::read_dir(cfg.root().join("v1"))
        .map(|d| d.flatten().flat_map(|f| std::fs::read_dir(f.path()).into_iter().flatten().flatten().map(|e| e.path())).collect())
        .unwrap_or_default();
    assert!(
        on_disk.iter().all(|p| p.metadata().map(|m| m.len() <= ENTRY_CAP as u64).unwrap_or(true)),
        "no entry above the read-side cap is written (it could never be read back): {on_disk:?}"
    );
}

#[test]
fn off_in_any_case_disables_the_disk_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().to_str().unwrap();
    for v in ["OFF", "Off", "oFF"] {
        let r = CompileCacheConfig::resolve(env_of(&[("RESTACT_COMPILE_CACHE_DIR", v), ("HOME", home)]));
        assert!(matches!(r, Ok(None)), "RESTACT_COMPILE_CACHE_DIR={v} disables the disk cache");
    }
    assert!(!tmp.path().join(".cache").exists(), "nothing was created");
}

// ------------------------------------------------------------------------------------------
// Re-review R3 (restact#323): a cache WRITE never reaches outside the root and never goes into
// a directory an untrusted party could write. The required implementation is descriptor-relative
// (open_dir(root), mkdirat + open_dir_at for v1 and the fingerprint dir, openat O_CREAT|O_EXCL|
// O_NOFOLLOW 0600, renameat), which closes the check-then-use race by construction; what a test
// can pin is the static outcome.
// ------------------------------------------------------------------------------------------

/// Compile `wasm` twice on one executor and return its counters. A refused cache write is pinned
/// by the deterministic `refused_writes` counter (once per path, like the warning), never by
/// capturing a log: a callsite another test thread hit without a subscriber caches
/// `Interest::never`, which made log capture flaky in the full suite.
fn compile_twice(exec: &WasmtimeExecutor, wasm: &[u8]) -> CompileCacheStats {
    exec.compile(wasm).expect("a refused cache write never fails the load");
    exec.compile(wasm).expect("nor the second");
    stats(exec)
}

fn real_fp_name(wasm: &[u8]) -> String {
    let probe = tempfile::tempdir().unwrap();
    let cfg = cfg_in(probe.path());
    executor(tempfile::tempdir().unwrap().path(), &cfg).compile(wasm).unwrap();
    fp_dir(cfg.root()).file_name().unwrap().to_string_lossy().into_owned()
}

fn empty_victim(tmp: &Path) -> PathBuf {
    let v = tmp.join("victim");
    std::fs::create_dir(&v).unwrap();
    std::fs::set_permissions(&v, std::fs::Permissions::from_mode(0o700)).unwrap();
    v
}

#[test]
fn a_write_never_creates_anything_behind_a_symlinked_v1_and_warns_once() {
    let wasm = tiny("alpha");
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cfg_in(tmp.path());
    let victim = empty_victim(tmp.path());
    symlink(&victim, cfg.root().join("v1")).unwrap();
    let exec = executor(tempfile::tempdir().unwrap().path(), &cfg);
    let s = compile_twice(&exec, &wasm);
    let behind: Vec<_> = std::fs::read_dir(&victim).unwrap().flatten().map(|e| e.path()).collect();
    assert!(behind.is_empty(), "nothing was created behind the v1 link: {behind:?}");
    assert_eq!(s.refused_writes, 1, "the refused write is counted once for the same entry path: {s:?}");
}

#[test]
fn a_write_never_goes_through_a_symlinked_fingerprint_dir() {
    let wasm = tiny("alpha");
    let fp = real_fp_name(&wasm);
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cfg_in(tmp.path());
    let victim = empty_victim(tmp.path());
    std::fs::create_dir_all(cfg.root().join("v1")).unwrap();
    symlink(&victim, cfg.root().join("v1").join(&fp)).unwrap();
    let exec = executor(tempfile::tempdir().unwrap().path(), &cfg);
    let s = compile_twice(&exec, &wasm);
    let behind: Vec<_> = std::fs::read_dir(&victim).unwrap().flatten().map(|e| e.path()).collect();
    assert!(behind.is_empty(), "no entry or temporary file behind the fingerprint link: {behind:?}");
    assert_eq!(s.refused_writes, 1, "the refused write is counted once: {s:?}");
}

// Decision (D2's spirit: a directory an untrusted party can write is not trusted): a `v1` or
// fingerprint directory with a group or other write bit is not written into. The component still
// loads (recompiled), the write is skipped with one warning; the rest of the cache is unaffected.
#[test]
fn a_group_or_other_writable_v1_or_fingerprint_dir_is_not_written_into() {
    let wasm = tiny("alpha");
    let fp = real_fp_name(&wasm);
    for (label, bad_mode_on_v1) in [("v1", true), ("fingerprint dir", false)] {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_in(tmp.path());
        let v1 = cfg.root().join("v1");
        let fpd = v1.join(&fp);
        std::fs::create_dir_all(&fpd).unwrap();
        std::fs::set_permissions(&v1, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&fpd, std::fs::Permissions::from_mode(0o700)).unwrap();
        let bad = if bad_mode_on_v1 { &v1 } else { &fpd };
        std::fs::set_permissions(bad, std::fs::Permissions::from_mode(0o770)).unwrap();
        let exec = executor(tempfile::tempdir().unwrap().path(), &cfg);
        let s = compile_twice(&exec, &wasm);
        let written: Vec<_> = std::fs::read_dir(&fpd).unwrap().flatten().map(|e| e.path()).collect();
        assert!(written.is_empty(), "{label} is group-writable: nothing may be written into the cache: {written:?}");
        assert_eq!(s.refused_writes, 1, "{label}: the refused write is counted once: {s:?}");
    }
}

// ------------------------------------------- restact#381: a reset re-registers runners warm

#[test]
fn reset_then_register_script_runtime_does_not_recompile_or_reload_the_runner() {
    use crate::store::Store as _;
    // Needs a component that fits the plugin world (so the pre-instantiation is cached): the
    // real JS runner, as process_exec's tests do; skipped when it is not built.
    let Ok(wasm) = std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"),
    ) else {
        if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
            panic!("RESTACT_REQUIRE_JS=1 but js-runner.wasm unavailable");
        }
        eprintln!("SKIP: js_runner.wasm not built");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cfg_in(tmp.path());
    let data = tempfile::tempdir().unwrap();
    let store = Arc::new(FsStore::open(data.path()).unwrap());
    let exec = WasmtimeExecutor::new_with_compile_cache(store.clone(), Some(cfg.clone())).unwrap();
    let sha = exec.register_script_runtime("text/javascript", &wasm).expect("first register");
    assert_eq!(exec.script_languages(), ["text/javascript"]);
    let before = stats(&exec);
    assert_eq!(before.hits + before.misses, 1, "the first registration loads the component once");

    exec.reset().expect("reset");
    // The reset guarantee: the wipe drops the registration and the blob (a fresh boot's state)...
    assert!(exec.script_languages().is_empty(), "reset clears the runner registration");
    assert!(store.get_blob(&sha).unwrap().is_none(), "reset wipes the stored runner blob");
    let again = exec.register_script_runtime("text/javascript", &wasm).expect("register after reset");
    assert_eq!(again, sha, "same runner hash");
    // ...and the warm re-registration restores exactly what a fresh boot registers.
    assert_eq!(exec.script_languages(), ["text/javascript"]);
    assert_eq!(store.get_blob(&sha).unwrap().as_deref(), Some(&wasm[..]), "blob re-stored");
    let after = stats(&exec);
    assert_eq!(
        (after.hits, after.misses, after.rejected),
        (before.hits, before.misses, before.rejected),
        "pre_cache already holds the runner (content-addressed, survives reset): no second load"
    );
    // Stale-runner pin: a byte-distinct runner (valid trailing custom section "x") is a NEW
    // runner, not the warm one: it compiles (one more miss), gets its own hash, and becomes
    // the registered runtime.
    let mut distinct = wasm.clone();
    distinct.extend_from_slice(&[0x00, 0x02, 0x01, b'x']);
    let other = exec
        .register_script_runtime("text/javascript", &distinct)
        .expect("a byte-distinct runner registers");
    assert_ne!(other, sha, "different bytes, different hash");
    assert_eq!(other, sha_hex(&distinct));
    let last = stats(&exec);
    assert_eq!(last.misses, after.misses + 1, "the distinct runner is compiled, not served warm: {last:?}");
    assert_eq!(exec.script_runner_sha("text/javascript").as_deref(), Some(other.as_str()));
}

// ==========================================================================================
// ADR-0172: the runtime bound on the disk cache. Every cell here goes through `CompileCache`
// and `load_component` directly, on a cache built per role: `Server` is the config as resolved,
// `Worker` one built through `from_parent` (a worker's cache is the same bound under the
// parent's cap). Caps are multiples of a measured entry, never constants.
// ==========================================================================================

mod bound {
    use super::*;
    use std::os::unix::fs::{symlink, DirBuilderExt};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Mutex;

    use rustix::fs::FlockOperation;
    use tracing_subscriber::layer::SubscriberExt as _;
    use wasmtime::component::Component;

    use crate::compile_cache::{load_component, CompileCache, FailPoint, StageGate};
    use crate::telemetry::test_capture::CaptureLayer;

    pub(super) const PAGE: u64 = 4096;

    /// The largest cap at which the per-entry floor is one block, so a cell that compares the total with a
    /// 4 KiB-rounded sum is unaffected by it.
    pub(super) const ROOMY: u64 = 16_384 * PAGE;

    pub(super) fn round_up(n: u64) -> u64 {
        n.div_ceil(PAGE) * PAGE
    }

    #[derive(Clone, Copy, Debug)]
    pub(super) enum Role {
        Server,
        Worker,
    }

    pub(super) const ROLES: [Role; 2] = [Role::Server, Role::Worker];

    pub(super) fn engine() -> wasmtime::Engine {
        let data = tempfile::tempdir().unwrap();
        let store = Arc::new(FsStore::open(data.path()).unwrap());
        let exec = WasmtimeExecutor::new_with_compile_cache(store, None).unwrap();
        exec.compile(&tiny("probe")).unwrap().engine().clone()
    }

    pub(super) fn cfg_cap(dir: &Path, cap: u64) -> CompileCacheConfig {
        let root = dir.join("cc");
        CompileCacheConfig::resolve(env_of(&[
            ("RESTACT_COMPILE_CACHE_DIR", root.to_str().unwrap()),
            ("RESTACT_COMPILE_CACHE_MAX_BYTES", &cap.to_string()),
        ]))
        .expect("resolve is not fatal")
        .expect("a fresh private root enables the disk cache")
    }

    pub(super) fn cache_for(role: Role, cfg: &CompileCacheConfig, engine: &wasmtime::Engine) -> CompileCache {
        let cfg = match role {
            Role::Server => cfg.clone(),
            Role::Worker => {
                let (root, key) = cfg.for_worker();
                CompileCacheConfig::from_parent(&root, &key).expect("the parent's root and key").with_max_bytes(cfg.max_bytes())
            }
        };
        CompileCache::for_engine(cfg, engine)
    }

    pub(super) fn server(cfg: &CompileCacheConfig, engine: &wasmtime::Engine) -> CompileCache {
        cache_for(Role::Server, cfg, engine)
    }

    /// The component `i`'s bytes: a fixed-width name, so every entry measures alike.
    pub(super) fn comp(i: usize) -> Vec<u8> {
        tiny(&format!("c{i:03}"))
    }

    pub(super) fn load(cache: &CompileCache, engine: &wasmtime::Engine, bytes: &[u8]) -> Component {
        let (c, _) = load_component(Some(cache), engine, bytes).expect("a bound never fails the call");
        let exports: Vec<String> = c.component_type().exports(engine).map(|(n, _)| n.to_string()).collect();
        assert_eq!(exports.len(), 1, "the call got a working component: {exports:?}");
        c
    }

    /// The sealed length of `bytes`' entry, measured by writing one into a scratch root.
    pub(super) fn entry_len(engine: &wasmtime::Engine, bytes: &[u8]) -> u64 {
        let tmp = tempfile::tempdir().unwrap();
        let cache = server(&cfg_cap(tmp.path(), 1 << 30), engine);
        load(&cache, engine, bytes);
        std::fs::metadata(fpd(&cache).join(format!("{}.cwasm", sha_hex(bytes)))).expect("the scratch entry was written").len()
    }

    /// One entry's rounded size, the unit every cap below is a multiple of.
    pub(super) fn measured(engine: &wasmtime::Engine) -> u64 {
        round_up(entry_len(engine, &comp(0)))
    }

    pub(super) fn fpd(cache: &CompileCache) -> PathBuf {
        cache.config().root().join("v1").join(cache.fingerprint().prefix())
    }

    pub(super) fn make_fp_dir(cache: &CompileCache) -> PathBuf {
        let dir = fpd(cache);
        for d in [dir.parent().unwrap().to_path_buf(), dir.clone()] {
            if !d.exists() {
                std::fs::DirBuilder::new().mode(0o700).create(&d).unwrap();
            }
        }
        dir
    }

    pub(super) fn listing(dir: &Path) -> Vec<(String, std::fs::Metadata)> {
        std::fs::read_dir(dir)
            .map(|d| {
                d.flatten()
                    .filter_map(|e| Some((e.file_name().to_string_lossy().into_owned(), std::fs::symlink_metadata(e.path()).ok()?)))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(super) fn cwasm_files(dir: &Path) -> Vec<PathBuf> {
        listing(dir).into_iter().filter(|(n, m)| n.ends_with(".cwasm") && m.is_file()).map(|(n, _)| dir.join(n)).collect()
    }

    pub(super) fn entries_sum(dir: &Path) -> u64 {
        listing(dir).iter().filter(|(n, m)| n.ends_with(".cwasm") && m.is_file()).map(|(_, m)| round_up(m.len())).sum()
    }

    pub(super) fn inflight_files(dir: &Path) -> Vec<String> {
        listing(&dir.join("inflight")).into_iter().map(|(n, _)| n).collect()
    }

    /// The directory's sum as the bound sees it under its lock: entries rounded, in-flight files at their size.
    pub(super) fn dir_sum(dir: &Path) -> u64 {
        entries_sum(dir) + listing(&dir.join("inflight")).iter().map(|(_, m)| m.len()).sum::<u64>()
    }

    /// The L every in-flight file's name carries (`<hex>.<L>.tmp`).
    pub(super) fn inflight_reserved(dir: &Path) -> u64 {
        inflight_files(dir).iter().filter_map(|n| n.split('.').nth(1)?.parse::<u64>().ok()).sum()
    }

    /// The running total in `bound`; `None` when the file is absent, short or has the wrong magic.
    pub(super) fn stored_total(dir: &Path) -> Option<u64> {
        let b = std::fs::read(dir.join("bound")).ok()?;
        (b.len() == 16 && b.starts_with(b"RACCBND1")).then(|| u64::from_le_bytes(b[8..16].try_into().unwrap()))
    }

    pub(super) fn write_bound(dir: &Path, total: u64) {
        let p = dir.join("bound");
        std::fs::write(&p, [b"RACCBND1".as_slice(), &total.to_le_bytes()].concat()).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// Forget the running total, as a deleted `bound` does.
    pub(super) fn drop_bound(dir: &Path) {
        assert!(dir.join("bound").is_file(), "the writes created the bound file: {:?}", listing(dir));
        std::fs::remove_file(dir.join("bound")).unwrap();
    }

    pub(super) fn present(dir: &Path, bytes: &[u8]) -> bool {
        dir.join(format!("{}.cwasm", sha_hex(bytes))).is_file()
    }

    pub(super) fn path_of(dir: &Path, bytes: &[u8]) -> PathBuf {
        dir.join(format!("{}.cwasm", sha_hex(bytes)))
    }

    pub(super) fn mtime(p: &Path) -> SystemTime {
        std::fs::metadata(p).unwrap().modified().unwrap()
    }

    pub(super) fn set_mtime(p: &Path, t: SystemTime) {
        std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
    }

    pub(super) fn aged_secs(p: &Path, secs: u64) {
        set_mtime(p, SystemTime::now() - Duration::from_secs(secs));
    }

    pub(super) fn within(a: SystemTime, b: SystemTime, secs: u64) -> bool {
        let d = a.duration_since(b).unwrap_or_else(|e| e.duration());
        d < Duration::from_secs(secs)
    }

    pub(super) fn skipped_n(cache: &CompileCache, needle: &str) -> u64 {
        cache.skipped_by_reason().iter().filter(|(k, _)| k.contains(needle)).map(|(_, v)| *v).sum()
    }

    pub(super) fn errno(e: rustix::io::Errno) -> i32 {
        e.raw_os_error()
    }

    /// Wait until `gate` has seen `n` writers; fail loudly when the pause point was never reached.
    pub(super) fn wait_entered(gate: &StageGate, n: usize, release: bool) {
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while gate.entered() < n {
            if std::time::Instant::now() > end {
                if release {
                    gate.release();
                }
                panic!(
                    "{} of {n} writers reached the pause point between the reserve and the bulk write: \
                     the seam's call site is missing or the write does not park there",
                    gate.entered()
                );
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub(super) fn hold_flock(path: &Path) -> std::fs::File {
        let f = std::fs::File::options().read(true).write(true).open(path).unwrap();
        rustix::fs::flock(&f, FlockOperation::NonBlockingLockExclusive).expect("the test takes the lock");
        f
    }

    /// Events captured on this thread while `f` runs.
    pub(super) fn capturing<T>(f: impl FnOnce() -> T) -> (T, CaptureLayer) {
        crate::telemetry::test_capture::keep_callsite_registry_in_many_mode();
        let layer = CaptureLayer::new();
        let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
        let out = f();
        drop(guard);
        (out, layer)
    }

    pub(super) fn messages(layer: &CaptureLayer, level: &str) -> Vec<String> {
        layer
            .events()
            .into_iter()
            .filter(|e| e.level == level)
            .map(|e| e.fields.get("message").cloned().unwrap_or_default())
            .collect()
    }

    // ---------------------------------------------------------------- the bound and the pass

    #[test]
    fn a_flood_of_distinct_components_stays_under_the_cap() {
        let engine = engine();
        let e = measured(&engine);
        for role in ROLES {
            let tmp = tempfile::tempdir().unwrap();
            let cap = 6 * e;
            let cache = cache_for(role, &cfg_cap(tmp.path(), cap), &engine);
            let dir = fpd(&cache);
            let mut passes_seen = 0;
            for i in 0..40 {
                let w = comp(i);
                load(&cache, &engine, &w);
                let sum = dir_sum(&dir);
                assert!(sum <= cap, "{role:?}: after compile {i} the directory holds {sum} bytes over the {cap}-byte cap");
                assert!(present(&dir, &w), "{role:?}: the newest entry survives its own pass (compile {i})");
                let p = cache.stats().passes;
                if p > passes_seen {
                    assert!(sum <= cap / 4 * 3 + e, "{role:?}: a pass leaves the sum at the low-water mark: {sum}");
                    assert!(sum + e > cap / 4 * 3, "{role:?}: a pass deletes no more than it needs: {sum}");
                }
                passes_seen = p;
            }
            assert!(passes_seen >= 1, "{role:?}: forty entries over a six-entry cap ran a pass");
            assert!(cache.stats().evicted >= 1, "{role:?}: and evicted entries");
        }
    }

    #[test]
    fn concurrent_writers_never_pass_the_cap() {
        let engine = engine();
        let e = measured(&engine);
        let tmp = tempfile::tempdir().unwrap();
        let cap = 8 * e;
        let cfg = cfg_cap(tmp.path(), cap);
        // Two caches on one root have separate descriptors, which flock treats as separate processes.
        let caches: Vec<Arc<CompileCache>> = (0..2).map(|_| Arc::new(server(&cfg, &engine))).collect();
        let dir = fpd(&caches[0]);
        let calls = Arc::new(AtomicU64::new(0));
        let violations = Arc::new(Mutex::new(Vec::<String>::new()));
        for c in &caches {
            let (calls, violations) = (calls.clone(), violations.clone());
            c.bound_seams().on_locked(move |sum, stored| {
                calls.fetch_add(1, Ordering::SeqCst);
                match stored {
                    Some(t) if sum <= t && sum <= cap => {}
                    other => violations.lock().unwrap().push(format!("sum {sum}, stored {other:?}, cap {cap}")),
                }
            });
        }
        let stop = Arc::new(AtomicBool::new(false));
        let checks = Arc::new(AtomicU64::new(0));
        let checker = {
            let (dir, stop, checks, violations) = (dir.clone(), stop.clone(), checks.clone(), violations.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let Ok(f) = std::fs::File::options().read(true).write(true).open(dir.join("bound")) else {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    };
                    if rustix::fs::flock(&f, FlockOperation::NonBlockingLockExclusive).is_err() {
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    let sum = dir_sum(&dir);
                    checks.fetch_add(1, Ordering::SeqCst);
                    if sum > cap {
                        violations.lock().unwrap().push(format!("at rest: sum {sum} over the {cap}-byte cap"));
                    }
                    drop(f);
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
        };
        std::thread::scope(|s| {
            for t in 0..8usize {
                let cache = caches[t % 2].clone();
                let engine = engine.clone();
                s.spawn(move || {
                    for i in 0..50 {
                        load(&cache, &engine, &tiny(&format!("w{t}-x{i:02}")));
                    }
                });
            }
        });
        stop.store(true, Ordering::SeqCst);
        checker.join().unwrap();
        assert!(calls.load(Ordering::SeqCst) > 0, "the on_locked seam fired: writes reserve under the bound lock");
        assert!(checks.load(Ordering::SeqCst) > 0, "the at-rest checker held the bound lock at least once");
        let v = violations.lock().unwrap();
        assert!(v.is_empty(), "the bound was passed: {:?}", &v[..v.len().min(5)]);
        assert_eq!(stored_total(&dir), Some(entries_sum(&dir)), "the stored total equals the rounded file sum");
        assert!(inflight_files(&dir).is_empty(), "nothing is left in flight");
    }

    #[test]
    fn the_running_total_recovers() {
        let engine = engine();
        // (a, b, e) a missing, short or wrongly-tagged `bound`: the first write scans, deletes nothing.
        for damage in ["missing", "short", "wrong magic"] {
            let tmp = tempfile::tempdir().unwrap();
            let cfg = cfg_cap(tmp.path(), ROOMY);
            let first = server(&cfg, &engine);
            for i in 0..4 {
                load(&first, &engine, &comp(i));
            }
            let dir = fpd(&first);
            let bound = dir.join("bound");
            assert!(bound.is_file(), "{damage}: the writes created the bound file");
            match damage {
                "missing" => std::fs::remove_file(&bound).unwrap(),
                "short" => std::fs::write(&bound, b"RACC").unwrap(),
                _ => std::fs::write(&bound, [b"XXXXXXXX".as_slice(), &9u64.to_le_bytes()].concat()).unwrap(),
            }
            let second = server(&cfg, &engine);
            load(&second, &engine, &comp(9));
            assert_eq!(stored_total(&dir), Some(entries_sum(&dir)), "{damage}: the scan restored the exact total");
            assert_eq!(second.stats().evicted, 0, "{damage}: with room, a scan deletes nothing");
            assert!((0..4).all(|i| present(&dir, &comp(i))) && present(&dir, &comp(9)), "{damage}: every entry survives");
        }
    }

    #[test]
    fn a_zero_total_over_a_full_directory_is_corrected_by_the_boot_pass() {
        // A stored 0 with the files over the cap: the boot pass evicts to the low-water mark and rewrites it.
        let (_tmp, cfg, fpr, cur) = sweep_fixture("500000");
        for n in 1..=8u8 {
            fake_entry(&cur, 0x30 + n, 100_000, 9 - u64::from(n));
        }
        write_bound(&cur, 0);
        cfg.sweep(&fpr);
        assert!(entries_sum(&cur) <= 375_000, "the boot pass evicts to three quarters of the cap: {}", entries_sum(&cur));
        assert_eq!(stored_total(&cur), Some(entries_sum(&cur)), "and rewrites the total from its scan");
    }

    #[test]
    fn entries_deleted_behind_the_cache_s_back_are_not_a_reason_to_evict() {
        let engine = engine();
        // Entries deleted behind the cache's back: the next pass deletes no survivor and corrects the total.
        let e = measured(&engine);
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), 6 * e);
        let first = server(&cfg, &engine);
        for i in 0..5 {
            load(&first, &engine, &comp(i));
        }
        let dir = fpd(&first);
        for i in 0..3 {
            std::fs::remove_file(path_of(&dir, &comp(i))).unwrap();
        }
        let second = server(&cfg, &engine);
        load(&second, &engine, &comp(10));
        load(&second, &engine, &comp(11));
        assert!(second.stats().passes >= 1, "the over-counted total made the second write run a pass");
        assert_eq!(second.stats().evicted, 0, "the scan found room, so it deleted nothing");
        assert!([3, 4, 10, 11].iter().all(|i| present(&dir, &comp(*i))), "every surviving entry is still there");
        assert_eq!(stored_total(&dir), Some(entries_sum(&dir)), "and the pass corrected the total");
    }

    #[test]
    fn a_pass_deletes_dead_in_flight_files_and_keeps_live_ones() {
        let (_tmp, cfg, fpr, cur) = sweep_fixture(&ROOMY.to_string());
        let inflight = cur.join("inflight");
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&inflight).unwrap();
        let hexn = |n: u8| format!("{n:02x}").repeat(32);
        let dead_fresh = inflight.join(format!("{}.8192.tmp", hexn(0x41)));
        let dead_old = inflight.join(format!("{}.8192.tmp", hexn(0x42)));
        let old_format = cur.join(format!(".{}.4242.7.tmp", hexn(0x43)));
        for p in [&dead_fresh, &dead_old, &old_format] {
            std::fs::write(p, vec![1u8; 100]).unwrap();
        }
        age(&dead_old, 2);
        let live = inflight.join(format!("{}.8192.tmp", hexn(0x44)));
        std::fs::write(&live, vec![2u8; 100]).unwrap();
        let _held = hold_flock(&live);

        cfg.sweep(&fpr);

        assert!(!dead_fresh.exists(), "a dead in-flight file is deleted whatever its age (fresh)");
        assert!(!dead_old.exists(), "a dead in-flight file is deleted whatever its age (two days)");
        assert!(!old_format.exists(), "a dead old-format temporary file in the fingerprint directory is deleted too");
        assert!(live.exists(), "a file whose exclusive lock another descriptor holds is a live writer's");
        assert_eq!(
            stored_total(&cur),
            Some(entries_sum(&cur) + 8192),
            "the total counts the entries plus the live file's L, exactly"
        );
    }

    #[test]
    fn the_reservation_comes_first_and_failures_never_undercount() {
        let engine = engine();
        let io = errno(rustix::io::Errno::IO);

        let tmp = tempfile::tempdir().unwrap();
        let cache = server(&cfg_cap(tmp.path(), 1 << 30), &engine);
        cache.bound_seams().force(FailPoint::InflightWrite, io);
        load(&cache, &engine, &comp(0));
        let dir = fpd(&cache);
        assert_eq!(cache.bound_seams().fired(&FailPoint::InflightWrite), 1, "the forced in-flight write failure fired");
        let total = stored_total(&dir).expect("the reservation was recorded in bound");
        assert!(total >= entries_sum(&dir) + inflight_reserved(&dir), "(a) the total never undercounts: {total}");
        assert!(inflight_files(&dir).is_empty(), "(a) the failed writer's in-flight file is gone");
        assert!(!present(&dir, &comp(0)), "(a) and no entry appeared");
    }

    #[test]
    fn a_failed_reservation_write_writes_no_entry() {
        let engine = engine();
        let io = errno(rustix::io::Errno::IO);
        let tmp = tempfile::tempdir().unwrap();
        let cache = server(&cfg_cap(tmp.path(), 1 << 30), &engine);
        cache.bound_seams().force(FailPoint::ReservationWrite, io);
        load(&cache, &engine, &comp(0));
        let dir = fpd(&cache);
        assert_eq!(cache.bound_seams().fired(&FailPoint::ReservationWrite), 1, "the forced reservation failure fired");
        assert!(!present(&dir, &comp(0)), "(b) a write that could not be reserved is not made");
        assert!(inflight_files(&dir).is_empty(), "(b) and leaves no in-flight file");
    }

    #[test]
    fn a_failed_rename_unlinks_its_file_and_never_subtracts_the_old_entry() {
        let engine = engine();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), 1 << 30);
        let first = server(&cfg, &engine);
        load(&first, &engine, &comp(0));
        let dir = fpd(&first);
        let entry = path_of(&dir, &comp(0));
        let mut bad = std::fs::read(&entry).unwrap();
        let mid = bad.len() / 2;
        bad[mid] ^= 1;
        std::fs::write(&entry, &bad).unwrap();
        let before = stored_total(&dir).expect("the first write recorded a total");
        let second = server(&cfg, &engine);
        second.bound_seams().force(FailPoint::Renameat, errno(rustix::io::Errno::IO));
        load(&second, &engine, &comp(0));
        assert_eq!(second.bound_seams().fired(&FailPoint::Renameat), 1, "the forced rename failure fired");
        assert_eq!(std::fs::read(&entry).unwrap(), bad, "(c) the old entry stays");
        assert!(inflight_files(&dir).is_empty(), "(c) the in-flight file is gone");
        assert_eq!(stored_total(&dir), Some(before), "(c) the total is back where it was, with nothing subtracted for the old entry");
    }

    #[test]
    fn a_total_below_the_replaced_entry_clamps_at_zero() {
        let engine = engine();
        let e = measured(&engine);
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), ROOMY);
        let first = server(&cfg, &engine);
        load(&first, &engine, &comp(0));
        let dir = fpd(&first);
        std::fs::write(path_of(&dir, &comp(0)), vec![7u8; (3 * e) as usize]).unwrap();
        write_bound(&dir, e); // below the 3E entry the settle replaces
        let second = server(&cfg, &engine);
        load(&second, &engine, &comp(0));
        assert_eq!(second.stats().rejected, 1, "(d) the planted entry was rejected and rewritten");
        assert_eq!(stored_total(&dir), Some(0), "(d) a settle that subtracts more than the total leaves 0");
    }

    #[test]
    fn the_total_counts_each_entry_rounded_up_to_4_kib() {
        let engine = engine();
        for role in ROLES {
            let tmp = tempfile::tempdir().unwrap();
            let cache = cache_for(role, &cfg_cap(tmp.path(), ROOMY), &engine);
            let dir = fpd(&cache);
            load(&cache, &engine, &comp(0));
            let len = std::fs::metadata(path_of(&dir, &comp(0))).unwrap().len();
            assert_ne!(len % PAGE, 0, "{role:?}: the fixture's sealed length is not a whole page, so rounding is visible");
            assert_eq!(stored_total(&dir), Some(len.div_ceil(PAGE) * PAGE), "{role:?}: one entry counts its length rounded up");
            for i in 1..4 {
                load(&cache, &engine, &comp(i));
            }
            let expect: u64 = cwasm_files(&dir).iter().map(|p| std::fs::metadata(p).unwrap().len().div_ceil(PAGE) * PAGE).sum();
            assert_eq!(stored_total(&dir), Some(expect), "{role:?}: four entries count each one rounded");
        }
    }

    // ----------------------------------------------------------------------- the lifecycle of one write

    #[test]
    fn a_write_that_cannot_fit_still_serves_its_call() {
        let engine = engine();
        let e = measured(&engine);
        for role in ROLES {
            let tmp = tempfile::tempdir().unwrap();
            let cache = cache_for(role, &cfg_cap(tmp.path(), e / 2), &engine);
            let dir = fpd(&cache);
            load(&cache, &engine, &comp(0));
            load(&cache, &engine, &comp(0));
            let s = cache.stats();
            assert_eq!((s.hits, s.misses), (0, 2), "{role:?}: nothing was cached, so both calls compiled");
            assert!(cwasm_files(&dir).is_empty(), "{role:?}: an entry larger than the cap is not written: {:?}", listing(&dir));
            assert_eq!(s.evicted, 0, "{role:?}: and nothing was evicted to make room it could not make");
        }
    }

    #[test]
    fn a_busy_lock_skips_the_write_without_failing_the_call() {
        let engine = engine();
        for role in ROLES {
            let tmp = tempfile::tempdir().unwrap();
            // A default cap: no pass is needed, so the only wait is the lock's.
            let cache = cache_for(role, &cfg_cap(tmp.path(), 2 << 30), &engine);
            let budget = Duration::from_millis(100);
            cache.bound_seams().set_budget(budget);
            load(&cache, &engine, &comp(0));
            let dir = fpd(&cache);
            let bound = dir.join("bound");
            if !bound.exists() {
                // The cache did not create it; the test makes it so the lock exists to be held.
                std::fs::write(&bound, b"").unwrap();
                std::fs::set_permissions(&bound, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
            let held = hold_flock(&bound);
            let started = std::time::Instant::now();
            load(&cache, &engine, &comp(1));
            let took = started.elapsed();
            assert!(!present(&dir, &comp(1)), "{role:?}: a write that cannot take the lock writes nothing");
            assert!(took >= budget - Duration::from_millis(20), "{role:?}: it waited out its budget, polling: {took:?}");
            assert!(took < Duration::from_secs(3), "{role:?}: and then gave up within budget plus the compile: {took:?}");
            assert!(skipped_n(&cache, "busy") >= 1, "{role:?}: the skip is counted as busy: {:?}", cache.skipped_by_reason());
            drop(held);
            load(&cache, &engine, &comp(2));
            assert!(present(&dir, &comp(2)), "{role:?}: once the lock is free the next compile writes");
        }
    }

    #[test]
    fn an_unusable_bound_file_or_a_lock_error_skips_at_once() {
        let engine = engine();
        type Setup = fn(&Path, &Path);
        let variants: Vec<(&str, Setup)> = vec![
            ("bound is a directory", |d, _| std::fs::create_dir(d.join("bound")).unwrap()),
            ("bound is a FIFO", |d, _| mkfifo(&d.join("bound"))),
            ("bound is mode 0666", |d, _| {
                std::fs::write(d.join("bound"), b"").unwrap();
                std::fs::set_permissions(d.join("bound"), std::fs::Permissions::from_mode(0o666)).unwrap();
            }),
            ("bound is a symlink to a file outside the root", |d, o| symlink(o.join("target.txt"), d.join("bound")).unwrap()),
            ("inflight is a file", |d, _| std::fs::write(d.join("inflight"), b"x").unwrap()),
            ("inflight is a symlink to a directory outside the root", |d, o| symlink(o.join("tdir"), d.join("inflight")).unwrap()),
            ("flock fails with ENOLCK", |_, _| {}),
            ("flock fails with EOPNOTSUPP", |_, _| {}),
        ];
        // Every variant runs, so one that already behaves does not hide one that does not.
        let mut problems: Vec<String> = Vec::new();
        for (label, setup) in variants {
            let tmp = tempfile::tempdir().unwrap();
            let outside = tmp.path().join("outside");
            std::fs::create_dir_all(outside.join("tdir")).unwrap();
            std::fs::write(outside.join("target.txt"), b"untouched").unwrap();
            std::fs::set_permissions(outside.join("target.txt"), std::fs::Permissions::from_mode(0o600)).unwrap();
            let target_mtime = mtime(&outside.join("target.txt"));
            let cache = server(&cfg_cap(tmp.path(), 1 << 30), &engine);
            cache.bound_seams().set_budget(Duration::from_secs(2));
            let dir = make_fp_dir(&cache);
            setup(&dir, &outside);
            match label {
                "flock fails with ENOLCK" => cache.bound_seams().force(FailPoint::Flock, errno(rustix::io::Errno::NOLCK)),
                "flock fails with EOPNOTSUPP" => cache.bound_seams().force(FailPoint::Flock, errno(rustix::io::Errno::OPNOTSUPP)),
                _ => {}
            }
            // Warm the compiler outside the timed window: a cold first compile under a loaded suite is not the lock wait this measures.
            let _ = load_component(None, &engine, &comp(0));
            let started = std::time::Instant::now();
            let (_, layer) = capturing(|| load(&cache, &engine, &comp(0)));
            let took = started.elapsed();
            let mut check = |ok: bool, what: String| {
                if !ok {
                    problems.push(format!("{label}: {what}"));
                }
            };
            check(took < Duration::from_secs(1), format!("an unusable lock skips at once, no polling: {took:?}"));
            if label.starts_with("flock") {
                check(cache.bound_seams().fired(&FailPoint::Flock) >= 1, "the forced flock failure never fired".to_string());
            }
            check(cwasm_files(&dir).is_empty(), format!("nothing is written: {:?}", cwasm_files(&dir)));
            let warned = messages(&layer, "WARN").into_iter().filter(|m| m.contains("bound")).count();
            check(warned == 1, format!("one warning names the bound, saw {warned}"));
            check(std::fs::read(outside.join("target.txt")).unwrap() == b"untouched", "the link's target changed".to_string());
            check(mtime(&outside.join("target.txt")) == target_mtime, "the link's target was touched".to_string());
            check(std::fs::read_dir(outside.join("tdir")).unwrap().count() == 0, "something was created behind a link".to_string());
        }
        assert!(problems.is_empty(), "unusable bound handling:\n{}", problems.join("\n"));
    }

    // ------------------------------------------------------------------------------------- the logs

    #[test]
    fn the_rate_limited_line_logs_once_per_minute_per_process() {
        let engine = engine();
        let e = measured(&engine);
        let tmp = tempfile::tempdir().unwrap();
        let cache = server(&cfg_cap(tmp.path(), 6 * e), &engine);
        let (_, layer) = capturing(|| {
            for i in 0..40 {
                load(&cache, &engine, &comp(i));
            }
        });
        assert!(cache.stats().passes >= 2, "the flood ran at least two passes inside the minute");
        let info: Vec<String> = messages(&layer, "INFO").into_iter().filter(|m| m.contains("least recently used")).collect();
        assert_eq!(info.len(), 1, "one info line for the minute: {info:?}");
        assert!(info[0].contains("RESTACT_COMPILE_CACHE_MAX_BYTES"), "it names the variable: {}", info[0]);
        let n: u64 = info[0]
            .split("removed ")
            .nth(1)
            .and_then(|r| r.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("the line carries the entry count: {}", info[0]));
        assert!((1..=cache.stats().evicted).contains(&n), "with the count since the last line: {n}");
        let debug = messages(&layer, "DEBUG").into_iter().filter(|m| m.contains("compile cache")).count();
        assert!(debug >= 1, "the later passes log at debug");
        assert_eq!(messages(&layer, "WARN").len(), 0, "an eviction is not a warning");
    }

    #[test]
    fn writes_skipped_for_in_flight_room_are_counted_on_the_line() {
        let engine = engine();
        let e = measured(&engine);
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), 4 * e); // a quarter of the cap is one entry
        let parked = Arc::new(server(&cfg, &engine));
        let gate = StageGate::new();
        gate.hold();
        parked.bound_seams().set_pause(gate.clone());
        let writer = {
            let (p, engine) = (parked.clone(), engine.clone());
            std::thread::spawn(move || load(&p, &engine, &comp(0)))
        };
        wait_entered(&gate, 1, true);
        let other = server(&cfg, &engine);
        let (_, layer) = capturing(|| load(&other, &engine, &comp(1)));
        gate.release();
        writer.join().unwrap();
        assert_eq!(skipped_n(&other, "too many writes in flight"), 1, "the second write found the quarter taken");
        let lines: Vec<String> =
            messages(&layer, "INFO").into_iter().filter(|m| m.contains("not cached while a quarter of the cap was in flight")).collect();
        assert_eq!(lines.len(), 1, "the skip is reported on the rate-limited line: {:?}", messages(&layer, "INFO"));
    }

    // ------------------------------------------------------------------------ recency and refresh

    #[test]
    fn a_recently_loaded_entry_outlives_older_ones() {
        let engine = engine();
        let e = measured(&engine);
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), 4 * e + e / 2);
        let first = server(&cfg, &engine);
        let mut comps: Vec<(String, Vec<u8>)> = (0..4).map(|i| (sha_hex(&comp(i)), comp(i))).collect();
        for (_, w) in &comps {
            load(&first, &engine, w);
        }
        let dir = fpd(&first);
        // Name order and time order disagree: n3 and n2 are the oldest by time, n0 the oldest by name.
        comps.sort();
        let [n0, a, n2, n3] = [&comps[0].1, &comps[1].1, &comps[2].1, &comps[3].1];
        for (w, secs) in [(n3, 3000), (n2, 2500), (n0, 1500), (a, 1000)] {
            aged_secs(&path_of(&dir, w), secs);
        }
        let before = std::fs::read(path_of(&dir, a)).unwrap();
        let second = server(&cfg, &engine);
        load(&second, &engine, a);
        assert_eq!(second.stats().hits, 1, "A loaded from disk");
        assert!(within(mtime(&path_of(&dir, a)), SystemTime::now(), 10), "a verified load refreshed A's time");
        assert_eq!(std::fs::read(path_of(&dir, a)).unwrap(), before, "and left its bytes unchanged");

        load(&second, &engine, &comp(9)); // 4E + E passes the cap: a pass evicts by time
        assert!(!present(&dir, n3) && !present(&dir, n2), "the two oldest by time go");
        assert!(present(&dir, a), "the refreshed entry stays");
        assert!(present(&dir, n0), "the oldest by name stays: it is not the oldest by time");
        assert!(present(&dir, &comp(9)), "and so does the write that ran the pass");
    }

    #[test]
    fn refreshes_happen_at_most_once_per_ten_seconds() {
        let engine = engine();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), 1 << 30);
        let w = comp(0);
        let first = server(&cfg, &engine);
        load(&first, &engine, &w);
        let path = path_of(&fpd(&first), &w);
        let old = SystemTime::now() - Duration::from_secs(60);
        set_mtime(&path, old);
        load(&server(&cfg, &engine), &engine, &w);
        let refreshed = mtime(&path);
        assert!(refreshed > old + Duration::from_secs(50), "the first load past ten seconds refreshed the time");
        std::thread::sleep(Duration::from_millis(1100));
        load(&server(&cfg, &engine), &engine, &w);
        assert_eq!(mtime(&path), refreshed, "a second load a second later left it alone");
    }

    #[test]
    fn a_rejected_entry_is_not_refreshed() {
        let engine = engine();
        let e = measured(&engine);
        let tmp = tempfile::tempdir().unwrap();
        let w = comp(0);
        let roomy = cfg_cap(tmp.path(), 1 << 30);
        let first = server(&roomy, &engine);
        load(&first, &engine, &w);
        let dir = fpd(&first);
        let path = path_of(&dir, &w);
        let mut bad = std::fs::read(&path).unwrap();
        let mid = bad.len() / 2;
        bad[mid] ^= 1;
        std::fs::write(&path, &bad).unwrap();
        let old = SystemTime::now() - Duration::from_secs(600);
        set_mtime(&path, old);
        // A cap below one entry refuses the rewrite, so the rejected file stays to be looked at.
        let second = server(&cfg_cap(tmp.path(), e / 2), &engine);
        load(&second, &engine, &w);
        let s = second.stats();
        assert_eq!((s.hits, s.rejected), (0, 1), "the tampered entry was rejected");
        assert_eq!(std::fs::read(&path).unwrap(), bad, "the refused rewrite left it in place");
        assert!(within(mtime(&path), old, 2), "a rejected entry is never refreshed");
    }

    #[test]
    fn a_rewrite_is_accounted_once() {
        let engine = engine();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), ROOMY);
        let w = comp(0);
        let first = server(&cfg, &engine);
        load(&first, &engine, &w);
        let dir = fpd(&first);
        let path = path_of(&dir, &w);
        let mut bad = std::fs::read(&path).unwrap();
        let mid = bad.len() / 2;
        bad[mid] ^= 1;
        std::fs::write(&path, &bad).unwrap();
        let second = server(&cfg, &engine);
        load(&second, &engine, &w);
        assert_eq!(second.stats().rejected, 1);
        assert_eq!(
            stored_total(&dir),
            Some(round_up(std::fs::metadata(&path).unwrap().len())),
            "the rewrite left the total at the new entry's rounded size"
        );
    }

    #[test]
    fn the_order_survives_clock_steps() {
        let engine = engine();
        // An entry stamped an hour ahead is refreshed at its first hit, not left to invert the order.
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), 1 << 30);
        let w = comp(0);
        let first = server(&cfg, &engine);
        load(&first, &engine, &w);
        let path = path_of(&fpd(&first), &w);
        set_mtime(&path, SystemTime::now() + Duration::from_secs(3600));
        load(&server(&cfg, &engine), &engine, &w);
        assert!(within(mtime(&path), SystemTime::now(), 60), "a time in the future is refreshed to now");
    }

    #[test]
    fn two_entries_a_millisecond_apart_are_evicted_in_time_order() {
        let (_tmp, cfg, fpr, cur) = sweep_fixture("1073741824");
        let real = entry_in(&cur);
        let real_len = round_up(std::fs::metadata(&real).unwrap().len());
        let whole_second = SystemTime::UNIX_EPOCH + Duration::from_secs((SystemTime::now() - Duration::from_secs(5000)).duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs());
        let older = cur.join(format!("{}.cwasm", "ee".repeat(32))); // sorts AFTER the newer by name
        let newer = cur.join(format!("{}.cwasm", "11".repeat(32)));
        std::fs::write(&older, vec![1u8; 96 * 1024]).unwrap();
        std::fs::write(&newer, vec![2u8; 96 * 1024]).unwrap();
        set_mtime(&older, whole_second + Duration::from_millis(100));
        set_mtime(&newer, whole_second + Duration::from_millis(101));
        let total = real_len + 2 * 96 * 1024;
        let capped = CompileCacheConfig::resolve(env_of(&[
            ("RESTACT_COMPILE_CACHE_DIR", cfg.root().to_str().unwrap()),
            ("RESTACT_COMPILE_CACHE_MAX_BYTES", &(total - 1).to_string()),
        ]))
        .unwrap()
        .unwrap();
        capped.sweep(&fpr);
        assert!(!older.exists(), "the entry a millisecond older goes first");
        assert!(newer.exists() && real.exists(), "the newer one and the newest real entry stay");
    }

    // ----------------------------------------------------- concurrency: one write in two phases

    #[test]
    fn the_bulk_write_runs_outside_the_bound_lock() {
        let engine = engine();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), ROOMY);
        let parked = Arc::new(server(&cfg, &engine));
        let gate = StageGate::new();
        gate.hold();
        parked.bound_seams().set_pause(gate.clone());
        let slow = {
            let (p, engine) = (parked.clone(), engine.clone());
            std::thread::spawn(move || load(&p, &engine, &comp(0)))
        };
        wait_entered(&gate, 1, true);
        let dir = fpd(&parked);

        let other = server(&cfg, &engine);
        let (tx, rx) = std::sync::mpsc::channel();
        let quick = {
            let engine = engine.clone();
            std::thread::spawn(move || {
                load(&other, &engine, &comp(1));
                let _ = tx.send(());
            })
        };
        let finished = rx.recv_timeout(Duration::from_secs(5)).is_ok();
        if !finished {
            gate.release();
        }
        assert!(finished, "another sha's write completes both phases while the first is parked");
        quick.join().unwrap();
        assert!(present(&dir, &comp(1)));

        // A pass during the pause counts the parked file at its L and keeps it.
        cfg.sweep(&fpr_of(&engine));
        let parked_files = inflight_files(&dir);
        assert_eq!(parked_files.len(), 1, "the parked writer's in-flight file survived the pass: {parked_files:?}");
        assert!(parked_files[0].starts_with(&sha_hex(&comp(0))), "and it is the parked sha's: {parked_files:?}");

        gate.release();
        slow.join().unwrap();
        assert!(present(&dir, &comp(0)), "after the resume the entry settles");
        assert!(inflight_files(&dir).is_empty());
        assert_eq!(stored_total(&dir), Some(entries_sum(&dir)), "and the stored total equals the file sum");
    }

    pub(super) fn fpr_of(engine: &wasmtime::Engine) -> restact_cwasm::Fingerprint {
        restact_cwasm::Fingerprint::of(engine)
    }

    #[test]
    fn one_writer_per_sha() {
        let engine = engine();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), ROOMY);
        let parked = Arc::new(server(&cfg, &engine));
        let gate = StageGate::new();
        gate.hold();
        parked.bound_seams().set_pause(gate.clone());
        let first = {
            let (p, engine) = (parked.clone(), engine.clone());
            std::thread::spawn(move || load(&p, &engine, &comp(0)))
        };
        wait_entered(&gate, 1, true);
        let dir = fpd(&parked);
        let second = server(&cfg, &engine);
        load(&second, &engine, &comp(0));
        let n = inflight_files(&dir).len();
        gate.release();
        first.join().unwrap();
        assert_eq!(skipped_n(&second, "being written"), 1, "the second writer of the same bytes skipped");
        assert_eq!(n, 1, "and no second in-flight file appeared");
        assert!(present(&dir, &comp(0)), "the first writer's entry landed");

        // A dead file with this exact name does not block the write: it is reclaimed.
        let abandoner = server(&cfg, &engine);
        abandoner.bound_seams().abandon_writes(1);
        load(&abandoner, &engine, &comp(1));
        assert_eq!(abandoner.bound_seams().abandoned(), 1, "the abandon seam fired: a writer died after its reservation");
        assert_eq!(inflight_files(&dir).len(), 1, "it left its in-flight file behind");
        let reclaimer = server(&cfg, &engine);
        load(&reclaimer, &engine, &comp(1));
        assert!(present(&dir, &comp(1)), "the dead same-name file did not block the write");
        assert_eq!(reclaimer.stats().reclaimed, 1, "it was reclaimed");
        assert!(inflight_files(&dir).is_empty());
        assert_eq!(stored_total(&dir), Some(entries_sum(&dir)), "with its L subtracted exactly");
    }

    #[test]
    fn in_flight_writes_cannot_empty_the_cache() {
        let engine = engine();
        let e = measured(&engine);
        let cap = 16 * e;

        // Twelve entries of known age, with the oldest (H) refreshed last by a load.
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), cap);
        let filler = server(&cfg, &engine);
        let dir = fpd(&filler);
        for i in 0..12 {
            load(&filler, &engine, &comp(i));
        }
        for i in 0..12 {
            aged_secs(&path_of(&dir, &comp(i)), 2400 - 100 * i as u64);
        }
        load(&server(&cfg, &engine), &engine, &comp(0)); // H: now the most recently used

        // Four unpinned writers park after reserving: a quarter of the cap is in flight.
        let parked = Arc::new(server(&cfg, &engine));
        let gate = StageGate::new();
        gate.hold();
        parked.bound_seams().set_pause(gate.clone());
        let writers: Vec<_> = (100..104)
            .map(|i| {
                let (p, engine) = (parked.clone(), engine.clone());
                std::thread::spawn(move || load(&p, &engine, &comp(i)))
            })
            .collect();
        wait_entered(&gate, 4, true);

        // (a) one more unpinned write is skipped, evicts nothing, and still serves its call.
        let probe = server(&cfg, &engine);
        load(&probe, &engine, &comp(200));
        assert_eq!(skipped_n(&probe, "too many writes in flight"), 1, "(a) skipped for in-flight room");
        assert!(!present(&dir, &comp(200)), "(a) and not written");
        assert_eq!(probe.stats().evicted, 0, "(a) it evicted nothing");
        assert_eq!(entries_sum(&dir), 12 * e, "(a) all twelve entries are still there");
        assert!(present(&dir, &comp(0)), "(c) H survives");

        // (d) once the writers settle, writes go ahead and a pass stops at the low-water mark.
        gate.release();
        for w in writers {
            w.join().unwrap();
        }
        assert!((100..104).all(|i| present(&dir, &comp(i))), "(d) the parked writers settled");
        let late = server(&cfg, &engine);
        load(&late, &engine, &comp(201));
        assert!(present(&dir, &comp(201)), "(d) the next write goes ahead");
        assert!(late.stats().evicted >= 1, "(d) by running a pass");
        let after = entries_sum(&dir);
        assert!(after <= cap / 4 * 3, "(d) the pass stops at three quarters of the cap: {after}");
        assert!(after >= cap / 2, "(d) and keeps at least half the cap of the newest entries: {after}");
        assert!(present(&dir, &comp(0)) && (100..104).all(|i| present(&dir, &comp(i))), "(d) H and the newest survive");
        assert!(!present(&dir, &comp(1)), "(d) the oldest are what went");

        // (e) with a quarter of the cap below one entry, a single unpinned write still writes.
        let tmp = tempfile::tempdir().unwrap();
        let small = server(&cfg_cap(tmp.path(), 2 * e), &engine);
        load(&small, &engine, &comp(0));
        assert!(present(&fpd(&small), &comp(0)), "(e) one write with nothing else in flight is cached");

        // (f) in-flight room full of dead files is reclaimed, each L subtracted exactly.
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), cap);
        let dead = server(&cfg, &engine);
        for i in 300..304 {
            dead.bound_seams().abandon_writes(1);
            load(&dead, &engine, &comp(i));
        }
        let dir = fpd(&dead);
        assert_eq!(dead.bound_seams().abandoned(), 4, "(f) four writers died after reserving");
        assert_eq!(inflight_files(&dir).len(), 4, "(f) their files fill the quarter");
        let next = server(&cfg, &engine);
        load(&next, &engine, &comp(310));
        assert!(present(&dir, &comp(310)), "(f) the next unpinned write reclaims them and goes ahead");
        assert_eq!(next.stats().reclaimed, 4, "(f) all four were reclaimed");
        assert!(inflight_files(&dir).is_empty());
        assert_eq!(stored_total(&dir), Some(entries_sum(&dir)), "(f) with each L subtracted exactly");
    }

    #[test]
    fn a_writer_that_dies_between_reserve_and_rename_only_over_counts() {
        let engine = engine();
        let e = measured(&engine);
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), 8 * e);
        let cache = server(&cfg, &engine);
        for i in 0..7 {
            load(&cache, &engine, &comp(i));
        }
        let dir = fpd(&cache);
        let old_total = stored_total(&dir).expect("the first writes recorded a total");
        cache.bound_seams().abandon_writes(1);
        load(&cache, &engine, &comp(7));
        assert_eq!(cache.bound_seams().abandoned(), 1, "the abandon seam fired");
        let files = inflight_files(&dir);
        assert_eq!(files.len(), 1, "the dead writer's file is still in flight");
        let l: u64 = files[0].split('.').nth(1).unwrap().parse().unwrap();
        assert_eq!(stored_total(&dir), Some(old_total + l), "its reservation stays counted: only an over-count");
        assert!(!present(&dir, &comp(7)));

        // Seven entries plus the dead reservation fill the cap while F + L stays within C/4, so the next write runs a pass that reclaims the dead file only.
        let next = server(&cfg, &engine);
        load(&next, &engine, &comp(8));
        assert!(next.stats().passes >= 1, "the over-counted total made the write run a pass");
        assert!(inflight_files(&dir).is_empty(), "the pass deleted the dead file");
        assert_eq!(next.stats().evicted, 0, "and no surviving entry");
        assert!((0..7).all(|i| present(&dir, &comp(i))) && present(&dir, &comp(8)));
        assert_eq!(stored_total(&dir), Some(entries_sum(&dir)), "the total is the file sum again");
    }

    #[test]
    fn a_scan_that_cannot_stat_an_entry_fails_closed() {
        let engine = engine();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), ROOMY);
        let first = server(&cfg, &engine);
        for i in 0..3 {
            load(&first, &engine, &comp(i));
        }
        let dir = fpd(&first);
        let victim = FailPoint::StatEntry(sha_hex(&comp(1)));

        // EIO: the scan cannot tell what is there, so it writes nothing and evicts nothing.
        drop_bound(&dir);
        let eio = server(&cfg, &engine);
        eio.bound_seams().force(victim.clone(), errno(rustix::io::Errno::IO));
        load(&eio, &engine, &comp(5));
        assert!(eio.bound_seams().fired(&victim) >= 1, "the forced stat failure fired during the scan");
        assert!(!present(&dir, &comp(5)), "the write is skipped");
        assert_eq!(stored_total(&dir), None, "and bound reads as unknown");
        assert_eq!(eio.stats().evicted, 0);
        assert!((0..3).all(|i| present(&dir, &comp(i))), "no entry was evicted");

        // ENOENT: the name vanished, so it is skipped and the write goes ahead.
        let gone = server(&cfg, &engine);
        gone.bound_seams().force(victim.clone(), errno(rustix::io::Errno::NOENT));
        load(&gone, &engine, &comp(6));
        assert!(gone.bound_seams().fired(&victim) >= 1, "the forced ENOENT fired");
        assert!(present(&dir, &comp(6)), "a vanished name does not stop the write");

        // A writer parked between reserve and bulk write when the scan fails: its settle writes nothing.
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), ROOMY);
        let parked = Arc::new(server(&cfg, &engine));
        load(&parked, &engine, &comp(0));
        let dir = fpd(&parked);
        let gate = StageGate::new();
        gate.hold();
        parked.bound_seams().set_pause(gate.clone());
        let writer = {
            let (p, engine) = (parked.clone(), engine.clone());
            std::thread::spawn(move || load(&p, &engine, &comp(7)))
        };
        wait_entered(&gate, 1, true);
        drop_bound(&dir);
        let failing = server(&cfg, &engine);
        let stat = FailPoint::StatEntry(sha_hex(&comp(0)));
        failing.bound_seams().force(stat.clone(), errno(rustix::io::Errno::IO));
        load(&failing, &engine, &comp(8));
        assert!(failing.bound_seams().fired(&stat) >= 1, "the scan failed while the writer was parked");
        gate.release();
        writer.join().unwrap();
        assert!(present(&dir, &comp(7)), "the parked writer's entry settled");
        assert_eq!(stored_total(&dir), None, "its subtraction wrote nothing: bound still reads unknown");
        load(&server(&cfg, &engine), &engine, &comp(9));
        assert_eq!(stored_total(&dir), Some(entries_sum(&dir)), "the next write scanned and the total equals the file sum");
    }

    #[test]
    fn the_stale_directory_sweep_removes_inflight() {
        let (tmp, cfg, fpr, _cur) = sweep_fixture("1073741824");
        let v1 = cfg.root().join("v1");
        let hexn = |n: u8| format!("{n:02x}").repeat(32);

        // A foreign directory over 30 days old holding in-flight files is removed whole.
        let stale = v1.join("0000000000000000");
        fake_entry(&stale, 1, 100, 45);
        let inflight = stale.join("inflight");
        std::fs::DirBuilder::new().mode(0o700).create(&inflight).unwrap();
        let file = inflight.join(format!("{}.4096.tmp", hexn(9)));
        std::fs::write(&file, b"x").unwrap();
        age(&file, 45);
        age_dir(&inflight, 45);
        age_dir(&stale, 45);

        // A foreign `inflight` that is a link out of the root is unlinked, never followed.
        let linked = v1.join("1111111111111111");
        fake_entry(&linked, 2, 100, 45);
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let precious = outside.join("precious.txt");
        std::fs::write(&precious, b"precious").unwrap();
        symlink(&outside, linked.join("inflight")).unwrap();
        let st = std::process::Command::new("touch")
            .args(["-h", "-d", "45 days ago"])
            .arg(linked.join("inflight"))
            .status()
            .unwrap();
        assert!(st.success());
        age_dir(&linked, 45);

        cfg.sweep(&fpr);

        assert!(!stale.exists(), "the stale directory goes, in-flight directory and all");
        assert!(!linked.exists(), "and so does the one whose `inflight` was a link");
        assert_eq!(std::fs::read(&precious).unwrap(), b"precious", "the link's target is untouched");
    }

    // ------------------------------------------------ the per-entry floor and a worker pass's budget

    /// `m`, the per-entry floor for `cap`: a block-rounded sixteen-thousandth of it.
    fn floor_of(cap: u64) -> u64 {
        round_up(cap.div_ceil(16_384))
    }

    fn now_ms() -> u64 {
        SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64
    }

    /// `bytes` sealed for `cache`, as a compile with no cache seals it.
    fn seal_for(cfg: &CompileCacheConfig, cache: &CompileCache, engine: &wasmtime::Engine, bytes: &[u8]) -> Vec<u8> {
        let component = Component::from_binary(engine, bytes).unwrap();
        restact_cwasm::seal(cfg.key(), cache.fingerprint(), &sha_raw(bytes), &component, |a| crate::wasm_exec::component_charge::census_of(a).map(|c| c.encode())).unwrap()
    }

    #[test]
    fn small_entries_count_at_the_floor() {
        let engine = engine();
        let e = measured(&engine);
        for role in ROLES {
            // (a) three loads count at m each, not at their rounded size.
            let cap = 1u64 << 30;
            let m = floor_of(cap);
            assert!(m > e, "{role:?}: the floor is above one measured entry ({m} vs {e}), so it is visible");
            let tmp = tempfile::tempdir().unwrap();
            let cfg = cfg_cap(tmp.path(), cap);
            let cache = cache_for(role, &cfg, &engine);
            let dir = fpd(&cache);
            for i in 0..3 {
                load(&cache, &engine, &comp(i));
            }
            assert_eq!(entries_sum(&dir), 3 * e, "{role:?}: the files' rounded sum is 3e");
            assert_eq!(stored_total(&dir), Some(3 * m), "{role:?}: (a) the total counts each at the floor");

            // (b) a writer parked between the reserve and the bulk write carries the floor in its name.
            let parked = Arc::new(cache_for(role, &cfg, &engine));
            let gate = StageGate::new();
            gate.hold();
            parked.bound_seams().set_pause(gate.clone());
            let slow = {
                let (p, engine) = (parked.clone(), engine.clone());
                std::thread::spawn(move || load(&p, &engine, &comp(3)))
            };
            wait_entered(&gate, 1, true);
            let names = inflight_files(&dir);
            let reserved = inflight_reserved(&dir);
            let total = stored_total(&dir);
            gate.release();
            slow.join().unwrap();
            assert_eq!(names.len(), 1, "{role:?}: one writer is in flight: {names:?}");
            assert!(names[0].ends_with(&format!(".{m}.tmp")), "{role:?}: (b) the in-flight name carries the floor: {names:?}");
            assert_eq!(reserved, m, "{role:?}: (b)");
            assert_eq!(total, Some(4 * m), "{role:?}: (b) the total counts the reservation at the floor");
            assert_eq!(stored_total(&dir), Some(4 * m), "{role:?}: and settles at four entries");

            // (c) a rejected entry's rewrite replaces S = m with L = m.
            let path = path_of(&dir, &comp(0));
            let mut bad = std::fs::read(&path).unwrap();
            let mid = bad.len() / 2;
            bad[mid] ^= 1;
            std::fs::write(&path, &bad).unwrap();
            let again = cache_for(role, &cfg, &engine);
            load(&again, &engine, &comp(0));
            assert_eq!(again.stats().rejected, 1, "{role:?}: the planted entry was rejected and rewritten");
            assert_eq!(stored_total(&dir), Some(4 * m), "{role:?}: (c) the rewrite left the total where it was");

            // (d) at 64 MiB the floor is one block, so the same entries count at their rounded size.
            let tmp = tempfile::tempdir().unwrap();
            let small = cache_for(role, &cfg_cap(tmp.path(), ROOMY), &engine);
            for i in 0..3 {
                load(&small, &engine, &comp(i));
            }
            assert_eq!(stored_total(&fpd(&small)), Some(3 * e), "{role:?}: (d) at the floor of one block they count 3e");
        }
    }

    #[test]
    fn a_full_directory_holds_at_most_16384_entries() {
        let engine = engine();
        for cap in [1u64 << 30, 16u64 << 30] {
            let m = floor_of(cap);
            let tmp = tempfile::tempdir().unwrap();
            let cache = server(&cfg_cap(tmp.path(), cap), &engine);
            let dir = make_fp_dir(&cache);
            let base = SystemTime::now() - Duration::from_secs(100_000);
            for i in 0..16_384u64 {
                let p = dir.join(format!("{:064x}.cwasm", i + 1));
                std::fs::File::create(&p).unwrap().set_modified(base + Duration::from_secs(i)).unwrap();
            }
            load(&cache, &engine, &comp(0));
            assert_eq!(cache.stats().evicted, 4097, "cap {cap}: 16,384 empty entries count at m each, which is the cap");
            assert!(
                (0..4097u64).all(|i| !dir.join(format!("{:064x}.cwasm", i + 1)).exists()),
                "cap {cap}: the 4,097 oldest are gone"
            );
            assert!(dir.join(format!("{:064x}.cwasm", 4098)).exists(), "cap {cap}: the next one stays");
            assert!(present(&dir, &comp(0)), "cap {cap}: the new entry is present");
            assert_eq!(cwasm_files(&dir).len(), 12_288, "cap {cap}: 12,288 entries remain");
            assert_eq!(stored_total(&dir), Some(12_288 * m), "cap {cap}: the total is entries times m");
        }
    }

    /// A worker cache at 1 GiB with `n` sparse 1 MiB entries (counted total exactly C), oldest by index.
    struct Budgeted {
        _tmp: tempfile::TempDir,
        cache: CompileCache,
        dir: PathBuf,
        bytes: Vec<u8>,
        sealed: Vec<u8>,
    }

    fn budgeted(engine: &wasmtime::Engine, entries: u64) -> Budgeted {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), 1 << 30);
        let cache = cache_for(Role::Worker, &cfg, engine);
        let dir = make_fp_dir(&cache);
        let base = SystemTime::now() - Duration::from_secs(100_000);
        for i in 0..entries {
            let f = std::fs::File::create(dir.join(format!("{:064x}.cwasm", i + 1))).unwrap();
            f.set_len(1 << 20).unwrap();
            f.set_modified(base + Duration::from_secs(i)).unwrap();
        }
        let bytes = comp(7);
        let sealed = seal_for(&cfg, &cache, engine, &bytes);
        Budgeted { _tmp: tmp, cache, dir, bytes, sealed }
    }

    impl Budgeted {
        fn store(&self) -> Duration {
            let started = std::time::Instant::now();
            self.cache.store(
                &path_of(&self.dir, &self.bytes),
                &sha_hex(&self.bytes),
                &self.sealed,
                &crate::compile_cache::StoreCtx::call(crate::compile_cache::Seen::Miss),
            );
            started.elapsed()
        }
    }

    #[test]
    fn a_pass_in_a_worker_stops_at_its_budget() {
        use crate::compile_cache::SlowStep;
        let engine = engine();
        let c = 1u64 << 30;
        let mib = 1u64 << 20;
        let skipped = |b: &Budgeted| skipped_n(&b.cache, "no time for a pass");

        // (a) a deadline 1.6 s away and 10 ms unlinks: the pass stops, evicting a prefix.
        let b = budgeted(&engine, 1024);
        write_bound(&b.dir, c);
        b.cache.bound_seams().slow_step(SlowStep::Unlink, Duration::from_millis(10));
        let deadline = now_ms() + 1600;
        b.cache.set_deadline(deadline);
        b.store();
        assert!(now_ms() < deadline, "(a) the store returned before the deadline");
        let evicted = b.cache.stats().evicted;
        assert!((1..257).contains(&evicted), "(a) the pass stopped part way: {evicted} evicted");
        assert_eq!(stored_total(&b.dir), Some(cwasm_files(&b.dir).len() as u64 * mib), "(a) the total is the entries left");
        assert!(!present(&b.dir, &b.bytes), "(a) the new entry was not written");
        assert_eq!(skipped(&b), 1, "(a) the skip is counted: {:?}", b.cache.skipped_by_reason());

        // (b) 1 ms stats: the scan stops at the budget and leaves `bound` alone. The stored total is a
        // stale over-count, so a scan that ran on would rewrite it to the scanned total.
        let b = budgeted(&engine, 1024);
        write_bound(&b.dir, c + 4096);
        let before = std::fs::read(b.dir.join("bound")).unwrap();
        b.cache.bound_seams().slow_step(SlowStep::Stat, Duration::from_millis(1));
        let deadline = now_ms() + 1600;
        b.cache.set_deadline(deadline);
        b.store();
        assert!(now_ms() < deadline, "(b) the store returned before the deadline");
        assert_eq!(b.cache.stats().evicted, 0, "(b) a scan that stops evicts nothing");
        assert_eq!(std::fs::read(b.dir.join("bound")).unwrap(), before, "(b) and writes nothing to bound");
        assert!(!present(&b.dir, &b.bytes), "(b) the new entry was not written");
        assert_eq!(skipped(&b), 1, "(b) the skip is counted: {:?}", b.cache.skipped_by_reason());

        // (c) a deadline 10 s away does not lengthen the pass: the budget is 0.5 s.
        let b = budgeted(&engine, 1024);
        write_bound(&b.dir, c);
        b.cache.bound_seams().slow_step(SlowStep::Unlink, Duration::from_millis(10));
        b.cache.set_deadline(now_ms() + 10_000);
        let took = b.store();
        assert!(took < Duration::from_secs(2), "(c) the pass stopped at its budget, not its deadline: {took:?}");
        let evicted = b.cache.stats().evicted;
        assert!((1..=60).contains(&evicted), "(c) a stopped pass evicted a prefix that fits the budget: {evicted}");
        assert_eq!(stored_total(&b.dir), Some(cwasm_files(&b.dir).len() as u64 * mib), "(c) the total is the entries left");
        assert!(!present(&b.dir, &b.bytes), "(c) the new entry was not written");
        assert_eq!(skipped(&b), 1, "(c) the skip is counted: {:?}", b.cache.skipped_by_reason());
    }

    #[test]
    fn a_worker_scan_stops_in_its_probes() {
        use crate::compile_cache::SlowStep;
        let engine = engine();
        let b = budgeted(&engine, 0);
        let bound = b.dir.join("bound");
        std::fs::write(&bound, [b'X'; 16]).unwrap();
        std::fs::set_permissions(&bound, std::fs::Permissions::from_mode(0o600)).unwrap();
        let inflight = b.dir.join("inflight");
        if !inflight.exists() {
            std::fs::DirBuilder::new().mode(0o700).create(&inflight).unwrap();
        }
        for i in 0..1024u64 {
            std::fs::write(inflight.join(format!("{i:064x}.4096.tmp")), b"").unwrap();
        }
        let before = std::fs::read(&bound).unwrap();
        b.cache.bound_seams().slow_step(SlowStep::Probe, Duration::from_millis(1));
        b.cache.set_deadline(now_ms() + 10_000);
        let took = b.store();
        assert!(took < Duration::from_secs(2), "the scan stopped at its budget: {took:?}");
        assert_eq!(std::fs::read(&bound).unwrap(), before, "a stopped scan writes nothing to bound");
        let left = inflight_files(&b.dir).len();
        assert!(left >= 504, "at most 501 probes fit in 0.5 s at 1 ms each: {left} of 1024 files remain");
        assert!(!present(&b.dir, &b.bytes), "the new entry was not written");
        assert_eq!(skipped_n(&b.cache, "no time for a pass"), 1, "the skip is counted: {:?}", b.cache.skipped_by_reason());
    }

    #[test]
    fn an_entry_whose_type_is_unknown_and_cannot_be_statted_fails_the_scan_closed() {
        let engine = engine();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), ROOMY);
        let first = server(&cfg, &engine);
        for i in 0..3 {
            load(&first, &engine, &comp(i));
        }
        let dir = fpd(&first);
        let victim = sha_hex(&comp(1));
        let stat = FailPoint::StatEntry(victim.clone());

        // A listing without `d_type` and a stat that fails other than ENOENT: the scan cannot tell what
        // is there, so it writes nothing and evicts nothing.
        drop_bound(&dir);
        let eio = server(&cfg, &engine);
        eio.bound_seams().force(stat.clone(), errno(rustix::io::Errno::IO));
        crate::compile_cache::force_dt_unknown(&format!("{victim}.cwasm"));
        load(&eio, &engine, &comp(5));
        crate::compile_cache::clear_dt_unknown();
        assert!(eio.bound_seams().fired(&stat) >= 1, "the entry reached the scan's own stat");
        assert!(!present(&dir, &comp(5)), "the write is skipped");
        assert_eq!(stored_total(&dir), None, "and bound reads as unknown");
        assert_eq!(eio.stats().evicted, 0);
        assert!((0..3).all(|i| present(&dir, &comp(i))), "no entry was evicted");
    }

    #[test]
    fn a_live_in_flight_file_of_unknown_type_is_still_counted_at_its_reservation() {
        let engine = engine();
        let tmp = tempfile::tempdir().unwrap();
        let cache = server(&cfg_cap(tmp.path(), ROOMY), &engine);
        let dir = make_fp_dir(&cache);
        let inflight = dir.join("inflight");
        std::fs::DirBuilder::new().mode(0o700).create(&inflight).unwrap();
        let name = format!("{}.8192.tmp", "44".repeat(32));
        let live = inflight.join(&name);
        std::fs::write(&live, vec![2u8; 100]).unwrap();
        let _held = hold_flock(&live);
        // No `bound` yet, so the store scans. A listing without `d_type` and a failing stat must not hide the writer's reservation.
        crate::compile_cache::force_dt_unknown(&name);
        load(&cache, &engine, &comp(0));
        crate::compile_cache::clear_dt_unknown();
        assert!(live.exists(), "a live writer's file is kept");
        assert_eq!(stored_total(&dir), Some(entries_sum(&dir) + 8192), "the scan counted the file at its L");
    }

    #[test]
    fn the_boot_pass_logs_what_it_evicts() {
        let engine = engine();
        let tmp = tempfile::tempdir().unwrap();
        let cap = 6 * PAGE;
        let cache = server(&cfg_cap(tmp.path(), cap), &engine);
        let dir = make_fp_dir(&cache);
        for i in 0..8u64 {
            let p = dir.join(format!("{:064x}.cwasm", i + 1));
            std::fs::write(&p, vec![0u8; PAGE as usize]).unwrap();
            aged_secs(&p, 100 + 10 * i);
        }
        let guard = cache.hold();
        let (_, layer) = capturing(|| cache.boot_pass(guard));
        let evicted = cache.stats().evicted;
        assert!(evicted > 0, "the boot pass evicts: {evicted}");
        let infos = messages(&layer, "INFO");
        assert!(
            infos.iter().any(|m| m.contains(&format!("removed {evicted} least recently used entries"))),
            "the eviction line names the count: {infos:?}"
        );
    }
}


// ==========================================================================================
// Cells that name API ADR-0172 adds to `CompileCache`, in one place. The names, as these cells use them:
//
//   `CompileCache::set_deadline(&self, unix_ms: u64)`  (D2: a worker's `deadline_unix_ms`)
//   `CompileCache::pin(&self, hex: &str)`              (D5)
//   `CompileCache::store(&self, path: &Path, hex: &str, sealed: &[u8], ctx: &StoreCtx)`,
//       reachable from `crate::tests` (D9)
//   `StoreCtx::call(seen: Seen)` and `StoreCtx::deploy(seen: Seen)`,  `Seen::{Miss, Rejected}` (D9)
//
// All three are exported from `crate::compile_cache`.
// ==========================================================================================

mod needs_new_api {
    use super::bound::*;
    use super::*;
    use std::sync::Arc;

    use crate::compile_cache::{Seen, StageGate, StoreCtx};

    fn unix_ms() -> u64 {
        SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64
    }

    #[test]
    fn a_write_that_needs_a_pass_with_under_a_second_left_is_skipped() {
        let engine = engine();
        let e = measured(&engine);
        let tmp = tempfile::tempdir().unwrap();
        let cache = server(&cfg_cap(tmp.path(), 3 * e), &engine);
        let dir = fpd(&cache);
        for i in 0..3 {
            load(&cache, &engine, &comp(i));
        }
        cache.set_deadline(unix_ms() + 500);
        load(&cache, &engine, &comp(3));
        assert!(!present(&dir, &comp(3)), "with the cap full and under a second left, the write is skipped");
        assert_eq!(cache.stats().passes, 0, "and no pass was started");
        assert_eq!(cwasm_files(&dir).len(), 3, "nothing was evicted");
        assert_eq!(skipped_n(&cache, "no time for a pass"), 1, "the reason is counted: {:?}", cache.skipped_by_reason());
    }

    #[test]
    fn a_load_after_a_miss_whose_entry_appeared_is_not_rewritten_but_a_rejected_one_is() {
        let engine = engine();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), 1 << 30);
        let w = comp(0);
        let first = server(&cfg, &engine);
        load(&first, &engine, &w);
        let dir = fpd(&first);
        let path = path_of(&dir, &w);
        let component = wasmtime::component::Component::from_binary(&engine, &w).unwrap();
        let sealed = restact_cwasm::seal(cfg.key(), first.fingerprint(), &sha_raw(&w), &component, |a| crate::wasm_exec::component_charge::census_of(a).map(|c| c.encode())).unwrap();
        let hex = sha_hex(&w);

        // The caller missed, but the entry exists by the time the write takes the lock: skip.
        let ino = std::fs::metadata(&path).unwrap().ino();
        let second = server(&cfg, &engine);
        second.store(&path, &hex, &sealed, &StoreCtx::call(Seen::Miss));
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), ino, "a valid entry that appeared meanwhile is not replaced");
        assert_eq!(skipped_n(&second, "already written"), 1, "the skip is counted");

        // The caller saw a rejected entry: it is replaced.
        let mut bad = std::fs::read(&path).unwrap();
        let mid = bad.len() / 2;
        bad[mid] ^= 1;
        std::fs::write(&path, &bad).unwrap();
        let third = server(&cfg, &engine);
        third.store(&path, &hex, &sealed, &StoreCtx::call(Seen::Rejected));
        assert_eq!(std::fs::read(&path).unwrap(), sealed, "a rejected entry is still rewritten");
    }

    #[test]
    fn a_pinned_write_goes_ahead_while_the_in_flight_quarter_is_full() {
        let engine = engine();
        let e = measured(&engine);
        let cap = 16 * e;
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), cap);
        let filler = server(&cfg, &engine);
        let dir = fpd(&filler);
        for i in 0..12 {
            load(&filler, &engine, &comp(i));
        }
        for i in 0..12 {
            aged_secs(&path_of(&dir, &comp(i)), 2400 - 100 * i as u64);
        }
        load(&server(&cfg, &engine), &engine, &comp(0));
        let parked = Arc::new(server(&cfg, &engine));
        let gate = StageGate::new();
        gate.hold();
        parked.bound_seams().set_pause(gate.clone());
        let writers: Vec<_> = (100..104)
            .map(|i| {
                let (p, engine) = (parked.clone(), engine.clone());
                std::thread::spawn(move || load(&p, &engine, &comp(i)))
            })
            .collect();
        wait_entered(&gate, 4, true);

        let pinned = server(&cfg, &engine);
        pinned.pin(&sha_hex(&comp(200)));
        load(&pinned, &engine, &comp(200));
        assert!(present(&dir, &comp(200)), "(b) a pinned write is never refused in-flight room");
        assert_eq!(skipped_n(&pinned, "too many writes in flight"), 0);
        assert!(present(&dir, &comp(0)), "(c) H, the most recently used entry, survives the pass the pinned write ran");
        gate.release();
        for w in writers {
            w.join().unwrap();
        }
    }
}

// ==========================================================================================
// ADR-0172 wiring: the bound reaches the callers that load components (the executor's lazy
// load, runner registration, record indexing) and the worker's wire. Cells here run on names
// that exist; `needs_wiring` below holds the ones that need an API the wiring adds.
// ==========================================================================================

mod wiring {
    use super::bound::*;
    use super::*;
    use crate::compile_cache::StageGate;
    use crate::tests::link_at_deploy_tests::verb_component;

    /// A distinct stand-in script runner: its `invoke` answers ok(empty) from zeroed memory, so a
    /// source upload validates against it. The input lands at 4096, clear of the answer at 0.
    pub(super) fn runner(i: usize) -> Vec<u8> {
        let wat = format!(
            r#"(component
  (core module $m
    (memory (export "memory") 1)
    (func (export "u{i:03}"))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 4096)
    (func (export "invoke") (param i32 i32) (result i32) i32.const 0))
  (core instance $i (instantiate $m))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $i "memory")) (realloc (core func $i "realloc")))))"#
        );
        wat::parse_str(wat).expect("fixture is valid WAT")
    }

    /// A valid plugin-world verb, distinct bytes per `i`, cheap to compile.
    pub(super) fn verb(i: usize) -> Vec<u8> {
        verb_component(&format!(r#"(core module $u (func (export "u{i:03}")))"#))
    }

    /// One real entry's rounded size, measured, so every cap below is a multiple of it.
    pub(super) fn unit(engine: &wasmtime::Engine, bytes: &[u8]) -> u64 {
        let tmp = tempfile::tempdir().unwrap();
        let cache = server(&cfg_cap(tmp.path(), 1 << 30), engine);
        crate::compile_cache::load_component(Some(&cache), engine, bytes).expect("compiles");
        round_up(std::fs::metadata(path_of(&fpd(&cache), bytes)).expect("the scratch entry was written").len())
    }

    /// A stand-in entry of `len` bytes, `age_secs` old. The bound counts and evicts by name, size and time.
    pub(super) fn plant(dir: &Path, n: u8, len: u64, age_secs: u64) -> PathBuf {
        let p = dir.join(format!("{}.cwasm", format!("{n:02x}").repeat(32)));
        std::fs::write(&p, vec![n; len as usize]).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        aged_secs(&p, age_secs);
        p
    }

    /// Make `oldest` the least recently used entry, add six older-than-now stand-ins of `e` bytes, and
    /// forget the running total so the next write scans. The directory then holds `e` + 6e.
    pub(super) fn crowd(dir: &Path, e: u64, oldest: &Path) -> Vec<PathBuf> {
        aged_secs(oldest, 3000);
        let planted = (0..6u8).map(|n| plant(dir, n + 1, e, 2000 - 100 * u64::from(n))).collect();
        drop_bound(dir);
        planted
    }

    /// Three more distinct compiles through the executor: the last one needs a pass under a cap of 8e.
    pub(super) fn flood(exec: &WasmtimeExecutor, from: usize) {
        for i in from..from + 3 {
            exec.compile(&verb(i)).expect("a bound never fails the call");
        }
    }

    pub(super) fn invoke_ignoring_output(exec: &WasmtimeExecutor, route: &str) {
        let _ = exec.invoke(route, Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
    }

    // -------------------------------------------------------------------------- recency

    #[test]
    fn a_call_served_from_memory_keeps_its_entry_recent() {
        let engine = engine();
        let v = verb(0);
        let e = unit(&engine, &v);
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), 8 * e);
        let data = tempfile::tempdir().unwrap();
        let exec = executor(data.path(), &cfg);
        exec.deploy("cc:probe", &v, opts()).expect("deploy");
        let dir = fp_dir(cfg.root());
        let entry = path_of(&dir, &v);
        assert!(entry.is_file(), "the deploy wrote V's entry");
        let planted = crowd(&dir, e, &entry);

        let before = stats(&exec);
        invoke_ignoring_output(&exec, "cc:probe");
        assert_eq!(stats(&exec).hits, before.hits, "the call came from memory: no disk load happened");
        assert!(
            within(mtime(&entry), SystemTime::now(), 60),
            "a call served from the loaded-component cache is a use: V's entry time was left {:?} ago",
            SystemTime::now().duration_since(mtime(&entry)).unwrap_or_default()
        );

        flood(&exec, 1);
        assert!(stats(&exec).evicted >= 1, "the flood ran a pass: {:?}", stats(&exec));
        assert!(present(&dir, &v), "V, in use, outlives entries nobody has called");
        assert!(!planted[0].exists(), "the oldest unused entry went first");
    }

    // ----------------------------------------------------------------------- pins

    #[test]
    fn the_registered_runner_survives_a_flood() {
        let engine = engine();
        let runner = verb(900);
        let e = unit(&engine, &runner);
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), 8 * e);
        let data = tempfile::tempdir().unwrap();
        let exec = executor(data.path(), &cfg);
        exec.register_script_runtime("text/javascript", &runner).expect("registers");
        let dir = fp_dir(cfg.root());
        let entry = path_of(&dir, &runner);
        assert!(entry.is_file(), "registration wrote the runner's entry");
        let planted = crowd(&dir, e, &entry);

        flood(&exec, 1);
        assert!(stats(&exec).evicted > 0, "the flood ran a pass that deleted entries: {:?}", stats(&exec));
        assert!(present(&dir, &runner), "the registered runner is the oldest entry and is never evicted");
        assert!(!planted[0].exists(), "an unpinned entry went in its place");
    }

    #[test]
    fn a_runner_a_record_names_is_pinned_though_another_is_registered() {
        let engine = engine();
        let (r1, r2) = (runner(910), runner(911));
        let e = unit(&engine, &r1);
        for role in ROLES {
            let tmp = tempfile::tempdir().unwrap();
            let big = cfg_cap(tmp.path(), 1 << 30);
            let data = tempfile::tempdir().unwrap();
            {
                // The earlier boot: runner R1 registered, a script verb deployed on it.
                let first = executor(data.path(), &big);
                first.register_script_runtime("text/javascript", &r1).expect("R1 registers");
                let mut o = opts();
                o.source_media_type = "text/javascript".to_string();
                first.deploy_source("cc:script", b"function invoke(i){ return i; }", o).expect("a script verb on R1");
            }
            // The restart: another runner build is registered, and the record still names R1.
            let cap_cfg = cfg_cap(tmp.path(), 10 * e);
            let cfg = match role {
                Role::Server => cap_cfg,
                Role::Worker => {
                    let (root, key) = cap_cfg.for_worker();
                    CompileCacheConfig::from_parent(&root, &key).expect("root and key").with_max_bytes(10 * e)
                }
            };
            let exec = executor(data.path(), &cfg);
            exec.register_script_runtime("text/javascript", &r2).expect("R2 registers");
            let dir = fp_dir(cfg.root());
            let entry = path_of(&dir, &r1);
            assert!(entry.is_file(), "{role:?}: R1's entry is on disk from the earlier boot");
            let planted = crowd(&dir, e, &entry);

            flood(&exec, 1);
            assert!(stats(&exec).evicted > 0, "{role:?}: the flood ran a pass: {:?}", stats(&exec));
            assert!(present(&dir, &r1), "{role:?}: R1 is named by a stored record, so its entry survives");
            assert!(!planted[0].exists(), "{role:?}: an unpinned entry went instead");
        }
    }

    // ------------------------------------------------------------- the lazy load's waits

    pub(super) struct ColdWorld {
        _tmp: tempfile::TempDir,
        _data: tempfile::TempDir,
        exec: Arc<WasmtimeExecutor>,
        dir: PathBuf,
    }

    /// A store holding the cold verb `cc:cold` (deployed with no cache), and a cached executor over it
    /// that has not loaded it: its first call is a disk miss and a compile. Returns the bound lock's
    /// file once the warm verb `cc:warm` has made the cache directory.
    fn cold_world(cap: u64) -> ColdWorld {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), cap);
        let data = tempfile::tempdir().unwrap();
        {
            let store = Arc::new(FsStore::open(data.path()).unwrap());
            let pre = WasmtimeExecutor::new_with_compile_cache(store, None).unwrap();
            pre.deploy("cc:cold", &verb(1), opts()).expect("deploy the cold verb with no cache");
            pre.deploy("cc:coldTwo", &verb(3), opts()).expect("deploy a second cold verb");
        }
        let exec = executor(data.path(), &cfg);
        exec.deploy("cc:warm", &verb(2), opts()).expect("deploy the warm verb");
        let dir = fp_dir(cfg.root());
        assert!(dir.join("bound").is_file(), "the warm deploy made the bound file");
        ColdWorld { _tmp: tmp, _data: data, exec: Arc::new(exec), dir }
    }

    #[test]
    fn no_bound_wait_runs_under_the_pre_cache_guard() {
        let world = cold_world(1 << 30);
        let (exec, dir) = (world.exec.clone(), world.dir.clone());
        // A wait this long under the guard would hold the warm call past any scheduling delay.
        let budget = Duration::from_secs(30);
        exec.compile_cache_for_test().expect("a cached executor").bound_seams().set_budget(budget);
        let lock = hold_flock(&dir.join("bound"));
        let misses = stats(&exec).misses;

        let a = {
            let exec = exec.clone();
            std::thread::spawn(move || invoke_ignoring_output(&exec, "cc:cold"))
        };
        // A missed on disk and compiles under the guard. The warm call waits for that compile at most,
        // then runs while A's store waits on the held lock.
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while stats(&exec).misses == misses {
            assert!(std::time::Instant::now() < end, "the cold call never reached the disk cache: {:?}", stats(&exec));
            std::thread::sleep(Duration::from_millis(5));
        }

        let t = std::time::Instant::now();
        invoke_ignoring_output(&exec, "cc:warm");
        let warm = t.elapsed();
        let cold_still_waiting = !a.is_finished();
        drop(lock);
        a.join().unwrap();

        assert!(warm < budget / 2, "a warm call waited {warm:?} behind a cold load's lock wait");
        assert!(cold_still_waiting, "the cold load was still waiting on the held lock when the warm call returned");
        assert!(present(&dir, &verb(1)), "and stored its entry once the lock freed");
    }

    #[test]
    fn a_lazy_loads_lock_wait_is_the_call_budget_not_the_deploy_budget() {
        let world = cold_world(1 << 30);
        let dir = world.dir.clone();
        let lock = hold_flock(&dir.join("bound"));
        let t = std::time::Instant::now();
        invoke_ignoring_output(&world.exec, "cc:cold");
        let took = t.elapsed();
        drop(lock);
        // The call budget is 250 ms (the deploy budget is 2 s): at least that long was spent waiting,
        // and well short of the deploy budget.
        assert!(took >= Duration::from_millis(240), "the lazy load waited on the held lock ({took:?})");
        assert!(took < Duration::from_millis(1500), "a lazy load waits at most the call budget, took {took:?}");
        assert!(!present(&dir, &verb(1)), "nothing was written while the lock was held");
    }

    #[test]
    fn a_worker_cache_gives_up_at_its_deadline() {
        let engine = engine();
        let tmp = tempfile::tempdir().unwrap();
        let cache = cache_for(Role::Worker, &cfg_cap(tmp.path(), 1 << 30), &engine);
        load(&cache, &engine, &comp(0));
        let dir = fpd(&cache);
        let lock = hold_flock(&dir.join("bound"));
        // The compile is part of the call; time it apart so only the lock wait is judged.
        let t = std::time::Instant::now();
        wasmtime::component::Component::from_binary(&engine, &comp(1)).unwrap();
        let compile = t.elapsed();
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64;
        cache.set_deadline(now + 60);
        let t = std::time::Instant::now();
        load(&cache, &engine, &comp(1));
        let took = t.elapsed();
        drop(lock);
        assert!(
            took < compile + Duration::from_millis(180),
            "the write stopped waiting at the deadline, not the 250 ms budget: {took:?} for a {compile:?} compile"
        );
        assert!(!present(&dir, &comp(1)), "nothing was written");
        assert!(skipped_n(&cache, "busy") >= 1, "{:?}", cache.skipped_by_reason());
    }

    #[test]
    fn a_deploy_waits_up_to_its_own_two_second_budget() {
        let world = cold_world(1 << 30);
        let dir = world.dir.clone();
        let lock = hold_flock(&dir.join("bound"));
        let t = std::time::Instant::now();
        world.exec.deploy("cc:fresh", &verb(4), opts()).expect("a deploy whose cache write is skipped still succeeds");
        let took = t.elapsed();
        drop(lock);
        assert!(took >= Duration::from_millis(1800), "a deploy waits its 2 s budget for the lock: {took:?}");
        assert!(!present(&dir, &verb(4)), "and then skips the write");
    }

    #[test]
    fn a_settle_that_times_out_leaves_no_file_in_flight_and_never_undercounts() {
        let engine = engine();
        let tmp = tempfile::tempdir().unwrap();
        let cache = Arc::new(server(&cfg_cap(tmp.path(), 1 << 30), &engine));
        let dir = make_fp_dir(&cache);
        write_bound(&dir, 0);
        let gate = StageGate::new();
        gate.hold();
        cache.bound_seams().set_pause(gate.clone());
        let writer = {
            let (cache, engine) = (cache.clone(), engine.clone());
            std::thread::spawn(move || load(&cache, &engine, &comp(0)))
        };
        wait_entered(&gate, 1, true);
        let lock = hold_flock(&dir.join("bound"));
        cache.bound_seams().set_budget(Duration::from_millis(100));
        gate.release();
        writer.join().unwrap();
        drop(lock);
        assert!(inflight_files(&dir).is_empty(), "a writer whose settle gave up unlinks its file: {:?}", inflight_files(&dir));
        let total = stored_total(&dir).expect("the reservation was written");
        assert!(total >= entries_sum(&dir), "the total never undercounts: {total} < {}", entries_sum(&dir));
    }
}

// ==========================================================================================
// Cells that need names the wiring adds (ADR-0172 D9):
//   * `CompileCacheConfig::from_parent_with(root, key_b64, max_bytes: Option<u64>, pins: &[String],
//     read_only: bool) -> Option<Self>`: the worker's side of the wire (a worker takes the parent's
//     cap, its whole pin set and its read-only flag);
//   * `WasmtimeExecutor::hold_compile_cache(&self) -> Option<_>` and
//     `WasmtimeExecutor::boot_compile_cache_pass(&self, Option<_>)`: the server's hold and the boot
//     pass that consumes it (replacing `sweep_compile_cache`);
//   * `WasmtimeExecutor::compile_cache_handle(&self) -> Option<Arc<CompileCache>>` (test seam);
//   * `WasmtimeExecutor::compile_cache_bound_for_worker(&self) -> Option<(u64, Vec<String>, bool)>`:
//     the cap, the pinned shas and the read-only flag the parent puts on a worker's request.
// The module does not compile until they exist.
// ==========================================================================================

mod needs_wiring {
    use super::bound::*;
    use super::wiring::*;
    use super::*;

    use crate::compile_cache::{CompileCache, FailPoint};

    /// A worker's cache as the wire builds it from what the parent hands over.
    fn worker_of(cfg: &CompileCacheConfig, engine: &wasmtime::Engine, wire: (u64, Vec<String>, bool)) -> CompileCache {
        let (root, key) = cfg.for_worker();
        let wcfg = CompileCacheConfig::from_parent_with(&root, &key, Some(wire.0), &wire.1, wire.2).expect("the parent's root and key");
        CompileCache::for_engine(wcfg, engine)
    }

    // ------------------------------------------------------------------------------ runners over the cap

    #[test]
    fn runners_over_the_cap_warn_stay_and_are_rewritten() {
        let engine = engine();
        let (r1, r2) = (verb(920), verb(921));
        let e = unit(&engine, &r1);

        // A cap below the runner's entry: the pinned write is still made, the boot pass warns, and a
        // distinct compile is skipped without failing the call.
        {
            let tmp = tempfile::tempdir().unwrap();
            let cfg = cfg_cap(tmp.path(), e / 2);
            let data = tempfile::tempdir().unwrap();
            let exec = executor(data.path(), &cfg);
            let hold = exec.hold_compile_cache();
            exec.register_script_runtime("text/javascript", &r1).expect("registers");
            let dir = fp_dir(cfg.root());
            let entry = path_of(&dir, &r1);
            assert!(entry.is_file(), "a pinned write is never refused room");
            let ((), layer) = capturing(|| exec.boot_compile_cache_pass(hold));
            let warned = messages(&layer, "WARN");
            assert!(
                warned.iter().any(|m| m.contains("RESTACT_COMPILE_CACHE_MAX_BYTES") && m.contains("pinned")),
                "the boot pass warns that the runners exceed the cap, naming the variable: {warned:?}"
            );
            assert!(entry.is_file(), "the runner's entry stays");
            let (c, layer) = capturing(|| exec.compile(&verb(1)));
            c.expect("a write that cannot fit still serves its call");
            let skipped = layer
                .events()
                .into_iter()
                .filter(|ev| {
                    let m = ev.fields.get("message").cloned().unwrap_or_default();
                    m.contains("larger than the cap") || m.contains("no room beside the pinned runners")
                })
                .count();
            assert!(skipped >= 1, "the skipped write is reported");
            assert!(!present(&dir, &verb(1)), "nothing was written");
            assert!(entry.is_file() && stats(&exec).evicted == 0, "and nothing was deleted: {:?}", stats(&exec));

            // The runner's entry is gone: a worker built from the parent's wire rewrites it over the cap.
            std::fs::remove_file(&entry).unwrap();
            let wire = exec.compile_cache_bound_for_worker().expect("a cache");
            assert_eq!(wire.1, vec![sha_hex(&r1)], "the parent hands over its pinned runner");
            let worker = worker_of(&cfg, &engine, wire);
            crate::compile_cache::load_component(Some(&worker), &engine, &r1).expect("a bound never fails the call");
            assert!(entry.is_file(), "a runner's entry is rewritten when it is missing, whatever the cap");
        }

        // Two runners over a cap that holds one entry: after the boot warning, "no room" is a debug line.
        {
            let tmp = tempfile::tempdir().unwrap();
            let cfg = cfg_cap(tmp.path(), e);
            let data = tempfile::tempdir().unwrap();
            let exec = executor(data.path(), &cfg);
            let hold = exec.hold_compile_cache();
            exec.register_script_runtime("text/javascript", &r1).expect("registers");
            exec.register_script_runtime("text/x-python", &r2).expect("registers");
            let ((), layer) = capturing(|| exec.boot_compile_cache_pass(hold));
            assert!(messages(&layer, "WARN").iter().any(|m| m.contains("RESTACT_COMPILE_CACHE_MAX_BYTES")), "the boot warning");
            let dir = fp_dir(cfg.root());
            let (c, layer) = capturing(|| exec.compile(&verb(1)));
            c.expect("Ok");
            assert!(!present(&dir, &verb(1)) && present(&dir, &r1) && present(&dir, &r2), "only the runners are cached");
            assert!(
                messages(&layer, "DEBUG").iter().any(|m| m.contains("no room beside the pinned runners")),
                "no room beside the pinned runners, at debug: {:?}",
                layer.events().into_iter().map(|ev| ev.fields.get("message").cloned().unwrap_or_default()).collect::<Vec<_>>()
            );
            assert!(messages(&layer, "WARN").is_empty(), "and not a warning once the boot pass has warned");
        }

        // C = 0 caches the runners only.
        {
            let tmp = tempfile::tempdir().unwrap();
            let cfg = cfg_cap(tmp.path(), 0);
            let data = tempfile::tempdir().unwrap();
            let exec = executor(data.path(), &cfg);
            exec.register_script_runtime("text/javascript", &r1).expect("registers");
            exec.compile(&verb(1)).expect("Ok");
            let dir = fp_dir(cfg.root());
            assert!(present(&dir, &r1), "a runner is written under a zero cap");
            assert!(!present(&dir, &verb(1)), "and nothing else is");
        }
    }

    // ------------------------------------------------------------------------------ a worker uses its parent's cap and pins

    #[test]
    fn a_worker_cache_uses_its_parents_cap_and_pins() {
        let engine = engine();
        let runner = verb(950);
        let e = unit(&engine, &runner);
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), 8 * e);
        let data = tempfile::tempdir().unwrap();
        let parent = executor(data.path(), &cfg);
        parent.register_script_runtime("text/javascript", &runner).expect("registers");
        let wire = parent.compile_cache_bound_for_worker().expect("a cache");
        assert_eq!(wire, (8 * e, vec![sha_hex(&runner)], false), "the parent hands over its cap, its pins and a writable cache");

        let dir = fp_dir(cfg.root());
        let entry = path_of(&dir, &runner);
        crowd(&dir, e, &entry);
        let worker = worker_of(&cfg, &engine, wire);
        for i in 1..=3 {
            load(&worker, &engine, &comp(i));
        }
        assert!(worker.stats().evicted > 0, "the worker's pass ran at the parent's cap: {:?}", worker.stats());
        assert!(dir_sum(&dir) <= 8 * e, "the sum stopped at the parent's cap, not at 2 GiB: {}", dir_sum(&dir));
        assert!(present(&dir, &runner), "the entry the parent pinned is kept by the worker's pass");

        // Without a cap on the wire the default is the 2 GiB one; a malformed pin names nothing.
        let (root, key) = cfg.for_worker();
        let bare = CompileCacheConfig::from_parent_with(&root, &key, None, &["not-a-sha".into(), "../../etc/passwd".into(), sha_hex(&runner)], false)
            .expect("the root and key");
        assert_eq!(bare.max_bytes(), 1 << 31, "an absent cap is the default");
        assert_eq!(CompileCache::for_engine(bare, &engine).pins(), vec![sha_hex(&runner)], "a malformed pin is ignored");
    }

    // ------------------------------------------------------------------------------ the hold and the boot pass

    #[test]
    fn the_hold_evicts_nothing_and_the_boot_pass_rearms() {
        let engine = engine();
        let (r1, r2) = (verb(930), verb(931));
        let e = unit(&engine, &r1);
        let cap = 6 * e;

        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), cap);
        let data = tempfile::tempdir().unwrap();
        let exec = executor(data.path(), &cfg);
        let hold = exec.hold_compile_cache();
        let dir = fp_dir(cfg.root());
        let planted: Vec<PathBuf> = (1..=3u8).map(|n| plant(&dir, n, e, 100 * u64::from(n))).collect();
        exec.register_script_runtime("text/javascript", &r1).expect("registers");
        exec.compile(&verb(1)).expect("Ok");
        exec.compile(&verb(2)).expect("Ok");
        exec.compile(&verb(3)).expect("Ok");
        assert!(present(&dir, &verb(1)) && present(&dir, &verb(2)), "an unpinned write that fits is written while held");
        assert!(!present(&dir, &verb(3)), "one that does not fit is skipped while held");
        exec.register_script_runtime("text/x-python", &r2).expect("registers");
        assert!(present(&dir, &r2), "a pinned write past the cap is written while held");
        assert_eq!(stats(&exec).evicted, 0, "nothing is evicted while held: {:?}", stats(&exec));
        assert!(planted.iter().all(|p| p.exists()), "and no entry is gone");

        aged_secs(&path_of(&dir, &r1), 5000);
        aged_secs(&path_of(&dir, &r2), 5000);
        exec.boot_compile_cache_pass(hold);
        assert!(stats(&exec).evicted > 0, "the boot pass evicts: {:?}", stats(&exec));
        assert!(dir_sum(&dir) <= cap / 4 * 3, "down to three quarters of the cap: {}", dir_sum(&dir));
        assert!(present(&dir, &r1) && present(&dir, &r2), "the runners registered during the hold are pinned, however old");
        let evicted = stats(&exec).evicted;
        for i in 10..16 {
            exec.compile(&verb(i)).expect("Ok");
        }
        assert!(stats(&exec).evicted > evicted, "after the boot pass writes evict again: {:?}", stats(&exec));
        assert!(dir_sum(&dir) <= cap, "and the sum stays under the cap: {}", dir_sum(&dir));

        // A guard dropped without a boot pass re-arms eviction too.
        let tmp2 = tempfile::tempdir().unwrap();
        let cfg2 = cfg_cap(tmp2.path(), cap);
        let data2 = tempfile::tempdir().unwrap();
        let exec2 = executor(data2.path(), &cfg2);
        let hold2 = exec2.hold_compile_cache();
        let dir2 = fp_dir(cfg2.root());
        for n in 1..=6u8 {
            plant(&dir2, n, e, 100 * u64::from(n));
        }
        drop(hold2);
        exec2.compile(&verb(1)).expect("Ok");
        assert!(present(&dir2, &verb(1)) && stats(&exec2).evicted >= 1, "eviction is on once the guard is gone: {:?}", stats(&exec2));
    }

    // ------------------------------------------------------------------------------ a failed probe makes the cache read-only

    #[test]
    fn a_failed_probe_makes_the_cache_read_only() {
        let engine = engine();
        let old = verb(940);
        let e = unit(&engine, &old);
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), 1 << 30);
        executor(tempfile::tempdir().unwrap().path(), &cfg).compile(&old).expect("an entry from an earlier run");
        let dir = fp_dir(cfg.root());
        aged_secs(&path_of(&dir, &old), 3000);
        let old_time = mtime(&path_of(&dir, &old));

        let exec = executor(tempfile::tempdir().unwrap().path(), &cfg);
        let cache = exec.compile_cache_handle().expect("a cache");
        cache.bound_seams().force(FailPoint::Flock, errno(rustix::io::Errno::NOLCK));
        let (hold, layer) = capturing(|| exec.hold_compile_cache());
        let warned: Vec<String> = messages(&layer, "WARN").into_iter().filter(|m| m.contains("cannot lock")).collect();
        assert_eq!(warned.len(), 1, "one warning at the probe: {:?}", messages(&layer, "WARN"));
        assert!(warned[0].contains(&dir.display().to_string()) && warned[0].contains("read-only"), "it names the directory: {}", warned[0]);
        let fired = cache.bound_seams().fired(&FailPoint::Flock);
        assert!(fired >= 1, "the forced lock error fired at the probe");

        exec.compile(&verb(941)).expect("Ok");
        assert!(!present(&dir, &verb(941)), "a read-only cache writes nothing");
        assert_eq!(cache.bound_seams().fired(&FailPoint::Flock), fired, "and never takes the lock again");
        let before = stats(&exec);
        exec.compile(&old).expect("Ok");
        assert_eq!(stats(&exec).hits, before.hits + 1, "existing entries still load");
        assert_eq!(mtime(&path_of(&dir, &old)), old_time, "without a refresh");
        let wire = exec.compile_cache_bound_for_worker().expect("a cache");
        assert!(wire.2, "a worker is told the cache is read-only");
        exec.boot_compile_cache_pass(hold);

        // A worker built read-only over a directory past its cap writes, refreshes and deletes nothing.
        let planted: Vec<PathBuf> = (1..=4u8).map(|n| plant(&dir, n, e, 100 * u64::from(n))).collect();
        let worker = worker_of(&cfg, &engine, (2 * e, wire.1, true));
        crate::compile_cache::load_component(Some(&worker), &engine, &verb(942)).expect("a bound never fails the call");
        crate::compile_cache::load_component(Some(&worker), &engine, &old).expect("a bound never fails the call");
        assert!(!present(&dir, &verb(942)), "nothing is written");
        assert_eq!(mtime(&path_of(&dir, &old)), old_time, "nothing is refreshed");
        assert!(planted.iter().all(|p| p.exists()) && present(&dir, &old), "nothing is deleted");
    }

    // ------------------------------------------------------------------------------ skip logs in workers and after the boot warning

    #[test]
    fn bound_skips_log_at_debug_in_workers_and_after_the_boot_warning() {
        let engine = engine();
        let e = unit(&engine, &comp(0));

        // A worker's skipped write: debug only, so a request per process does not warn per request.
        let tmp = tempfile::tempdir().unwrap();
        let cfg = cfg_cap(tmp.path(), e / 2);
        let worker = worker_of(&cfg, &engine, (e / 2, Vec::new(), false));
        let (_, layer) = capturing(|| load(&worker, &engine, &comp(0)));
        let loud: Vec<String> = ["WARN", "INFO"].iter().flat_map(|l| messages(&layer, l)).filter(|m| m.contains("compile cache")).collect();
        assert!(loud.is_empty(), "a worker's skipped write is not a warning or an info line: {loud:?}");
        assert!(
            messages(&layer, "DEBUG").iter().any(|m| m.contains("larger than the cap")),
            "it is a debug line: {:?}",
            layer.events().into_iter().map(|ev| ev.fields.get("message").cloned().unwrap_or_default()).collect::<Vec<_>>()
        );
        assert!(!present(&fpd(&worker), &comp(0)), "nothing was written");

        // The server warns about the same skip, so the cell would notice a worker that stopped being quiet.
        let tmp = tempfile::tempdir().unwrap();
        let server_cache = server(&cfg_cap(tmp.path(), e / 2), &engine);
        let (_, layer) = capturing(|| load(&server_cache, &engine, &comp(0)));
        assert!(messages(&layer, "WARN").iter().any(|m| m.contains("larger than the cap")), "the server's first skip warns");

        // The server, once the boot pass has warned that the runners exceed the cap.
        let tmp = tempfile::tempdir().unwrap();
        let cache = server(&cfg_cap(tmp.path(), e), &engine);
        cache.pin(&sha_hex(&comp(0)));
        cache.pin(&sha_hex(&comp(1)));
        let hold = cache.hold();
        load(&cache, &engine, &comp(0));
        load(&cache, &engine, &comp(1));
        let (_, layer) = capturing(|| cache.boot_pass(hold));
        assert!(messages(&layer, "WARN").iter().any(|m| m.contains("RESTACT_COMPILE_CACHE_MAX_BYTES")), "the boot warning");
        let (_, layer) = capturing(|| load(&cache, &engine, &comp(2)));
        assert!(messages(&layer, "WARN").is_empty(), "no warning after it: {:?}", messages(&layer, "WARN"));
        assert!(messages(&layer, "DEBUG").iter().any(|m| m.contains("no room beside the pinned runners")), "a debug line says why");
    }
}

// ==========================================================================================
// Figures (ADR-0172 F1, F2): measurements with stop rules, not assertions of the protocol. Run
// with `cargo test -p restactd --lib compile_cache_tests::figures -- --ignored --nocapture`.
// ==========================================================================================

mod figures {
    use super::bound::*;
    use super::*;

    use crate::compile_cache::{Seen, StoreCtx};

    fn scratch() -> tempfile::TempDir {
        // On the checkout's disk, not a size-limited tmpfs: F1 writes 2 GiB.
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/figures");
        std::fs::create_dir_all(&base).unwrap();
        tempfile::tempdir_in(base).unwrap()
    }

    /// `Dirty` and `Writeback` from `/proc/meminfo`, in kB.
    fn writeback() -> (u64, u64) {
        let info = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let kb = |key: &str| {
            info.lines().find_map(|l| l.strip_prefix(key)?.trim().trim_end_matches("kB").trim().parse().ok()).unwrap_or(0)
        };
        (kb("Dirty:"), kb("Writeback:"))
    }

    #[test]
    #[ignore = "measures one pass over a directory filled to the 2 GiB default"]
    fn f1_one_pass_over_a_full_default_cache() {
        let engine = engine();
        let tmp = scratch();
        let cap = 2u64 << 30;
        let cache = server(&cfg_cap(tmp.path(), cap), &engine);
        let smallest = entry_len(&engine, &comp(0));
        // The counted size of one entry: its 4 KiB block count, or the floor of a 16,384th of the cap.
        let each = round_up(smallest).max(round_up(cap.div_ceil(16_384)));
        let n = cap / each;
        let dir = make_fp_dir(&cache);
        for i in 0..n {
            let p = dir.join(format!("{:064x}.cwasm", i + 1));
            std::fs::write(&p, vec![0u8; smallest as usize]).unwrap();
            aged_secs(&p, 100 + (i % 5000));
        }
        write_bound(&dir, n * each);
        // Settle the fill's writeback first, so the pass does not pay for it.
        let synced = std::process::Command::new("sync").arg("-f").arg(&dir).status().unwrap();
        assert!(synced.success());
        std::thread::sleep(Duration::from_secs(20));
        let before = writeback();
        let w = comp(7);
        let path = path_of(&dir, &w);
        let started = std::time::Instant::now();
        cache.store(&path, &sha_hex(&w), &vec![1u8; smallest as usize], &StoreCtx::call(Seen::Miss));
        let took = started.elapsed();
        let after = writeback();
        let (hold, phases) = cache.bound_seams().last_pass();
        eprintln!(
            "F1: smallest sealed entry {smallest} bytes ({each} counted), {n} entries filled; one store ({} evicted) took {took:?}; the pass held the lock {hold:?}: {phases:?}; Dirty/Writeback kB before {before:?} after {after:?}",
            cache.stats().evicted
        );
        assert_eq!(cache.stats().passes, 1);
        assert_eq!(cache.stats().evicted, 4097, "a store that needs room evicts a quarter of 16,384, plus one");
    }

    #[test]
    #[ignore = "measures lock holds beside a writeback-heavy dd; needs a disk"]
    fn f2_reserve_and_settle_holds_without_a_pass() {
        let engine = engine();
        let tmp = scratch();
        let entry = 4usize << 20;
        let cache = Arc::new(server(&cfg_cap(tmp.path(), 64 << 20), &engine));
        let dir = make_fp_dir(&cache);
        let dd = std::process::Command::new("dd")
            .arg("if=/dev/zero")
            .arg(format!("of={}", tmp.path().join("dd.bin").display()))
            .args(["bs=1M", "count=4000", "conv=fsync"])
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let end = std::time::Instant::now() + Duration::from_secs(20);
        std::thread::scope(|s| {
            for t in 0..4u8 {
                let cache = cache.clone();
                let dir = dir.clone();
                s.spawn(move || {
                    let hex = format!("{:02x}", t + 1).repeat(32);
                    let path = dir.join(format!("{hex}.cwasm"));
                    let body = vec![t; entry];
                    while std::time::Instant::now() < end {
                        // Rewriting its own entry keeps the total steady, so no pass ever runs.
                        cache.store(&path, &hex, &body, &StoreCtx::call(Seen::Rejected));
                    }
                });
            }
        });
        let mut dd = dd;
        let _ = dd.kill();
        let _ = dd.wait();
        let mut holds = cache.bound_seams().holds();
        holds.sort();
        let max = holds.last().copied().unwrap_or_default();
        let p99 = holds.get(holds.len().saturating_sub(1) * 99 / 100).copied().unwrap_or_default();
        let (slow, phases) = cache.bound_seams().slowest();
        eprintln!(
            "F2: {} no-pass holds, p99 {p99:?}, max {max:?}; passes run {} (their holds are excluded)",
            holds.len(),
            cache.stats().passes
        );
        eprintln!("F2 slowest no-pass hold {slow:?}: {phases:?}");
    }
}
