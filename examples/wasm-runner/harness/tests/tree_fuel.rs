//! A composition tree shares one fuel budget (ADR-0162 H18). The runtime build lends its frame's
//! fuel to the host through `restactd:wasm-runner/fuel` when its verb composes, takes back what the
//! host hands it, and reports what it did not use when it ends. The host's ledger turns that into the
//! rule restactd keeps natively: one pool per tree, every frame under its own verb's fuel.
use std::sync::{Arc, Mutex, OnceLock};

use wasm_runner_harness::fixtures::{self, FUEL};
use wasm_runner_harness::frame;
use wasm_runner_harness::tree::{DirectTree, Event, Ledger, Mode, Restactd, Tree};
use wasm_runner_harness::Pair;

const N: u64 = 1_000_000;
const FUEL_IMPORT: &str = "restactd:wasm-runner/fuel@0.1.0";
/// The WASI release the runtime build's std links; the calibration host binds the same set (calibration/node/lib.mjs).
const WASI: &str = "0.2.12";

/// What `burn N` costs one frame, measured natively so the tree is sized from a real figure.
fn k() -> u64 {
    static K: OnceLock<u64> = OnceLock::new();
    *K.get_or_init(|| Tree::cost_of(&fixtures::demo(), &format!("burn {N}")))
}

/// A little more than the fixed work a frame does around its burn.
fn slack() -> u64 {
    k() / 100
}

fn demo_tree(budget: u64) -> Tree {
    let demo = fixtures::demo();
    Tree::new(budget, Mode::Tree).route("burn:a", &demo, FUEL).route("burn:b", &demo, FUEL)
}

/// Fuel never appears from nowhere: what the pool and the frames hold never exceeds the budget.
fn conserved(l: &Ledger) {
    assert!(l.pool() + l.held_total() <= l.budget(), "fuel appeared from nowhere: {:?}", l.events());
}

fn burn_then_call() -> String {
    format!("burncall {N} burn:b burn {N}")
}

fn call_then_burn() -> String {
    format!("callburn {N} burn:b burn {N}")
}

#[test]
fn the_runtime_build_imports_fuel_and_not_compose() {
    let imports = Pair::get().runner_imports();
    assert!(imports.iter().any(|i| i == FUEL_IMPORT), "the runtime build must import {FUEL_IMPORT}: {imports:?}");
    assert!(
        !imports.iter().any(|i| i.starts_with("rest-act:plugin/compose")),
        "the runtime build serves the verb's compose itself and must not import it: {imports:?}"
    );
    // The verb-facing world minus compose, plus `fuel` and the WASI interfaces the runtime build's own
    // code pulls in: nothing else may appear or go missing, or a verb's world would stop being linkable.
    let want = [
        "rest-act:plugin/event@0.1.0",
        "rest-act:plugin/host@0.1.0",
        "rest-act:plugin/identity@0.1.0",
        "rest-act:plugin/llm@0.1.0",
        "rest-act:plugin/object@0.1.0",
        "rest-act:plugin/request@0.1.0",
        "rest-act:plugin/response@0.1.0",
        "rest-act:plugin/types@0.1.0",
        FUEL_IMPORT,
    ];
    let wasi = [
        "cli/environment", "cli/exit", "cli/stderr", "cli/stdin", "cli/stdout", "cli/terminal-input", "cli/terminal-output",
        "cli/terminal-stderr", "cli/terminal-stdin", "cli/terminal-stdout", "clocks/monotonic-clock", "clocks/wall-clock",
        "filesystem/preopens", "filesystem/types", "io/error", "io/poll", "io/streams", "random/insecure-seed", "random/insecure",
        "random/random",
    ]
    .map(|i| format!("wasi:{i}@{WASI}"));
    let wasi: Vec<&str> = wasi.iter().map(String::as_str).collect();
    let mut want: Vec<&str> = want.into_iter().chain(wasi).collect();
    want.sort_unstable();
    let mut got: Vec<&str> = imports.iter().map(String::as_str).collect();
    got.sort_unstable();
    assert_eq!(got, want);
}

#[test]
fn a_tree_over_its_budget_answers_cpu_budget() {
    let budget = k() + k() / 2;
    for (name, input) in [("burn then compose", burn_then_call()), ("compose then burn", call_then_burn())] {
        let tree = demo_tree(budget);
        let out = tree.run("burn:a", &input);
        assert_eq!(out.err().code, "cpu-budget", "{name}: two K-sized frames must not both run under 1.5K: {:?}", out.events);
        conserved(&tree.ledger());
    }
}

