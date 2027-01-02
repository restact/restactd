//! A call at the default level that changes its object and the `shared` values beside it stores both rows or
//! neither, and a reader sees the pair as it was before the save or after it. The verbs are native ones that run a
//! script of one command per line.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::coordinator::Coordinator;
use crate::policy::{PropAcl, PropScope, PropertyDef, Subject};
use crate::store::{Attrs, AttrsExt, FsStore, MemStore, Store};
use crate::tests::blob_gc_tests::sc;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{token, uniq, SECRET};
use crate::wasm_exec::{NativeCtx, NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::InvocationError;

const OPEN: &str = r#"{"read":["public"],"write":["public"],"delete":["public"]}"#;
const WAIT: Duration = Duration::from_secs(20);
/// Two of these in one row are over its size limit, one is not.
const HALF: usize = 600_000;

/// What the `mid` command does, once: a change made while the call is open.
type Mid = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

fn line<T>(r: Result<T, InvocationError>) -> String {
    r.map_or_else(|e| format!("ERR:{}", e.code), |_| "ok".to_string())
}

fn value(r: Result<Option<String>, InvocationError>) -> String {
    r.map_or_else(|e| format!("ERR:{}", e.code), |v| v.unwrap_or_else(|| "<none>".into()))
}

fn interpret(ctx: &mut NativeCtx, mid: &Mid) -> Result<Vec<u8>, InvocationError> {
    let input = String::from_utf8(ctx.input().to_vec()).expect("the script is text");
    let mut out = Vec::new();
    for l in input.lines() {
        let w: Vec<&str> = l.split(' ').collect();
        out.push(match w[..] {
            ["set", name, v] => line(ctx.set(name, v)),
            ["half", name] => line(ctx.set(name, &"x".repeat(HALF))),
            ["incr", name] => {
                let n: u64 = ctx.get(name)?.and_then(|v| v.parse().ok()).unwrap_or(0);
                line(ctx.set(name, &(n + 1).to_string()))
            }
            ["rm", name] => line(ctx.remove(name)),
            ["getat", path, name] => value(ctx.get_at(path, name)),
            ["del"] => line(ctx.delete()),
            ["mid"] => {
                (mid.lock().unwrap().take().expect("a change is armed"))();
                "ok".into()
            }
            _ => panic!("unknown command {l}"),
        });
    }
    Ok(out.join("\n").into_bytes())
}

fn principal(sub: &str) -> Principal {
    Principal {
        subject: Some(sub.to_string()),
        scopes: vec![],
        roles: vec![],
        groups: vec![],
        claims: Default::default(),
        sub_scope: None,
        seeding: Default::default(),
    }
}

/// One host over a store that can hold or fail a write. `{id}:run` runs a script, `sh` is its shared value, and
/// the hooks count their runs. Every name is the fixture's own, since PostgreSQL tests may share a database.
struct Fx {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    fault: Arc<FaultStore>,
    mid: Mid,
    hooks: Arc<AtomicUsize>,
    root: String,
    owner: String,
}

impl Fx {
    fn new(b: &Be) -> Fx {
        Fx::on(b.store.clone(), b.coordinator.clone())
    }

    /// `coordinator`: the locks of a server on this store; `None` is one process's own.
    fn on(store: Arc<dyn Store>, coordinator: Option<Arc<dyn Coordinator>>) -> Fx {
        let fault = FaultStore::new(store);
        let exec = match coordinator {
            Some(c) => {
                let quotas = Arc::new(crate::quota::Quotas::from_env());
                WasmtimeExecutor::with_backends(fault.clone(), c, quotas, crate::wasm_exec::StoreRole::Worker)
            }
            None => WasmtimeExecutor::new(fault.clone()),
        };
        let mut exec = exec.expect("executor");
        exec.set_atomic_invocation(false);
        let root: String = uniq("ds").chars().filter(char::is_ascii_alphanumeric).collect();
        let owner = format!("own{root}");
        let spec = || {
            let mut s = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for(&owner));
            s.granted_data = true;
            s.limits.wall_clock_ms = 60_000;
            s.data_properties = vec![PropertyDef {
                name: "sh".into(),
                scope: PropScope::Shared,
                final_: false,
                ty: None,
                default: None,
                max_bytes: None,
                inherit: false,
                acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
            }];
            s
        };
        let (mid, hooks) = (Mid::default(), Arc::new(AtomicUsize::new(0)));
        let armed = mid.clone();
        let run = move |ctx: &mut NativeCtx| interpret(ctx, &armed);
        exec.register_native_verb(&format!("{root}/{{id}}:run"), spec(), Arc::new(run));
        for hook in ["onCreate", "onChange", "onDelete"] {
            let runs = hooks.clone();
            let count = move |_: &mut NativeCtx| {
                runs.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            };
            exec.register_native_verb(&format!("{root}/{{id}}:{hook}"), spec(), Arc::new(count));
        }
        let exec = Arc::new(exec);
        let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = fault.clone();
        Fx { st: Arc::new(st), exec, fault, mid, hooks, root, owner }
    }

    fn p(&self, name: &str) -> String {
        format!("{}/{name}", self.root)
    }

    /// The row that holds the `shared` values of every `{id}` verb.
    fn shared(&self) -> String {
        format!("@shared/{}/{{id}}", self.root)
    }

    fn row(&self, path: &str) -> Attrs {
        self.fault.get_attrs(path).expect("the store reads")
    }

    fn prop(&self, path: &str, name: &str) -> Option<String> {
        self.row(path).str_of(name).map(String::from)
    }

    /// Stores an object of the fixture's owner, past the host.
    fn seed(&self, path: &str, members: Value, policy: &str) {
        let mut m: Attrs = members.as_object().expect("members").clone().into_iter().collect();
        m.insert("$owner".into(), self.owner.as_str().into());
        m.insert("$policy".into(), policy.into());
        self.fault.put_attrs(path, &m).expect("seed");
    }

    fn arm_mid(&self, f: impl FnOnce() + Send + 'static) {
        *self.mid.lock().unwrap() = Some(Box::new(f));
    }

    /// `half` of the size limit in `path`, stored by somebody else while the call is open.
    fn arm_mid_half(&self, path: &str) {
        let (store, path) = (self.fault.clone(), path.to_string());
        self.arm_mid(move || {
            let mut row = store.get_attrs(&path).expect("read");
            row.insert("pad".into(), "x".repeat(HALF).into());
            store.put_attrs(&path, &row).expect("pad");
        });
    }

    #[cfg(feature = "postgres")]
    fn invoke(&self, who: &str, path: &str, ops: &str) -> String {
        invoke(&self.exec, who, path, ops)
    }

    /// The status and `restact_code` of the owner's call over HTTP; the code of a success is empty.
    async fn post(&self, path: &str, ops: &str) -> (StatusCode, String) {
        let req = Request::builder()
            .method("POST")
            .uri(format!("/act/{path}:run"))
            .header(header::AUTHORIZATION, format!("Bearer {}", token(&self.owner)))
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from(ops.to_string()))
            .expect("request");
        let resp = crate::grants::test_router(&self.st).oneshot(req).await.expect("response");
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        let problem: Value = serde_json::from_slice(&body).unwrap_or_default();
        let code = problem["restact_code"].as_str().unwrap_or_default().to_string();
        (status, if status.is_success() { String::new() } else { code })
    }

    fn events(&self, path: &str) -> Vec<String> {
        let (replay, _) = self.exec.event_bus().subscribe(path, 0);
        let name = |data: &str| serde_json::from_str::<Value>(data).ok()?["event"].as_str().map(String::from);
        replay.iter().filter_map(|e| name(&e.data)).collect()
    }

    fn hooks(&self) -> usize {
        self.hooks.load(Ordering::SeqCst)
    }

    /// How many objects, and bytes, `who` is charged for.
    fn tally(&self, who: &str) -> (u64, u64) {
        (self.fault.owner_object_count(who).unwrap(), self.fault.owner_stored_bytes(who).unwrap())
    }
}

