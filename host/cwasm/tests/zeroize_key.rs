//! restact#386: the cache key does not outlive its owner in memory. `CacheKey` holds the raw key
//! bytes (for the worker hand-off) and a keyed MAC state; both must be wiped on drop, the same
//! defence in depth the egress secret values already get. The private fields cannot be inspected
//! from a test, so the contract is pinned on the type: `ZeroizeOnDrop` is only implemented by a
//! type whose fields all are (derive) or that wipes itself in its own `Drop`.
//!
//! Run with `umask 022 && cargo test -p restact-cwasm --test zeroize_key`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact_cwasm::CacheKey;
use zeroize::ZeroizeOnDrop;

fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}

#[test]
fn the_cache_key_is_wiped_on_drop() {
    assert_zeroize_on_drop::<CacheKey>();
}

/// A wiped key still works and still refuses to print itself: the zeroizing wrapper must not
/// change how callers read the bytes.
#[test]
fn a_zeroizing_key_still_reads_back_and_stays_redacted() {
    let raw: Vec<u8> = (0..40u8).map(|i| i.wrapping_mul(13).wrapping_add(3)).collect();
    let k = CacheKey::from_bytes(&raw).unwrap();
    assert_eq!(k.as_bytes(), raw.as_slice());
    let dup = k.clone();
    drop(k);
    assert_eq!(dup.as_bytes(), raw.as_slice(), "a clone owns its own bytes");
    assert!(!format!("{dup:?}").contains(&format!("{raw:?}")));
}