#[test]
fn a_tree_within_its_budget_charges_the_sum() {
    let budget = 3 * k();
    let tree = demo_tree(budget);
    let out = tree.run("burn:a", &burn_then_call());
    assert_eq!(out.ok(), format!("burned {N}").as_bytes());

    let grants = out.grants();
    assert_eq!(grants.len(), 2, "a root and one child: {:?}", out.events);
    let (root_grant, child_grant) = (grants[0].2, grants[1].2);
    assert_eq!(root_grant, budget, "the root is granted the pool");

    let lends = out.lends();
    assert_eq!(lends.len(), 1, "the root composes once: {:?}", out.events);
    let lent = lends[0].1;
    let root_spent = root_grant - lent;
    assert!((k()..=k() + slack()).contains(&root_spent), "the root burned K before it lent: spent {root_spent}, K {}", k());
    assert_eq!(child_grant, lent, "the child draws on what the tree has left: B minus the root's spend at the call");

    let backs = out.backs();
    assert_eq!(backs.len(), 1, "{:?}", out.events);
    let child_spent = lent - backs[0].1;
    assert!((k()..=k() + slack()).contains(&child_spent), "the root resumes with the loan less the child's spend: {child_spent}");

    assert!((2 * k()..=2 * k() + 2 * slack()).contains(&out.consumed), "consumed {} is the two frames' sum, K {}", out.consumed, k());
    conserved(&tree.ledger());
}

#[test]
fn the_child_stays_under_its_own_verb_fuel() {
    let demo = fixtures::demo();
    let (budget, child_fuel) = (10 * k(), k() / 2);
    let tree = Tree::new(budget, Mode::Tree).route("burn:a", &demo, FUEL).route("burn:c", &demo, child_fuel);
    let out = tree.run("burn:a", &format!("burncall {N} burn:c burn {N}"));
    assert_eq!(out.err().code, "cpu-budget", "{:?}", out.events);
    let grants = out.grants();
    assert_eq!(grants.last().map(|g| (g.1.as_str(), g.2)), Some(("burn:c", child_fuel)), "the child gets its own verb's fuel, not the whole pool");

    // The host contract: the parent resumes with its loan less what the child held and spent.
    let mut l = Ledger::new(budget, Mode::Tree);
    let (root, grant) = l.start("burn:a", FUEL).expect("a grant");
    let lent = l.lend(root, grant - 1000);
    let (child, cg) = l.start("burn:c", child_fuel).expect("a grant");
    assert_eq!(cg, child_fuel);
    l.settle(child, 0);
    assert_eq!(l.reclaim(root, lent), lent - child_fuel);
}

/// Every frame the tree started settled exactly once, whatever it ended with.
fn assert_settled_once(events: &[Event], what: &str) {
    let frames: Vec<usize> = events.iter().filter_map(|e| if let Event::Grant { frame, .. } = e { Some(*frame) } else { None }).collect();
    assert!(!frames.is_empty(), "{what}: no frame ran");
    for f in frames {
        let n = events.iter().filter(|e| matches!(e, Event::Settle { frame, .. } if *frame == f)).count();
        assert_eq!(n, 1, "{what}: frame {f} settled {n} times: {events:?}");
    }
}

#[test]
fn settle_runs_once_per_run_on_every_outcome() {
    let demo = fixtures::demo();
    let small = 1_000_000u64;
    /// (what, verb, input, fuel, memory, the code it ends with, whether any fuel is left)
    type Case<'a> = (&'a str, Vec<u8>, &'a str, u64, u64, Option<&'a str>, bool);
    let cases: Vec<Case> = vec![
        ("ok", demo.clone(), "echo hi", FUEL, fixtures::MEMORY, None, true),
        ("err", demo.clone(), "bogus", FUEL, fixtures::MEMORY, Some("unknown-command"), true),
        ("cpu-budget", demo.clone(), "loop", small, fixtures::MEMORY, Some("cpu-budget"), false),
        ("memory-limit", demo.clone(), "grow 8", FUEL, 4 * 1024 * 1024, Some("memory-limit"), true),
        ("trap", fixtures::core_verb("", "unreachable"), "", FUEL, fixtures::MEMORY, Some("trap"), true),
        (
            "fuel spent while instantiating",
            fixtures::core_verb("(func $s (loop $l (br $l))) (start $s)", "i32.const 0"),
            "",
            small,
            fixtures::MEMORY,
            Some("cpu-budget"),
            false,
        ),
    ];
    for (what, wasm, input, fuel, memory, code, spare) in cases {
        let tree = Tree::new(FUEL, Mode::Tree).route_with_memory("v", &wasm, fuel, memory);
        let out = tree.run("v", input);
        match code {
            None => assert!(out.result.is_ok(), "{what}: {:?}", out.result),
            Some(c) => assert_eq!(out.err().code, c, "{what}"),
        }
        assert_settled_once(&out.events, what);
        let (grant, left) = (out.grants()[0].2, out.settles()[0].1);
        assert!(left <= grant, "{what}: left {left} of {grant}");
        assert_eq!(left > 0, spare, "{what}: a frame that ran out of fuel reports 0 and one that did not reports its remainder");
        conserved(&tree.ledger());
    }

    // A frame whose child ran out of fuel, and the frame that called it.
    let tree = Tree::new(10 * k(), Mode::Tree).route("burn:a", &demo, FUEL).route("burn:c", &demo, k() / 2);
    let out = tree.run("burn:a", &format!("burncall 1000 burn:c burn {N}"));
    assert_eq!(out.err().code, "cpu-budget", "{:?}", out.events);
    assert_settled_once(&out.events, "a composed child that ran out of fuel");
}

