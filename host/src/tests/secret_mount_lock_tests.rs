//! The secrets-mount `DELETE` is one critical section: existence, delete authority, preconditions,
//! the backend purge and the reference removal happen under one lock, so no concurrent rotate or
//! re-create can interleave. A mount `PUT` that is refused leaves no backend value.
//!
//! The interleavings are deterministic. [`GateBackend`] parks the deleting thread INSIDE its
//! backend purge (before or after the key is removed), the test runs the competing operation on a
//! second thread, waits a fixed window, then releases the first. An implementation that holds one
//! lock across the whole delete makes the second thread wait out the window; one that does not
//! lets it run to completion inside the window. The assertions are on the final state, so they
//! hold for either ordering of a correct implementation.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use zeroize::Zeroizing;

use crate::auth::Principal;
use crate::executors::Executor;
use crate::secrets::{SecretMeta, SecretsBackend};
use crate::store::{MemStore, Store as VerbStore};
use crate::wasm_exec::WasmtimeExecutor;

const PATH: &str = "ws/w1/secrets/stripe-key";

fn who(sub: &str) -> Principal {
    Principal { subject: Some(sub.into()), ..Default::default() }
}

#[derive(Clone, Copy, PartialEq)]
enum Park {
    /// Park before the key is removed from the backend.
    BeforePurge,
    /// Park after the key is removed from the backend.
    AfterPurge,
}

/// An in-memory backend whose FIRST `delete` can be parked until the test releases it.
struct GateBackend {
    values: Mutex<HashMap<String, (u64, u64)>>,
    park: Mutex<Option<Park>>,
    state: Mutex<(bool, bool)>, // (entered, released)
    cv: Condvar,
    fired: AtomicBool,
}

impl GateBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            values: Mutex::new(HashMap::new()),
            park: Mutex::new(None),
            state: Mutex::new((false, false)),
            cv: Condvar::new(),
            fired: AtomicBool::new(false),
        })
    }
    fn arm(&self, at: Park) {
        *self.park.lock().unwrap() = Some(at);
    }
    fn has(&self, key: &str) -> bool {
        self.values.lock().unwrap().contains_key(key)
    }
    fn wait_entered(&self) -> bool {
        let g = self.state.lock().unwrap();
        let (g, _) = self.cv.wait_timeout_while(g, Duration::from_secs(10), |s| !s.0).unwrap();
        g.0
    }
    fn release(&self) {
        self.state.lock().unwrap().1 = true;
        self.cv.notify_all();
    }
    fn park_here(&self, at: Park) {
        if *self.park.lock().unwrap() != Some(at) || self.fired.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut s = self.state.lock().unwrap();
        s.0 = true;
        self.cv.notify_all();
        let _ = self.cv.wait_timeout_while(s, Duration::from_secs(15), |s| !s.1).unwrap();
    }
}

impl SecretsBackend for GateBackend {
    fn put(&self, key: &str, _value: &[u8]) -> std::io::Result<SecretMeta> {
        let mut v = self.values.lock().unwrap();
        let created = v.get(key).map(|&(_, c)| c).unwrap_or(1_700_000_000);
        let version = v.get(key).map(|&(ver, _)| ver + 1).unwrap_or(1);
        v.insert(key.to_string(), (version, created));
        Ok(SecretMeta { version, created_at_unix: created, updated_at_unix: created + version - 1 })
    }
    fn meta(&self, key: &str) -> std::io::Result<Option<SecretMeta>> {
        Ok(self.values.lock().unwrap().get(key).map(|&(version, c)| SecretMeta {
            version,
            created_at_unix: c,
            updated_at_unix: c + version - 1,
        }))
    }
    fn delete(&self, key: &str) -> std::io::Result<()> {
        self.park_here(Park::BeforePurge);
        self.values.lock().unwrap().remove(key);
        self.park_here(Park::AfterPurge);
        Ok(())
    }
    fn resolve(&self, _key: &str) -> std::io::Result<Option<Zeroizing<Vec<u8>>>> {
        Ok(None)
    }
    fn ping(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn label(&self) -> &'static str {
        "gate (test)"
    }
}

fn fixture() -> (Arc<WasmtimeExecutor>, Arc<GateBackend>) {
    let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
    let mut exec = WasmtimeExecutor::new(store).expect("executor");
    exec.set_secrets_mount_pattern(Some("ws/{ws}/secrets/{name}".to_string()));
    let backend = GateBackend::new();
    exec.set_secrets_backend(backend.clone());
    (Arc::new(exec), backend)
}

