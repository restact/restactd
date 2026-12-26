//! restact#571: loading the verb index must read each DISTINCT stored blob at most once,
//! however many deployed verbs point at it, so one invocation's cost (which under process
//! isolation rebuilds the index in the worker) does not grow with the number of verbs.
//!
//! The pin counts `Store::get_blob` calls through a counting wrapper (behaviour at the store
//! seam, not timing). The shared bytes are the script tier's runner component; raw-wasm
//! verbs get the same rule, and a retired core-module blob must still be refused for every
//! route that points at it.
//!
//! Run with `CARGO_BUILD_JOBS=3 cargo test -p restactd blob_read`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::{Arc, Mutex};

use crate::policy::Policy;
use crate::store::{
    Cursor, DeploymentRecord, GrantPatch, GrantRecord, MemStore, Query, QueryRow, RegistrationRecord, SecretRotation,
    Store,
};
use crate::wasm_exec::{DeployOptions, Limits, VerbKind, WasmtimeExecutor};

/// Wraps a store and counts `get_blob` calls per sha256.
pub(crate) struct CountingStore {
    inner: Arc<dyn Store>,
    reads: Mutex<HashMap<String, usize>>,
    bytes: std::sync::atomic::AtomicU64,
}

impl CountingStore {
    pub(crate) fn new(inner: Arc<dyn Store>) -> Arc<Self> {
        Arc::new(Self { inner, reads: Mutex::new(HashMap::new()), bytes: Default::default() })
    }
    /// Blob bytes handed back to callers since the last reset.
    pub(crate) fn bytes_read(&self) -> u64 {
        self.bytes.load(std::sync::atomic::Ordering::SeqCst)
    }
    pub(crate) fn reads_of(&self, sha: &str) -> usize {
        self.reads.lock().unwrap().get(sha).copied().unwrap_or(0)
    }
    fn snapshot(&self) -> HashMap<String, usize> {
        self.reads.lock().unwrap().clone()
    }
    pub(crate) fn reset(&self) {
        self.reads.lock().unwrap().clear();
        self.bytes.store(0, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Store for CountingStore {
    fn put_blob(&self, a: &str, b: &[u8]) -> io::Result<()> {
        self.inner.put_blob(a, b)
    }
    /// The inner store's check reads past this wrapper, so it is counted here.
    fn repair_code_blob(&self, a: &str, b: &[u8]) -> io::Result<()> {
        *self.reads.lock().unwrap().entry(a.to_string()).or_insert(0) += 1;
        self.inner.repair_code_blob(a, b)
    }
    fn put_data_blob(&self, a: &str, b: &[u8], pin: &crate::store::BlobPin) -> io::Result<()> {
        self.inner.put_data_blob(a, b, pin)
    }
    fn release_blob_pins(&self, scope: &str, tree: Option<&str>) -> io::Result<crate::store::Reclaimed> {
        self.inner.release_blob_pins(scope, tree)
    }
    fn discard_writer_temp(&self, pid: u32) -> io::Result<()> {
        self.inner.discard_writer_temp(pid)
    }
    fn recount_blob_refs(&self) -> io::Result<()> {
        self.inner.recount_blob_refs()
    }
    fn reclaim_unreferenced_blobs(&self) -> io::Result<crate::store::Reclaimed> {
        self.inner.reclaim_unreferenced_blobs()
    }
    fn get_blob_bounded(&self, a: &str, max: u64) -> io::Result<crate::store::BlobRead> {
        *self.reads.lock().unwrap().entry(a.to_string()).or_insert(0) += 1;
        let r = self.inner.get_blob_bounded(a, max)?;
        if let crate::store::BlobRead::Found(b) = &r {
            self.bytes.fetch_add(b.len() as u64, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(r)
    }
    fn put_deployment(&self, r: &DeploymentRecord) -> io::Result<()> {
        self.inner.put_deployment(r)
    }
    fn deployments(&self) -> io::Result<Vec<DeploymentRecord>> {
        self.inner.deployments()
    }
    fn deployment(&self, route: &str) -> io::Result<Option<DeploymentRecord>> {
        self.inner.deployment(route)
    }
    fn delete_deployment(&self, r: &str) -> io::Result<()> {
        self.inner.delete_deployment(r)
    }
    fn label(&self) -> &'static str {
        self.inner.label()
    }
    fn backend_tag(&self) -> &'static str {
        self.inner.backend_tag()
    }
    fn get_attrs(&self, p: &str) -> io::Result<crate::store::Attrs> {
        self.inner.get_attrs(p)
    }
    fn put_attrs(&self, p: &str, a: &crate::store::Attrs) -> io::Result<()> {
        self.inner.put_attrs(p, a)
    }
    fn put_attrs_batch(&self, w: &[(String, crate::store::Attrs)]) -> io::Result<()> {
        self.inner.put_attrs_batch(w)
    }
    fn put_delete_batch(&self, w: &[(String, crate::store::Attrs)], d: &[String]) -> io::Result<()> {
        self.inner.put_delete_batch(w, d)
    }
    fn delete_attrs(&self, p: &str) -> io::Result<()> {
        self.inner.delete_attrs(p)
    }
    fn object_cap(&self) -> Option<u64> {
        self.inner.object_cap()
    }
    fn owner_object_count(&self, o: &str) -> std::io::Result<u64> {
        self.inner.owner_object_count(o)
    }
    fn storage_cap(&self) -> Option<u64> {
        self.inner.storage_cap()
    }
    fn owner_stored_bytes(&self, o: &str) -> std::io::Result<u64> {
        self.inner.owner_stored_bytes(o)
    }
    fn put_attrs_owner_move(&self, p: &str, a: &crate::store::Attrs) -> std::io::Result<()> {
        self.inner.put_attrs_owner_move(p, a)
    }
    fn recount_owner_objects(&self) -> std::io::Result<()> {
        self.inner.recount_owner_objects()
    }
    fn list_objects(&self) -> io::Result<Vec<String>> {
        self.inner.list_objects()
    }
    fn object_children(
        &self,
        parent: &str,
        after: Option<&str>,
        limit: usize,
    ) -> std::io::Result<(Vec<String>, Option<String>)> {
        self.inner.object_children(parent, after, limit)
    }
    fn probe_foreign_descendant(
        &self,
        prefix: &str,
        owner: Option<&str>,
        bound: usize,
    ) -> std::io::Result<crate::store::Probe> {
        self.inner.probe_foreign_descendant(prefix, owner, bound)
    }
    fn ordered_query_scans_prefix(&self) -> bool {
        self.inner.ordered_query_scans_prefix()
    }
    fn query(&self, q: &Query) -> io::Result<(Vec<QueryRow>, Option<Cursor>)> {
        self.inner.query(q)
    }
    fn put_registration(&self, r: &RegistrationRecord) -> io::Result<()> {
        self.inner.put_registration(r)
    }
    fn create_registration(&self, r: &RegistrationRecord, cap: usize) -> io::Result<bool> {
        self.inner.create_registration(r, cap)
    }
    fn registrations(&self) -> io::Result<Vec<RegistrationRecord>> {
        self.inner.registrations()
    }
    fn registration_present_shared(&self, id: &str) -> io::Result<Option<bool>> {
        self.inner.registration_present_shared(id)
    }
    fn delete_registration(&self, id: &str) -> io::Result<()> {
        self.inner.delete_registration(id)
    }
    fn put_grant(&self, r: &GrantRecord) -> io::Result<()> {
        self.inner.put_grant(r)
    }
    fn create_grant_record(&self, r: &GrantRecord, now: u64, prune: usize, cap: usize) -> io::Result<Option<usize>> {
        self.inner.create_grant_record(r, now, prune, cap)
    }
    fn record_exchange(&self, id: &str, now: u64, r: Option<&SecretRotation>) -> io::Result<Option<GrantRecord>> {
        self.inner.record_exchange(id, now, r)
    }
    fn consume_client_code(&self, h: &str) -> io::Result<Option<GrantRecord>> {
        self.inner.consume_client_code(h)
    }
    fn set_initial_secret(&self, id: &str, now: u64, h: &str) -> io::Result<bool> {
        self.inner.set_initial_secret(id, now, h)
    }
    fn patch_grant_fields(&self, id: &str, subject: &str, now: u64, p: &GrantPatch) -> io::Result<Option<GrantRecord>> {
        self.inner.patch_grant_fields(id, subject, now, p)
    }
    fn grants(&self) -> io::Result<Vec<GrantRecord>> {
        self.inner.grants()
    }
    fn delete_grant(&self, id: &str) -> io::Result<()> {
        self.inner.delete_grant(id)
    }
    fn grants_of_subject(&self, s: &str) -> io::Result<Vec<GrantRecord>> {
        self.inner.grants_of_subject(s)
    }
    fn exchanged_grants_for_actor(&self, a: &str) -> io::Result<Vec<GrantRecord>> {
        self.inner.exchanged_grants_for_actor(a)
    }
    fn grants_for_actor(&self, a: &str) -> io::Result<Vec<GrantRecord>> {
        self.inner.grants_for_actor(a)
    }
    fn wipe_all(&self) -> io::Result<()> {
        self.inner.wipe_all()
    }
    fn page_token_key(&self, fresh: &[u8; 32]) -> io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.inner.page_token_key(fresh)
    }
    fn load_page_token_key(&self) -> io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        self.inner.load_page_token_key()
    }
    fn load_identity_key(&self) -> std::io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        self.inner.load_identity_key()
    }
    fn put_identity_key(&self, key: &[u8; 32], replace: bool) -> std::io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.inner.put_identity_key(key, replace)
    }
    fn identity_key_id(&self) -> std::io::Result<Option<[u8; 32]>> {
        self.inner.identity_key_id()
    }
    fn put_identity_key_id(&self, id: &[u8; 32]) -> std::io::Result<()> {
        self.inner.put_identity_key_id(id)
    }
    fn identity_mode(&self) -> std::io::Result<Option<crate::identity::IdentityMode>> {
        self.inner.identity_mode()
    }
    fn put_identity_mode(&self, mode: crate::identity::IdentityMode) -> std::io::Result<()> {
        self.inner.put_identity_mode(mode)
    }
    fn checkpoint(&self, dest: &std::path::Path) -> io::Result<()> {
        self.inner.checkpoint(dest)
    }
}

