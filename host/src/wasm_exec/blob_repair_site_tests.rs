//! A verb's `set-bytes` / `set-bytes-at` of a value whose stored copy is damaged repairs it, at both
//! consistency levels. The frame is built in-crate, so no example verb is needed.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::store_read_fault_tests::{frame, principal};
use super::write_scope_site_tests::bound;
use super::*;
use crate::store::sha256_hex;
use crate::tests::blob_repair_tests::{assert_replaced, assert_stored, damage, store_at, Shape, SHAPES};
use rest_act::plugin::object::Host as _;

const VALUE: &[u8] = b"a binary value a verb writes, long enough for every damage shape";

/// The object the frame is bound to, and another one its caller owns.
const BOUND: &str = "ws/in/doc";
const FOREIGN: &str = "ws/in/other";

#[derive(Clone, Copy, Debug)]
enum Call {
    SetBytes,
    SetBytesAt,
}

fn repairs(call: Call, atomic: bool, shape: Shape) {
    let label = format!("{call:?} atomic={atomic} {shape:?}");
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store_at(dir.path());
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_atomic_invocation(atomic);
    let exec = Arc::new(exec);
    for path in [BOUND, FOREIGN] {
        let attrs = [("k".to_string(), serde_json::json!("v"))].into_iter().collect();
        exec.object_put(path, &principal("alice"), attrs, None).unwrap_or_else(|e| panic!("{label}: seed: {e:?}"));
    }
    let ct = "application/octet-stream";
    // A third object holds the value the verb is about to write.
    exec.object_put_blob("ws/in/copy", &principal("alice"), ct, VALUE.to_vec(), None)
        .unwrap_or_else(|e| panic!("{label}: seed the value: {e:?}"));
    let sha = sha256_hex(VALUE);
    damage(dir.path(), &store, &sha, shape);

    let mut st = frame(&exec, "alice");
    st.data = Some(bound(BOUND, BOUND, &[("$owner", "alice"), ("k", "v")], false));
    let answer = match call {
        Call::SetBytes => st.set_bytes(ct.into(), VALUE.to_vec()),
        Call::SetBytesAt => st.set_bytes_at(FOREIGN.into(), ct.into(), VALUE.to_vec()),
    };
    answer.expect("no trap").unwrap_or_else(|e| panic!("{label}: the call was refused: {}", e.code));
    assert_stored(&store, &sha, VALUE, &label);
    assert_replaced(dir.path(), &sha, shape, &label);
}

fn every_level_and_shape(call: Call) {
    let mut failed = Vec::new();
    for (atomic, shape) in [false, true].into_iter().flat_map(|a| SHAPES.map(|s| (a, s))) {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| repairs(call, atomic, shape))).is_err() {
            failed.push(format!("{call:?} atomic={atomic} {shape:?}"));
        }
    }
    assert!(failed.is_empty(), "failed: {failed:?}");
}

fn set_bytes_of_the_same_value_repairs_it() {
    every_level_and_shape(Call::SetBytes);
}

fn set_bytes_at_of_the_same_value_repairs_it() {
    every_level_and_shape(Call::SetBytesAt);
}

#[test]
fn blob_repair_verb_cases() {
    crate::tests::test_support::run_cases!(
        set_bytes_of_the_same_value_repairs_it,
        set_bytes_at_of_the_same_value_repairs_it,
    );
}