fn put_value(exec: &WasmtimeExecutor, p: &Principal, v: &[u8]) -> Result<bool, crate::wasm_exec::InvokeError> {
    exec.secret_mount_put(PATH, p, Zeroizing::new(v.to_vec()), BTreeMap::new(), &crate::Preconditions::default())
}

/// Park the delete (run by `a`) inside its backend purge, run `b` on a second thread, wait out a
/// fixed window, release, and return `a`'s result.
fn interleave<A, B>(backend: &Arc<GateBackend>, a: A, b: B) -> Result<(), crate::wasm_exec::InvokeError>
where
    A: FnOnce() -> Result<(), crate::wasm_exec::InvokeError> + Send + 'static,
    B: FnOnce() + Send + 'static,
{
    let ta = std::thread::spawn(a);
    assert!(backend.wait_entered(), "the delete never reached the backend purge: the intercept did not fire");
    let tb = std::thread::spawn(b);
    std::thread::sleep(Duration::from_millis(400));
    backend.release();
    let r = ta.join().expect("delete thread");
    tb.join().expect("competing thread");
    r
}

/// A rotate that lands after the backend purge but before the reference removal must not leave a
/// backend value that nothing references, nor be silently lost.
#[test]
fn a_rotate_during_a_mount_delete_never_leaves_an_unreferenced_backend_value() {
    let (exec, backend) = fixture();
    put_value(&exec, &who("alice"), b"v1").expect("create");
    backend.arm(Park::AfterPurge);
    let (e1, e2) = (exec.clone(), exec.clone());
    let rotate = Arc::new(Mutex::new(None));
    let rotate_out = rotate.clone();
    let del = interleave(
        &backend,
        move || e1.secret_mount_delete(PATH, &who("alice"), &crate::Preconditions::default(), false),
        move || {
            *rotate_out.lock().unwrap() = Some(put_value(&e2, &who("alice"), b"v2"));
        },
    );
    del.expect("the owner's delete completes");
    let rotate_res = rotate.lock().unwrap().take().expect("rotate ran");
    let referenced = exec.object_get(PATH, &who("alice")).is_some();
    assert_eq!(
        backend.has(PATH),
        referenced,
        "backend value present={} but reference present={referenced}: the pair must agree after a delete races a rotate",
        backend.has(PATH)
    );
    if rotate_res.is_ok() {
        assert!(
            referenced && backend.has(PATH),
            "an acknowledged rotate must leave its value reachable, not be lost to the delete"
        );
    }
}

/// A delete-and-recreate that lands after the authority check must not let the first caller purge
/// the new slot's value: the authority is evaluated against the slot that is actually removed.
#[test]
fn a_recreate_during_a_mount_delete_keeps_the_new_slots_value() {
    let (exec, backend) = fixture();
    put_value(&exec, &who("alice"), b"v1").expect("create");
    backend.arm(Park::BeforePurge);
    let (e1, e2) = (exec.clone(), exec.clone());
    let recreate = Arc::new(Mutex::new(None));
    let recreate_out = recreate.clone();
    let del = interleave(
        &backend,
        move || e1.secret_mount_delete(PATH, &who("alice"), &crate::Preconditions::default(), false),
        move || {
            // The slot is removed and re-created by someone else while the first delete is in flight.
            let _ = e2.object_delete(PATH, &who("alice"), crate::wasm_exec::CascadeMode::None, None);
            *recreate_out.lock().unwrap() = Some(put_value(&e2, &who("bob"), b"bobs-value"));
        },
    );
    recreate.lock().unwrap().take().expect("re-create ran").expect("bob's create is acknowledged");
    assert!(backend.has(PATH), "the new slot's backend value must survive the earlier caller's delete");
    assert!(exec.object_get(PATH, &who("bob")).is_some(), "the new slot's reference must still exist");
    // The first delete either completed before the re-create (Ok) or was refused against the
    // re-created slot; it never purged a slot it had no authority over.
    if del.is_ok() {
        assert!(backend.has(PATH));
    }
}

