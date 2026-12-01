//! The bridge's gate on another principal's stateful actions (ADR-0190). Declarations only: the
//! names every caller and test shares, so a rename is one line each.

use serde_json::Value;

/// `RESTACT_MCP_FOREIGN_ACTIONS`: what the bridge does with a stateful action it cannot show is the
/// caller's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignActions {
    Refuse,
    ReadOnly,
    Allow,
}

/// The request header that bounds what an invocation may write (ADR-0187 D1), lowercase as the
/// mock host captures it.
pub const WRITE_SCOPE_HEADER: &str = "restact-write-scope";
/// The discovery feature token of ADR-0187.
pub const WRITE_SCOPE_FEATURE: &str = "invocation-write-scope";
/// The per-route boolean on a discovery verb entry: the entry is the caller's own verb.
/// Provisional until stackumi/restact#222 fixes the name.
pub const OWNED_MEMBER: &str = "owned";
/// The feature token that advertises [`OWNED_MEMBER`]. Provisional, like the member.
pub const OWNED_FEATURE: &str = "verb-owned";

/// Whether a verb descriptor's capabilities reach nothing stateful: its interfaces, version
/// stripped, are a subset of `rest-act:plugin/` host, identity, request and response.
#[allow(dead_code)]
pub fn is_inert(_verb: &Value) -> bool {
    false
}
