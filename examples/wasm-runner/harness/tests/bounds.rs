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
fn an_in_bounds_load_at_the_last_word_answers_its_bytes() {
    assert_eq!(load(oob::CONTROL).ok(), b"SECR");
}

#[test]
fn an_in_bounds_load_at_the_new_last_word_after_growth_answers() {
    assert_eq!(load(oob::GROW_CONTROL).ok().len(), 4);
}

#[test]
fn a_load_straddling_the_end_of_memory_traps_and_returns_no_data() {
    let r = load(oob::STRADDLE);
    assert_eq!(r.err().code, "trap", "{:?}", r.err());
}

#[test]
fn a_load_overrunning_the_end_by_one_byte_traps() {
    assert_eq!(load(oob::ONE_BYTE_OVER).err().code, "trap");
}

#[test]
fn a_load_straddling_the_end_after_memory_grow_traps() {
    assert_eq!(load(oob::GROW_STRADDLE).err().code, "trap");
}

#[test]
fn a_load_with_a_large_static_offset_traps() {
    assert_eq!(load(oob::LARGE_OFFSET).err().code, "trap");
}
