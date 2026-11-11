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
    // The temp file used for the atomic rename is gone.
    let names: Vec<String> = std::fs::read_dir(&fp)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(names.iter().all(|n| n.ends_with(".cwasm")), "no stray temp files: {names:?}");
    let s = stats(&exec);
    assert_eq!((s.hits, s.misses, s.rejected), (0, 1, 0), "first load is a miss");

    // The entry is a sealed entry under the host's key (D4) and opens through the crate.
    let comp = exec.compile(&wasm).unwrap();
    let engine = comp.engine().clone();
    let fpr = restact_cwasm::Fingerprint::of(&engine);
    restact_cwasm::open(&engine, cfg.key(), &fpr, &sha_raw(&wasm), &std::fs::read(&entry).unwrap())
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
            let sealed = restact_cwasm::seal(cfg.key(), &fpr, &sha_raw(&b), &comp_b).unwrap();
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
    let planted = restact_cwasm::seal(&attacker, &fpr, &sha_raw(&wasm), &comp).unwrap();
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
        mac.update(b"restact-compile-cache-v1");
        mac.update(fpr.as_bytes());
        mac.update(&sha_raw(&wasm));
        mac.update(garbage);
        let mut v = b"RACWCC1\n".to_vec();
        v.extend_from_slice(&mac.finalize().into_bytes());
        v.extend_from_slice(garbage);
        v
    };
    // Prove the forgery is what the test claims: the tag verifies and only the artifact is refused.
    assert!(
        matches!(
            restact_cwasm::open(comp.engine(), cfg.key(), &fpr, &sha_raw(&wasm), &sealed),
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
    restact_cwasm::open(comp.engine(), &operator, &fpr, &sha_raw(&wasm), &entry).expect("sealed under the operator key");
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
    let probe = |c: &CompileCacheConfig| restact_cwasm::seal(c.key(), &fpr, &[9u8; 32], &comp).unwrap();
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
