//! A worker holds a per-boot key K_b, never the cache key K (ADR-0180 D1). The parent re-tags a copy of an
//! entry K -> K_b with `reseal`; these pin that the primitives give a boot-key entry exactly the
//! guarantees of a cache-key one, so the worker's `open` under K_b is as strict as the parent's under K.

use std::cell::Cell;

use restact_cwasm::{open, reseal, seal, CacheKey, Error, Fingerprint};
use wasmtime::component::Component;
use wasmtime::{Config, Engine};
use zeroize::ZeroizeOnDrop;

const DIGEST: [u8; 32] = [0x5A; 32];

fn engine() -> Engine {
    let mut c = Config::new();
    c.wasm_component_model(true);
    Engine::new(&c).expect("engine")
}

fn component(engine: &Engine) -> Component {
    let wat = r#"(component
        (core module $m (func (export "f")))
        (core instance $i (instantiate $m))
        (func (export "alpha") (canon lift (core func $i "f"))))"#;
    Component::from_binary(engine, &wat::parse_str(wat).expect("wat")).expect("compile")
}

/// Key material from a counter pattern, never a committed secret literal.
fn key(seed: u8) -> CacheKey {
    let bytes: Vec<u8> = (0..32).map(|i: u32| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect();
    CacheKey::from_bytes(&bytes).expect("32-byte key")
}

struct Fixture {
    engine: Engine,
    fp: Fingerprint,
    cache: CacheKey,
    boot: CacheKey,
    /// An entry sealed under the cache key K, as the parent stores it.
    entry: Vec<u8>,
}

fn fixture() -> Fixture {
    let engine = engine();
    let fp = Fingerprint::of(&engine);
    let cache = key(3);
    let boot = key(101);
    let entry = seal(&cache, &fp, &DIGEST, &component(&engine), |_| Ok::<_, String>(Vec::new())).expect("seal");
    Fixture { engine, fp, cache, boot, entry }
}

fn open_ok(f: &Fixture, k: &CacheKey, entry: &[u8]) -> Result<(), Error> {
    open(&f.engine, k, &f.fp, &DIGEST, entry, |_, _| Ok::<_, String>(())).map(|_| ())
}

#[test]
fn boot_key_reseal_verifies_cache_key_and_opens_only_under_boot_key() {
    let f = fixture();
    let other = key(200);
    let mut buf = f.entry.clone();
    assert_eq!(
        reseal(&other, &f.boot, &f.fp, &DIGEST, &mut buf),
        Err(Error::Tag),
        "a key that is not K cannot mint a K_b entry"
    );
    assert_eq!(buf, f.entry, "a refusal leaves the bytes untouched");

    // The same call under the real K succeeds, so the refusal above was the key and not the fixture.
    reseal(&f.cache, &f.boot, &f.fp, &DIGEST, &mut buf).expect("K -> K_b");
    assert_ne!(buf, f.entry, "the tag changed");

    assert_eq!(open_ok(&f, &f.boot, &buf), Ok(()), "opens under K_b");
    assert_eq!(
        open_ok(&f, &f.cache, &buf),
        Err(Error::Tag),
        "a worker's copy is no cache-key entry: K no longer opens it"
    );
    // The original, still under K, is not accepted under K_b either.
    assert_eq!(open_ok(&f, &f.boot, &f.entry), Err(Error::Tag), "original under K is not accepted under K_b");
}

#[test]
fn boot_key_tamper_is_refused_before_admit_and_key_wipes_on_drop() {
    let f = fixture();
    let mut buf = f.entry.clone();
    reseal(&f.cache, &f.boot, &f.fp, &DIGEST, &mut buf).unwrap();
    let last = buf.len() - 1;
    buf[last] ^= 0x01;
    let admitted = Cell::new(false);
    let r = open(&f.engine, &f.boot, &f.fp, &DIGEST, &buf, |_, _| {
        admitted.set(true);
        Ok::<_, String>(())
    });
    assert_eq!(r.err(), Some(Error::Tag));
    assert!(
        !admitted.get(),
        "the census is not shown to the host, and nothing is deserialized, before the tag verifies"
    );

    fn wiped<T: ZeroizeOnDrop>() {}
    wiped::<CacheKey>();
}
