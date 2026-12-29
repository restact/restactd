//! restactd#2262: a write that becomes governed by a marked anchor and a `DELETE` of that anchor
//! run one after the other (ADR-0209).
//!
//! Interleavings are forced by parking the store write of one side and waiting for the other to ask
//! the coordinator for the anchor or to finish, so nothing sleeps. Every case loops [`nodes`] (Mem,
//! Fs and, under `--features postgres` with `RESTACT_DATABASE_URL`, PostgreSQL).

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::ancestry_guard::AncestryGuard;
use crate::app_state::AppState;
use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::policy::Policy;
use crate::quota::Quotas;
use crate::store::{RegistrationRecord, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends_with_spare, token, uniq, Backend, SECRET};
use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, StoreRole, WasmtimeExecutor};
use crate::{InvokeError, VerbKind};

/// Private to the owner, and governing what is below.
const ANCHOR: &str = r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
/// The owner's own private policy, not an anchor.
const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
/// How long a thread may take to report before the case is called hung.
const STEP: Duration = Duration::from_secs(30);

// ---- the coordinator double ------------------------------------------------

#[derive(Debug)]
pub(crate) enum Ev {
    /// A `with_locks` call, reported before it is delegated.
    Asked(Vec<String>),
    Done(&'static str),
}

pub(crate) struct Chan {
    tx: Mutex<Sender<Ev>>,
    rx: Mutex<Receiver<Ev>>,
    /// Every lock asked for since the last `drain`, a verb's snapshot locks included, for the message of a hung case.
    asked: Mutex<Vec<String>>,
}

impl Chan {
    pub(crate) fn new() -> Arc<Chan> {
        let (tx, rx) = std::sync::mpsc::channel();
        Arc::new(Chan { tx: Mutex::new(tx), rx: Mutex::new(rx), asked: Mutex::new(Vec::new()) })
    }
    fn send(&self, e: Ev) {
        let _ = self.tx.lock().unwrap().send(e);
    }
    fn note(&self, asked: String) {
        self.asked.lock().unwrap().push(asked);
    }
    pub(crate) fn drain(&self) {
        self.asked.lock().unwrap().clear();
        while self.rx.lock().unwrap().try_recv().is_ok() {}
    }
    /// Read events until one satisfies `want`, or the lock request `noted` is recorded.
    pub(crate) fn until_noted(&self, what: &str, noted: Option<&str>, want: impl Fn(&Ev) -> bool) {
        let deadline = std::time::Instant::now() + STEP;
        while std::time::Instant::now() < deadline {
            if noted.is_some_and(|n| self.asked.lock().unwrap().iter().any(|a| a == n)) {
                return;
            }
            if self.rx.lock().unwrap().recv_timeout(Duration::from_millis(10)).is_ok_and(|e| want(&e)) {
                return;
            }
        }
        let asked = self.asked.lock().unwrap().clone();
        panic!("nothing reported while waiting for {what}; locks asked for: {asked:?}")
    }
    /// Read events until one satisfies `want`.
    pub(crate) fn until(&self, what: &str, want: impl Fn(&Ev) -> bool) -> Ev {
        let rx = self.rx.lock().unwrap();
        loop {
            let e = rx.recv_timeout(STEP).unwrap_or_else(|_| {
                // Copied first: a panic that holds the guard poisons it for the sides still running.
                let asked = self.asked.lock().unwrap().clone();
                panic!("nothing reported while waiting for {what}; locks asked for: {asked:?}")
            });
            if want(&e) {
                return e;
            }
        }
    }
}

type Between = (Vec<String>, Box<dyn FnOnce() + Send>);

pub(crate) struct Tap {
    inner: Arc<dyn Coordinator>,
    chan: Arc<Chan>,
    /// The keys of every body now running.
    held: Mutex<Vec<String>>,
    log: Mutex<Vec<Vec<String>>>,
    /// The keys asked for shared, one entry per acquisition.
    shared_log: Mutex<Vec<Vec<String>>>,
    /// The most acquisitions any one thread has held at once.
    pub(crate) max_depth: AtomicUsize,
    /// Runs once, before the first acquisition naming every listed key is delegated.
    between: Mutex<Option<Between>>,
    /// Acquisitions naming every listed key fail without running their body.
    fail: Mutex<Option<Vec<String>>>,
    failed: AtomicUsize,
}

thread_local! {
    static DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn names_all(keys: &[&str], want: &[String]) -> bool {
    want.iter().all(|w| keys.contains(&w.as_str()))
}

impl Tap {
    /// Run `hook` before the first acquisition that names every one of `keys`.
    pub(crate) fn between(&self, keys: &[&str], hook: Box<dyn FnOnce() + Send>) {
        *self.between.lock().unwrap() = Some((keys.iter().map(|k| k.to_string()).collect(), hook));
    }
    /// Whether any acquisition asked for `key` exclusively.
    pub(crate) fn exclusive_asked(&self, key: &str) -> bool {
        let (all, shared) = (self.log.lock().unwrap(), self.shared_log.lock().unwrap());
        let count = |keys: &[String]| keys.iter().filter(|k| *k == key).count();
        all.iter().zip(shared.iter()).any(|(a, s)| count(a) > count(s))
    }
    /// Drop a hook that never ran: it holds the fixture, which holds it.
    pub(crate) fn forget_between(&self) {
        self.between.lock().unwrap().take();
    }
    pub(crate) fn shared_asked(&self) -> Vec<Vec<String>> {
        self.shared_log.lock().unwrap().clone()
    }
    pub(crate) fn holds(&self, key: &str) -> bool {
        self.held.lock().unwrap().iter().any(|k| k == key)
    }
    pub(crate) fn asked(&self) -> Vec<Vec<String>> {
        self.log.lock().unwrap().clone()
    }
    fn ever_asked(&self, key: &str) -> bool {
        self.asked().iter().any(|a| a.iter().any(|k| k == key))
    }
    pub(crate) fn clear(&self) {
        self.log.lock().unwrap().clear();
        self.shared_log.lock().unwrap().clear();
    }
}

impl Coordinator for Tap {
    fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        self.chan.note(format!("snapshot {key}"));
        self.inner.lock_for(key)
    }
    fn stripe_of(&self, key: &str) -> usize {
        self.inner.stripe_of(key)
    }
    fn snapshot_locks_exclude_writers(&self) -> bool {
        self.inner.snapshot_locks_exclude_writers()
    }
    fn spans_nodes(&self) -> bool {
        self.inner.spans_nodes()
    }
    fn with_locks(&self, keys: &[&str], body: &mut dyn FnMut() -> Result<(), InvokeError>) -> Result<(), InvokeError> {
        self.with_locks_shared(keys, &[], body)
    }
    fn with_locks_shared(
        &self,
        exclusive: &[&str],
        shared: &[&str],
        body: &mut dyn FnMut() -> Result<(), InvokeError>,
    ) -> Result<(), InvokeError> {
        let keys: Vec<&str> = exclusive.iter().chain(shared).copied().collect();
        let keys = keys.as_slice();
        let owned: Vec<String> = keys.iter().map(|k| k.to_string()).collect();
        self.log.lock().unwrap().push(owned.clone());
        self.shared_log.lock().unwrap().push(shared.iter().map(|k| k.to_string()).collect());
        self.chan.note(format!("write {owned:?}"));
        self.chan.send(Ev::Asked(owned.clone()));
        let hook = {
            let mut g = self.between.lock().unwrap();
            if g.as_ref().is_some_and(|(want, _)| names_all(keys, want)) {
                g.take().map(|(_, f)| f)
            } else {
                None
            }
        };
        if let Some(f) = hook {
            f();
        }
        if self.fail.lock().unwrap().as_ref().is_some_and(|want| names_all(keys, want)) {
            self.failed.fetch_add(1, Ordering::SeqCst);
            return Err(InvokeError::Trap("injected lock failure".into()));
        }
        self.inner.with_locks_shared(exclusive, shared, &mut || {
            let depth = DEPTH.with(|d| {
                d.set(d.get() + 1);
                d.get()
            });
            self.max_depth.fetch_max(depth, Ordering::SeqCst);
            self.held.lock().unwrap().extend(owned.iter().cloned());
            let r = body();
            DEPTH.with(|d| d.set(d.get() - 1));
            let mut held = self.held.lock().unwrap();
            for k in &owned {
                if let Some(i) = held.iter().position(|h| h == k) {
                    held.swap_remove(i);
                }
            }
            r
        })
    }
    fn claim_schedule(&self, rec: &RegistrationRecord, prev: u64) -> std::io::Result<Option<u64>> {
        self.inner.claim_schedule(rec, prev)
    }
    fn claim_subscription_fire(&self, sub_id: &str, ev_seq: u64) -> bool {
        self.inner.claim_subscription_fire(sub_id, ev_seq)
    }
    fn notify_registry_change(&self, route: &str) {
        self.inner.notify_registry_change(route)
    }
    fn notify_registration_change(&self) {
        self.inner.notify_registration_change()
    }
}

// ---- stores ----------------------------------------------------------------

pub(crate) struct Node {
    pub(crate) name: &'static str,
    pub(crate) store: Arc<dyn Store>,
    pub(crate) coord: Arc<dyn Coordinator>,
    /// Removes what the case stored in a shared database; keeps the other backends' files alive.
    _keep: (crate::tests::grants_tests::Scratch, Backend),
}

/// Every backend with its own coordinator: in-process over Mem and Fs, the PostgreSQL one over
/// PostgreSQL. `tag` prefixes every object the case stores.
pub(crate) fn nodes(tag: &str) -> Vec<Node> {
    let (backends, spare) = backends_with_spare(1);
    #[cfg_attr(not(feature = "postgres"), allow(unused_variables, unused_mut))]
    let mut spare = spare;
    backends
        .into_iter()
        .map(|b| {
            let coord: Arc<dyn Coordinator> = match b.name {
                #[cfg(feature = "postgres")]
                "postgres" => {
                    let url = std::env::var("RESTACT_DATABASE_URL").expect("the PostgreSQL URL");
                    let budget = spare.take().expect("a spare node budget");
                    crate::pg::test_support::connect_in(budget, &url).expect("connect a second node").coordinator
                }
                _ => Arc::new(InProcessCoordinator::new(b.store.clone()).expect("coordinator")),
            };
            let scratch = b.scratch(tag);
            Node { name: b.name, store: b.store.clone(), coord, _keep: (scratch, b) }
        })
        .collect()
}

/// Every path below a root that a case with two writers locks.
const LOCKED: [&str; 30] = [
    "o",
    "o/x",
    "o/x/d",
    "o/x/b/d",
    "x",
    "x/d",
    "x/b/d",
    "m1/m2/d",
    "o/x/b",
    "x/b",
    "x/secrets/s",
    "x/secrets",
    "x/m/d",
    "x/m",
    "a",
    "a/f",
    "a/f/n",
    "a/kid",
    "a/n",
    "a/n/kid",
    "a/mid",
    "a/mid/kid",
    "a/other",
    "a/own",
    "b",
    "b/kid",
    "beside",
    "drv",
    "keep",
    "plain/kid",
];

/// Whether `root`, each of `rels` below it and the shared-state lock of each are all on separate stripes: a parked
/// side would otherwise block a write on a key it never asked for, and the case would hang. A verb bound four levels
/// below the root takes the root's shared-state lock when it loads its object, because the `:wide` verb declares a
/// shared property there; a delete takes that of its object.
pub(crate) fn on_separate_stripes<'a>(
    coord: &dyn Coordinator,
    root: &str,
    rels: impl IntoIterator<Item = &'a str>,
) -> bool {
    let mut seen = HashSet::new();
    std::iter::once(root.to_string()).chain(rels.into_iter().map(|rel| format!("{root}/{rel}"))).all(|path| {
        let shared = crate::registry::shared_lock_key(&path);
        seen.insert(coord.stripe_of(&path)) && seen.insert(coord.stripe_of(&shared))
    })
}

