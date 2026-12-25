//! ADR-0131 D2: the engine both reown doors share. Selection, the single object owner write, the
//! run loop with a recording verb mover, each `reown_verb_record` outcome, and the validation
//! reason text the HTTP door repeats.

use crate::store::AttrsExt;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::coordinator::InProcessCoordinator;
use crate::executors::ReownVerbOutcome;
use crate::reown::*;
use crate::store::{DeploymentRecord, MemStore, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::wasm_exec::DeployError;

fn rec(route: &str, owner: &str, runs_as: bool, invoker: bool) -> DeploymentRecord {
    let mut r: DeploymentRecord = serde_json::from_value(serde_json::json!({
        "route": route, "kind": "action", "sha256": "", "fuel": 1, "memory_bytes": 1, "wall_clock_ms": 1,
    }))
    .expect("record");
    r.owner = owner.into();
    r.runs_as_owner = runs_as;
    r.invoker_grant = invoker;
    r
}

fn put_verb(store: &dyn Store, route: &str, owner: &str, runs_as: bool, invoker: bool) {
    let mut r = rec(route, owner, runs_as, invoker);
    r.sha256 = crate::store::sha256_hex(route.as_bytes());
    store.put_blob(&r.sha256, route.as_bytes()).expect("blob");
    store.put_deployment(&r).expect("deployment");
}

fn put_obj(store: &dyn Store, path: &str, owner: Option<&str>) {
    let mut a = BTreeMap::new();
    a.insert("k".to_string(), serde_json::Value::from("\"v\"".to_string()));
    if let Some(o) = owner {
        a.insert("$owner".to_string(), serde_json::Value::from(o.to_string()));
    }
    store.put_attrs(path, &a).expect("attrs");
}

fn owner(store: &dyn Store, path: &str) -> String {
    store.get_attrs(path).expect("attrs").str_of("$owner").map(String::from).unwrap_or_else(|| "anonymous".into())
}

/// A verb mover that records its calls and moves through the engine's record step.
struct Recording<'a> {
    store: &'a dyn Store,
    calls: RefCell<Vec<String>>,
}

impl MoveVerb for Recording<'_> {
    fn move_verb(&self, route: &str, from: &str, to: &str) -> Option<Result<ReownVerbOutcome, DeployError>> {
        self.calls.borrow_mut().push(route.to_string());
        match reown_verb_record(self.store, route, from, to) {
            RecordMove::NotSelected => None,
            RecordMove::Refused(e) | RecordMove::Uncertain(e) => Some(Err(e)),
            RecordMove::Moved { outcome, .. } => Some(Ok(outcome)),
        }
    }
}

fn req(from: &str, to: &str, path: &str, subtree: bool, dry: bool) -> ReownRequest {
    ReownRequest::new(from, to, path, subtree, dry).expect("valid request")
}

// ---- validation: the reason text the HTTP door repeats ----

fn value_rules_give_the_routes_reason_text() {
    let why = |f: &str, t: &str, p: &str| ReownRequest::new(f, t, p, false, false).err().expect("refused");
    assert_eq!(why("bob", "bob", "ws"), "'from' and 'to' must differ");
    assert_eq!(why("bob", "anonymous", "ws"), "'to' must not be 'anonymous'");
    assert_eq!(why("bob", "client:x", "ws"), "'to' must not begin 'client:' (reserved for client actors)");
    assert_eq!(why("", "a", "ws"), "'from' must be non-empty and free of control characters");
    assert_eq!(why(" bob", "a", "ws"), "'from' must not have leading or trailing whitespace");
    assert_eq!(why("bob", "a\u{1}b", "ws"), "'to' must be non-empty and free of control characters");
    for p in ["", "/ws", "act/ws", "ws:v", "ws/@t", "ws/../x", "ws//x", "tokens/grants"] {
        assert_eq!(why("bob", "alice", p), "'path' is not a data-plane object path", "{p}");
    }
    assert!(ReownRequest::new("anonymous", "alice", "ws/a", true, true).is_ok(), "from anonymous is allowed");
}

// ---- selection ----

