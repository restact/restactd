//! A composition tree shares one fuel budget (ADR-0162 H18). The runtime build lends its frame's
//! fuel to the host through `restactd:wasm-runner/fuel` when its verb composes, takes back what the
//! host hands it, and reports what it did not use when it ends. The host's ledger turns that into the
//! rule restactd keeps natively: one pool per tree, every frame under its own verb's fuel.
use std::sync::{Arc, Mutex, OnceLock};

use wasm_runner_harness::fixtures::{self, FUEL};
use wasm_runner_harness::frame;
use wasm_runner_harness::tree::{DirectTree, Event, Ledger, Mode, Restactd, Tree};
use wasm_runner_harness::bindings::rest_act::plugin::compose::CallLimits;
use wasm_runner_harness::doubles::Failure;
use wasm_runner_harness::{Doubles, Pair, Reply};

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
fn runtime_imports_pin_fuel_and_verbs_cannot_import_fuel() {
    let imports = Pair::get().runner_imports();
    assert!(imports.iter().any(|i| i == FUEL_IMPORT), "{imports:?}");
    // `fuel` takes `call-limits` from `compose`, so that instance is named for the type alone: the runner
    // must still import none of its functions.
    for name in imports.iter().filter(|i| i.starts_with("rest-act:plugin/compose")) {
        assert_eq!(Pair::get().runner_imported_functions(name), Vec::<String>::new(), "{name}");
    }
    // The verb-facing world, with `compose` for its type alone, plus `fuel` and the WASI interfaces the
    // runtime build's own code pulls in: nothing else may appear or go missing, or a verb's world would stop being linkable.
    let want = [
        "rest-act:plugin/compose@0.1.0",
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

    // Verbs cannot import the fuel interface on either side.
    let component = fixtures::importing(FUEL_IMPORT);
    let e = Pair::get().validate(&component).expect_err("runner must refuse");
    assert_eq!(e.code, "disallowed-import");
    assert_eq!(e.message, frame::disallowed_import_message(FUEL_IMPORT));
    // restactd's own engine shape refuses it too, so a verb is never run on a host that links it.
    assert_eq!(wasm_runner_harness::direct::Direct::get().precheck(&component).expect_err("direct refuses").code, "disallowed-import");
}

#[test]
fn tree_budget_enforcement_charging_and_child_verb_cap() {
    // Over budget answers cpu-budget.
    let budget = k() + k() / 2;
    for (name, input) in [("burn then compose", burn_then_call()), ("compose then burn", call_then_burn())] {
        let tree = demo_tree(budget);
        let out = tree.run("burn:a", &input);
        assert_eq!(out.err().code, "cpu-budget", "{name}: {:?}", out.events);
        conserved(&tree.ledger());
    }

    // Within budget charges the sum.
    let budget = 3 * k();
    let tree = demo_tree(budget);
    let out = tree.run("burn:a", &burn_then_call());
    assert_eq!(out.ok(), format!("burned {N}").as_bytes());
    let grants = out.grants();
    assert_eq!(grants.len(), 2, "{:?}", out.events);
    let (root_grant, child_grant) = (grants[0].2, grants[1].2);
    assert_eq!(root_grant, budget);
    let lends = out.lends();
    assert_eq!(lends.len(), 1);
    let lent = lends[0].1;
    let root_spent = root_grant - lent;
    assert!((k()..=k() + slack()).contains(&root_spent), "spent {root_spent}, K {}", k());
    assert_eq!(child_grant, lent);
    let backs = out.backs();
    assert_eq!(backs.len(), 1);
    let child_spent = lent - backs[0].1;
    assert!((k()..=k() + slack()).contains(&child_spent), "child_spent {child_spent}");
    assert!((2 * k()..=2 * k() + 2 * slack()).contains(&out.consumed), "consumed {}", out.consumed);
    conserved(&tree.ledger());

    // Child stays under its own verb fuel.
    let demo = fixtures::demo();
    let (budget, child_fuel) = (10 * k(), k() / 2);
    let tree = Tree::new(budget, Mode::Tree).route("burn:a", &demo, FUEL).route("burn:c", &demo, child_fuel);
    let out = tree.run("burn:a", &format!("burncall {N} burn:c burn {N}"));
    assert_eq!(out.err().code, "cpu-budget", "{:?}", out.events);
    assert_eq!(out.grants().last().map(|g| (g.1.as_str(), g.2)), Some(("burn:c", child_fuel)));

    // The host contract: the parent resumes with its loan less what the child held and spent.
    let mut l = Ledger::new(budget, Mode::Tree);
    let (root, grant) = l.start("burn:a", FUEL).expect("a grant");
    let lent = l.lend(root, grant - 1000);
    let (child, cg) = l.start("burn:c", child_fuel).expect("a grant");
    assert_eq!(cg, child_fuel);
    l.settle(child, 0);
    assert_eq!(l.reclaim(root, lent), lent - child_fuel);
}

#[test]
fn settle_invariants_handed_cpu_budget_and_withheld_compose() {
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
        ("fuel spent while instantiating", fixtures::core_verb("(func $s (loop $l (br $l))) (start $s)", "i32.const 0"), "", small, fixtures::MEMORY, Some("cpu-budget"), false),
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
        assert!(left <= grant, "{what}");
        assert_eq!(left > 0, spare, "{what}");
        conserved(&tree.ledger());
    }

    // A frame whose child ran out of fuel, and the frame that called it.
    let tree = Tree::new(10 * k(), Mode::Tree).route("burn:a", &demo, FUEL).route("burn:c", &demo, k() / 2);
    let out = tree.run("burn:a", &format!("burncall 1000 burn:c burn {N}"));
    assert_eq!(out.err().code, "cpu-budget", "{:?}", out.events);
    // The verb returned its child's error as it was handed it; the runner must not read that as the
    // verb forging a code only the host may raise.
    assert_settled_once(&out.events, "composed child cpu-budget");

    // Withheld compose returns full loan.
    let tree = demo_tree(10 * k()).withholding_compose();
    let out = tree.run("burn:a", "call burn:b echo x");
    assert_eq!(out.err().code, "forbidden", "{:?}", out.err());
    assert_eq!(out.grants().len(), 1);

    // The host contract, called as the runner would: the whole loan comes back and nothing is spent.
    let tree = Tree::new(1000, Mode::Tree).route("burn:b", &demo, 600).withholding_compose();
    let (frame, grant) = tree.ledger().start("burn:a", 600).expect("a grant");
    let (reply, back) = tree.fuel_compose(frame, "burn:b", b"echo x", 400);
    assert_eq!(reply.expect_err("refused").0, "forbidden");
    assert_eq!(back, 400);
    let l = tree.ledger();
    assert_eq!((l.pool(), l.held(frame)), (1000 - grant, 400));
}

