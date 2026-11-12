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

/// Bytes charged per counted item, in field order (see [`Census`]): twice the heap one item took, rounded up to 16 B.
pub(crate) const C_FUNCTION: u64 = 80;
pub(crate) const C_CORE_EXPORT: u64 = 320;
pub(crate) const C_CORE_IMPORT: u64 = 320;
pub(crate) const C_GLOBAL: u64 = 128;
pub(crate) const C_MEMORY_TABLE_TAG: u64 = 320;
pub(crate) const C_SEGMENT: u64 = 64;
pub(crate) const C_TABLE_SLOT: u64 = 8;
pub(crate) const C_TYPE_ENTRY: u64 = 16;
pub(crate) const C_MODULE: u64 = 16_384;
pub(crate) const C_TYPE: u64 = 1_120;
pub(crate) const C_VALTYPE: u64 = 96;
pub(crate) const C_TYPE_BYTE: u64 = 80;
pub(crate) const C_EXPORT_ITEM: u64 = 288;
pub(crate) const C_EXPORT_NAME: u64 = 512;
pub(crate) const C_INITIALIZER: u64 = 256;
pub(crate) const C_COMPONENT_IMPORT: u64 = 256;
pub(crate) const C_CANONICAL: u64 = 256;
pub(crate) const C_ARGUMENT: u64 = 160;

/// The counted items of a component, read from the compiled form Wasmtime decodes at every load, in field
/// order 1 to 18. The encoding is a version byte then each field as a little-endian `u64`: 145 bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Census {
    /// 1. Functions of every core module, defined and imported.
    pub functions: u64,
    /// 2. Core exports.
    pub core_exports: u64,
    /// 3. Core imports (module initializers).
    pub core_imports: u64,
    /// 4. Globals, defined and imported.
    pub globals: u64,
    /// 5. Memories, tables and tags.
    pub memories_tables_tags: u64,
    /// 6. Data segments and passive element segments.
    pub segments: u64,
    /// 7. Precomputed table slots, gaps included.
    pub table_slots: u64,
    /// 8. Module type entries (declared types, before interning).
    pub type_entries: u64,
    /// 9. Static modules, adapters included.
    pub modules: u64,
    /// 10. Interned core types.
    pub core_types: u64,
    /// 11. Valtypes of function types' parameters and results, struct fields, an array's element.
    pub core_valtypes: u64,
    /// 12. Component type bytes, less the core types' share.
    pub component_type_bytes: u64,
    /// 13. Component export items.
    pub export_items: u64,
    /// 14. Component export names, in every exported instance's map.
    pub export_names: u64,
    /// 15. Component initializers.
    pub initializers: u64,
    /// 16. Component imports, their runtime imports and path segments.
    pub component_imports: u64,
    /// 17. Canonical entries: trampolines, options, imported and defined resources.
    pub canonical_entries: u64,
    /// 18. Arguments of the module instantiations.
    pub instantiation_args: u64,
}

impl Census {
    /// The bytes sealed beside the artifact: a version byte first, then 18 little-endian `u64`s.
    pub(crate) fn encode(&self) -> Vec<u8> {
        todo!()
    }

    /// The inverse of [`encode`](Self::encode); an unknown version, a length other than 145, a trailing byte or a
    /// buffer over 1 KiB is an error.
    pub(crate) fn decode(_bytes: &[u8]) -> Result<Self, String> {
        todo!()
    }
}

/// The census of a serialized artifact: its `.wasmtime.info` section decoded as Wasmtime decodes it at load. A
/// non-ELF artifact, a missing section, a decode failure or a remainder after the decode is an error.
pub(crate) fn census_of(_artifact: &[u8]) -> Result<Census, String> {
    todo!()
}

/// The decode and count of the info section's own bytes, with `postcard::take_from_bytes` and an empty remainder.
pub(crate) fn census_of_info(_info: &[u8]) -> Result<Census, String> {
    todo!()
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
