//! What a reset that failed after removing the objects, or before removing any, leaves of the registrations
//! and the event history, and what a create or a sweep that waits for the wipe does. Fs and process isolation;
//! the fault is armed on the store under the host.
//!
//! One filter selects the file: `cargo test -p restactd --lib reset_leftover_tests`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use serde_json::{json, Value};
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::{oneshot, Semaphore};

use crate::events::{Event, EventBus};
use crate::registrations::SweepHook;
use crate::store::{fs_store_root, FsStore, RegistrationRecord, Store, WipeFault};
use crate::tests::reset_readiness_tests::{now, req, word_count, Ids, Spec, World, ENDS};

const INTERVAL: u64 = 3600;
const TOPIC: &str = crate::checkpoint::HOST_CHECKPOINT_TOPIC;

/// A seeded host whose store under the fault wrapper is in hand, to arm a wipe step and to open it again.
struct Rig {
    w: World,
    fs: Arc<FsStore>,
    dir: tempfile::TempDir,
}

impl Rig {
    async fn new(name: &'static str, wc: &[u8]) -> Rig {
        Self::with_log(name, wc, false).await
    }

    /// [`Rig::new`], with the event log on the store when `durable`.
    async fn with_log(name: &'static str, wc: &[u8], durable: bool) -> Rig {
        let dir = tempfile::tempdir().expect("tempdir");
        let fs = Arc::new(FsStore::open(fs_store_root(dir.path())).expect("open FsStore"));
        let isolated = (name == "proc").then(|| dir.path().to_path_buf());
        if isolated.is_some() {
            fs.page_token_key(&[7u8; 32]).expect("page token key");
        }
        let spec = Spec { name, store: fs.clone(), isolated, inherit: false, durable };
        let w = World::host(spec, None, Ids::new(), wc);
        w.seed().await;
        Rig { w, fs, dir }
    }

    /// Run a reset that fails at `step`.
    async fn failed_reset(&self, step: WipeFault) {
        self.fs.fail_next_wipe_at(step);
        let r = tokio::time::timeout(ENDS, self.w.reset()).await.expect("the reset ends").expect("reset task");
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "[{}] reset: {}", self.w.name, r.text);
        assert!(!self.fs.wipe_fault_pending(), "[{}] the armed step was reached", self.w.name);
    }

    /// Register through HTTP and answer the id.
    async fn register(&self, collection: &str, mut body: Value) -> String {
        body["target"] = format!("{}:open", self.w.path()).into();
        let r = now(
            &self.w.st,
            req("POST", format!("/act/{collection}"), &self.w.owner).body("application/json", body.to_string()),
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] register: {}", self.w.name, r.text);
        let id = serde_json::from_str::<Value>(&r.text).expect("json")["id"].as_str().expect("id").to_string();
        assert!(self.live(&id) && self.stored(&id).is_some(), "[{}] control: registered", self.w.name);
        id
    }

    async fn schedule(&self) -> String {
        self.register("schedules", json!({"intervalSeconds": INTERVAL})).await
    }

    fn live(&self, id: &str) -> bool {
        self.w.st.regs.snapshot().contains_key(id)
    }

    fn stored(&self, id: &str) -> Option<RegistrationRecord> {
        self.fs.registrations().expect("registrations").into_iter().find(|r| r.id == id)
    }

    /// The first instant at which the schedule is due.
    fn due(&self, id: &str) -> u64 {
        self.w.st.regs.snapshot().get(id).map_or(u64::MAX / 2, |r| r.last_fired_unix + INTERVAL)
    }

    /// One sweep at `at`, then wait for what it enqueued.
    async fn sweep(&self, at: u64) -> usize {
        let fired = tokio::time::timeout(ENDS, crate::registrations::fire_due_schedules(&self.w.st, at))
            .await
            .expect("the sweep ends");
        tokio::time::timeout(ENDS, self.w.st.regs.firings_idle()).await.expect("the firings end");
        fired
    }

    /// What still holds `id`: the running host, the store, or the store opened again.
    fn held(&self, id: &str, what: &str, problems: &mut Vec<String>) {
        let name = self.w.name;
        if self.live(id) {
            problems.push(format!("[{name}] the {what} is still live"));
        }
        if self.stored(id).is_some() {
            problems.push(format!("[{name}] the store holds the {what}"));
        }
        let again = FsStore::open(fs_store_root(self.dir.path())).expect("open the store again");
        if again.registrations().expect("registrations").iter().any(|r| r.id == id) {
            problems.push(format!("[{name}] the store opened again holds the {what}"));
        }
    }
}