fn selection_is_the_literal_prefix_on_a_segment_boundary() {
    assert!(selected("ws/acme", "ws/acme", false));
    assert!(!selected("ws/acme/x", "ws/acme", false));
    assert!(selected("ws/acme/x", "ws/acme", true));
    assert!(!selected("ws/acme0", "ws/acme", true));
    assert!(selected("/ws/acme/", "ws/acme", false), "slashes are trimmed");
}

fn a_definition_is_selected_by_its_anchor() {
    assert!(definition_selected("ws/acme:v", "ws/acme", false));
    assert!(definition_selected("ws/acme/{id}:onCreate", "ws/acme", false), "anchored at the concrete ancestor");
    assert!(!definition_selected("{id}:v", "ws", true), "no anchor, never selected");
    assert!(!definition_selected("ws/acme0:v", "ws/acme", true));
    assert!(definition_selected("ws/acme/x:v", "ws/acme", true));
}

// ---- the single object owner write ----

fn move_object_owner_moves_stamps_and_skips_a_changed_owner() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let co = InProcessCoordinator::new(store.clone()).expect("coordinator");
    put_obj(store.as_ref(), "a", Some("bob"));
    put_obj(store.as_ref(), "b", Some("carol"));
    put_obj(store.as_ref(), "c", None);
    assert_eq!(
        move_object_owner(
            store.as_ref(),
            &co,
            "a",
            "bob",
            "alice",
            "restactd:reown",
            &crate::replay_floor::MarkSource::None
        ),
        Ok(true)
    );
    assert_eq!(owner(store.as_ref(), "a"), "alice");
    let prov = store.get_attrs("a").unwrap().str_of("$provenance").map(String::from).unwrap_or_default();
    assert!(prov.contains("restactd:reown") && !prov.contains("actor"), "{prov}");
    assert_eq!(
        move_object_owner(store.as_ref(), &co, "b", "bob", "alice", "op", &crate::replay_floor::MarkSource::None),
        Ok(false),
        "owner is not from"
    );
    assert_eq!(owner(store.as_ref(), "b"), "carol");
    assert_eq!(
        move_object_owner(store.as_ref(), &co, "c", "anonymous", "alice", "op", &crate::replay_floor::MarkSource::None),
        Ok(true),
        "ownerless is anonymous"
    );
    assert_eq!(
        move_object_owner(store.as_ref(), &co, "missing", "bob", "alice", "op", &crate::replay_floor::MarkSource::None),
        Ok(false)
    );
}

fn move_object_owner_reports_a_failed_write() {
    let inner: Arc<dyn Store> = Arc::new(MemStore::new());
    let fault = FaultStore::new(inner);
    let store: Arc<dyn Store> = fault.clone();
    let co = InProcessCoordinator::new(store.clone()).expect("coordinator");
    put_obj(store.as_ref(), "a", Some("bob"));
    fault.fail_put_attrs("a");
    assert!(move_object_owner(store.as_ref(), &co, "a", "bob", "alice", "op", &crate::replay_floor::MarkSource::None)
        .is_err());
    fault.heal();
    assert_eq!(owner(store.as_ref(), "a"), "bob");
}

// ---- reown_verb_record outcomes ----

fn reown_verb_record_outcomes() {
    let store = MemStore::new();
    put_verb(&store, "ws:elev", "bob", true, true);
    put_verb(&store, "ws:onCreate", "bob", false, false);
    assert!(matches!(reown_verb_record(&store, "ws:none", "bob", "alice"), RecordMove::NotSelected));
    assert!(matches!(reown_verb_record(&store, "ws:elev", "carol", "alice"), RecordMove::NotSelected));
    match reown_verb_record(&store, "ws:elev", "bob", "alice") {
        RecordMove::Moved { record, outcome, .. } => {
            assert_eq!(record.owner, "alice");
            assert!(!record.runs_as_owner && !record.invoker_grant && !record.paused);
            assert_eq!((outcome.runs_as_cleared, outcome.invoker_cleared, outcome.paused), (true, true, false));
        }
        _ => panic!("expected a move"),
    }
    assert_eq!(store.deployment("ws:elev").unwrap().unwrap().owner, "alice");
    match reown_verb_record(&store, "ws:onCreate", "bob", "alice") {
        RecordMove::Moved { record, outcome, .. } => assert!(record.paused && outcome.paused),
        _ => panic!("expected a move"),
    }
    // A missing blob is refused before the write.
    let mut r = rec("ws:gone", "bob", false, false);
    r.sha256 = "ff".repeat(32);
    store.put_deployment(&r).unwrap();
    assert!(matches!(reown_verb_record(&store, "ws:gone", "bob", "alice"), RecordMove::Refused(_)));
    assert_eq!(store.deployment("ws:gone").unwrap().unwrap().owner, "bob");
}

