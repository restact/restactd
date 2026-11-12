pub(crate) mod account;
pub mod schemes;
#[cfg(test)]
pub(crate) mod account_tests;
#[cfg(test)]
mod schemes_tests;

// Gated until keys.rs exists (ADR-0161 D17); the implementer adds `pub(crate) mod keys;` and removes this attribute.
#[cfg(any())]
mod keys_tests;
