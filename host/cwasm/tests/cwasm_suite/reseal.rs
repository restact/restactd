//! `restact_cwasm::reseal`: the parent's hand-off of an artifact a compile child sealed.
//!
//! The child seals under a key made for that one compile; the parent verifies that tag and only then
//! overwrites the 32 tag bytes in place with the tag under the long-lived cache key. So the only bytes
//! that ever carry a cache-key tag are bytes that already carried a valid per-compile tag, and no
//! function in the crate seals arbitrary bytes.
//!
//! The API these tests name:
//! `reseal(from: &CacheKey, to: &CacheKey, fp: &Fingerprint, digest: &[u8; 32], entry: &mut [u8])
//!  -> Result<(), Error>`. A refusal leaves `entry` byte-for-byte unchanged.

use restact_cwasm::{open, reseal, seal, CacheKey, Error, Fingerprint};
use wasmtime::component::Component;
use wasmtime::{Config, Engine};

const HEADER_LEN: usize = 8;
const TAG_LEN: usize = 32;
const DIGEST: [u8; 32] = [0xC3; 32];

fn engine() -> Engine {
    let mut c = Config::new();
    c.wasm_component_model(true);
    Engine::new(&c).expect("engine")
}

fn component(engine: &Engine, name: &str) -> Component {
    let wat = format!(
        r#"(component
            (core module $m (func (export "f")))
            (core instance $i (instantiate $m))
            (func (export "{name}") (canon lift (core func $i "f"))))"#
    );
    Component::from_binary(engine, &wat::parse_str(&wat).expect("wat")).expect("compile")
}

fn exports(c: &Component, engine: &Engine) -> Vec<String> {
    c.component_type().exports(engine).map(|(n, _)| n.to_string()).collect()
}

/// Key material from a counter pattern, never a committed secret literal.
fn key(seed: u8) -> CacheKey {
    let bytes: Vec<u8> = (0..32).map(|i: u32| (i as u8).wrapping_mul(29).wrapping_add(seed)).collect();
    CacheKey::from_bytes(&bytes).expect("32-byte key")
}

struct Fixture {
    engine: Engine,
    fp: Fingerprint,
    per_compile: CacheKey,
    cache: CacheKey,
    /// What a compile child writes: sealed under the per-compile key.
    entry: Vec<u8>,
}

fn fixture() -> Fixture {
    let engine = engine();
    let fp = Fingerprint::of(&engine);
    let per_compile = key(11);
    let cache = key(77);
    let entry =
        seal(&per_compile, &fp, &DIGEST, &component(&engine, "alpha"), |_| Ok::<_, String>(Vec::new())).expect("seal");
    Fixture { engine, fp, per_compile, cache, entry }
}

/// `resealing_twice_is_refused`: The tag is verified before it is overwritten, so a second reseal of the same buffer cannot succeed:
/// the per-compile tag is no longer there to verify.
#[test]
fn reseal_in_place_handoff_and_double_reseal_refusal() {
    let f = fixture();
    let mut buf = f.entry.clone();
    let capacity = buf.capacity();
    reseal(&f.per_compile, &f.cache, &f.fp, &DIGEST, &mut buf).expect("a valid per-compile tag reseals");

    // In-place tag-only rewrite.
    assert_eq!(buf.len(), f.entry.len(), "no copy and no resize: two copies of the artifact is the budget");
    assert_eq!(buf.capacity(), capacity);
    assert_eq!(&buf[..HEADER_LEN], &f.entry[..HEADER_LEN], "the header is untouched");
    assert_eq!(&buf[HEADER_LEN + TAG_LEN..], &f.entry[HEADER_LEN + TAG_LEN..], "the artifact is untouched");
    assert_ne!(&buf[HEADER_LEN..HEADER_LEN + TAG_LEN], &f.entry[HEADER_LEN..HEADER_LEN + TAG_LEN], "the tag changed");

    // Opens under cache key and no longer under per-compile key.
    let (c, _) =
        open(&f.engine, &f.cache, &f.fp, &DIGEST, &buf, |_, _| Ok::<_, String>(())).expect("opens under the cache key");
    assert_eq!(exports(&c, &f.engine), vec!["alpha".to_string()]);
    assert_eq!(
        open(&f.engine, &f.per_compile, &f.fp, &DIGEST, &buf, |_, _| Ok::<_, String>(())).err(),
        Some(Error::Tag),
        "the per-compile tag is gone, so the child's key opens nothing the parent keeps"
    );

    // Resealing twice is refused and leaves bytes untouched.
    let resealed = buf.clone();
    assert_eq!(reseal(&f.per_compile, &f.cache, &f.fp, &DIGEST, &mut buf), Err(Error::Tag));
    assert_eq!(buf, resealed);
}