fn invoke(exec: &WasmtimeExecutor, who: &str, path: &str, ops: &str) -> String {
    let out = exec.invoke(&format!("{path}:run"), Some(VerbKind::Action), &principal(who), ops.as_bytes().to_vec());
    String::from_utf8(out.unwrap_or_else(|e| panic!("{path}:run failed: {e:?}\n{ops}"))).expect("text")
}

/// A call of `who` on a thread of its own, for a save a test holds.
fn start(fx: &Fx, who: &str, path: &str, ops: &str) -> std::thread::JoinHandle<String> {
    let (exec, who, path, ops) = (fx.exec.clone(), who.to_string(), path.to_string(), ops.to_string());
    std::thread::spawn(move || invoke(&exec, &who, &path, &ops))
}

struct Be {
    name: &'static str,
    store: Arc<dyn Store>,
    coordinator: Option<Arc<dyn Coordinator>>,
    _dir: Option<tempfile::TempDir>,
    #[cfg(feature = "postgres")]
    _pg: Option<std::sync::RwLockReadGuard<'static, ()>>,
}

/// The PostgreSQL URL the tests were given; `None` skips the leg.
#[cfg(feature = "postgres")]
fn pg_url(what: &str) -> Option<String> {
    let url = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty());
    if url.is_none() {
        assert!(
            std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
            "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
        );
        eprintln!("SKIP postgres leg of {what}: RESTACT_DATABASE_URL unset");
    }
    url
}

/// A PostgreSQL store behind a tap that keeps the statements it sends.
#[cfg(feature = "postgres")]
fn tapped(url: &str) -> (crate::pg::test_support::StatementTap, Arc<dyn Store>) {
    let tap = crate::pg::test_support::StatementTap::new(url);
    let backend = crate::pg::test_support::backend(&tap.url).expect("connect the PostgreSQL test backend");
    (tap, Arc::new(crate::pg::PgStore::from_backend_with_caps(backend, None, None)))
}

