//! What one loaded component is charged against `RESTACT_LOADED_COMPONENTS_MAX_BYTES`.
use wasmtime::component::Component;

/// The charge is a multiple of this.
pub(crate) const CHARGE_GRANULE: u64 = 64 * 1024;
/// The largest compiled artifact the host accepts.
pub(crate) const MAX_ARTIFACT_BYTES: u64 = 64 * 1024 * 1024;
/// The operator's variable.
pub(crate) const VARIABLE: &str = "RESTACT_LOADED_COMPONENTS_MAX_BYTES";

/// Twice `image_len`, rounded up to [`CHARGE_GRANULE`]; a zero-length image is one granule.
pub(crate) fn charge(_image_len: u64) -> u64 {
    todo!()
}

/// The charge of a loaded component, from its compiled image.
pub(crate) fn component_charge(_component: &Component) -> u64 {
    todo!()
}

/// The smallest accepted bound: the charge of [`MAX_ARTIFACT_BYTES`].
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
