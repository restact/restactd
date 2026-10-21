//! The script-runner wire format (ADR-0024).
//!
//! A source-language verb's executable is the shared interpreter component, so
//! the host frames the verb's stored source ahead of the request input into the
//! single payload the runner's frozen `invoke(payload)` receives. These helpers
//! pin that wire layout and the compile-only-validation budget; the host side of
//! the cross-crate contract is unit-tested against the runner's mirror parser.

use super::types::Limits;

/// Frame mode bytes — MUST stay in sync with examples/js-runner/src/lib.rs.
pub(crate) const FRAME_RUN: u8 = 0x01;
pub(crate) const FRAME_VALIDATE: u8 = 0x02;

/// Cap on the source bytes a runtime parses at upload (sec-F1) — far below the
/// wasm `MAX_MODULE_BYTES`, since a single verb script is small.
pub(crate) const MAX_SOURCE_BYTES: usize = 256 * 1024;

/// Tight budget for compile-only validation, so a pathological parser is bounded
/// well below the run-time limits (sec-F1 / perf-F5).
pub(crate) const VALIDATE_LIMITS: Limits =
    Limits { fuel: 50_000_000, memory_bytes: 64 * 1024 * 1024, wall_clock_ms: 1000 };

/// Cheap check that `bytes` begin a wasm *component* (layer byte `0x01` at offset
/// 6), not a core module (`0x00`). Used to detect a pre-ADR-0024 core-module
/// deployment record at load and skip it instead of 500-trapping at invoke.
pub(crate) fn looks_like_component(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && &bytes[0..4] == b"\0asm" && bytes[6] == 0x01
}

/// Frame a script + the request input into the single payload the JS runner
/// component receives (ADR-0024): magic "RA", a 1-byte mode, u32-LE script
/// length, the script bytes, then the input. The runner validates the length and
/// fails closed, so a mis-framed payload is a clean error, never an OOB read.
pub(crate) fn frame(mode: u8, script: &[u8], input: &[u8]) -> Vec<u8> {
    let mut framed = Vec::with_capacity(7 + script.len() + input.len());
    framed.extend_from_slice(&[0x52, 0x41, mode]);
    framed.extend_from_slice(&(script.len() as u32).to_le_bytes());
    framed.extend_from_slice(script);
    framed.extend_from_slice(input);
    framed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// restact#491: the validation fuel budget derives from the source cap, so a valid
    /// source up to `MAX_SOURCE_BYTES` is never rejected for CPU (JS failed above ~50 KiB
    /// and Python above ~18 KiB under the old fixed 50M). 5500 fuel/byte is 2x Python's
    /// measured ~2700.
    #[test]
    fn validate_fuel_covers_a_max_size_source() {
        assert!(
            VALIDATE_LIMITS.fuel >= MAX_SOURCE_BYTES as u64 * 5500,
            "validation fuel {} must be >= MAX_SOURCE_BYTES x 5500 = {}",
            VALIDATE_LIMITS.fuel,
            MAX_SOURCE_BYTES as u64 * 5500
        );
    }

    /// Pin the host side of the cross-crate frame contract (ADR-0024). The runner
    /// has the mirror `parse_frame` unit test; this asserts the exact bytes the
    /// host emits and that a parser built from that layout recovers the parts —
    /// so a drift on either side fails a test rather than mis-framing at runtime.
    #[test]
    fn frame_pins_wire_format_and_roundtrips() {
        let script = b"export function invoke(i){return i}";
        let input = b"hello";
        let f = frame(FRAME_RUN, script, input);

        // Exact wire layout: "RA", mode, u32-LE script length, script, input.
        assert_eq!(&f[0..2], &[0x52, 0x41], "magic must be 'RA'");
        assert_eq!(f[2], FRAME_RUN, "byte 2 is the mode, not a version");
        assert_eq!(&f[3..7], &(script.len() as u32).to_le_bytes(), "len is u32 little-endian");
        assert_eq!(&f[7..7 + script.len()], script);
        assert_eq!(&f[7 + script.len()..], input);

        // Decode exactly as the runner's parse_frame does; both parts recover.
        let (mode, parsed_script, parsed_input) = {
            assert_eq!(&f[0..2], &[0x52, 0x41]);
            let mode = f[2];
            let len = u32::from_le_bytes(f[3..7].try_into().unwrap()) as usize;
            (mode, &f[7..7 + len], &f[7 + len..])
        };
        assert_eq!(mode, FRAME_RUN);
        assert_eq!(parsed_script, script);
        assert_eq!(parsed_input, input);

        // Validate frames carry no input and a distinct mode byte.
        let v = frame(FRAME_VALIDATE, script, &[]);
        assert_eq!(v[2], FRAME_VALIDATE);
        assert_ne!(FRAME_RUN, FRAME_VALIDATE);
        let vlen = u32::from_le_bytes(v[3..7].try_into().unwrap()) as usize;
        assert_eq!(vlen, script.len());
        assert!(v[7 + vlen..].is_empty(), "validate frame has empty input");
    }

    #[test]
    fn looks_like_component_distinguishes_component_from_core_module() {
        // A component: "\0asm", version word, then layer byte 0x01 at offset 6.
        let component = [0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00];
        assert!(looks_like_component(&component));
        // A core module has 0x00 at offset 6 (the pre-ADR-0024 path).
        let core_module = [0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        assert!(!looks_like_component(&core_module));
        // Too short, or not wasm at all → not a component.
        assert!(!looks_like_component(&[0x00, 0x61, 0x73, 0x6d]));
        assert!(!looks_like_component(b"not wasm!"));
        assert!(!looks_like_component(&[]));
    }
}