/// Run the probe through the runtime build under `fuel`, with `metered` answering its limited compose.
/// The answer, and each loan the runner made.
fn limited(
    fuel: u64,
    input: &str,
    metered: impl Fn(u64) -> (Result<Vec<u8>, Failure>, u64) + Send + 'static,
) -> (Reply, Vec<u64>) {
    let env = fixtures::compiled(&fixtures::probe());
    let loans = Arc::new(Mutex::new(Vec::new()));
    let seen = loans.clone();
    let doubles = Doubles::default().with_metered(move |_, _, _, lent| {
        seen.lock().expect("loans").push(lent);
        metered(lent)
    });
    let reply = Pair::get().run_envelope(&env, fuel, fixtures::MEMORY, input.as_bytes(), doubles);
    assert_eq!(reply.trace.of("compose.invoke-limited(").len(), 1, "{input}: {:?}", reply.trace);
    let loans = loans.lock().expect("loans").clone();
    (reply, loans)
}

#[test]
fn limited_compose_lends_the_whole_store_and_takes_back_at_most_the_loan() {
    const F: u64 = 20_000_000;
    // More work than F pays for, and far less than F.
    let (big, small) = (100_000_000u64, 1_000u64);
    let ok = |back: fn(u64) -> u64| move |lent: u64| (Ok(b"child".to_vec()), back(lent));
    let burn = |limits: &str, n: u64| format!("compose-limited-burn v {limits} {n}");

    let (r, loans) = limited(F, &burn("5,-", small), ok(|lent| lent));
    assert_eq!(r.ok(), b"ok:child|done");
    assert!(loans[0] > F / 2 && loans[0] < F, "the whole of the frame's remaining fuel is lent: {loans:?}");

    // A limit, however small, tightens the child only: it is not what the frame lends.
    let (_, one) = limited(F, &burn("0000000001,-", small), ok(|lent| lent));
    let (_, many) = limited(F, &burn("9999999999,-", small), ok(|lent| lent));
    assert_eq!(one, many);
    assert!(one[0] > F / 2, "{one:?}");

    // A host that hands back more than was lent mints no fuel.
    let (r, _) = limited(F, &burn("5,-", big), ok(|_| u64::MAX));
    assert_eq!(r.err().code, "cpu-budget");
    // Nothing handed back leaves nothing to run on.
    let (r, _) = limited(F, &burn("5,-", small), ok(|_| 0));
    assert_eq!(r.err().code, "cpu-budget");

    // A passed call limit is the verb's to handle: it goes on with what was handed back.
    let (r, loans) = limited(F, &burn("5,-", 100_000), |lent| {
        (Err(("call-limit".into(), "the call passed its fuel limit".into())), lent)
    });
    assert_eq!(r.ok(), b"err:call-limit:the call passed its fuel limit|done");
    assert_eq!(loans.len(), 1);
}

