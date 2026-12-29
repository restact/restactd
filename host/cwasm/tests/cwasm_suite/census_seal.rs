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

// --------------------------------------------------------------------------------- the census travels in the sealed entry
#[test]
fn c1_census_roundtrip_bit_flips_and_splice() {
    let f = fixture();
    // Roundtrip.
    assert_eq!(&f.entry[..HEADER_LEN], b"RACWCC2\n");
    assert_eq!(census_at(&f.entry).len(), CENSUS.len(), "the two-byte length prefix names the census");
    let (c, census) = open(&f.engine, &f.key, &f.fp, &DIGEST, &f.entry, accept).expect("opens");
    assert_eq!(census, CENSUS);
    assert_eq!(c.component_type().exports(&f.engine).count(), 1);

    // Bit flips in length, version, middle, and last census bytes fail tag before admit.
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

    // Two entries of one component with different censuses: splicing one's census field into the other fails the tag.
    let other = seal(&f.key, &f.fp, &DIGEST, &f.comp, |_| Ok::<_, String>(b"\x01another".to_vec())).expect("seal");
    let (a, b) = (census_at(&f.entry), census_at(&other));
    let mut spliced = f.entry[..HEADER_LEN + TAG_LEN].to_vec();
    spliced.extend_from_slice(&other[HEADER_LEN + TAG_LEN..b.end]);
    spliced.extend_from_slice(&f.entry[a.end..]);
    assert_eq!(open(&f.engine, &f.key, &f.fp, &DIGEST, &spliced, accept).err(), Some(Error::Tag));
}

// --------------------------------------------------------------------------------- reseal carries the census
#[test]
fn c2_reseal_carries_census_and_refuses_tampered_census() {
    let f = fixture();
    let cache = key(77);
    let mut buf = f.entry.clone();
    reseal(&f.key, &cache, &f.fp, &DIGEST, &mut buf).expect("reseals");
    let (_, census) = open(&f.engine, &cache, &f.fp, &DIGEST, &buf, accept).expect("opens under the cache key");
    assert_eq!(census, CENSUS, "the census survives the hand-off");
    assert_eq!(open(&f.engine, &f.key, &f.fp, &DIGEST, &buf, accept).err(), Some(Error::Tag));

    let mut bad = f.entry.clone();
    let at = census_at(&bad).start + 3;
    bad[at] ^= 0x40;
    let before = bad.clone();
    assert_eq!(reseal(&f.key, &cache, &f.fp, &DIGEST, &mut bad).err(), Some(Error::Tag));
    assert_eq!(bad, before, "a refusal leaves the entry byte for byte unchanged");
}

