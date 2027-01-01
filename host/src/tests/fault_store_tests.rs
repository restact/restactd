//! Test-only fault-injecting [`Store`] (restact#205): delegates everything to an
//! inner store, except that `get_attrs` returns `Err` for any path armed with
//! [`FaultStore::fail_get_attrs`]. Models a transient PostgreSQL pool or
//! connection error on one record (`pg/store.rs` `get_attrs` -> `to_io`) without
//! corrupting anything on disk.
//!
//! [`FaultStore::fail_query`] additionally makes `Store::query` return `Err` (a failed
//! page fetch inside the listing / `obj.query` loop), until `heal()`.
//!
//! `injected()` counts the errors actually returned, so a test asserts the fault
//! FIRED (a later rename or reroute breaks it loudly instead of passing vacuously).

use std::collections::{BTreeSet, HashSet};
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::store::{Attrs, LeftOut};
use crate::store::{
    Cursor, DeploymentRecord, GrantPatch, GrantRecord, PageKey, Query, QueryRow, RegistrationRecord, SecretRotation,
    Store, Want,
};

/// A one-shot rendezvous for [`FaultStore::park_next_put_deployment`]: the parked
/// `put_deployment` flags `reached` and waits for `release`.
pub(crate) struct Park {
    state: Mutex<(bool, bool)>,
    cv: std::sync::Condvar,
}

impl Park {
    /// Block until the parked write has arrived (true) or `timeout` passed (false).
    pub(crate) fn wait_reached(&self, timeout: std::time::Duration) -> bool {
        let g = self.state.lock().unwrap();
        let (g, _) = self.cv.wait_timeout_while(g, timeout, |s| !s.0).unwrap();
        g.0
    }
    /// Let the parked write proceed to the inner store.
    pub(crate) fn release(&self) {
        self.state.lock().unwrap().1 = true;
        self.cv.notify_all();
    }
}

type QueryHook = (usize, Box<dyn FnOnce() + Send>);

