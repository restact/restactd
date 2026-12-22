//! Out-of-bounds accesses trap and return no data. The custom platform's page protection is a
//! no-op, so the engine configuration is the only thing standing between a bad load and the
//! runner's own heap; these tests pin that it holds, at the edge of memory, after growth and with a
//! large static offset.
use wasm_runner_harness::fixtures::{self, oob, FUEL};
use wasm_runner_harness::{Doubles, Pair, Reply};

const MEM: u64 = 16 * 1024 * 1024;

fn load(selector: u8) -> Reply {
    let env = fixtures::compiled(&fixtures::oob_component());
    Pair::get().run_envelope(&env, FUEL, MEM, &[selector], Doubles::default())
}

#[test]
fn oob_memory_loads_in_bounds_and_traps() {
    assert_eq!(load(oob::CONTROL).ok(), b"SECR", "in-bounds load at last word");
    assert_eq!(load(oob::GROW_CONTROL).ok().len(), 4, "in-bounds load after growth");
    for (label, selector) in [
        ("straddle end", oob::STRADDLE),
        ("one byte over", oob::ONE_BYTE_OVER),
        ("straddle after grow", oob::GROW_STRADDLE),
        ("large static offset", oob::LARGE_OFFSET),
    ] {
        let r = load(selector);
        assert_eq!(r.err().code, "trap", "{label}: {:?}", r.err());
    }
}
