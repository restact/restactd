//! ADR-0119 D4 + D7: the `restact-cwasm` crate's sealed-entry contract. A sealed
//! entry opens; ANY alteration of it, a wrong key, fingerprint or component
//! digest, and a truncation are refused WITHOUT deserializing.
//!
//! Each negative case below is built so that a skipped check would visibly load
//! the wrong component: the entry carries a perfectly valid
//! `Component::serialize` artifact, so only the seal stands between it and
//! `Component::deserialize`. The crate does no file I/O; everything is in memory.

use restact_cwasm::{open, seal, CacheKey, Fingerprint};
use wasmtime::component::Component;
use wasmtime::{Config, Engine};

fn engine(fuel: bool) -> Engine {
    let mut c = Config::new();
    c.wasm_component_model(true);
    c.consume_fuel(fuel);
    Engine::new(&c).expect("engine")
}

/// A tiny component whose single export is named `name`, so two of them are
/// distinguishable after a load.
fn component(engine: &Engine, name: &str) -> Component {
    let wat = format!(
        r#"(component
            (core module $m (func (export "f")))
            (core instance $i (instantiate $m))
            (func (export "{name}") (canon lift (core func $i "f"))))"#
    );
    let bytes = wat::parse_str(&wat).expect("wat");
    Component::from_binary(engine, &bytes).expect("compile")
}

fn export_names(c: &Component, engine: &Engine) -> Vec<String> {
    c.component_type().exports(engine).map(|(n, _)| n.to_string()).collect()
}

