//! The script-runner wire format (ADR-0024).
//!
//! A source-language verb's executable is the shared interpreter component, so
//! the host frames the verb's stored source ahead of the request input into the
//! single payload the runner's 0.1.0 `invoke(payload)` receives. These helpers
//! pin that wire layout and the compile-only-validation budget; the host side of
//! the cross-crate contract is unit-tested against the runner's mirror parser.

use super::types::Limits;

/// An event a frame that commits its write set together holds until then (ADR-0046, ADR-0161 D10).
#[derive(Debug)]
pub(crate) struct HeldEvent {
    pub topic: String,
    pub name: String,
    pub data: String,
    /// Set where nothing was stored at the topic: who to judge again after the commit (ADR-0223 D9).
    pub second_look: Option<std::sync::Arc<crate::policy::Publishing>>,
    /// For the streams open at the commit only, and never kept (ADR-0233).
    pub ephemeral: bool,
}

/// The marks such a frame takes when it starts, so a late publish is judged against the moment the
/// frame began (ADR-0161 D10, ADR-0158 D7): the deletion mark and the reserved dispatch value `S0`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameMarks {
    pub deletion: u64,
    pub s0: u64,
}

/// What a frame holds for its commit, in call order, and the marks it started with.
#[derive(Debug, Default)]
pub(crate) struct HeldEvents {
    pub events: Vec<HeldEvent>,
    pub marks: Option<FrameMarks>,
    /// On a capturing bus, how much it had captured when the frame started.
    pub captured: usize,
}

/// Frame mode bytes — MUST stay in sync with examples/js-runner/src/lib.rs and
/// examples/py-runner/src/lib.rs.
pub(crate) const FRAME_RUN: u8 = 0x01;
pub(crate) const FRAME_VALIDATE: u8 = 0x02;
/// A run of a verb deployed with `http=true` (ADR-0161 D16).
pub(crate) const FRAME_HTTP: u8 = 0x03;

/// The mode a script verb's run frame carries.
pub(crate) fn run_mode(dv: &crate::registry::DeployedVerb) -> u8 {
    if dv.http.is_some() {
        FRAME_HTTP
    } else {
        FRAME_RUN
    }
}

/// The heap both script runners give a verb's interpreter (ADR-0126 D5). The runners pin the
/// same value in their own `SCRIPT_HEAP_BYTES`; a host unit test fails if either drifts.
pub(crate) const SCRIPT_HEAP_BYTES: usize = 24 * 1024 * 1024;

/// Prefix of a host error the runners raise as a catchable exception (ADR-0126 D3). The host
/// writes it, followed by `code`, U+0001 and the detail, as the content type of a refused
/// script-frame `get-bytes`.
pub(crate) const HOST_ERROR_TAG: &str = "\u{1}restact-host-error\u{1}";

/// Codes the script runners mint themselves and refuse a script's hand-built tag for; the host
/// trusts them from a script frame. Both runners declare the same list; a unit test pins them.
pub(crate) const RUNNER_CODES: &[&str] =
    &["cpu-budget", "memory-limit", "internal", "invalid-verb-response", "script-error"];

/// The heap a frame's verb runs in: `Some` for a source-language deployment (one with a
/// `source_sha256`), `None` for a compiled or native verb.
pub(crate) fn script_heap_for(source_sha256: Option<&str>) -> Option<usize> {
    source_sha256.map(|_| SCRIPT_HEAP_BYTES)
}

/// The part of its memory a page of a verb's `query` may take, as a divisor (ADR-0071 B6). The Python runner holds each
/// value in several forms at once, so its page is smaller.
pub(crate) fn page_divisor(source_media_type: &str) -> usize {
    if source_media_type == "text/x-python" {
        12
    } else {
        4
    }
}

/// Cap on the source bytes a runtime parses at upload (sec-F1) — far below the
/// wasm `MAX_MODULE_BYTES`, since a single verb script is small.
pub(crate) const MAX_SOURCE_BYTES: usize = 256 * 1024;

/// Fuel per source byte granted to compile-only validation: 2x Python's measured ~2700
/// fuel/byte, so a valid source up to [`MAX_SOURCE_BYTES`] is never rejected for CPU
/// (restact#491, ADR-0123).
pub(crate) const VALIDATE_FUEL_PER_BYTE: u64 = 5500;

