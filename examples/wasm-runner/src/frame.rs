//! The ADR-0024 outer frame and the runner's two script segments.
//!
//! `0x52 0x41 | mode u8 | u32 LE n | script[n] | input`. Every refusal here answers `internal`.
use crate::codes::{err, Failure, INTERNAL};

pub const MAGIC: [u8; 2] = [0x52, 0x41];
#[cfg_attr(feature = "compiler", allow(dead_code))]
pub const MODE_RUN: u8 = 0x01;
#[cfg_attr(not(feature = "compiler"), allow(dead_code))]
pub const MODE_VALIDATE: u8 = 0x02;
/// RUN of an HTTP verb: the frame of `MODE_RUN`, with `request` and `response` linked into the verb.
#[cfg_attr(feature = "compiler", allow(dead_code))]
pub const MODE_HTTP: u8 = 0x03;

#[cfg_attr(feature = "compiler", allow(dead_code))]
pub const HEADER_VERSION: u8 = 1;
#[cfg_attr(not(feature = "compiler"), allow(dead_code))]
pub const ENVELOPE_VERSION: u8 = 2;
/// Version, three reserved bytes, expected sha256, fuel, memory.
#[cfg_attr(feature = "compiler", allow(dead_code))]
pub const HEADER_LEN: usize = 1 + 3 + 32 + 8 + 8;

/// restactd's `DEFAULT_MAX_VERB_FUEL`.
#[cfg_attr(feature = "compiler", allow(dead_code))]
pub const MAX_INNER_FUEL: u64 = 100_000_000_000;
/// restactd's `DEFAULT_MAX_VERB_MEMORY_BYTES`.
#[cfg_attr(feature = "compiler", allow(dead_code))]
pub const MAX_INNER_MEMORY: u64 = 512 * 1024 * 1024;
#[cfg_attr(feature = "compiler", allow(dead_code))]
pub const MIN_INNER_MEMORY: u64 = 64 * 1024;
/// restactd's `MAX_MODULE_BYTES`.
#[cfg_attr(not(feature = "compiler"), allow(dead_code))]
pub const MAX_COMPONENT_BYTES: usize = 10 * 1024 * 1024;

/// Bytes before the script segment: magic, mode and the script length.
pub const OUTER_PREFIX: usize = 7;

pub struct Outer<'a> {
    pub mode: u8,
    pub script: &'a [u8],
    pub input: &'a [u8],
}

pub fn parse_outer(payload: &[u8]) -> Result<Outer<'_>, Failure> {
    if payload.len() < OUTER_PREFIX || payload[0..2] != MAGIC {
        return Err(err(INTERNAL, "missing or unrecognized script frame"));
    }
    let n = u32::from_le_bytes([payload[3], payload[4], payload[5], payload[6]]) as usize;
    let rest = &payload[OUTER_PREFIX..];
    if n > rest.len() {
        return Err(err(INTERNAL, "frame script length out of bounds"));
    }
    Ok(Outer { mode: payload[2], script: &rest[..n], input: &rest[n..] })
}

pub fn unsupported_mode() -> Failure {
    err(INTERNAL, "unsupported frame mode")
}

/// The RUN script segment: a fixed header, then the artifact.
#[cfg_attr(feature = "compiler", allow(dead_code))]
pub struct RunHeader<'a> {
    pub expected_sha256: [u8; 32],
    pub fuel: u64,
    pub memory: u64,
    pub artifact: &'a [u8],
}

#[cfg_attr(feature = "compiler", allow(dead_code))]
pub fn parse_run_header(script: &[u8]) -> Result<RunHeader<'_>, Failure> {
    let bad = |why: &str| err(INTERNAL, format!("invalid run header: {why}"));
    if script.len() < HEADER_LEN {
        return Err(bad("too short"));
    }
    if script[0] != HEADER_VERSION {
        return Err(bad("unknown version"));
    }
    // A reserved byte must stay zero so no flag can ever be smuggled in to skip the hash check.
    if script[1..4].iter().any(|b| *b != 0) {
        return Err(bad("reserved bytes are not zero"));
    }
    let mut expected_sha256 = [0u8; 32];
    expected_sha256.copy_from_slice(&script[4..36]);
    let word = |at: usize| {
        let mut w = [0u8; 8];
        w.copy_from_slice(&script[at..at + 8]);
        u64::from_le_bytes(w)
    };
    let (fuel, memory) = (word(36), word(44));
    if fuel == 0 || fuel > MAX_INNER_FUEL {
        return Err(bad("fuel out of range"));
    }
    if !(MIN_INNER_MEMORY..=MAX_INNER_MEMORY).contains(&memory) {
        return Err(bad("memory out of range"));
    }
    Ok(RunHeader { expected_sha256, fuel, memory, artifact: &script[HEADER_LEN..] })
}

/// The VALIDATE answer: `0x02 | sha256 | imports | functions | artifact`. Each list is `u32 LE count`, then
/// `u16 LE len | name` per entry. The artifact is taken by value and the head spliced in front, so the
/// compile peak holds it once.
#[cfg_attr(not(feature = "compiler"), allow(dead_code))]
pub fn envelope(
    sha256: &[u8; 32],
    imports: &[String],
    functions: &[String],
    mut artifact: Vec<u8>,
) -> Result<Vec<u8>, Failure> {
    let list_len = |names: &[String]| 4 + names.iter().map(|n| n.len() + 2).sum::<usize>();
    let mut head = Vec::with_capacity(1 + 32 + list_len(imports) + list_len(functions));
    head.push(ENVELOPE_VERSION);
    head.extend_from_slice(sha256);
    push_list(&mut head, imports, "imports", "an import name")?;
    push_list(&mut head, functions, "imported functions", "an imported function name")?;
    artifact.splice(0..0, head);
    Ok(artifact)
}

