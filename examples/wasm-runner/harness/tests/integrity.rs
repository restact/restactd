//! The runner hashes the artifact on every RUN, before Wasmtime sees a byte of it, and refuses what
//! it cannot trust or cannot load (ADR-0162 D5).
use wasm_runner_harness::fixtures::{self, FUEL, MEMORY};
use wasm_runner_harness::frame::{self, RunHeader};
use wasm_runner_harness::pulley::{self, Variant};
use wasm_runner_harness::{Doubles, Envelope, Pair, Reply};

fn probe() -> Envelope {
    fixtures::compiled(&fixtures::probe())
}

fn run_with(h: &RunHeader, artifact: &[u8]) -> Reply {
    Pair::get().run(h, artifact, b"echo hi", Doubles::default())
}

fn header(env: &Envelope) -> RunHeader {
    RunHeader { expected_sha256: env.sha256, ..RunHeader::new(&env.artifact, FUEL, MEMORY) }
}

fn assert_internal(r: &Reply, what: &str) {
    let e = r.err();
    assert_eq!(e.code, "internal", "{what}: {}", e.message);
}

#[test]
fn one_flipped_byte_with_the_original_hash_fails_the_integrity_check() {
    let env = probe();
    assert_eq!(run_with(&header(&env), &env.artifact).ok(), b"hi", "the unmutated artifact must run first");
    let n = env.artifact.len();
    // Index 4 sits in Wasmtime's own header, so the answer proves the hash runs before Wasmtime's checks.
    for (label, at) in [("header region", 4usize), ("middle", n / 2), ("last byte", n - 1)] {
        let mut bad = env.artifact.clone();
        bad[at] ^= 0x01;
        let e = run_with(&header(&env), &bad).err().clone();
        assert_eq!((e.code.as_str(), e.message.as_str()), ("internal", "artifact integrity check failed"), "{label}");
    }
}

/// This proves the runner refuses Wasmtime's own artifacts that differ in a feature or a tunable,
/// after the hash matches; it cannot show which difference Wasmtime named, because every refusal
/// maps to the same fixed message.
#[test]
fn an_artifact_from_another_feature_set_or_tunable_is_incompatible_with_the_runner() {
    let env = probe();
    assert_eq!(run_with(&header(&env), &env.artifact).ok(), b"hi", "the runner's own artifact must run first");
    let demo = fixtures::demo();
    for v in [Variant::Gc, Variant::GuardSize] {
        // The true hash: only Wasmtime's compatibility refusal can answer.
        let art = pulley::artifact(&demo, v);
        let h = RunHeader::new(&art, FUEL, MEMORY);
        let e = Pair::get().run(&h, &art, b"", Doubles::default()).err().clone();
        assert_eq!((e.code.as_str(), e.message.as_str()), ("internal", "artifact incompatible with this runner"), "{v:?}");
    }
}

#[test]
fn the_hash_is_checked_on_every_run_of_one_instance() {
    let env = probe();
    let good = frame::run_frame(&header(&env), &env.artifact, b"echo hi");
    let mut bad_artifact = env.artifact.clone();
    let at = bad_artifact.len() / 2;
    bad_artifact[at] ^= 0x01;
    let bad = frame::run_frame(&header(&env), &bad_artifact, b"echo hi");
    let r = Pair::get().run_frames_on_one_instance(&[good.clone(), bad, good]);
    assert_eq!(r[0].as_ref().ok().map(Vec::as_slice), Some(&b"hi"[..]), "first run: {:?}", r[0]);
    let e = r[1].as_ref().expect_err("a flipped byte after a good run");
    assert_eq!((e.code.as_str(), e.message.as_str()), ("internal", "artifact integrity check failed"));
    assert_eq!(r[2].as_ref().ok().map(Vec::as_slice), Some(&b"hi"[..]), "a good run after a refusal: {:?}", r[2]);
}

#[test]
fn no_reserved_byte_and_no_other_version_skips_or_changes_the_check() {
    let env = probe();
    assert_eq!(run_with(&header(&env), &env.artifact).ok(), b"hi", "the unmutated header must run first");
    for pos in 0..3 {
        for v in [0x01u8, 0x80, 0xFF] {
            let mut h = header(&env);
            h.reserved[pos] = v;
            assert_internal(&run_with(&h, &env.artifact), &format!("reserved byte {pos} = {v:#04x}"));
        }
    }
    for v in [0x00u8, 0x02, 0xFF] {
        let mut h = header(&env);
        h.version = v;
        assert_internal(&run_with(&h, &env.artifact), &format!("header version {v:#04x}"));
    }
}

/// The fuel direct mode needs for the trivial verb (measured in `harness_selftest`).
const DIRECT_FUEL: u64 = 4;

/// Smallest header fuel at which `f` succeeds, by bisection over `[1, 10_000_000]`.
fn smallest_fuel(f: impl Fn(u64) -> bool) -> u64 {
    let (mut lo, mut hi) = (1u64, 10_000_000u64);
    assert!(f(hi), "the verb does not finish even under {hi} fuel");
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if f(mid) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo
}

#[test]
fn hashing_and_loading_a_large_artifact_is_not_charged_to_inner_fuel() {
    let small = fixtures::compiled(&fixtures::verb_component(""));
    let large = fixtures::compiled(&fixtures::padded_by_data(4 * 1024 * 1024));
    assert!(large.artifact.len() >= 4 * 1024 * 1024, "the large artifact is {} bytes", large.artifact.len());
    let ok = |e: &Envelope, fuel: u64| Pair::get().run_envelope(e, fuel, MEMORY, b"", Doubles::default()).result.is_ok();
    let f = smallest_fuel(|fuel| ok(&small, fuel));
    // Direct mode, which has no hash or deserialize, needs 4 fuel for this verb; a fixed charge
    // would show here even though it lands in both sizes.
    assert_eq!(f, DIRECT_FUEL, "the pair needs {f} fuel for a verb that direct mode runs in {DIRECT_FUEL}");
    assert!(ok(&large, f), "the large artifact needs more than the small one's {f} fuel: the hash or the load is charged to inner fuel");
}

#[test]
fn a_validate_artifact_carries_no_address_map() {
    for (name, wasm) in [("demo", fixtures::demo()), ("probe", fixtures::probe())] {
        let env = fixtures::compiled(&wasm);
        let marker = b".wasmtime.addrmap";
        assert!(!env.artifact.windows(marker.len()).any(|w| w == marker), "{name}: the artifact has an address map section");
    }
}