#[test]
fn a_handed_cpu_budget_passes_up() {
    let demo = fixtures::demo();
    let tree = Tree::new(10 * k(), Mode::Tree).route("burn:a", &demo, FUEL).route("burn:c", &demo, k() / 2);
    let out = tree.run("burn:a", &format!("burncall 1000 burn:c burn {N}"));
    // The verb returned its child's error as it was handed it; the runner must not read that as the
    // verb forging a code only the host may raise.
    assert_eq!(out.err().code, "cpu-budget", "{:?}", out.err());
}

#[test]
fn a_withheld_compose_lends_back_in_full() {
    let demo = fixtures::demo();
    let tree = demo_tree(10 * k()).withholding_compose();
    let out = tree.run("burn:a", "call burn:b echo x");
    assert_eq!(out.err().code, "forbidden", "{:?}", out.err());
    assert_eq!(out.grants().len(), 1, "a refused compose runs no child: {:?}", out.events);

    // The host contract, called as the runner would: the whole loan comes back and nothing is spent.
    let tree = Tree::new(1000, Mode::Tree).route("burn:b", &demo, 600).withholding_compose();
    let (frame, grant) = tree.ledger().start("burn:a", 600).expect("a grant");
    let (reply, back) = tree.fuel_compose(frame, "burn:b", b"echo x", 400);
    assert_eq!(reply.expect_err("refused").0, "forbidden");
    assert_eq!(back, 400, "the caller resumes with r");
    let l = tree.ledger();
    assert_eq!((l.pool(), l.held(frame)), (1000 - grant, 400), "the loan went to the pool and came back whole");
}

#[test]
fn the_ledger_clamps_what_a_runner_reports() {
    // A loan above what the frame holds is cut to it.
    let mut l = Ledger::new(1000, Mode::Tree);
    let (f, grant) = l.start("v", 100).expect("a grant");
    assert_eq!(grant, 100);
    assert_eq!(l.lend(f, 500), 100);
    assert_eq!((l.pool(), l.held(f)), (1000, 0));
    conserved(&l);

    // A report above what the frame holds is cut to it, and a second report adds nothing.
    let mut l = Ledger::new(1000, Mode::Tree);
    let (f, _) = l.start("v", 100).expect("a grant");
    l.settle(f, 999_999);
    assert_eq!(l.pool(), 1000, "the pool never exceeds the budget");
    l.settle(f, 999_999);
    assert_eq!((l.pool(), l.held(f)), (1000, 0), "a second settle adds nothing");
    conserved(&l);

    // A frame that never settles stays charged.
    let mut l = Ledger::new(1000, Mode::Tree);
    let (f, _) = l.start("v", 100).expect("a grant");
    assert_eq!((l.pool(), l.held(f), l.consumed()), (900, 100, 100));
    conserved(&l);

    // What a child leaves in the pool is all the parent can take back.
    let mut l = Ledger::new(300, Mode::Tree);
    let (root, g) = l.start("a", 300).expect("a grant");
    let loan = l.lend(root, g);
    let (child, cg) = l.start("b", 1000).expect("a grant");
    assert_eq!(cg, 300, "the child's grant is its verb's fuel or the pool, whichever is less");
    l.settle(child, 0);
    assert_eq!(l.reclaim(root, loan), 0, "nothing is left to hand back");
    conserved(&l);

    // A spent pool sends no frame.
    let mut l = Ledger::new(100, Mode::Tree);
    assert!(l.start("a", 100).is_some());
    assert!(l.start("b", 100).is_none());
    assert_eq!(l.events().last(), Some(&Event::Refused { verb: "b".into() }));
    assert!(l.start("c", 0).is_none(), "a verb whose own fuel is 0 gets no frame either");

    // Without the ledger every frame gets its verb's fuel, and nothing is lent or credited.
    let mut l = Ledger::new(100, Mode::PerFrame);
    assert_eq!(l.start("a", 5000).map(|g| g.1), Some(5000));
    assert_eq!(l.lend(0, 70), 70);
    assert_eq!(l.reclaim(0, 70), 70);
    l.settle(0, 1);
    assert_eq!(l.pool(), 100);
}