/// Each store with these caps per owner.
fn capped(objects: Option<u64>, bytes: Option<u64>) -> Vec<Be> {
    let dir = tempfile::tempdir().expect("tempdir");
    let fs = FsStore::open_with_caps(dir.path(), objects, bytes).expect("open FsStore");
    #[cfg_attr(not(feature = "postgres"), allow(unused_mut))]
    let mut v = vec![
        Be {
            name: "mem",
            store: Arc::new(MemStore::with_caps(objects, bytes)),
            coordinator: None,
            _dir: None,
            #[cfg(feature = "postgres")]
            _pg: None,
        },
        Be {
            name: "fs",
            store: Arc::new(fs),
            coordinator: None,
            _dir: Some(dir),
            #[cfg(feature = "postgres")]
            _pg: None,
        },
    ];
    #[cfg(feature = "postgres")]
    {
        // The lock comes before the connection units, as in `grants_tests::backends`.
        let guard = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
        if let Some(url) = pg_url("default_save_tests") {
            use crate::pg::test_support as ts;
            let pg = ts::connect(&url).expect("connect the PostgreSQL test backend");
            let store = Arc::new(crate::pg::PgStore::from_backend_with_caps(ts::node_of(&pg), objects, bytes));
            v.push(Be { name: "postgres", store, coordinator: Some(pg.coordinator), _dir: None, _pg: Some(guard) });
        }
    }
    v
}

fn stores() -> Vec<Be> {
    capped(None, None)
}

// ---- what a reader sees ------------------------------------------------------------------------

/// A read beside a save gets both rows as they were before it, or both as after it. PostgreSQL only: the other stores
/// hold the read until the save ends.
#[cfg(feature = "postgres")]
async fn ds_a_reader_sees_the_pair_before_the_save_or_after_it() {
    let Some(b) = stores().into_iter().find(|b| b.name == "postgres") else { return };
    let fx = Fx::new(&b);
    let reader = format!("rd{}", fx.root);
    let (o, home, seen) = (fx.p("o"), fx.p("home"), fx.p("seen"));
    let rule = r#"{"read":["owner","prop:editor"],"write":["owner"]}"#;
    fx.seed(&home, json!({}), OPEN);
    fx.seed(&o, json!({"k":"1"}), rule);
    fx.seed(&seen, json!({"editor": reader}), rule);
    assert_eq!(fx.invoke(&fx.owner, &home, "set sh old"), "ok", "setup");
    let (get, get_seen) = (format!("getat {o} sh"), format!("getat {seen} sh"));
    assert_eq!(fx.invoke(&reader, &home, &get_seen), "old", "control: an admitted reader gets the shared value");
    let before = fx.invoke(&reader, &home, &get);
    // A refused read looks like an absent value, so the controls show that one is there.
    assert_eq!(before, "<none>", "control: the reader is refused before the save");
    assert_eq!(fx.invoke(&fx.owner, &home, &get), "old", "control: the value it is refused is there");

    let park = fx.fault.park_next_put_attrs(&fx.shared());
    let save = start(&fx, &fx.owner, &o, &format!("set editor {reader}\nrm sh"));
    assert!(park.wait_reached(WAIT), "the save hands over the shared row");
    let during = fx.invoke(&reader, &home, &get);
    let held = fx.prop(&fx.shared(), "sh");
    park.release();
    assert_eq!(save.join().expect("the save ends"), "ok\nok");

    assert_eq!(held.as_deref(), Some("old"), "control: the save was still held when the reader had its answer");
    assert_eq!(fx.invoke(&reader, &home, &format!("getat {o} k")), "1", "after the save the reader is admitted");
    assert_eq!(fx.invoke(&reader, &home, &get), "<none>", "and the shared value is gone");
    assert_eq!(during, before, "while the save is held, the reader gets what it got before it");
}

// ---- a store that fails ------------------------------------------------------------------------

/// The shared row cannot be stored: the call changed nothing, so a counter sent again ends one higher.
async fn ds_a_failed_shared_write_leaves_the_object_as_it_was() {
    let mut bad = Vec::new();
    for b in stores() {
        let n = b.name;
        let fx = Fx::new(&b);
        let o = fx.p("o");
        fx.seed(&o, json!({"n":"1"}), OPEN);
        let before = fx.row(&o);
        fx.fault.fail_put_attrs(&fx.shared());
        let (status, code) = fx.post(&o, "incr n\nset sh v").await;
        assert_eq!(fx.fault.injected(), 1, "[{n}] the shared write was failed once");
        assert_eq!((status.as_u16(), code.as_str()), (503, "unavailable"), "[{n}]");
        let (row, events, hooks) = (fx.row(&o), fx.events(&o), fx.hooks());
        if row != before {
            bad.push(format!("[{n}] the object row changed: n={:?}", row.str_of("n")));
        }
        if !events.is_empty() || hooks != 0 {
            bad.push(format!("[{n}] a change was announced: events {events:?}, {hooks} hooks"));
        }
        fx.fault.heal();
        let (status, code) = fx.post(&o, "incr n\nset sh v").await;
        assert_eq!(status, StatusCode::OK, "[{n}] the second send: {code}");
        if fx.prop(&o, "n").as_deref() != Some("2") {
            bad.push(format!("[{n}] one counted call ended at n={:?}, not 2", fx.prop(&o, "n")));
        }
        assert_eq!(fx.prop(&fx.shared(), "sh").as_deref(), Some("v"), "[{n}] control: the shared value landed");
        assert_eq!(fx.events(&o).last().map(String::as_str), Some("onChange"), "[{n}] control: a save is announced");
        assert_eq!(fx.hooks(), hooks + 1, "[{n}] control: a save runs its hook");
    }
    assert!(bad.is_empty(), "a call that answered 503 left its object write:\n{}", bad.join("\n"));
}