type ReadRecord = (&'static str, String, std::thread::ThreadId);

/// A one-shot hook for [`FaultStore::after_next_get_attrs`].
type AfterGet = Box<dyn FnOnce() + Send>;

/// A write that has not landed yet: the row, and the row it may replace where it names one.
type LateWrite = (crate::store::Attrs, Option<crate::store::Attrs>);

/// One `load_rows` as the store underneath answered it.
pub(crate) struct Loaded {
    /// The names asked for; `None` is every member.
    pub names: Option<BTreeSet<String>>,
    pub subject: Option<String>,
    /// Each row's path and the names it holds a value for, beside the `$` members.
    pub built: Vec<(String, Vec<String>)>,
}

/// Which members a load that names them moves into `left_out`, as a store is free to.
#[derive(Default)]
struct Leaving {
    unasked: bool,
    asked: Option<String>,
    moved: usize,
}

impl Leaving {
    fn apply(&mut self, rows: &mut [QueryRow], names: &BTreeSet<String>, subject: Option<&str>) {
        let named = subject.filter(|s| *s != "anonymous");
        let who = crate::auth::Principal { subject: named.map(str::to_string), ..Default::default() };
        for row in rows {
            let mut kept = Attrs::clone(&row.attrs);
            let mut left = row.left_out.0.clone();
            kept.retain(|name, value| {
                let asked = names.contains(name) || name.starts_with('$');
                let take = (self.unasked && !asked) || (asked && self.asked.as_ref() == Some(name));
                if take {
                    let names_them = !crate::policy::naming(&who, std::iter::once((name, &*value))).is_empty();
                    left.insert(name.clone(), names_them);
                    self.moved += 1;
                }
                !take
            });
            row.attrs = kept.into();
            row.left_out = LeftOut(left);
        }
    }
}

/// A route, the reads of it to let pass, and what then runs once.
type BeforeRead = (String, usize, Box<dyn FnOnce() + Send>);

pub(crate) struct FaultStore {
    inner: Arc<dyn Store>,
    /// `(route, skip, hook)`: the hook runs before the `deployment(route)` read after `skip` more.
    before_deployment: Mutex<Option<BeforeRead>>,
    leaving: Mutex<Leaving>,
    loads: Mutex<Vec<Loaded>>,
    park: Mutex<Option<Arc<Park>>>,
    park_get: Mutex<Option<(String, Arc<Park>)>>,
    park_put_attrs: Mutex<Option<(String, Arc<Park>)>>,
    park_delete_attrs: Mutex<Option<(String, Arc<Park>)>>,
    park_delete_deployment: Mutex<Option<(String, Arc<Park>)>>,
    park_after_delete: Mutex<Option<(String, Arc<Park>)>>,
    fail_delete_attrs: Mutex<HashSet<String>>,
    /// `(n, seen)`: the `n`th (1-based) `delete_deployment` from now errors, once.
    fail_nth_delete_deployment: Mutex<Option<(usize, usize)>>,
    failed_route: Mutex<Option<String>>,
    fail: Mutex<HashSet<String>>,
    /// `(path, n, seen)`: the `n`th (1-based) `get_attrs(path)` errors, every other read succeeds.
    fail_nth: Mutex<Option<(String, usize, usize)>>,
    injected: AtomicUsize,
    fail_query: std::sync::atomic::AtomicBool,
    fail_count: std::sync::atomic::AtomicBool,
    /// Every `owner_object_count` call, faulted ones included.
    count_reads: AtomicUsize,
    /// Every `probe_foreign_descendant` call.
    probes: AtomicUsize,
    fail_probe: std::sync::atomic::AtomicBool,
    probe_delay: Mutex<Option<std::time::Duration>>,
    park_probe: Mutex<Option<Arc<Park>>>,
    timeout_query: std::sync::atomic::AtomicBool,
    empty_query: std::sync::atomic::AtomicBool,
    fail_create_registration: std::sync::atomic::AtomicBool,
    fail_list: std::sync::atomic::AtomicBool,
    blob_reads: AtomicUsize,
    after_snapshot: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    snapshots_hooked: AtomicUsize,
    after_blob: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    before_wipe: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// `(skip, hook)`: the hook runs before the query after `skip` more queries have passed.
    before_query: Mutex<Option<QueryHook>>,
    after_page_keys: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    before_load: Mutex<Option<QueryHook>>,
    /// Runs once, after the next `load_rows` has its rows, before it returns.
    after_load: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    load_log: Mutex<Vec<usize>>,
    fail_page_keys: std::sync::atomic::AtomicBool,
    fail_load: std::sync::atomic::AtomicBool,
    timeout_load: std::sync::atomic::AtomicBool,
    fail_put_deployment: std::sync::atomic::AtomicBool,
    fail_put_attrs: Mutex<HashSet<String>>,
    lose_put_attrs: Mutex<Option<String>>,
    refuse_put_attrs: Mutex<Option<String>>,
    late_put_attrs: Mutex<Option<(String, Option<LateWrite>)>>,
    force_probe_bound: std::sync::atomic::AtomicBool,
    fail_blob: Mutex<HashSet<String>>,
    fail_put_blob: Mutex<HashSet<String>>,
    hide_blob: Mutex<HashSet<String>>,
    corrupt_blob: Mutex<HashSet<String>>,
    replaced_blob: Mutex<std::collections::HashMap<String, Vec<u8>>>,
    fail_routes: std::sync::atomic::AtomicBool,
    fail_deployments: std::sync::atomic::AtomicBool,
    fail_wipe: std::sync::atomic::AtomicBool,
    /// Every armed fault panics (a blocking task that dies) instead of returning `Err`.
    panic_faults: std::sync::atomic::AtomicBool,
    fail_delete_registration: std::sync::atomic::AtomicBool,
    fail_registrations: std::sync::atomic::AtomicBool,
    fail_grant: std::sync::atomic::AtomicBool,
    fail_checkpoint: std::sync::atomic::AtomicBool,
    on_deployment_read: Mutex<Option<(String, std::sync::mpsc::Sender<()>)>>,
    route_scans: AtomicUsize,
    deployment_reads: AtomicUsize,
    declaration_visits: AtomicUsize,
    park_routes: Mutex<Option<Arc<Park>>>,
    fail_deployment_reads: Mutex<HashSet<String>>,
    /// Every `get_attrs` path in call order, faulted reads included.
    get_log: Mutex<Vec<String>>,
    /// Every `put_attrs` path in call order, faulted writes included.
    put_log: Mutex<Vec<String>>,
    /// `(op, path, thread)` of every `get_attrs` and `query` while recording is on.
    reads: Mutex<Option<Vec<ReadRecord>>>,
    park_children: Mutex<Option<Arc<Park>>>,
    list_calls: AtomicUsize,
    children_calls: AtomicUsize,
    query_calls: AtomicUsize,
    /// The next `get_attrs(path)` panics (a read task that dies), once.
    panic_get: Mutex<Option<String>>,
    /// `(path, hook)`: the hook runs once, right after the next `get_attrs(path)` has read, before it returns.
    after_get: Mutex<Option<(String, AfterGet)>>,
    /// Runs on every `get_attrs`, on the calling thread, before it reads.
    each_get: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl FaultStore {
    pub(crate) fn fail_object_count(&self) {
        self.fail_count.store(true, Ordering::SeqCst);
    }
    pub(crate) fn object_count_reads(&self) -> usize {
        self.count_reads.load(Ordering::SeqCst)
    }
    pub(crate) fn new(inner: Arc<dyn Store>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            leaving: Mutex::new(Leaving::default()),
            loads: Mutex::new(Vec::new()),
            park: Mutex::new(None),
            park_get: Mutex::new(None),
            park_put_attrs: Mutex::new(None),
            park_delete_attrs: Mutex::new(None),
            park_delete_deployment: Mutex::new(None),
            park_after_delete: Mutex::new(None),
            fail_delete_attrs: Mutex::new(HashSet::new()),
            fail_nth_delete_deployment: Mutex::new(None),
            failed_route: Mutex::new(None),
            fail: Mutex::new(HashSet::new()),
            fail_nth: Mutex::new(None),
            injected: AtomicUsize::new(0),
            fail_query: std::sync::atomic::AtomicBool::new(false),
            fail_count: std::sync::atomic::AtomicBool::new(false),
            count_reads: AtomicUsize::new(0),
            probes: AtomicUsize::new(0),
            fail_probe: std::sync::atomic::AtomicBool::new(false),
            probe_delay: Mutex::new(None),
            park_probe: Mutex::new(None),
            timeout_query: std::sync::atomic::AtomicBool::new(false),
            empty_query: std::sync::atomic::AtomicBool::new(false),
            fail_create_registration: std::sync::atomic::AtomicBool::new(false),
            fail_list: std::sync::atomic::AtomicBool::new(false),
            blob_reads: AtomicUsize::new(0),
            after_snapshot: Mutex::new(None),
            snapshots_hooked: AtomicUsize::new(0),
            after_blob: Mutex::new(None),
            after_load: Mutex::new(None),
            before_wipe: Mutex::new(None),
            before_query: Mutex::new(None),
            after_page_keys: Mutex::new(None),
            before_load: Mutex::new(None),
            load_log: Mutex::new(Vec::new()),
            fail_page_keys: std::sync::atomic::AtomicBool::new(false),
            fail_load: std::sync::atomic::AtomicBool::new(false),
            timeout_load: std::sync::atomic::AtomicBool::new(false),
            fail_put_deployment: std::sync::atomic::AtomicBool::new(false),
            fail_put_attrs: Mutex::new(HashSet::new()),
            lose_put_attrs: Mutex::new(None),
            refuse_put_attrs: Mutex::new(None),
            late_put_attrs: Mutex::new(None),
            force_probe_bound: std::sync::atomic::AtomicBool::new(false),
            fail_blob: Mutex::new(HashSet::new()),
            fail_put_blob: Mutex::new(HashSet::new()),
            hide_blob: Mutex::new(HashSet::new()),
            corrupt_blob: Mutex::new(HashSet::new()),
            replaced_blob: Mutex::new(Default::default()),
            fail_routes: std::sync::atomic::AtomicBool::new(false),
            fail_deployments: std::sync::atomic::AtomicBool::new(false),
            fail_wipe: std::sync::atomic::AtomicBool::new(false),
            on_deployment_read: Mutex::new(None),
            route_scans: AtomicUsize::new(0),
            deployment_reads: AtomicUsize::new(0),
            declaration_visits: AtomicUsize::new(0),
            park_routes: Mutex::new(None),
            fail_deployment_reads: Mutex::new(HashSet::new()),
            get_log: Mutex::new(Vec::new()),
            put_log: Mutex::new(Vec::new()),
            reads: Mutex::new(None),
            park_children: Mutex::new(None),
            list_calls: AtomicUsize::new(0),
            children_calls: AtomicUsize::new(0),
            query_calls: AtomicUsize::new(0),
            panic_get: Mutex::new(None),
            after_get: Mutex::new(None),
            before_deployment: Mutex::new(None),
            each_get: Mutex::new(None),
            panic_faults: std::sync::atomic::AtomicBool::new(false),
            fail_delete_registration: std::sync::atomic::AtomicBool::new(false),
            fail_registrations: std::sync::atomic::AtomicBool::new(false),
            fail_grant: std::sync::atomic::AtomicBool::new(false),
            fail_checkpoint: std::sync::atomic::AtomicBool::new(false),
        })
    }
    /// Arm (restact#1167): the next `deployment(route)` read of exactly `route` signals the receiver
    /// (after the read), proving a code path ran.
    pub(crate) fn signal_on_deployment_read(&self, route: &str) -> std::sync::mpsc::Receiver<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        *self.on_deployment_read.lock().unwrap() = Some((route.to_string(), tx));
        rx
    }
    /// Arm a one-shot hook that runs before the `deployment(route)` read after `skip` more of them.
    pub(crate) fn before_deployment_read(&self, route: &str, skip: usize, f: Box<dyn FnOnce() + Send>) {
        *self.before_deployment.lock().unwrap() = Some((route.to_string(), skip, f));
    }
    /// Arm (restact#1168): `deployment_routes` now returns `Err` (counted by `injected()`).
    pub(crate) fn fail_deployment_routes(&self) {
        self.fail_routes.store(true, Ordering::SeqCst);
    }
    /// How many `deployment_routes` scans / `deployment` reads reached this store (restact#1197).
    pub(crate) fn route_scans(&self) -> usize {
        self.route_scans.load(Ordering::SeqCst)
    }
    pub(crate) fn deployment_reads(&self) -> usize {
        self.deployment_reads.load(Ordering::SeqCst)
    }
    /// How many `visit_declarations` calls reached this store.
    pub(crate) fn declaration_visits(&self) -> usize {
        self.declaration_visits.load(Ordering::SeqCst)
    }
    /// Arm (restact#1197): the NEXT `deployment_routes` call parks until the handle is released (30 s backstop).
    pub(crate) fn park_next_deployment_routes(&self) -> Arc<Park> {
        let p = Arc::new(Park { state: Mutex::new((false, false)), cv: std::sync::Condvar::new() });
        *self.park_routes.lock().unwrap() = Some(p.clone());
        p
    }
    /// Arm: `deployments()` (the whole list) now returns `Err`, counted by `injected()`, until `heal()`.
    pub(crate) fn fail_deployments(&self) {
        self.fail_deployments.store(true, Ordering::SeqCst);
    }
    /// Arm: `wipe_all()` now returns `Err` before touching the inner store (counted by `injected()`), until `heal()`.
    pub(crate) fn fail_wipe(&self) {
        self.fail_wipe.store(true, Ordering::SeqCst);
    }
    /// Arm: every `probe_foreign_descendant` now returns `Err`.
    pub(crate) fn fail_probe(&self) {
        self.fail_probe.store(true, Ordering::SeqCst);
    }
    /// Arm (restact#1202): `deployment(route)` now returns `Err` (counted by `injected()`).
    pub(crate) fn fail_deployment_read(&self, route: &str) {
        self.fail_deployment_reads.lock().unwrap().insert(route.to_string());
    }
    /// Arm: `get_attrs(path)` now returns `Err`.
    pub(crate) fn fail_get_attrs(&self, path: &str) {
        self.fail.lock().unwrap().insert(path.to_string());
    }
    /// Arm a ONE-SHOT hook that runs on the reading thread after the next `get_attrs(path)` has read its answer,
    /// so a test can change the world between a caller's read and what it does next.
    pub(crate) fn after_next_get_attrs(&self, path: &str, f: AfterGet) {
        *self.after_get.lock().unwrap() = Some((path.to_string(), f));
    }
    /// Run `f` on every `get_attrs` until replaced; `None` removes it.
    pub(crate) fn on_each_get_attrs(&self, f: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.each_get.lock().unwrap() = f;
    }
    /// Arm a ONE-SHOT panic: the next `get_attrs(path)` panics instead of answering.
    pub(crate) fn panic_next_get_attrs(&self, path: &str) {
        *self.panic_get.lock().unwrap() = Some(path.to_string());
    }
    /// Arm a ONE-SHOT fault: the `n`th (1-based, counted from now) `get_attrs(path)` returns `Err`;
    /// the reads before and after it succeed (a flapping connection, not a dead one).
    pub(crate) fn fail_get_attrs_nth(&self, path: &str, n: usize) {
        *self.fail_nth.lock().unwrap() = Some((path.to_string(), n, 0));
    }
    /// Arm: `put_data_blob(sha)` now returns `Err`.
    pub(crate) fn fail_put_data_blob(&self, sha: &str) {
        self.fail_put_blob.lock().unwrap().insert(sha.to_string());
    }
    /// Arm (restact#999): `get_blob(sha)` now returns `Err` (a transient read error on the bytes).
    pub(crate) fn fail_get_blob(&self, sha: &str) {
        self.fail_blob.lock().unwrap().insert(sha.to_string());
    }
    /// Arm (restact#999): `get_blob(sha)` now returns `Ok(None)` although a `$blob` ref names it
    /// (a dangling reference: damaged data, or a blob collected early).
    pub(crate) fn hide_blob(&self, sha: &str) {
        self.hide_blob.lock().unwrap().insert(sha.to_string());
    }
    /// Arm: `get_blob(sha)` now returns the integrity error a blob whose stored bytes fail verification gets.
    pub(crate) fn corrupt_get_blob(&self, sha: &str) {
        self.corrupt_blob.lock().unwrap().insert(sha.to_string());
    }
    /// Arm: `get_blob(sha)` now returns `bytes`, as a store that does not check the content address would.
    pub(crate) fn replace_blob(&self, sha: &str, bytes: Vec<u8>) {
        self.replaced_blob.lock().unwrap().insert(sha.to_string(), bytes);
    }
    /// Arm: `list_objects` and `object_children` now return `Err` (a failed key listing; counted by `injected()`).
    pub(crate) fn fail_list_objects(&self) {
        self.fail_list.store(true, Ordering::SeqCst);
    }
    /// Arm: `create_registration` now returns `Err` (counted by `injected()`).
    pub(crate) fn fail_create_registration(&self) {
        self.fail_create_registration.store(true, Ordering::SeqCst);
    }
    /// Arm: `Store::query` now returns `Err`.
    pub(crate) fn fail_query(&self) {
        self.fail_query.store(true, Ordering::SeqCst);
    }
    /// Arm: `query` returns `Err` of kind `TimedOut`, as a store does when the read's deadline passes.
    pub(crate) fn time_out_queries(&self) {
        self.timeout_query.store(true, Ordering::SeqCst);
    }
    /// Run `f` once, after the next `page_keys` has answered and before its rows are loaded.
    pub(crate) fn after_page_keys(&self, f: Box<dyn FnOnce() + Send>) {
        *self.after_page_keys.lock().unwrap() = Some(f);
    }
    /// Run `f` once, as `before_query_after` does, on a later `load_rows`.
    pub(crate) fn before_load(&self, skip: usize, f: Box<dyn FnOnce() + Send>) {
        *self.before_load.lock().unwrap() = Some((skip, f));
    }
    /// Leave out every member a load did not ask for.
    pub(crate) fn leave_out_unasked(&self) {
        self.leaving.lock().unwrap().unasked = true;
    }
    /// Leave out `name` even from a load that asked for it.
    pub(crate) fn leave_out_asked(&self, name: &str) {
        self.leaving.lock().unwrap().asked = Some(name.to_string());
    }
    /// How many values have been left out on purpose.
    pub(crate) fn left_out_count(&self) -> usize {
        self.leaving.lock().unwrap().moved
    }
    /// What each `load_rows` since the last call asked for and built.
    pub(crate) fn take_loads(&self) -> Vec<Loaded> {
        std::mem::take(&mut *self.loads.lock().unwrap())
    }
    /// How many paths each `load_rows` was asked for, in call order.
    pub(crate) fn load_log(&self) -> Vec<usize> {
        self.load_log.lock().unwrap().clone()
    }
    /// Arm: `page_keys` returns `Err`.
    pub(crate) fn fail_page_keys(&self) {
        self.fail_page_keys.store(true, Ordering::SeqCst);
    }
    /// Arm: `load_rows` returns `Err` of kind `TimedOut`.
    pub(crate) fn time_out_loads(&self) {
        self.timeout_load.store(true, Ordering::SeqCst);
    }
    /// Arm: `load_rows` returns `Err`.
    pub(crate) fn fail_load(&self) {
        self.fail_load.store(true, Ordering::SeqCst);
    }
    /// While `on`, `query` answers an empty, complete page: what a scan sees of rows written after it ran.
    pub(crate) fn empty_queries(&self, on: bool) {
        self.empty_query.store(on, Ordering::SeqCst);
    }
    /// Arm: `put_attrs` / `put_attrs_batch` touching `path` now return `Err` (counted by `injected()`).
    pub(crate) fn fail_put_attrs(&self, path: &str) {
        self.fail_put_attrs.lock().unwrap().insert(path.to_string());
    }
    /// Arm: the NEXT `put_attrs(path)` is stored and still returns `Err`, as a write whose answer was lost does.
    pub(crate) fn lose_next_put_attrs(&self, path: &str) {
        *self.lose_put_attrs.lock().unwrap() = Some(path.to_string());
    }
    /// Arm: the store refuses the NEXT `put_attrs(path)` for its owner's quota.
    pub(crate) fn refuse_next_put_attrs(&self, path: &str) {
        *self.refuse_put_attrs.lock().unwrap() = Some(path.to_string());
    }
    /// Arm: the NEXT `put_attrs(path)` returns `Err` and lands only at [`land_late_put_attrs`](Self::land_late_put_attrs), as a
    /// statement that outlives its connection does.
    pub(crate) fn delay_next_put_attrs(&self, path: &str) {
        *self.late_put_attrs.lock().unwrap() = Some((path.to_string(), None));
    }
    /// Whether it still took effect.
    pub(crate) fn land_late_put_attrs(&self) -> bool {
        let late = self.late_put_attrs.lock().unwrap().take();
        let Some((path, Some((attrs, read)))) = late else { panic!("no late write to land") };
        self.put_inner(&path, &attrs, read.as_ref()).expect("the store works again")
    }
    fn put_inner(
        &self,
        path: &str,
        attrs: &crate::store::Attrs,
        read: Option<&crate::store::Attrs>,
    ) -> io::Result<bool> {
        match read {
            Some(read) => self.inner.put_attrs_if(path, attrs, read),
            None => self.inner.put_attrs(path, attrs).map(|()| true),
        }
    }
    fn put_faulted(&self, p: &str, a: &crate::store::Attrs, read: Option<&crate::store::Attrs>) -> io::Result<bool> {
        self.put_log.lock().unwrap().push(p.to_string());
        if self.fail_put_attrs.lock().unwrap().contains(p) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected put_attrs failure"));
        }
        if self.refuse_put_attrs.lock().unwrap().take_if(|path| path == p).is_some() {
            self.injected.fetch_add(1, Ordering::SeqCst);
            return Err(crate::store::object_quota_error("the injected owner"));
        }
        if let Some((_, late @ None)) = self.late_put_attrs.lock().unwrap().as_mut().filter(|(path, _)| path == p) {
            *late = Some((a.clone(), read.cloned()));
            self.injected.fetch_add(1, Ordering::SeqCst);
            return Err(io::Error::other("injected late put_attrs"));
        }
        Self::park_if(&self.park_put_attrs, |path| path == p);
        let lost = self.lose_put_attrs.lock().unwrap().take_if(|path| path == p).is_some();
        let applied = self.put_inner(p, a, read)?;
        if lost {
            self.injected.fetch_add(1, Ordering::SeqCst);
            return Err(io::Error::other("injected lost put_attrs answer"));
        }
        Ok(applied)
    }
    /// Arm: `probe_foreign_descendant` now answers `BoundReached` (the check limit).
    pub(crate) fn force_probe_bound(&self) {
        self.force_probe_bound.store(true, Ordering::SeqCst);
    }
    /// How many ancestor-guard probes reached the store.
    pub(crate) fn probes(&self) -> usize {
        self.probes.load(Ordering::SeqCst)
    }
    /// Arm: every `probe_foreign_descendant` waits `by` before it reads.
    pub(crate) fn delay_probe(&self, by: std::time::Duration) {
        *self.probe_delay.lock().unwrap() = Some(by);
    }
    /// Arm: the NEXT `probe_foreign_descendant` parks before it reads, until the returned handle is released
    /// (30 s backstop).
    pub(crate) fn park_next_probe(&self) -> Arc<Park> {
        let p = Arc::new(Park { state: Mutex::new((false, false)), cv: std::sync::Condvar::new() });
        *self.park_probe.lock().unwrap() = Some(p.clone());
        p
    }
    /// Arm: `put_deployment` now returns `Err`.
    pub(crate) fn fail_put_deployment(&self) {
        self.fail_put_deployment.store(true, Ordering::SeqCst);
    }
    /// Arm: the NEXT `put_deployment` parks before it reaches the inner store, until the
    /// returned handle is released (a 30 s backstop stops a broken test hanging). Models a
    /// verb-property write that has resolved its verb and not yet saved it.
    pub(crate) fn park_next_put_deployment(&self) -> Arc<Park> {
        let p = Arc::new(Park { state: Mutex::new((false, false)), cv: std::sync::Condvar::new() });
        *self.park.lock().unwrap() = Some(p.clone());
        p
    }
    /// Arm: the NEXT `get_attrs(path)` parks before it reads, until the returned handle is
    /// released (30 s backstop). A verb that reads `path` mid-run is thereby held inside its
    /// invocation, after its snapshot load and before its commit.
    pub(crate) fn park_next_get_attrs(&self, path: &str) -> Arc<Park> {
        let p = Arc::new(Park { state: Mutex::new((false, false)), cv: std::sync::Condvar::new() });
        *self.park_get.lock().unwrap() = Some((path.to_string(), p.clone()));
        p
    }
    /// Arm: the NEXT `put_attrs` or `put_attrs_owner_move`, or `put_attrs_batch` or `put_delete_batch` writing
    /// `path`, parks before it
    /// reaches the inner store, until the returned handle is released (30 s backstop).
    pub(crate) fn park_next_put_attrs(&self, path: &str) -> Arc<Park> {
        let p = Arc::new(Park { state: Mutex::new((false, false)), cv: std::sync::Condvar::new() });
        *self.park_put_attrs.lock().unwrap() = Some((path.to_string(), p.clone()));
        p
    }
    /// As [`park_next_put_attrs`](Self::park_next_put_attrs), for `delete_attrs(path)`.
    pub(crate) fn park_next_delete_attrs(&self, path: &str) -> Arc<Park> {
        let p = Arc::new(Park { state: Mutex::new((false, false)), cv: std::sync::Condvar::new() });
        *self.park_delete_attrs.lock().unwrap() = Some((path.to_string(), p.clone()));
        p
    }
    /// As [`park_next_put_deployment`](Self::park_next_put_deployment), for `delete_deployment`.
    pub(crate) fn park_next_delete_deployment(&self) -> Arc<Park> {
        let p = Arc::new(Park { state: Mutex::new((false, false)), cv: std::sync::Condvar::new() });
        *self.park_delete_deployment.lock().unwrap() = Some((String::new(), p.clone()));
        p
    }
    /// As [`park_next_delete_attrs`](Self::park_next_delete_attrs), but after the inner store has removed the row.
    pub(crate) fn park_after_next_delete_attrs(&self, path: &str) -> Arc<Park> {
        let p = Arc::new(Park { state: Mutex::new((false, false)), cv: std::sync::Condvar::new() });
        *self.park_after_delete.lock().unwrap() = Some((path.to_string(), p.clone()));
        p
    }
    /// Arm: `delete_attrs(path)` now returns `Err` (counted by `injected()`), until `heal()`.
    pub(crate) fn fail_delete_attrs(&self, path: &str) {
        self.fail_delete_attrs.lock().unwrap().insert(path.to_string());
    }
    /// Arm a ONE-SHOT fault: the `n`th (1-based) `delete_deployment` from now returns `Err` (counted by `injected()`).
    pub(crate) fn fail_delete_deployment_nth(&self, n: usize) {
        *self.fail_nth_delete_deployment.lock().unwrap() = Some((n, 0));
    }
    /// The route whose removal the armed `delete_deployment` fault refused.
    pub(crate) fn failed_delete_route(&self) -> Option<String> {
        self.failed_route.lock().unwrap().clone()
    }
    /// Arm: the NEXT `object_children` call parks before it reaches the inner store, until the returned
    /// handle is released (30 s backstop).
    pub(crate) fn park_next_object_children(&self) -> Arc<Park> {
        let p = Arc::new(Park { state: Mutex::new((false, false)), cv: std::sync::Condvar::new() });
        *self.park_children.lock().unwrap() = Some(p.clone());
        p
    }
    /// Disarm every path, `query` and `put_deployment`.
    pub(crate) fn heal(&self) {
        self.fail.lock().unwrap().clear();
        *self.fail_nth.lock().unwrap() = None;
        self.fail_delete_attrs.lock().unwrap().clear();
        *self.fail_nth_delete_deployment.lock().unwrap() = None;
        self.fail_query.store(false, Ordering::SeqCst);
        self.timeout_query.store(false, Ordering::SeqCst);
        self.timeout_load.store(false, Ordering::SeqCst);
        self.fail_list.store(false, Ordering::SeqCst);
        self.fail_put_deployment.store(false, Ordering::SeqCst);
        self.fail_create_registration.store(false, Ordering::SeqCst);
        self.fail_delete_registration.store(false, Ordering::SeqCst);
        self.fail_registrations.store(false, Ordering::SeqCst);
        self.fail_routes.store(false, Ordering::SeqCst);
        self.fail_deployments.store(false, Ordering::SeqCst);
        self.fail_wipe.store(false, Ordering::SeqCst);
        self.fail_probe.store(false, Ordering::SeqCst);
        self.fail_page_keys.store(false, Ordering::SeqCst);
        self.fail_deployment_reads.lock().unwrap().clear();
        self.fail_put_attrs.lock().unwrap().clear();
        self.fail_blob.lock().unwrap().clear();
        self.fail_put_blob.lock().unwrap().clear();
        self.hide_blob.lock().unwrap().clear();
        self.corrupt_blob.lock().unwrap().clear();
        self.replaced_blob.lock().unwrap().clear();
    }
    /// How many `get_blob` calls reached this store (ADR-0126: a refused script-frame read
    /// must make none).
    pub(crate) fn blob_reads(&self) -> usize {
        self.blob_reads.load(Ordering::SeqCst)
    }
    /// Arm a one-shot hook that runs right AFTER the next `deployments()` snapshot is read and
    /// BEFORE it is returned: it models a deploy on this node committing between a reconcile's
    /// snapshot and the reconcile's use of it.
    pub(crate) fn after_next_deployments_snapshot(&self, f: Box<dyn FnOnce() + Send>) {
        *self.after_snapshot.lock().unwrap() = Some(f);
    }
    /// How many times the armed snapshot hook actually ran.
    pub(crate) fn snapshot_hooks_run(&self) -> usize {
        self.snapshots_hooked.load(Ordering::SeqCst)
    }
    /// Arm a one-shot hook that runs at the start of the next `wipe_all`.
    pub(crate) fn before_next_wipe(&self, f: Box<dyn FnOnce() + Send>) {
        *self.before_wipe.lock().unwrap() = Some(f);
    }
    /// Arm a one-shot hook that runs inside the query that follows `skip` others, before it reads.
    pub(crate) fn before_query_after(&self, skip: usize, f: Box<dyn FnOnce() + Send>) {
        *self.before_query.lock().unwrap() = Some((skip, f));
    }
    pub(crate) fn after_next_load(&self, f: Box<dyn FnOnce() + Send>) {
        *self.after_load.lock().unwrap() = Some(f);
    }
    pub(crate) fn after_next_get_blob(&self, f: Box<dyn FnOnce() + Send>) {
        *self.after_blob.lock().unwrap() = Some(f);
    }
    /// Every `get_attrs` path in call order, faulted reads included.
    pub(crate) fn get_attrs_log(&self) -> Vec<String> {
        self.get_log.lock().unwrap().clone()
    }
    /// Every `put_attrs` path in call order, faulted writes included.
    pub(crate) fn put_attrs_log(&self) -> Vec<String> {
        self.put_log.lock().unwrap().clone()
    }
    /// How many `list_objects`, `object_children` and `query` calls reached this store, faulted ones included.
    pub(crate) fn list_objects_calls(&self) -> usize {
        self.list_calls.load(Ordering::SeqCst)
    }
    pub(crate) fn object_children_calls(&self) -> usize {
        self.children_calls.load(Ordering::SeqCst)
    }
    pub(crate) fn query_calls(&self) -> usize {
        self.query_calls.load(Ordering::SeqCst)
    }
    /// Start (and clear) recording which thread each `get_attrs` and `query` runs on.
    pub(crate) fn record_reads(&self) {
        *self.reads.lock().unwrap() = Some(Vec::new());
    }
    /// The reads recorded since [`FaultStore::record_reads`], as `(op, path, thread)`.
    pub(crate) fn recorded_reads(&self) -> Vec<(&'static str, String, std::thread::ThreadId)> {
        self.reads.lock().unwrap().clone().unwrap_or_default()
    }
    fn note_read(&self, op: &'static str, path: &str) {
        if let Some(v) = self.reads.lock().unwrap().as_mut() {
            v.push((op, path.to_string(), std::thread::current().id()));
        }
    }
    /// Arm: from now on every armed fault panics instead of returning `Err`, so the blocking task that
    /// hit it dies with a panic message a client must never see. `injected()` still counts it.
    pub(crate) fn panic_on_faults(&self) {
        self.panic_faults.store(true, Ordering::SeqCst);
    }
    /// Arm: `delete_registration` now fails (counted by `injected()`).
    pub(crate) fn fail_delete_registration(&self) {
        self.fail_delete_registration.store(true, Ordering::SeqCst);
    }
    /// Arm: `registrations` now fails (counted by `injected()`).
    pub(crate) fn fail_registrations(&self) {
        self.fail_registrations.store(true, Ordering::SeqCst);
    }
    /// Arm: `grant` now fails (counted by `injected()`).
    pub(crate) fn fail_grant(&self) {
        self.fail_grant.store(true, Ordering::SeqCst);
    }
    /// Arm: `checkpoint` now fails (counted by `injected()`).
    pub(crate) fn fail_checkpoint(&self) {
        self.fail_checkpoint.store(true, Ordering::SeqCst);
    }
    fn trip(&self) {
        if self.panic_faults.load(Ordering::SeqCst) {
            panic!("INJECTED-PANIC-SECRET store fault");
        }
    }
    /// Park here if `slot` is armed for a path `is` accepts, until released (30 s backstop).
    fn park_if(slot: &Mutex<Option<(String, Arc<Park>)>>, is: impl Fn(&str) -> bool) {
        let parked = {
            let mut g = slot.lock().unwrap();
            if g.as_ref().is_some_and(|(path, _)| is(path)) {
                g.take().map(|(_, k)| k)
            } else {
                None
            }
        };
        if let Some(k) = parked {
            let mut g = k.state.lock().unwrap();
            g.0 = true;
            k.cv.notify_all();
            let _ = k.cv.wait_timeout_while(g, std::time::Duration::from_secs(30), |s| !s.1).unwrap();
        }
    }
    /// How many `get_attrs` errors were actually injected.
    pub(crate) fn injected(&self) -> usize {
        self.injected.load(Ordering::SeqCst)
    }
    /// What every store query meets: the count, the one-shot hook and the armed faults. `true` answers empty.
    fn query_gate(&self) -> io::Result<bool> {
        self.query_calls.fetch_add(1, Ordering::SeqCst);
        self.note_read("query", "");
        let hook = {
            let mut g = self.before_query.lock().unwrap();
            match g.take() {
                Some((0, f)) => Some(f),
                Some((n, f)) => {
                    *g = Some((n - 1, f));
                    None
                }
                None => None,
            }
        };
        if let Some(f) = hook {
            f();
        }
        if self.fail_query.load(Ordering::SeqCst) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected query failure"));
        }
        if self.timeout_query.load(Ordering::SeqCst) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            return Err(io::Error::new(io::ErrorKind::TimedOut, "injected query deadline"));
        }
        Ok(self.empty_query.load(Ordering::SeqCst))
    }
}