fn opts(media: &str) -> DeployOptions {
    DeployOptions {
        http: None,
        kind: VerbKind::Action,
        limits: Limits::default(),
        allowed_calls: HashSet::new(),
        source_media_type: media.to_string(),
        policy: Policy::default_for("anonymous"),
        grant_compose: false,
        grant_data: false,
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

/// A valid, distinct (per `i`) empty-ish component.
fn component(i: usize) -> Vec<u8> {
    crate::tests::link_at_deploy_tests::verb_component(&format!(r#"(core module (func (export "f{i}")))"#))
}

fn runner_or_skip() -> Option<Vec<u8>> {
    let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    match std::fs::read(&p) {
        Ok(b) => Some(b),
        Err(_) => {
            if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
                panic!("RESTACT_REQUIRE_JS=1 but js-runner unavailable at {}", p.display());
            }
            eprintln!("  (skip) js-runner unavailable");
            None
        }
    }
}

/// Deploy `n` script verbs sharing the one runner blob; return the store and the runner's sha.
fn store_with_script_verbs(runner: &[u8], n: usize) -> (Arc<MemStore>, String) {
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store.clone()).unwrap();
    let runner_sha = exec.register_script_runtime("text/javascript", runner).unwrap();
    for i in 0..n {
        exec.deploy_source(
            &format!("blob:s{i}"),
            format!("function invoke(x){{ return \"{i}\"; }}").as_bytes(),
            opts("text/javascript"),
        )
        .unwrap();
    }
    (store, runner_sha)
}

fn assert_each_blob_read_at_most_once(counting: &CountingStore, what: &str) {
    for (sha, n) in counting.snapshot() {
        assert!(n <= 1, "{what}: blob {sha} was read {n} times; each distinct blob is read at most once");
    }
}

#[test]
fn blob_read_script_verbs_share_one_runner_read_regardless_of_count() {
    let Some(runner) = runner_or_skip() else { return };
    for n in [1usize, 40] {
        let (store, runner_sha) = store_with_script_verbs(&runner, n);
        let counting = CountingStore::new(store);
        let exec = WasmtimeExecutor::new(counting.clone()).unwrap();
        for i in 0..n {
            assert!(exec.verb_info(&format!("blob:s{i}")).is_some(), "n={n}: verb {i} must still be indexed");
        }
        assert!(
            counting.reads_of(&runner_sha) <= 1,
            "n={n}: the shared runner blob was read {} times at load",
            counting.reads_of(&runner_sha)
        );
        assert_each_blob_read_at_most_once(&counting, &format!("load with {n} script verbs"));

        counting.reset();
        exec.reload_all();
        // Every record's code is unchanged, so the same-code shortcut skips the blob read.
        assert_eq!(
            counting.reads_of(&runner_sha),
            0,
            "n={n}: reload_all of unchanged script verbs must not read the runner blob"
        );
    }
}

/// N records whose code changed to ONE shared new blob inside one `reload_all`: the shortcut
/// does not apply (the registered sha differs), so the blob IS read, and the reconcile's memo
/// shares that single read across every record.
#[test]
fn blob_read_reload_all_reads_a_shared_changed_blob_once() {
    const N: usize = 12;
    let store = Arc::new(MemStore::new());
    {
        let exec = WasmtimeExecutor::new(store.clone()).unwrap();
        for i in 0..N {
            exec.deploy(&format!("blob:chg{i}"), &component(i), opts("application/wasm")).unwrap();
        }
    }
    let counting = CountingStore::new(store.clone());
    let exec = WasmtimeExecutor::new(counting.clone()).unwrap();
    for i in 0..N {
        assert!(exec.verb_info(&format!("blob:chg{i}")).is_some());
    }
    // A peer ships the same new code for every route.
    let new_bytes = component(1000);
    let new_sha = crate::store::sha256_hex(&new_bytes);
    store.put_blob(&new_sha, &new_bytes).unwrap();
    for mut rec in store.deployments().unwrap() {
        rec.sha256 = new_sha.clone();
        store.put_deployment(&rec).unwrap();
    }
    counting.reset();
    exec.reload_all();
    assert_eq!(
        counting.reads_of(&new_sha),
        1,
        "{N} records sharing one changed blob must read it exactly once per reconcile"
    );
    for i in 0..N {
        assert!(exec.verb_info(&format!("blob:chg{i}")).is_some(), "route {i} stays indexed after the change");
    }
    assert_each_blob_read_at_most_once(&counting, "reload_all with a shared changed blob");
}

#[test]
fn blob_read_raw_wasm_distinct_blobs_are_each_read_once_and_shared_blobs_once() {
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store.clone()).unwrap();
    let mut shas = Vec::new();
    for i in 0..5 {
        let info = exec.deploy(&format!("blob:raw{i}"), &component(i), opts("application/wasm")).unwrap();
        shas.push(info.sha256);
    }
    // Five more routes carrying the SAME bytes as blob 0.
    for j in 0..5 {
        exec.deploy(&format!("blob:dup{j}"), &component(0), opts("application/wasm")).unwrap();
    }
    drop(exec);

    let counting = CountingStore::new(store);
    let exec = WasmtimeExecutor::new(counting.clone()).unwrap();
    for (i, sha) in shas.iter().enumerate().take(5) {
        assert!(exec.verb_info(&format!("blob:raw{i}")).is_some());
        assert_eq!(counting.reads_of(sha), 1, "distinct blob {i} must still be read and validated, once");
    }
    for j in 0..5 {
        assert!(exec.verb_info(&format!("blob:dup{j}")).is_some(), "a route sharing a validated blob stays indexed");
    }
    assert_each_blob_read_at_most_once(&counting, "raw wasm load");
}

#[test]
fn blob_read_core_module_blob_is_refused_for_every_route_sharing_it() {
    let store = Arc::new(MemStore::new());
    {
        let exec = WasmtimeExecutor::new(store.clone()).unwrap();
        exec.deploy("blob:seed", &component(0), opts("application/wasm")).unwrap();
    }
    // A retired core-module blob (layer byte 0), referenced by three routes.
    let core = wat::parse_str("(module)").unwrap();
    let core_sha = crate::store::sha256_hex(&core);
    store.put_blob(&core_sha, &core).unwrap();
    let seed = store.deployments().unwrap().into_iter().find(|r| r.route == "blob:seed").unwrap();
    for i in 0..3 {
        let mut rec = seed.clone();
        rec.route = format!("blob:core{i}");
        rec.sha256 = core_sha.clone();
        rec.source_sha256 = None;
        rec.imports = Vec::new();
        store.put_deployment(&rec).unwrap();
    }

    let counting = CountingStore::new(store);
    let exec = WasmtimeExecutor::new(counting.clone()).unwrap();
    assert!(exec.verb_info("blob:seed").is_some(), "the valid component stays indexed");
    for i in 0..3 {
        assert!(
            exec.verb_info(&format!("blob:core{i}")).is_none(),
            "route {i}: a retired core-module blob must be refused at load, even when another route shares it"
        );
    }
    assert!(counting.reads_of(&core_sha) <= 1, "the shared core-module blob is read at most once");
}

/// Persisted imports are authoritative: loading N routes that share one component with no
/// imports must not compile it per route. Counted at the compile cache (every compile of a
/// component goes through it), so the count must not grow with N.
#[test]
fn blob_read_no_import_component_is_not_recompiled_per_route() {
    use crate::compile_cache::CompileCacheConfig;
    let lookups = |dir: String| move |k: &str| (k == "RESTACT_COMPILE_CACHE_DIR").then(|| dir.clone());
    let mut counts = Vec::new();
    for n in [1usize, 40] {
        let tmp = tempfile::tempdir().unwrap();
        let cc = tmp.path().join("cc");
        let cfg = CompileCacheConfig::resolve(lookups(cc.to_str().unwrap().to_string())).unwrap().unwrap();
        let store = Arc::new(MemStore::new());
        {
            let exec = WasmtimeExecutor::new(store.clone()).unwrap();
            exec.deploy("blob:seed", &component(0), opts("application/wasm")).unwrap();
        }
        let seed = store.deployments().unwrap().into_iter().find(|r| r.route == "blob:seed").unwrap();
        assert!(seed.imports.is_empty(), "the fixture component imports nothing");
        for i in 0..n {
            let mut rec = seed.clone();
            rec.route = format!("blob:noimp{i}");
            store.put_deployment(&rec).unwrap();
        }
        let exec = WasmtimeExecutor::new_with_compile_cache(store, Some(cfg)).unwrap();
        assert!(exec.verb_info(&format!("blob:noimp{}", n - 1)).is_some());
        let s = exec.compile_cache_stats();
        counts.push(s.hits + s.misses + s.rejected);
    }
    assert_eq!(counts[0], counts[1], "compile work must not grow with the number of routes: {counts:?}");
    assert_eq!(counts[1], 0, "loading an index compiles nothing: {counts:?}");
}

fn py_runner_or_skip() -> Option<Vec<u8>> {
    let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm");
    match std::fs::read(&p) {
        Ok(b) => Some(b),
        Err(_) => {
            if std::env::var("RESTACT_REQUIRE_PY").as_deref() == Ok("1") {
                panic!("RESTACT_REQUIRE_PY=1 but py-runner unavailable at {}", p.display());
            }
            eprintln!("  (skip) py-runner unavailable");
            None
        }
    }
}

/// One process-isolation call rebuilds the index in a worker, so the blob reads of ONE load
/// are the per-call cost. With JavaScript, Python and Rust verbs deployed, adding more script
/// verbs (which share their tier's runner blob) must add no blob reads at all: the total for
/// 20 script verbs of each tier equals the total for 2.
#[test]
fn blob_read_total_reads_per_load_do_not_grow_with_script_verbs() {
    let (Some(js), Some(py)) = (runner_or_skip(), py_runner_or_skip()) else { return };
    let mut totals = Vec::new();
    for n in [2usize, 20] {
        let store = Arc::new(MemStore::new());
        let exec = WasmtimeExecutor::new(store.clone()).unwrap();
        let js_sha = exec.register_script_runtime("text/javascript", &js).unwrap();
        let py_sha = exec.register_script_runtime("text/x-python", &py).unwrap();
        for i in 0..n {
            exec.deploy_source(
                &format!("blob:js{i}"),
                format!("function invoke(x){{ return \"{i}\"; }}").as_bytes(),
                opts("text/javascript"),
            )
            .unwrap();
            exec.deploy_source(
                &format!("blob:py{i}"),
                format!("def invoke(x):\n    return \"{i}\"\n").as_bytes(),
                opts("text/x-python"),
            )
            .unwrap();
        }
        for i in 0..2 {
            exec.deploy(&format!("blob:rs{i}"), &component(i), opts("application/wasm")).unwrap();
        }
        drop(exec);

        let counting = CountingStore::new(store);
        let exec = WasmtimeExecutor::new(counting.clone()).unwrap();
        assert!(exec.verb_info(&format!("blob:js{}", n - 1)).is_some(), "n={n}: a JS verb is indexed");
        assert!(exec.verb_info(&format!("blob:py{}", n - 1)).is_some(), "n={n}: a Python verb is indexed");
        assert!(exec.verb_info("blob:rs1").is_some(), "n={n}: a Rust verb is indexed");
        assert!(
            counting.reads_of(&js_sha) <= 1 && counting.reads_of(&py_sha) <= 1,
            "n={n}: each runner is read at most once"
        );
        assert_each_blob_read_at_most_once(&counting, &format!("load with {n} script verbs per tier"));
        totals.push(counting.snapshot().values().sum::<usize>());
    }
    assert_eq!(totals[0], totals[1], "blob reads per load must not grow with the script verb count: {totals:?}");
}

/// restact#204: `refresh_held` (the multi-node verb section's re-read) reports a blob READ error
/// instead of leaving the route unregistered and answering Ok; `reload_route` stays best-effort.
#[test]
fn refresh_route_reports_a_blob_read_error() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let faulty = crate::tests::fault_store_tests::FaultStore::new(store.clone());
    let b = WasmtimeExecutor::new(faulty.clone()).unwrap(); // B starts empty and stale
    let a = WasmtimeExecutor::new(store).unwrap();
    let info = a.deploy("blob:peer", &component(0), opts("application/wasm")).unwrap();
    faulty.fail_get_blob(&info.sha256);
    assert!(b.refresh_held("blob:peer").is_err(), "a failed blob read must not read as a clean refresh");
    assert!(b.verb_info("blob:peer").is_none());
    b.reload_route("blob:peer"); // log-and-ignore, never panics
    faulty.heal();
    b.refresh_held("blob:peer").unwrap();
    assert!(b.verb_info("blob:peer").is_some());
}

