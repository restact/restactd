//! #1690: a blob read is bounded by its class ceiling, at the store and at every caller.
//!
//! Store cells (Mem, Fs; PostgreSQL is in `pg/blob_bounded_tests.rs`) pin `get_blob_bounded`: exactly `max` bytes is
//! found, one more is `TooLarge` carrying the stored length, and the oversize file is refused unread. Caller cells
//! record the `max` each read site passes, so a site that forgets its bound (or reads with `u64::MAX`) fails.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::io;
use std::sync::{Arc, Mutex};

use crate::auth::Principal;
use crate::policy::Policy;
use crate::store::{
    blob_oversize_len, is_blob_integrity_fault, read_blob, sha256_hex, BlobClass, BlobRead, Cursor, DeploymentRecord,
    FsStore, GrantPatch, GrantRecord, MemStore, Query, QueryRow, RegistrationRecord, SecretRotation, Store,
};
/// The script write cap (deploy.rs), 256 KiB; `frame::MAX_SOURCE_BYTES` is private to the executor.
const MAX_SOURCE_BYTES: u64 = 256 * 1024;

use crate::wasm_exec::{DeployOptions, Limits, VerbKind, WasmtimeExecutor};

fn is_missing(r: &BlobRead) -> bool {
    matches!(r, BlobRead::Missing)
}

fn found(r: BlobRead) -> Option<Vec<u8>> {
    match r {
        BlobRead::Found(b) => Some(b),
        _ => None,
    }
}

// ---- The edges of `max`, per store ---------------------------------------------------------

/// Plants raw bytes under a blob name, bypassing the store's own write.
type Plant<'a> = &'a dyn Fn(&str, &[u8]);

fn s1_edges(store: &dyn Store, root_fs_blob: Option<Plant<'_>>) {
    let bytes = b"0123456789".to_vec();
    let sha = sha256_hex(&bytes);
    store.put_blob(&sha, &bytes).unwrap();
    assert_eq!(found(store.get_blob_bounded(&sha, 10).unwrap()), Some(bytes.clone()), "exactly max bytes is found");
    assert_eq!(found(store.get_blob_bounded(&sha, 11).unwrap()), Some(bytes.clone()), "under max is found");
    let r = store.get_blob_bounded(&sha, 9).unwrap();
    assert!(
        matches!(r, BlobRead::TooLarge { len: 10 }),
        "one byte over max is TooLarge carrying the stored length, got {r:?}"
    );
    assert!(is_missing(&store.get_blob_bounded(&sha256_hex(b"absent"), 10).unwrap()), "an absent hash is Missing");
    if let Some(plant) = root_fs_blob {
        // Bytes under a name they do not hash to, within max: damage, not Missing.
        let wrong = sha256_hex(b"some other preimage");
        plant(&wrong, b"not the preimage");
        let e = store.get_blob_bounded(&wrong, 1024).unwrap_err();
        assert!(is_blob_integrity_fault(&e), "wrong-hash bytes within max are an integrity fault: {e}");
    }
}

fn s1_mem_store_bounded_read_edges() {
    s1_edges(&MemStore::new(), None);
}

fn s1_fs_store_bounded_read_edges() {
    let dir = tempfile::tempdir().unwrap();
    let fs = FsStore::open(dir.path()).unwrap();
    let blobs = dir.path().join("blobs");
    s1_edges(&fs, Some(&|sha, b| std::fs::write(blobs.join(format!("{sha}.wasm")), b).unwrap()));
}

// ---- An oversize Fs blob is refused without being read ---------------------------------------------------

const CHILD_ENV: &str = "RESTACT_BOUNDED_READ_BLOB_DIR";
const GIB: u64 = 1 << 30;

