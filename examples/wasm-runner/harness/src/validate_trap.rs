//! What a host answers when a VALIDATE call traps instead of returning a frame (ADR-0162 H14).
//! A compile that outgrows the compiler build's declared maximum cannot return a refusal, so the host
//! reads the first bytes of the instance's stderr for one of the markers only trusted code writes.
use crate::engine::Inv;

/// How much of the compiler's stderr a host keeps; writes past it are accepted and dropped.
pub const CAPTURE_BYTES: usize = 4096;

/// std's allocation-failure line, Wasmtime's `OutOfMemory` text, and std's oversized-request panic.
pub const MARKERS: [&str; 3] = ["memory allocation of ", "out of memory", "capacity overflow"];

/// restactd's memory refusal at its default ceiling, which the compiler's maximum equals.
pub const MEMORY_TEXT: &str = "compiling the component needs more memory than this host allows (RESTACT_COMPILE_MAX_MEMORY_MB = 1024)";

/// restactd's answer to a compile child that crashed.
pub const CRASH_TEXT: &str = "the host could not compile the component";

/// The answer for a trapped VALIDATE. A recompile of a stored component is never a memory refusal:
/// restactd answers it `internal` either way.
pub fn classify(capture: &[u8], recompile: bool) -> Inv {
    let seen = &capture[..capture.len().min(CAPTURE_BYTES)];
    let marked = !recompile && MARKERS.iter().any(|m| seen.windows(m.len()).any(|w| w == m.as_bytes()));
    if marked {
        Inv::new("invalid-component", MEMORY_TEXT)
    } else {
        Inv::new("internal", CRASH_TEXT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CRASH: (&str, &str) = ("internal", CRASH_TEXT);
    const MEMORY: (&str, &str) = ("invalid-component", MEMORY_TEXT);

    fn answer(capture: &[u8], recompile: bool) -> (String, String) {
        let i = classify(capture, recompile);
        (i.code, i.message)
    }

    fn expect(capture: &[u8], want: (&str, &str)) {
        assert_eq!(answer(capture, false), (want.0.to_string(), want.1.to_string()), "{:?}", String::from_utf8_lossy(capture));
    }

    /// A marker starting at byte 4,096 of a 5,000-byte capture.
    fn past_the_capture() -> Vec<u8> {
        let mut v = vec![b'.'; 5000];
        v[CAPTURE_BYTES..CAPTURE_BYTES + "out of memory".len()].copy_from_slice(b"out of memory");
        v
    }

    #[test]
    fn an_empty_capture_is_a_crash() {
        expect(b"", CRASH);
    }

    #[test]
    fn a_panic_that_is_not_about_memory_is_a_crash() {
        expect(b"thread 'main' panicked at src/lib.rs:1:1:\nindex out of bounds: the len is 3 but the index is 7\n", CRASH);
    }

    #[test]
    fn the_std_allocation_line_is_memory() {
        expect(b"memory allocation of 134217728 bytes failed\n", MEMORY);
    }

    #[test]
    fn wasmtimes_out_of_memory_report_is_memory() {
        expect(b"thread 'main' panicked at x.rs:1:1:\nunhandled out-of-memory error: out of memory (failed to allocate 64 bytes)\n", MEMORY);
    }

    #[test]
    fn a_capacity_overflow_is_memory() {
        expect(b"thread 'main' panicked at library/alloc/src/raw_vec.rs:1:1:\ncapacity overflow\n", MEMORY);
    }

    #[test]
    fn a_marker_past_the_capture_is_not_seen() {
        expect(&past_the_capture(), CRASH);
    }

    #[test]
    fn a_recompile_is_never_the_memory_refusal() {
        let cases: [&[u8]; 6] = [
            b"",
            b"index out of bounds",
            b"memory allocation of 8 bytes failed",
            b"unhandled out-of-memory error: out of memory (failed to allocate 64 bytes)",
            b"capacity overflow",
            &past_the_capture(),
        ];
        for c in cases {
            assert_eq!(answer(c, true), (CRASH.0.to_string(), CRASH.1.to_string()), "{:?}", String::from_utf8_lossy(c));
        }
    }
}