/// `c3_an_old_entry_with_a_length_and_census_inserted_fails_the_tag`: An inserted length and census change the tag's input on their own, so this cell does not prove the header is
/// tagged; `c3_a_v1_entry_with_only_its_version_byte_rewritten_fails_the_tag_and_never_reaches_admit` does.
///
/// `c3_a_v1_entry_read_as_an_in_bound_length_with_its_version_byte_rewritten_fails_the_tag`: The case the length bound cannot stop: the artifact's first two bytes read as a length within the bound, so
/// only the header and the versioned label under the tag refuse a v1 entry whose version byte was rewritten.
///
/// `c3_a_v1_entry_with_only_its_version_byte_rewritten_fails_the_tag_and_never_reaches_admit`: The artifact's first two bytes read as the length 0x457f = 17,791, so the old tag's input and the
/// new format's input are the same bytes unless the header and a new label are under the tag.
#[test]
fn c3_legacy_v1_header_forgeries_and_census_bound() {
    let f = fixture();
    let artifact = f.comp.serialize().unwrap();
    let old = old_entry(&f.key, &f.fp, &artifact);

    // Old header is refused as Header.
    assert_eq!(open(&f.engine, &f.key, &f.fp, &DIGEST, &old, accept).err(), Some(Error::Header));

    // Old entry with inserted length + census fails Tag.
    for census in [&b""[..], CENSUS] {
        let mut forged = b"RACWCC2\n".to_vec();
        forged.extend_from_slice(&old[HEADER_LEN..HEADER_LEN + TAG_LEN]);
        forged.extend_from_slice(&(census.len() as u16).to_le_bytes());
        forged.extend_from_slice(census);
        forged.extend_from_slice(&artifact);
        assert_eq!(
            open(&f.engine, &f.key, &f.fp, &DIGEST, &forged, accept).err(),
            Some(Error::Tag),
            "census of {} bytes",
            census.len()
        );
    }

    // v1 entry with only version byte rewritten (out-of-bound and in-bound lengths) fails Tag and never reaches admit.
    for (label, lead, size) in [
        ("out-of-bound 0x457f", [0x7f, 0x45], 20_000usize),
        ("in-bound 0x0000", [0x00, 0x00], 4_096),
        ("in-bound 0x0010", [0x10, 0x00], 4_096),
        ("in-bound 0x0400", [0x00, 0x04], 4_096),
    ] {
        let mut art = lead.to_vec();
        art.resize(size, 0xAB);
        // The premises that keep each row what its label says: an out-of-bound lead needs an artifact longer than
        // the length it reads as, an in-bound one must read as a length the census bound admits.
        if label.starts_with("out-of-bound") {
            assert!(art.len() > 17_793, "{label}: the artifact must be longer than the length it reads as");
        } else {
            assert!(
                u16::from_le_bytes(lead) as usize <= 1024,
                "{label}: the length the artifact reads as is inside the bound"
            );
        }
        let mut forged = old_entry(&f.key, &f.fp, &art);
        assert_eq!(forged[6], b'1', "{label}");
        forged[6] = b'2';
        let mut ran = false;
        let r = open(&f.engine, &f.key, &f.fp, &DIGEST, &forged, |_, _| {
            ran = true;
            Ok::<_, String>(())
        });
        assert_eq!(r.err(), Some(Error::Tag), "{label}");
        assert!(!ran, "admit never runs on a forged entry ({label})");
    }

    // Census bound: 1024 reaches admit; 1025 fails Tag without reaching admit even under valid tag.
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

/// `c5_the_crates_public_functions_are_the_known_set`: No function of the crate tags a byte slice: the public functions are the ones ADR-0119 D7 allows, and the
/// two that tag take a `Component` (`seal`) or an entry whose tag already verified (`reseal`). `census_len` only
/// reads the length an entry declares for a diagnostic line; it tags and deserializes nothing.
// --------------------------------------------------------------------------------- the closure sees the artifact
#[test]
fn c5_closure_artifact_refusal_public_surface_and_census_len() {
    // Closure sees exact artifact; admit sees census and artifact length.
    let engine = engine(true);
    let fp = Fingerprint::of(&engine);
    let k = key(9);
    let comp = component(&engine);
    let mut seen = Vec::new();
    let entry = seal(&k, &fp, &DIGEST, &comp, |artifact| {
        seen = artifact.to_vec();
        Ok::<_, String>(CENSUS.to_vec())
    })
    .expect("seal");
    let census = census_at(&entry);
    assert_eq!(seen, entry[census.end..], "the closure's artifact is the tagged artifact, byte for byte");
    assert_eq!(seen, comp.serialize().unwrap(), "and it is wasmtime's own serialization of the component");
    let mut admitted = (Vec::new(), 0);
    open(&engine, &k, &fp, &DIGEST, &entry, |c, n| {
        admitted = (c.to_vec(), n);
        Ok::<_, String>(())
    })
    .expect("opens");
    assert_eq!(admitted, (CENSUS.to_vec(), seen.len()), "admit gets the census and the artifact's length");

    // Refusing closure yields Error::Refused and no entry.
    let r = seal(&k, &fp, &DIGEST, &comp, |_| Err::<Vec<u8>, _>("over the ceiling".to_string()));
    assert_eq!(r.err(), Some(Error::Refused("over the ceiling".to_string())));

    // Public functions are the known ADR-0119 D7 set.
    let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs")).expect("lib.rs");
    let mut names: Vec<String> = src
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("pub fn "))
        .map(|rest| rest.split(['(', '<']).next().unwrap().to_string())
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["as_bytes", "as_bytes", "census_len", "from_bytes", "from_bytes", "of", "open", "prefix", "reseal", "seal"]
    );

    // census_len frame validation matrix.
    let fixed = HEADER_LEN + TAG_LEN + 2;
    let mut wrong = entry.clone();
    wrong[0] ^= 1;
    let at_bound = tagged_entry(&k, &fp, &[7u8; 1024], &seen);
    let over_bound = tagged_entry(&k, &fp, &[7u8; 1025], &seen);
    let cases: &[(&str, &[u8], Option<usize>)] = &[
        ("sealed entry", &entry, Some(CENSUS.len())),
        ("empty", &[], None),
        ("shorter than fixed prefix", &entry[..fixed - 1], None),
        ("wrong header", &wrong, None),
        ("exactly the bound", &at_bound, Some(1024)),
        ("over the bound", &over_bound, None),
        ("declared census runs past end", &entry[..fixed + CENSUS.len() - 1], None),
        ("census ends the entry", &entry[..fixed + CENSUS.len()], Some(CENSUS.len())),
    ];
    for &(label, slice, want) in cases {
        assert_eq!(census_len(slice), want, "census_len case: {label}");
    }
}

// --------------------------------------------------------------------------------- admit runs before the deserializer
#[test]
fn c6_admit_runs_before_deserialize_and_returns_component_with_census() {
    let f = fixture();
    // Sealed under fuel metering, opened by an engine without it: wasmtime refuses the artifact, with the sealing
    // engine's fingerprint passed in so the tag still verifies.
    let other = engine(false);
    assert_ne!(Fingerprint::of(&other).as_bytes(), f.fp.as_bytes(), "a different configuration");
    let control = open(&other, &f.key, &f.fp, &DIGEST, &f.entry, accept);
    assert!(matches!(control.err(), Some(Error::Artifact(_))), "this engine could not deserialize the artifact");

    let refused =
        open(&other, &f.key, &f.fp, &DIGEST, &f.entry, |_, _| Err::<(), _>("charged over the ceiling".to_string()));
    assert_eq!(
        refused.err(),
        Some(Error::Refused("charged over the ceiling".to_string())),
        "the closure's refusal, not Error::Artifact: it ran before the deserializer"
    );

    // Accepting admit receives census + artifact len and open returns component + census.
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
