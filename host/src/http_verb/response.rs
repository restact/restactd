//! The response rules of an HTTP verb, pure (ADR-0161 D11, D23).
//!
//! Signatures only: every function is unimplemented until the rules land. Every refusal is the host
//! code `invalid-verb-response`; its `detail` names the rule and the field, and never repeats a
//! value the verb supplied.

#![allow(unused_variables)]

use crate::wasm_exec::VerbKind;

/// The redirect grant a verb's record holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RedirectGrant {
    None,
    SameOrigin,
    ListedOrigins,
}

/// A refused response, answered `500 invalid-verb-response`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub detail: String,
}

/// The fixed origin a path-form `Location` is resolved against (D11).
pub(crate) const PLACEHOLDER_ORIGIN: &str = "https://origin.invalid";

/// The most bytes the header fields a verb sets may total, names and values.
pub(crate) const MAX_HEADER_BYTES: usize = 8192;

/// A verb's response as `invoke_http` assembles it.
pub(crate) struct AssembledResponse<'a> {
    pub status: u16,
    pub headers: &'a [(String, String)],
    pub content_type: Option<&'a str>,
    pub body_len: usize,
}

/// What the verb's record fixes: kind, accessor name, grant, operator-listed origins, content types.
pub(crate) struct ResponseRules<'a> {
    pub kind: VerbKind,
    pub accessor: Option<&'a str>,
    pub grant: RedirectGrant,
    pub listed_origins: &'a [&'a str],
    pub declared_types: &'a [&'a str],
}

/// Admit or refuse a status by kind, accessor name and grant.
pub(crate) fn check_status(
    kind: VerbKind,
    accessor: Option<&str>,
    grant: RedirectGrant,
    status: u16,
) -> Result<(), Refusal> {
    unimplemented!()
}

/// One field: the name allowlist (case-insensitive) and the value characters. No per-field meaning.
pub(crate) fn check_header_field(name: &str, value: &str) -> Result<(), Refusal> {
    unimplemented!()
}

/// The whole set: each name at most once, and at most [`MAX_HEADER_BYTES`] of names plus values.
pub(crate) fn check_header_set(fields: &[(String, String)]) -> Result<(), Refusal> {
    unimplemented!()
}

/// Parse a `Content-Disposition` and return the value the host builds from its parts.
pub(crate) fn rebuild_content_disposition(value: &str) -> Result<String, Refusal> {
    unimplemented!()
}

/// `Cache-Control` from a function: only `no-store` and `must-revalidate`.
pub(crate) fn check_cache_control(kind: VerbKind, value: &str) -> Result<(), Refusal> {
    unimplemented!()
}

/// `Content-Language`: a list of language tags.
pub(crate) fn check_content_language(value: &str) -> Result<(), Refusal> {
    unimplemented!()
}

/// The `Location` grammar, both forms. The grant decides whether form 2 is open; whether a status
/// needs a grant at all is `check_status`.
pub(crate) fn check_location(value: &str, grant: RedirectGrant, listed_origins: &[&str]) -> Result<(), Refusal> {
    unimplemented!()
}

/// A content type the verb sets: one of the declared types, exactly one media type.
pub(crate) fn check_content_type(value: &str, declared: &[&str]) -> Result<(), Refusal> {
    unimplemented!()
}

/// Every check on the assembled response, including the cross-field rules.
pub(crate) fn check_response(rules: &ResponseRules<'_>, resp: &AssembledResponse<'_>) -> Result<(), Refusal> {
    unimplemented!()
}
