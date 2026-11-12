pub(crate) mod account;
pub mod schemes;
#[cfg(test)]
pub(crate) mod account_tests;
#[cfg(test)]
mod schemes_tests;

pub(crate) mod keys;
#[cfg(test)]
mod keys_tests;

// Names the verifier module's API (`verify.rs`); remove the gate when that module lands.
#[cfg(test)]
#[cfg(any())]
mod verify_tests;