/// The probe as `probe:a` and `probe:b`, the demo as `burn:b` under `FUEL` and as `burn:c` under half of `burn N`.
fn limited_tree() -> Tree {
    let (probe, demo) = (fixtures::probe(), fixtures::demo());
    Tree::new(FUEL, Mode::Tree)
        .route("probe:a", &probe, FUEL)
        .route("probe:b", &probe, FUEL)
        .route("burn:b", &demo, FUEL)
        .route("burn:c", &demo, k() / 2)
}

/// `probe:a` makes one limited call, is answered, and then works on. What it answered, and the tree's events.
fn call_under(limits: &str, verb: &str, input: &str) -> (String, wasm_runner_harness::tree::Outcome) {
    let tree = limited_tree();
    let out = tree.run("probe:a", &format!("compose-limited-burn {verb} {limits} 1000 {input}"));
    conserved(&tree.ledger());
    assert_settled_once(&out.events, input);
    (String::from_utf8_lossy(out.ok()).into_owned(), out)
}

#[test]
fn a_call_inside_its_fuel_limit_is_charged_what_it_used() {
    let (answer, out) = call_under(&format!("{},7", 3 * k()), "burn:b", &format!("burn {N}"));
    assert_eq!(answer, format!("ok:burned {N}|done"));
    assert_eq!(out.grants()[1].2, 3 * k(), "the child's pool is the limit: {:?}", out.events);
    let spent = out.lends()[0].1 - out.backs()[0].1;
    assert!((k()..=k() + slack()).contains(&spent), "spent {spent}, K {}", k());
}

#[test]
fn a_call_over_its_fuel_limit_is_call_limit_and_the_caller_goes_on() {
    let limit = k() / 2;
    let (answer, out) = call_under(&format!("{limit},-"), "burn:b", &format!("burn {N}"));
    assert_eq!(answer, "err:call-limit:the call used up its fuel limit|done", "{:?}", out.events);
    assert_eq!(out.grants()[1].2, limit, "{:?}", out.events);
    assert_eq!(out.backs()[0].1, out.lends()[0].1 - limit, "the caller loses the limit and no more: {:?}", out.events);
    assert!((limit..limit + k() / 4).contains(&out.consumed), "consumed {}", out.consumed);
}

#[test]
fn a_child_out_of_its_own_verbs_fuel_inside_the_limit_stays_cpu_budget() {
    let (answer, out) = call_under(&format!("{},-", 9 * k()), "burn:c", &format!("burn {N}"));
    assert!(answer.starts_with("err:cpu-budget:"), "{answer}: {:?}", out.events);
}