/// As above for a call that creates its object: nothing is created, charged or announced.
async fn ds_a_failed_shared_write_creates_no_object() {
    let mut bad = Vec::new();
    for b in stores() {
        let n = b.name;
        let fx = Fx::new(&b);
        let o = fx.p("o");
        fx.fault.fail_put_attrs(&fx.shared());
        let (status, code) = fx.post(&o, "set k v\nset sh v").await;
        assert_eq!(fx.fault.injected(), 1, "[{n}] the shared write was failed once");
        assert_eq!((status.as_u16(), code.as_str()), (503, "unavailable"), "[{n}]");
        let (stored, count) = (!fx.row(&o).is_empty(), fx.tally(&fx.owner).0);
        let (events, hooks) = (fx.events(&o), fx.hooks());
        if stored || count != 0 || !events.is_empty() || hooks != 0 {
            bad.push(format!("[{n}] stored={stored}, {count} charged, events {events:?}, {hooks} hooks"));
        }
    }
    assert!(bad.is_empty(), "a call that answered 503 created its object:\n{}", bad.join("\n"));
}

/// The object row cannot be stored: the shared value stays as it was.
async fn ds_a_failed_object_write_leaves_the_shared_value() {
    for b in stores() {
        let n = b.name;
        let fx = Fx::new(&b);
        let o = fx.p("o");
        fx.seed(&o, json!({"k":"1"}), OPEN);
        assert_eq!(fx.post(&o, "set sh old").await.0, StatusCode::OK, "[{n}] setup");
        let (row, shared, hooks) = (fx.row(&o), fx.row(&fx.shared()), fx.hooks());
        fx.fault.fail_put_attrs(&o);
        let (status, code) = fx.post(&o, "set k 2\nset sh new").await;
        assert_eq!(fx.fault.injected(), 1, "[{n}] the object write was failed once");
        assert_eq!((status.as_u16(), code.as_str()), (503, "unavailable"), "[{n}]");
        assert_eq!(fx.row(&o), row, "[{n}] the object");
        assert_eq!(fx.row(&fx.shared()), shared, "[{n}] the shared values");
        assert_eq!((fx.events(&o), fx.hooks()), (vec![], hooks), "[{n}] nothing is announced");
    }
}

// ---- a row that is refused ---------------------------------------------------------------------

/// The object outgrew its size limit while the call ran: the call fails and stores no shared value.
async fn ds_an_object_over_the_size_limit_stores_neither_row() {
    for b in stores() {
        let n = b.name;
        let fx = Fx::new(&b);
        let o = fx.p("o");
        fx.seed(&o, json!({"k":"1"}), OPEN);
        fx.arm_mid_half(&o);
        let (status, code) = fx.post(&o, "half k\nset sh new\nmid").await;
        assert_eq!((status.as_u16(), code.as_str()), (413, "object-too-large"), "[{n}]");
        assert!(fx.prop(&o, "pad").is_some(), "[{n}] control: the object grew while the call ran");
        assert_eq!(fx.prop(&o, "k").as_deref(), Some("1"), "[{n}] the object keeps its value");
        assert_eq!(fx.prop(&fx.shared(), "sh"), None, "[{n}] the shared value is not stored");
        assert_eq!((fx.events(&o), fx.hooks()), (vec![], 0), "[{n}] the object did not change");
    }
}

/// The shared values outgrew the limit: the call fails, and the object is neither stored nor announced.
async fn ds_shared_values_over_the_size_limit_store_neither_row() {
    for b in stores() {
        let n = b.name;
        let fx = Fx::new(&b);
        let o = fx.p("o");
        fx.seed(&o, json!({"k":"1"}), OPEN);
        fx.arm_mid_half(&fx.shared());
        let (status, code) = fx.post(&o, "set k 2\nhalf sh\nmid").await;
        assert_eq!((status.as_u16(), code.as_str()), (413, "object-too-large"), "[{n}]");
        assert!(fx.prop(&fx.shared(), "pad").is_some(), "[{n}] control: the shared values grew while the call ran");
        assert_eq!(fx.prop(&fx.shared(), "sh"), None, "[{n}] the shared value is not stored");
        assert_eq!(fx.prop(&o, "k").as_deref(), Some("1"), "[{n}] the object keeps its value");
        assert_eq!((fx.events(&o), fx.hooks()), (vec![], 0), "[{n}] nothing is announced");
    }
}