/// `base`, suffixed until it and [`LOCKED`] are [`on_separate_stripes`].
pub(crate) fn distinct_root(coord: &dyn Coordinator, base: &str) -> String {
    std::iter::once(base.to_string())
        .chain((1..2_000).map(|i| format!("{base}r{i}")))
        .find(|root| on_separate_stripes(coord, root, LOCKED))
        .unwrap_or_else(|| panic!("no root near {base:?} keeps the locked paths on separate stripes"))
}

/// A verb bound four levels below the root locks the root's shared state when it loads its object, so that key counts.
#[test]
fn a_fixture_root_keeps_the_shared_state_lock_off_the_locked_paths() {
    let coord = InProcessCoordinator::new(Arc::new(crate::store::MemStore::default())).expect("coordinator");
    let shared = |root: &str| coord.stripe_of(&crate::registry::shared_lock_key(root));
    let stripes = |root: &str| -> HashSet<usize> {
        LOCKED.iter().map(|p| coord.stripe_of(&format!("{root}/{p}"))).chain([coord.stripe_of(root)]).collect()
    };
    let base = (0..50_000)
        .map(|i| format!("base{i}"))
        .find(|b| stripes(b).len() == LOCKED.len() + 1 && stripes(b).contains(&shared(b)))
        .expect("a base whose shared state shares a stripe with a locked path");
    let root = distinct_root(&coord, &base);
    assert!(!stripes(&root).contains(&shared(&root)), "{root}: the shared state's lock is on a locked path's stripe");
}

pub(crate) fn tag() -> String {
    let t: String = uniq("acr").chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    t.to_lowercase()
}

// ---- fixture ---------------------------------------------------------------

#[derive(Clone, Copy)]
pub(crate) struct Cfg {
    pub(crate) atomic: bool,
    pub(crate) inherit: bool,
    pub(crate) governed: bool,
    pub(crate) guard: AncestryGuard,
}

pub(crate) const CFG: Cfg = Cfg { atomic: false, inherit: true, governed: false, guard: AncestryGuard::Off };
pub(crate) const ATOMIC: Cfg = Cfg { atomic: true, inherit: true, governed: false, guard: AncestryGuard::Off };

pub(crate) struct Fx {
    pub(crate) st: Arc<AppState>,
    pub(crate) exec: Arc<WasmtimeExecutor>,
    pub(crate) fault: Arc<FaultStore>,
    pub(crate) tap: Arc<Tap>,
    pub(crate) chan: Arc<Chan>,
    pub(crate) root: String,
    pub(crate) alice: String,
    pub(crate) bob: String,
    hooks: Arc<AtomicUsize>,
    pub(crate) seals: Arc<Seals>,
    delete_hooks: Arc<AtomicUsize>,
}

/// The secrets backend of a fixture's mount, `<root>/{p}/secrets/{name}`, counting its writes.
#[derive(Default)]
pub(crate) struct Seals {
    pub(crate) puts: AtomicUsize,
}

impl crate::secrets::SecretsBackend for Seals {
    fn put(&self, _key: &str, _value: &[u8]) -> std::io::Result<crate::secrets::SecretMeta> {
        let n = self.puts.fetch_add(1, Ordering::SeqCst) as u64 + 1;
        Ok(crate::secrets::SecretMeta { version: n, created_at_unix: 1_700_000_000, updated_at_unix: 1_700_000_000 })
    }
    fn meta(&self, _key: &str) -> std::io::Result<Option<crate::secrets::SecretMeta>> {
        Ok(None)
    }
    fn delete(&self, _key: &str) -> std::io::Result<()> {
        Ok(())
    }
    fn resolve(&self, _key: &str, _version: &str) -> std::io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
        Ok(None)
    }
    fn ping(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn label(&self) -> &'static str {
        "counting (test)"
    }
}

/// Runs `set <name> <value>`, `setat <path> <name> <value>`, `delat <path>` and `rmbat <path>` lines,
/// answering one line each: `ok`, or `ERR:<code>:<message>`.
fn script() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let input = String::from_utf8_lossy(ctx.input()).to_string();
        let out: Vec<String> = input
            .lines()
            .map(|line| {
                let w: Vec<&str> = line.split(' ').collect();
                let r = match w[0] {
                    "set" => ctx.set(w[1], w[2]),
                    "delat" => ctx.delete_at(w[1]),
                    "rmbat" => ctx.remove_bytes_at(w[1]),
                    _ => ctx.set_at(w[1], w[2], w[3]),
                };
                match r {
                    Ok(()) => "ok".to_string(),
                    Err(e) => format!("ERR:{}:{}", e.code, e.message),
                }
            })
            .collect();
        Ok(out.join("\n").into_bytes())
    })
}

/// What a write answered.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Out {
    Stored,
    Refused { code: String, detail: String },
}

impl Out {
    pub(crate) fn code(&self) -> &str {
        match self {
            Out::Stored => "stored",
            Out::Refused { code, .. } => code,
        }
    }
}

/// The write paths that can make an object newly governed by creating it.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Kind {
    Json,
    Binary,
    SetAt,
    Bound,
    AtomicSetAt,
    AtomicBound,
}

