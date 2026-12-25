//! The file the integration tests use, included by path. This module sits at its normal place because the source
//! guards find a test module by its name, not by a `#[path]` attribute.

#[path = "../../tests/common/kill_on_drop.rs"]
mod shared;
pub(crate) use shared::*;