/// The default `RESTACT_SOURCE_VALIDATE_WALL_MS` (restact#491, ADR-0123).
pub(crate) const DEFAULT_SOURCE_VALIDATE_WALL_MS: u64 = 5000;
/// The wall bound on validating a host-shipped example source at boot or reset. The operator's
/// `RESTACT_SOURCE_VALIDATE_WALL_MS` bounds untrusted uploads; a trusted file needs only a backstop
/// (ADR-0123).
pub(crate) const SEED_SOURCE_VALIDATE_WALL_MS: u64 = 60_000;
/// The floor of `RESTACT_SOURCE_VALIDATE_WALL_MS`.
pub(crate) const MIN_SOURCE_VALIDATE_WALL_MS: u64 = 100;

/// Budget for compile-only validation, so a pathological parser is bounded well below
/// the run-time limits (sec-F1 / perf-F5). Fuel derives from the source cap; the wall
/// window here is the default, the executor substitutes the operator's
/// `RESTACT_SOURCE_VALIDATE_WALL_MS` (never uploader-set).
pub(crate) const VALIDATE_LIMITS: Limits = Limits {
    fuel: MAX_SOURCE_BYTES as u64 * VALIDATE_FUEL_PER_BYTE,
    memory_bytes: 64 * 1024 * 1024,
    wall_clock_ms: DEFAULT_SOURCE_VALIDATE_WALL_MS,
};