fn a_failed_record_write_is_uncertain() {
    let fault = FaultStore::new(Arc::new(MemStore::new()));
    put_verb(fault.as_ref(), "ws:v", "bob", false, false);
    fault.fail_put_deployment();
    assert!(matches!(reown_verb_record(fault.as_ref(), "ws:v", "bob", "alice"), RecordMove::Uncertain(_)));
}

// ---- run ----

fn seeded() -> (Arc<dyn Store>, InProcessCoordinator) {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    for (r, o) in [("ws/a:z", "bob"), ("ws/a:b", "bob"), ("ws/a:c", "carol"), ("ws/ab:v", "bob")] {
        put_verb(store.as_ref(), r, o, false, false);
    }
    for (p, o) in [
        ("ws/a/y", Some("bob")),
        ("ws/a", Some("bob")),
        ("ws/a/s/k", Some("bob")),
        ("ws/a/x", Some("carol")),
        ("ws/ab", Some("bob")),
    ] {
        put_obj(store.as_ref(), p, o);
    }
    let co = InProcessCoordinator::new(store.clone()).expect("coordinator");
    (store, co)
}

fn run_orders_verbs_then_objects_skips_slots_and_calls_on_item_after_commit() {
    let (store, co) = seeded();
    let mover = Recording { store: store.as_ref(), calls: RefCell::new(vec![]) };
    let env = Env {
        store: store.as_ref(),
        coordinator: &co,
        verbs: &mover,
        secrets_mount: Some("ws/{ws}/s/{n}"),
        updated_by: "restactd:reown",
        lock_anchors: false,
        mark: crate::replay_floor::MarkSource::None,
    };
    let r = req("bob", "alice", "ws/a", true, false);
    let mut prog = Progress::default();
    let mut seen: Vec<String> = vec![];
    run(&env, &r, &mut prog, &mut |i| {
        match i {
            Item::Verb { route, .. } => {
                // Committed before the callback.
                assert_eq!(store.deployment(route).unwrap().unwrap().owner, "alice");
                seen.push(format!("verb {route}"));
            }
            Item::Object { path } => {
                assert_eq!(owner(store.as_ref(), path), "alice");
                seen.push(format!("object {path}"));
            }
        }
        Ok(())
    })
    .expect("run");
    assert_eq!(seen, ["verb ws/a:b", "verb ws/a:z", "object ws/a", "object ws/a/y"]);
    assert_eq!((prog.verbs.len(), prog.objects, prog.secret_slots), (2, 2, 1));
    assert_eq!(owner(store.as_ref(), "ws/a/s/k"), "bob", "the slot stays");
    assert_eq!(owner(store.as_ref(), "ws/ab"), "bob", "a sibling prefix stays");
    assert_eq!(owner(store.as_ref(), "ws/a/x"), "carol");
    assert_eq!(*mover.calls.borrow(), ["ws/a:b", "ws/a:z"]);
}

/// Only the slot itself is skipped: an object stored below one moves like any other (restactd#2531).
fn an_object_below_a_slot_moves_with_its_subtree() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    for p in ["ws/a/s/k", "ws/a/s/k/deep"] {
        put_obj(store.as_ref(), p, Some("bob"));
    }
    let co = InProcessCoordinator::new(store.clone()).expect("coordinator");
    let mover = Recording { store: store.as_ref(), calls: RefCell::new(vec![]) };
    let env = Env {
        store: store.as_ref(),
        coordinator: &co,
        verbs: &mover,
        secrets_mount: Some("ws/{ws}/s/{n}"),
        updated_by: "op",
        lock_anchors: false,
        mark: crate::replay_floor::MarkSource::None,
    };
    let mut prog = Progress::default();
    run(&env, &req("bob", "alice", "ws/a", true, false), &mut prog, &mut |_| Ok(())).expect("run");
    assert_eq!((prog.objects, prog.secret_slots), (1, 1));
    assert_eq!(owner(store.as_ref(), "ws/a/s/k/deep"), "alice");
    assert_eq!(owner(store.as_ref(), "ws/a/s/k"), "bob", "the slot stays");
}