#[test]
fn a_limit_covers_the_calls_below_and_a_wider_one_inside_it_does_not_widen_it() {
    let limit = k() / 2;
    let below = format!("compose-limited burn:b {},- burn {N}", 9 * k());
    let (answer, out) = call_under(&format!("{limit},-"), "probe:b", &below);
    assert_eq!(answer, "err:call-limit:the call used up its fuel limit|done", "{:?}", out.events);
    let grants = out.grants();
    assert_eq!(grants.len(), 3, "{:?}", out.events);
    assert!(grants[2].2 < limit, "the grandchild draws on the outer call's pool: {:?}", out.events);
}

#[test]
fn a_child_holding_the_whole_call_pool_can_fund_a_grandchild() {
    let (answer, out) = call_under(&format!("{},-", 3 * k()), "probe:b", &format!("compose burn:b burn {N}"));
    assert_eq!(answer, format!("ok:burned {N}|done"), "{:?}", out.events);
    let grants = out.grants();
    assert_eq!(grants.len(), 3, "{:?}", out.events);
    assert!(grants[2].2 > k() && grants[2].2 < 3 * k(), "the grandchild draws on the call's pool: {:?}", out.events);
}

#[test]
fn an_inner_limit_applies_inside_an_outer_one() {
    let inner = format!("compose-limited-burn burn:b {},- 10 burn {N}", k() / 2);
    let (answer, out) = call_under(&format!("{},-", 3 * k()), "probe:b", &inner);
    assert_eq!(answer, "ok:err:call-limit:the call used up its fuel limit|done|done", "{:?}", out.events);
    assert_eq!(out.grants()[2].2, k() / 2, "{:?}", out.events);
    // The inner call spent its own limit; the two probes add little to it.
    assert!((k() / 2..k()).contains(&out.consumed), "consumed {}", out.consumed);
}

#[test]
fn a_nested_limited_call_takes_from_the_call_around_it_and_returns_the_rest_there() {
    let mut l = Ledger::new(1000, Mode::Tree);
    let (root, g) = l.start("a", 1000).unwrap();
    let loan = l.lend(root, g);
    assert!(l.open_call(600));
    let (mid, mg) = l.start("b", 1000).unwrap();
    assert_eq!(mg, 600);
    let inner = l.lend(mid, 500); // b burned 100
    assert!(l.open_call(200));
    let (leaf, lg) = l.start("c", 1000).unwrap();
    assert_eq!(lg, 200);
    l.settle(leaf, 150); // c burned 50
    assert!(!l.close_call());
    assert_eq!(l.reclaim(mid, inner), 450, "the rest went back to the call around it");
    l.settle(mid, 450);
    assert!(!l.close_call());
    assert_eq!(l.reclaim(root, loan), 850);
    l.settle(root, 850);
    assert_eq!((l.pool(), l.consumed()), (850, 150));
}

#[test]
fn a_child_that_never_settles_inside_a_limited_call_stays_charged() {
    let mut l = Ledger::new(1000, Mode::Tree);
    let (root, g) = l.start("a", 1000).unwrap();
    let loan = l.lend(root, g);
    assert!(l.open_call(300));
    assert_eq!(l.start("b", 1000).unwrap().1, 300);
    assert!(l.close_call(), "the child holds all of the call's fuel");
    assert_eq!(l.reclaim(root, loan), 700);
    l.settle(root, 700);
    assert_eq!(l.consumed(), 300);
    conserved(&l);
}

#[test]
fn a_call_limit_the_host_never_answered_is_refused() {
    let forged = frame::forged_sentence("call-limit", "m");
    let (answer, _) = call_under(&format!("{},-", 3 * k()), "probe:b", "forge call-limit m");
    assert_eq!(answer, format!("err:invalid-input:{forged}|done"));
    for input in ["forge call-limit m", "compose probe:b forge call-limit m"] {
        let out = limited_tree().run("probe:a", input);
        assert_eq!((out.err().code.as_str(), out.err().message.as_str()), ("invalid-input", forged.as_str()), "{input}");
    }
}

