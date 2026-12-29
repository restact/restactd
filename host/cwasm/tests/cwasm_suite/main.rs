#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly; the host's D1 pin is for production code
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod boot_key;
mod census_seal;
mod fingerprint_dense_image;
mod inherited_fds;
mod reseal;
mod seal_open;
mod zeroize_key;
