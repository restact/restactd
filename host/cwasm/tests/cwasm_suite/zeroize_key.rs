//! restact#386: the cache key is wiped on drop while remaining readable and redacted in Debug.

use restact_cwasm::CacheKey;
use zeroize::ZeroizeOnDrop;

fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}

#[test]
fn cache_key_zeroizes_on_drop_clones_independently_and_stays_redacted() {
    assert_zeroize_on_drop::<CacheKey>();

    let raw: Vec<u8> = (0..40u8).map(|i| i.wrapping_mul(13).wrapping_add(3)).collect();
    let k = CacheKey::from_bytes(&raw).unwrap();
    assert_eq!(k.as_bytes(), raw.as_slice());
    let dup = k.clone();
    drop(k);
    assert_eq!(dup.as_bytes(), raw.as_slice(), "a clone owns its own bytes");
    assert!(!format!("{dup:?}").contains(&format!("{raw:?}")));
}