fn a_dry_run_counts_and_reports_items_but_moves_nothing_and_calls_no_mover() {
    let (store, co) = seeded();
    let mover = Recording { store: store.as_ref(), calls: RefCell::new(vec![]) };
    let env = Env {
        store: store.as_ref(),
        coordinator: &co,
        verbs: &mover,
        secrets_mount: Some("ws/{ws}/s/{n}"),
        updated_by: "op",
        lock_anchors: false,
        mark: crate::replay_floor::MarkSource::None,
    };
    let r = req("bob", "alice", "ws/a", true, true);
    let mut prog = Progress::default();
    let mut n = 0;
    run(&env, &r, &mut prog, &mut |_| {
        n += 1;
        Ok(())
    })
    .expect("run");
    assert_eq!((n, prog.verbs.len(), prog.objects, prog.secret_slots), (4, 2, 2, 1));
    assert!(mover.calls.borrow().is_empty());
    assert_eq!(owner(store.as_ref(), "ws/a"), "bob");
    assert_eq!(store.deployment("ws/a:b").unwrap().unwrap().owner, "bob");
    let body = prog.body(&r);
    assert_eq!(body["dryRun"], true);
    assert_eq!(body["skipped"]["secretSlots"], 1);
}

fn a_store_failing_part_way_stops_the_run_and_the_audit_text_says_so() {
    let fault = FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fault.clone();
    put_verb(store.as_ref(), "ws/a:v", "bob", false, false);
    for p in ["ws/a/1", "ws/a/2", "ws/a/3"] {
        put_obj(store.as_ref(), p, Some("bob"));
    }
    let co = InProcessCoordinator::new(store.clone()).expect("coordinator");
    fault.fail_put_attrs("ws/a/2");
    let mover = Recording { store: store.as_ref(), calls: RefCell::new(vec![]) };
    let env = Env {
        store: store.as_ref(),
        coordinator: &co,
        verbs: &mover,
        secrets_mount: None,
        updated_by: "op",
        lock_anchors: false,
        mark: crate::replay_floor::MarkSource::None,
    };
    let r = req("bob", "alice", "ws/a", true, false);
    let mut prog = Progress::default();
    let err = run(&env, &r, &mut prog, &mut |_| Ok(())).expect_err("stops");
    assert!(err.contains("object 'ws/a/2' was not moved"), "{err}");
    assert_eq!((prog.verbs.len(), prog.objects), (1, 1));
    assert_eq!(
        prog.audit_message("op", &r, true),
        "warning: admin reown by 'op': 'bob' -> 'alice' at 'ws/a' (subtree=true): 1 verbs, 1 objects, 0 secret slots skipped (stopped part-way)"
    );
    assert!(prog.audit_message("op", &r, false).ends_with("0 secret slots skipped"));
    fault.heal();
    let mut again = Progress::default();
    run(&env, &r, &mut again, &mut |_| Ok(())).expect("retry finishes");
    assert_eq!((again.verbs.len(), again.objects), (0, 2));
}

fn the_audit_message_escapes_every_field() {
    let r = req("b ob", "al ice", "ws/x y", false, false);
    let m = Progress::default().audit_message("op\n", &r, false);
    assert!(!m.contains('\n'), "{m}");
    assert!(m.contains("'b\\x20ob'") && m.contains("'ws/x\\x20y'"), "{m}");
}

fn an_on_item_error_stops_the_run_after_the_committed_item() {
    let (store, co) = seeded();
    let mover = Recording { store: store.as_ref(), calls: RefCell::new(vec![]) };
    let env = Env {
        store: store.as_ref(),
        coordinator: &co,
        verbs: &mover,
        secrets_mount: None,
        updated_by: "op",
        lock_anchors: false,
        mark: crate::replay_floor::MarkSource::None,
    };
    let r = req("bob", "alice", "ws/a", true, false);
    let mut prog = Progress::default();
    let mut n = 0;
    let err = run(&env, &r, &mut prog, &mut |_| {
        n += 1;
        if n == 2 {
            Err("the sink is full".to_string())
        } else {
            Ok(())
        }
    })
    .expect_err("stops");
    assert_eq!(err, "the sink is full");
    assert_eq!(n, 2, "no third item was offered");
    assert_eq!(prog.verbs.len() as u64 + prog.objects, 2, "both offered items had committed");
}