/// restact#204: a stored record this node cannot load (here: its blob is absent) is an error from
/// `refresh_held`, never "no such route", so a create-only or a first-deployer POST cannot win.
#[test]
fn refresh_route_refuses_a_stored_record_it_cannot_load() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let faulty = crate::tests::fault_store_tests::FaultStore::new(store.clone());
    let b = WasmtimeExecutor::new(faulty.clone()).unwrap();
    let a = WasmtimeExecutor::new(store).unwrap();
    let info = a.deploy("blob:hidden", &component(1), opts("application/wasm")).unwrap();
    faulty.hide_blob(&info.sha256);
    assert!(b.refresh_held("blob:hidden").is_err(), "a present but unloadable record must fail closed");
    assert!(b.verb_registration_at("blob:hidden").is_none());
    faulty.heal();
    b.refresh_held("blob:hidden").unwrap();
    assert!(b.verb_registration_at("blob:hidden").is_some());
}

/// restact#204: `refresh_definitions(instance_path)` refreshes the defining wildcard pattern too,
/// under one reconcile guard (a second `begin_reconcile` on this thread would self-deadlock).
#[test]
fn refresh_route_with_pattern_does_not_self_deadlock() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let b = Arc::new(WasmtimeExecutor::new(store.clone()).unwrap()); // B starts empty and stale
    let a = WasmtimeExecutor::new(store).unwrap();
    a.deploy("wild/{id}:go", &component(2), opts("application/wasm")).unwrap();
    b.refresh_held("wild/{id}:go").unwrap(); // B now knows the pattern, so the instance path resolves to it
    let (tx, rx) = std::sync::mpsc::channel();
    let bb = b.clone();
    std::thread::spawn(move || {
        let _ = tx.send(bb.refresh_definitions("wild/7:go"));
    });
    let r = rx
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("refresh_definitions hung (reconcile guard re-entered)");
    r.unwrap();
    // A peer redeploys the pattern; only a pattern-refreshing re-read of the INSTANCE path sees it.
    a.deploy("wild/{id}:go", &component(3), opts("application/wasm")).unwrap();
    b.refresh_held("wild/7:go").unwrap();
    assert_ne!(
        b.verb_code("wild/{id}:go").unwrap().0,
        component(3),
        "an exact-only refresh must not touch the pattern"
    );
    b.refresh_definitions("wild/7:go").unwrap();
    assert_eq!(b.verb_code("wild/{id}:go").unwrap().0, component(3), "the defining pattern was refreshed");
}