impl FaultStore {
    /// What runs before a read of `p`: the log, the hooks and the injected faults.
    fn before_get(&self, p: &str) -> io::Result<()> {
        self.get_log.lock().unwrap().push(p.to_string());
        self.note_read("get_attrs", p);
        let each = self.each_get.lock().unwrap().clone();
        if let Some(f) = each {
            f();
        }
        if self.panic_get.lock().unwrap().as_deref() == Some(p) {
            *self.panic_get.lock().unwrap() = None;
            panic!("injected get_attrs panic");
        }
        let parked = {
            let mut g = self.park_get.lock().unwrap();
            if g.as_ref().is_some_and(|(path, _)| path == p) {
                g.take().map(|(_, k)| k)
            } else {
                None
            }
        };
        if let Some(k) = parked {
            let mut g = k.state.lock().unwrap();
            g.0 = true;
            k.cv.notify_all();
            let _ = k.cv.wait_timeout_while(g, std::time::Duration::from_secs(30), |s| !s.1).unwrap();
        }
        if self.fail.lock().unwrap().contains(p) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected transient get_attrs failure"));
        }
        {
            let mut g = self.fail_nth.lock().unwrap();
            if let Some((path, n, seen)) = g.as_mut() {
                if path == p {
                    *seen += 1;
                    if *seen == *n {
                        drop(g.take());
                        self.injected.fetch_add(1, Ordering::SeqCst);
                        self.trip();
                        return Err(io::Error::other("injected one-shot get_attrs failure"));
                    }
                }
            }
        }
        Ok(())
    }

    /// The one-shot hook after a read of `p`.
    fn got(&self, p: &str) {
        let hook = {
            let mut g = self.after_get.lock().unwrap();
            if g.as_ref().is_some_and(|(path, _)| path == p) {
                g.take().map(|(_, f)| f)
            } else {
                None
            }
        };
        if let Some(f) = hook {
            f();
        }
    }
}

