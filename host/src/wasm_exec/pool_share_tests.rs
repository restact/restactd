//! One account holds at most its share of the server's instance pool, counted in memories and tables, and a pool with
//! no slot left answers `503` and not the verb's failure (restactd#2891).
use super::lifecycle::{PoolSlots, StoreRole};
use super::*;
use crate::auth::Principal;
use crate::http_verb::webhook::account::CostAccount;
use crate::store::{MemStore, Store as VerbStore};
use crate::tests::invocation_memory_tests::verb_wat;
use crate::tests::link_at_deploy_tests::opts;
use crate::tests::tree_deadline_tests::{chain_wat, Late};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The frames of the tests' own pool: 64 memories and 128 tables, so an account's quarter is 16 and 32.
const FRAMES: u32 = 64;
type Answer = std::result::Result<Vec<u8>, InvokeError>;

fn who(subject: &str) -> Principal {
    match subject {
        "anonymous" => Principal::anonymous(),
        s => Principal { subject: Some(s.to_string()), ..Principal::default() },
    }
}

/// An executor on a pool of [`FRAMES`] whose one native verb, `gate:wait`, holds its callers until `open`.
struct Rig {
    exec: Arc<WasmtimeExecutor>,
    parked: Arc<AtomicUsize>,
    open: Arc<AtomicBool>,
}