/// restact#204: B holds an OLDER entry and the peer's newer record is unloadable here: the refresh
/// fails closed instead of keeping the stale entry (whose owner and policy a decision would read).
#[test]
fn refresh_route_refuses_to_keep_a_stale_entry_over_an_unloadable_record() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let faulty = crate::tests::fault_store_tests::FaultStore::new(store.clone());
    let b = WasmtimeExecutor::new(faulty.clone()).unwrap();
    let a = WasmtimeExecutor::new(store).unwrap();
    a.deploy("blob:stale", &component(1), opts("application/wasm")).unwrap();
    b.refresh_held("blob:stale").unwrap();
    let newer = a.deploy("blob:stale", &component(2), opts("application/wasm")).unwrap();
    faulty.hide_blob(&newer.sha256);
    assert!(b.refresh_held("blob:stale").is_err(), "a stale entry must not stand in for an unloadable newer record");
    faulty.heal();
    b.refresh_held("blob:stale").unwrap();
    assert_eq!(b.verb_code("blob:stale").unwrap().1, newer.sha256);
}

// ---- restact#1177: `refresh_held` re-reads a route under the caller's cluster lock WITHOUT the
// registry-wide reconcile mutex. Every wait is bounded, so a red run fails cleanly instead of
// hanging; a thread still blocked is freed when the unwinding test drops its reconcile guard.