#[test]
fn reseal_tamper_wrong_inputs_and_length_refusals() {
    let f = fixture();

    // Flipped byte in header, tag, strided artifact, or last byte is refused without touching buffer.
    // Every header and tag byte, then a stride through the artifact and its last byte.
    let mut at: Vec<usize> = (0..HEADER_LEN + TAG_LEN).collect();
    at.extend((HEADER_LEN + TAG_LEN..f.entry.len()).step_by(97));
    at.push(f.entry.len() - 1);
    for i in at {
        let mut bad = f.entry.clone();
        bad[i] ^= 0x01;
        let before = bad.clone();
        let err =
            reseal(&f.per_compile, &f.cache, &f.fp, &DIGEST, &mut bad).expect_err("a flipped byte must be refused");
        if i < HEADER_LEN {
            assert!(matches!(err, Error::Header | Error::Tag), "byte {i}: {err:?}");
        } else {
            assert_eq!(err, Error::Tag, "byte {i}");
        }
        assert_eq!(bad, before, "byte {i}: a refusal must not touch the buffer");
    }

    // Wrong key, already-under-cache-key, wrong digest, wrong fingerprint.
    let mut buf = f.entry.clone();
    assert_eq!(reseal(&key(12), &f.cache, &f.fp, &DIGEST, &mut buf), Err(Error::Tag), "wrong per-compile key");
    assert_eq!(buf, f.entry);

    // An entry already under the cache key is not a child's output: reseal is not an identity for it.
    let mut under_cache =
        seal(&f.cache, &f.fp, &DIGEST, &component(&f.engine, "alpha"), |_| Ok::<_, String>(Vec::new())).expect("seal");
    let before = under_cache.clone();
    assert_eq!(reseal(&f.per_compile, &f.cache, &f.fp, &DIGEST, &mut under_cache), Err(Error::Tag));
    assert_eq!(under_cache, before);

    let mut buf = f.entry.clone();
    assert_eq!(reseal(&f.per_compile, &f.cache, &f.fp, &[0xC4; 32], &mut buf), Err(Error::Tag), "wrong digest");
    assert_eq!(buf, f.entry);

    let mut other = Config::new();
    other.wasm_component_model(true).consume_fuel(true);
    let other_fp = Fingerprint::of(&Engine::new(&other).expect("engine"));
    assert_ne!(other_fp, f.fp, "the control engine must differ");
    let mut buf = f.entry.clone();
    assert_eq!(reseal(&f.per_compile, &f.cache, &other_fp, &DIGEST, &mut buf), Err(Error::Tag), "wrong fingerprint");
    assert_eq!(buf, f.entry);

    // Truncated or extended entries are refused without touching buffer.
    for len in [0, 1, HEADER_LEN, HEADER_LEN + TAG_LEN - 1, HEADER_LEN + TAG_LEN, f.entry.len() - 1] {
        let mut buf = f.entry[..len].to_vec();
        let before = buf.clone();
        assert!(reseal(&f.per_compile, &f.cache, &f.fp, &DIGEST, &mut buf).is_err(), "{len} bytes must be refused");
        assert_eq!(buf, before);
    }
    let mut longer = f.entry.clone();
    longer.push(0);
    let before = longer.clone();
    assert!(reseal(&f.per_compile, &f.cache, &f.fp, &DIGEST, &mut longer).is_err(), "a trailing byte must be refused");
    assert_eq!(longer, before);
}