/// Resolve `RESTACT_SOURCE_VALIDATE_WALL_MS` against the effective
/// `RESTACT_MAX_VERB_WALL_MS`. Unset or empty: the default, clamped to the max wall so
/// lowering the max alone never refuses boot. Set: must be an integer in
/// `100..=max_verb_wall_ms`, else an error naming the variable (the caller refuses boot).
pub(crate) fn resolve_source_validate_wall_ms(raw: Option<&str>, max_verb_wall_ms: u64) -> Result<u64, String> {
    match raw.map(str::trim) {
        None | Some("") => Ok(DEFAULT_SOURCE_VALIDATE_WALL_MS.min(max_verb_wall_ms).max(MIN_SOURCE_VALIDATE_WALL_MS)),
        Some(v) => match v.parse::<u64>() {
            Ok(n) if (MIN_SOURCE_VALIDATE_WALL_MS..=max_verb_wall_ms).contains(&n) => Ok(n),
            _ => Err(format!(
                "RESTACT_SOURCE_VALIDATE_WALL_MS must be an integer in {MIN_SOURCE_VALIDATE_WALL_MS}..={max_verb_wall_ms} (the effective RESTACT_MAX_VERB_WALL_MS), got '{v}'"
            )),
        },
    }
}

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
        // Independent literals, not the constants under test: the cap is 256 KiB and the
        // budget must cover 5500 fuel/byte of it (256 * 1024 * 5500 = 1_441_792_000).
        let (cap, fuel) = std::hint::black_box((MAX_SOURCE_BYTES, VALIDATE_LIMITS.fuel));
        assert_eq!(cap, 262_144);
        assert!(fuel >= 1_441_792_000, "validation fuel {fuel} must cover a max-size source");
    }

    #[test]
    fn source_validate_wall_resolution() {
        assert_eq!(resolve_source_validate_wall_ms(None, 30_000), Ok(5000));
        assert_eq!(resolve_source_validate_wall_ms(Some(""), 30_000), Ok(5000));
        assert_eq!(resolve_source_validate_wall_ms(None, 1000), Ok(1000), "default clamps to a lowered max wall");
        assert_eq!(resolve_source_validate_wall_ms(Some("100"), 30_000), Ok(100));
        assert_eq!(resolve_source_validate_wall_ms(Some("30000"), 30_000), Ok(30_000));
        for bad in ["99", "0", "abc", "-5", "30001", "1.5"] {
            let e = resolve_source_validate_wall_ms(Some(bad), 30_000).unwrap_err();
            assert!(e.contains("RESTACT_SOURCE_VALIDATE_WALL_MS"), "{e}");
        }
        assert!(
            resolve_source_validate_wall_ms(Some("5000"), 1000).is_err(),
            "explicit value above a lowered max wall"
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

    /// The JS runner's interrupt-tick cap must not fire before the host's default per-verb fuel
    /// ceiling would, so at that ceiling restactd's fuel and wall limits fire first. The runner declares
    /// `MAX_INTERRUPT_TICKS` and `MIN_FUEL_PER_TICK` (the least fuel one tick is measured to cost);
    /// their product must reach `DEFAULT_MAX_VERB_FUEL`. Read as text, like the heap pin below.
    #[test]
    fn js_runner_interrupt_cap_never_preempts_the_fuel_ceiling() {
        use super::super::types::DEFAULT_MAX_VERB_FUEL;
        const JS: &str = include_str!("../../../examples/js-runner/src/lib.rs");

        fn const_of(src: &str, name: &str) -> u64 {
            let line = src
                .lines()
                .map(str::trim)
                .find(|l| l.starts_with(&format!("const {name}")) || l.starts_with(&format!("pub const {name}")))
                .unwrap_or_else(|| panic!("the js-runner must define `const {name}`"));
            let rhs = line.split_once('=').expect("const has a value").1.trim().trim_end_matches(';');
            rhs.split('*')
                .map(|t| t.trim().replace('_', "").parse::<u64>().unwrap_or_else(|_| panic!("{name}: `{rhs}`")))
                .product()
        }

        let ticks = const_of(JS, "MAX_INTERRUPT_TICKS");
        let fuel = const_of(JS, "MIN_FUEL_PER_TICK");
        assert!(ticks > 0 && fuel > 0, "both constants must be nonzero");
        assert!(
            ticks.saturating_mul(fuel) >= DEFAULT_MAX_VERB_FUEL,
            "{ticks} ticks x {fuel} fuel/tick is below DEFAULT_MAX_VERB_FUEL ({DEFAULT_MAX_VERB_FUEL}): \
             the runner's cap would preempt the host fuel ceiling"
        );
        // The embedder's value can only lower the cap: the unset and empty arm yields the pinned
        // constant, and the parsed value is bounded above by it. Together with the empty guest
        // environment pin, restactd's effective cap is always `MAX_INTERRUPT_TICKS`.
        let seam =
            JS.split_once("fn tick_cap(").unwrap_or_else(|| panic!("the js-runner must define the `tick_cap` seam")).1;
        let seam = seam.split("\n}\n").next().unwrap_or(seam);
        assert!(
            seam.lines().any(|l| l.trim() == "let Some(raw) = raw else { return Ok(MAX_INTERRUPT_TICKS) };"),
            "`tick_cap` must yield MAX_INTERRUPT_TICKS when the variable is unset"
        );
        assert!(
            seam.contains("min(MAX_INTERRUPT_TICKS"),
            "`tick_cap` must bound the parsed value above by MAX_INTERRUPT_TICKS so it can only lower the cap"
        );
        // Every run arm of `invoke` takes the cap from `tick_cap`; an HTTP verb's `handle` is no
        // exception. Scoped to `invoke`'s body, so a guard arm, an extra arm or a shadowed `cap` shows.
        let body =
            JS.split_once("fn invoke(payload").unwrap_or_else(|| panic!("the js-runner must define `Guest::invoke`")).1;
        let body = body.split("\n    }\n").next().unwrap_or(body);
        assert_eq!(body.matches("let cap").count(), 1, "`invoke` must bind `cap` once");
        assert!(body.contains("let cap = tick_cap("), "`invoke` must read `cap` from `tick_cap`");
        assert!(!body.contains("MAX_INTERRUPT_TICKS"), "`invoke` must not run a frame under the constant");
        let arms: Vec<&str> = body.lines().map(str::trim).filter(|l| l.contains("=> run")).collect();
        for arm in &arms {
            assert!(arm.contains("input, cap"), "js-runner `invoke` must run every frame under `cap`: {arm}");
        }
        for arm in [
            "FRAME_RUN => run_with_limits(f.script, f.input, cap, heap),",
            "FRAME_HTTP => run_mode(f.script, f.input, cap, heap, true),",
        ] {
            assert!(arms.contains(&arm), "js-runner `invoke` must keep the arm {arm}");
        }
    }

    /// ADR-0126 D5: the script heap is decided in one place (the host), and both runners must
    /// size their heap to it, or the quarter-of-the-heap read cap no longer protects what it
    /// says it protects. Runner sources are read as text (test code only): each must name a
    /// `SCRIPT_HEAP_BYTES` constant equal to the host's, and spell the host-error tag the host
    /// writes into a refusal.
    #[test]
    fn both_runners_pin_the_host_script_heap_and_host_error_tag() {
        const JS: &str = include_str!("../../../examples/js-runner/src/lib.rs");
        const PY: &str = include_str!("../../../examples/py-runner/src/lib.rs");

        // `const SCRIPT_HEAP_BYTES: usize = 24 * 1024 * 1024;` -> the product of the literals.
        fn heap_of(src: &str, who: &str) -> usize {
            let line = src
                .lines()
                .map(str::trim)
                .find(|l| l.starts_with("const SCRIPT_HEAP_BYTES") || l.starts_with("pub const SCRIPT_HEAP_BYTES"))
                .unwrap_or_else(|| panic!("{who} must define `const SCRIPT_HEAP_BYTES`"));
            let rhs = line.split_once('=').expect("const has a value").1.trim().trim_end_matches(';');
            rhs.split('*')
                .map(|t| t.trim().replace('_', "").parse::<usize>().unwrap_or_else(|_| panic!("{who}: `{rhs}`")))
                .product()
        }

        assert_eq!(SCRIPT_HEAP_BYTES, 24 * 1024 * 1024, "the heap both runners are built around");
        assert_eq!(heap_of(JS, "the js-runner"), SCRIPT_HEAP_BYTES, "js-runner heap drifted from the host");
        assert_eq!(heap_of(PY, "the py-runner"), SCRIPT_HEAP_BYTES, "py-runner heap drifted from the host");

        // The production declarations and call sites, matched whole so a runner's own test
        // module cannot satisfy the pin.
        assert_eq!(HOST_ERROR_TAG, "\u{1}restact-host-error\u{1}");
        let decl = format!("const HOST_ERR_TAG: &str = \"{}\";", HOST_ERROR_TAG.replace('\u{1}', "\\u{1}"));
        let has_line = |src: &str, want: &str| src.lines().any(|l| l.trim() == want);
        assert!(has_line(JS, &decl), "js-runner must declare the host-error tag as the host spells it");
        assert!(has_line(PY, &decl), "py-runner must declare the host-error tag as the host spells it");
        // By value: the copies can agree on a list that has lost a code, and a lost code turns a
        // runner's own fault into a 422.
        assert_eq!(RUNNER_CODES, ["cpu-budget", "memory-limit", "internal", "invalid-verb-response", "script-error"]);
        let codes = format!(
            "const RUNNER_CODES: &[&str] = &[{}];",
            RUNNER_CODES.iter().map(|c| format!("\"{c}\"")).collect::<Vec<_>>().join(", ")
        );
        assert!(has_line(JS, &codes), "js-runner RUNNER_CODES drifted from the host's");
        assert!(has_line(PY, &codes), "py-runner RUNNER_CODES drifted from the host's");
        // The sentence a forged host code is answered with is spelled once in each of the three places
        // that write it (`gate_guest_codes` and both runners); the shape is pinned here.
        let forged = "format!(\"the verb raised '{code}', a code only the host may raise: {message}\"";
        for (who, src) in [("js-runner", JS), ("py-runner", PY), ("gate_guest_codes", include_str!("../wasm_exec.rs"))]
        {
            assert!(src.contains(forged), "{who} must word a forged host code as the other two do");
        }
        // The counting allocator owns the cap; QuickJS's own limit would refuse first, unrecorded.
        let code_lines = || JS.lines().map(str::trim).filter(|l| !l.starts_with("//"));
        assert!(
            code_lines().any(|l| l.contains("Runtime::new_with_alloc(") && l.contains("heap")),
            "js-runner must build the QuickJS runtime on an allocator sized from new_runtime's heap argument"
        );
        assert!(
            !code_lines().any(|l| l.contains("set_memory_limit(")),
            "js-runner must not set QuickJS's own memory limit: a refusal there leaves no record"
        );
        for call in [
            "run_with_limits(script, input, max_ticks, SCRIPT_HEAP_BYTES)",
            "validate_with_heap(script, SCRIPT_HEAP_BYTES)",
        ] {
            assert!(has_line(JS, call), "js-runner production paths must pass SCRIPT_HEAP_BYTES: `{call}`");
        }
        assert!(
            PY.contains("ResourceLimits::default().max_memory(SCRIPT_HEAP_BYTES)"),
            "py-runner must size the monty heap with SCRIPT_HEAP_BYTES"
        );
    }

    /// ADR-0126 D2: only a source-language verb (one with a `source_sha256`) runs in a runner, so
    /// only its frame carries the heap the read cap derives from; a compiled verb's frame has none.
    #[test]
    fn only_a_source_verb_frame_gets_a_script_heap() {
        assert_eq!(script_heap_for(Some("0123abcd")), Some(SCRIPT_HEAP_BYTES));
        assert_eq!(script_heap_for(None), None);
    }
}
