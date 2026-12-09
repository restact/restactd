//! The census sealed into the entry under the tag, and the two closures.
//!
//! An entry is `RACWCC2\n || TAG || LEN (2, little endian) || CENSUS || ARTIFACT`; the tag covers the header, the
//! versioned label, the engine fingerprint, the component digest, the length, the census and the artifact, as the
//! crate's module doc states. The API these tests name:
//!
//! - `seal(key, fp, digest, &Component, census: impl FnOnce(&[u8]) -> Result<Vec<u8>, E>) -> Result<Vec<u8>, Error>`
//!   with `E: Display`: the crate serializes the component, hands its own artifact to the closure, and tags what
//!   the closure returns beside that artifact. A closure's refusal is `Error::Refused(String)` and no entry.
//! - `open(engine, key, fp, digest, entry, admit: impl FnOnce(&[u8], usize) -> Result<(), E>)
//!   -> Result<(Component, Vec<u8>), Error>`: after the tag verifies and before anything is deserialized, `admit`
//!   gets the census and the artifact's length; its refusal is `Error::Refused(String)`.
//! - `reseal` keeps its signature and carries the census.
//!
//! Run with `cargo test -p restact-cwasm --test census_seal`.
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly; the host's D1 pin is for production code
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use hmac::{Hmac, KeyInit, Mac};
use restact_cwasm::{census_len, open, reseal, seal, CacheKey, Error, Fingerprint};
use sha2::Sha256;
use wasmtime::component::Component;
use wasmtime::{Config, Engine};

const HEADER_LEN: usize = 8;
const TAG_LEN: usize = 32;
const DIGEST: [u8; 32] = [0xD4; 32];
const CENSUS: &[u8] = b"\x01census-bytes-stand-in-for-the-hosts-encoding";

fn engine(fuel: bool) -> Engine {
    let mut c = Config::new();
    c.wasm_component_model(true);
    c.consume_fuel(fuel);
    Engine::new(&c).expect("engine")
}

fn component(engine: &Engine) -> Component {
    let wat = r#"(component
        (core module $m (func (export "f")))
        (core instance $i (instantiate $m))
        (func (export "alpha") (canon lift (core func $i "f"))))"#;
    Component::from_binary(engine, &wat::parse_str(wat).expect("wat")).expect("compile")
}

fn key(seed: u8) -> CacheKey {
    let bytes: Vec<u8> = (0..32).map(|i: u32| (i as u8).wrapping_mul(29).wrapping_add(seed)).collect();
    CacheKey::from_bytes(&bytes).expect("32-byte key")
}

struct Fixture {
    engine: Engine,
    fp: Fingerprint,
    key: CacheKey,
    comp: Component,
    entry: Vec<u8>,
}

fn fixture() -> Fixture {
    let engine = engine(true);
    let fp = Fingerprint::of(&engine);
    let key = key(5);
    let comp = component(&engine);
    let entry = seal(&key, &fp, &DIGEST, &comp, |_artifact| Ok::<_, String>(CENSUS.to_vec())).expect("seal");
    Fixture { engine, fp, key, comp, entry }
}

fn accept(_census: &[u8], _len: usize) -> Result<(), String> {
    Ok(())
}

fn census_at(entry: &[u8]) -> std::ops::Range<usize> {
    let len = u16::from_le_bytes([entry[HEADER_LEN + TAG_LEN], entry[HEADER_LEN + TAG_LEN + 1]]) as usize;
    let start = HEADER_LEN + TAG_LEN + 2;
    start..start + len
}

// --------------------------------------------------------------------------------- the census travels in the sealed entry

#[test]
fn c1_a_sealed_entry_opens_with_the_census_that_was_sealed() {
    let f = fixture();
    assert_eq!(&f.entry[..HEADER_LEN], b"RACWCC2\n");
    assert_eq!(census_at(&f.entry).len(), CENSUS.len(), "the two-byte length prefix names the census");
    let (c, census) = open(&f.engine, &f.key, &f.fp, &DIGEST, &f.entry, accept).expect("opens");
    assert_eq!(census, CENSUS);
    assert_eq!(c.component_type().exports(&f.engine).count(), 1);
}