/// A creation refused by the object size cap leaves no backend value.
#[test]
fn an_oversized_mount_creation_leaves_no_backend_value() {
    let (exec, backend) = fixture();
    let mut other = BTreeMap::new();
    other.insert("notes".to_string(), serde_json::Value::from("x".repeat(2 * 1024 * 1024)));
    let r = exec.secret_mount_put(
        PATH,
        &who("alice"),
        Zeroizing::new(b"v1".to_vec()),
        other,
        &crate::Preconditions::default(),
    );
    assert!(r.is_err(), "an oversized creation must be refused, got {r:?}");
    assert!(!backend.has(PATH), "a refused creation must not leave a backend value");
    assert!(exec.object_get(PATH, &who("alice")).is_none(), "and no reference");
}

/// A creation whose reference write fails leaves no backend value: the backend value and the
/// object's reference to it are committed together or not at all. The mount write runs in the
/// parent process under either executor backend (the secrets backend lives only there), so the
/// in-process executor covers the isolation path too.
#[test]
fn a_mount_creation_whose_reference_write_fails_leaves_no_backend_value() {
    let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let mut exec = WasmtimeExecutor::new(fs.clone()).expect("executor");
    exec.set_secrets_mount_pattern(Some("ws/{ws}/secrets/{name}".to_string()));
    let backend = GateBackend::new();
    exec.set_secrets_backend(backend.clone());
    fs.fail_put_attrs(PATH);
    let r = put_value(&exec, &who("alice"), b"v1");
    assert!(fs.injected() >= 1, "the injected fault must have fired (else this passes vacuously)");
    assert!(r.is_err(), "the creation reports the store error, got {r:?}");
    assert!(!backend.has(PATH), "a creation whose reference write failed must not leave a backend value");
    assert!(exec.object_get(PATH, &who("alice")).is_none(), "and no reference");
    // Healed, the same creation succeeds and both halves exist.
    fs.heal();
    assert!(put_value(&exec, &who("alice"), b"v1").expect("after healing"), "created");
    assert!(backend.has(PATH) && exec.object_get(PATH, &who("alice")).is_some());
}

/// A rotation whose reference write fails keeps the slot it already had: the earlier backend value
/// and the object's reference both survive. Only a creation purges.
#[test]
fn a_rotation_whose_reference_write_fails_keeps_the_existing_slot() {
    let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let mut exec = WasmtimeExecutor::new(fs.clone()).expect("executor");
    exec.set_secrets_mount_pattern(Some("ws/{ws}/secrets/{name}".to_string()));
    let backend = GateBackend::new();
    exec.set_secrets_backend(backend.clone());
    assert!(put_value(&exec, &who("alice"), b"v1").expect("create"), "created");
    assert!(backend.has(PATH) && exec.object_get(PATH, &who("alice")).is_some());
    fs.fail_put_attrs(PATH);
    let r = put_value(&exec, &who("alice"), b"v2");
    assert!(fs.injected() >= 1, "the injected fault must have fired (else this passes vacuously)");
    assert!(r.is_err(), "the rotation reports the store error, got {r:?}");
    assert!(backend.has(PATH), "a failed rotation must not purge the slot's backend value");
    fs.heal();
    assert!(exec.object_get(PATH, &who("alice")).is_some(), "and the reference survives");
}

/// A value write that sets a slot's `$policy` records the replay mark with it (ADR-0158 D1): the first
/// value write on a legacy policy-less slot, and a creation, so nothing published before the slot became
/// owner-only replays to its owner.
#[test]
fn a_mount_write_that_sets_the_policy_carries_the_replay_mark() {
    let (exec, _backend) = fixture();
    let bus = exec.event_bus();
    // A legacy slot: an owner and no `$policy`.
    let mut legacy = crate::store::Attrs::new();
    legacy.insert("$owner".to_string(), "alice".into());
    exec.store().put_attrs(PATH, &legacy).expect("seed");
    let before = bus.publish(PATH, "note", "{}").seq;
    assert!(before > 0);
    put_value(&exec, &who("alice"), b"v1").expect("the owner fills the legacy slot");
    let stored = exec.store().get_attrs(PATH).expect("attrs");
    assert!(stored.contains_key("$replay-floor"), "the restamp wrote no mark: {stored:?}");
    assert!(exec.replay_floor(PATH).expect("floor") >= before, "a resume must not replay what predates the restamp");
    // A creation is marked too.
    let fresh_path = "ws/w1/secrets/other";
    exec.secret_mount_put(
        fresh_path,
        &who("alice"),
        Zeroizing::new(b"v".to_vec()),
        BTreeMap::new(),
        &crate::Preconditions::default(),
    )
    .expect("create");
    assert!(exec.store().get_attrs(fresh_path).expect("attrs").contains_key("$replay-floor"));
    // A rotation of a slot with its own `$policy` changes no policy and adds no mark.
    let marked = exec.store().get_attrs(PATH).expect("attrs");
    bus.publish(PATH, "note", "{}");
    put_value(&exec, &who("alice"), b"v2").expect("rotate");
    assert_eq!(exec.store().get_attrs(PATH).expect("attrs").get("$replay-floor"), marked.get("$replay-floor"));
}