// ---- creations, deletions and what an owner is charged ------------------------------------------

/// The owner reaches the object cap while the call runs: its creation is refused and the shared value stays.
async fn ds_a_creation_over_the_quota_stores_nothing() {
    for b in capped(Some(1), None) {
        let n = b.name;
        let fx = Fx::new(&b);
        let (o, other) = (fx.p("o"), fx.p("other"));
        let (store, path, row) =
            (fx.fault.clone(), other.clone(), Attrs::from([("$owner".to_string(), fx.owner.as_str().into())]));
        fx.arm_mid(move || store.put_attrs(&path, &row).expect("the other object"));
        let (status, code) = fx.post(&o, "set k v\nset sh v\nmid").await;
        assert_eq!((status.as_u16(), code.as_str()), (429, "quota"), "[{n}]");
        assert!(!fx.row(&other).is_empty(), "[{n}] control: the other object took the last place");
        assert!(fx.row(&o).is_empty(), "[{n}] the object is not created");
        assert!(fx.row(&fx.shared()).is_empty(), "[{n}] the shared value is not stored");
        assert_eq!(fx.tally(&fx.owner).0, 1, "[{n}] the owner's count");
        assert_eq!((fx.events(&o), fx.hooks()), (vec![], 0), "[{n}] nothing is announced");
    }
}

/// A call that creates its object and writes a shared value: one object more, in the count and in the listing.
async fn ds_a_creation_beside_a_shared_write_counts_one_object() {
    for b in stores() {
        let n = b.name;
        let fx = Fx::new(&b);
        let o = fx.p("o");
        let (status, code) = fx.post(&o, "set k v\nset sh v").await;
        assert_eq!(status, StatusCode::OK, "[{n}] {code}");
        assert_eq!((fx.prop(&o, "k"), fx.prop(&fx.shared(), "sh")), (Some("v".into()), Some("v".into())), "[{n}]");
        assert_eq!(fx.prop(&o, "$owner").as_deref(), Some(fx.owner.as_str()), "[{n}] the caller owns it");
        assert_eq!(fx.tally(&fx.owner), (1, 0), "[{n}] the owner's count");
        let listed: Vec<String> =
            fx.fault.list_objects().unwrap().into_iter().filter(|p| p.contains(&fx.root)).collect();
        assert_eq!(listed.iter().filter(|p| **p == o).count(), 1, "[{n}] listed once: {listed:?}");
        assert!(listed.iter().all(|p| *p == o || p.starts_with('@')), "[{n}] and no other object: {listed:?}");
        assert_eq!((fx.events(&o), fx.hooks()), (vec!["onCreate".to_string()], 1), "[{n}] announced once");
    }
}

/// A call that deletes its object and writes a shared value does both.
async fn ds_a_delete_beside_a_shared_write_does_both() {
    for b in stores() {
        let n = b.name;
        let fx = Fx::new(&b);
        let o = fx.p("o");
        fx.seed(&o, json!({"k":"1"}), OPEN);
        assert_eq!(fx.tally(&fx.owner).0, 1, "[{n}] control: the object is charged");
        let (status, code) = fx.post(&o, "set sh v\ndel").await;
        assert_eq!(status, StatusCode::OK, "[{n}] {code}");
        assert!(fx.row(&o).is_empty(), "[{n}] the object is gone");
        assert_eq!(fx.prop(&fx.shared(), "sh").as_deref(), Some("v"), "[{n}] the shared value is stored");
        assert_eq!(fx.tally(&fx.owner), (0, 0), "[{n}] the owner is charged nothing");
        assert_eq!((fx.events(&o), fx.hooks()), (vec!["onDelete".to_string()], 1), "[{n}] announced once");
    }
}