/// Run `refresh_held` on its own thread and wait at most `within` for it.
fn refresh_held_within(b: &Arc<WasmtimeExecutor>, route: &str, within: std::time::Duration) -> io::Result<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (bb, r) = (b.clone(), route.to_string());
    std::thread::spawn(move || {
        let _ = tx.send(bb.refresh_held(&r));
    });
    rx.recv_timeout(within)
        .expect("refresh_held waited on the reconcile mutex held by a running reconcile (restact#1177)")
}

/// A peer node's registry (`b`) starts stale; `a` deploys `route` as `component(i)`.
fn held_pair(route: &str, i: usize) -> (WasmtimeExecutor, Arc<WasmtimeExecutor>, Arc<dyn Store>) {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let b = Arc::new(WasmtimeExecutor::new(store.clone()).unwrap());
    let a = WasmtimeExecutor::new(store.clone()).unwrap();
    a.deploy(route, &component(i), opts("application/wasm")).unwrap();
    (a, b, store)
}

#[test]
fn refresh_held_does_not_wait_for_a_running_reconcile() {
    let (_a, b, _store) = held_pair("held:nowait", 20);
    // A helper thread plays `reload_all`: it owns the reconcile mutex until released (or until the
    // test unwinds and drops `release`).
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel::<()>();
    let bb = b.clone();
    let holder = std::thread::spawn(move || {
        let (_g, _floor) = bb.registry().begin_reconcile();
        ready_tx.send(()).unwrap();
        let _ = release_rx.recv_timeout(std::time::Duration::from_secs(30));
    });
    ready_rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the reconcile guard was taken (intercept fired)");
    refresh_held_within(&b, "held:nowait", std::time::Duration::from_secs(2)).unwrap();
    assert!(b.verb_registration_at("held:nowait").is_some(), "the held refresh indexed the stored row");
    drop(release);
    holder.join().unwrap();
}