fn an_on_item_error_on_the_first_object_stops_a_dry_run_and_a_real_move() {
    for dry in [true, false] {
        let (store, co) = seeded();
        let mover = Recording { store: store.as_ref(), calls: RefCell::new(vec![]) };
        let env = Env {
            store: store.as_ref(),
            coordinator: &co,
            verbs: &mover,
            secrets_mount: None,
            updated_by: "op",
            lock_anchors: false,
            mark: crate::replay_floor::MarkSource::None,
        };
        let r = req("bob", "alice", "ws/a", true, dry);
        let mut prog = Progress::default();
        let mut objects_offered = 0;
        let err = run(&env, &r, &mut prog, &mut |i| match i {
            Item::Object { .. } => {
                objects_offered += 1;
                Err("the sink is full".to_string())
            }
            Item::Verb { .. } => Ok(()),
        })
        .expect_err("stops at the first object");
        assert_eq!(err, "the sink is full", "dry={dry}");
        assert_eq!(objects_offered, 1, "dry={dry}: no second object was offered");
        assert_eq!(prog.objects, 1, "dry={dry}");
        // The first object (sorted: ws/a) is committed on a real move, never on a dry run; the second never is.
        assert_eq!(owner(store.as_ref(), "ws/a"), if dry { "bob" } else { "alice" }, "dry={dry}");
        assert_eq!(owner(store.as_ref(), "ws/a/y"), "bob", "dry={dry}");
    }
}

/// The owner write is the cap-exempt owner move (ADR-0129): it carries the count to an owner already
/// at the cap, which a plain `put_attrs` would refuse.
fn move_object_owner_moves_the_count_past_the_cap() {
    let store: Arc<dyn Store> = Arc::new(MemStore::with_object_cap(Some(1)));
    let co = InProcessCoordinator::new(store.clone()).expect("coordinator");
    put_obj(store.as_ref(), "a", Some("bob"));
    put_obj(store.as_ref(), "b", Some("alice"));
    assert_eq!(
        move_object_owner(store.as_ref(), &co, "a", "bob", "alice", "op", &crate::replay_floor::MarkSource::None),
        Ok(true)
    );
    assert_eq!(store.owner_object_count("alice").expect("count"), 2);
    assert_eq!(store.owner_object_count("bob").expect("count"), 0);
}

// ---- #1169: the coupled anchor's lock ----

fn verb_owner(store: &dyn Store) -> String {
    store.deployments_where(&|r| r == "ws/a:z").expect("list").pop().expect("the verb").owner
}

/// A thread holds the anchor `ws/a` lock; `run` (bob -> alice) is driven on this thread. The holder reports
/// the owner of `ws/a:z` after `hold` (or, with `until_done`, whether `run` returned while it held the lock).
fn run_while_anchor_held(lock_anchors: bool, until_done: bool) -> (String, String, bool) {
    use std::sync::mpsc::channel;
    // Verb only: an object move takes its own write lock on `ws/a`, which would block the control too.
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    put_verb(store.as_ref(), "ws/a:z", "bob", false, false);
    let co = InProcessCoordinator::new(store.clone()).expect("coordinator");
    let mover = Recording { store: store.as_ref(), calls: RefCell::new(vec![]) };
    let env = Env {
        store: store.as_ref(),
        coordinator: &co,
        verbs: &mover,
        secrets_mount: None,
        updated_by: "op",
        lock_anchors,
        mark: crate::replay_floor::MarkSource::None,
    };
    let (held_tx, held_rx) = channel::<()>();
    let (done_tx, done_rx) = channel::<()>();
    let (seen_tx, seen_rx) = channel::<(String, bool)>();
    std::thread::scope(|s| {
        let (co, store) = (&co, &store);
        s.spawn(move || {
            use crate::coordinator::Coordinator;
            co.with_locks(&["ws/a"], &mut || {
                held_tx.send(()).unwrap();
                let finished = if until_done {
                    done_rx.recv_timeout(std::time::Duration::from_secs(10)).is_ok()
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    false
                };
                seen_tx.send((verb_owner(store.as_ref()), finished)).unwrap();
                Ok(())
            })
            .expect("hold the anchor");
        });
        held_rx.recv().expect("the anchor lock is held");
        let mut prog = Progress::default();
        run(&env, &req("bob", "alice", "ws/a", true, false), &mut prog, &mut |_| Ok(())).expect("run");
        let _ = done_tx.send(());
    });
    let (during, finished) = seen_rx.recv().unwrap();
    (during, verb_owner(store.as_ref()), finished)
}

