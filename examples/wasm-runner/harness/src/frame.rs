//! The ADR-0024 outer frame and the wasm-runner's script segments. The byte layouts live here and
//! nowhere else in the harness; a test builds frames through these functions and never by hand,
//! except where it mutates one field on purpose.
use sha2::{Digest, Sha256};

pub const MAGIC: [u8; 2] = [0x52, 0x41];
pub const MODE_RUN: u8 = 0x01;
pub const MODE_VALIDATE: u8 = 0x02;
/// RUN of a verb whose record carries `http`: `request` and `response` are linked into it.
pub const MODE_HTTP: u8 = 0x03;

/// restactd's `DEFAULT_MAX_VERB_FUEL`.
pub const MAX_INNER_FUEL: u64 = 100_000_000_000;
/// restactd's `DEFAULT_MAX_VERB_MEMORY_BYTES`.
pub const MAX_INNER_MEMORY: u64 = 512 * 1024 * 1024;
pub const MIN_INNER_MEMORY: u64 = 64 * 1024;
/// restactd's `MAX_MODULE_BYTES`.
pub const MAX_COMPONENT_BYTES: usize = 10 * 1024 * 1024;

pub const HEADER_VERSION: u8 = 1;
pub const ENVELOPE_VERSION: u8 = 2;
/// version, three reserved bytes, hash, fuel, memory.
pub const HEADER_LEN: usize = 1 + 3 + 32 + 8 + 8;

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// `magic | mode | u32 LE n | script | input`.
pub fn outer(mode: u8, script: &[u8], input: &[u8]) -> Vec<u8> {
    let mut f = MAGIC.to_vec();
    f.push(mode);
    f.extend_from_slice(&(script.len() as u32).to_le_bytes());
    f.extend_from_slice(script);
    f.extend_from_slice(input);
    f
}

/// The run header, field by field, so a test can break exactly one.
#[derive(Clone, Debug)]
pub struct RunHeader {
    pub version: u8,
    pub reserved: [u8; 3],
    pub expected_sha256: [u8; 32],
    pub fuel: u64,
    pub memory: u64,
}

impl RunHeader {
    /// A valid header for `artifact` under the given limits.
    pub fn new(artifact: &[u8], fuel: u64, memory: u64) -> Self {
        Self { version: HEADER_VERSION, reserved: [0; 3], expected_sha256: sha256(artifact), fuel, memory }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut h = vec![self.version];
        h.extend_from_slice(&self.reserved);
        h.extend_from_slice(&self.expected_sha256);
        h.extend_from_slice(&self.fuel.to_le_bytes());
        h.extend_from_slice(&self.memory.to_le_bytes());
        h
    }
}

/// A RUN frame: the header, then the artifact, then the verb's input after the script segment.
pub fn run_frame(header: &RunHeader, artifact: &[u8], input: &[u8]) -> Vec<u8> {
    run_frame_mode(MODE_RUN, header, artifact, input)
}

/// A RUN frame in `mode` (`MODE_RUN` or `MODE_HTTP`).
pub fn run_frame_mode(mode: u8, header: &RunHeader, artifact: &[u8], input: &[u8]) -> Vec<u8> {
    let mut script = header.encode();
    script.extend_from_slice(artifact);
    outer(mode, &script, input)
}

/// A VALIDATE frame; `input` is empty on the wire contract.
pub fn validate_frame(component: &[u8]) -> Vec<u8> {
    outer(MODE_VALIDATE, component, &[])
}

/// What VALIDATE returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Envelope {
    pub sha256: [u8; 32],
    pub imports: Vec<String>,
    /// `<import name>#<function>` for each function an imported instance declares.
    pub functions: Vec<String>,
    pub artifact: Vec<u8>,
}

impl Envelope {
    pub fn parse(b: &[u8]) -> Result<Self, String> {
        let mut at = 0usize;
        let version = take(b, &mut at, 1)?[0];
        if version != ENVELOPE_VERSION {
            return Err(format!("envelope version {version}, expected {ENVELOPE_VERSION}"));
        }
        let sha256: [u8; 32] = take(b, &mut at, 32)?.try_into().expect("32 bytes");
        let imports = name_list(b, &mut at)?;
        let functions = name_list(b, &mut at)?;
        Ok(Self { sha256, imports, functions, artifact: b[at..].to_vec() })
    }
}

fn take<'a>(b: &'a [u8], at: &mut usize, n: usize) -> Result<&'a [u8], String> {
    let s = b.get(*at..*at + n).ok_or_else(|| format!("envelope truncated at byte {at}"))?;
    *at += n;
    Ok(s)
}

/// `u32 LE count`, then `u16 LE len | UTF-8 name` per entry.
fn name_list(b: &[u8], at: &mut usize) -> Result<Vec<String>, String> {
    let count = u32::from_le_bytes(take(b, at, 4)?.try_into().expect("4 bytes")) as usize;
    let mut names = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let n = u16::from_le_bytes(take(b, at, 2)?.try_into().expect("2 bytes")) as usize;
        names.push(String::from_utf8(take(b, at, n)?.to_vec()).map_err(|e| e.to_string())?);
    }
    Ok(names)
}

/// The sentence a runner uses for a verb that raised a code only the host may raise (ADR-0147).
pub fn forged_sentence(code: &str, message: &str) -> String {
    format!("the verb raised '{code}', a code only the host may raise: {message}")
}

/// restactd's refusal text for a disallowed import. `tests/import-policy.json` carries the same
/// template and both harness and restactd tests hold it to this.
pub const DISALLOWED_IMPORT_TEMPLATE: &str = "module imports forbidden interface '{import}'";

pub fn disallowed_import_message(import: &str) -> String {
    DISALLOWED_IMPORT_TEMPLATE.replace("{import}", import)
}