/// Re-executed by `s2_an_oversize_fs_blob_is_refused_without_reading_it`: no-op unless the parent set `CHILD_ENV`.
#[test]
fn s2_child() {
    let Ok(dir) = std::env::var(CHILD_ENV) else { return };
    // A refusal that fails must exit non-zero, never abort: no core dump, ever.
    let _ = rustix::process::setrlimit(
        rustix::process::Resource::Core,
        rustix::process::Rlimit { current: Some(0), maximum: Some(0) },
    );
    let _ = rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable);
    let fs = FsStore::open(&dir).unwrap();
    let vm_kb: u64 = std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("VmSize:"))
        .and_then(|v| v.split_whitespace().next()?.parse().ok())
        .expect("VmSize");
    let limit = vm_kb * 1024 + 256 * 1024 * 1024;
    let sha = sha256_hex(b"sparse gibibyte");
    let f = std::fs::File::create(std::path::Path::new(&dir).join("blobs").join(format!("{sha}.wasm"))).unwrap();
    f.set_len(GIB).unwrap();
    drop(f);
    // Only the soft limit is lowered, so it can be lifted again and the harness exits normally (the library may not
    // call `process::exit`, and a hard limit would also bind the harness's own teardown).
    let orig = rustix::process::getrlimit(rustix::process::Resource::As);
    let lim = rustix::process::Rlimit { current: Some(limit), maximum: orig.maximum };
    if rustix::process::setrlimit(rustix::process::Resource::As, lim).is_err() {
        println!("NOLIMIT-MARK");
        return;
    }
    let out = match fs.get_blob_bounded(&sha, 10 * 1024 * 1024) {
        Ok(r) => format!("{r:?}"),
        Err(e) => format!("Err({e})"),
    };
    rustix::process::setrlimit(rustix::process::Resource::As, orig).expect("lift the address-space limit");
    println!("READ-RESULT {out}");
}

/// A read-then-check store cannot allocate the gibibyte under the child's address-space limit, so it answers an
/// error where the bounded one answers `TooLarge` from the file's length alone.
fn s2_an_oversize_fs_blob_is_refused_without_reading_it() {
    if !cfg!(target_os = "linux") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("blobs")).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tests::blob_bounded_tests::s2_child", "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, dir.path())
        .output()
        .expect("spawn the bounded-read child");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "the bounded-read child must exit 0: {:?}\n{text}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    if text.contains("NOLIMIT-MARK") {
        panic!("RLIMIT_AS could not be set, so the no-whole-read proof did not run");
    }
    let line = text.lines().find(|l| l.contains("READ-RESULT")).unwrap_or_else(|| panic!("no read result in: {text}"));
    assert!(
        line.contains(&format!("TooLarge {{ len: {GIB} }}")),
        "a 1 GiB blob over a 10 MiB max must be TooLarge with its length, refused unread; got: {line}"
    );
}

// ---- A link or a special file at the blob name is damage, never followed ---------------------

fn s3_a_symlink_or_fifo_at_the_blob_name_is_an_integrity_fault() {
    let dir = tempfile::tempdir().unwrap();
    let fs = FsStore::open(dir.path()).unwrap();
    let blobs = dir.path().join("blobs");
    let outside = dir.path().join("outside");
    std::fs::write(&outside, b"hello").unwrap();
    let linked = sha256_hex(b"hello");
    std::os::unix::fs::symlink(&outside, blobs.join(format!("{linked}.wasm"))).unwrap();
    let e = fs.get_blob_bounded(&linked, 1024).expect_err("a symlink is not a blob, even to the right bytes");
    assert!(
        is_blob_integrity_fault(&e),
        "a symlink at the blob name is an integrity fault (500 class), not a retryable io error: {e}"
    );

    let fifo_sha = sha256_hex(b"fifo");
    let fifo = blobs.join(format!("{fifo_sha}.wasm"));
    rustix::fs::mknodat(rustix::fs::CWD, &fifo, rustix::fs::FileType::Fifo, rustix::fs::Mode::from_raw_mode(0o600), 0)
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(fs.get_blob_bounded(&fifo_sha, 1024).map_err(|e| is_blob_integrity_fault(&e)));
    });
    match rx.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(Err(true)) => {}
        Ok(other) => panic!("a FIFO at the blob name must be an integrity fault, got {other:?}"),
        Err(_) => panic!("a FIFO at the blob name hung the read"),
    }
}