#[test]
fn c1_a_flipped_bit_in_the_census_its_length_or_its_version_byte_fails_the_tag_and_admit_never_runs() {
    let f = fixture();
    let census = census_at(&f.entry);
    let spots = [
        ("the first length byte", HEADER_LEN + TAG_LEN),
        ("the second length byte", HEADER_LEN + TAG_LEN + 1),
        ("the census's version byte", census.start),
        ("a middle census byte", census.start + census.len() / 2),
        ("the last census byte", census.end - 1),
    ];
    for (what, at) in spots {
        for bit in 0..8 {
            let mut bad = f.entry.clone();
            bad[at] ^= 1 << bit;
            let mut ran = false;
            let r = open(&f.engine, &f.key, &f.fp, &DIGEST, &bad, |_, _| {
                ran = true;
                Ok::<_, String>(())
            });
            assert_eq!(r.err(), Some(Error::Tag), "bit {bit} of {what} must fail the tag");
            assert!(!ran, "admit must not run on an entry whose tag failed ({what}, bit {bit})");
        }
    }
}

#[test]
fn c1_a_census_moved_between_entries_does_not_carry_its_tag() {
    // Two entries of one component with different censuses: splicing one's census field into the other fails.
    let f = fixture();
    let other = seal(&f.key, &f.fp, &DIGEST, &f.comp, |_| Ok::<_, String>(b"\x01another".to_vec())).expect("seal");
    let (a, b) = (census_at(&f.entry), census_at(&other));
    let mut spliced = f.entry[..HEADER_LEN + TAG_LEN].to_vec();
    spliced.extend_from_slice(&other[HEADER_LEN + TAG_LEN..b.end]);
    spliced.extend_from_slice(&f.entry[a.end..]);
    assert_eq!(open(&f.engine, &f.key, &f.fp, &DIGEST, &spliced, accept).err(), Some(Error::Tag));
}

// --------------------------------------------------------------------------------- reseal carries the census

#[test]
fn c2_reseal_carries_the_census_from_the_per_compile_key_to_the_cache_key() {
    let f = fixture();
    let cache = key(77);
    let mut buf = f.entry.clone();
    reseal(&f.key, &cache, &f.fp, &DIGEST, &mut buf).expect("reseals");
    let (_, census) = open(&f.engine, &cache, &f.fp, &DIGEST, &buf, accept).expect("opens under the cache key");
    assert_eq!(census, CENSUS, "the census survives the hand-off");
    assert_eq!(open(&f.engine, &f.key, &f.fp, &DIGEST, &buf, accept).err(), Some(Error::Tag));
}

#[test]
fn c2_reseal_refuses_an_entry_whose_census_was_altered_and_writes_nothing() {
    let f = fixture();
    let mut bad = f.entry.clone();
    let at = census_at(&bad).start + 3;
    bad[at] ^= 0x40;
    let before = bad.clone();
    assert_eq!(reseal(&f.key, &key(77), &f.fp, &DIGEST, &mut bad).err(), Some(Error::Tag));
    assert_eq!(bad, before, "a refusal leaves the entry byte for byte unchanged");
}

// --------------------------------------------------------------------------------- the old header

/// The tag under the old format's inputs: label, fingerprint, digest, artifact.
fn old_entry(key: &CacheKey, fp: &Fingerprint, artifact: &[u8]) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key.as_bytes()).expect("key");
    mac.update(b"restact-compile-cache-v1");
    mac.update(fp.as_bytes());
    mac.update(&DIGEST);
    mac.update(artifact);
    [b"RACWCC1\n".as_slice(), &mac.finalize().into_bytes(), artifact].concat()
}

#[test]
fn c3_an_entry_with_the_old_header_is_refused_as_a_header() {
    let f = fixture();
    let artifact = f.comp.serialize().unwrap();
    let old = old_entry(&f.key, &f.fp, &artifact);
    assert_eq!(open(&f.engine, &f.key, &f.fp, &DIGEST, &old, accept).err(), Some(Error::Header));
}

// An inserted length and census change the tag's input on their own, so this cell does not prove the header is
// tagged; `c3_a_v1_entry_with_only_its_version_byte_rewritten_fails_the_tag_and_never_reaches_admit` does.
#[test]
fn c3_an_old_entry_with_a_length_and_census_inserted_fails_the_tag() {
    let f = fixture();
    let artifact = f.comp.serialize().unwrap();
    let old = old_entry(&f.key, &f.fp, &artifact);
    for census in [&b""[..], CENSUS] {
        let mut forged = b"RACWCC2\n".to_vec();
        forged.extend_from_slice(&old[HEADER_LEN..HEADER_LEN + TAG_LEN]);
        forged.extend_from_slice(&(census.len() as u16).to_le_bytes());
        forged.extend_from_slice(census);
        forged.extend_from_slice(&artifact);
        assert_eq!(open(&f.engine, &f.key, &f.fp, &DIGEST, &forged, accept).err(), Some(Error::Tag), "census of {} bytes", census.len());
    }
}

