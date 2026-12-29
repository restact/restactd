//! restact#1044: a slow schedule or subscription target must not delay other owners' firings.
//!
//! The sweep (`fire_due_schedules`) and the delivery loop (`deliver_event`) claim a firing and
//! hand it to a shared, bounded, per-owner-fair pool instead of awaiting it: one firing in flight
//! per owner (FIFO), at most `K = 4` host-wide, a 64-deep queue per owner (the NEW firing is the
//! one dropped), and a queued firing whose registration is deleted before it runs does not run.
//!
//! Targets are native verbs (no JS runner needed) that sleep or block on a gate. The tests read
//! the outcome off a probe the targets write, never off the pool, so they do not depend on its
//! internals. Native verbs registered by a closure exist only in this process, so they cannot
//! run under `RESTACT_ISOLATION=process`; the two-owner black-box cell in
//! `scripts/schedule-test.sh` covers that backend.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::app_state::AppState;
use crate::policy::{Policy, Subject};
use crate::registrations::RegState;
use crate::store::{MemStore, RegistrationRecord};
use crate::wasm_exec::{NativeVerbSpec, VerbKind, WasmtimeExecutor};

#[derive(Clone, Debug)]
struct Run {
    who: String,
    start: Instant,
    end: Instant,
    seq: Option<u64>,
}

#[derive(Default)]
struct Probe {
    runs: Mutex<Vec<Run>>,
    inflight: AtomicUsize,
    max_inflight: AtomicUsize,
    /// While false, a gated target blocks (capped, so a failing test cannot hang the runtime).
    gate_open: AtomicBool,
}

impl Probe {
    fn runs_of(&self, who: &str) -> Vec<Run> {
        self.runs.lock().unwrap().iter().filter(|r| r.who == who).cloned().collect()
    }
    fn total(&self) -> usize {
        self.runs.lock().unwrap().len()
    }
}

struct Fx {
    probe: Arc<Probe>,
    exec: Arc<WasmtimeExecutor>,
    st: Arc<AppState>,
    n: usize,
}

impl Drop for Fx {
    fn drop(&mut self) {
        self.probe.gate_open.store(true, Ordering::SeqCst);
    }
}

fn public_action_policy(owner: &str) -> Policy {
    Policy {
        owner: owner.to_string(),
        read: vec![Subject::Public],
        execute: vec![Subject::Public],
        write: vec![Subject::Owner],
    }
}

impl Fx {
    /// A state with a zero subscription min-gap (the tests drive several events at one
    /// subscription) and no auth configured (a host topic is then readable by any registrant).
    fn new() -> Self {
        Self::with_regs(RegState::new(Arc::new(MemStore::new()), true, 1, 1000, 1000, 0))
    }

    fn with_regs(regs: RegState) -> Self {
        Self::build(regs, |st| st)
    }

    /// [`Fx::new`] with a claim-recording coordinator that can be told to lose claims.
    fn with_recorder() -> (Self, Arc<crate::tests::http_tests::ClaimRecorder>) {
        let mut rec = None;
        let fx = Self::build(RegState::new(Arc::new(MemStore::new()), true, 1, 1000, 1000, 0), |st| {
            let (st, r) = crate::tests::http_tests::with_claim_recorder(st);
            rec = Some(r);
            st
        });
        (fx, rec.expect("recorder"))
    }

    fn build(regs: RegState, wrap: impl FnOnce(Arc<AppState>) -> Arc<AppState>) -> Self {
        let exec = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor"));
        let st = crate::tests::http_tests::mk_state(exec.clone(), None, Default::default());
        let regs = Arc::new(regs);
        let st = wrap(crate::tests::http_tests::with_regs(st, regs));
        Self { probe: Arc::new(Probe::default()), exec, st, n: 0 }
    }