#[test]
fn bad_limits_are_answered_before_the_verb_is_looked_up() {
    let (answer, out) = call_under("0,-", "probe:none", "x");
    assert!(answer.starts_with("err:invalid-input:"), "{answer}");
    assert_eq!(out.grants().len(), 1, "{:?}", out.events);
    assert_eq!(out.backs()[0].1, out.lends()[0].1, "{:?}", out.events);
}

#[test]
fn a_verb_that_returns_the_call_limit_it_was_answered_fails_its_caller_with_cpu_budget() {
    let inner = format!("compose-limited burn:b {},- burn {N}", k() / 2);
    let (answer, out) = call_under("-,60000", "probe:b", &inner);
    assert_eq!(answer, "err:cpu-budget:a call of this verb used up its fuel limit|done", "{:?}", out.events);
}

#[test]
fn a_call_that_got_less_than_its_limit_ends_in_cpu_budget() {
    let tree = Tree::new(2 * k(), Mode::Tree).route("burn:b", &fixtures::demo(), FUEL);
    let (caller, grant) = tree.ledger().start("probe:a", FUEL).expect("a grant");
    let limits = CallLimits { fuel: Some(9 * k()), wall_ms: None };
    let (reply, back) = tree.fuel_compose_limited(caller, "burn:b", format!("burn {}", 5 * N).as_bytes(), limits, grant);
    assert_eq!(reply.expect_err("the tree's budget ran out").0, "cpu-budget");
    assert_eq!(back, 0);
    conserved(&tree.ledger());
}

#[test]
fn a_refused_compose_is_answered_before_the_limits_are_read() {
    let tree = Tree::new(1000, Mode::Tree).withholding_compose();
    let (caller, _) = tree.ledger().start("probe:a", 600).expect("a grant");
    let limits = CallLimits { fuel: Some(0), wall_ms: None };
    let (reply, back) = tree.fuel_compose_limited(caller, "burn:b", b"echo x", limits, 400);
    assert_eq!((reply.expect_err("refused").0.as_str(), back), ("forbidden", 400));
}

#[test]
fn a_limit_without_a_member_or_with_a_zero_is_invalid_input_and_runs_nothing() {
    for limits in ["-,-", "0,-", "-,0", "0,7", "5,0"] {
        let (answer, out) = call_under(limits, "burn:b", "echo ran");
        assert!(answer.starts_with("err:invalid-input:"), "{limits}: {answer}");
        assert_eq!(out.grants().len(), 1, "{limits}: {:?}", out.events);
        assert_eq!(out.backs()[0].1, out.lends()[0].1, "{limits}: {:?}", out.events);
    }
}