#[test]
fn c3_a_v1_entry_with_only_its_version_byte_rewritten_fails_the_tag_and_never_reaches_admit() {
    let f = fixture();
    // The artifact's first two bytes read as the length 0x457f = 17,791, so the old tag's input and the
    // new format's input are the same bytes unless the header and a new label are under the tag.
    let mut artifact = vec![0x7f, 0x45];
    artifact.resize(20_000, 0xAB);
    assert!(artifact.len() > 17_793);
    let mut forged = old_entry(&f.key, &f.fp, &artifact);
    assert_eq!(forged[6], b'1');
    forged[6] = b'2';
    let mut ran = false;
    let r = open(&f.engine, &f.key, &f.fp, &DIGEST, &forged, |_, _| {
        ran = true;
        Ok::<_, String>(())
    });
    assert_eq!(r.err(), Some(Error::Tag));
    assert!(!ran, "admit never runs on a forged entry");
}

/// The case the length bound cannot stop: the artifact's first two bytes read as a length within the bound, so
/// only the header and the versioned label under the tag refuse a v1 entry whose version byte was rewritten.
#[test]
fn c3_a_v1_entry_read_as_an_in_bound_length_with_its_version_byte_rewritten_fails_the_tag() {
    let f = fixture();
    for lead in [[0x00, 0x00], [0x10, 0x00], [0x00, 0x04]] {
        let mut artifact = lead.to_vec();
        artifact.resize(4_096, 0xAB);
        let mut forged = old_entry(&f.key, &f.fp, &artifact);
        assert_eq!(forged[6], b'1');
        forged[6] = b'2';
        assert!(u16::from_le_bytes(lead) as usize <= 1024, "the length the artifact reads as is inside the bound");
        let mut ran = false;
        let r = open(&f.engine, &f.key, &f.fp, &DIGEST, &forged, |_, _| {
            ran = true;
            Ok::<_, String>(())
        });
        assert_eq!(r.err(), Some(Error::Tag), "lead {lead:02x?}");
        assert!(!ran, "admit never runs on a forged entry (lead {lead:02x?})");
    }
}

/// An entry tagged the way the current format tags it, with any census length, for cells that need a valid tag.
fn tagged_entry(key: &CacheKey, fp: &Fingerprint, census: &[u8], artifact: &[u8]) -> Vec<u8> {
    let len = (census.len() as u16).to_le_bytes();
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key.as_bytes()).expect("key");
    mac.update(b"RACWCC2\n");
    mac.update(b"restact-compile-cache-v2");
    mac.update(fp.as_bytes());
    mac.update(&DIGEST);
    mac.update(&len);
    mac.update(census);
    mac.update(artifact);
    [b"RACWCC2\n".as_slice(), &mac.finalize().into_bytes(), &len, census, artifact].concat()
}

#[test]
fn c3_a_census_over_the_bound_is_refused_by_open_even_under_a_valid_tag_and_a_permissive_admit() {
    let f = fixture();
    let artifact = f.comp.serialize().unwrap();
    // The helper's tag is the real one: a census at the bound reaches admit.
    let mut ran = false;
    let at_bound = tagged_entry(&f.key, &f.fp, &[7u8; 1024], &artifact);
    let r = open(&f.engine, &f.key, &f.fp, &DIGEST, &at_bound, |_, _| {
        ran = true;
        Ok::<_, String>(())
    });
    assert!(r.is_ok() && ran, "a census of exactly 1,024 bytes is admitted: {:?}", r.err());
    let mut ran = false;
    let over = tagged_entry(&f.key, &f.fp, &[7u8; 1025], &artifact);
    let r = open(&f.engine, &f.key, &f.fp, &DIGEST, &over, |_, _| {
        ran = true;
        Ok::<_, String>(())
    });
    assert_eq!(r.err(), Some(Error::Tag));
    assert!(!ran, "a census over the bound never reaches admit");
}

// --------------------------------------------------------------------------------- the closure sees the artifact

#[test]
fn c5_the_closure_sees_the_artifact_open_hands_the_deserializer_for_the_entry_seal_returned() {
    let engine = engine(true);
    let fp = Fingerprint::of(&engine);
    let key = key(9);
    let comp = component(&engine);
    let mut seen = Vec::new();
    let entry = seal(&key, &fp, &DIGEST, &comp, |artifact| {
        seen = artifact.to_vec();
        Ok::<_, String>(CENSUS.to_vec())
    })
    .expect("seal");
    let census = census_at(&entry);
    assert_eq!(seen, entry[census.end..], "the closure's artifact is the tagged artifact, byte for byte");
    assert_eq!(seen, comp.serialize().unwrap(), "and it is wasmtime's own serialization of the component");
    let mut admitted = (Vec::new(), 0);
    open(&engine, &key, &fp, &DIGEST, &entry, |c, n| {
        admitted = (c.to_vec(), n);
        Ok::<_, String>(())
    })
    .expect("opens");
    assert_eq!(admitted, (CENSUS.to_vec(), seen.len()), "admit gets the census and the artifact's length");
}