    /// A native action `fair/<name>:act` that records its run. `sleep_ms` sleeps; `gated`
    /// blocks until the gate opens instead.
    fn target(&self, name: &str, sleep_ms: u64, gated: bool) -> String {
        let route = format!("fair/{name}:act");
        let probe = self.probe.clone();
        let who = name.to_string();
        self.exec.register_native_verb(
            &route,
            NativeVerbSpec::new(VerbKind::Action, public_action_policy(name)),
            Arc::new(move |ctx| {
                let seq = serde_json::from_slice::<serde_json::Value>(ctx.input())
                    .ok()
                    .and_then(|v| v.get("seq").and_then(|s| s.as_u64()));
                let start = Instant::now();
                let now = probe.inflight.fetch_add(1, Ordering::SeqCst) + 1;
                probe.max_inflight.fetch_max(now, Ordering::SeqCst);
                if gated {
                    let cap = Instant::now() + Duration::from_secs(15);
                    while !probe.gate_open.load(Ordering::SeqCst) && Instant::now() < cap {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(sleep_ms));
                }
                let end = Instant::now();
                probe.inflight.fetch_sub(1, Ordering::SeqCst);
                probe.runs.lock().unwrap().push(Run { who: who.clone(), start, end, seq });
                Ok(Vec::new())
            }),
        );
        route
    }

    fn add(&mut self, kind: &str, owner: &str, target: &str, topic: Option<&str>) -> String {
        self.n += 1;
        let rec = RegistrationRecord {
            target_owner: None,
            id: format!("{}-{}-{owner}", if kind == "schedule" { "sch" } else { "sub" }, self.n),
            kind: kind.to_string(),
            owner: owner.to_string(),
            target: target.to_string(),
            interval_seconds: (kind == "schedule").then_some(10),
            topic: topic.map(str::to_string),
            event: None,
            created_at_unix: 0,
            last_fired_unix: 0,
            grant: None,
            outcome: Default::default(),
        };
        self.st.regs.store.put_registration(&rec).expect("persist");
        self.st.regs.test_insert(rec.clone());
        rec.id
    }

    fn schedule(&mut self, owner: &str, target: &str) -> String {
        self.add("schedule", owner, target, None)
    }
    fn subscription(&mut self, owner: &str, target: &str, topic: &str) -> String {
        self.add("subscription", owner, target, Some(topic))
    }

    fn sweep(&self) -> tokio::task::JoinHandle<usize> {
        self.sweep_at(1_000)
    }
    fn sweep_at(&self, now: u64) -> tokio::task::JoinHandle<usize> {
        let st = self.st.clone();
        tokio::spawn(async move { crate::registrations::fire_due_schedules(&st, now).await })
    }
    fn deliver(&self, topic: &str, seq: u64) -> tokio::task::JoinHandle<usize> {
        let st = self.st.clone();
        let ev = crate::events::Event {
            seq,
            topic: topic.to_string(),
            name: "onChange".into(),
            data: "{}".into(),
            ..Default::default()
        };
        tokio::spawn(async move { crate::registrations::deliver_event(&st, &ev).await })
    }
}

async fn wait_until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < deadline, "timed out after {secs}s waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

const SLOW_MS: u64 = 1500;
const OTHERS: usize = 4;
const WITHIN: Duration = Duration::from_millis(700);

/// Owner `alice` has four slow targets; four other owners each have a fast one, all due in one
/// sweep. Four slow ones, so a sequential sweep reaches at least one fast firing late with
/// near certainty whatever order the registry iterates in.
#[tokio::test]
async fn a_slow_schedule_target_does_not_delay_another_owners_schedule() {
    let mut fx = Fx::new();
    let slow = fx.target("alice", SLOW_MS, false);
    for _ in 0..4 {
        fx.schedule("alice", &slow);
    }
    for i in 0..OTHERS {
        let who = format!("bob{i}");
        let t = fx.target(&who, 0, false);
        fx.schedule(&who, &t);
    }
    let t0 = Instant::now();
    let sweep = fx.sweep();
    let probe = fx.probe.clone();
    wait_until("every other owner's schedule fired", 20, || {
        (0..OTHERS).all(|i| !probe.runs_of(&format!("bob{i}")).is_empty())
    })
    .await;
    for i in 0..OTHERS {
        let r = &fx.probe.runs_of(&format!("bob{i}"))[0];
        assert!(
            r.start.duration_since(t0) < WITHIN,
            "bob{i}'s schedule started {:?} after the sweep began, behind alice's slow target",
            r.start.duration_since(t0)
        );
    }
    assert!(
        fx.probe.inflight.load(Ordering::SeqCst) >= 1,
        "alice's slow target is not in flight: the sweep was not contended"
    );
    assert!(
        fx.probe.runs_of("alice").iter().all(|r| r.end.duration_since(t0) > WITHIN),
        "alice's slow target ended before the others started"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(30), sweep).await.expect("sweep returns").unwrap(),
        8,
        "the sweep reports every claimed firing"
    );
    wait_until("all of alice's firings ran", 20, || probe.runs_of("alice").len() == 4).await;
}