/// A rotation that changes a member the slot's own `prop:` read matcher names, or the host's `version`
/// when a matcher names that, records the replay mark (ADR-0158 D11); one that changes neither does not.
#[test]
fn a_mount_rotation_that_changes_a_prop_matcher_member_carries_the_replay_mark() {
    let (exec, _backend) = fixture();
    let bus = exec.event_bus();
    put_value(&exec, &who("alice"), b"v1").expect("create");
    let mut stored = exec.store().get_attrs(PATH).expect("attrs");
    stored.insert("team".to_string(), "bob".into());
    stored.insert(
        "$policy".to_string(),
        r#"{"read":["owner","prop:team","prop:version"],"write":["owner"],"delete":["owner"]}"#.into(),
    );
    exec.store().put_attrs(PATH, &stored).expect("a stored record can name matchers");
    let put = |team: Option<&str>| {
        let mut m = BTreeMap::new();
        if let Some(t) = team {
            m.insert("team".to_string(), serde_json::Value::from(t));
        }
        exec.secret_mount_put(PATH, &who("alice"), Zeroizing::new(b"v".to_vec()), m, &crate::Preconditions::default())
    };
    let mark = || exec.store().get_attrs(PATH).expect("attrs").get("$replay-floor").cloned();
    let before = mark();
    bus.publish(PATH, "note", "{}");
    // The rotation bumps `version`, which a matcher names.
    put(Some("bob")).expect("rotate");
    let after_version = mark();
    assert_ne!(after_version, before, "a changed `version` moves the mark");
    // Drop the version matcher: now only `team` counts.
    stored = exec.store().get_attrs(PATH).expect("attrs");
    stored
        .insert("$policy".to_string(), r#"{"read":["owner","prop:team"],"write":["owner"],"delete":["owner"]}"#.into());
    exec.store().put_attrs(PATH, &stored).expect("narrow the matchers");
    bus.publish(PATH, "note", "{}");
    put(Some("bob")).expect("restate team");
    assert_eq!(mark(), after_version, "restating `team` records no mark");
    bus.publish(PATH, "note", "{}");
    put(Some("carol")).expect("change team");
    assert_ne!(mark(), after_version, "changing `team` moves the mark");
}

/// A mount write whose mark cannot be taken refuses and leaves no backend value on a creation.
#[test]
fn a_mount_creation_whose_mark_cannot_be_read_leaves_no_backend_value() {
    struct Broken;
    impl crate::events::EventTransport for Broken {
        fn deleted_since(&self, _topics: &[String], _mark: u64) -> Option<Vec<String>> {
            Some(Vec::new())
        }
        fn deleted_after(&self, _topic: &str, _seq: u64) -> bool {
            false
        }
        fn publish(&self, _t: &str, _n: &str, _d: &str, _p: Option<&crate::policy::PreDeleteRead>) -> u64 {
            0
        }
        fn replay(&self, _t: &str, _a: u64, _e: usize, _b: usize) -> (Vec<crate::events::Event>, bool) {
            (Vec::new(), false)
        }
        fn replay_mark(&self) -> Option<(String, u64)> {
            None
        }
    }
    let (exec, backend) = fixture();
    exec.event_bus().set_transport(Arc::new(Broken));
    let r = put_value(&exec, &who("alice"), b"v1");
    assert!(matches!(r, Err(crate::wasm_exec::InvokeError::Unavailable(_))), "got {r:?}");
    assert!(!backend.has(PATH), "a refused creation must not leave a backend value");
    assert!(exec.object_get(PATH, &who("alice")).is_none());
}
