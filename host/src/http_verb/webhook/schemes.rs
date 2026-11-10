//! Webhook schemes and the MAC, pure: header parse, timestamp window, key decode, HMAC-SHA256
//! compare. Knows no executor, store or secrets backend (ADR-0161 D17).

use axum::http::HeaderMap;

/// Seconds either side of the server's clock a timestamp may sit.
pub const TOLERANCE_SECS: i64 = 300;
/// A key shorter than this is refused, whatever the provider issues.
pub const MIN_KEY_BYTES: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    Github,
    Stripe,
    Slack,
    StandardWebhooks,
}

impl Scheme {
    /// The registry name; `None` for a name this host does not implement.
    pub fn from_name(_name: &str) -> Option<Scheme> {
        unimplemented!("T18")
    }
}

/// The closed set of reasons a scheme or key check can refuse (the draft's audit set).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    MissingHeader,
    MalformedHeader,
    StaleTimestamp,
    FutureTimestamp,
    Mismatch,
    KeyTooShort,
}

impl Reason {
    /// The audit token, e.g. `stale-timestamp`.
    pub fn as_str(self) -> &'static str {
        unimplemented!("T18")
    }
}

/// A delivery's header fields, parsed: the signed content is `prefix` followed by the request
/// content, and the delivery verifies when any candidate equals the computed MAC.
#[derive(Debug)]
pub struct Parsed {
    pub prefix: Vec<u8>,
    pub candidates: Vec<Vec<u8>>,
}

/// Draft step 4: presence, then form, then the +-300 s window against `now_secs`.
pub fn parse(_scheme: Scheme, _headers: &HeaderMap, _now_secs: i64) -> Result<Parsed, Reason> {
    unimplemented!("T18")
}

/// The key bytes from the reference's stored value; below the 16-byte floor (an undecodable
/// standard-webhooks value included) is `KeyTooShort`.
pub fn decode_key(_scheme: Scheme, _stored: &[u8]) -> Result<Vec<u8>, Reason> {
    unimplemented!("T18")
}

/// Draft step 6: one HMAC-SHA256 over `parts` concatenated, each candidate compared as decoded
/// bytes in constant time. `Mismatch` when none matches.
pub fn verify(_key: &[u8], _parts: &[&[u8]], _candidates: &[Vec<u8>]) -> Result<(), Reason> {
    unimplemented!("T18")
}