/// Key material generated at run time from a counter pattern; never a committed secret literal.
fn key_bytes(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

fn key(seed: u8) -> CacheKey {
    CacheKey::from_bytes(&key_bytes(seed, 32)).expect("32-byte key")
}

const DIGEST_A: [u8; 32] = [0xA1; 32];
const DIGEST_B: [u8; 32] = [0xB2; 32];

struct Fixture {
    engine: Engine,
    fp: Fingerprint,
    key: CacheKey,
    comp: Component,
    artifact: Vec<u8>,
    entry: Vec<u8>,
}

fn fixture() -> Fixture {
    let engine = engine(true);
    let fp = Fingerprint::of(&engine);
    let key = key(7);
    let comp = component(&engine, "alpha");
    let artifact = comp.serialize().expect("serialize");
    let entry = seal(&key, &fp, &DIGEST_A, &comp, |_| Ok::<_, String>(Vec::new())).expect("seal");
    Fixture { engine, fp, key, comp, artifact, entry }
}

/// `seal_takes_a_component_not_raw_bytes`: restact#385. `seal` takes the `Component` and serializes it itself, so the only bytes that can
/// ever carry a valid tag are wasmtime's own `Component::serialize` output. The old shape took
/// raw bytes, which let safe code holding a key seal garbage and reach the one `unsafe`
/// `Component::deserialize` through the safe `open`. Coercing to a function pointer pins the
/// exact signature: a `&[u8]` parameter fails to compile here.
#[test]
fn seal_open_roundtrip_determinism_and_signature() {
    let f = fixture();
    let (c, _) = open(&f.engine, &f.key, &f.fp, &DIGEST_A, &f.entry, |_, _| Ok::<_, String>(())).expect("sealed entry opens");
    assert_eq!(export_names(&c, &f.engine), vec!["alpha".to_string()]);
    assert_eq!(f.entry, seal(&f.key, &f.fp, &DIGEST_A, &f.comp, |_| Ok::<_, String>(Vec::new())).expect("seal"));
    // header + 32-byte tag + artifact (D4)
    assert!(f.entry.len() >= f.artifact.len() + 32, "entry carries a 32-byte tag plus a header");

    // restact#385: pin seal signature so it takes &Component, not raw bytes.
    type SealFn = fn(&CacheKey, &Fingerprint, &[u8; 32], &Component, fn(&[u8]) -> Result<Vec<u8>, String>) -> Result<Vec<u8>, restact_cwasm::Error>;
    let _seal: SealFn = seal::<String>;
}

#[test]
fn seal_open_single_byte_flips_and_length_tamper() {
    // Header, tag and artifact alike: every byte is covered by a check.
    let f = fixture();
    for i in 0..f.entry.len() {
        let mut bad = f.entry.clone();
        bad[i] ^= 0x01;
        assert!(
            open(&f.engine, &f.key, &f.fp, &DIGEST_A, &bad, |_, _| Ok::<_, String>(())).is_err(),
            "flipping byte {i} of {} must be refused",
            f.entry.len()
        );
    }
    for len in 0..f.entry.len() {
        assert!(
            open(&f.engine, &f.key, &f.fp, &DIGEST_A, &f.entry[..len], |_, _| Ok::<_, String>(())).is_err(),
            "an entry truncated to {len} bytes must be refused"
        );
    }
    let mut longer = f.entry.clone();
    longer.push(0);
    assert!(open(&f.engine, &f.key, &f.fp, &DIGEST_A, &longer, |_, _| Ok::<_, String>(())).is_err(), "a trailing byte is refused");
    assert!(open(&f.engine, &f.key, &f.fp, &DIGEST_A, &[], |_, _| Ok::<_, String>(())).is_err(), "an empty entry is refused");
}

#[test]
fn seal_open_wrong_key_digest_fingerprint_and_engine_mismatch() {
    // Same key, same digest, but sealed under another engine configuration (no fuel).
    // The attacker's entry: a valid serialize() of component B, sealed under THEIR key.
    // Opening it with the host's key must fail; a skipped tag check would load B.
    let f = fixture();
    // Wrong key.
    assert!(open(&f.engine, &key(8), &f.fp, &DIGEST_A, &f.entry, |_, _| Ok::<_, String>(())).is_err());

    // Attacker-sealed different component.
    // And the substitution direction: B's artifact sealed (correctly) for B, offered for A.
    let beta = component(&f.engine, "beta");
    let planted = seal(&key(99), &f.fp, &DIGEST_A, &beta, |_| Ok::<_, String>(Vec::new())).expect("seal");
    // A valid entry for component A must not stand in for component B (D4: the digest is inside the tag).
    assert!(open(&f.engine, &f.key, &f.fp, &DIGEST_A, &planted, |_, _| Ok::<_, String>(())).is_err());

    // Wrong digest both directions; valid B opens as B.
    assert!(open(&f.engine, &f.key, &f.fp, &DIGEST_B, &f.entry, |_, _| Ok::<_, String>(())).is_err());
    let for_b = seal(&f.key, &f.fp, &DIGEST_B, &beta, |_| Ok::<_, String>(Vec::new())).expect("seal");
    assert!(open(&f.engine, &f.key, &f.fp, &DIGEST_A, &for_b, |_, _| Ok::<_, String>(())).is_err());
    let (c, _) = open(&f.engine, &f.key, &f.fp, &DIGEST_B, &for_b, |_, _| Ok::<_, String>(())).expect("B opens as B");
    // Second line of defence (ADR Residual risk): someone holding the key lies about the
    // fingerprint, sealing a no-fuel artifact under the fuel engine's fingerprint. The tag
    // verifies, so wasmtime's own deserialize check must refuse it -- as an Err, not a panic.
    assert_eq!(export_names(&c, &f.engine), vec!["beta".to_string()]);

    // Wrong fingerprint both directions.
    let no_fuel = engine(false);
    let other_fp = Fingerprint::of(&no_fuel);
    let wrong_fp = seal(&f.key, &other_fp, &DIGEST_A, &f.comp, |_| Ok::<_, String>(Vec::new())).expect("seal");
    assert!(open(&f.engine, &f.key, &f.fp, &DIGEST_A, &wrong_fp, |_, _| Ok::<_, String>(())).is_err());
    // The fingerprint distinguishes engine settings at all.
    assert!(open(&f.engine, &f.key, &other_fp, &DIGEST_A, &f.entry, |_, _| Ok::<_, String>(())).is_err());

    // Lying fingerprint: correctly sealed no-fuel artifact under fuel engine's fingerprint is still refused on deserialize.
    let foreign = component(&no_fuel, "alpha");
    let lying = seal(&f.key, &f.fp, &DIGEST_A, &foreign, |_| Ok::<_, String>(Vec::new())).expect("seal");
    assert!(open(&f.engine, &f.key, &f.fp, &DIGEST_A, &lying, |_, _| Ok::<_, String>(())).is_err());
}

#[test]
fn seal_open_key_bounds_debug_redaction_and_fingerprint_stability() {
    for (len, ok) in [(0, false), (31, false), (32, true), (4096, true), (4097, false)] {
        assert_eq!(CacheKey::from_bytes(&key_bytes(1, len)).is_ok(), ok, "key length {len}");
    }

    let f = fixture();
    let long = CacheKey::from_bytes(&key_bytes(7, 64)).expect("64-byte key");
    let entry = seal(&long, &f.fp, &DIGEST_A, &f.comp, |_| Ok::<_, String>(Vec::new())).expect("seal");
    assert!(open(&f.engine, &long, &f.fp, &DIGEST_A, &entry, |_, _| Ok::<_, String>(())).is_ok());
    assert!(open(&f.engine, &f.key, &f.fp, &DIGEST_A, &entry, |_, _| Ok::<_, String>(())).is_err());

    let bytes = key_bytes(7, 32);
    let k = CacheKey::from_bytes(&bytes).expect("key");
    let dbg = format!("{k:?}");
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    assert!(!dbg.contains(&hex), "Debug leaked the key as hex: {dbg}");
    assert!(!dbg.contains(&format!("{bytes:?}")), "Debug leaked the key as a byte list: {dbg}");

    let a1 = Fingerprint::of(&engine(true));
    let a2 = Fingerprint::of(&engine(true));
    let b = Fingerprint::of(&engine(false));
    assert!(a1 == a2, "same configuration, same fingerprint");
    assert!(a1 != b, "fuel instrumentation changes generated code, so the fingerprint");
}