impl Rig {
    /// `auth`: whether authentication is configured, which gives anonymous callers a share.
    fn new(auth: bool) -> Self {
        let exec = WasmtimeExecutor::new_with_pool(Arc::new(MemStore::new()), FRAMES).expect("executor");
        assert!(exec.ctx.engine.pooling_allocator_metrics().is_some(), "the pool is reserved");
        // One call to the full depth is 8 frames, less than either share.
        exec.pool_shares().set_call_caps(Some(1), Some(1), auth);
        let (parked, open) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
        let (here, go) = (parked.clone(), open.clone());
        exec.register_native_verb(
            "gate:wait",
            NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous")),
            Arc::new(move |_| {
                here.fetch_add(1, Ordering::SeqCst);
                let end = Instant::now() + Duration::from_secs(30);
                while !go.load(Ordering::SeqCst) && Instant::now() < end {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Ok(b"through".to_vec())
            }),
        );
        Rig { exec: Arc::new(exec), parked, open }
    }

    fn deploy(&self, owner: &str, route: &str, wasm: &[u8], child: Option<&str>, data: bool) {
        let mut o = opts(VerbKind::Action, child.is_some(), data);
        o.limits.wall_clock_ms = 60_000;
        o.policy = Policy::default_for(owner);
        o.allowed_calls = child.map(str::to_string).into_iter().collect();
        self.exec.deploy(route, wasm, o).expect("deploy");
    }

    /// A verb of `owner` that waits at the gate with `memories` memories and `tables` tables.
    fn deploy_waiting(&self, owner: &str, route: &str, memories: usize, tables: usize) {
        self.deploy(owner, route, &waiting(memories, tables), Some("gate:wait"), false);
    }

    fn call(&self, subject: &str, route: &str) -> Answer {
        self.exec.invoke(route, Some(VerbKind::Action), &who(subject), Vec::new())
    }

    /// Starts `n` calls and returns once each has reached the gate or ended.
    fn start(&self, n: usize, subject: &'static str, route: &'static str) -> Vec<JoinHandle<Answer>> {
        let before = self.parked.load(Ordering::SeqCst);
        let calls: Vec<_> = (0..n)
            .map(|_| {
                let exec = self.exec.clone();
                std::thread::spawn(move || exec.invoke(route, Some(VerbKind::Action), &who(subject), Vec::new()))
            })
            .collect();
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            let ended = calls.iter().filter(|c| c.is_finished()).count();
            if self.parked.load(Ordering::SeqCst) - before + ended >= n {
                return calls;
            }
            assert!(Instant::now() < end, "the calls neither wait at the gate nor end");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Opens the gate and returns how many of `calls` ran, and the errors of the rest.
    fn finish(&self, calls: Vec<JoinHandle<Answer>>) -> (usize, Vec<InvokeError>) {
        self.open.store(true, Ordering::SeqCst);
        let mut errors = Vec::new();
        let n = calls.len();
        for c in calls {
            errors.extend(c.join().expect("no panic").err());
        }
        (n - errors.len(), errors)
    }
}

/// A component that calls the gate, with `memories` memories (its own included) and `tables` tables.
fn waiting(memories: usize, tables: usize) -> Vec<u8> {
    let extra = format!(
        "(component (core module $mem (memory 1)) (core module $tab (table 1 funcref)) {}{}",
        "(core instance (instantiate $mem))".repeat(memories - 1),
        "(core instance (instantiate $tab))".repeat(tables),
    );
    let wat = chain_wat(0, 0, Some("gate:wait"), false, Late::Nothing).replacen("(component", &extra, 1);
    wat::parse_str(wat).expect("fixture is valid WAT")
}

fn assert_share_refusal(what: &str, e: &InvokeError) {
    match e {
        InvokeError::Quota(hit) => {
            assert_eq!(hit.retry_after_secs, Some(1), "{what}: a retry can succeed");
            assert!(hit.pre_run, "{what}: refused before the verb ran");
            assert!(hit.detail().contains("instance pool"), "{what}: {}", hit.detail());
        }
        other => panic!("{what}: past the share must be a quota refusal, got {other:?}"),
    }
}

/// (caller, memories, tables, calls that fit the caller's share, calls that would take the whole pool)
#[test]
fn one_account_stops_at_its_share_and_the_others_run() {
    for (subject, memories, tables, fit, all) in
        [("alice", 8, 0, 2, 8), ("alice", 1, 16, 2, 8), ("anonymous", 8, 0, 4, 8), ("anonymous", 1, 16, 4, 8)]
    {
        let what = format!("{subject}, {memories} memories, {tables} tables");
        let rig = Rig::new(true);
        rig.deploy_waiting("carol", "many:go", memories, tables);
        rig.deploy("bob", "plain:go", &waiting_free(), None, false);

        let calls = rig.start(all, subject, "many:go");
        let bob = rig.call("bob", "plain:go");
        assert!(bob.is_ok(), "{what}: another account's verb must run, got {bob:?}");
        assert_eq!(rig.parked.load(Ordering::SeqCst), fit, "{what}: the calls that fit the share");
        let (ran, errors) = rig.finish(calls);
        assert_eq!((ran, errors.len()), (fit, all - fit), "{what}");
        errors.iter().for_each(|e| assert_share_refusal(&what, e));

        // Every slot came back, from the calls that ran and from the refused ones.
        assert_eq!(rig.exec.pool_shares().live_accounts(), 0, "{what}");
        assert!(rig.call(subject, "many:go").is_ok(), "{what}: the share is free again");
    }
}

/// A verb with one memory and two tables that ends at once.
fn waiting_free() -> Vec<u8> {
    let tables = "(component (core module $tab (table 1 funcref)) (core instance (instantiate $tab)) (core instance (instantiate $tab))";
    wat::parse_str(verb_wat(0, 0, 0).replacen("(component", tables, 1)).expect("fixture is valid WAT")
}

/// On a host without authentication everyone is the one anonymous caller, so nothing is counted, and a call that finds
/// the pool empty is told to come back.
#[test]
fn an_empty_pool_is_unavailable_and_not_the_verbs_failure() {
    for (memories, tables) in [(8, 0), (1, 16)] {
        let rig = Rig::new(false);
        rig.deploy_waiting("anonymous", "many:go", memories, tables);
        rig.deploy("anonymous", "plain:go", &waiting_free(), None, false);
        let calls = rig.start(8, "anonymous", "many:go");
        assert_eq!(rig.parked.load(Ordering::SeqCst), 8, "nothing is counted on an open host");
        let r = rig.call("anonymous", "plain:go");
        assert!(matches!(r, Err(InvokeError::Busy { retry_after_secs: 1, .. })), "an empty pool, got {r:?}");
        let (ran, errors) = rig.finish(calls);
        assert_eq!(ran, 8, "{errors:?}");
        assert!(rig.call("anonymous", "plain:go").is_ok(), "the slots are free again");
    }
}

/// A composed call that finds the pool empty keeps its `503` and its retry time when its caller lets the error through.
#[test]
fn a_composed_call_on_an_empty_pool_keeps_the_retry_time() {
    let rig = Rig::new(false);
    rig.deploy_waiting("anonymous", "many:go", 8, 0);
    rig.deploy_waiting("anonymous", "seven:go", 7, 0);
    rig.deploy("anonymous", "plain:go", &waiting_free(), None, false);
    let parent = wat::parse_str(chain_wat(0, 0, Some("plain:go"), false, Late::Nothing)).expect("fixture is valid WAT");
    rig.deploy("anonymous", "outer:go", &parent, Some("plain:go"), false);
    // 63 of the 64 memories, so the outer frame gets the last one.
    let mut calls = rig.start(7, "anonymous", "many:go");
    calls.extend(rig.start(1, "anonymous", "seven:go"));
    let refused = rig.call("anonymous", "outer:go").expect_err("no slot for the inner frame");
    assert!(matches!(refused, InvokeError::Guest { .. }), "the inner frame is the one refused, got {refused:?}");
    let answer = crate::http_util::invoke_error_to_problem("outer:go", refused);
    assert_eq!(answer.status(), 503);
    assert_eq!(answer.headers().get("retry-after").and_then(|v| v.to_str().ok()), Some("1"));
    let (ran, errors) = rig.finish(calls);
    assert_eq!(ran, 8, "{errors:?}");
}

/// A composed call counts against the account that pays for the tree, and its refusal is the caller's to handle.
#[test]
fn a_composed_call_counts_against_the_callers_account() {
    let rig = Rig::new(true);
    rig.deploy_waiting("carol", "many:go", 8, 0);
    let parent = wat::parse_str(chain_wat(0, 0, Some("many:go"), false, Late::Nothing)).expect("fixture is valid WAT");
    rig.deploy("bob", "outer:go", &parent, Some("many:go"), false);
    // Two trees of 9 memories: the second one's inner call passes alice's 16.
    let calls = rig.start(2, "alice", "outer:go");
    assert_eq!(rig.parked.load(Ordering::SeqCst), 1);
    let bob = rig.start(1, "bob", "outer:go");
    assert_eq!(rig.parked.load(Ordering::SeqCst), 2, "bob, who owns the outer verb, has a share of his own");
    let (ran, errors) = rig.finish(calls);
    assert_eq!(ran, 1);
    assert!(matches!(&errors[..], [InvokeError::Guest { code, .. }] if code == "quota"), "{errors:?}");
    assert_eq!(rig.finish(bob).0, 1);
    assert_eq!(rig.exec.pool_shares().live_accounts(), 0);
}

/// A hook is billed to its owner, so its frames count against the owner and not against the writer.
#[test]
fn a_hook_counts_against_its_owner() {
    let rig = Rig::new(true);
    rig.deploy_waiting("alice", "many:go", 8, 0);
    let open = serde_json::json!(r#"{"read":["public"],"write":["public"]}"#);
    let attrs = crate::store::Attrs::from([("$policy".to_string(), open)]);
    rig.exec.object_put("box", &who("alice"), attrs, None).expect("plant the object");
    rig.deploy_waiting("alice", "box:onChange", 1, 0);
    let writer = wat::parse_str(chain_wat(0, 0, None, true, Late::Nothing)).expect("fixture is valid WAT");
    rig.deploy("alice", "box:put", &writer, None, true);

    let bob = rig.start(1, "bob", "box:put");
    if rig.parked.load(Ordering::SeqCst) != 1 {
        panic!("the hook of bob's write did not reach the gate: {:?}", rig.finish(bob));
    }
    let shares = rig.exec.pool_shares();
    assert_eq!(shares.held(&CostAccount::principal("alice")), (1, 0), "the hook");
    assert_eq!(shares.held(&CostAccount::principal("bob")), (1, 0), "the write");
    assert_eq!(rig.finish(bob).0, 1);
    assert_eq!(shares.live_accounts(), 0);
}

/// Slots come back however a verb ends.
#[test]
fn a_trap_gives_the_slots_back() {
    let rig = Rig::new(true);
    // Eight more memories that each fail to grow, which the driver answers with a trap.
    let trap = wat::parse_str(verb_wat(8, 1, 60_000)).expect("fixture is valid WAT");
    rig.deploy("alice", "trap:go", &trap, None, false);
    for _ in 0..4 {
        let r = rig.call("alice", "trap:go");
        assert!(matches!(r, Err(InvokeError::OutOfMemory | InvokeError::VerbFailed(_))), "got {r:?}");
    }
    assert_eq!(rig.exec.pool_shares().live_accounts(), 0);
}

/// An isolation worker has no pool, so it counts nothing.
#[test]
fn without_a_pool_nothing_is_counted() {
    let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
    let coordinator = Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"));
    let quotas = Arc::new(Quotas::from_env());
    let exec =
        WasmtimeExecutor::with_backends(store, coordinator, quotas, StoreRole::IsolationWorker).expect("executor");
    let shares = exec.pool_shares();
    shares.set_call_caps(Some(1), Some(1), true);
    let held: Vec<_> = (0..20).map(|_| shares.take(&CostAccount::principal("alice"), || (256, 256))).collect();
    assert!(held.iter().all(|h| matches!(h, Ok(None))));
}

/// A cap that is off leaves its callers uncounted.
#[test]
fn a_cap_that_is_off_counts_nothing() {
    let shares = Arc::new(super::pool_share::PoolShares::new(Some(PoolSlots::for_frames(FRAMES))));
    shares.set_call_caps(None, Some(1), true);
    assert!(matches!(shares.take(&CostAccount::principal("alice"), || (64, 128)), Ok(None)));
    assert!(shares.take(&CostAccount::principal("anonymous"), || (64, 128)).is_err());
}

/// (per-principal cap, anonymous cap) to the frames each may hold on the default pool of 2,048.
#[test]
fn a_share_holds_every_call_the_cap_admits_at_full_depth() {
    use super::pool_share::share;
    let default = PoolSlots::for_inflight(None);
    assert_eq!(default.memories, 2048);
    // The defaults: 64 calls and 128, each 8 deep, with one memory and two tables a frame.
    assert_eq!(share(&default, 4, 64), (512, 1024));
    assert_eq!(share(&default, 2, 128), (1024, 2048));
    assert_eq!(share(&default, 4, 1), (512, 1024), "a low cap leaves the quarter");
    assert_eq!(share(&default, 4, 100), (800, 1600), "a higher cap raises the share");
    assert_eq!(share(&default, 4, u32::MAX), (2048, 4096), "never past the pool");
}