/// The subscription twin: one event, four slow subscriptions of alice's and one each of four
/// other owners'. The delivery loop must not be held by alice's targets.
#[tokio::test]
async fn a_slow_subscription_target_does_not_delay_another_owners_delivery() {
    let mut fx = Fx::new();
    let topic = "@host/fair-sub";
    let slow = fx.target("alice", SLOW_MS, false);
    for _ in 0..4 {
        fx.subscription("alice", &slow, topic);
    }
    for i in 0..OTHERS {
        let who = format!("bob{i}");
        let t = fx.target(&who, 0, false);
        fx.subscription(&who, &t, topic);
    }
    let t0 = Instant::now();
    let delivery = fx.deliver(topic, 1);
    let probe = fx.probe.clone();
    wait_until("every other owner's subscription fired", 20, || {
        (0..OTHERS).all(|i| !probe.runs_of(&format!("bob{i}")).is_empty())
    })
    .await;
    for i in 0..OTHERS {
        let r = &fx.probe.runs_of(&format!("bob{i}"))[0];
        assert!(
            r.start.duration_since(t0) < WITHIN,
            "bob{i}'s delivery started {:?} after the event, behind alice's slow target",
            r.start.duration_since(t0)
        );
    }
    assert_eq!(tokio::time::timeout(Duration::from_secs(30), delivery).await.expect("delivery returns").unwrap(), 8);
    wait_until("all of alice's deliveries ran", 20, || probe.runs_of("alice").len() == 4).await;
}

/// One owner's firings never overlap, while another owner's firing does overlap them (so the
/// pool is real and the non-overlap is its per-owner limit, not an accident of serial firing).
#[tokio::test]
async fn one_owners_firings_never_overlap() {
    let mut fx = Fx::new();
    let a = fx.target("alice", 300, false);
    for _ in 0..3 {
        fx.schedule("alice", &a);
    }
    let b = fx.target("bob", 700, false);
    fx.schedule("bob", &b);
    let sweep = fx.sweep();
    let probe = fx.probe.clone();
    wait_until("all four firings ran", 20, || probe.total() == 4).await;
    sweep.await.unwrap();
    let mut alice = fx.probe.runs_of("alice");
    alice.sort_by_key(|r| r.start);
    for w in alice.windows(2) {
        assert!(w[1].start >= w[0].end, "alice's firings overlapped: {w:?}");
    }
    let bob = &fx.probe.runs_of("bob")[0];
    assert!(
        alice.iter().any(|a| a.start < bob.end && bob.start < a.end),
        "bob's firing never overlapped alice's: firings are not concurrent across owners"
    );
}

/// One subscription receiving three events sees them in sequence order, and the delivery calls
/// return without waiting for the (slow) targets.
#[tokio::test]
async fn one_subscriptions_deliveries_keep_event_order() {
    let mut fx = Fx::new();
    let topic = "@host/fair-order";
    let t = fx.target("alice", 300, false);
    fx.subscription("alice", &t, topic);
    let t0 = Instant::now();
    for seq in 1..=3 {
        assert_eq!(fx.deliver(topic, seq).await.unwrap(), 1);
    }
    assert!(
        t0.elapsed() < Duration::from_millis(600),
        "the delivery calls took {:?}: they waited on the 300 ms targets",
        t0.elapsed()
    );
    let probe = fx.probe.clone();
    wait_until("three deliveries ran", 20, || probe.total() == 3).await;
    let seqs: Vec<Option<u64>> = fx.probe.runs_of("alice").iter().map(|r| r.seq).collect();
    assert_eq!(seqs, vec![Some(1), Some(2), Some(3)], "deliveries ran out of event order");
}