#[test]
fn refresh_held_wins_over_an_older_reconcile_snapshot() {
    let (a, b, store) = held_pair("held:wins", 21);
    b.refresh_held("held:wins").unwrap();
    // R: a reconcile that began (floor taken) and read v1.
    let (_r, floor) = b.registry().begin_reconcile();
    let v1 = store.deployment("held:wins").unwrap().unwrap();
    a.deploy("held:wins", &component(22), opts("application/wasm")).unwrap();
    refresh_held_within(&b, "held:wins", std::time::Duration::from_secs(2)).unwrap();
    assert_eq!(b.verb_code("held:wins").unwrap().0, component(22), "the held refresh applied the newer stored row");
    b.reconcile_insert_at_floor(&v1, floor); // R finishes with its stale v1 snapshot
    assert_eq!(b.verb_code("held:wins").unwrap().0, component(22), "R's older snapshot must not undo the held refresh");
}

#[test]
fn refresh_held_removal_survives_a_running_reconcile() {
    let (_a, b, store) = held_pair("held:gone", 23);
    b.refresh_held("held:gone").unwrap();
    let (_r, floor) = b.registry().begin_reconcile();
    let old = store.deployment("held:gone").unwrap().unwrap();
    store.delete_deployment("held:gone").unwrap();
    refresh_held_within(&b, "held:gone", std::time::Duration::from_secs(2)).unwrap();
    assert!(b.verb_registration_at("held:gone").is_none(), "the held refresh dropped the removed route");
    assert_eq!(b.registry().tombstone_count(), 1, "the removal is tombstoned while a reconcile runs");
    b.reconcile_insert_at_floor(&old, floor); // R finishes with its stale snapshot
    assert!(b.verb_registration_at("held:gone").is_none(), "R's older snapshot must not resurrect the removed route");
}