#[test]
fn c5_a_closure_that_refuses_yields_the_refusal_and_no_entry() {
    let engine = engine(true);
    let fp = Fingerprint::of(&engine);
    let r = seal(&key(9), &fp, &DIGEST, &component(&engine), |_| Err::<Vec<u8>, _>("over the ceiling".to_string()));
    assert_eq!(r.err(), Some(Error::Refused("over the ceiling".to_string())));
}

/// No function of the crate tags a byte slice: the public functions are the ones ADR-0119 D7 allows, and the
/// two that tag take a `Component` (`seal`) or an entry whose tag already verified (`reseal`). `census_len` only
/// reads the length an entry declares for a diagnostic line; it tags and deserializes nothing.
#[test]
fn c5_the_crates_public_functions_are_the_known_set() {
    let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs")).expect("lib.rs");
    let mut names: Vec<String> = src
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("pub fn "))
        .map(|rest| rest.split(['(', '<']).next().unwrap().to_string())
        .collect();
    names.sort();
    assert_eq!(names, ["as_bytes", "as_bytes", "census_len", "from_bytes", "from_bytes", "of", "open", "prefix", "reseal", "seal"]);
}

#[test]
fn c5_census_len_reads_the_declared_length_and_refuses_what_is_not_an_entry_frame() {
    let f = fixture();
    assert_eq!(census_len(&f.entry), Some(CENSUS.len()), "a sealed entry's census length");

    let fixed = HEADER_LEN + TAG_LEN + 2;
    assert_eq!(census_len(&[]), None, "empty");
    assert_eq!(census_len(&f.entry[..fixed - 1]), None, "shorter than the fixed prefix");
    let mut wrong = f.entry.clone();
    wrong[0] ^= 1;
    assert_eq!(census_len(&wrong), None, "wrong header");
    let artifact = f.comp.serialize().unwrap();
    assert_eq!(census_len(&tagged_entry(&f.key, &f.fp, &[7u8; 1024], &artifact)), Some(1024), "exactly the bound");
    assert_eq!(census_len(&tagged_entry(&f.key, &f.fp, &[7u8; 1025], &artifact)), None, "over the bound");
    assert_eq!(census_len(&f.entry[..fixed + CENSUS.len() - 1]), None, "the declared census runs past the end");
    assert_eq!(census_len(&f.entry[..fixed + CENSUS.len()]), Some(CENSUS.len()), "a census that ends the entry");
}

// --------------------------------------------------------------------------------- admit runs before the deserializer

#[test]
fn c6_admit_runs_before_the_artifact_is_deserialized() {
    let f = fixture();
    // Sealed under fuel metering, opened by an engine without it: wasmtime refuses the artifact, with the sealing
    // engine's fingerprint passed in so the tag still verifies.
    let other = engine(false);
    assert_ne!(Fingerprint::of(&other).as_bytes(), f.fp.as_bytes(), "a different configuration");
    let control = open(&other, &f.key, &f.fp, &DIGEST, &f.entry, accept);
    assert!(matches!(control.err(), Some(Error::Artifact(_))), "this engine could not deserialize the artifact");

    let refused = open(&other, &f.key, &f.fp, &DIGEST, &f.entry, |_, _| Err::<(), _>("charged over the ceiling".to_string()));
    assert_eq!(
        refused.err(),
        Some(Error::Refused("charged over the ceiling".to_string())),
        "the closure's refusal, not Error::Artifact: it ran before the deserializer"
    );
}

#[test]
fn c6_an_admit_that_accepts_gets_the_census_and_the_length_and_open_returns_the_component_with_its_census() {
    let f = fixture();
    let artifact_len = f.comp.serialize().unwrap().len();
    let mut got = None;
    let (c, census) = open(&f.engine, &f.key, &f.fp, &DIGEST, &f.entry, |c, n| {
        got = Some((c.to_vec(), n));
        Ok::<_, String>(())
    })
    .expect("opens");
    assert_eq!(got, Some((CENSUS.to_vec(), artifact_len)));
    assert_eq!(census, CENSUS);
    assert_eq!(c.component_type().exports(&f.engine).count(), 1);
}