/// The object changes hands while a save of it is held: each owner is charged for the row that is stored.
async fn ds_an_owner_change_during_a_save_keeps_the_tallies_right() {
    for b in stores() {
        let n = b.name;
        let fx = Fx::new(&b);
        let (o, next) = (fx.p("o"), format!("nx{}", fx.root));
        let blob = sc::blob(&fx.root, "bytes");
        let size = blob.bytes.len() as u64;
        b.store.put_data_blob(&blob.sha, &blob.bytes, &sc::pin(&fx.root, "t")).expect("the bytes");
        let mut row = sc::owned_row(&blob, &fx.owner);
        row.insert("$policy".into(), OPEN.into());
        b.store.put_attrs(&o, &row).expect("seed");
        assert_eq!(fx.tally(&fx.owner), (1, size), "[{n}] control: the owner's charge");

        let park = fx.fault.park_next_put_attrs(&o);
        let save = start(&fx, &fx.owner, &o, "set k 2\nset sh v");
        assert!(park.wait_reached(WAIT), "[{n}] the save hands over the object row");
        let mut moved = b.store.get_attrs(&o).expect("read");
        moved.insert("$owner".into(), next.as_str().into());
        b.store.put_attrs_owner_move(&o, &moved).expect("the owner change");
        assert_eq!((fx.tally(&fx.owner), fx.tally(&next)), ((0, 0), (1, size)), "[{n}] control: it changed hands");
        park.release();
        assert_eq!(save.join().expect("the save ends"), "ok\nok", "[{n}]");

        assert_eq!((fx.prop(&o, "k"), fx.prop(&fx.shared(), "sh")), (Some("2".into()), Some("v".into())), "[{n}]");
        let charge = |who: &str| if fx.prop(&o, "$owner").as_deref() == Some(who) { (1, size) } else { (0, 0) };
        assert_eq!(fx.tally(&fx.owner), charge(&fx.owner), "[{n}] the owner the save wrote");
        assert_eq!(fx.tally(&next), charge(&next), "[{n}] the owner in between");
    }
}

// ---- a list of rows, at the store ---------------------------------------------------------------

fn owned(owner: &str, v: &str) -> Attrs {
    Attrs::from([("$owner".to_string(), owner.into()), ("k".to_string(), v.into())])
}

/// A list that holds a row of an unchanged owner and charge beside a row that is refused, new or of another owner is
/// stored whole or not at all.
async fn ds_a_list_of_rows_is_stored_whole_or_not_at_all() {
    for b in capped(Some(1), Some(10)) {
        let (n, s, t) = (b.name, &b.store, uniq("dslist"));
        let (one, next, a, other, shared) =
            (format!("{t}-o"), format!("{t}-n"), format!("{t}/a"), format!("{t}/b"), format!("@shared/{t}/{{id}}"));
        let plain = |v: &str| Attrs::from([("k".to_string(), v.into())]);
        let k = |p: &str| s.get_attrs(p).unwrap().str_of("k").map(String::from);
        let tally = |who: &str| (s.owner_object_count(who).unwrap(), s.owner_stored_bytes(who).unwrap());
        s.put_attrs(&a, &owned(&one, "1")).unwrap();
        s.put_attrs(&shared, &plain("1")).unwrap();

        // Both as they were but for their values.
        s.put_attrs_batch(&[(a.clone(), owned(&one, "2")), (shared.clone(), plain("2"))]).unwrap();
        assert_eq!((k(&a), k(&shared)), (Some("2".into()), Some("2".into())), "[{n}] two rows that match");

        // The other row creates an object over the owner's cap, before and after the one that matches.
        for flip in [false, true] {
            let mut list = vec![(a.clone(), owned(&one, "3")), (other.clone(), owned(&one, "3"))];
            if flip {
                list.reverse();
            }
            s.put_attrs_batch(&list).expect_err("the owner's object cap is 1");
            assert_eq!((k(&a), k(&other)), (Some("2".into()), None), "[{n} flip={flip}] over the object cap");
            assert_eq!(tally(&one), (1, 0), "[{n} flip={flip}] over the object cap");
        }

        // The other row gains more bytes than the owner may hold.
        let blob = sc::blob(&t, "more than ten bytes");
        s.put_data_blob(&blob.sha, &blob.bytes, &sc::pin(&t, "t")).unwrap();
        let heavy = sc::owned_row(&blob, &one);
        s.put_attrs_batch(&[(shared.clone(), plain("3")), (a.clone(), heavy)]).expect_err("the owner's byte cap is 10");
        assert_eq!((k(&a), k(&shared)), (Some("2".into()), Some("2".into())), "[{n}] over the byte cap");
        assert_eq!(tally(&one), (1, 0), "[{n}] over the byte cap");

        // The other row is new, and then of another owner: the list lands whole and each owner's charge follows.
        s.delete_attrs(&shared).unwrap();
        s.put_attrs_batch(&[(a.clone(), owned(&one, "4")), (shared.clone(), plain("4"))]).unwrap();
        assert_eq!((k(&a), k(&shared)), (Some("4".into()), Some("4".into())), "[{n}] one row is new");
        s.put_attrs_owner_move(&a, &owned(&next, "4")).unwrap();
        s.put_attrs_batch(&[(shared.clone(), plain("5")), (a.clone(), owned(&one, "5"))]).unwrap();
        assert_eq!((k(&a), k(&shared)), (Some("5".into()), Some("5".into())), "[{n}] one row changed hands");
        assert_eq!((tally(&one), tally(&next)), ((1, 0), (0, 0)), "[{n}] one row changed hands");
    }
}

// ---- round trips to PostgreSQL -------------------------------------------------------------------