/// At most K = 4 firings run at once, host-wide, and K are reached when more owners are due.
#[tokio::test]
async fn at_most_four_firings_run_at_once_across_owners() {
    let mut fx = Fx::new();
    for i in 0..8 {
        let who = format!("owner{i}");
        let t = fx.target(&who, 500, false);
        fx.schedule(&who, &t);
    }
    let sweep = fx.sweep();
    let probe = fx.probe.clone();
    wait_until("all eight firings ran", 30, || probe.total() == 8).await;
    sweep.await.unwrap();
    let max = fx.probe.max_inflight.load(Ordering::SeqCst);
    assert!(max <= 4, "{max} firings ran at once, over the global bound of 4");
    assert_eq!(max, 4, "only {max} ran at once: firings are not concurrent across owners");
}

/// A small wasm budget lowers the firing slots to half of it, never below one, so firings
/// cannot hold every permit; an unbounded budget keeps the default.
#[test]
fn firing_slots_take_at_most_half_the_wasm_budget() {
    use crate::registrations::firing_slots;
    for (permits, slots) in [(0, 4), (256, 4), (8, 4), (7, 3), (6, 3), (3, 1), (2, 1), (1, 1)] {
        assert_eq!(firing_slots(permits), slots, "RESTACT_MAX_WASM_INFLIGHT={permits}");
    }
}

/// The pool honours a lowered slot count: with two slots, eight due owners run two at a time.
#[tokio::test]
async fn a_pool_with_two_slots_runs_two_firings_at_once() {
    let mut fx = Fx::with_regs(RegState::new(Arc::new(MemStore::new()), true, 1, 1000, 1000, 0).with_firing_slots(2));
    for i in 0..8 {
        let who = format!("owner{i}");
        let t = fx.target(&who, 300, false);
        fx.schedule(&who, &t);
    }
    let sweep = fx.sweep();
    let probe = fx.probe.clone();
    wait_until("all eight firings ran", 30, || probe.total() == 8).await;
    sweep.await.unwrap();
    assert_eq!(fx.probe.max_inflight.load(Ordering::SeqCst), 2, "the pool ran other than two firings at once");
}

/// An owner's queue holds 64 pending firings; the 65th and later are dropped, the earlier ones
/// kept. Seventy events reach one subscription whose first delivery is held; the rest queue.
/// (One delivery is in flight and 64 queued, or 64 in all if the pool counts the running one.)
#[tokio::test]
async fn a_full_owner_queue_drops_the_new_firing_not_the_old() {
    let mut fx = Fx::new();
    let topic = "@host/fair-queue";
    let t = fx.target("alice", 0, true);
    fx.subscription("alice", &t, topic);
    let st = fx.st.clone();
    let driver = tokio::spawn(async move {
        for seq in 1..=70u64 {
            let ev = crate::events::Event {
                seq,
                topic: topic.to_string(),
                name: "onChange".into(),
                data: "{}".into(),
                ..Default::default()
            };
            crate::registrations::deliver_event(&st, &ev).await;
        }
    });
    tokio::time::sleep(Duration::from_millis(700)).await;
    // The intercept fired: the first delivery is running and held, and the driver is done.
    assert_eq!(fx.probe.inflight.load(Ordering::SeqCst), 1, "the held first delivery is not running");
    assert!(driver.is_finished(), "the delivery loop is still waiting on the held firing");
    fx.probe.gate_open.store(true, Ordering::SeqCst);
    driver.await.unwrap();
    let probe = fx.probe.clone();
    wait_until("the queued deliveries drained", 20, || probe.total() >= 64).await;
    fx.st.regs.firings_idle().await;
    let seqs: Vec<u64> = fx.probe.runs_of("alice").iter().map(|r| r.seq.unwrap()).collect();
    assert_eq!(seqs.len(), 65, "the first delivery runs and 64 wait; the other 5 are skipped: {seqs:?}");
    assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>(), "the kept deliveries are the earliest, in order");
}