pub(crate) const KINDS: [Kind; 6] =
    [Kind::Json, Kind::Binary, Kind::SetAt, Kind::Bound, Kind::AtomicSetAt, Kind::AtomicBound];

impl Kind {
    pub(crate) fn cfg(self) -> Cfg {
        match self {
            Kind::AtomicSetAt | Kind::AtomicBound => ATOMIC,
            _ => CFG,
        }
    }
}

fn run_async<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime").block_on(f)
}

impl Fx {
    pub(crate) fn new(node: &Node, cfg: Cfg, tag: &str) -> Arc<Fx> {
        let n = uniq("n").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        let root = distinct_root(node.coord.as_ref(), &format!("{tag}x{n}"));
        Fx::on(node.store.clone(), node.coord.clone(), cfg, root, Chan::new(), true)
    }

    pub(crate) fn on(
        store: Arc<dyn Store>,
        coord: Arc<dyn Coordinator>,
        cfg: Cfg,
        root: String,
        chan: Arc<Chan>,
        seed: bool,
    ) -> Arc<Fx> {
        let fault = FaultStore::new(store);
        let dynstore: Arc<dyn Store> = fault.clone();
        let tap = Arc::new(Tap {
            inner: coord,
            chan: chan.clone(),
            held: Mutex::new(Vec::new()),
            log: Mutex::new(Vec::new()),
            between: Mutex::new(None),
            shared_log: Mutex::new(Vec::new()),
            max_depth: AtomicUsize::new(0),
            fail: Mutex::new(None),
            failed: AtomicUsize::new(0),
        });
        let mut exec = WasmtimeExecutor::with_backends(
            dynstore.clone(),
            tap.clone(),
            Arc::new(Quotas::from_env()),
            StoreRole::Worker,
        )
        .expect("executor");
        exec.set_policy_inheritance(cfg.inherit);
        exec.set_governed_creation(cfg.governed);
        exec.set_atomic_invocation(cfg.atomic);
        exec.set_events_enabled(true);
        exec.set_ancestry_guard(cfg.guard);
        let seals = Arc::new(Seals::default());
        exec.set_secrets_mount_pattern(Some(format!("{root}/{{p}}/secrets/{{name}}")));
        exec.set_secrets_backend(seals.clone());
        // Unique per root: the owner object count is shared by every test on one database.
        let owner = format!("al{root}");
        let spec = || {
            let mut s = NativeVerbSpec::new(VerbKind::Action, Policy::default_for(&owner));
            s.granted_data = true;
            s.limits.wall_clock_ms = 60_000;
            s
        };
        let hooks = Arc::new(AtomicUsize::new(0));
        for pattern in ["{id}", "{p}/{c}", "{p}/{c}/{d}", "{p}/{c}/{d}/{e}"].map(|p| format!("{root}/{p}")) {
            exec.register_native_verb(&format!("{pattern}:run"), spec(), script());
        }
        let mut wide = spec();
        wide.data_properties = vec![crate::policy::PropertyDef {
            name: "s".into(),
            scope: crate::policy::PropScope::Shared,
            final_: false,
            ty: None,
            default: None,
            inherit: false,
            acl: crate::policy::PropAcl {
                read: vec![crate::policy::Subject::Public],
                write: vec![crate::policy::Subject::Public],
            },
        }];
        exec.register_native_verb(&format!("{root}/{{p}}/{{c}}/{{d}}/{{e}}:wide"), wide, script());
        let count = hooks.clone();
        exec.register_native_verb(
            &format!("{root}/{{p}}/{{c}}:onCreate"),
            spec(),
            Arc::new(move |_: &mut NativeCtx| {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            }),
        );
        let delete_hooks = Arc::new(AtomicUsize::new(0));
        for pattern in [format!("{root}/{{id}}"), format!("{root}/{{p}}/{{c}}")] {
            let count = delete_hooks.clone();
            exec.register_native_verb(
                &format!("{pattern}:onDelete"),
                spec(),
                Arc::new(move |_: &mut NativeCtx| {
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok(Vec::new())
                }),
            );
        }
        let exec = Arc::new(exec);
        let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = dynstore;
        st.policy_inheritance = cfg.inherit;
        let alice = token(&owner);
        let bob = token(&format!("bo{root}"));
        let fx =
            Arc::new(Fx { st: Arc::new(st), exec, fault, tap, chan, root, alice, bob, hooks, delete_hooks, seals });
        if seed {
            // Keeps the scratch cleanup of a shared database from finding nothing.
            fx.must_put(&fx.p("keep"), &format!(r#"{{"$policy":{OWNER_ONLY}}}"#));
        }
        fx
    }

    pub(crate) fn p(&self, rest: &str) -> String {
        format!("{}/{rest}", self.root)
    }
    pub(crate) fn owner(&self) -> String {
        format!("al{}", self.root)
    }

    pub(crate) fn http(
        &self,
        method: &str,
        path: &str,
        who: Option<&str>,
        ctype: &str,
        body: &str,
    ) -> (StatusCode, String) {
        let mut b = Request::builder().method(method).uri(format!("/act/{path}"));
        if let Some(t) = who {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if !body.is_empty() {
            b = b.header(header::CONTENT_TYPE, ctype);
        }
        let req = b.body(Body::from(body.to_string())).expect("request");
        run_async(async {
            let resp = crate::grants::test_router(&self.st).oneshot(req).await.expect("response");
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
            (status, String::from_utf8_lossy(&bytes).to_string())
        })
    }
    pub(crate) fn put(&self, path: &str, body: &str) -> Out {
        self.answer(self.http("PUT", path, Some(&self.alice), "application/json", body))
    }
    pub(crate) fn must_put(&self, path: &str, body: &str) {
        let r = self.put(path, body);
        assert_eq!(r, Out::Stored, "setup PUT {path}");
    }
    fn anchor(&self, path: &str) {
        let body = format!(r#"{{"k":"v","$policy":{ANCHOR}}}"#);
        if self.st.policy_inheritance {
            return self.must_put(path, &body);
        }
        // A host without folder rules refuses the marker on a write, so it is stored as one that had them left it.
        let mut attrs: crate::store::Attrs = serde_json::from_str(&body).expect("attrs");
        attrs.insert("$owner".to_string(), self.owner().into());
        attrs.insert("$policy".to_string(), ANCHOR.into());
        self.st.store.put_attrs(path, &attrs).expect("seed the marker");
    }
    pub(crate) fn answer(&self, (status, body): (StatusCode, String)) -> Out {
        if status.is_success() {
            return Out::Stored;
        }
        let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let code = v["restact_code"].as_str().map_or_else(|| status.as_u16().to_string(), str::to_string);
        Out::Refused { code, detail: v["detail"].as_str().unwrap_or_default().to_string() }
    }
    pub(crate) fn delete(&self, path: &str) -> Out {
        self.answer(self.http("DELETE", path, Some(&self.alice), "", ""))
    }
    pub(crate) fn anon(&self, path: &str) -> StatusCode {
        self.http("GET", path, None, "", "").0
    }
    pub(crate) fn exists(&self, path: &str) -> bool {
        self.st.store.get_attrs(path).is_ok_and(|m| !m.is_empty())
    }

    /// Run `ops` as alice on `path:run`; the first refused line, or the invocation's own error, is the answer.
    fn invoke(&self, path: &str, ops: &str) -> Out {
        let r = self.invoke_raw(path, ops);
        match r {
            Ok(out) => {
                String::from_utf8_lossy(&out).lines().find_map(|l| l.strip_prefix("ERR:")).map_or(Out::Stored, |e| {
                    let (code, detail) = e.split_once(':').unwrap_or((e, ""));
                    Out::Refused { code: code.into(), detail: detail.into() }
                })
            }
            Err(InvokeError::Refused { code, detail }) => Out::Refused { code: code.to_string(), detail },
            Err(InvokeError::Unavailable(d)) => Out::Refused { code: "unavailable".into(), detail: d },
            Err(e) => Out::Refused { code: format!("{e:?}"), detail: String::new() },
        }
    }

    fn invoke_raw(&self, path: &str, ops: &str) -> Result<Vec<u8>, InvokeError> {
        let principal = crate::auth::Principal {
            subject: Some(self.owner()),
            scopes: vec![],
            roles: vec![],
            groups: vec![],
            claims: std::collections::BTreeMap::new(),
            sub_scope: None,
        };
        self.exec.invoke(&format!("{path}:run"), Some(VerbKind::Action), &principal, ops.as_bytes().to_vec())
    }

    /// Create `path` by the write path `kind`.
    fn create(&self, kind: Kind, path: &str) -> Out {
        match kind {
            Kind::Json => self.put(path, r#"{"k":"v"}"#),
            Kind::Binary => self.answer(self.http("PUT", path, Some(&self.alice), "application/octet-stream", "bytes")),
            Kind::SetAt | Kind::AtomicSetAt => self.invoke(&self.p("drv"), &format!("setat {path} k v")),
            Kind::Bound | Kind::AtomicBound => self.invoke(path, "set k v"),
        }
    }

    /// The wasm probe at `<root>/{id}:bin`, which calls `set-bytes-at` on the path its input names.
    fn deploy_probe(&self, wasm: &[u8]) {
        let q = format!("verb={}/{{id}}:bin&kind=action&exec=public&wall_ms=60000&object=allow", self.root);
        let req = Request::builder()
            .method("POST")
            .uri(format!("/act/modules?{q}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", self.alice))
            .header(header::CONTENT_TYPE, "application/wasm")
            .body(Body::from(wasm.to_vec()))
            .expect("request");
        let status = run_async(async { crate::grants::test_router(&self.st).oneshot(req).await }).expect("response");
        assert_eq!(status.status(), StatusCode::CREATED, "deploy obj-probe");
    }

    fn probe_set_bytes_at(&self, path: &str) -> Out {
        let route = format!("{}:bin", self.p("drv"));
        let input = format!("setbytesat {path} application/octet-stream bytes");
        self.answer(self.http("POST", &route, Some(&self.alice), "text/plain", &input))
    }

    fn created_events(&self, path: &str) -> usize {
        self.events(path, "onCreate")
    }
    fn events(&self, path: &str, name: &str) -> usize {
        let (replay, _rx) = self.exec.event_bus().subscribe(path, 0);
        replay.iter().filter(|e| e.name == name).count()
    }
    /// Whether a delete of marked anchor `path` has left its tombstone.
    fn tombstone(&self, path: &str) -> bool {
        self.exists(&crate::replay_floor::tombstone_key(path))
    }
    /// How often a tombstone of `path` was written through this fixture.
    fn tombstone_writes(&self, path: &str) -> usize {
        let key = crate::replay_floor::tombstone_key(path);
        self.fault.put_attrs_log().iter().filter(|p| **p == key).count()
    }
    fn count(&self) -> u64 {
        self.st.store.owner_object_count(&self.owner()).expect("owner count")
    }
}

pub(crate) fn spawn(
    who: &'static str,
    fx: &Arc<Fx>,
    f: impl FnOnce(&Fx) -> Out + Send + 'static,
) -> std::thread::JoinHandle<Out> {
    let fx = fx.clone();
    std::thread::spawn(move || {
        let r = f(&fx);
        fx.chan.send(Ev::Done(who));
        r
    })
}

// ---- the two interleavings --------------------------------------------------

struct Raced {
    write: Out,
    delete: Out,
    /// Whether the write held the anchor while it was storing.
    held: bool,
}

/// I1: the write is parked at its store write; then the delete of `anchor` starts.
fn write_first(
    writer: &Arc<Fx>,
    deleter: &Arc<Fx>,
    stored: &str,
    anchor: &str,
    write: impl FnOnce(&Fx) -> Out + Send + 'static,
) -> Raced {
    let park = writer.fault.park_next_put_attrs(stored);
    writer.chan.drain();
    let w = spawn("write", writer, write);
    assert!(park.wait_reached(STEP), "the write of {stored} never reached the store");
    let held = writer.tap.holds(anchor);
    let target = anchor.to_string();
    let d = spawn("delete", deleter, move |fx| fx.delete(&target));
    if held {
        let only = vec![anchor.to_string()];
        deleter.chan.until("the delete's lock request", |e| matches!(e, Ev::Asked(k) if *k == only));
    } else {
        // Nothing holds the delete back: let it finish, so the end state is the same on every run.
        deleter.chan.until("the delete", |e| matches!(e, Ev::Done("delete")));
    }
    park.release();
    Raced { write: w.join().expect("writer"), delete: d.join().expect("deleter"), held }
}

/// I2: the delete of `anchor` is parked at its removal; then the write starts.
fn delete_first(
    writer: &Arc<Fx>,
    deleter: &Arc<Fx>,
    anchor: &str,
    write: impl FnOnce(&Fx) -> Out + Send + 'static,
) -> Raced {
    let park = deleter.fault.park_next_delete_attrs(anchor);
    let target = anchor.to_string();
    let d = spawn("delete", deleter, move |fx| fx.delete(&target));
    assert!(park.wait_reached(STEP), "the delete of {anchor} never reached the store");
    writer.chan.drain();
    let w = spawn("write", writer, write);
    let e = writer.chan.until("the write's request for the anchor, or its end", |e| match e {
        Ev::Asked(k) => k.iter().any(|k| k == anchor),
        Ev::Done(who) => *who == "write",
    });
    park.release();
    Raced { write: w.join().expect("writer"), delete: d.join().expect("deleter"), held: matches!(e, Ev::Asked(_)) }
}

pub(crate) fn report(failures: Vec<String>) {
    assert!(failures.is_empty(), "{} case(s) failed:\n{}", failures.len(), failures.join("\n"));
}

/// What every write that lost to the delete answers: `409 conflict`, naming no object.
fn lost(out: &Out, root: &str) -> Result<(), String> {
    match out {
        Out::Refused { code, detail } if code == "conflict" && !detail.contains(root) => Ok(()),
        other => Err(format!("wanted a conflict naming no object, got {other:?}")),
    }
}

fn check_write_first(fx: &Fx, r: &Raced, anchor: &str, governed: &str) -> Result<(), String> {
    let anon = fx.anon(governed);
    let ok = r.held
        && r.write == Out::Stored
        && r.delete.code() == "governing-anchor"
        && fx.exists(anchor)
        && fx.exists(governed)
        && anon == StatusCode::NOT_FOUND;
    if ok {
        return Ok(());
    }
    Err(format!(
        "write held the anchor: {}; write: {}; delete: {}; anchor stored: {}; anonymous GET of {governed}: {anon}",
        r.held,
        r.write.code(),
        r.delete.code(),
        fx.exists(anchor),
    ))
}

fn creation_holds_first(writer: &Arc<Fx>, deleter: &Arc<Fx>, kind: Kind) -> Result<(), String> {
    let (a, c) = (writer.p("a"), writer.p("a/kid"));
    let target = c.clone();
    let r = write_first(writer, deleter, &c, &a, move |fx| fx.create(kind, &target));
    check_write_first(deleter, &r, &a, &c)?;
    let (events, hooks) = (writer.created_events(&c), writer.hooks.load(Ordering::SeqCst));
    if (events, hooks) != (1, 1) {
        return Err(format!("control: the stored creation fires once, got {events} event(s), {hooks} hook(s)"));
    }
    Ok(())
}

fn delete_holds_first(writer: &Arc<Fx>, deleter: &Arc<Fx>, kind: Kind) -> Result<(), String> {
    let (a, c) = (writer.p("a"), writer.p("a/kid"));
    let before = writer.count();
    let target = c.clone();
    let r = delete_first(writer, deleter, &a, move |fx| fx.create(kind, &target));
    if r.delete != Out::Stored {
        return Err(format!("the delete: {:?}", r.delete));
    }
    if writer.exists(&c) {
        return Err(format!(
            "the creation below a deleted anchor was stored (answered {}), anonymous GET: {}",
            r.write.code(),
            writer.anon(&c)
        ));
    }
    lost(&r.write, &writer.root)?;
    let seen = (writer.created_events(&c), writer.hooks.load(Ordering::SeqCst), writer.count());
    if seen != (0, 0, before - 1) {
        return Err(format!("(onCreate events, hook runs, owner count) = {seen:?}, wanted (0, 0, {})", before - 1));
    }
    Ok(())
}

/// One interleaving: the writer's fixture, the deleter's, and the creating write path.
type Case = fn(&Arc<Fx>, &Arc<Fx>, Kind) -> Result<(), String>;

/// Run `case` for every backend and creating write path, each on a fresh tree holding the anchor.
fn matrix(case: Case) {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for kind in KINDS {
            let fx = Fx::new(&node, kind.cfg(), &tag);
            fx.anchor(&fx.p("a"));
            if let Err(e) = case(&fx, &fx, kind) {
                failures.push(format!("[{}/{kind:?}] {e}", node.name));
            }
        }
    }
    report(failures);
}

#[test]
fn a_creation_holding_the_anchor_refuses_its_delete() {
    matrix(creation_holds_first);
}

#[test]
fn a_creation_behind_the_anchors_delete_is_refused_and_stores_nothing() {
    matrix(delete_holds_first);
}

/// The one binary write a guest makes on its own path: a conditional-level `set-bytes-at`.
#[test]
fn a_verbs_set_bytes_at_takes_turns_with_the_anchors_delete() {
    let probe = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm");
    let Ok(wasm) = std::fs::read(probe) else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "obj_probe.wasm");
        return;
    };
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for write_holds in [true, false] {
            let fx = Fx::new(&node, CFG, &tag);
            fx.deploy_probe(&wasm);
            let (a, c) = (fx.p("a"), fx.p("a/kid"));
            fx.anchor(&a);
            let target = c.clone();
            let write = move |fx: &Fx| fx.probe_set_bytes_at(&target);
            let outcome = if write_holds {
                let r = write_first(&fx, &fx, &c, &a, write);
                check_write_first(&fx, &r, &a, &c)
            } else {
                let r = delete_first(&fx, &fx, &a, write);
                if r.delete != Out::Stored || fx.exists(&c) {
                    Err(format!("delete: {:?}; child stored: {}", r.delete, fx.exists(&c)))
                } else {
                    lost(&r.write, &fx.root)
                }
            };
            if let Err(e) = outcome {
                failures.push(format!("[{}/write holds {write_holds}] {e}", node.name));
            }
        }
    }
    report(failures);
}

// ---- clearing a $policy and un-marking a nested anchor ------------------------

/// The two writes that make a stored object newly governed, as `(setup, the object written, the
/// object that becomes governed, the write)`.
fn regoverning(fx: &Fx, unmark: bool) -> (String, String, String) {
    fx.anchor(&fx.p("a"));
    if unmark {
        fx.anchor(&fx.p("a/n"));
        fx.must_put(&fx.p("a/n/kid"), r#"{"k":"v"}"#);
        (fx.p("a/n"), fx.p("a/n/kid"), format!(r#"{{"$policy":{OWNER_ONLY}}}"#))
    } else {
        fx.must_put(&fx.p("a/kid"), &format!(r#"{{"k":"v","$policy":{OWNER_ONLY}}}"#));
        (fx.p("a/kid"), fx.p("a/kid"), r#"{"$policy":null}"#.to_string())
    }
}

fn regovern_cases(write_wins: bool) {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        for (name, unmark) in [("clear", false), ("un-mark", true)] {
            let fx = Fx::new(&node, CFG, &tag);
            let (written, governed, body) = regoverning(&fx, unmark);
            let a = fx.p("a");
            let target = written.clone();
            let write = move |fx: &Fx| fx.put(&target, &body);
            let res = if write_wins {
                let r = write_first(&fx, &fx, &written, &a, write);
                check_write_first(&fx, &r, &a, &governed)
            } else {
                let before = fx.st.store.get_attrs(&written).expect("read").get("$policy").cloned();
                let r = delete_first(&fx, &fx, &a, write);
                let after = fx.st.store.get_attrs(&written).expect("read").get("$policy").cloned();
                let anon = fx.anon(&governed);
                if r.delete != Out::Stored {
                    Err(format!("the delete: {:?}", r.delete))
                } else if after != before || anon != StatusCode::NOT_FOUND {
                    Err(format!(
                        "the write landed below a deleted anchor (answered {}), anonymous GET of {governed}: {anon}",
                        r.write.code()
                    ))
                } else {
                    lost(&r.write, &fx.root)
                }
            };
            if let Err(e) = res {
                failures.push(format!("[{}/{name}] {e}", node.name));
            }
        }
    }
    report(failures);
}

#[test]
fn a_clear_or_unmark_holding_the_outer_anchor_refuses_its_delete() {
    regovern_cases(true);
}

#[test]
fn a_clear_or_unmark_behind_the_outer_anchors_delete_is_refused() {
    regovern_cases(false);
}

// ---- what happens between the two acquisitions --------------------------------

/// Run `hook` when `fx` first asks for `path` and `anchor` together, then create `path`. The hook's
/// own requests run on another thread, which holds nothing.
fn create_with_between(
    fx: &Arc<Fx>,
    kind: Kind,
    path: &str,
    anchor: &str,
    hook: impl FnOnce(&Fx) + Send + 'static,
) -> (Out, bool) {
    write_with_between(fx, path, anchor, hook, |fx| fx.create(kind, path))
}

/// [`create_with_between`] for any `write` that asks for `path` and `anchor`.
fn write_with_between(
    fx: &Arc<Fx>,
    path: &str,
    anchor: &str,
    hook: impl FnOnce(&Fx) + Send + 'static,
    write: impl FnOnce(&Fx) -> Out,
) -> (Out, bool) {
    let ran = Arc::new(AtomicUsize::new(0));
    let (other, count) = (fx.clone(), ran.clone());
    *fx.tap.between.lock().unwrap() = Some((
        vec![path.to_string(), anchor.to_string()],
        Box::new(move || {
            std::thread::spawn(move || hook(&other)).join().expect("the between hook");
            count.fetch_add(1, Ordering::SeqCst);
        }),
    ));
    let out = write(fx);
    // A hook that never ran holds the fixture, which holds the hook: the backend would never drop.
    fx.tap.between.lock().unwrap().take();
    (out, ran.load(Ordering::SeqCst) == 1)
}

fn each_node(cfg: Cfg, case: impl Fn(&Arc<Fx>) -> Result<(), String>) {
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        let fx = Fx::new(&node, cfg, &tag);
        if let Err(e) = case(&fx) {
            failures.push(format!("[{}] {e}", node.name));
        }
    }
    report(failures);
}

const NEVER_ASKED: &str = "the creation never asked for its governing anchor";

#[test]
fn an_anchor_recreated_between_the_passes_with_an_admitting_policy_governs_the_creation() {
    each_node(CFG, |fx| {
        let (a, c) = (fx.p("a"), fx.p("a/kid"));
        fx.anchor(&a);
        let again = a.clone();
        let (out, ran) = create_with_between(fx, Kind::Json, &c, &a, move |fx| {
            assert_eq!(fx.delete(&again), Out::Stored, "hook delete");
            let bob = format!("bo{}", fx.root);
            fx.must_put(
                &again,
                &format!(
                    r#"{{"$policy":{{"inherit":true,"read":["owner","sub:{bob}"],"write":["owner"],"delete":["owner"]}}}}"#
                ),
            );
        });
        if !ran {
            return Err(NEVER_ASKED.into());
        }
        let bob = fx.http("GET", &c, Some(&fx.bob), "", "").0;
        if (out.code(), bob, fx.anon(&c)) != ("stored", StatusCode::OK, StatusCode::NOT_FOUND) {
            return Err(format!("{out:?}, bob reads {bob}, anonymous {}", fx.anon(&c)));
        }
        Ok(())
    });
}

#[test]
fn an_anchor_recreated_between_the_passes_with_a_refusing_policy_refuses_the_creation() {
    each_node(CFG, |fx| {
        let (a, c) = (fx.p("a"), fx.p("a/kid"));
        fx.anchor(&a);
        let again = a.clone();
        let (out, ran) = create_with_between(fx, Kind::Json, &c, &a, move |fx| {
            assert_eq!(fx.delete(&again), Out::Stored, "hook delete");
            let body = format!(r#"{{"$policy":{ANCHOR}}}"#);
            let r = fx.answer(fx.http("PUT", &again, Some(&fx.bob), "application/json", &body));
            assert_eq!(r, Out::Stored, "bob takes the name");
        });
        if !ran {
            return Err(NEVER_ASKED.into());
        }
        if out.code() != "not-found" || fx.exists(&c) {
            return Err(format!("wanted not-found and nothing stored, got {out:?}, stored: {}", fx.exists(&c)));
        }
        Ok(())
    });
}

#[test]
fn a_nearer_anchor_appearing_between_the_passes_is_a_conflict() {
    each_node(CFG, |fx| {
        let (a, mid, c) = (fx.p("a"), fx.p("a/mid"), fx.p("a/mid/kid"));
        fx.anchor(&a);
        let (out, ran) = create_with_between(fx, Kind::Json, &c, &a, move |fx| fx.anchor(&mid));
        if !ran {
            return Err(NEVER_ASKED.into());
        }
        lost(&out, &fx.root)?;
        if fx.exists(&c) {
            return Err("the refused creation was stored".into());
        }
        Ok(())
    });
}

#[test]
fn a_failed_second_acquisition_at_commit_is_unavailable_and_stores_nothing() {
    each_node(CFG, |fx| {
        let (a, c) = (fx.p("a"), fx.p("a/kid"));
        fx.anchor(&a);
        *fx.tap.fail.lock().unwrap() = Some(vec![a.clone(), c.clone()]);
        let out = fx.create(Kind::Bound, &c);
        if fx.tap.failed.load(Ordering::SeqCst) == 0 {
            return Err(NEVER_ASKED.into());
        }
        if out.code() != "unavailable" || fx.exists(&c) {
            return Err(format!("wanted unavailable and nothing stored, got {out:?}, stored: {}", fx.exists(&c)));
        }
        Ok(())
    });
}

#[test]
fn with_governed_creation_a_creation_behind_the_delete_gets_the_gates_own_refusal() {
    let governed = Cfg { governed: true, ..CFG };
    let tag = tag();
    let mut failures = Vec::new();
    for node in nodes(&tag) {
        let fx = Fx::new(&node, governed, &tag);
        let (a, c) = (fx.p("a"), fx.p("a/kid"));
        fx.anchor(&a);
        let target = c.clone();
        let r = delete_first(&fx, &fx, &a, move |fx| fx.create(Kind::Json, &target));
        if r.delete != Out::Stored || r.write.code() != "forbidden" || fx.exists(&c) {
            failures.push(format!(
                "[{}] wanted forbidden and nothing stored; delete {}, write {}, stored: {}",
                node.name,
                r.delete.code(),
                r.write.code(),
                fx.exists(&c)
            ));
        }
    }
    report(failures);
}

#[test]
fn an_atomic_set_over_two_anchors_is_discarded_whole_when_one_is_deleted() {
    each_node(ATOMIC, |fx| {
        let (a, b) = (fx.p("a"), fx.p("b"));
        fx.anchor(&a);
        fx.anchor(&b);
        let (ka, kb) = (fx.p("a/kid"), fx.p("b/kid"));
        let ops = format!("setat {ka} k v\nsetat {kb} k v");
        let drv = fx.p("drv");
        let r = delete_first(fx, fx, &b, move |fx| fx.invoke(&drv, &ops));
        if r.delete != Out::Stored {
            return Err(format!("the delete: {:?}", r.delete));
        }
        if fx.exists(&ka) || fx.exists(&kb) {
            return Err(format!(
                "part of the set was stored (answered {}): under a {}, under b {}",
                r.write.code(),
                fx.exists(&ka),
                fx.exists(&kb)
            ));
        }
        lost(&r.write, &fx.root)
    });
}

/// The second pass holds `a` only, so an object that came under `b` meanwhile has no lock against
/// `b`'s delete.
#[test]
fn an_atomic_set_gaining_an_anchor_it_does_not_hold_between_the_passes_is_a_conflict() {
    each_node(ATOMIC, |fx| {
        let (a, b) = (fx.p("a"), fx.p("b"));
        fx.anchor(&a);
        let (ka, kb) = (fx.p("a/kid"), fx.p("b/kid"));
        let ops = format!("setat {ka} k v\nsetat {kb} k v");
        let drv = fx.p("drv");
        let (out, ran) = write_with_between(fx, &ka, &a, move |fx| fx.anchor(&b), |fx| fx.invoke(&drv, &ops));
        if !ran {
            return Err(NEVER_ASKED.into());
        }
        if fx.exists(&ka) || fx.exists(&kb) {
            return Err(format!(
                "part of the set was stored (answered {}): under a {}, under b {}",
                out.code(),
                fx.exists(&ka),
                fx.exists(&kb)
            ));
        }
        lost(&out, &fx.root)
    });
}

/// The pass holds `a` for the other object, but the one that fell to it was admitted below `a/mid`.
#[test]
fn an_atomic_set_losing_a_nearer_anchor_to_a_held_one_between_the_passes_is_a_conflict() {
    each_node(ATOMIC, |fx| {
        let (a, mid) = (fx.p("a"), fx.p("a/mid"));
        fx.anchor(&a);
        fx.anchor(&mid);
        let (kid, other) = (fx.p("a/mid/kid"), fx.p("a/other"));
        let ops = format!("setat {kid} k v\nsetat {other} k v");
        let (drv, gone) = (fx.p("drv"), mid.clone());
        let (out, ran) = write_with_between(
            fx,
            &kid,
            &mid,
            move |fx| assert_eq!(fx.delete(&gone), Out::Stored, "hook delete"),
            |fx| fx.invoke(&drv, &ops),
        );
        if !ran {
            return Err(NEVER_ASKED.into());
        }
        if fx.exists(&kid) || fx.exists(&other) {
            return Err(format!(
                "part of the set was stored (answered {}): under a/mid {}, under a {}",
                out.code(),
                fx.exists(&kid),
                fx.exists(&other)
            ));
        }
        lost(&out, &fx.root)
    });
}

#[test]
fn control_an_atomic_set_that_also_writes_its_anchor_commits() {
    each_node(ATOMIC, |fx| {
        let (a, c) = (fx.p("a"), fx.p("a/kid"));
        fx.anchor(&a);
        let out = fx.invoke(&fx.p("drv"), &format!("setat {a} k2 v\nsetat {c} k v"));
        if out != Out::Stored || fx.anon(&c) != StatusCode::NOT_FOUND {
            return Err(format!("{out:?}, anonymous GET {}", fx.anon(&c)));
        }
        Ok(())
    });
}

#[test]
fn an_object_on_its_anchors_stripe_takes_both_without_hanging() {
    let tag = tag();
    let mut failures = Vec::new();
    // PostgreSQL keys its locks on the path itself, so it has no stripes to collide.
    for node in nodes(&tag) {
        let fx = Fx::new(&node, CFG, &tag);
        if node.name == "postgres" {
            continue;
        }
        let a = fx.p("a");
        fx.anchor(&a);
        let c = (0..200_000)
            .map(|i| fx.p(&format!("a/k{i}")))
            .find(|c| fx.tap.stripe_of(c) == fx.tap.stripe_of(&a))
            .expect("a key on the anchor's stripe");
        fx.tap.clear();
        let target = c.clone();
        let w = spawn("write", &fx, move |fx| fx.create(Kind::Json, &target));
        fx.chan.until("the creation on a shared stripe", |e| matches!(e, Ev::Done("write")));
        let out = w.join().expect("writer");
        let both = fx.tap.asked().iter().any(|k| k.contains(&a) && k.contains(&c));
        if out != Out::Stored || !both {
            failures.push(format!("[{}] {out:?}; asked for the object with its anchor: {both}", node.name));
        }
    }
    report(failures);
}

// ---- a commit that deletes and creates (ADR-0208 with ADR-0209) -----------------

/// The set deletes marked anchor `b` and creates `a/kid`; its first pass finds the anchor `a` unheld.
fn delete_b_create_below_a(fx: &Fx) -> String {
    fx.anchor(&fx.p("a"));
    fx.anchor(&fx.p("b"));
    format!("delat {}\nsetat {} k v", fx.p("b"), fx.p("a/kid"))
}

/// What one committed delete of anchor `gone` and one committed creation of `born` leave.
fn committed_once(fx: &Fx, gone: &str, born: &str) -> Result<(), String> {
    let seen = (
        (fx.exists(gone), fx.exists(born), fx.tombstone(gone), fx.tombstone_writes(gone)),
        (fx.events(gone, "onDelete"), fx.delete_hooks.load(Ordering::SeqCst)),
        (fx.created_events(born), fx.hooks.load(Ordering::SeqCst)),
    );
    let want = ((false, true, true, 1), (1, 1), (1, 1));
    if seen != want {
        return Err(format!(
            "((deleted stored, created stored, tombstone, tombstone writes), (onDelete events, hooks), \
             (onCreate events, hooks)) = {seen:?}, wanted {want:?}"
        ));
    }
    Ok(())
}

/// What a refused set leaves: `kept` stored, `unborn` not, and no trace of the delete.
fn nothing_happened(fx: &Fx, kept: &str, unborn: &str) -> Result<(), String> {
    let seen = (
        (fx.exists(kept), fx.exists(unborn), fx.tombstone(kept), fx.tombstone_writes(kept)),
        (fx.events(kept, "onDelete"), fx.delete_hooks.load(Ordering::SeqCst)),
        (fx.created_events(unborn), fx.hooks.load(Ordering::SeqCst)),
    );
    let want = ((true, false, false, 0), (0, 0), (0, 0));
    if seen != want {
        return Err(format!(
            "((kept stored, unborn stored, tombstone, tombstone writes), (onDelete events, hooks), \
             (onCreate events, hooks)) = {seen:?}, wanted {want:?}"
        ));
    }
    Ok(())
}

#[test]
fn an_atomic_set_with_a_delete_and_a_create_takes_two_passes_and_commits_once() {
    each_node(ATOMIC, |fx| {
        let (a, b, c) = (fx.p("a"), fx.p("b"), fx.p("a/kid"));
        let ops = delete_b_create_below_a(fx);
        fx.tap.clear();
        let out = fx.invoke(&fx.p("drv"), &ops);
        if out != Out::Stored {
            return Err(format!("the set: {out:?}"));
        }
        // The hooks here write nothing, so these are the commit's two acquisitions.
        let asked = fx.tap.asked();
        let s = crate::registry::shared_lock_key(&b);
        let want = vec![vec![s.clone(), c.clone(), b.clone()], vec![s, c.clone(), b.clone(), a.clone()]];
        if asked != want {
            return Err(format!("lock requests: {asked:?}, wanted {want:?}"));
        }
        committed_once(fx, &b, &c)
    });
}

#[test]
fn an_anchor_moving_during_a_set_with_a_delete_refuses_it_and_deletes_nothing() {
    each_node(ATOMIC, |fx| {
        let (a, b, c) = (fx.p("a"), fx.p("b"), fx.p("a/kid"));
        let ops = delete_b_create_below_a(fx);
        let (drv, gone) = (fx.p("drv"), a.clone());
        let (out, ran) = write_with_between(
            fx,
            &c,
            &a,
            move |fx| {
                assert_eq!(fx.delete(&gone), Out::Stored, "hook delete");
                // The delete of `a` above ran its own onDelete hook, which is not the set's.
                fx.delete_hooks.store(0, Ordering::SeqCst);
            },
            |fx| fx.invoke(&drv, &ops),
        );
        if !ran {
            return Err(NEVER_ASKED.into());
        }
        lost(&out, &fx.root)?;
        nothing_happened(fx, &b, &c)
    });
}

/// The same loss through the real locks: the set waits for the anchor behind its data-plane delete.
#[test]
fn a_set_with_a_delete_behind_its_anchors_delete_is_refused_and_deletes_nothing() {
    each_node(ATOMIC, |fx| {
        let (a, b, c) = (fx.p("a"), fx.p("b"), fx.p("a/kid"));
        let ops = delete_b_create_below_a(fx);
        let drv = fx.p("drv");
        let r = delete_first(fx, fx, &a, move |fx| fx.invoke(&drv, &ops));
        if r.delete != Out::Stored || !r.held {
            return Err(format!("the delete: {:?}; the set asked for the anchor: {}", r.delete, r.held));
        }
        lost(&r.write, &fx.root)?;
        // The one hook run is the data-plane delete's own.
        fx.delete_hooks.fetch_sub(1, Ordering::SeqCst);
        nothing_happened(fx, &b, &c)
    });
}

/// The other order: the set holds the anchor while it stores, so the anchor's delete waits and then finds
/// the creation.
#[test]
fn a_set_with_a_delete_holding_the_anchor_refuses_its_delete() {
    each_node(ATOMIC, |fx| {
        let (a, b, c) = (fx.p("a"), fx.p("b"), fx.p("a/kid"));
        let ops = delete_b_create_below_a(fx);
        let drv = fx.p("drv");
        let r = write_first(fx, fx, &c, &a, move |fx| fx.invoke(&drv, &ops));
        check_write_first(fx, &r, &a, &c)?;
        committed_once(fx, &b, &c)
    });
}

/// ADR-0199 D2 with ADR-0208: the creation would take its policy from the anchor the set removes.
#[test]
fn an_atomic_set_deleting_an_anchor_and_creating_below_it_is_refused_as_governing_anchor() {
    each_node(ATOMIC, |fx| {
        let (a, c) = (fx.p("a"), fx.p("a/kid"));
        fx.anchor(&a);
        fx.tap.clear();
        let out = fx.invoke_raw(&fx.p("drv"), &format!("delat {a}\nsetat {c} k v"));
        // A native frame's own commit refusal reaches its caller as the guest's error.
        if !matches!(&out, Err(InvokeError::Guest { code, .. }) if code == "governing-anchor") {
            return Err(format!("wanted governing-anchor, got {out:?}"));
        }
        // Refused on the first pass: the anchor is one of the set's own keys, taken once.
        let asked = fx.tap.asked();
        if asked != vec![vec![crate::registry::shared_lock_key(&a), a.clone(), c.clone()]] {
            return Err(format!("lock requests: {asked:?}"));
        }
        nothing_happened(fx, &a, &c)
    });
}

/// The nearer anchor survives, so the set holds it shared beside its own keys, the deleted anchor above
/// among them.
#[test]
fn an_atomic_set_deleting_an_anchor_above_the_creations_own_anchor_commits() {
    each_node(ATOMIC, |fx| {
        let (a, n, c) = (fx.p("a"), fx.p("a/n"), fx.p("a/n/kid"));
        fx.anchor(&a);
        fx.anchor(&n);
        // Creating `n` ran the onCreate hook of its depth.
        fx.hooks.store(0, Ordering::SeqCst);
        fx.tap.clear();
        let out = fx.invoke(&fx.p("drv"), &format!("delat {a}\nsetat {c} k v"));
        if out != Out::Stored {
            return Err(format!("the set: {out:?}"));
        }
        let asked = fx.tap.asked();
        let s = crate::registry::shared_lock_key(&a);
        let want = vec![vec![s.clone(), a.clone(), c.clone()], vec![s, a.clone(), c.clone(), n.clone()]];
        if asked != want {
            return Err(format!("lock requests: {asked:?}, wanted {want:?}"));
        }
        committed_once(fx, &a, &c)
    });
}

/// A binary value's removal never creates an object, so it takes no anchor lock.
#[test]
fn control_removing_a_binary_value_below_an_anchor_takes_no_anchor_lock() {
    for cfg in [CFG, ATOMIC] {
        each_node(cfg, |fx| {
            let (a, c, free) = (fx.p("a"), fx.p("a/kid"), fx.p("a/other"));
            fx.anchor(&a);
            let put = fx.create(Kind::Binary, &c);
            if put != Out::Stored {
                return Err(format!("setup: {put:?}"));
            }
            for (path, want) in [(&c, "stored"), (&free, "not-found")] {
                fx.tap.clear();
                let out = fx.invoke(&fx.p("drv"), &format!("rmbat {path}"));
                if out.code() != want || fx.tap.ever_asked(&a) || fx.exists(&free) {
                    return Err(format!("{path}: {out:?}, lock requests: {:?}", fx.tap.asked()));
                }
            }
            if fx.st.store.get_attrs(&c).expect("read").contains_key("$blob") {
                return Err("the binary value is still stored".into());
            }
            Ok(())
        });
    }
}

// ---- what takes no anchor lock ------------------------------------------------

/// The requests `write` made of the coordinator are for `object` alone.
fn only(fx: &Fx, object: &str, write: impl FnOnce(&Fx) -> Out) -> Result<(), String> {
    fx.tap.clear();
    let out = write(fx);
    let asked = fx.tap.asked();
    if out != Out::Stored || asked != vec![vec![object.to_string()]] {
        return Err(format!("{out:?}, lock requests: {asked:?}"));
    }
    Ok(())
}

#[test]
fn control_an_update_and_a_creation_with_its_own_policy_take_no_anchor_lock() {
    each_node(CFG, |fx| {
        let (a, c, own) = (fx.p("a"), fx.p("a/kid"), fx.p("a/own"));
        fx.anchor(&a);
        fx.must_put(&c, r#"{"k":"v"}"#);
        only(fx, &c, |fx| fx.put(&c, r#"{"k":"w"}"#)).map_err(|e| format!("update: {e}"))?;
        only(fx, &own, |fx| fx.put(&own, &format!(r#"{{"$policy":{OWNER_ONLY}}}"#)))
            .map_err(|e| format!("own policy: {e}"))
    });
}

#[test]
fn control_a_creation_with_no_anchor_above_takes_one_pass() {
    each_node(CFG, |fx| {
        let c = fx.p("plain/kid");
        // The ancestor-creation guard is off here, so the missing parents take no lock.
        let before = fx.fault.get_attrs_log().len();
        only(fx, &c, |fx| fx.put(&c, r#"{"k":"v"}"#))?;
        let reads = fx.fault.get_attrs_log()[before..].iter().filter(|p| **p == c).count();
        // Three reads for one pass; a second pass reads it again.
        if reads > 3 {
            return Err(format!("the object was read {reads} times"));
        }
        Ok(())
    });
}

#[test]
fn control_without_policy_inheritance_a_creation_takes_no_anchor_lock() {
    each_node(Cfg { inherit: false, ..CFG }, |fx| {
        let (a, c) = (fx.p("a"), fx.p("a/kid"));
        fx.anchor(&a);
        only(fx, &c, |fx| fx.put(&c, r#"{"k":"v"}"#))
    });
}

#[test]
fn control_a_refused_caller_never_reaches_the_anchors_lock() {
    each_node(CFG, |fx| {
        let (a, c) = (fx.p("a"), fx.p("a/kid"));
        fx.anchor(&a);
        fx.tap.clear();
        let json = fx.answer(fx.http("PUT", &c, Some(&fx.bob), "application/json", r#"{"k":"v"}"#));
        let binary = fx.answer(fx.http("PUT", &c, Some(&fx.bob), "application/octet-stream", "bytes"));
        if json.code() != "not-found" || binary.code() != "not-found" {
            return Err(format!("setup: bob is refused, got {json:?} and {binary:?}"));
        }
        if fx.tap.ever_asked(&a) || fx.exists(&c) {
            return Err(format!("lock requests: {:?}", fx.tap.asked()));
        }
        Ok(())
    });
}

// ---- two processes over one directory, and two PostgreSQL nodes ----------------

/// Two executors over one data directory, as an isolating parent and its worker: separate
/// `FsStore`s, so separate index caches, and file locks.
pub(crate) struct Pair {
    pub(crate) parent: Arc<Fx>,
    pub(crate) worker: Arc<Fx>,
    parent_fs: Arc<crate::store::FsStore>,
    _dir: tempfile::TempDir,
}

pub(crate) fn isolated_pair(cfg: Cfg) -> Pair {
    use crate::coordinator::FileLockCoordinator;
    use crate::store::FsStore;
    let dir = tempfile::tempdir().expect("tempdir");
    let open = || Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).expect("open FsStore"));
    let parent_fs = open();
    let worker_fs = open();
    let parent_locks = Arc::new(FileLockCoordinator::open_server(dir.path(), parent_fs.clone()).expect("parent locks"));
    let worker_locks = Arc::new(FileLockCoordinator::open_worker(dir.path(), worker_fs.clone()).expect("worker locks"));
    // Both share the stripe seed, so one choice holds for both.
    let (chan, root) = (Chan::new(), distinct_root(parent_locks.as_ref(), &tag()));
    let parent = Fx::on(parent_fs.clone(), parent_locks, cfg, root.clone(), chan.clone(), true);
    let worker = Fx::on(worker_fs, worker_locks, cfg, root, chan, false);
    Pair { parent, worker, parent_fs, _dir: dir }
}

/// List through the parent, so its index cache is warm when the worker writes.
pub(crate) fn warm(pair: &Pair) {
    let _ = pair.parent_fs.list_objects().expect("warm the index");
}

/// No two writes overlap here: the worker's creation is over before the delete starts, and only the
/// parent's cached index hides it.
#[test]
fn the_delete_walk_sees_an_object_a_live_worker_created() {
    let pair = isolated_pair(CFG);
    let (a, c) = (pair.parent.p("a"), pair.parent.p("a/kid"));
    pair.parent.anchor(&a);
    warm(&pair);
    assert_eq!(pair.worker.create(Kind::SetAt, &c), Out::Stored, "the worker's creation");
    assert!(
        !pair.parent_fs.list_objects().expect("list").contains(&c),
        "fixture: the parent's cached index does not show the worker's object"
    );
    let r = pair.parent.delete(&a);
    assert_eq!(
        (r.code(), pair.parent.exists(&a), pair.parent.anon(&c)),
        ("governing-anchor", true, StatusCode::NOT_FOUND),
        "(delete, anchor stored, anonymous GET of the governed object)"
    );
}

/// A verb's delete runs the same walk as `DELETE`, so it too reads past the cached index.
#[test]
fn a_verbs_delete_walk_sees_an_object_a_live_worker_created() {
    let mut failures = Vec::new();
    for cfg in [CFG, ATOMIC] {
        let pair = isolated_pair(cfg);
        let (a, c) = (pair.parent.p("a"), pair.parent.p("a/kid"));
        pair.parent.anchor(&a);
        warm(&pair);
        assert_eq!(pair.worker.create(Kind::SetAt, &c), Out::Stored, "the worker's creation");
        assert!(
            !pair.parent_fs.list_objects().expect("list").contains(&c),
            "fixture: the parent's cached index does not show the worker's object"
        );
        let out = pair.parent.invoke(&pair.parent.p("drv"), &format!("delat {a}"));
        if (out.code(), pair.parent.exists(&a)) != ("governing-anchor", true) {
            failures.push(format!("[atomic {}] {out:?}, anchor stored: {}", cfg.atomic, pair.parent.exists(&a)));
        }
    }
    report(failures);
}

#[test]
fn a_workers_creation_and_the_parents_delete_take_turns() {
    let mut failures = Vec::new();
    for (name, case) in [("creation first", creation_holds_first as Case), ("delete first", delete_holds_first)] {
        let pair = isolated_pair(CFG);
        pair.parent.anchor(&pair.parent.p("a"));
        warm(&pair);
        if let Err(e) = case(&pair.worker, &pair.parent, Kind::SetAt) {
            failures.push(format!("[isolation/{name}] {e}"));
        }
    }
    report(failures);
}

/// The isolating pair again, the worker committing a delete and a creation together (ADR-0208 with ADR-0209).
#[test]
fn a_workers_set_with_a_delete_and_a_create_takes_turns_with_the_parents_delete() {
    let mut failures = Vec::new();
    for delete_wins in [false, true] {
        let pair = isolated_pair(ATOMIC);
        let (parent, worker) = (&pair.parent, &pair.worker);
        let (a, b, c) = (parent.p("a"), parent.p("b"), parent.p("a/kid"));
        let ops = delete_b_create_below_a(parent);
        let drv = worker.p("drv");
        warm(&pair);
        let result = if delete_wins {
            let r = delete_first(worker, parent, &a, move |fx| fx.invoke(&drv, &ops));
            if r.delete != Out::Stored {
                Err(format!("the delete: {:?}", r.delete))
            } else {
                lost(&r.write, &worker.root).and_then(|()| nothing_happened(worker, &b, &c))
            }
        } else {
            let out = worker.invoke(&drv, &ops);
            let refused = parent.delete(&a);
            if out != Out::Stored || refused.code() != "governing-anchor" {
                Err(format!("the set: {out:?}; the parent's delete: {refused:?}"))
            } else {
                committed_once(worker, &b, &c)
            }
        };
        if let Err(e) = result {
            failures.push(format!("[isolation/delete first {delete_wins}] {e}"));
        }
    }
    report(failures);
}

#[cfg(feature = "postgres")]
#[test]
fn a_creation_on_one_node_and_a_delete_on_another_take_turns() {
    use crate::pg::test_support as ts;
    let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|u| !u.is_empty()) else {
        assert!(
            std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
            "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
        );
        eprintln!("SKIP the two-node case: RESTACT_DATABASE_URL unset");
        return;
    };
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    let mut budget = ts::reserve(2 * ts::POOLS_WEIGHT);
    let one = ts::connect_in(budget.split(ts::POOLS_WEIGHT), &url).expect("node one");
    let two = ts::connect_in(budget, &url).expect("node two");
    let prefix = tag();
    let mut failures = Vec::new();
    for (i, (name, case)) in
        [("creation first", creation_holds_first as Case), ("delete first", delete_holds_first)].into_iter().enumerate()
    {
        let (chan, root) = (Chan::new(), format!("{prefix}x{i}"));
        let first = Fx::on(one.store.clone(), one.coordinator.clone(), CFG, root.clone(), chan.clone(), true);
        let second = Fx::on(two.store.clone(), two.coordinator.clone(), CFG, root, chan, false);
        first.anchor(&first.p("a"));
        if let Err(e) = case(&first, &second, Kind::Json) {
            failures.push(format!("[two nodes/{name}] {e}"));
        }
    }
    let (_, left) = ts::remove_tagged(&ts::node_of(&one), &prefix, &[]).expect("remove the test's rows");
    assert_eq!(left, 0, "rows under {prefix:?} outlive the test");
    report(failures);
}