#[test]
fn a_failure_before_the_store_exists_does_not_settle() {
    let tree = demo_tree(10 * k()).with_wrong_hash();
    let out = tree.run("burn:a", "echo hi");
    assert_eq!(out.err().code, "internal", "{:?}", out.err());
    assert_eq!(out.err().message, "artifact integrity check failed");
    let grants = out.grants();
    assert_eq!(grants.len(), 1, "the frame was sent: {:?}", out.events);
    assert!(out.settles().is_empty(), "no store was built, so nothing settles: {:?}", out.events);
    // The host charges the grant of a frame that never settles.
    assert_eq!(out.consumed, grants[0].2, "the grant stays charged: {:?}", out.events);
    assert_eq!(tree.ledger().held(grants[0].0), grants[0].2);
    conserved(&tree.ledger());
}

#[test]
fn a_spent_tree_sends_no_frame() {
    let out = demo_tree(0).run("burn:a", "echo hi");
    assert_eq!(out.err().code, "cpu-budget");
    assert_eq!(out.events, [Event::Refused { verb: "burn:a".into() }], "no frame was sent");
}

#[test]
fn a_verb_cannot_import_the_fuel_interface() {
    let component = fixtures::importing(FUEL_IMPORT);
    let e = Pair::get().validate(&component).expect_err("the runner must refuse it");
    assert_eq!(e.code, "disallowed-import");
    assert_eq!(e.message, frame::disallowed_import_message(FUEL_IMPORT));
    // restactd's own engine shape refuses it too, so a verb is never run on a host that links it.
    match wasm_runner_harness::direct::Direct::get().precheck(&component) {
        Ok(_) => panic!("restactd's engine shape accepted {FUEL_IMPORT}"),
        Err(d) => assert_eq!(d.code, "disallowed-import"),
    }
}

/// Both sides of the ledger comparison run natively, so it holds the ledger to restactd's algorithm
/// and says nothing of the runner pair. The pair's own outcome for each tree is held to restactd's
/// answer too (its fuel is not compared exactly: test 3 bounds how far the two engines drift).
#[test]
fn the_ledger_matches_restactds_lend_and_reclaim() {
    let demo = fixtures::demo();
    let (b15, b3) = (k() + k() / 2, 3 * k());
    // (what, budget, input, the code it must end with)
    let trees: Vec<(&str, u64, String, Option<&str>)> = vec![
        ("burn then compose, over budget", b15, burn_then_call(), Some("cpu-budget")),
        ("compose then burn, over budget", b15, call_then_burn(), Some("cpu-budget")),
        ("burn then compose, within budget", b3, burn_then_call(), None),
        ("compose then burn, within budget", b3, call_then_burn(), None),
        ("a call chain", b3, format!("call burn:b call burn:b burn {N}"), None),
    ];
    for (what, budget, input, code) in trees {
        let tree = |fuel: Arc<dyn wasm_runner_harness::tree::Fuel>| DirectTree::new(fuel).route("burn:a", &demo, FUEL).route("burn:b", &demo, FUEL);
        let ours = tree(Arc::new(Mutex::new(Ledger::new(budget, Mode::Tree)))).run("burn:a", &input);
        let theirs = tree(Arc::new(Restactd::new(budget))).run("burn:a", &input);
        match code {
            None => assert!(ours.0.is_ok(), "{what}: {:?}", ours.0),
            Some(c) => assert_eq!(ours.0.as_ref().expect_err("over budget").code, c, "{what}"),
        }
        assert_eq!(ours.0, theirs.0, "{what}: the outcome");
        assert_eq!(ours.1, theirs.1, "{what}: the fuel consumed");
        assert!(ours.1 <= budget, "{what}: consumed {} of {budget}", ours.1);

        let pair = demo_tree(budget).run("burn:a", &input);
        match (&pair.result, &theirs.0) {
            (Ok(p), Ok(t)) => assert_eq!(p, t, "{what}: the pair's answer"),
            (Err(p), Err(t)) => assert_eq!(p.code, t.code, "{what}: the pair's code"),
            (p, t) => panic!("{what}: the pair answered {p:?} where restactd answers {t:?}"),
        }
    }
}