impl Store for FaultStore {
    fn get_attrs(&self, p: &str) -> io::Result<crate::store::Attrs> {
        self.before_get(p)?;
        let r = self.inner.get_attrs(p);
        self.got(p);
        r
    }
    fn reads_pairs_whole(&self) -> bool {
        self.inner.reads_pairs_whole()
    }
    fn get_attrs_pair(&self, first: &str, second: &str) -> io::Result<(crate::store::Attrs, crate::store::Attrs)> {
        if !self.inner.reads_pairs_whole() {
            return Ok((self.get_attrs(first)?, self.get_attrs(second)?));
        }
        self.before_get(first)?;
        self.before_get(second)?;
        let r = self.inner.get_attrs_pair(first, second);
        self.got(first);
        self.got(second);
        r
    }
    fn put_blob(&self, a: &str, b: &[u8]) -> io::Result<()> {
        self.inner.put_blob(a, b)
    }
    fn put_data_blob(&self, a: &str, b: &[u8], pin: &crate::store::BlobPin) -> io::Result<()> {
        if self.fail_put_blob.lock().unwrap().contains(a) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            return Err(io::Error::other("injected put_data_blob failure"));
        }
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
        self.blob_reads.fetch_add(1, Ordering::SeqCst);
        if self.fail_blob.lock().unwrap().contains(a) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected transient get_blob failure"));
        }
        if self.corrupt_blob.lock().unwrap().contains(a) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(crate::store::blob_integrity_error(format!("blob {a} failed content-address verification")));
        }
        if self.hide_blob.lock().unwrap().contains(a) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Ok(crate::store::BlobRead::Missing);
        }
        if let Some(b) = self.replaced_blob.lock().unwrap().get(a) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            return Ok(crate::store::BlobRead::Found(b.clone()));
        }
        let r = self.inner.get_blob_bounded(a, max);
        let hook = self.after_blob.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        r
    }
    fn put_deployment(&self, r: &DeploymentRecord) -> io::Result<()> {
        let parked = self.park.lock().unwrap().take();
        if let Some(p) = parked {
            let mut g = p.state.lock().unwrap();
            g.0 = true;
            p.cv.notify_all();
            let _ = p.cv.wait_timeout_while(g, std::time::Duration::from_secs(30), |s| !s.1).unwrap();
        }
        if self.fail_put_deployment.load(Ordering::SeqCst) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected put_deployment failure"));
        }
        self.inner.put_deployment(r)
    }
    fn deployments(&self) -> io::Result<Vec<DeploymentRecord>> {
        if self.fail_deployments.load(Ordering::SeqCst) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected deployments list failure"));
        }
        let snap = self.inner.deployments()?;
        let hook = self.after_snapshot.lock().unwrap().take();
        if let Some(f) = hook {
            self.snapshots_hooked.fetch_add(1, Ordering::SeqCst);
            f();
        }
        Ok(snap)
    }
    fn deployment(&self, route: &str) -> io::Result<Option<DeploymentRecord>> {
        self.deployment_reads.fetch_add(1, Ordering::SeqCst);
        let hook = {
            let mut armed = self.before_deployment.lock().unwrap();
            match armed.as_mut() {
                Some((at, skip, _)) if at == route && *skip > 0 => {
                    *skip -= 1;
                    None
                }
                Some((at, _, _)) if at == route => armed.take().map(|(_, _, f)| f),
                _ => None,
            }
        };
        if let Some(f) = hook {
            f();
        }
        if self.fail_deployment_reads.lock().unwrap().contains(route) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected deployment read failure"));
        }
        // Same path as the trait default (filter `deployments()`), so the snapshot hook still fires on a single-route read.
        let r = self.deployments().map(|v| v.into_iter().find(|d| d.route == route));
        let mut armed = self.on_deployment_read.lock().unwrap();
        if armed.as_ref().is_some_and(|(k, _)| k == route) {
            if let Some((_, tx)) = armed.take() {
                let _ = tx.send(());
            }
        }
        r
    }
    fn deployment_routes(&self, prefix: &str, verb: Option<&str>) -> io::Result<Vec<String>> {
        self.route_scans.fetch_add(1, Ordering::SeqCst);
        let parked = self.park_routes.lock().unwrap().take();
        if let Some(k) = parked {
            let mut g = k.state.lock().unwrap();
            g.0 = true;
            k.cv.notify_all();
            let _ = k.cv.wait_timeout_while(g, std::time::Duration::from_secs(30), |s| !s.1).unwrap();
        }
        if self.fail_routes.load(Ordering::SeqCst) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected deployment_routes failure"));
        }
        self.inner.deployment_routes(prefix, verb)
    }
    fn visit_declarations(
        &self,
        prefixes: &[String],
        keep: &dyn Fn(&str) -> bool,
        visit: &mut dyn FnMut(crate::store::StoredDeclarations),
    ) -> io::Result<()> {
        self.declaration_visits.fetch_add(1, Ordering::SeqCst);
        // PostgreSQL has its own override, which reads past the methods faulted here, so their faults are asked too.
        let pg = self.inner.backend_tag() == "pg";
        let faulted = (prefixes.is_empty() && self.fail_deployments.load(Ordering::SeqCst))
            || (pg
                && (self.fail_routes.load(Ordering::SeqCst)
                    || self.fail_deployment_reads.lock().unwrap().iter().any(|r| {
                        (prefixes.is_empty() || prefixes.iter().any(|p| r.starts_with(p.as_str()))) && keep(r)
                    })));
        if faulted {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected visit_declarations failure"));
        }
        if pg {
            return self.inner.visit_declarations(prefixes, keep, visit);
        }
        // The trait default, through this store's own methods, so their counts and faults apply.
        let mut routes = Vec::new();
        if prefixes.is_empty() {
            routes.extend(self.deployments_where(keep)?.into_iter().map(|r| r.route));
        }
        for prefix in prefixes {
            routes.extend(self.deployment_routes(prefix, None)?);
        }
        routes.retain(|r| keep(r));
        for route in routes {
            if let Some(rec) = self.deployment(&route)? {
                visit(rec.into());
            }
        }
        Ok(())
    }
    fn delete_deployment(&self, r: &str) -> io::Result<()> {
        Self::park_if(&self.park_delete_deployment, |_| true);
        let refuse = {
            let mut g = self.fail_nth_delete_deployment.lock().unwrap();
            let hit = g.as_mut().is_some_and(|(n, seen)| {
                *seen += 1;
                seen == n
            });
            if hit {
                *g = None;
            }
            hit
        };
        if refuse {
            *self.failed_route.lock().unwrap() = Some(r.to_string());
            self.injected.fetch_add(1, Ordering::SeqCst);
            return Err(io::Error::other("injected delete_deployment failure"));
        }
        self.inner.delete_deployment(r)
    }
    fn label(&self) -> &'static str {
        self.inner.label()
    }
    fn backend_tag(&self) -> &'static str {
        self.inner.backend_tag()
    }
    fn put_attrs(&self, p: &str, a: &crate::store::Attrs) -> io::Result<()> {
        self.put_faulted(p, a, None).map(drop)
    }
    fn put_attrs_if(&self, p: &str, a: &crate::store::Attrs, read: &crate::store::Attrs) -> io::Result<bool> {
        self.put_faulted(p, a, Some(read))
    }
    fn put_attrs_batch(&self, w: &[(String, crate::store::Attrs)]) -> io::Result<()> {
        if w.iter().any(|(p, _)| self.fail_put_attrs.lock().unwrap().contains(p)) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected put_attrs_batch failure"));
        }
        Self::park_if(&self.park_put_attrs, |path| w.iter().any(|(p, _)| p == path));
        self.inner.put_attrs_batch(w)
    }
    fn put_delete_batch(&self, w: &[(String, crate::store::Attrs)], d: &[String]) -> io::Result<()> {
        if w.iter().any(|(p, _)| self.fail_put_attrs.lock().unwrap().contains(p)) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected put_delete_batch failure"));
        }
        Self::park_if(&self.park_put_attrs, |path| w.iter().any(|(p, _)| p == path));
        // The `delete_attrs` faults and parks also apply to a batch that deletes the path.
        Self::park_if(&self.park_delete_attrs, |path| d.iter().any(|p| p == path));
        if d.iter().any(|p| self.fail_delete_attrs.lock().unwrap().contains(p)) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected put_delete_batch failure"));
        }
        let r = self.inner.put_delete_batch(w, d);
        Self::park_if(&self.park_after_delete, |path| d.iter().any(|p| p == path));
        r
    }
    fn delete_attrs(&self, p: &str) -> io::Result<()> {
        Self::park_if(&self.park_delete_attrs, |path| path == p);
        if self.fail_delete_attrs.lock().unwrap().contains(p) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected delete_attrs failure"));
        }
        let r = self.inner.delete_attrs(p);
        Self::park_if(&self.park_after_delete, |path| path == p);
        r
    }
    fn object_cap(&self) -> Option<u64> {
        self.inner.object_cap()
    }
    fn owner_object_count(&self, o: &str) -> std::io::Result<u64> {
        self.count_reads.fetch_add(1, Ordering::SeqCst);
        if self.fail_count.load(Ordering::SeqCst) {
            return Err(io::Error::other("injected count fault"));
        }
        self.inner.owner_object_count(o)
    }
    fn storage_cap(&self) -> Option<u64> {
        self.inner.storage_cap()
    }
    fn owner_stored_bytes(&self, o: &str) -> std::io::Result<u64> {
        self.inner.owner_stored_bytes(o)
    }
    fn put_attrs_owner_move(&self, p: &str, a: &crate::store::Attrs) -> std::io::Result<()> {
        if self.fail_put_attrs.lock().unwrap().contains(p) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected put_attrs failure"));
        }
        Self::park_if(&self.park_put_attrs, |path| path == p);
        self.inner.put_attrs_owner_move(p, a)
    }
    fn recount_owner_objects(&self) -> std::io::Result<()> {
        self.inner.recount_owner_objects()
    }
    fn list_objects(&self) -> io::Result<Vec<String>> {
        self.list_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_list.load(Ordering::SeqCst) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected list_objects failure"));
        }
        self.inner.list_objects()
    }
    fn object_children(
        &self,
        parent: &str,
        after: Option<&str>,
        limit: usize,
    ) -> std::io::Result<(Vec<String>, Option<String>)> {
        self.children_calls.fetch_add(1, Ordering::SeqCst);
        let parked = self.park_children.lock().unwrap().take();
        if let Some(k) = parked {
            let mut g = k.state.lock().unwrap();
            g.0 = true;
            k.cv.notify_all();
            let _ = k.cv.wait_timeout_while(g, std::time::Duration::from_secs(30), |s| !s.1).unwrap();
        }
        if self.fail_list.load(Ordering::SeqCst) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected object_children failure"));
        }
        self.inner.object_children(parent, after, limit)
    }
    fn probe_foreign_descendant(
        &self,
        prefix: &str,
        owner: Option<&str>,
        bound: usize,
    ) -> std::io::Result<crate::store::Probe> {
        self.probes.fetch_add(1, Ordering::SeqCst);
        let parked = self.park_probe.lock().unwrap().take();
        if let Some(k) = parked {
            let mut g = k.state.lock().unwrap();
            g.0 = true;
            k.cv.notify_all();
            let _ = k.cv.wait_timeout_while(g, std::time::Duration::from_secs(30), |s| !s.1).unwrap();
        }
        let delay = *self.probe_delay.lock().unwrap();
        if let Some(by) = delay {
            std::thread::sleep(by);
        }
        if self.fail_probe.load(Ordering::SeqCst) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(std::io::Error::other("injected probe failure"));
        }
        if self.force_probe_bound.load(Ordering::SeqCst) {
            return Ok(crate::store::Probe::BoundReached);
        }
        self.inner.probe_foreign_descendant(prefix, owner, bound)
    }
    fn note_foreign_write(&self) {
        self.inner.note_foreign_write()
    }
    fn ordered_query_scans_prefix(&self) -> bool {
        self.inner.ordered_query_scans_prefix()
    }
    fn query(&self, q: &Query) -> io::Result<(Vec<QueryRow>, Option<Cursor>)> {
        if self.query_gate()? {
            return Ok((Vec::new(), None));
        }
        self.inner.query(q)
    }
    fn page_keys(&self, q: &Query) -> io::Result<(Vec<PageKey>, Option<Cursor>)> {
        if self.query_gate()? {
            return Ok((Vec::new(), None));
        }
        if self.fail_page_keys.load(Ordering::SeqCst) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected page_keys failure"));
        }
        let answer = self.inner.page_keys(q)?;
        let hook = self.after_page_keys.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        Ok(answer)
    }
    fn load_rows(
        &self,
        paths: &[String],
        want: Want<'_>,
        max_bytes: usize,
        deadline: Option<std::time::Instant>,
    ) -> io::Result<(Vec<QueryRow>, usize)> {
        let hook = {
            let mut g = self.before_load.lock().unwrap();
            match g.take() {
                Some((0, f)) => Some(f),
                Some((n, f)) => {
                    *g = Some((n - 1, f));
                    None
                }
                None => None,
            }
        };
        if let Some(f) = hook {
            f();
        }
        self.load_log.lock().unwrap().push(paths.len());
        if self.timeout_load.load(Ordering::SeqCst) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            return Err(io::Error::new(io::ErrorKind::TimedOut, "injected load deadline"));
        }
        if self.fail_load.load(Ordering::SeqCst) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected load_rows failure"));
        }
        // Each record is read through `get_attrs`, so its log, faults and holds see every row a load takes.
        let through_get = |p: &str| Ok(Some(self.get_attrs(p)?).filter(|a| !a.is_empty()).map(Into::into));
        let (mut rows, covered) = match want {
            Want::All => crate::store::load_by_path(paths, max_bytes, deadline, through_get)?,
            // The inner store says what `want` builds and how far that reaches.
            Want::Only { .. } => {
                // Walked as a whole load is, so faults, holds and the deadline act between the same rows.
                let (_, readable) = crate::store::load_by_path(paths, usize::MAX, deadline, through_get)?;
                self.inner.load_rows(&paths[..readable], want, max_bytes, deadline)?
            }
        };
        let (names, subject) = match want {
            Want::All => (None, None),
            Want::Only { names, subject } => (Some(names.clone()), subject.map(str::to_string)),
        };
        let built = |r: &QueryRow| (r.path.clone(), r.attrs.keys().filter(|k| !k.starts_with('$')).cloned().collect());
        let loaded = Loaded { names: names.clone(), subject: subject.clone(), built: rows.iter().map(built).collect() };
        self.loads.lock().unwrap().push(loaded);
        if let Some(names) = &names {
            self.leaving.lock().unwrap().apply(&mut rows, names, subject.as_deref());
        }
        let hook = self.after_load.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        Ok((rows, covered))
    }
    fn put_registration(&self, r: &RegistrationRecord) -> io::Result<()> {
        self.inner.put_registration(r)
    }
    fn create_registration(&self, r: &RegistrationRecord, cap: usize) -> io::Result<bool> {
        if self.fail_create_registration.load(Ordering::SeqCst) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected create_registration failure"));
        }
        self.inner.create_registration(r, cap)
    }
    fn registrations(&self) -> io::Result<Vec<RegistrationRecord>> {
        if self.fail_registrations.load(Ordering::SeqCst) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected registrations failure"));
        }
        self.inner.registrations()
    }
    fn registration_present_shared(&self, id: &str) -> io::Result<Option<bool>> {
        self.inner.registration_present_shared(id)
    }
    fn delete_registration(&self, id: &str) -> io::Result<()> {
        if self.fail_delete_registration.load(Ordering::SeqCst) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected delete_registration failure"));
        }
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
    fn grant(&self, id: &str) -> io::Result<Option<GrantRecord>> {
        if self.fail_grant.load(Ordering::SeqCst) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected grant failure"));
        }
        self.inner.grant(id)
    }
    fn grants(&self) -> io::Result<Vec<GrantRecord>> {
        self.inner.grants()
    }
    fn delete_grant(&self, id: &str) -> io::Result<()> {
        self.inner.delete_grant(id)
    }
    fn wipe_all(&self) -> io::Result<()> {
        let hook = self.before_wipe.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        if self.fail_wipe.load(Ordering::SeqCst) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            return Err(io::Error::other("injected wipe failure"));
        }
        self.inner.wipe_all()
    }
    fn page_token_key(&self, fresh: &[u8; 32]) -> std::io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.inner.page_token_key(fresh)
    }
    fn load_page_token_key(&self) -> std::io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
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
        if self.fail_checkpoint.load(Ordering::SeqCst) {
            self.injected.fetch_add(1, Ordering::SeqCst);
            self.trip();
            // `Unsupported` is the kind a backend without checkpoints answers; this store has them, so it stays hidden.
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "injected checkpoint failure under /secret/data-dir",
            ));
        }
        self.inner.checkpoint(dest)
    }
}