fn run_takes_the_anchor_lock_when_lock_anchors() {
    let (during, after, _) = run_while_anchor_held(true, false);
    assert_eq!(during, "bob", "the verb moved while another holder had the anchor lock");
    assert_eq!(after, "alice", "the move completes once the anchor is released");
}

fn run_without_lock_anchors_takes_no_object_lock() {
    let (during, after, finished) = run_while_anchor_held(false, true);
    assert!(finished, "run must complete while the anchor lock is held (it takes no object lock)");
    assert_eq!((during.as_str(), after.as_str()), ("alice", "alice"));
}

/// The offline command on a filesystem store takes its mark from the durable log; a log it cannot read stops
/// the move rather than commit it unmarked (ADR-0158 D3).
fn move_object_owner_stops_when_the_durable_log_cannot_be_read() {
    let inner: Arc<dyn Store> = Arc::new(MemStore::new());
    let fault = FaultStore::new(inner);
    let store: Arc<dyn Store> = fault.clone();
    let co = InProcessCoordinator::new(store.clone()).expect("coordinator");
    put_obj(store.as_ref(), "a", Some("bob"));
    let _log = crate::events::EventBus::with_store(store.clone());
    fault.fail_get_attrs("@events/log");
    let r = move_object_owner(
        store.as_ref(),
        &co,
        "a",
        "bob",
        "alice",
        "op",
        &crate::replay_floor::MarkSource::Durable(store.as_ref()),
    );
    assert!(r.is_err(), "a faulting log must stop the move, got {r:?}");
    fault.heal();
    assert_eq!(owner(store.as_ref(), "a"), "bob");
    // Healed, the move records the log's epoch.
    assert_eq!(
        move_object_owner(
            store.as_ref(),
            &co,
            "a",
            "bob",
            "alice",
            "op",
            &crate::replay_floor::MarkSource::Durable(store.as_ref())
        ),
        Ok(true)
    );
    assert!(store.get_attrs("a").unwrap().contains_key("$replay-floor"));
}

#[test]
fn reown_rules_selection_and_move_object_owner_cases() {
    crate::tests::test_support::run_cases!(
        value_rules_give_the_routes_reason_text,
        selection_is_the_literal_prefix_on_a_segment_boundary,
        a_definition_is_selected_by_its_anchor,
        move_object_owner_moves_stamps_and_skips_a_changed_owner,
        move_object_owner_reports_a_failed_write,
        reown_verb_record_outcomes,
        a_failed_record_write_is_uncertain,
    );
}

#[test]
fn reown_run_ordering_dry_run_and_error_stopping_cases() {
    crate::tests::test_support::run_cases!(
        run_orders_verbs_then_objects_skips_slots_and_calls_on_item_after_commit,
        an_object_below_a_slot_moves_with_its_subtree,
        a_dry_run_counts_and_reports_items_but_moves_nothing_and_calls_no_mover,
        a_store_failing_part_way_stops_the_run_and_the_audit_text_says_so,
        the_audit_message_escapes_every_field,
        an_on_item_error_stops_the_run_after_the_committed_item,
        an_on_item_error_on_the_first_object_stops_a_dry_run_and_a_real_move,
    );
}

#[test]
fn reown_cap_anchor_lock_and_durable_log_cases() {
    crate::tests::test_support::run_cases!(
        move_object_owner_moves_the_count_past_the_cap,
        run_takes_the_anchor_lock_when_lock_anchors,
        run_without_lock_anchors_takes_no_object_lock,
        move_object_owner_stops_when_the_durable_log_cannot_be_read,
    );
}