/// A repair writes only bytes that hash to the name.
fn s4_repair_code_blob_refuses_other_bytes_and_leaves_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let fs = FsStore::open(dir.path()).unwrap();
    let sha = sha256_hex(b"sound code");
    fs.put_blob(&sha, b"sound code").unwrap();
    let path = dir.path().join("blobs").join(format!("{sha}.wasm"));
    std::fs::write(&path, b"damaged").unwrap();
    let e = fs.repair_code_blob(&sha, b"other bytes").expect_err("bytes that do not hash to the name are refused");
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{e}");
    assert_eq!(std::fs::read(&path).unwrap(), b"damaged", "the refused repair changed the file");
}

// ---- classes and the helper ----------------------------------------------------------------------

fn the_class_ceilings_are_the_write_caps() {
    assert_eq!(BlobClass::Component.ceiling(), crate::MAX_MODULE_BYTES as u64);
    assert_eq!(BlobClass::Source.ceiling(), MAX_SOURCE_BYTES);
    if std::env::var("RESTACT_MAX_BLOB_BYTES").is_err() {
        assert_eq!(
            BlobClass::Data.ceiling(),
            8 * 1024 * 1024,
            "the data ceiling is RESTACT_MAX_BLOB_BYTES, 8 MiB by default"
        );
    }
}

/// An oversize blob reads as damage at every caller through `read_blob`: an integrity fault the existing arms
/// handle, marked oversize with the length, and whose text never names the length (it can reach a client).
fn read_blob_maps_oversize_to_an_integrity_fault_that_hides_the_length() {
    let store = MemStore::new();
    let over = vec![7u8; BlobClass::Source.ceiling() as usize + 1];
    let sha = sha256_hex(&over);
    store.put_blob(&sha, &over).unwrap();
    let e = read_blob(&store, &sha, BlobClass::Source).expect_err("over the source ceiling is refused");
    assert!(is_blob_integrity_fault(&e), "oversize is damage, not a retryable store error: {e}");
    assert_eq!(blob_oversize_len(&e), Some(over.len() as u64), "the oversize marker carries the stored length");
    let text = e.to_string();
    assert!(text.contains(&sha), "the text names the blob: {text}");
    assert!(!text.contains(&over.len().to_string()), "the text must not name the stored length: {text}");
    let ok = vec![7u8; 100];
    let ok_sha = sha256_hex(&ok);
    store.put_blob(&ok_sha, &ok).unwrap();
    assert_eq!(read_blob(&store, &ok_sha, BlobClass::Source).unwrap(), Some(ok), "within the ceiling reads");
    assert_eq!(read_blob(&store, &sha256_hex(b"none"), BlobClass::Source).unwrap(), None);
}

// ---- C1: every caller passes its class bound ----------------------------------------------------

/// Wraps a store and records `(sha, max)` of every blob read.
struct RecordingStore {
    inner: Arc<dyn Store>,
    reads: Mutex<Vec<(String, u64)>>,
}

impl RecordingStore {
    fn new(inner: Arc<dyn Store>) -> Arc<Self> {
        Arc::new(Self { inner, reads: Mutex::new(Vec::new()) })
    }
    fn reads(&self) -> Vec<(String, u64)> {
        self.reads.lock().unwrap().clone()
    }
    fn reset(&self) {
        self.reads.lock().unwrap().clear();
    }
    fn maxes_of(&self, sha: &str) -> Vec<u64> {
        self.reads().into_iter().filter(|(s, _)| s == sha).map(|(_, m)| m).collect()
    }
}