/// Two rows that exist, with their owner and charge unchanged: a transaction around one statement.
#[cfg(feature = "postgres")]
async fn ds_a_repeat_list_takes_three_round_trips() {
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    let Some(url) = pg_url("ds_a_repeat_list_takes_three_round_trips") else { return };
    let ((tap, s), t) = (tapped(&url), uniq("dstrips"));
    let (a, shared) = (format!("{t}/a"), format!("@shared/{t}/{{id}}"));
    let list = |v: &str| [(a.clone(), owned(&t, v)), (shared.clone(), Attrs::from([("k".to_string(), v.into())]))];
    s.put_attrs_batch(&list("1")).unwrap();
    assert!(!tap.take("").is_empty(), "control: the tap sees the store's statements");
    s.put_attrs_batch(&list("2")).unwrap();
    let ran = tap.take("");
    assert_eq!(s.get_attrs(&a).unwrap().str_of("k"), Some("2"));
    assert_eq!(s.get_attrs(&shared).unwrap().str_of("k"), Some("2"));
    assert_eq!(ran.len(), 3, "round trips of a list of two stored rows: {}", brief(&ran));
}

/// Two to four stored rows are one update. A fifth row, or a blob that changes under an equal charge, takes the
/// upsert, which locks the blobs' rows too.
#[cfg(feature = "postgres")]
async fn ds_a_short_list_with_its_blobs_unchanged_is_one_update() {
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    let Some(url) = pg_url("ds_a_short_list_with_its_blobs_unchanged_is_one_update") else { return };
    let ((tap, s), t) = (tapped(&url), uniq("dsshort"));
    let upserts = || tap.take("INSERT INTO object_attrs").len();
    let list = |len: usize, v: &str| (0..len).map(|i| (format!("{t}/r{i}"), owned(&t, v))).collect::<Vec<_>>();
    s.put_attrs_batch(&list(5, "1")).unwrap();
    assert_eq!(upserts(), 1, "control: new rows are upserted");
    for (len, want) in [(2, 0), (3, 0), (4, 0), (5, 1)] {
        let v = format!("of {len}");
        s.put_attrs_batch(&list(len, &v)).unwrap();
        assert_eq!(upserts(), want, "upserts of {len} stored rows");
        for (path, _) in list(len, "") {
            assert_eq!(s.get_attrs(&path).unwrap().str_of("k"), Some(v.as_str()), "{path} in a list of {len}");
        }
    }

    let (one, two) = (sc::blob(&t, "h1"), sc::blob(&t, "h2"));
    assert_eq!(one.bytes.len(), two.bytes.len(), "control: both blobs charge the same");
    for b in [&one, &two] {
        s.put_data_blob(&b.sha, &b.bytes, &sc::pin(&t, "t")).unwrap();
    }
    let (held, beside) = (format!("{t}/blob"), format!("{t}/r0"));
    let pair = |b: &sc::Blob, v: &str| [(held.clone(), sc::owned_row(b, &t)), (beside.clone(), owned(&t, v))];
    s.put_attrs_batch(&pair(&one, "a")).unwrap();
    upserts();
    s.put_attrs_batch(&pair(&one, "b")).unwrap();
    assert_eq!(upserts(), 0, "upserts while the blob stays");
    s.put_attrs_batch(&pair(&two, "c")).unwrap();
    assert_eq!(upserts(), 1, "upserts when the blob changes");
    assert_eq!(s.get_attrs(&held).unwrap().str_of("$blob"), Some(two.sha.as_str()));
}

/// A row of the list changes hands while the list waits for it: the list is stored whole and each owner is charged
/// for what is stored.
// Held across awaits: the guard only keeps the tests that reset the database out.
#[allow(clippy::await_holding_lock)]
#[cfg(feature = "postgres")]
async fn ds_a_list_that_waited_for_an_owner_change_keeps_the_tallies_right() {
    use sqlx::Connection;
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    let Some(url) = pg_url("ds_a_list_that_waited_for_an_owner_change_keeps_the_tallies_right") else { return };
    let _units = crate::pg::test_support::scope_for(1, 1);
    let ((tap, s), t) = (tapped(&url), uniq("dswait"));
    let (one, next) = (format!("{t}-o"), format!("{t}-n"));
    let (a, shared) = (format!("{t}/a"), format!("@shared/{t}/{{id}}"));
    let list =
        |v: &str| vec![(a.clone(), owned(&one, v)), (shared.clone(), Attrs::from([("k".to_string(), v.into())]))];
    let tally = |who: &str| (s.owner_object_count(who).unwrap(), s.owner_stored_bytes(who).unwrap());
    s.put_attrs_batch(&list("1")).unwrap();
    assert_eq!(tally(&one), (1, 0), "control: the owner's charge");

    let mut conn = crate::pg::test_support::raw_connect(&url).await.expect("connect");
    let mut tx = conn.begin().await.expect("begin");
    for (sql, args) in [
        (
            "UPDATE object_attrs SET attrs = attrs || jsonb_build_object('$owner', $2::text) WHERE object_path = $1",
            [&a, &next],
        ),
        ("UPDATE object_counts SET n = n - 1 WHERE owner = $1 AND $2::text IS NOT NULL", [&one, &next]),
        ("INSERT INTO object_counts (owner, n, bytes) SELECT $1, 1, 0 WHERE $2::text IS NOT NULL", [&next, &one]),
    ] {
        let done = sqlx::query(sql).bind(args[0]).bind(args[1]).execute(&mut *tx).await.expect("the owner change");
        assert_eq!(done.rows_affected(), 1, "control: {sql}");
    }
    tap.take("");
    let (store, rows) = (s.clone(), list("2"));
    let save = tokio::task::spawn_blocking(move || store.put_attrs_batch(&rows));
    let waited = crate::pg::test_support::waits_on_held_rows(&mut tx, || save.is_finished()).await;
    let waiting = tap.take("WITH held AS MATERIALIZED").len();
    tx.commit().await.expect("commit the owner change");
    save.await.expect("join").expect("the list is stored");
    assert_eq!((waited, waiting), (Some(true), 1), "control: the one update waited for the owner change");

    let k = |p: &str| s.get_attrs(p).unwrap().str_of("k").map(String::from);
    assert_eq!((k(&a), k(&shared)), (Some("2".into()), Some("2".into())), "the list is stored whole");
    assert_eq!(s.get_attrs(&a).unwrap().str_of("$owner"), Some(one.as_str()));
    assert_eq!((tally(&one), tally(&next)), ((1, 0), (0, 0)), "each owner is charged for the stored row");
}