#[test]
fn ledger_clamping_pre_store_failure_spent_tree_and_restactd_parity() {
    // Clamping invariants.
    let mut l = Ledger::new(1000, Mode::Tree);
    // A loan above what the frame holds is cut to it.
    let (f, grant) = l.start("v", 100).unwrap();
    assert_eq!((grant, l.lend(f, 500)), (100, 100));
    assert_eq!((l.pool(), l.held(f)), (1000, 0));
    conserved(&l);

    let mut l = Ledger::new(1000, Mode::Tree);
    let (f, _) = l.start("v", 100).unwrap();
    // A report above what the frame holds is cut to it, and a second report adds nothing.
    l.settle(f, 999_999);
    assert_eq!(l.pool(), 1000);
    l.settle(f, 999_999);
    assert_eq!((l.pool(), l.held(f)), (1000, 0));
    conserved(&l);

    let mut l = Ledger::new(1000, Mode::Tree);
    let (f, _) = l.start("v", 100).unwrap();
    // A frame that never settles stays charged.
    assert_eq!((l.pool(), l.held(f), l.consumed()), (900, 100, 100));
    conserved(&l);

    // What a child leaves in the pool is all the parent can take back.
    let mut l = Ledger::new(300, Mode::Tree);
    let (root, g) = l.start("a", 300).unwrap();
    let loan = l.lend(root, g);
    let (child, cg) = l.start("b", 1000).unwrap();
    assert_eq!(cg, 300);
    l.settle(child, 0);
    assert_eq!(l.reclaim(root, loan), 0);
    conserved(&l);

    // A spent pool sends no frame.
    let mut l = Ledger::new(100, Mode::Tree);
    assert!(l.start("a", 100).is_some());
    assert!(l.start("b", 100).is_none());
    assert_eq!(l.events().last(), Some(&Event::Refused { verb: "b".into() }));
    assert!(l.start("c", 0).is_none());

    // Without the ledger every frame gets its verb's fuel, and nothing is lent or credited.
    let mut l = Ledger::new(100, Mode::PerFrame);
    assert_eq!(l.start("a", 5000).map(|g| g.1), Some(5000));
    assert_eq!((l.lend(0, 70), l.reclaim(0, 70)), (70, 70));
    l.settle(0, 1);
    assert_eq!(l.pool(), 100);

    // Pre-store failure does not settle and stays charged.
    let tree = demo_tree(10 * k()).with_wrong_hash();
    let out = tree.run("burn:a", "echo hi");
    assert_eq!((out.err().code.as_str(), out.err().message.as_str()), ("internal", "artifact integrity check failed"));
    let grants = out.grants();
    assert_eq!(grants.len(), 1);
    assert!(out.settles().is_empty());
    assert_eq!(out.consumed, grants[0].2);
    // The host charges the grant of a frame that never settles.
    assert_eq!(tree.ledger().held(grants[0].0), grants[0].2);
    conserved(&tree.ledger());

    // Spent tree sends no frame.
    let out = demo_tree(0).run("burn:a", "echo hi");
    assert_eq!(out.err().code, "cpu-budget");
    assert_eq!(out.events, [Event::Refused { verb: "burn:a".into() }]);

    // Ledger matches restactd's lend/reclaim across 5 trees.
    // Both sides of the ledger comparison run natively, so it holds the ledger to restactd's algorithm
    // and says nothing of the runner pair. The pair's own outcome for each tree is held to restactd's
    // answer too (its fuel is not compared exactly: test 3 bounds how far the two engines drift).
    let demo = fixtures::demo();
    let (b15, b3) = (k() + k() / 2, 3 * k());
    for (what, budget, input, code) in [
        // (what, budget, input, the code it must end with)
        ("burn then compose, over budget", b15, burn_then_call(), Some("cpu-budget")),
        ("compose then burn, over budget", b15, call_then_burn(), Some("cpu-budget")),
        ("burn then compose, within budget", b3, burn_then_call(), None),
        ("compose then burn, within budget", b3, call_then_burn(), None),
        ("a call chain", b3, format!("call burn:b call burn:b burn {N}"), None),
    ] {
        let make = |fuel: Arc<dyn wasm_runner_harness::tree::Fuel>| DirectTree::new(fuel).route("burn:a", &demo, FUEL).route("burn:b", &demo, FUEL);
        let ours = make(Arc::new(Mutex::new(Ledger::new(budget, Mode::Tree)))).run("burn:a", &input);
        let theirs = make(Arc::new(Restactd::new(budget))).run("burn:a", &input);
        match code {
            None => assert!(ours.0.is_ok(), "{what}: {:?}", ours.0),
            Some(c) => assert_eq!(ours.0.as_ref().expect_err("over budget").code, c, "{what}"),
        }
        assert_eq!(ours.0, theirs.0, "{what}");
        assert_eq!(ours.1, theirs.1, "{what}");
        assert!(ours.1 <= budget, "{what}");

        let pair = demo_tree(budget).run("burn:a", &input);
        match (&pair.result, &theirs.0) {
            (Ok(p), Ok(t)) => assert_eq!(p, t, "{what}"),
            (Err(p), Err(t)) => assert_eq!(p.code, t.code, "{what}"),
            (p, t) => panic!("{what}: pair={p:?} restactd={t:?}"),
        }
    }
}