impl Store for RecordingStore {
    fn get_blob_bounded(&self, a: &str, max: u64) -> io::Result<BlobRead> {
        self.reads.lock().unwrap().push((a.to_string(), max));
        self.inner.get_blob_bounded(a, max)
    }
    fn put_blob(&self, a: &str, b: &[u8]) -> io::Result<()> {
        self.inner.put_blob(a, b)
    }
    fn put_data_blob(&self, a: &str, b: &[u8], pin: &crate::store::BlobPin) -> io::Result<()> {
        self.inner.put_data_blob(a, b, pin)
    }
    fn release_blob_pins(&self, scope: &str, tree: Option<&str>) -> io::Result<crate::store::Reclaimed> {
        self.inner.release_blob_pins(scope, tree)
    }
    fn recount_blob_refs(&self) -> io::Result<()> {
        self.inner.recount_blob_refs()
    }
    fn reclaim_unreferenced_blobs(&self) -> io::Result<crate::store::Reclaimed> {
        self.inner.reclaim_unreferenced_blobs()
    }
    fn discard_writer_temp(&self, pid: u32) -> io::Result<()> {
        self.inner.discard_writer_temp(pid)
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

fn alice() -> Principal {
    Principal {
        subject: Some("alice".to_string()),
        scopes: vec![],
        roles: vec![],
        groups: vec![],
        claims: std::collections::BTreeMap::new(),
        sub_scope: None,
        seeding: Default::default(),
    }
}

/// The JS runner, or a panic: these cells guard the source ceiling and must not pass by skipping.
fn runner_or_skip() -> Option<Vec<u8>> {
    let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    Some(
        std::fs::read(&p).unwrap_or_else(|_| {
            panic!("the js-runner is not built at {}: run scripts/build-js-runner.sh", p.display())
        }),
    )
}

fn data_ceiling() -> u64 {
    std::env::var("RESTACT_MAX_BLOB_BYTES")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(8 * 1024 * 1024)
}

/// No production read may be uncapped: a recorded `u64::MAX` is a read with no bound.
fn assert_no_uncapped(rec: &RecordingStore, what: &str) {
    let uncapped: Vec<_> = rec.reads().into_iter().filter(|(_, m)| *m == u64::MAX).collect();
    assert!(uncapped.is_empty(), "{what}: an uncapped blob read was made: {uncapped:?}");
}

/// The component sites: loading the index, `verb_code` (GET :verb/code), and the stored read for the compile
/// cache all read with the component ceiling.
fn c1_component_sites_read_with_the_component_ceiling() {
    let mem = Arc::new(MemStore::new());
    let comp = crate::tests::link_at_deploy_tests::verb_component(r#"(core module (func (export "f")))"#);
    let sha;
    {
        let exec = WasmtimeExecutor::new(mem.clone()).unwrap();
        sha = exec.deploy("blob:c1", &comp, opts("application/wasm")).unwrap().sha256;
    }
    let rec = RecordingStore::new(mem);
    let exec = WasmtimeExecutor::new(rec.clone()).unwrap();
    assert!(exec.verb_info("blob:c1").is_some(), "the verb loads");
    assert!(!rec.maxes_of(&sha).is_empty(), "loading the index must read the component through the recording store");
    assert_no_uncapped(&rec, "index load");
    for m in rec.maxes_of(&sha) {
        assert_eq!(m, crate::MAX_MODULE_BYTES as u64, "index load reads a component with MAX_MODULE_BYTES");
    }
    rec.reset();
    assert!(exec.verb_code("blob:c1").is_some());
    assert_eq!(
        rec.maxes_of(&sha),
        vec![crate::MAX_MODULE_BYTES as u64],
        "verb_code reads once, with the component ceiling"
    );
    assert_no_uncapped(&rec, "verb_code");
}

/// The source sites read a script with the source ceiling, and its runner (a component) with the component one.
fn c1_source_sites_read_with_the_source_ceiling() {
    let Some(runner) = runner_or_skip() else { return };
    let mem = Arc::new(MemStore::new());
    let (src_sha, runner_sha);
    {
        let exec = WasmtimeExecutor::new(mem.clone()).unwrap();
        runner_sha = exec.register_script_runtime("text/javascript", &runner).unwrap();
        let src = b"function invoke(x){ return \"1\"; }";
        exec.deploy_source("blob:src1", src, opts("text/javascript")).unwrap();
        src_sha = sha256_hex(src);
    }
    let rec = RecordingStore::new(mem);
    let exec = WasmtimeExecutor::new(rec.clone()).unwrap();
    rec.reset();
    assert!(exec.verb_source("blob:src1").is_some());
    assert_eq!(rec.maxes_of(&src_sha), vec![MAX_SOURCE_BYTES], "verb_source reads the script with MAX_SOURCE_BYTES");
    for m in rec.maxes_of(&runner_sha) {
        assert_eq!(m, crate::MAX_MODULE_BYTES as u64, "the runner is a component");
    }
    assert_no_uncapped(&rec, "verb_source");
}

/// The data sites: the data-plane GET and the checked binary read both read with the data ceiling.
fn c1_data_sites_read_with_the_data_ceiling() {
    let rec = RecordingStore::new(Arc::new(MemStore::new()));
    let exec = WasmtimeExecutor::new(rec.clone()).unwrap();
    let who = alice();
    let body = b"\x89PNG-1690".to_vec();
    exec.object_put_blob("media/c1", &who, "image/png", body.clone(), None).unwrap();
    let sha = sha256_hex(&body);
    rec.reset();
    match exec.object_get_repr("media/c1", &who, None) {
        crate::executors::ObjectRepr::Binary { bytes, .. } => assert_eq!(bytes, Some(body)),
        _ => panic!("the data-plane GET must serve the value"),
    }
    assert_eq!(rec.maxes_of(&sha), vec![data_ceiling()], "the data-plane GET reads with RESTACT_MAX_BLOB_BYTES");
    rec.reset();
    assert!(exec.object_get_blob_checked("media/c1", &who).unwrap().is_some());
    assert_eq!(
        rec.maxes_of(&sha),
        vec![data_ceiling()],
        "the checked binary read (native get_bytes, RouteExecutor) reads with the data ceiling"
    );
    assert_no_uncapped(&rec, "data reads");
}

/// A stored value over the data ceiling is the damaged-value 500 at the data plane and for a verb's read, and an
/// attacker-written `$blob-size` does not change that.
fn c1_an_oversize_data_value_is_damage_at_every_data_reader() {
    let mem = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(mem.clone()).unwrap();
    let who = alice();
    exec.object_put_blob("media/big", &who, "image/png", b"small".to_vec(), None).unwrap();
    let attrs = mem.get_attrs("media/big").unwrap();
    let over = vec![1u8; data_ceiling() as usize + 1];
    let sha = sha256_hex(&over);
    mem.put_blob(&sha, &over).unwrap();
    let mut planted = attrs.clone();
    planted.insert("$blob".to_string(), serde_json::Value::from(sha));
    planted.insert("$blob-size".to_string(), serde_json::Value::from("5"));
    mem.put_attrs("media/big", &planted).unwrap();
    assert!(
        matches!(exec.object_get_repr("media/big", &who, None), crate::executors::ObjectRepr::Integrity),
        "the data-plane GET of an oversize blob is the integrity answer (500 damaged), not the bytes"
    );
    match exec.object_get_blob_checked("media/big", &who) {
        Err(crate::wasm_exec::InvokeError::Internal(m)) => assert_eq!(m, crate::executors::DAMAGED_VALUE),
        other => panic!("a verb's read of an oversize blob is the damaged-value 500, got {other:?}"),
    }
}

/// The management sites: a policy write, a property write and a rollback each read the code blob with the
/// component ceiling.
fn c1_management_sites_read_with_the_component_ceiling() {
    let mem = Arc::new(MemStore::new());
    let comp1 = crate::tests::link_at_deploy_tests::verb_component(r#"(core module (func (export "f1")))"#);
    let comp2 = crate::tests::link_at_deploy_tests::verb_component(r#"(core module (func (export "f2")))"#);
    let (sha1, sha2);
    {
        let exec = WasmtimeExecutor::new(mem.clone()).unwrap();
        sha1 = exec.deploy("blob:m1", &comp1, opts("application/wasm")).unwrap().sha256;
        sha2 = exec.deploy("blob:m1", &comp2, opts("application/wasm")).unwrap().sha256;
    }
    let rec = RecordingStore::new(mem);
    let exec = WasmtimeExecutor::new(rec.clone()).unwrap();
    rec.reset();
    let _ = exec.set_policy_hinted("blob:m1", Policy::default_for("anonymous"), None, None, None, None);
    let _ = exec.set_properties("blob:m1", Vec::new(), None, None);
    let _ = exec.rollback("blob:m1", &sha1, None, None, None, None, None);
    let reads = rec.reads();
    assert!(
        reads.iter().any(|(s, _)| s == &sha1 || s == &sha2),
        "the management calls must read a code blob through the store: {reads:?}"
    );
    for (sha, max) in reads.iter().filter(|(s, _)| s == &sha1 || s == &sha2) {
        assert_eq!(*max, crate::MAX_MODULE_BYTES as u64, "management read of {sha} must use the component ceiling");
    }
    assert_no_uncapped(&rec, "set_policy_hinted / set_properties / rollback");
}

/// The management paths that re-read a script verb's source (a policy change and a rollback) use the source ceiling.
fn c1_source_management_sites_read_with_the_source_ceiling() {
    let Some(runner) = runner_or_skip() else { return };
    let mem = Arc::new(MemStore::new());
    let (s1, s2);
    {
        let exec = WasmtimeExecutor::new(mem.clone()).unwrap();
        exec.register_script_runtime("text/javascript", &runner).unwrap();
        let a = b"function invoke(x){ return \"a\"; }";
        let b = b"function invoke(x){ return \"b\"; }";
        exec.deploy_source("blob:sm", a, opts("text/javascript")).unwrap();
        exec.deploy_source("blob:sm", b, opts("text/javascript")).unwrap();
        s1 = sha256_hex(a);
        s2 = sha256_hex(b);
    }
    let rec = RecordingStore::new(mem.clone());
    let exec = WasmtimeExecutor::new(rec.clone()).unwrap();
    exec.register_script_runtime("text/javascript", &runner).unwrap();
    let first = mem
        .deployment("blob:sm")
        .unwrap()
        .expect("record")
        .history
        .into_iter()
        .find(|e| e.source_sha256.as_deref() == Some(s1.as_str()))
        .expect("history names the first source");
    rec.reset();
    let _ = exec.set_policy_hinted("blob:sm", Policy::default_for("anonymous"), None, None, None, None);
    assert!(!rec.maxes_of(&s2).is_empty(), "a policy change on a script verb must read its source");
    let _ = exec.rollback("blob:sm", &first.sha256, Some(&s1), Some("text/javascript"), None, None, None);
    assert!(!rec.maxes_of(&s1).is_empty(), "a rollback to a script version must read its source");
    for sha in [&s1, &s2] {
        for m in rec.maxes_of(sha) {
            assert_eq!(m, MAX_SOURCE_BYTES, "management read of source {sha} must use the source ceiling");
        }
    }
    assert_no_uncapped(&rec, "script verb set_policy_hinted / rollback");
}

/// Re-owning a verb record reads its code blob with the component ceiling, and the cell fails if the call never
/// reaches the read.
fn c1_reown_reads_with_the_component_ceiling() {
    let mem = Arc::new(MemStore::new());
    let comp = crate::tests::link_at_deploy_tests::verb_component(r#"(core module (func (export "f")))"#);
    let sha;
    {
        let exec = WasmtimeExecutor::new(mem.clone()).unwrap();
        sha = exec.deploy("blob:ro", &comp, opts("application/wasm")).unwrap().sha256;
    }
    let owner = mem.deployment("blob:ro").unwrap().expect("record").owner;
    let rec = RecordingStore::new(mem);
    let _ = crate::reown::reown_verb_record(rec.as_ref(), "blob:ro", &owner, "someone-else");
    assert!(
        !rec.maxes_of(&sha).is_empty(),
        "reown must reach the code-blob read (it was refused or skipped before it)"
    );
    for m in rec.maxes_of(&sha) {
        assert_eq!(m, crate::MAX_MODULE_BYTES as u64, "reown reads the code blob with the component ceiling");
    }
    assert_no_uncapped(&rec, "reown_verb_record");
}

/// The compile cache's stored read (a rollback or deploy planned by digest) reads with the component ceiling.
fn c1_the_compile_cache_stored_read_uses_the_component_ceiling() {
    let mem = Arc::new(MemStore::new());
    let comp1 = crate::tests::link_at_deploy_tests::verb_component(r#"(core module (func (export "s1")))"#);
    let comp2 = crate::tests::link_at_deploy_tests::verb_component(r#"(core module (func (export "s2")))"#);
    let sha1;
    {
        let exec = WasmtimeExecutor::new(mem.clone()).unwrap();
        sha1 = exec.deploy("blob:st", &comp1, opts("application/wasm")).unwrap().sha256;
        exec.deploy("blob:st", &comp2, opts("application/wasm")).unwrap();
    }
    let entry = mem
        .deployment("blob:st")
        .unwrap()
        .expect("record")
        .history
        .into_iter()
        .find(|e| e.sha256 == sha1)
        .expect("history names the first version");
    let digest = crate::compile_cache::StoredDigest::of_entry(&entry).expect("a stored digest");
    let rec = RecordingStore::new(mem);
    let exec = WasmtimeExecutor::new(rec.clone()).unwrap();
    rec.reset();
    assert_eq!(exec.read_stored_blob(&digest), Some(comp1), "the stored read serves the component");
    assert_eq!(rec.maxes_of(&sha1), vec![crate::MAX_MODULE_BYTES as u64], "the stored read uses the component ceiling");
}

/// A stored component over the ceiling is not served as code: `verb_code` answers `None`, the same as for a corrupt one.
fn c1_an_oversize_component_is_not_served_as_code() {
    let mem = Arc::new(MemStore::new());
    let comp = crate::tests::link_at_deploy_tests::verb_component(r#"(core module (func (export "f")))"#);
    {
        let exec = WasmtimeExecutor::new(mem.clone()).unwrap();
        exec.deploy("blob:big", &comp, opts("application/wasm")).unwrap();
    }
    let over = vec![0u8; crate::MAX_MODULE_BYTES + 1];
    let over_sha = sha256_hex(&over);
    mem.put_blob(&over_sha, &over).unwrap();
    let mut rec = mem.deployment("blob:big").unwrap().expect("record");
    rec.sha256 = over_sha;
    mem.put_deployment(&rec).unwrap();
    let exec = WasmtimeExecutor::new(mem).unwrap();
    assert!(exec.verb_code("blob:big").is_none(), "a component over MAX_MODULE_BYTES is damage, not code to serve");
}

#[test]
fn s1_to_s3_store_bounded_read_and_ceiling_cases() {
    crate::tests::test_support::run_cases!(
        s1_mem_store_bounded_read_edges,
        s1_fs_store_bounded_read_edges,
        s2_an_oversize_fs_blob_is_refused_without_reading_it,
        s3_a_symlink_or_fifo_at_the_blob_name_is_an_integrity_fault,
        s4_repair_code_blob_refuses_other_bytes_and_leaves_the_file,
        the_class_ceilings_are_the_write_caps,
        read_blob_maps_oversize_to_an_integrity_fault_that_hides_the_length,
    );
}

#[test]
fn c1_component_source_and_data_ceiling_cases() {
    crate::tests::test_support::run_cases!(
        c1_component_sites_read_with_the_component_ceiling,
        c1_source_sites_read_with_the_source_ceiling,
        c1_data_sites_read_with_the_data_ceiling,
        c1_an_oversize_data_value_is_damage_at_every_data_reader,
        c1_management_sites_read_with_the_component_ceiling,
    );
}

#[test]
fn c1_management_reown_and_compile_cache_ceiling_cases() {
    crate::tests::test_support::run_cases!(
        c1_source_management_sites_read_with_the_source_ceiling,
        c1_reown_reads_with_the_component_ceiling,
        c1_the_compile_cache_stored_read_uses_the_component_ceiling,
        c1_an_oversize_component_is_not_served_as_code,
    );
}