/// The start of each statement, for a failure's text.
#[cfg(feature = "postgres")]
fn brief(ran: &[String]) -> String {
    ran.iter().map(|q| q.chars().take(48).collect::<String>()).collect::<Vec<_>>().join(" | ")
}

/// A whole save of two stored rows, counted from its first write to its last; the hook's reads come after.
#[cfg(feature = "postgres")]
async fn ds_a_save_of_both_rows_takes_three_round_trips() {
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    let Some(url) = pg_url("ds_a_save_of_both_rows_takes_three_round_trips") else { return };
    let (tap, store) = tapped(&url);
    // Without the cluster's locks, whose statements are not the save's.
    let fx = Fx::on(store, None);
    let o = fx.p("o");
    fx.seed(&o, json!({"k":"0"}), OPEN);
    assert_eq!(fx.invoke(&fx.owner, &o, "set k 1\nset sh 1"), "ok\nok", "setup");
    tap.take("");
    assert_eq!(fx.invoke(&fx.owner, &o, "set k 2\nset sh 2"), "ok\nok");
    let ran = tap.take("");
    assert_eq!((fx.prop(&o, "k"), fx.prop(&fx.shared(), "sh")), (Some("2".into()), Some("2".into())));
    let first = ran.iter().position(|q| q.starts_with("BEGIN") || q.starts_with("UPDATE object_attrs"));
    let last = ran.iter().rposition(|q| q.starts_with("COMMIT") || q.starts_with("UPDATE object_attrs"));
    let save = &ran[first.expect("the save's first write")..=last.expect("its last")];
    assert_eq!(save.len(), 3, "round trips of a save of both rows: {}", brief(save));
}

macro_rules! cases {
    ($($(#[$m:meta])* $name:ident => $case:ident),+ $(,)?) => {$(
        $(#[$m])*
        #[test]
        fn $name() {
            crate::tests::test_support::run_isolated_async_cases!(unpaused; $case);
        }
    )+};
}

cases! {
    #[cfg(feature = "postgres")]
    default_save_reader => ds_a_reader_sees_the_pair_before_the_save_or_after_it,
    default_save_shared_fails => ds_a_failed_shared_write_leaves_the_object_as_it_was,
    default_save_shared_fails_create => ds_a_failed_shared_write_creates_no_object,
    default_save_object_fails => ds_a_failed_object_write_leaves_the_shared_value,
    default_save_object_too_large => ds_an_object_over_the_size_limit_stores_neither_row,
    default_save_shared_too_large => ds_shared_values_over_the_size_limit_store_neither_row,
    default_save_create_quota => ds_a_creation_over_the_quota_stores_nothing,
    default_save_create => ds_a_creation_beside_a_shared_write_counts_one_object,
    default_save_delete => ds_a_delete_beside_a_shared_write_does_both,
    default_save_owner_change => ds_an_owner_change_during_a_save_keeps_the_tallies_right,
    default_save_list => ds_a_list_of_rows_is_stored_whole_or_not_at_all,
    #[cfg(feature = "postgres")]
    default_save_list_short => ds_a_short_list_with_its_blobs_unchanged_is_one_update,
    #[cfg(feature = "postgres")]
    default_save_list_waited => ds_a_list_that_waited_for_an_owner_change_keeps_the_tallies_right,
    #[cfg(feature = "postgres")]
    default_save_list_trips => ds_a_repeat_list_takes_three_round_trips,
    #[cfg(feature = "postgres")]
    default_save_trips => ds_a_save_of_both_rows_takes_three_round_trips,
}