/// restact#691: with one slot of queue room left, a match whose claim a peer won gives its room
/// back, and a later round claims the next match with it. Deliveries are reserved before one
/// batched claim, so without the retry the lost reservation would have crowded the others out.
/// Kills: a single claim round per event (nothing fires); a loser's room kept (no second round).
#[tokio::test]
async fn room_a_lost_claim_frees_goes_to_the_next_match() {
    let (mut fx, rec) = Fx::with_recorder();
    let held = fx.target("held", 0, true);
    fx.subscription("alice", &held, "@host/fair-room-a");
    // One running, 63 waiting: one slot of alice's 64-deep queue is left.
    for seq in 1..=64u64 {
        assert_eq!(fx.deliver("@host/fair-room-a", seq).await.unwrap(), 1);
    }
    let targets: Vec<String> = (0..3).map(|i| fx.target(&format!("b{i}"), 0, false)).collect();
    for t in &targets {
        fx.subscription("alice", t, "@host/fair-room-b");
    }
    rec.batches.lock().unwrap().clear();
    *rec.lose_batches.lock().unwrap() = 1;
    assert_eq!(fx.deliver("@host/fair-room-b", 100).await.unwrap(), 1, "the second round's claim fired");
    let batches = rec.batches.lock().unwrap().clone();
    assert_eq!(batches.iter().map(Vec::len).collect::<Vec<_>>(), vec![1, 1], "two one-id rounds: {batches:?}");
    assert_ne!(batches[0], batches[1], "the second round claimed a different match");
    fx.probe.gate_open.store(true, Ordering::SeqCst);
    fx.st.regs.firings_idle().await;
    let ran: usize = (0..3).map(|i| fx.probe.runs_of(&format!("b{i}")).len()).sum();
    assert_eq!(ran, 1, "exactly one of the room-b subscriptions ran");
}

/// restact#691: at a queue room of one with a peer winning every claim, each round frees the slot
/// it lost; the retry stops at `MAX_CLAIM_ROUNDS` claim calls instead of one per subscription.
/// Kills: unbounded retry rounds (five calls, one per subscription).
#[tokio::test]
async fn claim_rounds_per_event_are_capped() {
    let (mut fx, rec) = Fx::with_recorder();
    let held = fx.target("held", 0, true);
    fx.subscription("alice", &held, "@host/fair-cap-a");
    for seq in 1..=64u64 {
        assert_eq!(fx.deliver("@host/fair-cap-a", seq).await.unwrap(), 1);
    }
    for i in 0..5 {
        let t = fx.target(&format!("c{i}"), 0, false);
        fx.subscription("alice", &t, "@host/fair-cap-b");
    }
    rec.batches.lock().unwrap().clear();
    *rec.lose_batches.lock().unwrap() = 100;
    assert_eq!(fx.deliver("@host/fair-cap-b", 100).await.unwrap(), 0, "every claim was lost");
    assert_eq!(rec.batches.lock().unwrap().len(), super::MAX_CLAIM_ROUNDS, "claim calls for the event");
    fx.probe.gate_open.store(true, Ordering::SeqCst);
    fx.st.regs.firings_idle().await;
}

