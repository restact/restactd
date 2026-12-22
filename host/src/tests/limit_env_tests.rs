//! Strict parsing of the in-flight limit variables and the one reader of `RESTACT_MAX_WASM_INFLIGHT`.
use crate::boot::{parse_count_strict, parse_u64_strict};
use std::sync::Arc;

const VAR: &str = "RESTACT_MAX_INFLIGHT";

#[test]
fn a_whole_number_is_taken_with_surrounding_whitespace() {
    assert_eq!(parse_u64_strict(VAR, Some(" 2 "), 256), Ok(2));
    assert_eq!(parse_u64_strict(VAR, Some("2\n"), 256), Ok(2));
    assert_eq!(parse_u64_strict(VAR, Some("0"), 256), Ok(0));
    assert_eq!(parse_u64_strict(VAR, None, 256), Ok(256));
}

#[test]
fn a_malformed_value_is_refused_naming_the_variable() {
    for raw in ["", " ", "abc", "12x", "-1", "+1", "1e3", "18446744073709551616"] {
        let e = parse_u64_strict(VAR, Some(raw), 256).expect_err(raw);
        assert!(e.contains(VAR) && e.ends_with("refusing to start"), "{raw:?}: {e}");
    }
}

#[test]
fn a_count_above_the_semaphore_ceiling_is_refused_not_a_panic() {
    let max = tokio::sync::Semaphore::MAX_PERMITS;
    assert_eq!(parse_count_strict(VAR, Some(&max.to_string()), 256), Ok(max));
    let e = parse_count_strict(VAR, Some(&(max as u64 + 1).to_string()), 256).expect_err("one above the ceiling");
    assert!(e.contains(VAR) && e.ends_with("refusing to start"), "{e}");
    assert!(parse_count_strict(VAR, Some("18446744073709551615"), 256).is_err());
}

#[test]
fn the_firing_pool_is_sized_from_the_parsed_permits() {
    let store: Arc<dyn crate::store::Store> = Arc::new(crate::store::MemStore::new());
    let n = |permits: u64| crate::registrations::RegState::from_env(store.clone(), permits).firing_slot_count();
    assert_eq!(n(2), 1, "half of two permits, at least one");
    assert_eq!(n(8), 4);
    assert_eq!(n(0), 4, "unbounded permits keep the default pool");
}