fn none(problems: Vec<String>) {
    assert!(problems.is_empty(), "after a failed reset:\n{}", problems.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_schedule_is_gone_after_a_reset_that_failed_with_the_objects_removed() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["fs", "proc"] {
        let r = Rig::new(name, &wc).await;
        let id = r.schedule().await;
        let due = r.due(&id);
        r.failed_reset(WipeFault::Removal).await;
        assert!(r.stored(&id).is_none(), "[{name}] precondition: the reset removed the stored row");
        let fired = r.sweep(due).await;
        if fired != 0 {
            problems.push(format!("[{name}] a sweep enqueued {fired} firing(s)"));
        }
        r.held(&id, "schedule", &mut problems);
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_reset_holds_the_schedule_writer_while_it_wipes() {
    let Some(wc) = word_count() else { return };
    let r = Rig::new("fs", &wc).await;
    r.schedule().await;
    let free = Arc::new(Mutex::new(None));
    let (regs, seen) = (r.w.st.regs.clone(), free.clone());
    r.w.fault.before_next_wipe(Box::new(move || {
        *seen.lock().expect("seen") = Some(regs.test_writer_is_free());
    }));
    let a = tokio::time::timeout(ENDS, r.w.reset()).await.expect("the reset ends").expect("reset task");
    assert_eq!(a.status, StatusCode::OK, "reset: {}", a.text);
    let free = *free.lock().expect("seen");
    assert_eq!(free, Some(false), "whether a writer could start while the store was being wiped");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_schedule_stays_after_a_reset_that_removed_no_object() {
    let Some(wc) = word_count() else { return };
    for name in ["fs", "proc"] {
        let r = Rig::new(name, &wc).await;
        let id = r.schedule().await;
        let due = r.due(&id);
        r.failed_reset(WipeFault::SetAside).await;
        let listed = now(&r.w.st, req("GET", "/act/schedules", &r.w.owner)).await;
        assert_eq!(listed.status, StatusCode::OK, "[{name}] list: {}", listed.text);
        assert!(listed.text.contains(&id), "[{name}] listed: {}", listed.text);
        assert_eq!(r.sweep(due).await, 1, "[{name}] due once");
        assert_eq!(r.sweep(due).await, 0, "[{name}] not due twice");
        let row = r.stored(&id).expect("still stored");
        assert_eq!(row.last_fired_unix, due, "[{name}] claimed");
        assert!(row.outcome.last.is_some(), "[{name}] the firing left an outcome");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_subscription_is_gone_after_a_reset_that_failed_with_the_objects_removed() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["fs", "proc"] {
        let r = Rig::new(name, &wc).await;
        // A host topic has no object, so its delivery does not depend on what the reset removed.
        let id = r.register("subscriptions", json!({"topic": TOPIC})).await;
        r.failed_reset(WipeFault::Removal).await;
        assert!(r.stored(&id).is_none(), "[{name}] precondition: the reset removed the stored row");
        let ev = r.w.st.event_bus.publish(TOPIC, "note", "{}");
        let delivered = tokio::time::timeout(ENDS, crate::registrations::deliver_event(&r.w.st, &ev))
            .await
            .expect("the delivery ends");
        tokio::time::timeout(ENDS, r.w.st.regs.firings_idle()).await.expect("the firings end");
        if delivered != 0 {
            problems.push(format!("[{name}] an event on its topic enqueued {delivered} delivery(ies)"));
        }
        r.held(&id, "subscription", &mut problems);
    }
    none(problems);
}

// ---- event history ----------------------------------------------------------------------------------------

/// The retained events of `topic` on `bus`.
fn retained(bus: &EventBus, topic: &str) -> Vec<Event> {
    bus.subscribe(topic, 0).0
}

fn seqs(events: &[Event]) -> Vec<u64> {
    events.iter().map(|e| e.seq).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn event_history_is_cleared_by_a_reset_that_failed_with_the_objects_removed() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["fs", "proc"] {
        let r = Rig::new(name, &wc).await;
        let (bus, topic) = (r.w.st.event_bus.clone(), r.w.path());
        let before = bus.publish(&topic, "note", r#"{"m":"before"}"#);
        let (replay, mut rx) = bus.subscribe(&topic, 0);
        assert!(seqs(&replay).contains(&before.seq), "[{name}] precondition: retained");
        r.failed_reset(WipeFault::Removal).await;
        let left = seqs(&retained(&bus, &topic));
        if !left.is_empty() {
            problems.push(format!("[{name}] the topic still replays {left:?}"));
        }
        let open = rx.try_recv();
        if !matches!(open, Err(TryRecvError::Closed)) {
            problems.push(format!("[{name}] the receiver is not closed: {:?}", open.map(|e| e.seq)));
        }
        let after = bus.publish(&topic, "note", r#"{"m":"after"}"#);
        assert!(after.seq > before.seq, "[{name}] sequence numbers go on: {} then {}", before.seq, after.seq);
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn the_durable_event_log_is_cleared_by_a_reset_that_failed_with_the_objects_removed() {
    let Some(wc) = word_count() else { return };
    let r = Rig::with_log("fs", &wc, true).await;
    let (bus, topic) = (r.w.st.event_bus.clone(), r.w.path());
    let before = bus.publish(&topic, "note", r#"{"m":"before"}"#);
    let reopened = EventBus::with_store(r.fs.clone());
    assert!(seqs(&retained(&reopened, &topic)).contains(&before.seq), "precondition: the log is on the store");
    r.failed_reset(WipeFault::Removal).await;
    let after = bus.publish(&topic, "note", r#"{"m":"after"}"#);
    let again = EventBus::with_store(r.fs.clone());
    assert_eq!(seqs(&retained(&again, &topic)), [after.seq], "what a second bus on the store replays");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn event_history_stays_after_a_reset_that_removed_no_object() {
    let Some(wc) = word_count() else { return };
    for name in ["fs", "proc"] {
        let r = Rig::new(name, &wc).await;
        let (bus, topic) = (r.w.st.event_bus.clone(), r.w.path());
        bus.publish(&topic, "note", r#"{"m":"before"}"#);
        let (replay, mut rx) = bus.subscribe(&topic, 0);
        assert!(!replay.is_empty(), "[{name}] precondition: retained");
        r.failed_reset(WipeFault::SetAside).await;
        assert_eq!(seqs(&retained(&bus, &topic)), seqs(&replay), "[{name}] the same replay");
        let open = rx.try_recv();
        assert!(
            matches!(open, Err(TryRecvError::Empty)),
            "[{name}] the receiver stays open: {:?}",
            open.map(|e| e.seq)
        );
    }
}

// ---- a registry that cannot be read after the failure -----------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn the_registrations_stay_after_a_failed_reset_that_cannot_read_them() {
    let Some(wc) = word_count() else { return };
    for name in ["fs", "proc"] {
        let r = Rig::new(name, &wc).await;
        let schedule = r.schedule().await;
        let due = r.due(&schedule);
        let subscription = r.register("subscriptions", json!({"topic": TOPIC})).await;
        let ev = r.w.st.event_bus.publish(TOPIC, "note", "{}");
        assert_eq!(crate::registrations::deliver_event(&r.w.st, &ev).await, 1, "[{name}] control: delivered");
        tokio::time::timeout(ENDS, r.w.st.regs.firings_idle()).await.expect("the firings end");

        r.w.fault.fail_wipe();
        r.w.fault.fail_registrations();
        let a = tokio::time::timeout(ENDS, r.w.reset()).await.expect("the reset ends").expect("reset task");
        assert_eq!(a.status, StatusCode::INTERNAL_SERVER_ERROR, "[{name}] reset: {}", a.text);
        assert!(r.w.fault.injected() >= 2, "[{name}] the wipe and the read both failed");
        assert!(r.live(&schedule) && r.live(&subscription), "[{name}] both are still live");
        assert!(
            r.w.st.regs.sub_last_fired.lock().expect("fired").contains_key(&subscription),
            "[{name}] the rate-limit memory is kept"
        );

        r.w.fault.heal();
        assert_eq!(r.sweep(due).await, 1, "[{name}] fires once the store is readable");
    }
}

// ---- what waits for the wipe ------------------------------------------------------------------------------

/// Hold what reaches the hook in `slot`: the receiver reports the first arrival, a permit lets it go on.
fn hold(slot: &Mutex<Option<SweepHook>>) -> (oneshot::Receiver<()>, Arc<Semaphore>) {
    let (tx, reached) = oneshot::channel();
    let (tx, release) = (Mutex::new(Some(tx)), Arc::new(Semaphore::new(0)));
    let held = release.clone();
    *slot.lock().expect("slot") = Some(Arc::new(move |_| {
        if let Some(tx) = tx.lock().expect("sender").take() {
            let _ = tx.send(());
        }
        let held = held.clone();
        Box::pin(async move {
            let _ = held.acquire().await;
        })
    }));
    (reached, release)
}

#[derive(Clone, Copy, Debug)]
enum End {
    Success,
    Failed(WipeFault),
    Panic,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_create_overtaken_by_a_reset_is_refused_and_stores_nothing() {
    let Some(wc) = word_count() else { return };
    let ends = [End::Success, End::Failed(WipeFault::Removal), End::Failed(WipeFault::SetAside), End::Panic];
    for name in ["fs", "proc"] {
        for end in ends {
            let r = Rig::new(name, &wc).await;
            let (reached, release) = hold(&r.w.st.regs.create_hook);
            let body = json!({"target": format!("{}:open", r.w.path()), "intervalSeconds": INTERVAL});
            let create = req("POST", "/act/schedules", &r.w.owner).body("application/json", body.to_string());
            let st = r.w.st.clone();
            let creating = tokio::spawn(async move { now(&st, create).await });
            tokio::time::timeout(ENDS, reached).await.expect("the create passes its checks").expect("hook ran");

            // Let the create go on while the wipe holds the writer.
            r.w.fault.before_next_wipe(Box::new(move || {
                release.add_permits(1);
                assert!(!matches!(end, End::Panic), "injected wipe panic");
            }));
            if let End::Failed(step) = end {
                r.fs.fail_next_wipe_at(step);
            }
            let reset = tokio::time::timeout(ENDS, r.w.reset()).await.expect("the reset ends").expect("reset task");
            let ok = matches!(end, End::Success);
            assert_eq!(reset.status == StatusCode::OK, ok, "[{name}] {end:?}: reset: {}", reset.text);

            let a = tokio::time::timeout(ENDS, creating).await.expect("the create ends").expect("create task");
            assert_eq!(a.status, StatusCode::SERVICE_UNAVAILABLE, "[{name}] {end:?}: {}", a.text);
            assert!(a.retry_after && a.text.contains("the host is being reset"), "[{name}] {end:?}: {}", a.text);
            assert!(r.w.st.regs.snapshot().is_empty(), "[{name}] {end:?}: nothing is live");
            assert!(r.fs.registrations().expect("registrations").is_empty(), "[{name}] {end:?}: nothing is stored");
        }
    }
}

/// An owner at the cap is told of the reset too, since the reset removes what filled the cap.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_create_at_its_cap_overtaken_by_a_reset_is_answered_503() {
    let Some(wc) = word_count() else { return };
    for name in ["fs", "proc"] {
        let mut r = Rig::new(name, &wc).await;
        let st = Arc::get_mut(&mut r.w.st).expect("sole owner");
        st.regs = Arc::new(crate::registrations::RegState::new(st.store.clone(), true, 10, 1, 1, 0));
        r.schedule().await;
        let body = json!({"target": format!("{}:open", r.w.path()), "intervalSeconds": INTERVAL}).to_string();
        let create = || req("POST", "/act/schedules", &r.w.owner).body("application/json", body.clone());
        let full = now(&r.w.st, create()).await;
        assert_eq!(full.status, StatusCode::TOO_MANY_REQUESTS, "[{name}] control, at the cap: {}", full.text);

        let (reached, release) = hold(&r.w.st.regs.create_hook);
        let (st, again) = (r.w.st.clone(), create());
        let creating = tokio::spawn(async move { now(&st, again).await });
        tokio::time::timeout(ENDS, reached).await.expect("the create passes its checks").expect("hook ran");
        let paused = r.w.pause_reset().await;
        release.add_permits(1);
        let a = tokio::time::timeout(ENDS, creating).await.expect("answered during the wipe").expect("create task");
        paused.release.send(()).expect("the wipe is still held");
        let reset = tokio::time::timeout(ENDS, paused.reset).await.expect("the reset ends").expect("reset task");
        assert_eq!(reset.status, StatusCode::OK, "[{name}] reset: {}", reset.text);
        assert_eq!(a.status, StatusCode::SERVICE_UNAVAILABLE, "[{name}] {}", a.text);
        assert!(a.retry_after && a.text.contains("the host is being reset"), "[{name}] {}", a.text);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_sweep_waiting_for_a_wipe_that_removes_the_schedule_fires_nothing() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["fs", "proc"] {
        let r = Rig::new(name, &wc).await;
        let id = r.schedule().await;
        let due = r.due(&id);
        let (reached, release) = hold(&r.w.st.regs.sweep_hook);
        let st = r.w.st.clone();
        let sweeping = tokio::spawn(async move { crate::registrations::fire_due_schedules(&st, due).await });
        tokio::time::timeout(ENDS, reached).await.expect("the sweep finds it due").expect("hook ran");
        r.w.fault.before_next_wipe(Box::new(move || release.add_permits(1)));
        r.failed_reset(WipeFault::Removal).await;
        let fired = tokio::time::timeout(ENDS, sweeping).await.expect("the sweep ends").expect("sweep task");
        if fired != 0 {
            problems.push(format!("[{name}] the waiting sweep enqueued {fired} firing(s)"));
        }
        r.held(&id, "schedule", &mut problems);
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn requests_are_still_refused_when_a_failed_reset_clears_the_event_rings() {
    let Some(wc) = word_count() else { return };
    for name in ["fs", "proc"] {
        let r = Rig::new(name, &wc).await;
        let seen = Arc::new(Mutex::new(None));
        let (exec, saw) = (r.w.st.exec.clone(), seen.clone());
        r.w.st.event_bus.before_next_reset(move || *saw.lock().expect("seen") = Some(exec.restore_refusal().is_some()));
        r.failed_reset(WipeFault::Removal).await;
        assert_eq!(*seen.lock().expect("seen"), Some(true), "[{name}] cleared before requests are admitted again");
        assert!(r.w.st.exec.restore_refusal().is_none(), "[{name}] the reset ends the refusal");
    }
}