/// A firing queued behind a held one whose registration is deleted before its turn does not
/// run. The claim (the min-gap record) is taken at enqueue, so the delete lands between the
/// claim and the run.
#[tokio::test]
async fn a_firing_queued_for_a_deleted_registration_does_not_run() {
    let mut fx = Fx::new();
    let (t1, t2) = ("@host/fair-del1", "@host/fair-del2");
    let blocker = fx.target("alice", 0, true);
    fx.subscription("alice", &blocker, t1);
    // A second target route for the same owner; its own name so the probe attributes it.
    let victim_route = format!("fair/{}:act", "victim");
    let probe = fx.probe.clone();
    fx.exec.register_native_verb(
        &victim_route,
        NativeVerbSpec::new(VerbKind::Action, public_action_policy("alice")),
        Arc::new(move |_ctx| {
            let now = Instant::now();
            probe.runs.lock().unwrap().push(Run { who: "victim".into(), start: now, end: now, seq: None });
            Ok(Vec::new())
        }),
    );
    let victim = fx.subscription("alice", &victim_route, t2);
    let st = fx.st.clone();
    // One task, in order, as the real delivery loop does: the second event is only taken once
    // the first delivery call has returned.
    let driver = {
        let st = st.clone();
        tokio::spawn(async move {
            for (topic, seq) in [(t1, 1u64), (t2, 2)] {
                let ev = crate::events::Event {
                    seq,
                    topic: topic.to_string(),
                    name: "onChange".into(),
                    data: "{}".into(),
                    ..Default::default()
                };
                crate::registrations::deliver_event(&st, &ev).await;
            }
        })
    };
    let st2 = st.clone();
    let vid = victim.clone();
    wait_until("the victim's delivery was claimed and queued behind the held firing", 3, move || {
        st2.regs.sub_last_fired.lock().unwrap().contains_key(&vid)
    })
    .await;
    let held = fx.probe.clone();
    wait_until("the blocker holds alice's slot", 3, move || held.inflight.load(Ordering::SeqCst) == 1).await;
    // DELETE as the handler does it: store row and live entry.
    st.regs.test_remove(&victim);
    st.regs.store.delete_registration(&victim).expect("delete");
    fx.probe.gate_open.store(true, Ordering::SeqCst);
    driver.await.unwrap();
    let probe = fx.probe.clone();
    wait_until("the blocker ran", 10, || !probe.runs_of("alice").is_empty()).await;
    st.regs.firings_idle().await;
    assert!(fx.probe.runs_of("victim").is_empty(), "a firing queued for a registration deleted before its turn ran");
}

/// A schedule whose target outlasts several sweeps is not claimed again while its firing is
/// pending: it stays due, fires once more when the earlier firing ends, and leaves no backlog.
#[tokio::test]
async fn a_schedule_that_outlasts_several_sweeps_catches_up_once() {
    let mut fx = Fx::new();
    let t = fx.target("alice", 600, false);
    let id = fx.schedule("alice", &t);
    assert_eq!(fx.sweep_at(1_000).await.unwrap(), 1);
    for now in [1_010, 1_020, 1_030] {
        assert_eq!(fx.sweep_at(now).await.unwrap(), 0, "sweep at {now} claimed a schedule that is still firing");
    }
    assert_eq!(fx.st.regs.snapshot()[&id].last_fired_unix, 1_000, "a skipped sweep spent the claim");
    fx.st.regs.firings_idle().await;
    assert_eq!(fx.probe.runs_of("alice").len(), 1);
    assert_eq!(fx.sweep_at(1_040).await.unwrap(), 1, "the schedule did not catch up once the firing ended");
    assert_eq!(fx.sweep_at(1_041).await.unwrap(), 0, "a backlog of catch-up firings");
    fx.st.regs.firings_idle().await;
    assert_eq!(fx.probe.runs_of("alice").len(), 2, "more than one catch-up firing ran");
}

/// A firing that finds its owner's queue full is skipped BEFORE its claim: a schedule keeps its
/// `last_fired` (stays due), and the skipped events of a subscription record no min-gap.
#[tokio::test]
async fn a_full_queue_skips_before_the_claim_is_spent() {
    let mut fx = Fx::new();
    let topic = "@host/fair-full";
    let held = fx.target("alice", 0, true);
    let sub = fx.subscription("alice", &held, topic);
    let sched_target = fx.target("alice2", 0, false);
    let sched = fx.schedule("alice", &sched_target);
    // One running, 64 waiting.
    for seq in 1..=65u64 {
        assert_eq!(fx.deliver(topic, seq).await.unwrap(), 1);
    }
    assert_eq!(fx.deliver(topic, 66).await.unwrap(), 0, "the 66th delivery was queued past the cap");
    assert!(!fx.st.regs.sub_last_fired.lock().unwrap().is_empty());
    fx.st.regs.sub_last_fired.lock().unwrap().remove(&sub);
    assert_eq!(fx.deliver(topic, 67).await.unwrap(), 0);
    assert!(fx.st.regs.sub_last_fired.lock().unwrap().is_empty(), "a skipped delivery recorded a min-gap");
    assert_eq!(fx.sweep_at(1_000).await.unwrap(), 0, "a schedule was queued past the cap");
    assert_eq!(fx.st.regs.snapshot()[&sched].last_fired_unix, 0, "a skipped schedule spent its claim");
    fx.probe.gate_open.store(true, Ordering::SeqCst);
    fx.st.regs.firings_idle().await;
    assert_eq!(fx.sweep_at(1_000).await.unwrap(), 1, "the skipped schedule did not stay due");
    fx.st.regs.firings_idle().await;
    assert_eq!(fx.probe.runs_of("alice2").len(), 1);
}

