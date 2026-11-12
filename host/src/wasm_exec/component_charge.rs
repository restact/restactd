//! What one loaded component is charged against `RESTACT_LOADED_COMPONENTS_MAX_BYTES`.
use wasmtime::component::Component;

/// The charge is a multiple of this, and every charge includes one.
pub(crate) const CHARGE_GRANULE: u64 = 64 * 1024;
/// The largest compiled artifact the host accepts.
pub(crate) const MAX_ARTIFACT_BYTES: u64 = 64 * 1024 * 1024;
/// No entry is charged more than this: twice the artifact cap.
pub(crate) const CEILING: u64 = 2 * MAX_ARTIFACT_BYTES;
/// The operator's variable.
pub(crate) const VARIABLE: &str = "RESTACT_LOADED_COMPONENTS_MAX_BYTES";

/// The version byte of the census encoding; bumped when the encoding or any coefficient changes.
pub(crate) const CENSUS_VERSION: u8 = 1;

/// Bytes charged per counted item (twice the heap one item took, rounded up to 16 B).
pub(crate) const C_FUNCTION: u64 = 64;
pub(crate) const C_EXPORT: u64 = 320;
pub(crate) const C_GLOBAL: u64 = 128;
pub(crate) const C_TYPE: u64 = 1120;
pub(crate) const C_VALTYPE: u64 = 96;
pub(crate) const C_DATA_SEGMENT: u64 = 32;
pub(crate) const C_MEMORY_OR_TABLE: u64 = 320;

/// The counted items of a component, summed over every core module it contains.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Census {
    pub functions: u64,
    pub exports: u64,
    pub globals: u64,
    /// Core function types, each member of a rec group counted.
    pub types: u64,
    /// Valtypes in function types' parameters and results.
    pub valtypes: u64,
    pub data_segments: u64,
    pub memories_and_tables: u64,
}

impl Census {
    /// The bytes sealed beside the artifact: a version byte first, at most 1 KiB.
    pub(crate) fn encode(&self) -> Vec<u8> {
        todo!()
    }

    /// The inverse of [`encode`](Self::encode); a wrong version, a short buffer or one over 1 KiB is an error.
    pub(crate) fn decode(_bytes: &[u8]) -> Result<Self, String> {
        todo!()
    }
}

/// `round_up(64 KiB + 2 * image_len + the census terms, 64 KiB)`.
pub(crate) fn charge(_image_len: u64, _census: &Census) -> u64 {
    todo!()
}

/// The charge of a loaded component, from its compiled image and its census.
pub(crate) fn component_charge(_component: &Component, _census: &Census) -> u64 {
    todo!()
}

/// True when the charge is above [`CEILING`]; such a compile is refused.
pub(crate) fn exceeds_ceiling(_image_len: u64, _census: &Census) -> bool {
    todo!()
}

/// The smallest accepted bound: the ceiling.
pub(crate) fn floor() -> u64 {
    todo!()
}

/// The bound when the variable is unset: four times [`floor`].
pub(crate) fn default_bound() -> u64 {
    todo!()
}

/// The bound from the environment; `Err` names [`VARIABLE`] and is a boot refusal.
pub(crate) fn resolve(_lookup: impl Fn(&str) -> Option<String>) -> Result<u64, String> {
    todo!()
}