#[cfg_attr(not(feature = "compiler"), allow(dead_code))]
fn push_list(head: &mut Vec<u8>, names: &[String], what: &str, one: &str) -> Result<(), Failure> {
    head.extend_from_slice(
        &u32::try_from(names.len()).map_err(|_| err(INTERNAL, format!("too many {what}")))?.to_le_bytes(),
    );
    for name in names {
        let len = u16::try_from(name.len()).map_err(|_| err(INTERNAL, format!("{one} is too long")))?;
        head.extend_from_slice(&len.to_le_bytes());
        head.extend_from_slice(name.as_bytes());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(version: u8, reserved: [u8; 3], fuel: u64, memory: u64) -> Vec<u8> {
        let mut h = vec![version];
        h.extend_from_slice(&reserved);
        h.extend_from_slice(&[7u8; 32]);
        h.extend_from_slice(&fuel.to_le_bytes());
        h.extend_from_slice(&memory.to_le_bytes());
        h.extend_from_slice(b"art");
        h
    }

    #[test]
    fn a_valid_header_parses_and_leaves_the_artifact() {
        let h = header(1, [0; 3], 5, MIN_INNER_MEMORY);
        let p = parse_run_header(&h).unwrap();
        assert_eq!((p.fuel, p.memory, p.artifact, p.expected_sha256), (5, MIN_INNER_MEMORY, &b"art"[..], [7u8; 32]));
    }

    #[test]
    fn each_broken_field_is_refused_internal() {
        for h in [
            header(0, [0; 3], 5, MIN_INNER_MEMORY),
            header(1, [1, 0, 0], 5, MIN_INNER_MEMORY),
            header(1, [0, 0, 0x80], 5, MIN_INNER_MEMORY),
            header(1, [0; 3], 0, MIN_INNER_MEMORY),
            header(1, [0; 3], MAX_INNER_FUEL + 1, MIN_INNER_MEMORY),
            header(1, [0; 3], 5, MIN_INNER_MEMORY - 1),
            header(1, [0; 3], 5, MAX_INNER_MEMORY + 1),
            vec![1; HEADER_LEN - 1],
        ] {
            assert_eq!(parse_run_header(&h).err().map(|e| e.code), Some(INTERNAL.to_string()));
        }
    }

    #[test]
    fn the_outer_frame_is_cut_by_its_declared_script_length() {
        let mut f = MAGIC.to_vec();
        f.push(MODE_RUN);
        f.extend_from_slice(&2u32.to_le_bytes());
        f.extend_from_slice(b"abin");
        let o = parse_outer(&f).unwrap();
        assert_eq!((o.mode, o.script, o.input), (MODE_RUN, &b"ab"[..], &b"in"[..]));
        f[3..7].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse_outer(&f).is_err());
        assert!(parse_outer(&f[..6]).is_err());
    }

    #[test]
    fn the_http_mode_byte_is_carried_with_the_same_script_and_input_cut() {
        let mut f = MAGIC.to_vec();
        f.push(0x03);
        f.extend_from_slice(&2u32.to_le_bytes());
        f.extend_from_slice(b"abin");
        let o = parse_outer(&f).unwrap();
        assert_eq!((o.mode, o.script, o.input), (0x03, &b"ab"[..], &b"in"[..]));
    }

    fn lists(e: &[u8], at: usize) -> (Vec<String>, usize) {
        let n = u32::from_le_bytes(e[at..at + 4].try_into().unwrap()) as usize;
        let mut at = at + 4;
        let mut out = Vec::new();
        for _ in 0..n {
            let len = u16::from_le_bytes([e[at], e[at + 1]]) as usize;
            out.push(String::from_utf8(e[at + 2..at + 2 + len].to_vec()).unwrap());
            at += 2 + len;
        }
        (out, at)
    }

    #[test]
    fn the_envelope_is_version_two() {
        assert_eq!(ENVELOPE_VERSION, 2);
    }

    #[test]
    fn the_envelope_keeps_declaration_order_and_the_artifact_last() {
        let functions = ["b@1#f".to_string(), "b@1#e".to_string(), "a#g".to_string()];
        let e = envelope(&[1u8; 32], &["b@1".into(), "a".into()], &functions, b"AR".to_vec()).unwrap();
        assert_eq!(e[0], 2);
        assert_eq!(&e[1..33], &[1u8; 32]);
        assert_eq!(&e[33..37], &2u32.to_le_bytes());
        let (imports, at) = lists(&e, 33);
        assert_eq!(imports, ["b@1", "a"]);
        assert_eq!(&e[at..at + 4], &3u32.to_le_bytes());
        let (got, at) = lists(&e, at);
        assert_eq!(got, functions);
        assert_eq!(&e[at..], b"AR");
    }

    #[test]
    fn an_empty_function_list_is_a_zero_count_before_the_artifact() {
        let e = envelope(&[1u8; 32], &["a".into()], &[], b"AR".to_vec()).unwrap();
        assert_eq!(&e[37..], &[1, 0, b'a', 0, 0, 0, 0, b'A', b'R']);
    }

    #[test]
    fn a_function_entry_too_long_for_a_u16_length_is_refused() {
        let long = "x".repeat(usize::from(u16::MAX) + 1);
        assert!(envelope(&[1u8; 32], &[], &[long], b"AR".to_vec()).is_err());
    }
}