/// A stop counts the claimed firings that have not started, those of schedules and of subscriptions, and leaves out
/// the running one. Once the pool is closed none of them starts and none is claimed, so nothing is lost uncounted.
#[tokio::test]
async fn closing_the_pool_counts_the_waiting_firings_and_starts_and_claims_no_more() {
    let mut fx = Fx::new();
    let topic = "@host/fair-close";
    let held = fx.target("alice", 0, true);
    fx.schedule("alice", &held);
    assert_eq!(fx.sweep_at(1_000).await.unwrap(), 1);
    let probe = fx.probe.clone();
    wait_until("the held firing runs", 10, || probe.inflight.load(Ordering::SeqCst) == 1).await;
    assert_eq!(fx.st.regs.firings_waiting(), 0, "a running firing was counted as waiting");

    let queued = fx.target("queued", 0, false);
    fx.schedule("alice", &queued);
    fx.subscription("alice", &queued, topic);
    assert_eq!(fx.sweep_at(1_001).await.unwrap(), 1);
    assert_eq!(fx.deliver(topic, 1).await.unwrap(), 1);
    assert_eq!(fx.st.regs.firings_waiting(), 2);
    assert_eq!(fx.st.regs.close_firings(), 2, "the stop did not count both waiting firings");

    // Another owner has a free slot, so only the closed pool holds these two back.
    let late = fx.target("bob", 0, false);
    let due = fx.schedule("bob", &late);
    fx.subscription("bob", &late, topic);
    assert_eq!(fx.sweep_at(1_002).await.unwrap(), 0, "a schedule was claimed after the pool closed");
    assert_eq!(fx.st.regs.snapshot()[&due].last_fired_unix, 0, "a schedule spent its claim after the pool closed");
    assert_eq!(fx.deliver(topic, 2).await.unwrap(), 0, "a delivery was claimed after the pool closed");

    fx.probe.gate_open.store(true, Ordering::SeqCst);
    wait_until("the held firing ended", 10, || probe.runs_of("alice").len() == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fx.probe.total(), 1, "a waiting firing started after the pool closed");
}

/// A firing that has left the queue but waits for a wasm permit has not started: it is counted, and once the pool is
/// closed it does not run when the permit comes.
#[tokio::test]
async fn a_firing_that_waits_for_a_permit_counts_as_not_started() {
    let mut fx = Fx::new();
    let limiter = fx.st.wasm_limiter.clone();
    let all = u32::try_from(limiter.available_permits()).expect("a small limiter");
    let held = limiter.acquire_many_owned(all).await.expect("permits");
    let target = fx.target("alice", 0, false);
    fx.schedule("alice", &target);
    assert_eq!(fx.sweep_at(1_000).await.unwrap(), 1);
    let regs = fx.st.regs.clone();
    wait_until("the firing left the queue", 10, || regs.pool.inner.lock().unwrap().waiting_total == 0).await;
    assert_eq!(fx.st.regs.firings_waiting(), 1, "a firing that waits for a permit was not counted");
    assert_eq!(fx.st.regs.close_firings(), 1);
    drop(held);
    fx.st.regs.firings_idle().await;
    assert_eq!(fx.probe.total(), 0, "a firing counted as lost ran after the pool closed");
}
