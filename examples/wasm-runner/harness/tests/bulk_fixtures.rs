//! The bulk-operation calibration fixtures (the 512 MiB fill, copy, grow and instantiate), each a verb component that
//! does exactly one bulk op and returns. VALIDATE must accept each, each must declare the memory its op needs at the
//! inner cap, and each must finish under a fuel grant that covers the charge made after the op.
//!
//! The pair under test is the built one (`WASM_RUNNER_DIR`, else `target/wasm-runner`).
use wasm_runner_harness::calibration_shapes::{self as shapes, Bulk};
use wasm_runner_harness::fixtures::{repo_root, FUEL};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use wasm_runner_harness::{Doubles, Pair};
use wasmparser::{Parser, Payload};

const PAGE: u64 = 65_536;
const OPS: [(&str, Bulk); 4] = [("fill", Bulk::Fill), ("copy", Bulk::Copy), ("grow", Bulk::Grow), ("instantiate", Bulk::Instantiate)];

/// `limits.max_inner_memory` of wasm-runner.json: the cap every bulk op is sized to.
fn cap_bytes() -> u64 {
    let path = repo_root().join("examples/wasm-runner/wasm-runner.json");
    let json: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))).expect("JSON");
    json["limits"]["max_inner_memory"].as_u64().expect("limits.max_inner_memory")
}

/// (minimum, maximum) pages of every memory the component defines, across its nested core modules.
fn memories(wasm: &[u8]) -> Vec<(u64, Option<u64>)> {
    let mut out = Vec::new();
    for payload in Parser::new(0).parse_all(wasm) {
        if let Payload::MemorySection(reader) = payload.expect("a parseable fixture") {
            out.extend(reader.into_iter().map(|m| {
                let m = m.expect("memory type");
                (m.initial, m.maximum)
            }));
        }
    }
    out
}

#[test]
fn every_bulk_fixture_is_accepted_by_validate() {
    for (name, op) in OPS {
        let wasm = shapes::bulk(op);
        if let Err(e) = Pair::get().validate(&wasm) {
            panic!("VALIDATE refused the {name} fixture: {}: {}", e.code, e.message);
        }
    }
}

#[test]
fn the_fill_and_copy_fixtures_declare_a_memory_of_the_cap_to_work_on() {
    let pages = cap_bytes() / PAGE;
    for (name, op) in [("fill", Bulk::Fill), ("copy", Bulk::Copy)] {
        let m = memories(&shapes::bulk(op));
        assert!(m.iter().any(|(min, _)| *min >= pages), "{name}: no memory starts at {pages} pages: {m:?}");
    }
}

#[test]
fn the_grow_fixture_starts_at_one_page_and_may_grow_to_the_cap_in_one_op() {
    let pages = cap_bytes() / PAGE;
    let m = memories(&shapes::bulk(Bulk::Grow));
    assert!(m.iter().any(|(min, max)| *min == 1 && max.is_none_or(|x| x >= pages)), "grow: want a memory of 1 page that may reach {pages}: {m:?}");
}

#[test]
fn the_instantiate_fixture_declares_the_cap_as_its_initial_memory() {
    let pages = cap_bytes() / PAGE;
    let m = memories(&shapes::bulk(Bulk::Instantiate));
    assert!(m.iter().any(|(min, _)| *min == pages), "instantiate: no memory starts at exactly {pages} pages: {m:?}");
}

#[test]
fn every_bulk_fixture_returns_under_a_fuel_grant_that_covers_it() {
    let pair = Pair::get();
    for (name, op) in OPS {
        let env = pair.validate(&shapes::bulk(op)).unwrap_or_else(|e| panic!("{name}: VALIDATE refused: {}: {}", e.code, e.message));
        let reply = pair.run_envelope(&env, FUEL, cap_bytes(), b"", Doubles::default());
        if let Err(e) = &reply.result {
            panic!("the {name} fixture did not return with fuel to spare: {}: {}", e.code, e.message);
        }
    }
}

/// The fuel one frame of `op` was charged: the grant less what the runner settled with.
fn charged(pair: &Pair, op: Bulk) -> u64 {
    let env = pair.validate(&shapes::bulk(op)).unwrap_or_else(|e| panic!("VALIDATE refused: {}: {}", e.code, e.message));
    let left = Arc::new(AtomicU64::new(u64::MAX));
    let into = left.clone();
    let reply = pair.run_envelope(&env, FUEL, cap_bytes(), b"", Doubles::default().with_settle(move |n| into.store(n, Ordering::Relaxed)));
    if let Err(e) = &reply.result {
        panic!("the fixture did not return: {}: {}", e.code, e.message);
    }
    let left = left.load(Ordering::Relaxed);
    assert_ne!(left, u64::MAX, "the frame never settled");
    FUEL - left
}

/// Wasmtime charges a fill or copy one fuel per byte after it runs and a grow one per page, so a frame charged less than the
/// bytes (pages) it worked on did not do the operation; instantiating is charged nothing, so that frame stays tiny.
#[test]
fn every_bulk_fixture_does_its_operation() {
    let pair = Pair::get();
    let cap = cap_bytes();
    let slack = 4096;
    assert!(charged(pair, Bulk::Fill) >= cap - slack, "the fill frame was charged less than the cap's bytes");
    assert!(charged(pair, Bulk::Copy) >= cap - PAGE - slack, "the copy frame was charged less than the cap less one page");
    let grow = charged(pair, Bulk::Grow);
    assert!(grow >= cap / PAGE - slack / 64, "the grow frame was charged less than the cap's pages: {grow}");
    assert!(grow < cap / 2, "the grow frame was charged per byte: {grow}");
    let inst = charged(pair, Bulk::Instantiate);
    assert!(inst < 1024, "instantiating was charged {inst} fuel, so the frame ran more than its own few instructions");
}
