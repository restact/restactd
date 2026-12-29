//! ADR-0094 — the mediated outbound call (feature `mediated-egress`).
//!
//! The host performs ONE bounded outbound HTTP request on behalf of the
//! **request's own authenticated principal**, through a governed **connector
//! object** the caller names by path, splicing the connector owner's declared
//! secrets host-side so no value ever crosses back to the caller (D7). The
//! surface is embedder-facing — [`crate::RouteContext::mediated_call`], reachable
//! only from a custom route registered through the ADR-0052 embedding API — and
//! there is deliberately **no HTTP route, no WIT method, and no `NativeCtx`
//! access** (D2).
//!
//! ## What this module implements today (part 1 of four)
//!
//! - The surface + its types, the D9 `restact_code` taxonomy, and the D8 boot
//!   interlock/config ([`decide_egress_boot`]).
//! - D2 (label A1): the call runs as the principal the host's
//!   identity chain resolved for the inbound request, resolved in
//!   `custom_route_handler` BEFORE the handler ran and carried on the context in
//!   a `pub(crate)` field. There is no `Principal` parameter, no way to supply
//!   one — and, equally load-bearing, no re-derivation from
//!   [`crate::RouteContext::headers`], which is `pub` on a context the handler
//!   owns: an earlier draft resolved from that field and an anonymous request
//!   reached the send seam as the connector's owner by appending one header.
//! - D1 connector-record validation, A3's literal owner-only governance check,
//!   D3's use-grant (the connector's own `read`, evaluated by the host's one
//!   policy engine through its ordinary object read path), and A2's `${secret:`
//!   scan of caller data.
//! - D1 rule 1 (label OQ5): the declared connector prefix is a rule about where
//!   connectors are BORN ([`connector_birth_refusal`], enforced on the
//!   data-plane creating write), never a call-time allowlist — connectors
//!   outside it stay callable under D1 rules 1 and 3.
//!
//! ## What is deliberately NOT here yet — every seam is a REFUSAL
//!
//! [`send`] is the single outbound seam and it refuses unconditionally
//! (`egress-not-implemented`). Nothing in this module opens a socket.
//!
//! - Part 2 — D4 secret affinity: two-sided binding, mount residency, the
//!   `read` gate on each reference, `SecretsBackend::resolve()` (its first
//!   caller), whole-value substitution into the connector's `splice` slots, and
//!   the `splice-slot-conflict`/`splice-body-not-json` caller-shape refusals.
//! - Part 3 — D5 SSRF (the `RESTACT_EGRESS_ALLOW` destination match, resolve
//!   once/verify every address/pin one, TLS + hostname verification, redirect
//!   refusal, the loopback transport downgrade) and D6 bounds + the three quota
//!   dimensions.
//! - Part 4 — D7's adversarial fixture, D9's audit record, the black-box
//!   suite, and the ADR's move to `accepted`.

use std::sync::Arc;

use base64::Engine as _;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::secret_lookup::{NotBound, Refused, SecretRequest, SecretSource, SecretUse};
use crate::secrets::SecretValue;
use crate::store::ObjectPolicyRecord;

// ---------------------------------------------------------------------------
// D9 — the stable `restact_code` taxonomy.
//
// Every code below is mapped to its HTTP status in `http_util::restact_status`
// (the ONE code→status table), so an embedder that renders an `EgressError`
// through the host's problem builder gets the ADR's status class for free.
//
// Codes marked (+) are additions this implementation owns beyond D9's table:
// D9 has no row for a method outside the six D2 admits, for a typed connector
// reaching this untyped surface (ADR-0095 typed connectors use their own interface), for the unimplemented
// send seam, for the worker-role refusal D2.2 requires, or for a resolved
// value too short for D7.1's scrub to ever protect.
// ---------------------------------------------------------------------------

/// D4.1: the placeholder names a reference the connector does not declare in
/// `secretRefs` (D9, 403).
pub(crate) const SECRET_NOT_DECLARED: &str = "secret-not-declared";
/// D4.1's other half: the secret reference's own `connectors` member does not
/// list this connector, so the secret's owner never bound it here (D9, 403).
pub(crate) const SECRET_NOT_BOUND: &str = "secret-not-bound";
/// D4.2: the placeholder names an object outside the configured secrets mount —
/// the splice path must never become a second way to read an ordinary object
/// (D9, 403).
pub(crate) const SECRET_NOT_MOUNT: &str = "secret-not-mount";
/// D4.3: the calling principal cannot read the secret reference — the
/// use-grant's second half (D9, 403).
pub(crate) const SECRET_DENIED: &str = "secret-denied";
/// (+) D4.6/D7.1 (fix round 2, C1): a resolved value shorter than
/// [`MIN_SECRET_LEN`] cannot be scrubbed from a response without also
/// redacting ordinary text of the same length — the whole call is refused
/// before it is spliced or sent, exactly like every other D4.6 resolve
/// refusal (403, alongside the other D4-gate codes above: the call never
/// leaves this host). Beyond D9's table, whose `secret-*` rows assume a
/// value that can be both spelled AND scrubbed.
pub(crate) const SECRET_TOO_SHORT: &str = "secret-too-short";
/// (+) D4.5: a resolved value is not valid UTF-8, so it cannot be spliced into
/// a header value or a JSON string verbatim — and "whole-value substitution,
/// never interpretation" forbids mangling it into one. Refused by name rather
/// than sent as a lossy copy (422: the value stays unusable until its owner
/// rewrites it, so a retry cannot help). Beyond D9's table, whose six
/// `secret-*` rows assume a value that can be spelled; the detail names the
/// reference PATH only.
pub(crate) const SECRET_NOT_UTF8: &str = "secret-not-utf8";
/// D4.6: a declared reference did not resolve (backend unreachable, key absent).
/// The WHOLE call refuses; there is never a partial send with an empty
/// credential (D9, 503).
pub(crate) const SECRET_UNRESOLVABLE: &str = "secret-unresolvable";
/// D4.4: the caller chose a header name, or occupied a body slot, the connector
/// owner reserved for a splice (D9, 422).
pub(crate) const SPLICE_SLOT_CONFLICT: &str = "splice-slot-conflict";
/// D4.4: the caller's body is not JSON while the connector declares body slots
/// (D9, 422).
pub(crate) const SPLICE_BODY_NOT_JSON: &str = "splice-body-not-json";

/// The principal lacks `read` in the connector's own policy, or is anonymous /
/// a path-scoped sub-token (D9, 403). The detail always names the rule.
pub(crate) const EGRESS_DENIED: &str = "egress-denied";
/// Required connector members absent/malformed, `tls` not `"required"`, an
/// IP-literal host, or `secretRefs` without `splice` (or `splice` without
/// `secretRefs`) (D9, 422).
pub(crate) const EGRESS_CONNECTOR_INVALID: &str = "egress-connector-invalid";
/// The connector carries no `$policy` of its own, or its policy admits any
/// other writer/deleter than `owner` (D1 rules 1 and 3 / A3; D9, 403).
pub(crate) const EGRESS_CONNECTOR_UNGOVERNED: &str = "egress-connector-ungoverned";
/// The destination is not in `RESTACT_EGRESS_ALLOW`, or the request path is not
/// under the connector's `pathPrefixes` (D9, 403).
pub(crate) const EGRESS_NOT_ALLOWED: &str = "egress-not-allowed";
/// D5.2: a resolved address falls in a blocked range — loopback, link-local,
/// private, unique-local, multicast, unspecified, or a cloud-metadata address.
/// ANY bad address refuses, never "pick a good one" (D9, 403).
pub(crate) const EGRESS_BLOCKED_ADDRESS: &str = "egress-blocked-address";
/// D5.4: the upstream answered `3xx`. A redirect is a destination the owner
/// never declared, so it is returned as a refusal, never followed (D9, 502).
pub(crate) const EGRESS_REDIRECT_REFUSED: &str = "egress-redirect-refused";
/// The caller is over one of D6's three per-principal egress caps. The frozen
/// draft's own reserved code (429), reused rather than minted: a quota refusal
/// is a quota refusal wherever it happens.
pub(crate) const QUOTA: &str = "quota";
/// D6: the request exceeds `maxRequestBytes` or a header cap (D9, 413).
pub(crate) const EGRESS_BOUNDS_EXCEEDED: &str = "egress-bounds-exceeded";
/// D5/D6: DNS, connect, TLS, or timeout failure. An upstream `4xx`/`5xx` is a
/// RESPONSE, not this (D9, 502).
pub(crate) const EGRESS_UPSTREAM_ERROR: &str = "egress-upstream-error";
/// The literal `${secret:` appeared in caller-supplied headers or body — A2's
/// scan-only examination, which can refuse but can never splice (D9, 403).
pub(crate) const PLACEHOLDER_IN_CALLER_DATA: &str = "placeholder-in-caller-data";
/// OQ5's creating-write refusal (D1 rule 1): a write
/// that CREATES an object under `RESTACT_EGRESS_CONNECTOR_PREFIX` carrying no
/// `$policy` of its own, or one whose `write`/`delete` is not D1 rule 3's, is
/// refused at that write (422).
///
/// A SEPARATE code from `egress-connector-ungoverned`, deliberately: that one is
/// a 403 on a CALL through an already-stored connector, this one is a 422 on the
/// SHAPE of a write, and D9's discipline is one code per distinct caller
/// fallback. Reusing the name would also have forced one code to carry two
/// statuses, which `http_util`'s single code→status table cannot express.
pub(crate) const CONNECTOR_BIRTH_UNGOVERNED: &str = "connector-birth-ungoverned";
/// The six methods D2 admits. A mediated call is one request and one response:
/// no streaming, no upgrade, no pipelining.
pub(crate) const ALLOWED_METHODS: [&str; 6] = ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD"];

/// A2: the only byte sequence caller data is examined for. The examination can
/// produce exactly one outcome — [`PLACEHOLDER_IN_CALLER_DATA`] — so it is a
/// refusal site, never a substitution site.
const PLACEHOLDER_MARKER: &[u8] = b"${secret:";

// ---------------------------------------------------------------------------
// D2 — the surface's types.
// ---------------------------------------------------------------------------

/// One mediated outbound request (D2). Build it with
/// [`MediatedRequest::new`] + the `with_*` builders — `#[non_exhaustive]`, like
/// every other 0.x embedding type, so the surface can grow additively.
///
/// `headers` and `body` are **caller data**: no placeholder appearing in them is
/// ever honored, expanded, or resolved. They are examined exactly once for the
/// literal `${secret:` and that examination can only refuse (A2).
#[non_exhaustive]
pub struct MediatedRequest {
    /// Object path of the connector to call through (D1), e.g.
    /// `ws/1/connectors/stripe`.
    pub connector: String,
    /// One of `GET`/`POST`/`PUT`/`PATCH`/`DELETE`/`HEAD`; anything else is
    /// refused (`invalid-input`).
    pub method: String,
    /// The request target on the destination: a path beginning with `/`,
    /// optionally followed by `?<query>`. Carries no splice slots at all — it is
    /// audited verbatim (D4.4).
    pub path_and_query: String,
    /// Caller-supplied request headers (names lowercased by the host).
    pub headers: Vec<(String, String)>,
    /// Caller-supplied request body.
    pub body: Vec<u8>,
}

impl MediatedRequest {
    /// A request to `connector` with no headers and an empty body; add them with
    /// [`with_header`](Self::with_header) and [`with_body`](Self::with_body). The connector's
    /// configured destination is the origin; the caller supplies only the path.
    pub fn new(connector: impl Into<String>, method: impl Into<String>, path_and_query: impl Into<String>) -> Self {
        Self {
            connector: connector.into(),
            method: method.into(),
            path_and_query: path_and_query.into(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }
    /// Add a caller-supplied request header (builder style). A call that carries a header this server
    /// reads the caller's identity from (`RESTACT_TRUSTED_IDENTITY_HEADER` and its roles, scopes and
    /// groups forms) is refused, so a route that passes its caller's headers on leaves those out.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into().to_ascii_lowercase(), value.into()));
        self
    }
    /// Set the caller-supplied request body (builder style).
    pub fn with_body(mut self, body: Vec<u8>) -> Self {
        self.body = body;
        self
    }
}

/// Tier-0 metering facts for one mediated call (D6). Bytes and calls, never
/// money — cost accounting is ADR-0095's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct EgressMetering {
    /// Bytes written to the upstream (request line + headers + body).
    pub bytes_out: u64,
    /// Bytes read from the upstream, after truncation.
    pub bytes_in: u64,
    /// Wall time of connect + TLS + full body, in milliseconds.
    pub wall_ms: u64,
}

/// One mediated outbound response (D2). Host-constructed only.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct MediatedResponse {
    /// The origin's HTTP status code.
    pub status: u16,
    /// The D6 allowlisted subset, never `set-cookie` and never auth echoes.
    pub headers: Vec<(String, String)>,
    /// The response body, bounded (D6) and scrubbed (D7).
    pub body: Vec<u8>,
    /// True when the body was cut at the response ceiling — never silently
    /// complete.
    pub truncated: bool,
    /// What the call cost in time and bytes.
    pub metering: EgressMetering,
}

/// A mediated call's refusal (D9). `code` is a stable `restact_code`; `detail`
/// names the rule that refused, the connector path, and — never a resolved value
/// and never its length — the secret reference path when one is implicated.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct EgressError {
    /// A stable `restact_code` naming the rule that refused.
    pub code: &'static str,
    /// Which rule refused and the connector path; never a resolved secret value.
    pub detail: String,
    /// What the refused call actually COST (D6). A refusal that reached the
    /// network spent time and bytes, and reporting zeros for it made the two
    /// facts metering exists to expose — a slow origin, a big request — the two
    /// facts the audit could not see. Zero for a refusal decided before the
    /// network (nothing was spent).
    pub metering: EgressMetering,
}

impl EgressError {
    pub(crate) fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self { code, detail: detail.into(), metering: EgressMetering::default() }
    }

    /// Attach what this refusal cost. Used by every return past the point where
    /// the call has spent anything.
    pub(crate) fn with_metering(mut self, metering: EgressMetering) -> Self {
        self.metering = metering;
        self
    }
    /// The HTTP status this refusal maps to, from the host's ONE code→status
    /// table (`http_util`) — so an embedder's route answers with the ADR's
    /// status class without re-deriving it.
    pub fn status(&self) -> u16 {
        crate::http_util::restact_status_for(self.code).as_u16()
    }
}

impl std::fmt::Display for EgressError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

// ---------------------------------------------------------------------------
// D4/D7 — the value types. Nothing here has a `Display`, a `Serialize`, or a
// `Debug` that can print material: D7's invariant is that a resolved value never
// enters a caller-visible or persisted string, and the primary guarantee is
// structural — the host never formats the bytes at all — not the part-4 scrub.
// ---------------------------------------------------------------------------

/// The request as it will go on the wire: the caller's data with the
/// connector's `splice` templates substituted (D4.4/D4.5). Header values and the
/// body zeroize on drop, and its `Debug` prints no content — a spliced request
/// carries credentials by construction.
#[derive(Default)]
pub(crate) struct SplicedRequest {
    pub(crate) method: String,
    pub(crate) path_and_query: String,
    pub(crate) headers: Vec<(String, zeroize::Zeroizing<String>)>,
    pub(crate) body: zeroize::Zeroizing<Vec<u8>>,
}

impl std::fmt::Debug for SplicedRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "SplicedRequest {{ method: {:?}, path_and_query: {:?}, headers: {} \
             [redacted], body: [redacted] }}",
            self.method,
            self.path_and_query,
            self.headers.len()
        )
    }
}

/// D7.1's response scrub: the backstop against an upstream that ECHOES a
/// spliced credential back (an error page quoting the header it received, a
/// debug endpoint, a `Location` built from the request).
///
/// Stated as a backstop and nothing more: the primary guarantee is structural —
/// this host never formats a resolved value into a string at all — and the
/// scrub exists for the echo case, which is the one case the structural
/// guarantee cannot reach because the bytes come back from someone else.
///
/// Two mechanisms, fix round 2 (C1 — the round-1 scrub caught only a literal,
/// unmodified, contiguous run of >= 16 raw bytes of a resolved value; a
/// 12-byte value, or ANY value re-encoded before being echoed back, survived
/// it whole):
///
/// - **Exact needles** ([`Self::wide_needles`]), one per resolved value AND
///   per re-encoding a caller-facing plane is plausible to carry it in: the
///   raw bytes, its JSON-string-escaped form (what an echoed JSON body
///   carries), its percent-encoded form (upper and lower hex), and its
///   base64 (standard + URL-safe, padded + unpadded). Matched by exact
///   substring, so it catches a value of ANY admitted length
///   (>= [`MIN_SECRET_LEN`]) in ANY of those forms — the window mechanism
///   below cannot, because a value under 16 bytes has no window at all, and
///   a re-encoded value is a different byte sequence than the one learned.
/// - **16-byte windows** ([`Self::needles`]), unchanged from round 1: every
///   16-byte window of the RAW value, for values >= 16 bytes. This is what
///   catches a value concatenated with unrelated bytes on either side (a
///   chunk boundary, a larger echoed structure) where the exact-needle match
///   would need the value to stand alone as a byte-for-byte substring.
///
/// What this does NOT catch, and cannot: a value under [`MIN_SECRET_LEN`]
/// bytes is refused before resolution completes (`secret-too-short`) — it
/// cannot be scrubbed without also redacting ordinary text of the same
/// length, so the host never sends it at all. A re-encoding this list does
/// not enumerate (a cipher, a hash, a THIRD-PARTY transform the upstream
/// applies) is not caught by the scrub; the structural guarantee — this host
/// never formats the value itself — is what covers those, not this backstop.
#[derive(Default)]
pub(crate) struct Scrubber {
    needles: std::collections::HashSet<[u8; 16]>,
    /// Exact-match needles, arbitrary length (each >= [`MIN_SECRET_LEN`]):
    /// the raw value plus every re-encoding [`Scrubber::learn`] derives from
    /// it. Checked longest-first at scrub time, so a longer form (e.g. the
    /// raw value) wins over a shorter one that happens to be its prefix.
    wide_needles: Vec<Vec<u8>>,
}

/// D7.1/C1: the floor below which a resolved value cannot be scrubbed
/// without also redacting ordinary text of the same length. Below it,
/// `splice_request`'s D4.6 resolve step refuses the whole call
/// (`secret-too-short`, [`SECRET_TOO_SHORT`]) rather than splice a value
/// this scrub can never protect.
pub(crate) const MIN_SECRET_LEN: usize = 8;

/// What a redacted run is replaced with. Fixed, so an operator reading a
/// response knows a redaction happened rather than seeing plausible garbage.
const REDACTED: &[u8] = b"[redacted:secret]";

impl std::fmt::Debug for Scrubber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The needles ARE the material. Never printable.
        write!(f, "Scrubber {{ needles: {} + {} [redacted] }}", self.needles.len(), self.wide_needles.len())
    }
}

/// RFC 3986 `unreserved` set left alone; everything else `%XX` (uppercase hex
/// when `upper`, lowercase otherwise). One of the re-encodings D7.1's scrub
/// learns per resolved value (C1, fix round 2): an echoing upstream that
/// percent-encodes a header or query value before quoting it back must not be
/// able to launder the value through the encoding.
fn percent_encode(bytes: &[u8], upper: bool) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if upper {
            out.push_str(&format!("%{b:02X}"));
        } else {
            out.push_str(&format!("%{b:02x}"));
        }
    }
    out
}

impl Scrubber {
    /// Learn every form of `value` this scrub can catch: the exact bytes,
    /// every re-encoding [`Scrubber`]'s own doc comment lists (as an exact
    /// needle), and — for a value >= 16 bytes — every 16-byte window of the
    /// raw bytes too. `value` is always >= [`MIN_SECRET_LEN`] bytes by the
    /// time this runs: the resolve loop refuses anything shorter
    /// (`secret-too-short`) before it is ever learned.
    pub(crate) fn learn(&mut self, value: &[u8]) {
        self.learn_exact(value);
        if let Ok(s) = std::str::from_utf8(value) {
            // JSON-string-escaped: what `serde_json` produces serializing the
            // value into a body slot (D4.5) — an upstream echoing that slot
            // back hands us the ESCAPED bytes, not the raw ones.
            if let Ok(escaped) = serde_json::to_string(s) {
                let inner = escaped.get(1..escaped.len().saturating_sub(1)).unwrap_or("");
                self.learn_exact(inner.as_bytes());
            }
            self.learn_exact(percent_encode(s.as_bytes(), true).as_bytes());
            self.learn_exact(percent_encode(s.as_bytes(), false).as_bytes());
        }
        // base64 does not require UTF-8 input, so these run over the RAW
        // bytes regardless of whether `value` is valid UTF-8.
        self.learn_exact(base64::engine::general_purpose::STANDARD.encode(value).as_bytes());
        self.learn_exact(base64::engine::general_purpose::STANDARD_NO_PAD.encode(value).as_bytes());
        self.learn_exact(base64::engine::general_purpose::URL_SAFE.encode(value).as_bytes());
        self.learn_exact(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value).as_bytes());
        // The 16-byte WINDOW mechanism, unchanged from round 1: catches a
        // value >= 16 bytes concatenated with unrelated bytes on either side.
        for w in value.windows(16) {
            let mut k = [0u8; 16];
            k.copy_from_slice(w);
            self.needles.insert(k);
        }
    }

    /// Add one exact-match needle, skipping anything under the floor (a short
    /// re-encoding — e.g. percent-encoding an all-alphanumeric value equals
    /// the raw bytes and is already a needle) or already present.
    fn learn_exact(&mut self, bytes: &[u8]) {
        if bytes.len() >= MIN_SECRET_LEN && !self.wide_needles.iter().any(|n| n == bytes) {
            self.wide_needles.push(bytes.to_vec());
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.needles.is_empty() && self.wide_needles.is_empty()
    }

    /// Replace every occurrence of a learned form with [`REDACTED`]: the
    /// exact-needle pass first (catches a value of any admitted length, in
    /// any learned encoding), then the 16-byte-window pass over what remains
    /// (catches a raw fragment >= 16 bytes concatenated with unrelated
    /// bytes, which the exact pass — a standalone-substring match — cannot),
    /// then the truncation-tail trim (R3, fix round 3 — catches a fragment
    /// of 1-15 bytes that neither pass can, because it is shorter than a
    /// window AND shorter than the whole needle).
    ///
    /// Trims unconditionally — kept for the direct, haystack-level callers
    /// (this crate's own low-level scrub tests) that exercise the trim
    /// mechanism in isolation. A caller scrubbing a plane this host can
    /// actually TRUNCATE (the response body) MUST go through
    /// [`Self::scrub_body`] instead, which trims only when the read really
    /// was cut; a caller scrubbing a plane this host never truncates (every
    /// response header value, `EgressError::detail`) MUST go through
    /// [`Self::scrub_no_trim`]/[`Self::scrub_str`] — see ADR-0094 D7,
    /// "Truncation-tail trim".
    ///
    /// `cfg(test)`-only: no production call site remains after that fix (both
    /// real planes now go through [`Self::scrub_body`] or
    /// [`Self::scrub_no_trim`]/[`Self::scrub_str`]), so this stays exactly for
    /// the low-level tests that exercise the trim directly.
    #[cfg(test)]
    pub(crate) fn scrub(&self, haystack: &[u8]) -> Vec<u8> {
        self.scrub_inner(haystack, true)
    }

    /// Same exact-needle and window passes as [`Self::scrub`], WITHOUT the
    /// truncation-tail trim. The trim exists only to catch a fragment a body
    /// cut at the response cap leaves dangling at its very end (R3); a plane
    /// this host never truncates cannot legitimately end in such a
    /// fragment, so trimming it can only ever be a false positive — see
    /// ADR-0094 D7, "Truncation-tail trim".
    pub(crate) fn scrub_no_trim(&self, haystack: &[u8]) -> Vec<u8> {
        self.scrub_inner(haystack, false)
    }

    /// The response BODY plane, and ONLY the body plane: trims iff
    /// `truncated` — the read's own flag, never inferred from the bytes
    /// themselves — because only a body the read actually cut at the cap
    /// can legitimately end in a dangling secret fragment. `dispatch` is the
    /// only caller, passing `MediatedResponse::truncated` straight through.
    pub(crate) fn scrub_body(&self, haystack: &[u8], truncated: bool) -> Vec<u8> {
        self.scrub_inner(haystack, truncated)
    }

    fn scrub_inner(&self, haystack: &[u8], trim: bool) -> Vec<u8> {
        let after_wide = self.scrub_wide(haystack);
        let mut result =
            if self.needles.is_empty() || after_wide.len() < 16 { after_wide } else { self.scrub_windows(&after_wide) };
        if trim {
            self.trim_leaking_tail(&mut result);
        }
        result
    }

    /// R3 (fix round 3, C1's residual): a response cut at `maxResponseBytes`
    /// (or ANY other bounded/cut plane a scrub runs over) can leave a
    /// TRAILING fragment of a resolved value that is neither the whole
    /// value (the exact-needle pass needs that) nor 16 contiguous raw bytes
    /// (the window pass needs that) — a 1-15 byte proper prefix, sitting
    /// right at the cut, survives both. EXECUTED: a 32-byte value cut so 10
    /// bytes of it survived the cap came back UNREDACTED before this fix.
    ///
    /// Checked against every learned form (the raw value AND its encodings —
    /// [`Scrubber::wide_needles`]), longest match wins across all of them,
    /// checked only up to 15 bytes (16+ is already the window pass's job).
    /// A tail that is not a prefix of anything learned is left untouched —
    /// the negative control this exists to keep honest.
    fn trim_leaking_tail(&self, haystack: &mut Vec<u8>) {
        if self.wide_needles.is_empty() || haystack.is_empty() {
            return;
        }
        let mut best = 0usize;
        for needle in &self.wide_needles {
            let cap = haystack.len().min(needle.len().saturating_sub(1)).min(15);
            for len in (1..=cap).rev() {
                if haystack[haystack.len() - len..] == needle[..len] {
                    best = best.max(len);
                    break;
                }
            }
        }
        if best > 0 {
            haystack.truncate(haystack.len() - best);
        }
    }

    /// The exact-needle pass. Needles are checked longest-first at each
    /// position so a longer form (e.g. the raw value) is preferred over a
    /// shorter one that happens to be its prefix.
    fn scrub_wide(&self, haystack: &[u8]) -> Vec<u8> {
        if self.wide_needles.is_empty() {
            return haystack.to_vec();
        }
        let mut order: Vec<&Vec<u8>> = self.wide_needles.iter().collect();
        order.sort_by_key(|n| std::cmp::Reverse(n.len()));
        let mut out = Vec::with_capacity(haystack.len());
        let mut i = 0usize;
        'outer: while i < haystack.len() {
            for needle in &order {
                if !needle.is_empty() && haystack[i..].starts_with(needle.as_slice()) {
                    out.extend_from_slice(REDACTED);
                    i += needle.len();
                    continue 'outer;
                }
            }
            out.push(haystack[i]);
            i += 1;
        }
        out
    }

    /// The 16-byte-window pass (round 1's original mechanism, unchanged): one
    /// pass over the haystack with a set lookup per position, so a large
    /// response costs O(n) regardless of how long the value is. Replaces
    /// every maximal run of matched windows with one [`REDACTED`] marker.
    fn scrub_windows(&self, haystack: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(haystack.len());
        let mut i = 0usize;
        let matches_at = |i: usize| -> bool {
            haystack
                .get(i..i + 16)
                .and_then(|w| <[u8; 16]>::try_from(w).ok())
                .map(|k| self.needles.contains(&k))
                .unwrap_or(false)
        };
        while i + 16 <= haystack.len() {
            if matches_at(i) {
                // Grow the run while the next window still matches, so a whole
                // value (or a long fragment) becomes ONE marker rather than a
                // string of overlapping ones.
                let mut j = i;
                while j + 1 + 16 <= haystack.len() && matches_at(j + 1) {
                    j += 1;
                }
                out.extend_from_slice(REDACTED);
                i = j + 16;
            } else {
                out.push(haystack[i]);
                i += 1;
            }
        }
        out.extend_from_slice(&haystack[i..]);
        out
    }

    /// The same exact-needle and window passes, for a string plane (a
    /// response header value, `EgressError::detail`) — NEVER trimmed
    /// ([`Self::scrub_no_trim`]): neither plane is ever truncated by this
    /// host's own bounded read, so a truncation-tail trim over either one
    /// could only ever be a false positive.
    pub(crate) fn scrub_str(&self, s: &str) -> String {
        String::from_utf8_lossy(&self.scrub_no_trim(s.as_bytes())).to_string()
    }
}

/// A connector's declared destination (D1): a DNS name, a port, TLS required.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Destination {
    /// The DNS name, lowercased. Never an address literal (D1) — it is what SNI,
    /// the `Host` header, and the certificate are all verified against (D5.3).
    pub(crate) host: String,
    pub(crate) port: u16,
}

impl Destination {
    /// `host:port`, the audit + allowlist spelling.
    fn authority(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// The bounds one call runs under (D6): the connector's own `limits`, each
/// CLAMPED to the host ceiling, never raised past one (the ADR-0071 posture).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EffectiveLimits {
    pub(crate) max_request_bytes: u64,
    pub(crate) max_response_bytes: u64,
    pub(crate) timeout_ms: u64,
}

/// A connector's `splice` templates (D1): the ONLY two places a `${secret:…}`
/// placeholder is honored. Owner-written, so a template is safe to print — it
/// names references, never values.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Splice {
    /// `header-name` → template.
    pub(crate) headers: Vec<(String, String)>,
    /// RFC 6901 JSON pointer → template.
    pub(crate) body: Vec<(String, String)>,
}

impl Splice {
    fn is_empty(&self) -> bool {
        self.headers.is_empty() && self.body.is_empty()
    }
    fn templates(&self) -> impl Iterator<Item = &String> {
        self.headers.iter().chain(self.body.iter()).map(|(_, t)| t)
    }
}

// ---------------------------------------------------------------------------
// D8 — configuration and the asymmetric boot interlock.
// ---------------------------------------------------------------------------

/// One `RESTACT_EGRESS_ALLOW` entry: `host[:port]`, where `host` is a DNS name
/// or a `*.`-prefixed suffix (D5.1). The operator's reach ceiling — parsed and
/// validated at boot here; **matched** against a connector's destination in
/// part 3, which owns D5.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AllowEntry {
    /// Lowercased host, without any `*.` prefix.
    pub(crate) host: String,
    /// True when the entry was written `*.suffix` (matches subdomains only).
    pub(crate) wildcard: bool,
    /// `None` when the entry named no port (any port on that host).
    pub(crate) port: Option<u16>,
    /// True for the three literal loopback spellings (D5.5), which are honored
    /// only under `RESTACT_EGRESS_ALLOW_LOOPBACK`.
    pub(crate) loopback: bool,
}

/// Host ceilings (D6). Each connector's own `limits` is CLAMPED to these, never
/// raised past one (the ADR-0071 clamp posture). Parsed at boot so the
/// configuration table is complete; ENFORCED in part 3.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EgressCeilings {
    pub(crate) max_request_bytes: u64,
    pub(crate) max_response_bytes: u64,
    pub(crate) max_wall_ms: u64,
    pub(crate) max_inflight: usize,
    /// D6: "header count and total header bytes capped by host constants".
    /// Host-only — a connector's `limits` cannot raise or lower them, because
    /// they bound what this host will FRAME, not what the owner may ask for.
    pub(crate) max_request_headers: usize,
    pub(crate) max_request_header_bytes: u64,
}

impl Default for EgressCeilings {
    fn default() -> Self {
        Self {
            max_request_bytes: 1024 * 1024,
            max_response_bytes: 2 * 1024 * 1024,
            max_wall_ms: 30_000,
            max_inflight: 8,
            max_request_headers: 64,
            max_request_header_bytes: 16 * 1024,
        }
    }
}

/// The live egress configuration, captured ONCE at boot on [`AppState`]. Its
/// presence IS the feature (D8): `AppState::egress == None` means
/// `mediated_call` returns `None`, discovery omits the token, and the host is
/// byte-identical to one built before this ADR.
#[derive(Debug)]
pub(crate) struct EgressConfig {
    pub(crate) allow: Vec<AllowEntry>,
    pub(crate) allow_loopback: bool,
    /// OQ5 (D1 rule 1): the operator-declared prefix under
    /// which connectors are **born governed** — a creating write here must carry
    /// its own owner-only `$policy` ([`connector_birth_refusal`]). It is NOT a
    /// call-time allowlist: connectors outside it remain admissible and are
    /// governed by D1 rules 1 and 3 at call time only. The declaration is
    /// POSITIONAL, never structural — the host learns one PLACE and nothing
    /// about any individual connector, so there is no "connector-shaped object"
    /// predicate anywhere.
    pub(crate) connector_prefix: String,
    pub(crate) ceilings: EgressCeilings,
    /// D6's process-wide in-flight bound. Acquired before the send seam;
    /// exhaustion refuses (`unavailable`) rather than queueing.
    pub(crate) inflight: tokio::sync::Semaphore,
    /// TEST-ONLY seam. D5.5 binds two things together — an acknowledged
    /// loopback entry is both exempted from the blocked ranges AND served over
    /// plain `http` — which is right in production (the only reason to reach
    /// loopback is a harness) but leaves D5.3's certificate verification
    /// unobservable, because no test could get `https` to an origin it controls.
    /// This splits the two for tests ONLY: the address stays exempt, the
    /// transport stays TLS. It does not exist in a release build, so no
    /// operator configuration can reach it.
    #[cfg(test)]
    pub(crate) force_tls_for_test: bool,
}

impl AllowEntry {
    /// D5.1: does this entry admit `dest`? Matched on the DECLARED name, case-
    /// insensitively, with two spellings and no regex anywhere:
    ///
    /// - an exact host (`api.example.com`) matches only that name;
    /// - a `*.`-prefixed suffix (`*.openai.com`) matches any name that ENDS with
    ///   `.openai.com` — strict subdomains only, never the bare suffix itself,
    ///   so `*.example.com` cannot be used to reach `example.com`, and never a
    ///   partial label, so it cannot reach `evil-openai.com`.
    ///
    /// An entry with no port admits any port on that host; an entry with a port
    /// admits only that port.
    pub(crate) fn matches(&self, dest: &Destination) -> bool {
        if let Some(p) = self.port {
            if p != dest.port {
                return false;
            }
        }
        let host = dest.host.to_ascii_lowercase();
        if self.wildcard {
            host.len() > self.host.len() + 1 && host.ends_with(&format!(".{}", self.host))
        } else {
            host == self.host
        }
    }
}

impl EgressConfig {
    /// Test seam: resize the in-flight bound after construction, so a
    /// contention test can run two real calls against one slot.
    #[cfg(test)]
    pub(crate) fn set_inflight_for_test(&mut self, permits: usize) {
        self.inflight = tokio::sync::Semaphore::new(permits);
    }

    /// Take one of the `max_inflight` slots, or `None` when all are held.
    pub(crate) fn try_acquire_slot(&self) -> Option<tokio::sync::SemaphorePermit<'_>> {
        self.inflight.try_acquire().ok()
    }
}

/// The boot decision for the egress feature (D8), deliberately **asymmetric**.
#[derive(Debug)]
pub(crate) enum EgressBoot {
    /// `RESTACT_EGRESS_ALLOW` unset → the feature does not exist, whatever else
    /// is configured. No token, no warning, `mediated_call` → `None`.
    Absent,
    /// A misconfiguration that must not boot: the message is printed to
    /// stderr as one `error:` line and the host refuses to start — **at the default
    /// `RESTACT_LOG`.** Since ADR-0100 B.6 cluster 4's conversion to a
    /// `tracing::error!(target: TARGET_EGRESS, …)` event (m-1, review
    /// B6-c34.md — this doc previously stated the line unconditionally), an
    /// explicit `RESTACT_LOG` that disables `restact.egress` (e.g. `off`, or
    /// `info,restact.egress=off`) silences this line too, so the process
    /// still refuses to start (exit 1) but with NO reason on stderr. See ADR-0100 D3 residual
    /// (c) for the general operator-silencing posture this falls under.
    Fatal(String),
    /// The feature exists. `warnings` are printed to stderr as `warning:` lines
    /// (today: the D5.5 loopback acknowledgement).
    On { config: Arc<EgressConfig>, warnings: Vec<String> },
}

/// D8's interlock, as a PURE function over already-read configuration so the
/// rows can be unit-tested without spawning a process:
///
/// - `allow` unset/empty → [`EgressBoot::Absent`], whatever else is set.
/// - `allow` set with no secrets in service, neither the mount nor an embedder's lookup → FATAL (an allowlist
///   with nothing to splice is a misconfiguration; ADR-0087 D3's never-half-on
///   posture applied to this feature's own two halves).
/// - `allow` set without `RESTACT_EGRESS_CONNECTOR_PREFIX` → FATAL (OQ5: the
///   host must know where connectors live before it will call through one).
/// - a loopback entry without `RESTACT_EGRESS_ALLOW_LOOPBACK` → FATAL, never
///   silently dropped (D5.5: a harness that forgot the variable must fail
///   loudly, and an operator who typed one by accident must see it).
pub(crate) fn decide_egress_boot(
    allow: Option<&str>,
    connector_prefix: Option<&str>,
    allow_loopback: bool,
    secrets_in_service: bool,
    ceilings: EgressCeilings,
) -> EgressBoot {
    // Unset (or whitespace) → the feature does not exist, whatever else is
    // configured. Checked FIRST so no other misconfiguration can turn a host
    // that never asked for egress into one that refuses to boot.
    let Some(raw) = allow.map(str::trim).filter(|s| !s.is_empty()) else {
        return EgressBoot::Absent;
    };
    if !secrets_in_service {
        return EgressBoot::Fatal(
            "error: RESTACT_EGRESS_ALLOW is set but no secrets mount is in service — a \
             destination allowlist with nothing to splice is a misconfiguration. \
             Configure RESTACT_SECRETS_URL + RESTACT_SECRETS_MOUNT, register \
             HostBuilder::secret_lookup in a program that embeds the server, or unset \
             RESTACT_EGRESS_ALLOW."
                .to_string(),
        );
    }
    let Some(prefix) = connector_prefix.map(str::trim).filter(|s| !s.is_empty()) else {
        return EgressBoot::Fatal(
            "error: RESTACT_EGRESS_ALLOW is set but RESTACT_EGRESS_CONNECTOR_PREFIX is not — \
             the host must know where connectors live before it will call through one. Set it to the \
             positional prefix connectors are created under, e.g. 'ws/{ws}/connectors'."
                .to_string(),
        );
    };
    let prefix = prefix.trim_end_matches('/');
    if prefix.is_empty() || prefix.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..") {
        return EgressBoot::Fatal(format!(
            "error: RESTACT_EGRESS_CONNECTOR_PREFIX='{prefix}' is not a path prefix — every \
             segment must be non-empty and neither '.' nor '..'."
        ));
    }
    let mut entries: Vec<AllowEntry> = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue; // tolerate a trailing/doubled comma
        }
        match parse_allow_entry(part) {
            Ok(e) => entries.push(e),
            Err(why) => {
                return EgressBoot::Fatal(format!(
                    "error: RESTACT_EGRESS_ALLOW entry '{part}' is not a valid \
                     host[:port] destination — {why} (a DNS name, a \
                     '*.'-prefixed suffix, or an address literal, optionally ':port')."
                ));
            }
        }
    }
    if entries.is_empty() {
        return EgressBoot::Fatal(
            "error: RESTACT_EGRESS_ALLOW is set but names no destination — unset it to run \
             without mediated egress, or list at least one host[:port] entry."
                .to_string(),
        );
    }
    // D5.5: a loopback entry is honored ONLY under the acknowledgement, and is a
    // FATAL boot error without it — never silently dropped, so a harness that
    // forgot the variable fails loudly and an operator who typed one by accident
    // sees it.
    let loopbacks: Vec<&str> = entries.iter().filter(|e| e.loopback).map(|e| e.host.as_str()).collect();
    let mut warnings = Vec::new();
    if !loopbacks.is_empty() {
        if !allow_loopback {
            return EgressBoot::Fatal(format!(
                "error: RESTACT_EGRESS_ALLOW names the loopback destination(s) [{}] — the only \
                 path by which a non-public destination is ever reachable, and never the \
                 default. Set RESTACT_EGRESS_ALLOW_LOOPBACK to acknowledge it (deterministic \
                 test harnesses only), or remove the entry.",
                loopbacks.join(", ")
            ));
        }
        warnings.push(format!(
            "warning: RESTACT_EGRESS_ALLOW_LOOPBACK is set — the host will reach the loopback \
             destination(s) [{}] in plain http, with the blocked-range exemption covering \
             exactly those addresses. Deterministic test harnesses only.",
            loopbacks.join(", ")
        ));
    }
    let max_inflight = ceilings.max_inflight.max(1);
    EgressBoot::On {
        config: Arc::new(EgressConfig {
            allow: entries,
            allow_loopback,
            connector_prefix: prefix.to_string(),
            ceilings,
            inflight: tokio::sync::Semaphore::new(max_inflight),
            #[cfg(test)]
            force_tls_for_test: false,
        }),
        warnings,
    }
}

/// Parse ONE `RESTACT_EGRESS_ALLOW` entry: `host[:port]`, where `host` is a DNS
/// name, a `*.`-prefixed suffix, or an address literal (bracketed for IPv6 —
/// D1 keeps address literals out of owner-writable connectors, so the operator's
/// allowlist is the one place an address may be spelled). `Err` carries the
/// reason, which the boot error quotes.
fn parse_allow_entry(entry: &str) -> Result<AllowEntry, String> {
    let e = entry.trim().to_ascii_lowercase();
    if e.contains("://") {
        return Err("it carries a scheme".into());
    }
    if e.contains('/') {
        return Err("it carries a path".into());
    }
    if e.chars().any(|c| c.is_whitespace()) {
        return Err("it contains whitespace".into());
    }
    // Split host from an optional port, IPv6-bracket-aware.
    let (host, port_str) = if let Some(rest) = e.strip_prefix('[') {
        let (h, tail) = rest.split_once(']').ok_or_else(|| "an unclosed '[' bracket".to_string())?;
        let port = match tail {
            "" => None,
            t => Some(t.strip_prefix(':').ok_or_else(|| "trailing junk after ']'".to_string())?),
        };
        (h.to_string(), port)
    } else {
        match e.split_once(':') {
            Some((h, p)) => (h.to_string(), Some(p)),
            None => (e.clone(), None),
        }
    };
    let port = match port_str {
        None => None,
        Some(p) => {
            Some(p.parse::<u16>().ok().filter(|n| *n > 0).ok_or_else(|| format!("'{p}' is not a port in 1-65535"))?)
        }
    };
    let (wildcard, bare) = match host.strip_prefix("*.") {
        Some(rest) => (true, rest.to_string()),
        None => (false, host.clone()),
    };
    if bare.is_empty() {
        return Err("it names no host".into());
    }
    let is_addr = bare.parse::<std::net::IpAddr>().is_ok();
    if !is_addr && !is_dns_name(&bare) {
        return Err(format!("'{bare}' is not a DNS name"));
    }
    if wildcard && is_addr {
        return Err("an address literal takes no '*.' suffix form".into());
    }
    let loopback = !wildcard
        && (bare == "localhost" || bare.parse::<std::net::IpAddr>().map(|a| a.is_loopback()).unwrap_or(false));
    Ok(AllowEntry { host: bare, wildcard, port, loopback })
}

/// Is `h` an ADDRESS rather than a name — in ANY spelling an ordinary resolver
/// would accept, not just dotted-quad (fix round 1, I3)?
///
/// `is_dns_name` alone was a spelling rule, not an address rule: `2130706433`,
/// `0x7f000001` and `127.1` are all `127.0.0.1` to `getaddrinfo`/`inet_aton`,
/// and all three are syntactically valid label sequences. The two structural
/// tells are taken from the naming rules themselves: a top-level label is never
/// all-digits (RFC 1123 §2.1 / RFC 3696 §2), and a hex literal begins `0x`.
pub(crate) fn is_address_spelling(h: &str) -> bool {
    if h.parse::<std::net::IpAddr>().is_ok() || h.starts_with('[') || h.contains(':') {
        return true; // dotted-quad, bare or bracketed IPv6, IPv4-mapped IPv6
    }
    if h.starts_with("0x") {
        return true; // 0x7f000001 and friends
    }
    // `2130706433`, `017700000001`, `127.1`, `example.com.1` — the final label
    // decides, because that is the one a name may never spell numerically.
    match h.rsplit('.').find(|l| !l.is_empty()) {
        Some(last) => last.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

/// Is `h` a syntactically valid DNS name — one or more labels of
/// `[a-z0-9-]`, each non-empty, neither starting nor ending with `-`, and no
/// empty label (so no `..`, no leading/trailing dot)?
pub(crate) fn is_dns_name(h: &str) -> bool {
    if h.is_empty() || h.len() > 253 {
        return false;
    }
    h.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

/// The declared connector prefix, or `None` when the feature does not exist —
/// the ONE home of that both-or-neither rule for readers outside `serve()`
/// (`secrets::secrets_mount_pattern_from_env` is the precedent it follows).
///
/// `RESTACT_EGRESS_CONNECTOR_PREFIX` alone means nothing: D8 makes
/// `RESTACT_EGRESS_ALLOW` the feature's on-switch, and a host with a stray
/// prefix exported and no allowlist must stay byte-identical. Read from the
/// environment rather than from [`AppState`] so the ENGINE, which enforces the
/// creating-write rule inside the object write lock, reaches the same answer as
/// the server. A `RESTACT_ISOLATION=process` worker's environment holds neither
/// variable, so its own read is `None` and the parent hands it the resolved prefix
/// (`WireRequest::egress_connector_prefix`). `serve()`'s interlock still owns
/// every FATAL case; this helper only reports the resulting prefix.
pub(crate) fn connector_prefix_from_env() -> Option<String> {
    let allow = std::env::var("RESTACT_EGRESS_ALLOW").ok()?;
    if allow.trim().is_empty() {
        return None;
    }
    let prefix = std::env::var("RESTACT_EGRESS_CONNECTOR_PREFIX").ok()?;
    let prefix = prefix.trim().trim_end_matches('/');
    (!prefix.is_empty()).then(|| prefix.to_string())
}

/// Read the egress configuration from the environment and apply D8's interlock,
/// exactly once, at boot. `secrets_in_service` is whether a call could get a
/// credential at all: the ADR-0087 backend was opened and boot-verified, or the
/// embedder registered a lookup.
///
/// FATAL outcomes print one `error:` line to **stderr** and return a `BootError`, matching the
/// `open_backends` / governed-creation / secrets-backend precedents. Called from
/// `serve()` only — never on the `RESTACT_WORKER` re-exec path, which returns
/// through `run_worker` before `serve` is ever reached.
pub(crate) fn egress_from_env(secrets_in_service: bool) -> Result<Option<Arc<EgressConfig>>, crate::BootError> {
    let allow = std::env::var("RESTACT_EGRESS_ALLOW").ok();
    let prefix = std::env::var("RESTACT_EGRESS_CONNECTOR_PREFIX").ok();
    let ceilings = EgressCeilings {
        max_request_bytes: crate::env_u64(
            "RESTACT_EGRESS_MAX_REQUEST_BYTES",
            EgressCeilings::default().max_request_bytes,
        ),
        max_response_bytes: crate::env_u64(
            "RESTACT_EGRESS_MAX_RESPONSE_BYTES",
            EgressCeilings::default().max_response_bytes,
        ),
        max_wall_ms: crate::env_u64("RESTACT_EGRESS_MAX_WALL_MS", EgressCeilings::default().max_wall_ms),
        max_inflight: crate::env_u64("RESTACT_EGRESS_MAX_INFLIGHT", EgressCeilings::default().max_inflight as u64)
            as usize,
        max_request_headers: crate::env_u64(
            "RESTACT_EGRESS_MAX_REQUEST_HEADERS",
            EgressCeilings::default().max_request_headers as u64,
        ) as usize,
        max_request_header_bytes: crate::env_u64(
            "RESTACT_EGRESS_MAX_REQUEST_HEADER_BYTES",
            EgressCeilings::default().max_request_header_bytes,
        ),
    };
    // restact#432: a parsed switch, not "is present" (`=0` must not acknowledge).
    let allow_loopback = match crate::env_switch("RESTACT_EGRESS_ALLOW_LOOPBACK") {
        Ok(b) => b,
        Err(e) => {
            tracing::error!(target: crate::telemetry::facade::TARGET_EGRESS, "error: {e}");
            return Err(crate::BootError::refused(e));
        }
    };
    match decide_egress_boot(allow.as_deref(), prefix.as_deref(), allow_loopback, secrets_in_service, ceilings) {
        EgressBoot::Absent => {
            // D8: no token, no warning, no quota dimension, `mediated_call` →
            // `None`. A host with the mount in service and no allowlist boots
            // exactly as it did before this ADR.
            Ok(None)
        }
        EgressBoot::Fatal(msg) => {
            tracing::error!(target: crate::telemetry::facade::TARGET_EGRESS, "{msg}");
            Err(crate::BootError::refused(msg))
        }
        EgressBoot::On { config, warnings } => {
            for w in warnings {
                tracing::warn!(target: crate::telemetry::facade::TARGET_EGRESS, "{w}");
            }
            println!(
                "mediated egress: on for {} destination(s), connectors under '{}'{}",
                config.allow.len(),
                config.connector_prefix,
                if config.allow_loopback { ", loopback acknowledged" } else { "" }
            );
            Ok(Some(config))
        }
    }
}

/// ADR-0095 D8: whether this host can advertise (and grant, on upload) the
/// `llm` typed connector. D8's condition is a two-part AND — "the host
/// implements the `llm` interface **and** can splice a mediated credential"
/// — but the first half is a BUILD-TIME constant: every host built from this
/// rev links `rest-act:plugin/llm` into its fixed wit world
/// unconditionally (`ALLOWED_IMPORT_PREFIXES`, `wasm_exec/types.rs`), so
/// there is no host in this codebase for which it is false. The only
/// runtime-variable half is therefore whether a mediated credential CAN be
/// spliced — the SAME boot-verified [`EgressConfig`] presence
/// `mediated-egress`'s own discovery token
/// (`discovery::service_config_json`) and [`crate::RouteContext::mediated_call`]
/// already key on (`state.egress.is_some()`). Shared by
/// `discovery::service_config_json` (the `llm-connector` token) and
/// `wasm_exec::deploy` (the upload-time `disallowed-import` refusal for a
/// component that declares the `llm` import, D8's last sentence) so neither
/// can drift from the other — a change to what "available" means only ever
/// needs to happen here.
pub(crate) fn llm_connector_available(egress: Option<&Arc<EgressConfig>>) -> bool {
    egress.is_some()
}

// ---------------------------------------------------------------------------
// The surface itself.
// ---------------------------------------------------------------------------

impl crate::RouteContext {
    /// Perform ONE bounded outbound HTTP request through the governed connector
    /// named in `req`, as **this request's own authenticated principal**
    /// (ADR-0094 D2).
    ///
    /// `None` when the feature does not exist on this host (D8:
    /// `RESTACT_EGRESS_ALLOW` unset) — an embedder's route answers that with
    /// `404 not-found`, as for any route the server does not serve. Otherwise every `Err` carries a stable
    /// `restact_code` (D9) and names the rule that refused.
    ///
    /// **The principal is not a parameter, and cannot be made one** (A1): it is
    /// the one the host's identity chain resolved for this inbound request,
    /// **before this handler ran**, carried on the context in a `pub(crate)`
    /// field no embedder can read or write. The surrounding
    /// [`crate::RouteExecutor`] idiom — every method taking an explicit
    /// `&Principal` because "auth resolution is the handler's own concern" — is
    /// exactly what must NOT happen here: a handler that could name a principal
    /// could spend any principal's credential. Neither may this method consult
    /// [`crate::RouteContext::headers`]: that field is `pub` and the context is
    /// owned by the handler, so a handler could append a trusted-identity header
    /// or swap the bearer and be judged as whoever it named (an anonymous request
    /// would otherwise reach the send seam as the connector's owner). An anonymous caller is
    /// refused `egress-denied`, rule `anonymous`; a path-scoped sub-token (ADR-0092) is
    /// refused, rule `sub-token`.
    ///
    /// ```compile_fail
    /// // A1, pinned at COMPILE time: no downstream crate can build a
    /// // `RouteContext`, so none can supply its own principal.
    /// # use restactd::{RouteContext, RouteExecutor};
    /// fn forge(exec: RouteExecutor) -> RouteContext {
    ///     RouteContext {
    ///         exec,
    ///         method: "POST".into(),
    ///         path: "/x".into(),
    ///         query: String::new(),
    ///         headers: Vec::new(),
    ///         body: Vec::new(),
    ///     }
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// // ... and none can read or write the resolved principal.
    /// # use restactd::RouteContext;
    /// fn peek(rc: &RouteContext) -> &restactd::Principal {
    ///     &rc.principal
    /// }
    /// ```
    ///
    /// Blocking: the call holds the calling thread for the round-trip, which is
    /// why the surface is offered on the route context (handlers run on the
    /// blocking pool) and not on `NativeCtx` (D2.2 — a native verb also runs in
    /// an isolation worker, where a secret value must never exist).
    pub fn mediated_call(&self, req: MediatedRequest) -> Option<Result<MediatedResponse, EgressError>> {
        mediated_call_inner(
            &self.state,
            // A1: the host-resolved principal, NEVER `self.headers`.
            &self.principal,
            // D2.2: the server process is the ONE execution locus. Routes are
            // mounted only in the parent's router, so this is defense in depth.
            std::env::var("RESTACT_WORKER").is_ok(),
            req,
        )
    }
}

/// [`crate::RouteContext::mediated_call`]'s body, with the worker-role predicate
/// as a parameter so the D2.2 refusal is unit-testable without mutating the
/// process environment.
fn mediated_call_inner(
    state: &Arc<AppState>,
    principal: &Principal,
    in_worker: bool,
    req: MediatedRequest,
) -> Option<Result<MediatedResponse, EgressError>> {
    if in_worker {
        // D2.2: ONE execution locus for every credentialed call. A worker is
        // re-exec'd per invocation with stdout as its response channel, and a
        // resolved secret value must never exist in that process — so the answer
        // here is refusal, never a weaker locus. Unreachable (custom routes are
        // mounted only in the parent's router), so reaching it is a host bug:
        // `internal`.
        return Some(Err(EgressError::new(
            "internal",
            "a mediated outbound call runs only in the server process; \
            an isolation worker never resolves a secret value",
        )));
    }
    // D8: no allowlist, no feature — the embedder's route answers 404 `not-found`.
    let cfg = state.egress.clone()?;
    // A1: `principal` was resolved by the route wrapper from the REQUEST's own
    // headers, through the host's one identity chain, before the handler ran.
    // Nothing on the caller's side of this call can influence it.
    Some(dispatch(state, &cfg, principal, &req))
}

/// Validate + authorize one mediated call and hand it to the outbound seam.
/// Split out of [`mediated_call_inner`] so the whole refusal matrix is
/// unit-testable against a synthesized principal; the `&Principal` here is
/// crate-private and unreachable from any embedder (A1).
/// `restact.egress.duration`'s elapsed seconds (D5, §6-5): reuses D6's own
/// `wall_ms` metering rather than a second `Instant` — the network time this
/// outcome already measured, for a refusal or the happy path alike.
fn outcome_wall_secs(outcome: &Result<MediatedResponse, EgressError>) -> f64 {
    let wall_ms = match outcome {
        Ok(r) => r.metering.wall_ms,
        Err(e) => e.metering.wall_ms,
    };
    wall_ms as f64 / 1000.0
}

/// `restact.egress.calls`' `http.response.status_code` (D5, §6-5): present
/// only on the `Ok` path — a refusal decided before/instead of a response has
/// none to report.
fn outcome_status(outcome: &Result<MediatedResponse, EgressError>) -> Option<u16> {
    outcome.as_ref().ok().map(|r| r.status)
}

fn dispatch(
    state: &AppState,
    cfg: &EgressConfig,
    principal: &Principal,
    req: &MediatedRequest,
) -> Result<MediatedResponse, EgressError> {
    // ADR-0100 D4: the `restact.egress.call` span, entered for the whole
    // call so every return point below can record onto it. `connector`
    // starts absent; the `validate` refusal arm records the fixed
    // `__unvalidated__` sentinel (never `req.connector`, the caller's own
    // unvalidated bytes), every other arm records the VALIDATED
    // `prepared.connector`.
    let span = crate::telemetry::facade::egress_call_span();
    let _entered = span.enter();
    // D9 (I6, fix round 2): EVERY call — including a refusal from `validate`
    // itself, before a `Prepared` exists — is audited and metered. The three
    // gates below used to return before either ran at all; now every one of
    // them audits + meters through the SAME two functions the happy path
    // uses at the bottom, so there is exactly one place either can happen.
    let prepared = match validate(state, cfg, principal, req) {
        Ok(p) => p,
        Err(e) => {
            let outcome = Err(e);
            audit(&req.connector, principal, req, &[], None, &outcome);
            meter(state, principal, &outcome);
            crate::telemetry::facade::record_egress_connector(&span, crate::telemetry::facade::UNVALIDATED_CONNECTOR);
            let metric_outcome = crate::telemetry::facade::egress_outcome(&outcome);
            crate::telemetry::facade::record_egress_outcome(&span, metric_outcome);
            crate::telemetry::facade::record_egress_call(
                metric_outcome,
                outcome_status(&outcome),
                outcome_wall_secs(&outcome),
            );
            return outcome;
        }
    };
    crate::telemetry::facade::record_egress_connector(&span, &prepared.connector);
    // D6: the caller's own egress quota, checked BEFORE the call and counting
    // it (`+1` on `egress_calls`), so
    // an over-cap call is refused rather than performed and then billed.
    if let Some(hit) = state.exec.quota_egress_exceeded(principal.label()) {
        // The reserved `quota` code (429), not `unavailable`: a caller over its
        // own budget and a host with every slot full are different fallbacks —
        // one waits for a window, the other retries now.
        let outcome = Err(EgressError::new(QUOTA, format!("{}; rule quota", hit.detail())));
        audit(&prepared.connector, principal, req, &prepared.secret_refs, Some(&prepared.destination), &outcome);
        meter(state, principal, &outcome);
        let metric_outcome = crate::telemetry::facade::egress_outcome(&outcome);
        crate::telemetry::facade::record_egress_outcome(&span, metric_outcome);
        crate::telemetry::facade::record_egress_call(
            metric_outcome,
            outcome_status(&outcome),
            outcome_wall_secs(&outcome),
        );
        return outcome;
    }
    // D6: the process-wide in-flight bound, taken BEFORE the send and held for
    // its whole round-trip. Exhaustion REFUSES rather than queueing — a queue
    // would convert an outbound stall into an inbound one.
    let _slot = match cfg.try_acquire_slot() {
        Some(slot) => slot,
        None => {
            let outcome = Err(EgressError::new(
                "unavailable",
                format!(
                    "all {} mediated-egress slots are in flight (RESTACT_EGRESS_MAX_INFLIGHT); \
                     rule in-flight",
                    cfg.ceilings.max_inflight
                ),
            ));
            audit(&prepared.connector, principal, req, &prepared.secret_refs, Some(&prepared.destination), &outcome);
            meter(state, principal, &outcome);
            let metric_outcome = crate::telemetry::facade::egress_outcome(&outcome);
            crate::telemetry::facade::record_egress_outcome(&span, metric_outcome);
            crate::telemetry::facade::record_egress_call(
                metric_outcome,
                outcome_status(&outcome),
                outcome_wall_secs(&outcome),
            );
            return outcome;
        }
    };
    // D4: the affinity rules, the resolve, and the substitution — the ONLY place
    // in this host where a secret value exists — happen here, after every
    // refusal above and inside the in-flight slot, so a resolved value's
    // lifetime is exactly the request being built.
    let (result, scrubber) = splice_request(state, &prepared, req);
    let outcome = result.and_then(|spliced| {
        still_wanted(crate::wasm_exec::request_deadline())?;
        send(cfg, &prepared, &spliced)
    });
    // D7.1's backstop, applied to EVERY plane the caller can see: an
    // upstream that echoes the credential (an error page quoting the header
    // it received, a `Location` built from the request) cannot launder it
    // back through this host. Applied to refusal details too — INCLUDING a
    // refusal `splice_request` itself returns (C1, fix round 2): the scrubber
    // now travels alongside an `Err` from `splice_request`, not only its
    // `Ok`, learning every value resolved before whatever error ended it —
    // this keeps the comment's claim true even if a future edit quotes
    // something it should not.
    let outcome = if scrubber.is_empty() {
        outcome
    } else {
        match outcome {
            Ok(mut r) => {
                // Egress follow-up fix (2): the truncation-tail trim runs
                // ONLY when the read itself actually cut the body at the
                // cap — `r.truncated` is that flag, straight from the read,
                // never inferred from the bytes. Header values are never
                // truncated by this host and go through `scrub_str`, which
                // never trims.
                r.body = scrubber.scrub_body(&r.body, r.truncated);
                for (_, v) in r.headers.iter_mut() {
                    *v = scrubber.scrub_str(v);
                }
                Ok(r)
            }
            Err(mut e) => {
                e.detail = scrubber.scrub_str(&e.detail);
                Err(e)
            }
        }
    };
    audit(&prepared.connector, principal, req, &prepared.secret_refs, Some(&prepared.destination), &outcome);
    meter(state, principal, &outcome);
    let metric_outcome = crate::telemetry::facade::egress_outcome(&outcome);
    crate::telemetry::facade::record_egress_outcome(&span, metric_outcome);
    crate::telemetry::facade::record_egress_call(metric_outcome, outcome_status(&outcome), outcome_wall_secs(&outcome));
    if let Ok(r) = &outcome {
        crate::telemetry::facade::record_egress_bytes("out", r.metering.bytes_out);
        crate::telemetry::facade::record_egress_bytes("in", r.metering.bytes_in);
    }
    outcome
}

/// D9's audit record: who, through which connector, to which destination, with
/// what outcome — on the host's standard logging surface (stderr, the ADR-0087
/// D8 idiom), never an SSE topic.
///
/// Called at EVERY exit from [`dispatch`] (I6, fix round 2) — including the
/// three refusal classes that used to return before this ran at all: a
/// `validate` refusal (no [`Prepared`] exists yet, so `secret_refs` is empty
/// and `destination` is `None` — the line names the connector from the
/// CALLER'S request instead), the per-principal quota refusal, and the
/// in-flight-slot refusal (both of which DO have a `Prepared` by then).
///
/// What is here is exactly what D9 lists. What is NOT, and must never be: a
/// request or response HEADER value, a body byte, and — above all — a resolved
/// secret value or its length. The record names the secret reference PATHS that
/// were spliced, which is the whole point: "the audit record names every
/// destination a reference has been spliced toward".
fn audit(
    connector: &str,
    principal: &Principal,
    req: &MediatedRequest,
    secret_refs: &[String],
    destination: Option<&Destination>,
    outcome: &Result<MediatedResponse, EgressError>,
) {
    // R2 (fix round 3): a test seam proving `audit` actually ran, at every
    // gate — the `sends()`/`note_send_attempt` pattern already in this file.
    // Round 2's own I6 test asserted only the METER half at only the
    // EARLIEST gate; this is what lets a test assert the AUDIT half too, and
    // at all three.
    #[cfg(test)]
    tests::note_audit_call();
    tracing::info!(
        target: crate::telemetry::facade::TARGET_GUEST_AUDIT_EGRESS,
        "{}",
        audit_line(connector, principal, req, secret_refs, destination, outcome)
    );
}

/// R4 (fix round 3): a caller-controlled string rendered VERBATIM into an
/// operator-facing line can forge it — a `\n` splits one line into two, one
/// of which can spell a fake operator-facing record of its own. Every byte a
/// caller could plausibly control goes through this before it reaches the
/// `format!` that builds the line: newline, carriage return, and every
/// other C0 control byte become a `\xNN` escape, as do C1 controls, U+2028/9
/// and the characters a reader would not see (`invisible.rs`); everything else — a tab
/// and every other byte, INCLUDING a literal space or backslash —
/// passes through unchanged. That is deliberate here: this function closes
/// only the NEWLINE vector, for a line's own trailing, free-form field,
/// where nothing follows to be shadowed. A field that precedes another
/// field in a space-delimited `key=value …` grammar needs the stricter
/// [`escape_field`] below instead (fix round 2, review B4),
/// which also closes the space and `=`-shadowing vector.
///
/// A C1 control (U+0080-U+009F, e.g.
/// U+0085 NEL) is invisible to an ASCII-only `is_ascii_control` check and is
/// itself a line terminator to a Unicode-aware line-oriented reader, so it
/// is escaped here too, on the same `\xNN` footing as a C0 control or DEL.
/// Iterates `chars()`, not bytes — a byte loop's `b as char` on a multibyte
/// UTF-8 continuation byte treats it as its own standalone (wrong) codepoint
/// the instant ANY control byte forces the `Owned` path, corrupting every
/// non-ASCII character in the whole string, not just the control byte —
/// exactly the class of guest error this function exists to make safe (a
/// thrown message in any language other than English, mixed with a raw
/// newline from its own stack trace). This now matches [`escape_field`]'s
/// char-based approach; the two remain otherwise distinct (this function
/// still passes a literal space, tab and backslash through unchanged).
///
/// Callers print free-form text with no `key=` field after it (the guest `host.log`
/// MESSAGE in `wasm_exec.rs`, the trailing error text of a warning, an error detail).
/// Every other ADR-0100 field (`access_log`'s `path`/`subject` in `server/access_log.rs`,
/// the guest line's route and its drop marker's route in `wasm_exec.rs` /
/// `guest_log.rs`, and the env value `guest_log.rs`'s `parse_u64_warn`
/// interpolates) moved to [`escape_field`] in fix round 2.
pub(crate) fn escape_for_audit(s: &str) -> std::borrow::Cow<'_, str> {
    fn needs_escape(c: char) -> bool {
        (c.is_ascii() && c.is_ascii_control() && c != '\t')
            || ('\u{80}'..='\u{9f}').contains(&c)
            || c == LINE_SEPARATOR
            || c == PARAGRAPH_SEPARATOR
    }
    escape_unseen_or(s, needs_escape)
}

/// U+2028 LINE SEPARATOR and U+2029 PARAGRAPH SEPARATOR are treated as line
/// breaks by a Unicode-aware line-oriented reader (unlike a byte-oriented
/// one, which stops only at `\n`/`\r`) -- [`escape_for_audit`] and
/// [`escape_field`] both close this vector now, alongside their existing
/// control-byte (and, for `escape_for_audit`, C1) coverage.
const LINE_SEPARATOR: char = '\u{2028}';
const PARAGRAPH_SEPARATOR: char = '\u{2029}';

/// `s` with every character that `needs_escape` names or a reader would not see (`invisible.rs`) escaped.
fn escape_unseen_or(s: &str, needs_escape: fn(char) -> bool) -> std::borrow::Cow<'_, str> {
    if !crate::invisible::with_unseen(s).any(|(c, unseen)| unseen || needs_escape(c)) {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    for (c, unseen) in crate::invisible::with_unseen(s) {
        if unseen || needs_escape(c) {
            push_hex_escape(&mut out, c);
        } else {
            out.push(c);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Shared by [`escape_for_audit`] and [`escape_field`]: renders `c` as
/// `\xNN` when it fits a byte (every C0/C1 control, DEL, space, backslash —
/// everything either escaper's own `needs_escape` admits below `u+0100`),
/// or as `\u{XXXX}` (the four-hex-digit Rust-char-literal spelling,
/// unambiguous against `\x`'s fixed two digits) for a wider code point —
/// [`LINE_SEPARATOR`]/[`PARAGRAPH_SEPARATOR`] and the unseen characters
/// above U+00FF.
fn push_hex_escape(out: &mut String, c: char) {
    let cp = c as u32;
    if cp <= 0xff {
        out.push_str(&format!("\\x{cp:02x}"));
    } else {
        out.push_str(&format!("\\u{{{cp:04x}}}"));
    }
}

/// Fix round 2, R8 (review B4): the stricter sibling of [`escape_for_audit`]
/// above, for a field that sits BEFORE another field in a space-delimited
/// `key=value key=value …` grammar. `escape_for_audit` only closes the
/// newline vector — a caller-controlled value that contains a literal space
/// (or an `=`-bearing token after one) can still shadow the next field for
/// any parser that splits on spaces and reads the first occurrence of each
/// key, which is exactly the grammar every line this escaper feeds uses
/// (review B4: measured live, unauthenticated, no deploy needed). This
/// function escapes every ASCII control byte (0x00-0x1F, 0x7F) —
/// INCLUDING TAB, unlike `escape_for_audit` — plus the space (0x20) and the
/// backslash (0x5C, so a value can never forge a literal `\xNN` escape
/// sequence of its own), the FULL C1 range (U+0080-U+009F, matching
/// `escape_for_audit`: CSI
/// (U+009B) and OSC (U+009D) are live terminal-control-injection vectors
/// on a terminal, not merely line-forgery on a line-oriented reader, so
/// the whole range is covered, not only U+0085 NEL), and U+2028/U+2029
/// (each
/// is a line break to a Unicode-aware line-oriented reader, not just a
/// byte-oriented one) — ordinary multibyte UTF-8 outside those ranges
/// (e.g. an accented letter) still passes through unchanged, and so do
/// combining marks and single-code-point emoji; the characters a reader would not see
/// (`invisible.rs`: bidi controls, zero-width characters, blank fillers) are escaped. Iterates
/// `chars()`, not bytes, so it survives non-ASCII input intact (the same
/// char-based approach `escape_for_audit` also uses since its own m-6
/// fix). The result: a value that used this escaper contains no space,
/// tab, backslash, control byte, Unicode line-break character or unseen character, so it
/// is exactly ONE token, and a parser may split a line on single ASCII
/// spaces and read each field at its FIRST occurrence — true now, not
/// merely "unsplittable" (ADR-0100 D10's superseded wording).
///
/// Applied at: `access_log`'s `path=`/`subject=` (`server/access_log.rs`, the one place
/// every `access ` line is built — every call site inherits it), the guest
/// `host.log` line's `<route>` and its drop marker's `route=`
/// (`wasm_exec.rs`, `guest_log.rs` — the MESSAGE stays on
/// `escape_for_audit`, since it is that line's own last, free-form field),
/// and the raw env value `guest_log.rs`'s `parse_u64_warn` interpolates
/// into its `warning:` line.
pub(crate) fn escape_field(s: &str) -> std::borrow::Cow<'_, str> {
    fn needs_escape(c: char) -> bool {
        (c.is_ascii() && {
            let b = c as u8;
            b.is_ascii_control() || b == b' ' || b == b'\\'
        }) || ('\u{80}'..='\u{9f}').contains(&c)
            || c == LINE_SEPARATOR
            || c == PARAGRAPH_SEPARATOR
    }
    escape_unseen_or(s, needs_escape)
}

/// [`audit`]'s record, built as a string so its SHAPE — and, more importantly,
/// everything it must never contain — is testable without capturing stderr.
fn audit_line(
    connector: &str,
    principal: &Principal,
    req: &MediatedRequest,
    secret_refs: &[String],
    destination: Option<&Destination>,
    outcome: &Result<MediatedResponse, EgressError>,
) -> String {
    let (result, status, metering) = match outcome {
        Ok(r) => ("ok".to_string(), r.status.to_string(), r.metering.clone()),
        // The CODE, never the detail: a detail is prose built from rule names and
        // paths, and keeping it out of the audit line means no future edit to a
        // message can widen what is logged. The METERING is the refusal's own —
        // what the call actually spent before it was refused.
        Err(e) => (e.code.to_string(), "-".to_string(), e.metering.clone()),
    };
    let refs = if secret_refs.is_empty() { "-".to_string() } else { secret_refs.join(",") };
    // No `Prepared` exists yet for a `validate` refusal — `-` is the same
    // "nothing to name" spelling `refs` already uses just above.
    let dest = destination.map(|d| d.authority()).unwrap_or_else(|| "-".to_string());
    // `connector`, `method` and `path_and_query` are caller-supplied, and a
    // validate refusal audits them as given; `principal.label()` may hold a
    // space too. Each precedes another field, so each is escaped as a field
    // (space, tab, backslash, controls). `dest` and the codes are host-derived.
    let connector = escape_field(connector);
    let method = escape_field(&req.method);
    let path_and_query = escape_field(&req.path_and_query);
    format!(
        "egress-audit: connector={} principal={} method={} target={}{} secrets={refs} \
         outcome={result} status={status} bytes_in={} bytes_out={} wall_ms={} ts={}",
        connector,
        escape_field(principal.label()),
        method,
        dest,
        path_and_query,
        metering.bytes_in,
        metering.bytes_out,
        metering.wall_ms,
        crate::store::now_unix(),
    )
}

/// D6's Tier-0 metering: every call debits the CALLING principal's quota with
/// `egress_calls`, `egress_bytes` (request + response) and `egress_wall_ms` —
/// measured facts, debited after the call. Safety bounds need no counterparty
/// cooperation. A refusal decided before the network debits zero bytes and
/// zero wall (nothing was spent); one that reached the network debits what it
/// actually spent. Metering EVERY refusal, at every gate `dispatch` has (I6,
/// fix round 2 — three of them used to skip this function entirely), is what
/// keeps a refused caller from being an unmetered retry loop.
fn meter(state: &AppState, principal: &Principal, outcome: &Result<MediatedResponse, EgressError>) {
    let m = match outcome {
        Ok(r) => r.metering.clone(),
        Err(e) => e.metering.clone(),
    };
    state.exec.quota_debit_egress(principal.label(), m.bytes_in.saturating_add(m.bytes_out), m.wall_ms);
}

/// D4 rules 1-6: bind, resolve, and substitute — in that order, so that no
/// refusal past this point has ever touched the backend, and no value exists
/// before every rule that could refuse has passed.
///
/// Returns the scrubber ALONGSIDE the result, on both branches (C1, fix round
/// 2) — [`splice_request_inner`] learns each value into it as soon as that
/// value resolves, so an error returned after resolution has started (a bad
/// UTF-8 check, a `substitute`/`set_at_pointer`/serialize failure) still
/// carries whatever was learned before it, and [`dispatch`]'s tail can scrub
/// an `Err` detail exactly like it scrubs an `Ok` response.
fn splice_request(
    state: &AppState,
    prepared: &Prepared,
    req: &MediatedRequest,
) -> (Result<SplicedRequest, EgressError>, Scrubber) {
    let mut scrubber = Scrubber::default();
    let result = splice_request_inner(state, prepared, req, &mut scrubber);
    (result, scrubber)
}

/// A slow secret lookup can outlast the request, whose caller then has a `504`: the credential is not sent for them.
pub(crate) fn still_wanted(deadline: Option<std::time::Instant>) -> Result<(), EgressError> {
    if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
        return Err(EgressError::new(
            "unavailable",
            "the request's time ran out before the call was sent; rule deadline",
        ));
    }
    Ok(())
}

/// D4.1-D4.3, D4.6, D7.1: the value of every reference in `secretRefs`, in declaration order, or a refusal of the
/// whole call. Every check that can refuse runs for every reference before any value exists, then each value is
/// fetched, checked for length and UTF-8 and learned by `scrubber` at once, so a refusal after that point still leaves
/// it protected. An embedder's lookup answers both questions in one, so it is asked in the second pass.
///
/// The untyped connector's splice ([`splice_request_inner`]) and the typed `llm` one (`host::llm::complete`) share
/// it: the one place a mediated credential is resolved, with one refusal order and one scrub timing.
pub(crate) fn resolve_secret_refs<'a>(
    source: &SecretSource<'_>,
    connector: &str,
    secret_refs: &'a [String],
    principal: &Principal,
    scrubber: &mut Scrubber,
) -> Result<std::collections::BTreeMap<&'a str, SecretValue>, EgressError> {
    let request = |name: &'a str| SecretRequest { name, principal, usage: SecretUse::Connector { path: connector } };
    let granted = secret_refs
        .iter()
        .map(|reference| source.check(&request(reference)).map_err(|r| secret_refused(reference, connector, r)))
        .collect::<Result<Vec<_>, _>>()?;
    let mut values: std::collections::BTreeMap<&str, SecretValue> = std::collections::BTreeMap::new();
    for (reference, granted) in secret_refs.iter().zip(&granted) {
        // D4.6: every declared reference, or nothing is sent.
        match source.value(&request(reference), granted) {
            Ok(value) => {
                // C1 (fix round 2): a value under the scrub floor can never be
                // protected by D7.1's backstop — redacting a run that short
                // would also redact ordinary text of the same length. Checked
                // BEFORE the UTF-8 gate: a too-short value is refused for its
                // length regardless of whether it happens to be spellable.
                if value.expose_bytes().len() < MIN_SECRET_LEN {
                    return Err(EgressError::new(
                        SECRET_TOO_SHORT,
                        format!(
                            "the secret reference {reference:?} resolved to a value shorter \
                             than {MIN_SECRET_LEN} bytes, too short to scrub from \
                             a response without also redacting ordinary text of the same \
                             length; the call is refused rather than sent unspliceable; rule \
                             secret-too-short"
                        ),
                    ));
                }
                // D7.1: learned as soon as the value exists, not after the
                // whole loop completes — so a LATER reference's refusal (the
                // UTF-8 check right below, or a substitution failure further
                // down) still leaves this value's forms in `scrubber` for
                // the caller's tail to redact from whatever error message
                // results (C1, fix round 2).
                scrubber.learn(value.expose_bytes());
                // D4.5's precondition, checked for EVERY reference before any
                // substitution runs, so this refusal is all-or-nothing like the
                // resolve itself. The detail names the reference PATH and
                // nothing else — never the bytes, never their length.
                if value.expose_str().is_none() {
                    return Err(EgressError::new(
                        SECRET_NOT_UTF8,
                        format!(
                            "the secret reference {reference:?} resolved to bytes that are not \
                             valid UTF-8, so they cannot be spliced verbatim into a header value \
                             or a JSON string; the call is refused rather than sent with a \
                             mangled credential; rule secret-not-utf8"
                        ),
                    ));
                }
                values.insert(reference.as_str(), value);
            }
            Err(r) => return Err(secret_refused(reference, connector, r)),
        }
    }
    Ok(values)
}

/// A refused lookup in this surface's words. A detail names the reference and never the source's own error text.
pub(crate) fn secret_refused(reference: &str, connector: &str, refused: Refused) -> EgressError {
    let (code, detail) = match refused {
        // D4.2: a splice must never become a second way to read an ordinary object's members.
        Refused::NotMount => (
            SECRET_NOT_MOUNT,
            format!("{reference:?} is not under the configured secrets mount; rule secret-not-mount"),
        ),
        Refused::Fault(_) => {
            ("unavailable", "the secret reference's record could not be read from the object store".to_string())
        }
        // D4.3: absent and denied are one refusal, as everywhere else.
        Refused::Denied => (
            SECRET_DENIED,
            format!("no secret reference readable at {reference:?} for this principal; rule secret-denied"),
        ),
        // D4.1: the secret's own side of the binding. A malformed list fails closed with its own reason.
        Refused::NotBound(NotBound::Malformed(why)) => {
            (SECRET_NOT_BOUND, format!("the secret reference {reference:?}: {why}; rule secret-not-bound"))
        }
        Refused::NotBound(NotBound::Unlisted) => (
            SECRET_NOT_BOUND,
            format!(
                "the secret reference {reference:?} does not list connector {connector:?} in its `connectors` member — \
                 a secret travels only where BOTH its owners point; rule secret-not-bound"
            ),
        ),
        Refused::NotBound(NotBound::ByLookup) => (
            SECRET_NOT_BOUND,
            format!(
                "the secret reference {reference:?} may not be used by connector {connector:?}; rule secret-not-bound"
            ),
        ),
        Refused::NoValue | Refused::Failed => (
            SECRET_UNRESOLVABLE,
            format!(
                "the secret reference {reference:?} did not resolve; the call is refused rather than sent without \
                 it; rule secret-unresolvable"
            ),
        ),
    };
    EgressError::new(code, detail)
}

fn splice_request_inner(
    state: &AppState,
    prepared: &Prepared,
    req: &MediatedRequest,
    scrubber: &mut Scrubber,
) -> Result<SplicedRequest, EgressError> {
    let mut spliced = SplicedRequest {
        method: req.method.clone(),
        path_and_query: req.path_and_query.clone(),
        // C1: the caller's header NAMES are normalized here, at the one place
        // every request passes through — not only in the `with_header` builder.
        // `MediatedRequest.headers` is `pub` on a struct the handler owns, so a
        // handler can push `("Authorization", …)` directly; without this the
        // slot-conflict check below missed it by case and the request reached
        // the seam carrying BOTH the caller's header and the owner's spliced
        // one, which is the owner's slot taken in every way an upstream can see.
        headers: req
            .headers
            .iter()
            .map(|(n, v)| (n.to_ascii_lowercase(), zeroize::Zeroizing::new(v.clone())))
            .collect(),
        body: zeroize::Zeroizing::new(req.body.clone()),
    };
    // A credential-free connector: the caller's data goes as-is. Nothing is
    // resolved, and `resolve()` is not called at all.
    if prepared.splice.is_empty() {
        return Ok(spliced);
    }
    // D4.4's caller-shape refusals FIRST — they are decidable from the caller's
    // own request, so a caller that chose a reserved name never causes a backend
    // round trip, and `resolve()` is never reached on a refusal path.
    for (name, _) in &prepared.splice.headers {
        // Case-INSENSITIVE, per RFC 9110 §5.1: field names are case-insensitive,
        // so `Authorization` and `authorization` are one header to every
        // upstream. (`splice.headers` names are already lowercase — `parse_splice`
        // refuses any other spelling.)
        if req.headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
            return Err(EgressError::new(
                SPLICE_SLOT_CONFLICT,
                format!(
                    "the caller supplied the header {name:?}, which connector {:?} reserves for \
                     a splice; rule splice-slot-conflict",
                    prepared.connector
                ),
            ));
        }
    }
    let mut body_doc: Option<serde_json::Value> = None;
    if !prepared.splice.body.is_empty() {
        let doc: serde_json::Value = serde_json::from_slice(&req.body).map_err(|_| {
            EgressError::new(
                SPLICE_BODY_NOT_JSON,
                format!(
                    "connector {:?} declares body splice slots, so the caller's body must be \
                     JSON; rule splice-body-not-json",
                    prepared.connector
                ),
            )
        })?;
        for (pointer, _) in &prepared.splice.body {
            if doc.pointer(pointer).map(|v| !v.is_null()).unwrap_or(false) {
                return Err(EgressError::new(
                    SPLICE_SLOT_CONFLICT,
                    format!(
                        "the caller's body already occupies {pointer:?}, which connector {:?} \
                         reserves for a splice; rule splice-slot-conflict",
                        prepared.connector
                    ),
                ));
            }
        }
        body_doc = Some(doc);
    }
    // D4.1-D4.3 + D4.6 + D7.1: resolve every declared `secretRefs` reference —
    // extracted to [`resolve_secret_refs`] so ADR-0095's typed `llm` splice
    // (`host::llm::complete`) shares the IDENTICAL logic.
    let principal = &prepared.principal;
    let read =
        |path: &str, princ: &Principal| Ok(state.exec.object_get_for_use(path, princ)?.map(|(record, _)| record));
    let values = resolve_secret_refs(
        &state.secret_source(&read),
        &prepared.connector,
        &prepared.secret_refs,
        principal,
        scrubber,
    )?;
    // D4.5: whole-value substitution inside the OWNER's templates, byte for byte.
    // No encoding, no templating, no escaping — except the JSON string escaping
    // `serde_json` applies when a body slot is serialized.
    let spliced_err = |why: String| {
        EgressError::new(
            SECRET_UNRESOLVABLE,
            format!("connector {:?}: {why}; rule secret-unresolvable", prepared.connector),
        )
    };
    for (name, template) in &prepared.splice.headers {
        let value = substitute(template, &values).map_err(spliced_err)?;
        spliced.headers.push((name.clone(), value));
    }
    if let Some(mut doc) = body_doc {
        for (pointer, template) in &prepared.splice.body {
            let value = substitute(template, &values).map_err(spliced_err)?;
            set_at_pointer(&mut doc, pointer, &value).map_err(|why| {
                EgressError::new(
                    SPLICE_SLOT_CONFLICT,
                    format!(
                        "connector {:?} cannot write its splice slot {pointer:?}: {why}; rule \
                         splice-slot-conflict",
                        prepared.connector
                    ),
                )
            })?;
        }
        // `to_vec` on a document that now holds material: straight into a
        // zeroizing buffer, never through an intermediate `String`.
        spliced.body = zeroize::Zeroizing::new(serde_json::to_vec(&doc).map_err(|_| {
            EgressError::new(
                SPLICE_BODY_NOT_JSON,
                "the spliced body could not be serialized; rule splice-body-not-json".to_string(),
            )
        })?);
        // The intermediate document held the values too — drop it explicitly,
        // before anything else runs.
        drop(doc);
    }
    // D7.1: what went out is what must never come back. `scrubber` was
    // already learned incrementally above, as each value resolved — not
    // here — so an error returned before this point still carries it (C1,
    // fix round 2). The values themselves drop now, at the end of this
    // function; only their scrubbed forms survive, in a structure whose
    // `Debug` prints none of them.
    Ok(spliced)
}

/// Replace every `${secret:<ref>}` in `template` with the resolved bytes,
/// verbatim (D4.5). Every reference is present by construction: `validate_record`
/// refused any template naming an undeclared one, and `splice_request` resolved
/// every declared one before calling this.
fn substitute(
    template: &str,
    values: &std::collections::BTreeMap<&str, SecretValue>,
) -> Result<zeroize::Zeroizing<String>, String> {
    // The buffer is zeroizing from the first byte: it will hold material.
    let mut out = zeroize::Zeroizing::new(String::with_capacity(template.len()));
    let mut rest = template;
    while let Some(at) = rest.find("${secret:") {
        out.push_str(&rest[..at]);
        let after = &rest[at + "${secret:".len()..];
        // Both arms below are unreachable by construction — `placeholders`
        // refused an unterminated marker at validation time, and every declared
        // reference was resolved before this runs — but they are ERRORS rather
        // than silent fallbacks: a splice that quietly emitted nothing would
        // send a request the owner believes carries a credential (M2).
        let close = after.find('}').ok_or_else(|| "an unterminated `${secret:` survived validation".to_string())?;
        let path = &after[..close];
        let v = values.get(path).ok_or_else(|| format!("`${{secret:{path}}}` was never resolved"))?;
        // D4.5, whole-value substitution: the resolved bytes verbatim. `expose_str`
        // BORROWS them — no copy, and nothing outside the zeroizing buffer above
        // ever holds material. Non-UTF-8 was refused before this point
        // (`secret-not-utf8`), so this cannot be reached with unspellable bytes.
        let text = v.expose_str().ok_or_else(|| format!("`${{secret:{path}}}` is not UTF-8"))?;
        out.push_str(text);
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Write `value` at RFC 6901 `pointer` in `doc`, creating missing intermediate
/// OBJECT nodes (never overwriting an existing one — the caller's occupied slots
/// were refused above). `Err` when an existing intermediate is not an object, so
/// a caller cannot make the owner's slot unwritable and have it silently skipped.
fn set_at_pointer(doc: &mut serde_json::Value, pointer: &str, value: &str) -> Result<(), String> {
    let segments: Vec<String> = pointer.split('/').skip(1).map(|s| s.replace("~1", "/").replace("~0", "~")).collect();
    if segments.is_empty() {
        return Err("the whole-document pointer \"\" is not a slot".into());
    }
    let (last, parents) = match segments.split_last() {
        Some(split) => split,
        // Unreachable: `segments` is non-empty above.
        None => return Err("the pointer names no slot".into()),
    };
    let mut cur = doc;
    for seg in parents {
        let obj = cur.as_object_mut().ok_or_else(|| format!("{seg:?} is not inside a JSON object"))?;
        cur = obj.entry(seg.clone()).or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    }
    let obj = cur.as_object_mut().ok_or_else(|| format!("{last:?} is not inside a JSON object"))?;
    obj.insert(last.clone(), serde_json::Value::String(value.to_string()));
    Ok(())
}

/// Every gate a mediated call passes before the outbound seam sees it, in an
/// order chosen so no refusal is an oracle for something the caller could not
/// otherwise learn: the caller's OWN shape first (principal, method, paths,
/// caller data), then the connector's read gate — whose refusal is
/// indistinguishable from "no such connector" (D3) — then governance, then the
/// record.
fn validate(
    state: &AppState,
    cfg: &EgressConfig,
    principal: &Principal,
    req: &MediatedRequest,
) -> Result<Prepared, EgressError> {
    let denied = |rule: &str, why: &str| EgressError::new(EGRESS_DENIED, format!("{why}; rule {rule}"));
    // D2.1: a credentialed outbound call on behalf of nobody is unattributable.
    if principal.is_anonymous() {
        return Err(denied("anonymous", "a mediated outbound call requires an authenticated principal"));
    }
    // D2.1 / the ADR-0093 D3 precedent: a path-scoped sub-token's v1 authority
    // is ONE read operation, and nothing this surface does is that. (The custom
    // route wrapper already refuses a sub-token centrally before any handler
    // runs; this is the same rule stated where the authority would be spent.)
    if principal.sub_scope.is_some() {
        return Err(denied("sub-token", "a path-scoped sub-token may not spend a mediated credential"));
    }
    // D2: six methods, exactly. Matched case-SENSITIVELY: HTTP method names are
    // case-sensitive tokens, so `get` is not `GET`.
    if !ALLOWED_METHODS.contains(&req.method.as_str()) {
        return Err(EgressError::new(
            "invalid-input",
            format!("method {:?} is not one of {}; rule method", req.method, ALLOWED_METHODS.join("/")),
        ));
    }
    // OQ5 (D1 rule 1): the declared prefix is a rule about where connectors
    // are BORN — enforced on the creating write (`connector_birth_refusal`) —
    // NOT a call-time allowlist. "Connectors outside a declared prefix remain
    // admissible and are governed by D1 rules 1 and 3 at call time only"
    // (ADR-0094 D1 rule 1).
    if !valid_object_path(&req.connector) {
        return Err(EgressError::new(
            EGRESS_CONNECTOR_INVALID,
            format!("connector path {:?} is not an object path; rule connector-path", req.connector),
        ));
    }
    // The request target. It carries no splice slots at all (D4.4) and is
    // audited verbatim, so it must be unambiguous before anything else reads it.
    let path = request_path(&req.path_and_query).map_err(|why| {
        EgressError::new(
            EGRESS_NOT_ALLOWED,
            format!("request target {:?} is refused — {why}; rule request-target", req.path_and_query),
        )
    })?;
    if req.headers.iter().any(|(name, _)| is_identity_header(state, name)) {
        return Err(EgressError::new(
            "invalid-input",
            "a request header is one this server reads the caller's identity from; rule identity-header",
        ));
    }
    // A2: caller headers and body are never scanned FOR SUBSTITUTION — no
    // placeholder in caller data is ever honored, expanded, or resolved. They
    // are examined exactly once for the literal `${secret:`, and that
    // examination can produce only this refusal. A scan that can refuse but can
    // never splice is not a substitution site.
    if let Some(where_) = caller_data_placeholder(req) {
        return Err(EgressError::new(
            PLACEHOLDER_IN_CALLER_DATA,
            format!(
                "the literal `${{secret:` appears in caller-supplied {where_}; it is refused, \
                 never passed through and never spliced — placeholders are honored only in \
                 the connector's own splice templates; rule \
                 placeholder-in-caller-data"
            ),
        ));
    }
    // D3: the use-grant is `read` on the connector, evaluated by the host's ONE
    // policy engine through its ordinary object read path under THIS principal.
    // A principal that cannot read the connector gets exactly the refusal an
    // absent connector gets — absent-indistinguishable, no existence oracle.
    let unread =
        || denied("connector-read", &format!("no connector readable at {:?} for this principal", req.connector));
    // A reader whom only `inherited` admits is refused the use like one who may not read it.
    let (record, withheld) = state
        .exec
        .object_get_for_use(&req.connector, principal)
        .map_err(|_| connector_unreadable())?
        .ok_or_else(unread)?;
    // D1 rules 1 + 3.
    let own_policy = state.exec.object_own_policy_raw(&req.connector).map_err(|_| connector_unreadable())?;
    let policy = connector_policy(own_policy, &req.connector)?;
    // D3 again: the use-grant is the connector's own EXPLICIT `read` list. An
    // omitted one admits the owner by default, which is not a list anyone wrote,
    // and a capability is never granted by a default.
    if policy.read.is_empty() {
        return Err(denied(
            "read-not-explicit",
            &format!(
                "the connector at {:?} carries no explicit `read` list; an inherited or \
                 defaulted read is never a use-grant",
                req.connector
            ),
        ));
    }
    refuse_withheld(&req.connector, &withheld, HOST_READ_MEMBERS)?;
    let parsed = validate_record(cfg, &req.connector, &record, path)?;
    if parsed.splice.headers.iter().any(|(name, _)| is_identity_header(state, name)) {
        return Err(EgressError::new(
            EGRESS_CONNECTOR_INVALID,
            format!(
                "connector {:?}: `splice.headers` names a header this server reads the caller's identity \
                 from; rule splice-identity-header",
                req.connector
            ),
        ));
    }
    Ok(Prepared {
        connector: req.connector.clone(),
        destination: parsed.destination,
        limits: parsed.limits,
        secret_refs: parsed.secret_refs,
        splice: parsed.splice,
        principal: principal.clone(),
    })
}

/// A store fault on the connector's record. The store's own text is only logged.
pub(crate) fn connector_unreadable() -> EgressError {
    EgressError::new("unavailable", "the connector's record could not be read from the object store".to_string())
}

/// D1 rule 1 + rule 3 (A3): the connector MUST carry its **own** stored
/// `$policy` — never an inherited one — and that policy's `write` and `delete`
/// lists must each be literally the single matcher `owner`.
///
/// The check is LITERAL, per A3: a list that names the owner by a different
/// matcher (`sub:<the owner's subject>`), one that adds anything beside it, and
/// one that OMITS the dimension (leaving the host's owner-only default) all
/// refuse. The bare-string spelling `"write": "owner"` refuses too — and must:
/// `ObjectPolicyRecord` has no string-or-vec shim, so a bare string fails the
/// whole record's parse (the object plane then resolves it to deny-all, restact#205).
/// Accepting it would admit an ungoverned connector.
pub(crate) fn connector_policy(raw: Option<String>, connector: &str) -> Result<ObjectPolicyRecord, EgressError> {
    let ungoverned =
        |rule: &str, why: String| EgressError::new(EGRESS_CONNECTOR_UNGOVERNED, format!("{why}; rule {rule}"));
    // Takes the ALREADY-FETCHED raw `$policy` string rather than
    // `state: &AppState` + a fetch inline — `validate` below fetches it via
    // `state.exec.object_own_policy_raw`; ADR-0095's `host::llm::complete`
    // (which runs inside a wasm invocation, holding an `ExecCtx` rather than
    // an `AppState`) fetches the SAME way via `ExecCtx::object_own_policy_raw`
    // — one policy-shape check, two substrates.
    let raw = raw.ok_or_else(|| {
        ungoverned(
            "own-policy",
            format!(
                "the connector at {connector:?} carries no `$policy` of its own — a \
                 capability is never inherited by accident"
            ),
        )
    })?;
    let rec: ObjectPolicyRecord = serde_json::from_str(&raw).map_err(|_| {
        ungoverned("own-policy", format!("the connector at {connector:?} carries an unparseable `$policy`"))
    })?;
    if !is_owner_only(&rec.write) || !is_owner_only(&rec.delete) {
        return Err(ungoverned(
            "owner-only",
            format!(
                "the connector at {connector:?} must carry `write` and `delete` lists that are \
                 each exactly [\"owner\"] — its host-read members ARE the capability, so a \
                 second writer could move the owner's credential"
            ),
        ));
    }
    Ok(rec)
}

/// The connector members [`validate_record`] reads.
const HOST_READ_MEMBERS: &[&str] = &["kind", "destination", "secretRefs", "splice", "pathPrefixes", "limits"];

/// Refuses a connector when a member of `needed` has a value the caller may not read, wherever it is: only a member
/// with no value is read as absent. The answer does not say which member or where; the log does.
pub(crate) fn refuse_withheld(
    connector: &str,
    withheld: &[crate::wasm_exec::Withheld],
    needed: &[&str],
) -> Result<(), EgressError> {
    let Some(members) = crate::wasm_exec::withheld_for_log(withheld, needed) else { return Ok(()) };
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_EGRESS,
        "egress: refused: the caller may not read members the host needs connector={} members={}",
        escape_field(connector),
        escape_field(&members)
    );
    Err(EgressError::new(
        EGRESS_CONNECTOR_INVALID,
        format!(
            "connector {connector:?}: a member the host needs has a value this caller may not read; rule member-readable"
        ),
    ))
}

/// D1: the connector record's host-read members. Every other member is the
/// embedder's; the host ignores what it does not read and never validates it.
fn validate_record(
    cfg: &EgressConfig,
    connector: &str,
    record: &crate::store::Attrs,
    request_path: &str,
) -> Result<ConnectorRecord, EgressError> {
    let invalid = |rule: &str, why: String| {
        EgressError::new(EGRESS_CONNECTOR_INVALID, format!("connector {connector:?}: {why}; rule {rule}"))
    };
    // ADR-0136 D6: a host-read member is a string. A non-string one is refused like an
    // unparseable string, never read as absent (which would mean "any path" / "server ceilings").
    let member = |key: &str, rule: &str| -> Result<Option<&str>, EgressError> {
        match record.get(key) {
            None => Ok(None),
            Some(serde_json::Value::String(s)) => Ok(Some(s.as_str())),
            Some(_) => Err(invalid(rule, format!("`{key}` is not a string"))),
        }
    };
    // ADR-0095's typed connectors are reached through their own typed
    // interface, never this untyped surface. Until it lands, a `kind` other than
    // the explicit `"http"` is refused here rather than half-honored.
    if let Some(kind) = member("kind", "connector-kind")? {
        if kind != "http" {
            return Err(EgressError::new(
                crate::llm::CONNECTOR_KIND_MISMATCH,
                format!(
                    "connector {connector:?} declares kind {kind:?}; the mediated outbound \
                     call serves untyped (`http`) connectors only — a typed connector is \
                     reached through its own interface; rule connector-kind"
                ),
            ));
        }
    }
    // `destination`: a DNS name, a port, and `tls: "required"` — everywhere,
    // with no connector-side exception. Extracted so ADR-0095's typed
    // `llm` connector record — D2 reuses ADR-0094 D1's `destination` member
    // VERBATIM — validates it through the identical logic.
    let dest = parse_destination(connector, record)?;
    // `secretRefs` + `splice`: present iff the other is, on an untyped
    // connector. The splice templates are the ONLY places a placeholder is
    // honored; the substitution itself is part 2's.
    let secret_refs: Vec<String> = match member("secretRefs", "secret-refs")? {
        None => Vec::new(),
        Some(raw) => {
            let v: serde_json::Value =
                serde_json::from_str(raw).map_err(|_| invalid("secret-refs", "`secretRefs` is not JSON".into()))?;
            let arr = v.as_array().ok_or_else(|| invalid("secret-refs", "`secretRefs` is not a JSON array".into()))?;
            let mut out = Vec::new();
            for item in arr {
                let p = item
                    .as_str()
                    .ok_or_else(|| invalid("secret-refs", "a `secretRefs` entry is not a string".into()))?;
                if !valid_object_path(p) {
                    return Err(invalid("secret-refs", format!("`secretRefs` entry {p:?} is not an object path")));
                }
                out.push(p.to_string());
            }
            out
        }
    };
    let splice = member("splice", "splice-required")?;
    match (secret_refs.is_empty(), splice) {
        (false, None) => {
            return Err(invalid(
                "splice-required",
                "`secretRefs` is non-empty but the connector declares no `splice` — a declared \
                 secret with no slot to ride in is a half-written capability"
                    .into(),
            ))
        }
        (true, Some(_)) => {
            return Err(invalid(
                "splice-required",
                "`splice` is present but `secretRefs` is empty — a slot with nothing declared \
                 to fill it"
                    .into(),
            ))
        }
        _ => {}
    }
    let splice = match splice {
        Some(raw) => parse_splice(raw).map_err(|why| invalid("splice", why))?,
        None => Splice::default(),
    };
    // D4.1's connector side + D4.5's all-or-nothing wiring, decided HERE — before
    // any value exists and independently of the caller. Every placeholder a
    // template carries must name a declared reference, and every declared
    // reference must be carried by some template: a connector that declares a
    // secret it never splices, or splices one it never declared, is half-written,
    // and a capability is never half-honored (D1).
    let mut referenced: Vec<String> = Vec::new();
    for template in splice.templates() {
        for path in placeholders(template).map_err(|why| invalid("splice", why))? {
            if !valid_object_path(path) {
                return Err(invalid("splice", format!("`${{secret:{path}}}` does not name an object path")));
            }
            if !secret_refs.iter().any(|r| r == path) {
                return Err(EgressError::new(
                    SECRET_NOT_DECLARED,
                    format!(
                        "connector {connector:?} splices `${{secret:{path}}}`, which is not in \
                         its `secretRefs`; rule secret-not-declared"
                    ),
                ));
            }
            referenced.push(path.to_string());
        }
    }
    for r in &secret_refs {
        if !referenced.iter().any(|p| p == r) {
            return Err(invalid(
                "splice",
                format!(
                    "`secretRefs` declares {r:?}, which no `splice` template references — a \
                     declared secret with no slot to ride in is a half-written capability"
                ),
            ));
        }
    }
    // `pathPrefixes`: absent = any path on the destination.
    if let Some(raw) = member("pathPrefixes", "path-prefixes")? {
        let v: serde_json::Value =
            serde_json::from_str(raw).map_err(|_| invalid("path-prefixes", "`pathPrefixes` is not JSON".into()))?;
        let arr = v.as_array().ok_or_else(|| invalid("path-prefixes", "`pathPrefixes` is not a JSON array".into()))?;
        let mut prefixes: Vec<&str> = Vec::new();
        for item in arr {
            let p = item
                .as_str()
                .ok_or_else(|| invalid("path-prefixes", "a `pathPrefixes` entry is not a string".into()))?;
            if request_path_ok(p).is_err() {
                return Err(invalid(
                    "path-prefixes",
                    format!("`pathPrefixes` entry {p:?} is not a URL path beginning with '/'"),
                ));
            }
            prefixes.push(p);
        }
        if !prefixes.iter().any(|p| url_path_under(request_path, p)) {
            return Err(EgressError::new(
                EGRESS_NOT_ALLOWED,
                format!(
                    "connector {connector:?}: request path {request_path:?} is under none of \
                     the connector's `pathPrefixes`; rule path-prefixes"
                ),
            ));
        }
    }
    // `limits`: decimal strings, each CLAMPED to the host ceiling, never raised
    // past one. Parsed + clamped here so a malformed record refuses at the same
    // gate as every other member; ENFORCED in part 3 (D6).
    let mut limits = EffectiveLimits {
        max_request_bytes: cfg.ceilings.max_request_bytes,
        max_response_bytes: cfg.ceilings.max_response_bytes,
        timeout_ms: cfg.ceilings.max_wall_ms,
    };
    if let Some(raw) = member("limits", "limits")? {
        let v: serde_json::Value =
            serde_json::from_str(raw).map_err(|_| invalid("limits", "`limits` is not JSON".into()))?;
        let obj = v.as_object().ok_or_else(|| invalid("limits", "`limits` is not a JSON object".into()))?;
        for (name, ceiling) in [
            ("maxRequestBytes", cfg.ceilings.max_request_bytes),
            ("maxResponseBytes", cfg.ceilings.max_response_bytes),
            ("timeoutMs", cfg.ceilings.max_wall_ms),
        ] {
            if let Some(raw) = obj.get(name) {
                let n =
                    raw.as_str().and_then(|s| s.parse::<u64>().ok()).filter(|n| *n > 0).ok_or_else(|| {
                        invalid("limits", format!("`limits.{name}` is not a positive decimal STRING"))
                    })?;
                // The ADR-0071 clamp posture: min(), never max().
                let clamped = n.min(ceiling);
                match name {
                    "maxRequestBytes" => limits.max_request_bytes = clamped,
                    "maxResponseBytes" => limits.max_response_bytes = clamped,
                    _ => limits.timeout_ms = clamped,
                }
            }
        }
        for name in obj.keys() {
            if !matches!(name.as_str(), "maxRequestBytes" | "maxResponseBytes" | "timeoutMs") {
                return Err(invalid("limits", format!("`limits.{name}` is not a limit")));
            }
        }
    }
    Ok(ConnectorRecord { destination: dest, limits, secret_refs, splice })
}

/// Validate + parse a connector's `destination` member (ADR-0094 D1, reused
/// verbatim by ADR-0095 D2's typed connector record): a DNS name, a port, and
/// `tls: "required"` — everywhere, with no connector-side exception. Shared
/// by the untyped connector's [`validate_record`] and ADR-0095's
/// typed `llm` connector validation (`host::llm`).
pub(crate) fn parse_destination(connector: &str, record: &crate::store::Attrs) -> Result<Destination, EgressError> {
    let invalid = |rule: &str, why: String| {
        EgressError::new(EGRESS_CONNECTOR_INVALID, format!("connector {connector:?}: {why}; rule {rule}"))
    };
    let raw = match record.get("destination") {
        None => return Err(invalid("destination", "no `destination` member".into())),
        Some(serde_json::Value::String(s)) => s.as_str(),
        Some(_) => return Err(invalid("destination", "`destination` is not a string".into())),
    };
    let dest: serde_json::Value =
        serde_json::from_str(raw).map_err(|_| invalid("destination", "`destination` is not JSON".into()))?;
    let member = |name: &str| dest.get(name).and_then(|v| v.as_str()).map(str::to_string);
    let host =
        member("host").ok_or_else(|| invalid("destination", "`destination.host` is absent or not a string".into()))?;
    let port_s =
        member("port").ok_or_else(|| invalid("destination", "`destination.port` is absent or not a string".into()))?;
    let tls =
        member("tls").ok_or_else(|| invalid("destination", "`destination.tls` is absent or not a string".into()))?;
    if tls != "required" {
        return Err(invalid(
            "destination-tls",
            format!(
                "`destination.tls` is {tls:?}, and MUST be \"required\" — everywhere, with \
                     no connector-side exception"
            ),
        ));
    }
    if port_s.parse::<u16>().ok().filter(|p| *p > 0).is_none() {
        return Err(invalid(
            "destination-port",
            format!("`destination.port` {port_s:?} is not a decimal string in 1-65535"),
        ));
    }
    let host_l = host.to_ascii_lowercase();
    if is_address_spelling(&host_l) {
        return Err(invalid(
            "destination-ip-literal",
            format!(
                "`destination.host` {host:?} is an address literal; v1 admits a DNS name only \
                 — the operator allowlist is the one place an address may be spelled"
            ),
        ));
    }
    if !is_dns_name(&host_l) {
        return Err(invalid(
            "destination-host",
            format!(
                "`destination.host` {host:?} is not a DNS name (a scheme, path, port, or \
                     empty label is refused)"
            ),
        ));
    }
    Ok(Destination {
        host: host_l,
        // Checked above; the parse cannot fail here.
        port: port_s.parse::<u16>().unwrap_or_default(),
    })
}

/// Everything the host reads out of a connector record (D1), validated.
#[derive(Debug)]
struct ConnectorRecord {
    destination: Destination,
    limits: EffectiveLimits,
    secret_refs: Vec<String>,
    splice: Splice,
}

/// D1: `splice` is `{"headers": {"<lowercase-name>": "<template>"}, "body":
/// {"<json-pointer>": "<template>"}}`, parsed into the ordered [`Splice`] the
/// splicer walks. Shape only — which references a template may name is D4.1's
/// business (checked by the caller against `secretRefs`), and the substitution
/// itself happens only in the send path, after every refusal.
fn parse_splice(raw: &str) -> Result<Splice, String> {
    let v: serde_json::Value = serde_json::from_str(raw).map_err(|_| "`splice` is not JSON".to_string())?;
    let obj = v.as_object().ok_or_else(|| "`splice` is not a JSON object".to_string())?;
    for key in obj.keys() {
        if !matches!(key.as_str(), "headers" | "body") {
            return Err(format!("`splice.{key}` is neither `headers` nor `body`"));
        }
    }
    let mut out = Splice::default();
    if let Some(headers) = obj.get("headers") {
        let map = headers.as_object().ok_or_else(|| "`splice.headers` is not a JSON object".to_string())?;
        for (name, template) in map {
            if name.is_empty()
                || name != &name.to_ascii_lowercase()
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Err(format!("`splice.headers` name {name:?} is not a lowercase header name"));
            }
            if is_reserved_budget_header(name) {
                return Err(format!(
                    "`splice.headers` name {name:?} is reserved for an extension this host does not offer"
                ));
            }
            let t = template.as_str().ok_or_else(|| format!("`splice.headers.{name}` is not a string template"))?;
            out.headers.push((name.clone(), t.to_string()));
        }
    }
    if let Some(body) = obj.get("body") {
        let map = body.as_object().ok_or_else(|| "`splice.body` is not a JSON object".to_string())?;
        for (pointer, template) in map {
            if !pointer.starts_with('/') {
                return Err(format!("`splice.body` key {pointer:?} is not an RFC 6901 JSON pointer"));
            }
            let t = template.as_str().ok_or_else(|| format!("`splice.body.{pointer}` is not a string template"))?;
            out.body.push((pointer.clone(), t.to_string()));
        }
    }
    Ok(out)
}

/// D4's placeholder grammar, `\$\{secret:([^}]+)\}`, scanned over ONE
/// owner-written template. Returns the captured reference paths in order.
/// An unterminated `${secret:` is an error rather than literal text: a template
/// the owner meant as a splice must never be sent as-is with the marker still in
/// it (the D4.4 reasoning, from the owner's side).
fn placeholders(template: &str) -> Result<Vec<&str>, String> {
    let mut out = Vec::new();
    let mut rest = template;
    while let Some(at) = rest.find("${secret:") {
        let after = &rest[at + "${secret:".len()..];
        let close = after.find('}').ok_or_else(|| "a `${secret:` placeholder is not closed with `}`".to_string())?;
        let path = &after[..close];
        if path.is_empty() {
            return Err("a `${secret:}` placeholder names no reference".to_string());
        }
        out.push(path);
        rest = &after[close + 1..];
    }
    Ok(out)
}

/// A2's examination of caller-supplied data. Returns WHERE the marker was found
/// (for the refusal detail), never what surrounded it.
fn caller_data_placeholder(req: &MediatedRequest) -> Option<&'static str> {
    let has = |b: &[u8]| b.windows(PLACEHOLDER_MARKER.len()).any(|w| w == PLACEHOLDER_MARKER);
    // The request target is caller-supplied data too. A2 names "headers and
    // body" because those are the fields D2's struct annotates, but the rule is
    // about caller data, and the request line is the field D9 audits VERBATIM —
    // a marker surviving there would be written into the audit record and read
    // by the next reviewer as something the host had spliced. It carries no
    // splice slots at all (D4.4), so the scan can only ever refuse here.
    if has(req.path_and_query.as_bytes()) {
        return Some("the request target");
    }
    if req.headers.iter().any(|(n, v)| has(n.as_bytes()) || has(v.as_bytes())) {
        return Some("headers");
    }
    if has(&req.body) {
        return Some("the body");
    }
    None
}

/// Is `p` an object path the host will address: non-empty, `/`-separated,
/// every segment non-empty and neither `.` nor `..`, and free of the characters
/// that would make it something other than one object path (a verb separator, a
/// query/fragment, a percent-escape, a backslash, or any control character)?
pub(crate) fn valid_object_path(p: &str) -> bool {
    if p.is_empty() || p.len() > crate::wasm_exec::MAX_OBJECT_PATH_BYTES || p.starts_with('/') || p.ends_with('/') {
        return false;
    }
    if p.bytes().any(|b| !(0x21..=0x7e).contains(&b) || matches!(b, b':' | b'?' | b'#' | b'%' | b'\\')) {
        return false;
    }
    p.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// OQ5's positional prefix match: `path` lies under `pattern` when every one of
/// `pattern`'s segments matches the corresponding leading segment of `path` —
/// a segment of `*` or `{...}` matching any single non-empty segment, every
/// other matching literally — AND `path` has at least one segment more, so the
/// prefix itself is never a connector.
fn path_under_prefix_pattern(pattern: &str, path: &str) -> bool {
    let pat: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let seg: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if pat.is_empty() || seg.len() <= pat.len() {
        return false;
    }
    pat.iter()
        .zip(seg.iter())
        .all(|(p, s)| *p == "*" || (p.len() > 2 && p.starts_with('{') && p.ends_with('}')) || p == s)
}

/// Split a request target into its path (returned) and query, refusing anything
/// ambiguous. The request line carries no splice slots and is audited verbatim
/// (D4.4), so it must mean exactly one thing.
fn request_path(target: &str) -> Result<&str, String> {
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };
    request_path_ok(path)?;
    if let Some(q) = query {
        if q.bytes().any(|b| !(0x21..=0x7e).contains(&b) || b == b'#' || b == b'\\') {
            return Err("the query carries a control character, whitespace, '#', or a backslash".into());
        }
        // A malformed escape in the query is refused for the same reason as in
        // the path — but `%25` is legitimate there (an encoded percent in a
        // parameter value is ordinary), so only well-formedness is required.
        well_formed_escapes(q)?;
    }
    Ok(path)
}

/// Every `%` in `s` introduces exactly two hex digits. A bare or truncated `%`
/// is refused rather than passed to an upstream that may decode it differently
/// than this host reads it (fix round 1, I4).
fn well_formed_escapes(s: &str) -> Result<(), String> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let ok = i + 2 < b.len() && b[i + 1].is_ascii_hexdigit() && b[i + 2].is_ascii_hexdigit();
            if !ok {
                return Err("it carries a '%' that does not introduce two hex digits".into());
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    Ok(())
}

/// The path half of [`request_path`], also used to validate each
/// `pathPrefixes` entry so a prefix and a target can never be judged by
/// different rules.
fn request_path_ok(path: &str) -> Result<(), String> {
    if !path.starts_with('/') {
        return Err("it does not begin with '/'".into());
    }
    if path.bytes().any(|b| !(0x21..=0x7e).contains(&b)) {
        return Err("it carries a control character or whitespace".into());
    }
    // A backslash is a segment separator to enough upstreams (and filesystems
    // behind them) to be one here: `\..\..` walked straight out of a
    // `pathPrefixes` containment that only looked for `/..` (fix round 1, I4).
    // `valid_object_path` refuses it for the same reason, so the two path
    // vocabularies agree.
    if path.contains('\\') {
        return Err("it carries a backslash".into());
    }
    well_formed_escapes(path)?;
    // Percent-encoded `.` and `/` are refused OUTRIGHT rather than decoded: a
    // decoder here would be a second, divergent implementation of the segment
    // rules below, and every traversal these could express is expressible
    // literally by an honest caller. `%25` — the encoded percent, i.e. the first
    // byte of every DOUBLE-encoded escape — is refused with them: one decode by
    // an upstream turns `%252e` back into `%2e`, and this host must not be the
    // one that could not see it.
    let lower = path.to_ascii_lowercase();
    if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%25") {
        return Err("it carries a percent-encoded '.', '/', or '%'".into());
    }
    // `/` alone has no segments and is a legitimate target.
    if path == "/" {
        return Ok(());
    }
    for seg in path.trim_start_matches('/').split('/') {
        if seg.is_empty() {
            return Err("it has an empty segment".into());
        }
        if seg == "." || seg == ".." {
            return Err("it has a '.' or '..' segment".into());
        }
    }
    Ok(())
}

/// Segment-boundary containment for URL paths: `path` is under `prefix` when it
/// equals it or continues it at a `/`. A byte `starts_with` would let `/v1/x`
/// admit `/v1/xyz` — the ADR-0092 M4 lesson, in the other address space.
fn url_path_under(path: &str, prefix: &str) -> bool {
    let prefix = prefix.strip_suffix('/').unwrap_or(prefix);
    if prefix.is_empty() {
        return true;
    }
    path == prefix || path.starts_with(&format!("{prefix}/"))
}

/// OQ5's creating-write rule (ADR-0094 D1 rule 1): an object
/// **created** under the declared connector prefix must be born governed — its
/// creating write carries its own `$policy`, whose `write` and `delete` are each
/// exactly `["owner"]` (D1 rule 3, read literally per A3).
///
/// `Some(err)` refuses the write. `None` — the answer for every host that never
/// set `RESTACT_EGRESS_ALLOW`, for every path outside the prefix, and for every
/// write that is not a creation — leaves the data plane byte-identical to before
/// this ADR.
///
/// The predicate is **positional, not structural**: the host still cannot tell a
/// connector from any other object by its members (D1 rule 1's own reason for
/// biting at call time). What the prefix supplies is a place whose occupants must
/// be born governed. The call-time refusals of D1 rules 1 and 3 are retained
/// unchanged — this only removes the window in which an ungoverned connector
/// object sits inheritable-readable under a governing anchor until something
/// first calls through it.
///
/// `incoming_policy` is the `$policy` the creating write itself carries, already
/// canonicalized by the data plane (so this never re-parses caller JSON in a
/// second, divergent way).
pub(crate) fn connector_birth_refusal(
    connector_prefix: Option<&str>,
    object_path: &str,
    creating: bool,
    incoming_policy: Option<&str>,
) -> Option<EgressError> {
    let prefix = connector_prefix?;
    if !creating || !path_under_prefix_pattern(prefix, object_path) {
        return None;
    }
    let refuse = |why: &str| {
        Some(EgressError::new(
            CONNECTOR_BIRTH_UNGOVERNED,
            format!(
                "{object_path:?} is created under the declared connector prefix {prefix:?} \
                 (RESTACT_EGRESS_CONNECTOR_PREFIX), so it must be born governed: {why}. A \
                 connector is a capability — holding `read` on one means the host will splice \
                 its owner's credential on my behalf — and a capability is never inherited by \
                 accident; rule born-governed"
            ),
        ))
    };
    let Some(raw) = incoming_policy else {
        return refuse("the creating write carries no `$policy` of its own");
    };
    let Ok(rec) = serde_json::from_str::<ObjectPolicyRecord>(raw) else {
        return refuse("its `$policy` does not parse");
    };
    if !is_owner_only(&rec.write) || !is_owner_only(&rec.delete) {
        return refuse("its `$policy` must carry `write` and `delete` lists that are each exactly [\"owner\"]");
    }
    None
}

/// D1 rule 3 as A3 reads it: LITERALLY the single matcher `owner`. Every other
/// list refuses — one that names the owner by a different matcher
/// (`sub:<subject>`), one that adds anything beside it, and one that omits the
/// dimension (leaving the host's own default, which is not a list anyone wrote).
fn is_owner_only(list: &[String]) -> bool {
    list.len() == 1 && list[0] == "owner"
}

/// The outbound call itself (D5 + D6): allowlist, resolve-once/verify-all/
/// pin-one, TLS with verification on, redirects refused, and the bounded,
/// allowlisted response.
///
/// This is the ONLY function in this crate that opens a socket, and every rule
/// that can refuse has already run: the principal is authenticated and
/// non-sub-token, the connector is governed and readable, its record is valid,
/// the caller's data carries no placeholder, and every declared secret is
/// resolved and spliced.
pub(crate) fn send(
    cfg: &EgressConfig,
    prepared: &Prepared,
    spliced: &SplicedRequest,
) -> Result<MediatedResponse, EgressError> {
    #[cfg(test)]
    tests::note_send_attempt(spliced);
    // A test seam for the RAII proof below: the in-flight permit must be
    // released even when the send unwinds, which is only observable if a send
    // can be made to unwind.
    #[cfg(test)]
    tests::panic_if_armed();
    let dest = &prepared.destination;
    let bytes_out = spliced.body.len() as u64;
    // D6: the request bound, checked BEFORE a socket exists so an oversized body
    // costs a refusal, not a connection.
    if bytes_out > prepared.limits.max_request_bytes {
        return Err(EgressError::new(
            EGRESS_BOUNDS_EXCEEDED,
            format!(
                "the request body is {bytes_out} bytes; this connector's limit is {} \
                 (RESTACT_EGRESS_MAX_REQUEST_BYTES clamps it); rule max-request-bytes",
                prepared.limits.max_request_bytes
            ),
        ));
    }
    // D6: the header caps, host constants that a connector cannot raise. Also
    // before a socket exists: a caller that piles on headers pays a refusal,
    // not a connection. Counted over what will actually be FRAMED (the
    // host-owned framing headers are dropped below, so they are not counted).
    let framed: Vec<&(String, zeroize::Zeroizing<String>)> =
        spliced.headers.iter().filter(|(n, _)| !is_host_owned_header(n) && !is_reserved_budget_header(n)).collect();
    if framed.len() > cfg.ceilings.max_request_headers {
        return Err(EgressError::new(
            EGRESS_BOUNDS_EXCEEDED,
            format!(
                "the request carries {} headers; this host's limit is {} \
                 (RESTACT_EGRESS_MAX_REQUEST_HEADERS); rule max-request-headers",
                framed.len(),
                cfg.ceilings.max_request_headers
            ),
        ));
    }
    // `name: value\r\n` — the bytes this host will put on the wire.
    let header_bytes: u64 = framed.iter().map(|(n, v)| (n.len() + v.len() + 4) as u64).sum();
    if header_bytes > cfg.ceilings.max_request_header_bytes {
        return Err(EgressError::new(
            EGRESS_BOUNDS_EXCEEDED,
            format!(
                "the request's headers are {header_bytes} bytes; this host's limit is {} \
                 (RESTACT_EGRESS_MAX_REQUEST_HEADER_BYTES); rule max-request-header-bytes",
                cfg.ceilings.max_request_header_bytes
            ),
        ));
    }
    // D5.1: the operator allowlist is the reach ceiling. The connector is the
    // owner's choice within it; the principal's `read` is the grant. Matched on
    // the DECLARED name, never on a resolved address — an address is not a
    // destination anyone declared.
    let entry = cfg.allow.iter().find(|e| e.matches(dest)).ok_or_else(|| {
        EgressError::new(
            EGRESS_NOT_ALLOWED,
            format!("the destination {} is not in RESTACT_EGRESS_ALLOW; rule egress-not-allowed", dest.authority()),
        )
    })?;
    // D5.5: the ONLY path by which a non-public destination is ever reachable,
    // and never the default. The transport downgrade is a property of operator
    // configuration — the connector's own `destination.tls` stays the literal
    // `"required"` D1 demands, so no connector anywhere can ASK for this.
    let loopback_ok = entry.loopback && cfg.allow_loopback;
    // D5.2: resolve ONCE, verify EVERY address, pin exactly one. "Any address
    // blocked ⇒ refuse" rather than "pick a good one" is deliberate: a name that
    // resolves partly into a private range is itself the signal.
    let addrs = resolve_addresses(dest).map_err(|why| {
        EgressError::new(EGRESS_UPSTREAM_ERROR, format!("{} did not resolve: {why}; rule dns", dest.authority()))
    })?;
    if addrs.is_empty() {
        return Err(EgressError::new(
            EGRESS_UPSTREAM_ERROR,
            format!("{} resolved to no addresses; rule dns", dest.authority()),
        ));
    }
    // The pin: the connection goes to exactly ONE verified address, and the
    // agent's resolver returns only it — so there is no second lookup at connect
    // time and therefore no DNS-rebinding window.
    let pinned = verify_and_pin(&addrs, loopback_ok).map_err(|range| {
        EgressError::new(
            EGRESS_BLOCKED_ADDRESS,
            format!(
                "{} resolves to a {range} address; EVERY resolved address must be public — a \
                 name that resolves partly into a private range is itself the signal, so one bad \
                 record refuses the call rather than picking a good one; rule blocked-address",
                dest.authority()
            ),
        )
    })?;
    let timeout = std::time::Duration::from_millis(prepared.limits.timeout_ms.max(1));
    let agent: ureq::Agent = ureq::Agent::with_parts(
        crate::ureq_tls::agent_config()
            // D5.4: never follow a redirect. A `3xx` breaks out as the response and
            // is turned into a refusal below.
            .max_redirects(0)
            // An upstream 4xx/5xx is a RESPONSE, not an error (D9): ureq 3 would
            // otherwise turn it into `Error::StatusCode`.
            .http_status_as_error(false)
            // ureq 3 reads `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` by default (ureq 2
            // never did). A proxy would also bypass the pinned address below.
            .proxy(None)
            .timeout_connect(Some(connect_timeout(timeout)))
            // The overall deadline: connect + TLS + full body (D6). It bounds every
            // read, so a slow-drip response cannot outlast it.
            .timeout_global(Some(timeout))
            .build(),
        ureq::unversioned::transport::DefaultConnector::new(),
        PinnedResolver(pinned),
    );
    // The URL carries the DECLARED name, so TLS SNI and certificate verification
    // (on by default; no option disables it) are both against that name, while
    // the resolver above sends the bytes to the pinned address. `Host` follows
    // the URL for the same reason.
    // D5.5: the transport downgrade applies to an acknowledged loopback entry
    // and nothing else. (In tests, `force_tls_for_test` keeps TLS on so
    // certificate verification can be observed against an origin the test owns;
    // the field does not exist in a release build.)
    #[cfg(test)]
    let plain_transport = loopback_ok && !cfg.force_tls_for_test;
    #[cfg(not(test))]
    let plain_transport = loopback_ok;
    let scheme = if plain_transport { "http" } else { "https" };
    let target = format!("{scheme}://{}:{}{}", dest.host, dest.port, spliced.path_and_query);
    let upstream_bad_request = |what: &str| {
        EgressError::new(
            EGRESS_UPSTREAM_ERROR,
            format!("the call to {} failed: {what}; rule upstream", dest.authority()),
        )
    };
    // Dial the `url::Url` serialization: ureq 3 sends `http::Uri` bytes verbatim,
    // and the two parsers differ on which path/query bytes they percent-encode
    // (restact#502). The destination is not at stake (the resolver is pinned).
    let url = url::Url::parse(&target).map_err(|_| upstream_bad_request("InvalidUrl"))?;
    let mut request = ureq::http::Request::builder().method(spliced.method.as_str()).uri(url.as_str());
    for (name, value) in &spliced.headers {
        // D6: the host owns the framing headers; a caller may not set them.
        if is_host_owned_header(name) || is_reserved_budget_header(name) {
            continue;
        }
        match (ureq::http::HeaderName::from_bytes(name.as_bytes()), ureq::http::HeaderValue::from_str(value)) {
            // ureq 2 accepted visible ASCII (plus tab) only.
            (Ok(n), Ok(v)) if value.bytes().all(|b| b == b'\t' || (0x20..0x7f).contains(&b)) => {
                if let Some(h) = request.headers_mut() {
                    // ureq 2 appended repeated `x-*` headers and replaced any other name.
                    if name.starts_with("x-") {
                        h.append(n, v);
                    } else {
                        h.insert(n, v);
                    }
                }
            }
            _ => return Err(upstream_bad_request("BadHeader")),
        }
    }
    let started = std::time::Instant::now();
    // From here on the call has spent something, so every return carries what it
    // spent (D6): a refusal that reported zeros made a slow origin and an
    // oversized request invisible to both the audit and the quota.
    let spent = |started: std::time::Instant| EgressMetering {
        bytes_out,
        bytes_in: 0,
        wall_ms: started.elapsed().as_millis() as u64,
    };
    // An empty body runs as `()`: ureq 3 would add `content-length: 0` to a
    // `&[]` body, which a GET/HEAD/DELETE must not carry (RFC 9110 8.6).
    let outcome = if spliced.body.is_empty() {
        match request.body(()) {
            Ok(r) => agent.run(r),
            Err(_) => return Err(upstream_bad_request("BadHeader")),
        }
    } else {
        match request.body(spliced.body.as_slice()) {
            Ok(r) => agent.run(r),
            Err(_) => return Err(upstream_bad_request("BadHeader")),
        }
    };
    // An upstream 4xx/5xx is a RESPONSE, not an error (D9): `http_status_as_error`
    // is off on the agent, so 4xx/5xx and 3xx alike arrive as `Ok` and are judged
    // below. A 3xx is the one status that is a refusal.
    let mut response = match outcome {
        Ok(r) => r,
        Err(e) => {
            // Connect / TLS / timeout. The message is ureq's own and names the
            // destination, never a header or a body byte.
            return Err(EgressError::new(
                EGRESS_UPSTREAM_ERROR,
                format!("the call to {} failed: {}; rule upstream", dest.authority(), upstream_reason(&e)),
            )
            .with_metering(spent(started)));
        }
    };
    let status = response.status().as_u16();
    // D5.4: a redirect is a destination the owner never declared. Returned as a
    // REFUSAL, never as a response and never followed — following one would
    // re-open every rule above against a target the owner never chose.
    if (300..400).contains(&status) {
        // The Location HOST is named, never the full URL: a redirect target can
        // carry a credential in its query (D4.4's reasoning, from the response
        // side).
        let location_host = response
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .and_then(url_host)
            .unwrap_or_else(|| "<none>".to_string());
        return Err(EgressError::new(
            EGRESS_REDIRECT_REFUSED,
            format!(
                "the upstream answered {status} redirecting to host {location_host}; a redirect \
                 is a destination the owner never declared, so it is refused and never followed; \
                 rule redirect-refused"
            ),
        )
        .with_metering(spent(started)));
    }
    // D6: the response header allowlist — a fixed set, never `set-cookie`, never
    // auth echoes. No provider-usage header is in it.
    let headers: Vec<(String, String)> = response
        .headers()
        .keys()
        .map(|n| n.as_str().to_ascii_lowercase())
        .filter(|n| RESPONSE_HEADER_ALLOWLIST.contains(&n.as_str()))
        .filter_map(|n| {
            response.headers().get(n.as_str()).and_then(|v| v.to_str().ok()).map(|v| (n.clone(), v.to_string()))
        })
        .collect();
    // D6: read up to the cap and then CUT, with `truncated: true` — never
    // silently complete. One extra byte is read to detect the overflow.
    let cap = prepared.limits.max_response_bytes;
    let (body, truncated) = read_bounded(response.body_mut().as_reader(), cap).map_err(|e| {
        EgressError::new(
            EGRESS_UPSTREAM_ERROR,
            format!("reading the response from {} failed: {e}; rule upstream", dest.authority()),
        )
        .with_metering(spent(started))
    })?;
    // D6: the wall clock covers connect + TLS + the FULL body — captured here,
    // after the read, not when the headers arrived (a slow-drip body was
    // otherwise metered as taking no time at all).
    let wall_ms = started.elapsed().as_millis() as u64;
    let bytes_in = body.len() as u64;
    Ok(MediatedResponse { status, headers, body, truncated, metering: EgressMetering { bytes_out, bytes_in, wall_ms } })
}

/// A fraction of the call budget, so connect + read + write cannot each spend
/// the whole of it and stack up to a multiple. A quarter, capped at 5s (the
/// `oidc.rs` connect posture) and never zero.
fn connect_timeout(budget: std::time::Duration) -> std::time::Duration {
    (budget / 4).min(std::time::Duration::from_secs(5)).max(std::time::Duration::from_millis(1))
}

/// D6's bounded response read: at most `cap` bytes are KEPT, and at most
/// `cap + 1` are ever read — the one extra byte is how truncation is detected
/// without reading the rest. Returns `(body, truncated)`; a truncated body is
/// CUT, never silently completed.
///
/// The bound is on the READ, not just on what is kept: an upstream that
/// declares a 4 GiB body must not be able to make this host allocate it. That
/// distinction is invisible in the returned value, which is why it is a
/// separate function with its own test rather than an inline `take`.
fn read_bounded<R: std::io::Read>(reader: R, cap: u64) -> std::io::Result<(Vec<u8>, bool)> {
    use std::io::Read as _;
    let mut body = Vec::new();
    reader.take(cap.saturating_add(1)).read_to_end(&mut body)?;
    let truncated = body.len() as u64 > cap;
    if truncated {
        body.truncate(cap as usize);
    }
    Ok((body, truncated))
}

/// D6's fixed response-header allowlist. Never `set-cookie`, never
/// `authorization`/`www-authenticate` echoes, never hop-by-hop headers.
/// `mcp-session-id` (ADR-0094 egress follow-up fix (1)) is here so a
/// stateless MCP-over-HTTP embedder proxy built on this surface can SEE a
/// session-bearing answer in order to refuse it — the host holds no
/// session state itself, and a caller cannot refuse on a header it never
/// received.
const RESPONSE_HEADER_ALLOWLIST: [&str; 5] =
    ["content-type", "content-length", "retry-after", "x-request-id", "mcp-session-id"];

/// Headers the HOST sets (D6): a caller may not frame the request.
fn is_host_owned_header(name: &str) -> bool {
    matches!(name, "host" | "content-length" | "transfer-encoding" | "connection" | "upgrade")
}

/// Whether this server reads the caller's identity from the header `name`, unsigned. A call may reach
/// this server itself, from an address it trusts, and would then arrive as whoever the header names.
/// The OIDC header is not one of them: its token is verified.
fn is_identity_header(state: &AppState, name: &str) -> bool {
    crate::http_verb::identity_headers(&state.trusted_headers, None)
        .iter()
        .any(|h| h.name.trim().eq_ignore_ascii_case(name.trim()))
}

/// The composition-budget fields the protocol reserves for an extension that defines calls between
/// servers: this host sends none of them, whatever case a handler spells the name in.
fn is_reserved_budget_header(name: &str) -> bool {
    ["restact-hop-limit", "restact-budget", "restact-deadline"].iter().any(|r| name.eq_ignore_ascii_case(r))
}

/// The reason a ureq failure happened, without its URL (which could carry a
/// caller-supplied query). Never the response body.
fn upstream_reason(e: &ureq::Error) -> String {
    match e {
        ureq::Error::StatusCode(s) => format!("status {s}"),
        // A refused connect and a failed TLS handshake keep ureq 2's label (the TLS
        // cause is deliberately not distinguished).
        ureq::Error::Io(io)
            if matches!(io.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::InvalidData) =>
        {
            "ConnectionFailed".to_string()
        }
        ureq::Error::Timeout(ureq::Timeout::Connect) | ureq::Error::Tls(_) | ureq::Error::Rustls(_) => {
            "ConnectionFailed".to_string()
        }
        ureq::Error::Io(_) | ureq::Error::Timeout(_) => "connection or timeout".to_string(),
        ureq::Error::ConnectionFailed => "ConnectionFailed".to_string(),
        ureq::Error::HostNotFound => "Dns".to_string(),
        ureq::Error::Protocol(_) => "BadStatus".to_string(),
        ureq::Error::Http(_) => "BadHeader".to_string(),
        // Everything else is a fixed label: a variant's own text (`BadUri`) can carry the URL.
        _ => "HTTP".to_string(),
    }
}

/// The agent's resolver: it returns the ONE verified address, whatever the name,
/// so there is no second lookup at connect time (D5.2) and no rebinding window.
#[derive(Debug)]
struct PinnedResolver(std::net::SocketAddr);

impl ureq::unversioned::resolver::Resolver for PinnedResolver {
    fn resolve(
        &self,
        _uri: &ureq::http::Uri,
        _config: &ureq::config::Config,
        _timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let mut out = self.empty();
        out.push(self.0);
        Ok(out)
    }
}

/// The host part of a `Location` value, or `None` when it is relative or
/// unparseable. Deliberately not the path or query.
fn url_host(location: &str) -> Option<String> {
    let after_scheme = location.split_once("://")?.1;
    let authority = after_scheme.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    (!host.is_empty()).then(|| host.to_string())
}

/// D5.2's resolve step: every A/AAAA record for the declared name, once.
fn resolve_addresses(dest: &Destination) -> Result<Vec<std::net::SocketAddr>, String> {
    // Counted (and, in tests only, overridable) so the "resolve ONCE" half of
    // D5.2 is observable: a resolver hook that re-resolved at connect time would
    // show up here as a second call.
    #[cfg(test)]
    if let Some(over) = tests::resolver_override(dest) {
        return Ok(over);
    }
    use std::net::ToSocketAddrs;
    (dest.host.as_str(), dest.port).to_socket_addrs().map(|it| it.collect()).map_err(|e| e.kind().to_string())
}

/// D5.2's verify-all-then-pin-one step: every resolved address must be public,
/// and the connection goes to exactly one of them. `Err(range)` names the range
/// that refused. "Any address blocked ⇒ refuse" rather than "pick a good one"
/// is deliberate (D5.2): a name that resolves partly into a private range is
/// itself the signal.
fn verify_and_pin(addrs: &[std::net::SocketAddr], loopback_ok: bool) -> Result<std::net::SocketAddr, &'static str> {
    for addr in addrs {
        if let Some(range) = blocked_range(&addr.ip(), loopback_ok) {
            return Err(range);
        }
    }
    addrs.first().copied().ok_or("unresolved")
}

/// D5.2's verification step: `Some(range-name)` when `ip` is in a range no
/// mediated call may reach. `loopback_ok` admits loopback ONLY — the D5.5
/// acknowledgement's exemption covers exactly that, never the private,
/// link-local, or metadata ranges.
fn blocked_range(ip: &std::net::IpAddr, loopback_ok: bool) -> Option<&'static str> {
    use std::net::IpAddr;
    // The cloud-metadata addresses, named explicitly because they are the
    // single most valuable SSRF target and are otherwise "link-local".
    if ip.to_string() == "169.254.169.254" || ip.to_string() == "fd00:ec2::254" {
        return Some("cloud-metadata");
    }
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_loopback() {
                return (!loopback_ok).then_some("loopback");
            }
            if v4.is_private() {
                return Some("private");
            }
            if v4.is_link_local() {
                return Some("link-local");
            }
            if v4.is_multicast() {
                return Some("multicast");
            }
            if v4.is_unspecified() {
                return Some("unspecified");
            }
            if v4.is_broadcast() {
                return Some("broadcast");
            }
            let o = v4.octets();
            // 100.64.0.0/10 — CGNAT shared address space (RFC 6598).
            if o[0] == 100 && (64..128).contains(&o[1]) {
                return Some("shared-address-space");
            }
            // 192.0.0.0/24 — IETF protocol assignments (RFC 6890), which the
            // comment above used to claim was handled and was not.
            if o[0] == 192 && o[1] == 0 && o[2] == 0 {
                return Some("protocol-assignments");
            }
            // 198.18.0.0/15 — benchmarking (RFC 2544): routed inside some
            // networks, never a public destination.
            if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
                return Some("benchmarking");
            }
            // 240.0.0.0/4 — reserved (RFC 1112), including 255.255.255.255,
            // which `is_broadcast` above already caught.
            if o[0] >= 240 {
                return Some("reserved");
            }
            // Deliberately NOT special-cased: 6to4 (2002::/16) and NAT64
            // (64:ff9b::/96) embed a v4 address a resolver could point anywhere.
            // Blocking them by prefix would be a guess about what the embedded
            // address is; the operator allowlist is the ceiling that governs
            // them, and a later change can unwrap them the way IPv4-mapped is
            // unwrapped below.
            None
        }
        IpAddr::V6(v6) => {
            // An IPv4-mapped address is the v4 rules in a v6 costume — the
            // classic bypass, so it is unwrapped rather than judged as v6.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return blocked_range(&IpAddr::V4(v4), loopback_ok);
            }
            if v6.is_loopback() {
                return (!loopback_ok).then_some("loopback");
            }
            if v6.is_multicast() {
                return Some("multicast");
            }
            if v6.is_unspecified() {
                return Some("unspecified");
            }
            let seg = v6.segments();
            // fc00::/7 — unique-local.
            if (seg[0] & 0xfe00) == 0xfc00 {
                return Some("unique-local");
            }
            // fe80::/10 — link-local.
            if (seg[0] & 0xffc0) == 0xfe80 {
                return Some("link-local");
            }
            None
        }
    }
}

/// A validated, authorized call, ready for the outbound seam.
#[derive(Debug)]
pub(crate) struct Prepared {
    /// The connector's object path, for the audit record (D9) and for D4.1's
    /// two-sided check (the reference must name THIS connector back).
    pub(crate) connector: String,
    /// Where the owner declared this connector points (D1). The one name SNI,
    /// the `Host` header, and the certificate are all checked against (D5.3).
    pub(crate) destination: Destination,
    /// The bounds this call runs under (D6), already clamped to the host
    /// ceilings.
    pub(crate) limits: EffectiveLimits,
    /// The connector's declared secret set (D1), with its wiring already
    /// validated: every entry is referenced by at least one template, and every
    /// template's placeholders name an entry.
    pub(crate) secret_refs: Vec<String>,
    /// The owner-written splice templates: the only two substitution sites.
    /// ADR-0095's typed `llm` connector carries NO `splice` at all (D2) — its
    /// `Prepared` sets this to [`Splice::default`], which `send()` never reads
    /// anyway (only `splice_request_inner`'s template substitution does).
    pub(crate) splice: Splice,
    /// The principal the call runs as — carried so D4.3's `read` check on each
    /// secret reference is made against the SAME principal every gate above
    /// used, never re-derived.
    pub(crate) principal: Principal,
}

/// The per-thread resolver pin, for the llm tests' listeners (restact#888).
#[cfg(test)]
pub(crate) use tests::set_resolver_override;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::SubScope;
    use crate::store::{MemStore, Store};
    use crate::tests::fault_store_tests::FaultStore;
    use crate::tests::test_support::TlsListener;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Every refusal test asserts the outbound seam was NOT reached: `send` is
    // the ONLY place an outbound request could ever originate, and it bumps
    // this counter before doing anything else.
    //
    // THREAD-LOCAL, deliberately: `dispatch` calls `send` on its own thread, and
    // a process-global counter made the assertion flaky-and-meaningless — a
    // sibling test reaching the seam in parallel could bump it between one
    // test's before and after readings (observed: two failures under
    // `cargo test egress::`, green under the full suite, which is the worst
    // possible failure mode). `reached_the_seam` below is the negative control
    // that keeps this from passing vacuously.
    thread_local! {
        static SEND_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        /// The LAST request handed to the seam, as plain bytes — the only place
        /// in the test suite that looks at spliced material, so a test can prove
        /// the substitution actually happened (and, in part 4's fixture, that
        /// nothing else ever sees it).
        static LAST_SENT: std::cell::RefCell<Option<SentRequest>> =
            const { std::cell::RefCell::new(None) };
    }
    /// What the seam received, as plain bytes: (headers, body).
    type SentRequest = (Vec<(String, String)>, Vec<u8>);

    pub(super) fn note_send_attempt(spliced: &SplicedRequest) {
        SEND_ATTEMPTS.with(|c| c.set(c.get() + 1));
        let headers = spliced.headers.iter().map(|(n, v)| (n.clone(), v.to_string())).collect();
        LAST_SENT.with(|c| *c.borrow_mut() = Some((headers, spliced.body.to_vec())));
    }
    fn sends() -> usize {
        SEND_ATTEMPTS.with(|c| c.get())
    }

    // R2 (fix round 3): thread-local like the send counter, for the same
    // reason — a process-global counter would see a parallel sibling test's
    // audit calls too.
    thread_local! {
        static AUDIT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    pub(super) fn note_audit_call() {
        AUDIT_CALLS.with(|c| c.set(c.get() + 1));
    }
    fn audits() -> usize {
        AUDIT_CALLS.with(|c| c.get())
    }

    // The D5.2 resolver hook, thread-local like the send counter so parallel
    // tests cannot see each other's override or count.
    thread_local! {
        static RESOLVER_OVERRIDE: std::cell::RefCell<Option<Vec<std::net::SocketAddr>>> =
            const { std::cell::RefCell::new(None) };
        static RESOLVE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    /// Every resolve goes through here, so "exactly one lookup per call" is a
    /// number a test can read. Without an override, `localhost` on a test listener's port is that
    /// listener's own address: a real lookup may list the other address family first.
    pub(super) fn resolver_override(dest: &Destination) -> Option<Vec<std::net::SocketAddr>> {
        RESOLVE_CALLS.with(|c| c.set(c.get() + 1));
        RESOLVER_OVERRIDE.with(|c| c.borrow().clone()).or_else(|| {
            let port = (dest.host == "localhost").then_some(dest.port)?;
            crate::tests::test_support::listener_on_port(port).map(|addr| vec![addr])
        })
    }
    pub(crate) fn set_resolver_override(addrs: Vec<std::net::SocketAddr>) {
        RESOLVER_OVERRIDE.with(|c| *c.borrow_mut() = Some(addrs));
    }
    fn clear_resolver_override() {
        RESOLVER_OVERRIDE.with(|c| *c.borrow_mut() = None);
    }
    fn resolve_calls() -> usize {
        RESOLVE_CALLS.with(|c| c.get())
    }

    thread_local! {
        static PANIC_IN_SEND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    pub(super) fn panic_if_armed() {
        if PANIC_IN_SEND.with(|c| c.replace(false)) {
            panic!("armed send panic (test seam)");
        }
    }
    fn arm_send_panic() {
        PANIC_IN_SEND.with(|c| c.set(true));
    }
    /// The headers + body the seam last received on THIS thread.
    fn last_sent() -> SentRequest {
        LAST_SENT.with(|c| c.borrow().clone()).expect("the seam was never reached")
    }
    fn sent_header(name: &str) -> String {
        last_sent()
            .0
            .into_iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v)
            .unwrap_or_else(|| panic!("no header {name} was sent"))
    }

    const PREFIX: &str = "ws/{ws}/connectors";
    const CONN: &str = "ws/1/connectors/api";

    fn ceilings() -> EgressCeilings {
        EgressCeilings::default()
    }

    // ---- D8: the boot interlock -------------------------------------------

    #[test]
    fn allow_unset_is_feature_cases() {
        fn allow_unset_is_feature_absent_whatever_else_is_configured() {
            // The mount in service and a prefix declared, but no allowlist: the
            // feature does not exist and the host is byte-identical to before.
            let d = decide_egress_boot(None, Some(PREFIX), false, true, ceilings());
            assert!(matches!(d, EgressBoot::Absent), "{d:?}");
            let d = decide_egress_boot(Some("   "), Some(PREFIX), false, true, ceilings());
            assert!(matches!(d, EgressBoot::Absent), "empty is unset: {d:?}");
        }
        fn allow_without_the_secrets_mount_is_fatal_and_names_both_vars() {
            let d = decide_egress_boot(Some("api.example.com:443"), Some(PREFIX), false, false, ceilings());
            let EgressBoot::Fatal(msg) = d else { panic!("expected fatal, got {d:?}") };
            assert!(msg.contains("RESTACT_EGRESS_ALLOW"), "{msg}");
            assert!(msg.contains("RESTACT_SECRETS_MOUNT"), "{msg}");
        }
        fn allow_without_a_connector_prefix_is_fatal() {
            let d = decide_egress_boot(Some("api.example.com:443"), None, false, true, ceilings());
            let EgressBoot::Fatal(msg) = d else { panic!("expected fatal, got {d:?}") };
            assert!(msg.contains("RESTACT_EGRESS_CONNECTOR_PREFIX"), "{msg}");
        }
        fn allow_with_mount_and_prefix_configures_the_feature() {
            let d = decide_egress_boot(
                Some("api.example.com:443, *.openai.com"),
                Some("ws/{ws}/connectors/"),
                false,
                true,
                ceilings(),
            );
            let EgressBoot::On { config, warnings } = d else { panic!("expected On, got {d:?}") };
            assert!(warnings.is_empty(), "{warnings:?}");
            assert_eq!(
                config.allow,
                vec![
                    AllowEntry { host: "api.example.com".into(), wildcard: false, port: Some(443), loopback: false },
                    AllowEntry { host: "openai.com".into(), wildcard: true, port: None, loopback: false },
                ]
            );
            assert_eq!(config.connector_prefix, "ws/{ws}/connectors");
        }
        crate::tests::test_support::run_cases!(
            allow_unset_is_feature_absent_whatever_else_is_configured,
            allow_without_the_secrets_mount_is_fatal_and_names_both_vars,
            allow_without_a_connector_prefix_is_fatal,
            allow_with_mount_and_prefix_configures_the_feature,
        );
    }

    // ---- fixtures for the refusal matrix -----------------------------------

    fn alice() -> Principal {
        Principal { subject: Some("alice".into()), ..Default::default() }
    }
    fn bob() -> Principal {
        Principal { subject: Some("bob".into()), ..Default::default() }
    }
    fn alice_sub_token() -> Principal {
        Principal { sub_scope: Some(SubScope { prefix: "ws/1".into(), read_only: true }), ..alice() }
    }

    /// The shared fixture destination. `localhost` resolves from `/etc/hosts`
    /// (no network anywhere in this suite) and, WITHOUT the D5.5
    /// acknowledgement, is refused at D5.2 as loopback — after the seam has been
    /// reached. So "reached the send" is observable as
    /// `EGRESS_BLOCKED_ADDRESS` + the seam counter, and no test opens a socket
    /// unless it stands up its own listener.
    const DESTINATION: &str = r#"{"host":"localhost","port":"9","tls":"required"}"#;
    const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;

    /// A connector object's stored attribute map: the born-governed baseline
    /// (owner alice, own owner-only `$policy`, one valid destination) with
    /// `extra` merged over it. A `""` value REMOVES a member.
    fn connector(extra: &[(&str, &str)]) -> crate::store::Attrs {
        let mut m = BTreeMap::new();
        m.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
        m.insert("$policy".to_string(), serde_json::Value::from(OWNER_ONLY.to_string()));
        m.insert("destination".to_string(), serde_json::Value::from(DESTINATION.to_string()));
        for (k, v) in extra {
            if v.is_empty() {
                m.remove(*k);
            } else {
                m.insert((*k).to_string(), serde_json::Value::from((*v).to_string()));
            }
        }
        m
    }

    fn state_with(objects: &[(&str, crate::store::Attrs)]) -> Arc<AppState> {
        state_with_exec(objects).0
    }

    /// Like [`state_with`], but also returns the CONCRETE executor — so a
    /// test can read a test-only seam (`egress_usage_for_test`, I4 fix round
    /// 2) that is not part of the `dyn Executor` trait object `AppState.exec`
    /// erases it to.
    fn state_with_exec(
        objects: &[(&str, crate::store::Attrs)],
    ) -> (Arc<AppState>, Arc<crate::wasm_exec::WasmtimeExecutor>) {
        state_over(Arc::new(MemStore::new()), objects)
    }

    fn state_over(
        store: Arc<dyn Store>,
        objects: &[(&str, crate::store::Attrs)],
    ) -> (Arc<AppState>, Arc<crate::wasm_exec::WasmtimeExecutor>) {
        for (path, attrs) in objects {
            store.put_attrs(path, attrs).expect("seed object");
        }
        let exec = Arc::new(crate::wasm_exec::WasmtimeExecutor::new(store).expect("build executor"));
        let state = crate::tests::http_tests::mk_state(exec.clone(), None, Default::default());
        (state, exec)
    }

    /// The happy-path host: one valid, governed connector at [`CONN`].
    fn good_state() -> Arc<AppState> {
        state_with(&[(CONN, connector(&[]))])
    }

    /// A host whose connector carries `extra` over the baseline.
    fn state_with_connector(extra: &[(&str, &str)]) -> Arc<AppState> {
        state_with(&[(CONN, connector(extra))])
    }

    fn cfg() -> EgressConfig {
        EgressConfig {
            allow: vec![AllowEntry { host: "localhost".into(), wildcard: false, port: Some(9), loopback: true }],
            allow_loopback: false,
            connector_prefix: PREFIX.to_string(),
            ceilings: ceilings(),
            inflight: tokio::sync::Semaphore::new(ceilings().max_inflight),
            force_tls_for_test: false,
        }
    }

    fn req() -> MediatedRequest {
        MediatedRequest::new(CONN, "GET", "/v1/things?limit=2")
    }

    /// Run one call and require a refusal with `code`, asserting the outbound
    /// seam was never reached. Returns the refusal so a caller can pin the RULE
    /// its detail names — several distinct rules share one code, and a test that
    /// checks only the code can pass for the wrong reason (fix round 1, C2).
    fn refused(state: &AppState, principal: &Principal, req: &MediatedRequest, code: &str) -> EgressError {
        refused_with(state, &cfg(), principal, req, code)
    }

    fn refused_with(
        state: &AppState,
        cfg: &EgressConfig,
        principal: &Principal,
        req: &MediatedRequest,
        code: &str,
    ) -> EgressError {
        let before = sends();
        let e = match dispatch(state, cfg, principal, req) {
            Err(e) => {
                assert_eq!(e.code, code, "wrong refusal: {e}");
                e
            }
            Ok(r) => panic!("expected {code}, got a response: {r:?}"),
        };
        assert_eq!(sends(), before, "a refused call must never reach the outbound seam");
        e
    }

    /// Assert the refusal names `rule` in its detail (D9: "the detail names the
    /// rule that refused").
    fn assert_rule(e: &EgressError, rule: &str) {
        assert!(e.detail.contains(&format!("rule {rule}")), "expected rule {rule}, got: {e}");
    }

    /// [`audit_line`] took a `&Prepared` in round 1; fix round 2 (I6) widened
    /// it to a bare `connector`/`principal`/`secret_refs`/`destination` so a
    /// `validate`-stage refusal (no `Prepared` yet) can be audited too. Every
    /// test below still builds a `Prepared` fixture — this adapter keeps
    /// those call sites unchanged.
    fn audit_line_for_prepared(
        prepared: &Prepared,
        req: &MediatedRequest,
        outcome: &Result<MediatedResponse, EgressError>,
    ) -> String {
        audit_line(
            &prepared.connector,
            &prepared.principal,
            req,
            &prepared.secret_refs,
            Some(&prepared.destination),
            outcome,
        )
    }

    // ---- D2.1 / A1: who may call ------------------------------------------

    #[test]
    fn a_loopback_allow_entry_cases() {
        fn a_loopback_allow_entry_without_the_acknowledgement_is_fatal() {
            for host in ["127.0.0.1:9099", "localhost:9099", "[::1]:9099"] {
                let d = decide_egress_boot(Some(host), Some(PREFIX), false, true, ceilings());
                let EgressBoot::Fatal(msg) = d else { panic!("expected fatal for {host}, got {d:?}") };
                assert!(msg.contains("RESTACT_EGRESS_ALLOW_LOOPBACK"), "{msg}");
            }
        }
        fn a_loopback_allow_entry_with_the_acknowledgement_warns_once() {
            let d = decide_egress_boot(Some("127.0.0.1:9099"), Some(PREFIX), true, true, ceilings());
            let EgressBoot::On { config, warnings } = d else { panic!("expected On, got {d:?}") };
            assert!(config.allow_loopback);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].starts_with("warning: RESTACT_EGRESS_ALLOW_LOOPBACK"), "{}", warnings[0]);
        }
        fn an_unparseable_allow_entry_is_fatal() {
            for bad in [
                "https://api.example.com",
                "api.example.com:0",
                "api.example.com:70000",
                "api.example.com:not-a-port",
                "*.:443",
                "api example.com",
                "api.example.com/v1",
            ] {
                let d = decide_egress_boot(Some(bad), Some(PREFIX), false, true, ceilings());
                assert!(matches!(d, EgressBoot::Fatal(_)), "{bad} should be fatal, got {d:?}");
            }
        }
        fn an_anonymous_principal_is_denied() {
            // Fix round 1 (C2): the connector here is `read:["public"]`, so the read
            // gate would admit anonymous — anonymity is the ONLY thing that can
            // refuse this call, and the rule name pins WHICH check did it. With an
            // owner-only connector (the earlier fixture) deleting the anonymous
            // check outright left the test green, because the read gate refused with
            // the same code.
            let st =
                state_with_connector(&[("$policy", r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#)]);
            let e = refused(&st, &Principal::anonymous(), &req(), EGRESS_DENIED);
            assert_rule(&e, "anonymous");
            // The same public-read connector admits an authenticated caller all the
            // way to the seam — so the refusal above is about the principal, not
            // about this fixture being unusable.
            match dispatch(&st, &cfg(), &alice(), &req()) {
                Err(e) => assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{e}"),
                Ok(_) => panic!("nothing may succeed before the send lands"),
            }
        }
        crate::tests::test_support::run_cases!(
            a_loopback_allow_entry_without_the_acknowledgement_is_fatal,
            a_loopback_allow_entry_with_the_acknowledgement_warns_once,
            an_unparseable_allow_entry_is_fatal,
            an_anonymous_principal_is_denied,
        );
    }

    #[test]
    fn a_sub_token_principal_cases() {
        fn a_sub_token_principal_is_denied() {
            // ADR-0092's v1 authority is one read operation; nothing this surface
            // does is that. Refused centrally, like every other sub-token gate.
            // Public-read connector + the rule assertion, for C2's reason above:
            // alice OWNS the owner-only fixture, so the read gate would have
            // admitted her sub-token and only the sub-token check can refuse here.
            let st =
                state_with_connector(&[("$policy", r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#)]);
            let e = refused(&st, &alice_sub_token(), &req(), EGRESS_DENIED);
            assert_rule(&e, "sub-token");
        }
        fn the_worker_role_refuses_the_whole_surface() {
            // D2.2: ONE execution locus. A worker never resolves a secret value.
            let st = good_state();
            let out = mediated_call_inner(&st, &alice(), true, req());
            match out {
                Some(Err(e)) => assert_eq!(e.code, "internal", "{e}"),
                other => panic!("expected the worker refusal, got {other:?}"),
            }
        }
        fn every_admitted_method_survives_to_the_send_seam() {
            let st = good_state();
            for m in ALLOWED_METHODS {
                let r = MediatedRequest::new(CONN, m, "/v1/things");
                match dispatch(&st, &cfg(), &alice(), &r) {
                    Err(e) => assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{m}: {e}"),
                    Ok(_) => panic!("{m}: nothing may succeed before the send lands"),
                }
            }
        }
        fn a_governed_connector_outside_the_declared_prefix_is_admitted() {
            // D1 rule 1: "Connectors
            // outside a declared prefix remain admissible and are governed by D1
            // rules 1 and 3 at call time only." The prefix declares a PLACE whose
            // occupants must be born governed (the creating-write rule below); it
            // is not a call-time allowlist, and the earlier implementation had it
            // backwards.
            let st = state_with(&[("ws/1/rogue/api", connector(&[]))]);
            let r = MediatedRequest::new("ws/1/rogue/api", "GET", "/v1/things");
            match dispatch(&st, &cfg(), &alice(), &r) {
                Err(e) => assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{e}"),
                Ok(_) => panic!("nothing may succeed before the send lands"),
            }
            // ... and D1 rules 1 + 3 are the only thing governing it there.
            let st = state_with(&[("ws/1/rogue/api", connector(&[("$policy", "")]))]);
            refused(&st, &alice(), &r, EGRESS_CONNECTOR_UNGOVERNED);
        }
        crate::tests::test_support::run_cases!(
            a_sub_token_principal_is_denied,
            the_worker_role_refuses_the_whole_surface,
            every_admitted_method_survives_to_the_send_seam,
            a_governed_connector_outside_the_declared_prefix_is_admitted,
        );
    }

    // ---- OQ5's creating-write rule (ADR-0094 D1 rule 1) ---------------

    fn birth(path: &str, policy: Option<&str>, creating: bool) -> Option<EgressError> {
        connector_birth_refusal(Some(PREFIX), path, creating, policy)
    }

    #[test]
    fn a_creating_write_cases() {
        fn a_creating_write_under_the_prefix_needs_a_born_owner_only_policy() {
            // No policy at all in the creating write.
            let e = birth(CONN, None, true).expect("refused");
            assert_eq!(e.code, CONNECTOR_BIRTH_UNGOVERNED);
            assert_rule(&e, "born-governed");
            // A policy that admits a second writer or deleter.
            for policy in [
                r#"{"read":["owner"],"write":["owner","role:ops"],"delete":["owner"]}"#,
                r#"{"read":["owner"],"write":["owner"],"delete":["public"]}"#,
                r#"{"read":["owner"]}"#,
                r#"{"read":["owner"],"write":"owner","delete":"owner"}"#,
            ] {
                let e = birth(CONN, Some(policy), true).expect("refused");
                assert_eq!(e.code, CONNECTOR_BIRTH_UNGOVERNED, "{policy}");
            }
            // Exactly D1 rule 3's lists: created.
            assert!(birth(CONN, Some(OWNER_ONLY), true).is_none());
        }
        fn the_birth_rule_binds_only_creating_writes_under_the_declared_prefix() {
            // An UPDATE to an existing object is not gated — D1 rule 3 still bites
            // at call time.
            assert!(birth(CONN, None, false).is_none());
            // Outside the prefix, nothing is gated at write time at all.
            assert!(birth("ws/1/rogue/api", None, true).is_none());
            // The prefix NODE itself is a place, not an occupant.
            assert!(birth("ws/1/connectors", None, true).is_none());
            assert!(birth("ws/1", None, true).is_none());
            // A deeper descendant of a connector IS under the prefix.
            assert!(birth("ws/1/connectors/api/child", None, true).is_some());
            // And with the feature absent the rule does not exist: a host that never
            // set RESTACT_EGRESS_ALLOW writes exactly as it did before this ADR.
            assert!(connector_birth_refusal(None, CONN, true, None).is_none());
        }
        fn a_connector_path_with_traversal_is_refused() {
            let st = good_state();
            for p in [
                "ws/1/connectors/../../secrets/key",
                "ws/1//connectors/api",
                "ws/1/connectors/",
                "",
                "/ws/1/connectors/api",
            ] {
                let r = MediatedRequest::new(p, "GET", "/v1/things");
                refused(&st, &alice(), &r, EGRESS_CONNECTOR_INVALID);
            }
        }
        fn a_request_path_with_a_backslash_or_double_encoding_is_refused() {
            // Fix round 1 (I4): `\..\..` and `%252e%252e` both walked out of a
            // `pathPrefixes` containment that only looked for `..`, `//` and a
            // single layer of percent-encoding. A backslash is a segment separator
            // to enough upstreams to count as one here, and `%25` is the first byte
            // of every double-encoded escape.
            let st = state_with_connector(&[("pathPrefixes", r#"["/v1/safe"]"#)]);
            for p in [
                r"/v1/safe/x\..\..\admin",
                "/v1/safe/%252e%252e/admin",
                "/v1/safe/%2%65%2e/admin",
                "/v1/safe/%zz/admin",
                "/v1/safe/%2/admin",
                "/v1/safe/x%",
            ] {
                let r = MediatedRequest::new(CONN, "GET", p);
                let e = refused(&st, &alice(), &r, EGRESS_NOT_ALLOWED);
                assert_rule(&e, "request-target");
            }
            // A well-formed escape that is neither `.`, `/` nor `%` still passes.
            let r = MediatedRequest::new(CONN, "GET", "/v1/safe/a%20b?q=100%25");
            match dispatch(&st, &cfg(), &alice(), &r) {
                Err(e) => assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{e}"),
                Ok(_) => panic!("nothing may succeed before the send lands"),
            }
        }
        crate::tests::test_support::run_cases!(
            a_creating_write_under_the_prefix_needs_a_born_owner_only_policy,
            the_birth_rule_binds_only_creating_writes_under_the_declared_prefix,
            a_connector_path_with_traversal_is_refused,
            a_request_path_with_a_backslash_or_double_encoding_is_refused,
        );
    }

    #[test]
    fn a_request_path_cases() {
        fn a_request_path_with_traversal_is_refused() {
            let st = good_state();
            for p in [
                "/v1/../../admin",
                "/v1//admin",
                "/v1/%2e%2e/admin",
                "/v1/%2E%2E/admin",
                "/v1/%2fadmin",
                "v1/things",
                "",
            ] {
                let r = MediatedRequest::new(CONN, "GET", p);
                refused(&st, &alice(), &r, EGRESS_NOT_ALLOWED);
            }
        }
        fn a_request_path_outside_the_connectors_path_prefixes_is_refused() {
            let st = state_with_connector(&[("pathPrefixes", r#"["/v1/things","/v2"]"#)]);
            let ok = MediatedRequest::new(CONN, "GET", "/v1/things/42?x=1");
            match dispatch(&st, &cfg(), &alice(), &ok) {
                Err(e) => assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{e}"),
                Ok(_) => panic!("nothing may succeed before the send lands"),
            }
            for p in ["/v1/thingsX", "/v3/other", "/"] {
                let r = MediatedRequest::new(CONN, "GET", p);
                refused(&st, &alice(), &r, EGRESS_NOT_ALLOWED);
            }
        }
        fn a_placeholder_in_a_caller_header_is_refused() {
            let st = good_state();
            let r = req().with_header("x-forward", "${secret:ws/1/secrets/key}");
            refused(&st, &alice(), &r, PLACEHOLDER_IN_CALLER_DATA);
            let r = req().with_header("${secret:ws/1/secrets/key}", "v");
            refused(&st, &alice(), &r, PLACEHOLDER_IN_CALLER_DATA);
        }
        fn a_placeholder_in_a_caller_body_is_refused() {
            let st = good_state();
            let r = req().with_body(br#"{"k":"${secret:ws/1/secrets/key}"}"#.to_vec());
            refused(&st, &alice(), &r, PLACEHOLDER_IN_CALLER_DATA);
            // Split across a JSON escape is NOT the marker: only the literal byte
            // sequence refuses, so this one passes the scan (and dies at the seam).
            let r = req().with_body(br#"{"k":"$ {secret:ws/1/secrets/key}"}"#.to_vec());
            match dispatch(&st, &cfg(), &alice(), &r) {
                Err(e) => assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{e}"),
                Ok(_) => panic!("nothing may succeed before the send lands"),
            }
        }
        crate::tests::test_support::run_cases!(
            a_request_path_with_traversal_is_refused,
            a_request_path_outside_the_connectors_path_prefixes_is_refused,
            a_placeholder_in_a_caller_header_is_refused,
            a_placeholder_in_a_caller_body_is_refused,
        );
    }

    // ---- D3 / D1 rules 1+3 (A3): governance and the use-grant --------------

    #[test]
    fn an_absent_connector_cases() {
        fn an_absent_connector_is_denied() {
            let st = good_state();
            let r = MediatedRequest::new("ws/1/connectors/nope", "GET", "/v1/things");
            refused(&st, &alice(), &r, EGRESS_DENIED);
        }
        fn a_connector_the_caller_cannot_read_is_denied_indistinguishably() {
            // D3: the same refusal an absent connector gets — no existence oracle.
            let st = good_state();
            refused(&st, &bob(), &req(), EGRESS_DENIED);
        }
        fn a_connector_with_no_policy_of_its_own_is_ungoverned() {
            let st = state_with_connector(&[("$policy", "")]);
            refused(&st, &alice(), &req(), EGRESS_CONNECTOR_UNGOVERNED);
        }
        fn a_connector_governed_only_by_an_inherited_anchor_is_ungoverned() {
            // A marked governing anchor above it makes the object readable, but an
            // inherited `read` is never a use-grant (D1 rule 2 / D3).
            let anchor: crate::store::Attrs = [
                ("$owner".to_string(), "alice".to_string()),
                (
                    "$policy".to_string(),
                    r#"{"read":["public"],"write":["owner"],"delete":["owner"],"inherit":true}"#.to_string(),
                ),
            ]
            .into_iter()
            .map(|(k, v)| (k, serde_json::Value::from(v)))
            .collect();
            let st = state_with(&[("ws/1", anchor), (CONN, connector(&[("$policy", "")]))]);
            refused(&st, &alice(), &req(), EGRESS_CONNECTOR_UNGOVERNED);
        }
        crate::tests::test_support::run_cases!(
            an_absent_connector_is_denied,
            a_connector_the_caller_cannot_read_is_denied_indistinguishably,
            a_connector_with_no_policy_of_its_own_is_ungoverned,
            a_connector_governed_only_by_an_inherited_anchor_is_ungoverned,
        );
    }

    #[test]
    fn a_connector_policy_admitting_cases() {
        fn a_connector_policy_admitting_any_other_writer_is_ungoverned() {
            // A3: the check is LITERAL equality on the stored matcher lists.
            for policy in [
                r#"{"read":["owner"],"write":["owner","role:ops"],"delete":["owner"]}"#,
                r#"{"read":["owner"],"write":["owner"],"delete":["owner","sub:bob"]}"#,
                r#"{"read":["owner"],"write":["sub:alice"],"delete":["owner"]}"#,
                r#"{"read":["owner"],"write":["public"],"delete":["owner"]}"#,
            ] {
                let st = state_with_connector(&[("$policy", policy)]);
                refused(&st, &alice(), &req(), EGRESS_CONNECTOR_UNGOVERNED);
            }
        }
        fn a_connector_policy_with_a_bare_string_owner_is_ungoverned() {
            // A3: `write` MUST be a JSON array of exactly one element, the string
            // "owner". `ObjectPolicyRecord` has no string-or-vec shim — a bare
            // string does not parse. Since restact#205 an unparseable own `$policy`
            // resolves to deny-all rather than read:[public], so the refusal now
            // lands one step earlier, at the connector-read rule; it is still a
            // refusal, and the ungoverned connector is never used.
            let st = state_with_connector(&[("$policy", r#"{"read":["owner"],"write":"owner","delete":"owner"}"#)]);
            let e = refused(&st, &alice(), &req(), EGRESS_DENIED);
            assert!(e.detail.contains("connector-read"), "{e}");
        }
        /// The shape check itself (rule 3), called directly: a bare-string `write`/`delete`
        /// is ungoverned regardless of what the object plane does with the record.
        fn connector_policy_rejects_a_bare_string_owner_directly() {
            let e = connector_policy(Some(r#"{"read":["owner"],"write":"owner","delete":"owner"}"#.to_string()), CONN)
                .expect_err("a bare-string owner must be ungoverned");
            assert_eq!(e.code, EGRESS_CONNECTOR_UNGOVERNED, "{e}");
        }
        fn a_connector_policy_omitting_write_and_delete_is_ungoverned() {
            // Deliberate: the host default is already owner-only, but D1 rule 3
            // requires the lists to be WRITTEN — a capability's governance must be
            // a list someone wrote, not a default someone inherited.
            let st = state_with_connector(&[("$policy", r#"{"read":["owner"]}"#)]);
            refused(&st, &alice(), &req(), EGRESS_CONNECTOR_UNGOVERNED);
        }
        crate::tests::test_support::run_cases!(
            a_connector_policy_admitting_any_other_writer_is_ungoverned,
            a_connector_policy_with_a_bare_string_owner_is_ungoverned,
            connector_policy_rejects_a_bare_string_owner_directly,
            a_connector_policy_omitting_write_and_delete_is_ungoverned,
        );
    }

    #[test]
    fn a_connector_policy_cases() {
        fn a_connector_policy_with_no_explicit_read_list_is_denied() {
            // D3: the use-grant is the connector's own EXPLICIT `read` list. An
            // omitted one admits the owner by default, which is not a list anyone
            // wrote, so it grants nobody this capability.
            let st = state_with_connector(&[("$policy", r#"{"read":[],"write":["owner"],"delete":["owner"]}"#)]);
            refused(&st, &alice(), &req(), EGRESS_DENIED);
        }
        fn an_explicitly_granted_reader_may_call_through_the_connector() {
            // The other half of the inheritance rule: named in the connector's OWN
            // read list, bob is admitted and reaches the send seam.
            let st = state_with_connector(&[(
                "$policy",
                r#"{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}"#,
            )]);
            match dispatch(&st, &cfg(), &bob(), &req()) {
                Err(e) => assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{e}"),
                Ok(_) => panic!("nothing may succeed before the send lands"),
            }
        }
        fn a_malformed_destination_is_refused() {
            for destination in [
                "",                                                                    // absent
                "not json",                                                            // unparseable
                r#"{"port":"443","tls":"required"}"#,                                  // no host
                r#"{"host":"api.example.com","tls":"required"}"#,                      // no port
                r#"{"host":"api.example.com","port":"443"}"#,                          // no tls
                r#"{"host":"api.example.com","port":"443","tls":"optional"}"#,         // tls not required
                r#"{"host":"api.example.com","port":"0","tls":"required"}"#,           // port range
                r#"{"host":"api.example.com","port":"70000","tls":"required"}"#,       // port range
                r#"{"host":"api.example.com","port":"https","tls":"required"}"#,       // port not decimal
                r#"{"host":"https://api.example.com","port":"443","tls":"required"}"#, // a scheme
                r#"{"host":"api.example.com:443","port":"443","tls":"required"}"#,     // host carries a port
                r#"{"host":"","port":"443","tls":"required"}"#,                        // empty host
                r#"{"host":"api..example.com","port":"443","tls":"required"}"#,        // empty label
                r#"{"host":"-api.example.com","port":"443","tls":"required"}"#,        // leading hyphen
            ] {
                let st = state_with_connector(&[("destination", destination)]);
                refused(&st, &alice(), &req(), EGRESS_CONNECTOR_INVALID);
            }
        }
        fn an_address_in_a_non_dotted_quad_spelling_is_refused() {
            // Fix round 1 (I3): `is_dns_name` admitted every inet_aton spelling of
            // an address — `2130706433`, `0x7f000001` and `127.1` all resolve to
            // 127.0.0.1 through getaddrinfo, so the "DNS names only" rule was a
            // spelling rule, not an address rule.
            for host in ["2130706433", "0x7f000001", "0X7F000001", "127.1", "017700000001", "example.com.1"] {
                let d = format!(r#"{{"host":"{host}","port":"443","tls":"required"}}"#);
                let st = state_with_connector(&[("destination", &d)]);
                let e = refused(&st, &alice(), &req(), EGRESS_CONNECTOR_INVALID);
                assert_rule(&e, "destination-ip-literal");
            }
        }
        crate::tests::test_support::run_cases!(
            a_connector_policy_with_no_explicit_read_list_is_denied,
            an_explicitly_granted_reader_may_call_through_the_connector,
            a_malformed_destination_is_refused,
            an_address_in_a_non_dotted_quad_spelling_is_refused,
        );
    }

    #[test]
    fn an_ip_literal_destination_cases() {
        fn an_ip_literal_destination_is_refused() {
            // v1: the operator allowlist is the ONLY place an address is spelled.
            for host in
                ["203.0.113.7", "::1", "[2001:db8::1]", "169.254.169.254", "::ffff:127.0.0.1", "[::ffff:7f00:1]"]
            {
                let d = format!(r#"{{"host":"{host}","port":"443","tls":"required"}}"#);
                let st = state_with_connector(&[("destination", &d)]);
                let e = refused(&st, &alice(), &req(), EGRESS_CONNECTOR_INVALID);
                assert_rule(&e, "destination-ip-literal");
            }
        }
        fn a_typed_connector_is_refused_until_adr_0095_lands() {
            for kind in ["llm", "Http", "smtp"] {
                let st = state_with_connector(&[("kind", kind)]);
                refused(&st, &alice(), &req(), "connector-kind-mismatch");
            }
            // `kind: "http"` is the untyped connector spelled explicitly.
            let st = state_with_connector(&[("kind", "http")]);
            match dispatch(&st, &cfg(), &alice(), &req()) {
                Err(e) => assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{e}"),
                Ok(_) => panic!("nothing may succeed before the send lands"),
            }
        }
        fn secret_refs_without_splice_is_refused() {
            let st = state_with_connector(&[("secretRefs", r#"["ws/1/secrets/key"]"#)]);
            refused(&st, &alice(), &req(), EGRESS_CONNECTOR_INVALID);
        }
        fn splice_without_secret_refs_is_refused() {
            let st = state_with_connector(&[(
                "splice",
                r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#,
            )]);
            refused(&st, &alice(), &req(), EGRESS_CONNECTOR_INVALID);
        }
        crate::tests::test_support::run_cases!(
            an_ip_literal_destination_is_refused,
            a_typed_connector_is_refused_until_adr_0095_lands,
            secret_refs_without_splice_is_refused,
            splice_without_secret_refs_is_refused,
        );
    }

    #[test]
    fn a_malformed_splice_cases() {
        fn a_malformed_splice_or_path_prefix_or_limits_member_is_refused() {
            for (member, value) in [
                ("splice", "not json"),
                ("splice", r#"{"headers":{"Authorization":"x"}}"#), // header name not lowercase
                ("splice", r#"{"body":{"apiKey":"x"}}"#),           // not a JSON pointer
                ("pathPrefixes", "not json"),
                ("pathPrefixes", r#"["v1/things"]"#), // must begin with `/`
                ("pathPrefixes", r#"[7]"#),
                ("limits", "not json"),
                ("limits", r#"{"maxRequestBytes":1024}"#), // decimal STRINGS
                ("secretRefs", r#"{"a":"b"}"#),
                ("secretRefs", r#"["ws/1/secrets/../key"]"#),
            ] {
                let extra: Vec<(&str, &str)> = if member == "splice" {
                    vec![("secretRefs", r#"["ws/1/secrets/key"]"#), (member, value)]
                } else {
                    vec![(member, value)]
                };
                let st = state_with_connector(&extra);
                refused(&st, &alice(), &req(), EGRESS_CONNECTOR_INVALID);
            }
        }
        /// ADR-0136 D6: a typed (non-string) host-read member is refused like an unparseable string,
        /// never read as absent ("any path" / "server ceilings" / "http").
        fn a_non_string_host_read_member_is_refused_not_read_as_absent() {
            for (member, rule, value) in [
                ("kind", "connector-kind", serde_json::json!(5)),
                ("secretRefs", "secret-refs", serde_json::json!(["ws/1/secrets/key"])),
                ("pathPrefixes", "path-prefixes", serde_json::json!(["/v1"])),
                ("limits", "limits", serde_json::json!({"maxRequestBytes": "1024"})),
            ] {
                let mut rec = connector(&[]);
                rec.insert(member.to_string(), value);
                let st = state_with(&[(CONN, rec)]);
                let e = refused(&st, &alice(), &req(), EGRESS_CONNECTOR_INVALID);
                assert_rule(&e, rule);
            }
        }
        /// A non-string `destination` is refused as "not a string", not misreported
        /// as an absent member.
        /// Refs restactd#833
        fn a_non_string_destination_is_refused_as_not_a_string() {
            for v in [serde_json::json!(5), serde_json::json!({"host":"localhost","port":"9","tls":"required"})] {
                let mut rec = connector(&[]);
                rec.insert("destination".to_string(), v.clone());
                let st = state_with(&[(CONN, rec)]);
                let e = refused(&st, &alice(), &req(), EGRESS_CONNECTOR_INVALID);
                assert_rule(&e, "destination");
                assert!(e.detail.contains("`destination` is not a string"), "for {v}: {e}");
            }
        }
        /// A non-string `splice` (empty `secretRefs`) is refused, not read as absent
        /// (which would accept the record and drop the owner's splice).
        /// Refs restactd#833
        fn a_non_string_splice_with_empty_secret_refs_is_refused() {
            for v in [serde_json::json!({"headers":{"authorization":"x"}}), serde_json::json!(5)] {
                let mut rec = connector(&[]);
                rec.insert("splice".to_string(), v.clone());
                let st = state_with(&[(CONN, rec)]);
                let e = refused(&st, &alice(), &req(), EGRESS_CONNECTOR_INVALID);
                assert!(e.detail.contains("`splice` is not a string"), "for {v}: {e}");
                assert!(e.detail.contains("rule splice-required"), "for {v}: {e}");
            }
        }
        crate::tests::test_support::run_cases!(
            a_malformed_splice_or_path_prefix_or_limits_member_is_refused,
            a_non_string_host_read_member_is_refused_not_read_as_absent,
            a_non_string_destination_is_refused_as_not_a_string,
            a_non_string_splice_with_empty_secret_refs_is_refused,
        );
    }

    #[test]
    fn a_malformed_secret_connectors_cases() {
        /// A secret reference whose `connectors` is non-string or unparseable fails
        /// closed with its own reason, not the generic "does not list connector".
        /// Refs restactd#833
        fn a_malformed_secret_connectors_member_is_refused_with_its_own_reason() {
            for (v, why) in [
                (serde_json::json!([CONN]), "`connectors` is not a string"),
                (serde_json::json!(5), "`connectors` is not a string"),
                (serde_json::json!("not json"), "`connectors` is not JSON"),
                (serde_json::json!("{}"), "`connectors` is not a JSON array of strings"),
                (serde_json::json!("[5]"), "`connectors` is not a JSON array of strings"),
                (serde_json::json!(format!("[\"{CONN}\", 5]")), "`connectors` is not a JSON array of strings"),
            ] {
                let backend = CountingBackend::new(&[(SECRET, SENTINEL)]);
                let mut sec = secret_obj(&[]);
                sec.insert("connectors".to_string(), v.clone());
                let conn = connector(&[
                    ("secretRefs", r#"["ws/1/secrets/key"]"#),
                    ("splice", r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#),
                ]);
                let st = crate::tests::http_tests::with_secrets(
                    state_with(&[(CONN, conn), (SECRET, sec)]),
                    MOUNT,
                    backend.clone(),
                );
                let before = sends();
                let e = dispatch(&st, &cfg(), &alice(), &req()).expect_err("must refuse");
                assert_eq!(e.code, SECRET_NOT_BOUND, "for {v}: {e}");
                assert!(e.detail.contains(why), "for {v}: {e}");
                assert!(!e.detail.contains("does not list connector"), "for {v}: {e}");
                assert_eq!(sends(), before, "a refusal never reaches the outbound seam");
                assert_eq!(backend.resolves(), 0, "a refusal never reaches the backend");
            }
        }
        fn a_well_formed_credentialed_connector_validates_and_reaches_the_splice() {
            // The D1 record validates — and the call then dies at D4.2, because
            // this host has no secrets mount in service for the reference to live
            // under. (The full D4 path, with a mount and a backend, is
            // `a_declared_bound_readable_secret_is_spliced_whole_into_its_header`.)
            let st = state_with_connector(&[
                ("secretRefs", r#"["ws/1/secrets/key"]"#),
                (
                    "splice",
                    r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"},"body":{"/auth/token":"${secret:ws/1/secrets/key}"}}"#,
                ),
                ("pathPrefixes", r#"["/v1"]"#),
                ("limits", r#"{"maxRequestBytes":"512","maxResponseBytes":"4096","timeoutMs":"2500"}"#),
            ]);
            let r = req().with_body(b"{}".to_vec());
            let e = refused(&st, &alice(), &r, SECRET_NOT_MOUNT);
            assert_rule(&e, "secret-not-mount");
        }
        fn in_flight_exhaustion_refuses_rather_than_queueing() {
            let st = good_state();
            let mut cfg = cfg();
            cfg.inflight = tokio::sync::Semaphore::new(1);
            let held = cfg.try_acquire_slot().expect("the only slot");
            refused_with(&st, &cfg, &alice(), &req(), "unavailable");
            drop(held);
            // Released: the next call gets through to the seam again.
            match dispatch(&st, &cfg, &alice(), &req()) {
                Err(e) => assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{e}"),
                Ok(_) => panic!("nothing may succeed before the send lands"),
            }
        }
        fn every_code_maps_to_the_status_the_adr_gives_it() {
            for (code, status) in [
                (EGRESS_DENIED, 403),
                (EGRESS_CONNECTOR_INVALID, 422),
                (EGRESS_CONNECTOR_UNGOVERNED, 403),
                (EGRESS_NOT_ALLOWED, 403),
                (PLACEHOLDER_IN_CALLER_DATA, 403),
                (EGRESS_BLOCKED_ADDRESS, 403),
                (EGRESS_REDIRECT_REFUSED, 502),
                (EGRESS_BOUNDS_EXCEEDED, 413),
                (EGRESS_UPSTREAM_ERROR, 502),
                (SECRET_NOT_UTF8, 422),
                (SECRET_TOO_SHORT, 403),
                (QUOTA, 429),
            ] {
                assert_eq!(EgressError::new(code, "x").status(), status, "{code} maps to the wrong status");
            }
        }
        crate::tests::test_support::run_cases!(
            a_malformed_secret_connectors_member_is_refused_with_its_own_reason,
            a_well_formed_credentialed_connector_validates_and_reaches_the_splice,
            in_flight_exhaustion_refuses_rather_than_queueing,
            every_code_maps_to_the_status_the_adr_gives_it,
        );
    }

    // ---- the refusals that answer registered codes -------------------

    #[test]
    fn a_method_cases() {
        /// A method outside the six the surface admits is an invalid input, not a code of its own.
        fn a_method_outside_the_six_is_invalid_input() {
            let st = good_state();
            for m in ["OPTIONS", "TRACE", "CONNECT", "get\r\nX", ""] {
                let r = MediatedRequest::new(CONN, m, "/v1/things");
                let e = refused(&st, &alice(), &r, "invalid-input");
                assert_eq!(e.status(), 422, "{e}");
            }
        }
        /// A connector whose `kind` does not fit this call is the registered `connector-kind-mismatch`:
        /// the same fix (use the right kind of connector) as the llm path's.
        fn a_typed_connector_on_the_untyped_surface_is_a_kind_mismatch() {
            for kind in ["llm", "Http", "smtp"] {
                let st = state_with_connector(&[("kind", kind)]);
                let e = refused(&st, &alice(), &req(), "connector-kind-mismatch");
                assert_eq!(e.status(), 422, "{kind}: {e}");
            }
        }
        /// The in-flight bound refuses with the same answer every other capacity bound gives: 503
        /// `unavailable`, retry later. The detail says which capacity it was.
        fn in_flight_exhaustion_is_unavailable_503() {
            let st = good_state();
            let mut cfg = cfg();
            cfg.inflight = tokio::sync::Semaphore::new(1);
            let held = cfg.try_acquire_slot().expect("the only slot");
            let e = refused_with(&st, &cfg, &alice(), &req(), "unavailable");
            assert_eq!(e.status(), 503, "{e}");
            assert!(!e.detail.is_empty(), "the detail says which capacity: {e}");
            drop(held);
        }
        /// A stored secret that is not UTF-8 stays unusable until its owner rewrites it, so it is a 422:
        /// a 503 would invite a retry that cannot help. The code keeps its name.
        fn a_non_utf8_secret_is_422_not_a_retryable_503() {
            let (st, backend) = credentialed(&[], &[], &[(SECRET, SENTINEL)]);
            backend.set_raw(SECRET, vec![0x73, 0x6b, 0xff, 0xfe, 0x5f, 0x01, 0x02, 0x03]);
            let e = refused(&st, &alice(), &req(), "secret-not-utf8");
            assert_eq!(e.status(), 422, "{e}");
            assert_eq!(EgressError::new("secret-not-utf8", "x").status(), 422);
            assert!(!e.detail.contains(SENTINEL), "the refusal names the path, never the value: {e}");
        }
        crate::tests::test_support::run_cases!(
            a_method_outside_the_six_is_invalid_input,
            a_typed_connector_on_the_untyped_surface_is_a_kind_mismatch,
            in_flight_exhaustion_is_unavailable_503,
            a_non_utf8_secret_is_422_not_a_retryable_503,
        );
    }

    // ---- D4: destination affinity, resolve, and the splice ----------------

    const SECRET: &str = "ws/1/secrets/key";
    const MOUNT: &str = "ws/{ws}/secrets/{name}";
    const SENTINEL: &str = "sk_live_PLANTED_SENTINEL_never_logged";
    const SENTINEL2: &str = "second_PLANTED_SENTINEL_value";

    /// A secrets backend that STORES values (so a splice can be observed
    /// end-to-end) and counts `resolve` calls (so a refusal path can be proven
    /// never to have reached the backend at all).
    struct CountingBackend {
        values: std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>,
        resolves: AtomicUsize,
        fail: std::sync::atomic::AtomicBool,
    }
    impl CountingBackend {
        fn new(entries: &[(&str, &str)]) -> Arc<Self> {
            Arc::new(Self {
                values: std::sync::Mutex::new(
                    entries.iter().map(|(k, v)| (k.to_string(), v.as_bytes().to_vec())).collect(),
                ),
                resolves: AtomicUsize::new(0),
                fail: std::sync::atomic::AtomicBool::new(false),
            })
        }
        fn resolves(&self) -> usize {
            self.resolves.load(Ordering::SeqCst)
        }
        fn set_fail(&self, fail: bool) {
            self.fail.store(fail, Ordering::SeqCst);
        }
        /// Plant RAW bytes (not necessarily UTF-8) under `key`.
        fn set_raw(&self, key: &str, bytes: Vec<u8>) {
            self.values.lock().unwrap().insert(key.to_string(), bytes);
        }
    }
    impl crate::secrets::SecretsBackend for CountingBackend {
        fn put(&self, _key: &str, _value: &[u8]) -> std::io::Result<crate::secrets::SecretMeta> {
            unreachable!("the splice never writes")
        }
        fn meta(&self, _key: &str) -> std::io::Result<Option<crate::secrets::SecretMeta>> {
            Ok(None)
        }
        fn delete(&self, _key: &str) -> std::io::Result<()> {
            Ok(())
        }
        fn resolve(&self, key: &str, version: &str) -> std::io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
            self.resolves.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                return Err(std::io::Error::other("backend unreachable"));
            }
            let value = self.values.lock().unwrap().get(key).filter(|_| version == "1").cloned();
            Ok(value.map(zeroize::Zeroizing::new))
        }
        fn ping(&self) -> std::io::Result<()> {
            Ok(())
        }
        fn label(&self) -> &'static str {
            "counting(test)"
        }
    }

    /// A secret reference object under the mount: owner alice, owner-only read,
    /// and (by default) bound back to [`CONN`] through its `connectors` member.
    fn secret_obj(extra: &[(&str, &str)]) -> crate::store::Attrs {
        let mut m = BTreeMap::new();
        m.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
        m.insert("$policy".to_string(), serde_json::Value::from(OWNER_ONLY.to_string()));
        m.insert("version".to_string(), serde_json::Value::from("1".to_string()));
        m.insert("connectors".to_string(), serde_json::Value::from(format!("[\"{CONN}\"]")));
        for (k, v) in extra {
            if v.is_empty() {
                m.remove(*k);
            } else {
                m.insert((*k).to_string(), serde_json::Value::from((*v).to_string()));
            }
        }
        m
    }

    /// The credentialed baseline: a connector declaring one reference and
    /// splicing it into `authorization`, plus that reference on the mount.
    fn credentialed(
        connector_extra: &[(&str, &str)],
        secret_extra: &[(&str, &str)],
        entries: &[(&str, &str)],
    ) -> (Arc<AppState>, Arc<CountingBackend>) {
        let mut c: Vec<(&str, &str)> = vec![
            ("secretRefs", r#"["ws/1/secrets/key"]"#),
            ("splice", r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#),
        ];
        c.extend_from_slice(connector_extra);
        let backend = CountingBackend::new(entries);
        // Every backend entry that lives under the mount also gets its reference
        // OBJECT, bound back to this connector — the two-sided binding is the
        // baseline, and each test breaks exactly the half it is about.
        let mut objects: Vec<(&str, crate::store::Attrs)> =
            vec![(CONN, connector(&c)), (SECRET, secret_obj(secret_extra))];
        for (key, _) in entries {
            if *key != SECRET && crate::secrets::mount_matches(MOUNT, key) {
                objects.push((key, secret_obj(secret_extra)));
            }
        }
        let st = state_with(&objects);
        let st = crate::tests::http_tests::with_secrets(st, MOUNT, backend.clone());
        (st, backend)
    }

    /// A store fault on a governing read is `503 unavailable`; an absent and an unreadable record keep
    /// one identical refusal.
    #[test]
    fn a_store_fault_on_a_governing_read_cases() {
        fn refs() -> [(&'static str, &'static str); 2] {
            [
                ("secretRefs", r#"["ws/1/secrets/key"]"#),
                ("splice", r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#),
            ]
        }
        fn faulted_read(path: &str, nth: usize) {
            let fault = FaultStore::new(Arc::new(MemStore::new()));
            let objects = [(CONN, connector(&refs())), (SECRET, secret_obj(&[]))];
            let backend = CountingBackend::new(&[(SECRET, SENTINEL)]);
            let (st, _exec) = state_over(fault.clone(), &objects);
            let st = crate::tests::http_tests::with_secrets(st, MOUNT, backend.clone());
            fault.fail_get_attrs_nth(path, nth);
            let e = refused(&st, &alice(), &req(), "unavailable");
            assert!(fault.injected() >= 1, "the fault fired");
            assert_eq!(e.status(), 503, "{e}");
            assert!(!e.detail.contains("injected"), "no store error text: {e}");
            assert_eq!(backend.resolves(), 0, "no value was resolved");
            // The fault was one-shot: the same call now passes every gate.
            let healed = dispatch(&st, &cfg(), &alice(), &req()).expect_err("loopback is refused at the send");
            assert_eq!(healed.code, EGRESS_BLOCKED_ADDRESS, "{healed}");
        }
        fn a_faulted_connector_record_read_is_unavailable() {
            faulted_read(CONN, 1);
        }
        fn a_faulted_connector_own_policy_read_is_unavailable() {
            faulted_read(CONN, 2);
        }
        fn a_faulted_secret_reference_read_is_unavailable() {
            faulted_read(SECRET, 1);
        }
        fn an_absent_and_an_unreadable_record_are_refused_identically() {
            let absent = refused(&state_with(&[]), &alice(), &req(), EGRESS_DENIED);
            let unreadable = refused(&good_state(), &bob(), &req(), EGRESS_DENIED);
            assert_eq!(absent.detail, unreadable.detail);
            assert_eq!(absent.status(), unreadable.status());

            let (st, _) = credentialed(&[], &[("$owner", "carol")], &[]);
            let unreadable = refused(&st, &alice(), &req(), SECRET_DENIED);
            let st = state_with_connector(&refs());
            let st = crate::tests::http_tests::with_secrets(st, MOUNT, CountingBackend::new(&[]));
            let absent = refused(&st, &alice(), &req(), SECRET_DENIED);
            assert_eq!(absent.detail, unreadable.detail);
        }
        crate::tests::test_support::run_cases!(
            a_faulted_connector_record_read_is_unavailable,
            a_faulted_connector_own_policy_read_is_unavailable,
            a_faulted_secret_reference_read_is_unavailable,
            an_absent_and_an_unreadable_record_are_refused_identically,
        );
    }

    #[test]
    fn the_folded_codes_cases() {
        /// The registered replacements carry the statuses the table gives them, and the names the table
        /// does not carry are not reserved: nothing a verb or an embedder returns under one of them is
        /// anything but the plain 422 of an unreserved code.
        fn the_folded_codes_are_gone_from_the_status_table() {
            assert_eq!(EgressError::new("unavailable", "x").status(), 503);
            assert_eq!(EgressError::new("invalid-input", "x").status(), 422);
            assert_eq!(EgressError::new("connector-kind-mismatch", "x").status(), 422);
            assert_eq!(EgressError::new("unsupported-feature", "x").status(), 501);
            assert_eq!(EgressError::new("not-found", "x").status(), 404);
            assert_eq!(EgressError::new("internal", "x").status(), 500);
            for retired in [
                "egress-busy",
                "egress-method-refused",
                "connector-typed-not-http",
                "egress-unavailable-in-worker",
                "mediated-egress-unavailable",
            ] {
                assert_eq!(
                    EgressError::new(retired, "x").status(),
                    422,
                    "`{retired}` is retired and must not keep a status of its own"
                );
            }
        }
        fn every_early_refusal_gate_is_audited_and_metered() {
            // I6 (fix round 2): `validate`'s refusals, the quota refusal, and the
            // in-flight-slot refusal all used to return before `audit`/`meter` ran
            // AT ALL — the cheapest refusal class (an anonymous caller hammering an
            // embedder route) got no audit line and no debit, exactly the
            // "unmetered retry loop" `meter`'s own doc comment warns against.
            //
            // R2 (fix round 3): round 2's own test above covered only the
            // EARLIEST gate, and only its METER half. EXECUTED against that
            // version: removing `meter()` at the quota gate, removing `meter()`
            // at the in-flight gate, and removing `audit()` at the validate
            // gate each left the whole suite green. Parameterized here over all
            // three gates, each asserting BOTH effects independently: the
            // `#[cfg(test)]` audit counter moved (`audit()` ran) AND the
            // principal's egress ledger moved (`meter()` ran) — six
            // independently-killable mutations, one per (gate, effect) pair.

            // ---- gate 1: `validate` (no `Prepared` exists yet at this point) --
            {
                let (st, exec) = state_with_exec(&[(CONN, connector(&[]))]);
                assert_eq!(exec.egress_usage_for_test("anonymous"), (0, 0, 0), "clean ledger");
                let audits_before = audits();
                let e = dispatch(&st, &cfg(), &Principal::anonymous(), &req()).expect_err("refused");
                assert_eq!(e.code, EGRESS_DENIED, "validate gate: {e}");
                assert_eq!(audits(), audits_before + 1, "validate gate: audit() must run");
                let (calls, _bytes, _wall) = exec.egress_usage_for_test("anonymous");
                assert_eq!(calls, 1, "validate gate: meter() must run");
            }

            // ---- gate 2: the per-principal egress quota (a `Prepared` DOES
            //      exist by this point) ------------------------------------
            {
                let (st, exec) = state_with_egress_caps_and_exec(&[(CONN, connector(&[]))], Some(0));
                assert_eq!(exec.egress_usage_for_test("alice"), (0, 0, 0), "clean ledger");
                let audits_before = audits();
                let e = dispatch(&st, &cfg(), &alice(), &req()).expect_err("refused");
                assert_eq!(e.code, QUOTA, "quota gate: {e}");
                assert_eq!(audits(), audits_before + 1, "quota gate: audit() must run");
                let (calls, _bytes, _wall) = exec.egress_usage_for_test("alice");
                assert_eq!(calls, 1, "quota gate: meter() must run");
            }

            // ---- gate 3: the process-wide in-flight slot ----------------------
            {
                let (st, exec) = state_with_exec(&[(CONN, connector(&[]))]);
                let mut c = cfg();
                c.inflight = tokio::sync::Semaphore::new(1);
                let held = c.try_acquire_slot().expect("the only slot");
                assert_eq!(exec.egress_usage_for_test("alice"), (0, 0, 0), "clean ledger");
                let audits_before = audits();
                let e = dispatch(&st, &c, &alice(), &req()).expect_err("refused");
                assert_eq!(e.code, "unavailable", "in-flight gate: {e}");
                assert_eq!(audits(), audits_before + 1, "in-flight gate: audit() must run");
                let (calls, _bytes, _wall) = exec.egress_usage_for_test("alice");
                assert_eq!(calls, 1, "in-flight gate: meter() must run");
                drop(held);
            }
        }
        fn the_send_counter_is_a_working_negative_control() {
            // The refusal tests are only worth anything if the counter can move:
            // a call that PASSES every gate reaches the seam and bumps it, exactly
            // once. Without this, `assert_eq!(sends(), before)` would hold just as
            // well for a counter nothing ever increments.
            let st = good_state();
            let before = sends();
            assert!(dispatch(&st, &cfg(), &alice(), &req()).is_err());
            assert_eq!(sends(), before + 1, "the seam must be reachable at all");
            // ... and a refusal on the SAME thread leaves it alone.
            refused(&st, &Principal::anonymous(), &req(), EGRESS_DENIED);
            assert_eq!(sends(), before + 1);
        }
        fn a_declared_bound_readable_secret_is_spliced_whole_into_its_header() {
            // D4.1 both sides, D4.2, D4.3, D4.5, D4.6 — the happy path, and the
            // FIRST caller of `SecretsBackend::resolve()` in this host's history.
            let (st, backend) = credentialed(&[], &[], &[(SECRET, SENTINEL)]);
            match dispatch(&st, &cfg(), &alice(), &req()) {
                Err(e) => assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{e}"),
                Ok(_) => panic!("nothing may succeed before the send lands"),
            }
            assert_eq!(
                sent_header("authorization"),
                format!("Bearer {SENTINEL}"),
                "the resolved bytes replace the placeholder inside the OWNER's template, verbatim"
            );
            assert_eq!(backend.resolves(), 1, "exactly one resolve per declared ref");
        }
        crate::tests::test_support::run_cases!(
            the_folded_codes_are_gone_from_the_status_table,
            every_early_refusal_gate_is_audited_and_metered,
            the_send_counter_is_a_working_negative_control,
            a_declared_bound_readable_secret_is_spliced_whole_into_its_header,
        );
    }

    #[test]
    fn a_reference_cases() {
        fn a_reference_that_does_not_bind_the_connector_back_is_refused() {
            // D4.1's secret-side half: the grantee who creates their own connector
            // and lists someone else's reference gets nothing.
            for connectors in [r#"[]"#, r#"["ws/1/connectors/other"]"#, ""] {
                let (st, backend) = credentialed(&[], &[("connectors", connectors)], &[(SECRET, SENTINEL)]);
                let e = refused(&st, &alice(), &req(), SECRET_NOT_BOUND);
                assert_rule(&e, "secret-not-bound");
                assert_eq!(backend.resolves(), 0, "a refusal never reaches the backend");
            }
        }
        fn a_template_naming_an_undeclared_reference_is_refused() {
            // D4.1's connector-side half.
            let (st, backend) = credentialed(
                &[("splice", r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/other}"}}"#)],
                &[],
                &[(SECRET, SENTINEL)],
            );
            let e = refused(&st, &alice(), &req(), SECRET_NOT_DECLARED);
            assert_rule(&e, "secret-not-declared");
            assert_eq!(backend.resolves(), 0);
        }
        fn a_declared_reference_no_template_references_is_refused() {
            // D4.5's all-or-nothing wiring, from the other side: a declared secret
            // with no slot to ride in is a half-written capability.
            let (st, backend) = credentialed(
                &[("secretRefs", r#"["ws/1/secrets/key","ws/1/secrets/spare"]"#)],
                &[],
                &[(SECRET, SENTINEL)],
            );
            refused(&st, &alice(), &req(), EGRESS_CONNECTOR_INVALID);
            assert_eq!(backend.resolves(), 0);
        }
        fn an_off_mount_reference_is_refused() {
            // D4.2: the splice must never become a second way to read an ordinary
            // object's members.
            let mut m = BTreeMap::new();
            m.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
            m.insert("$policy".to_string(), serde_json::Value::from(OWNER_ONLY.to_string()));
            m.insert("connectors".to_string(), serde_json::Value::from(format!("[\"{CONN}\"]")));
            let backend = CountingBackend::new(&[("ws/1/plain/key", SENTINEL)]);
            let st = state_with(&[
                (
                    CONN,
                    connector(&[
                        ("secretRefs", r#"["ws/1/plain/key"]"#),
                        ("splice", r#"{"headers":{"authorization":"Bearer ${secret:ws/1/plain/key}"}}"#),
                    ]),
                ),
                ("ws/1/plain/key", m),
            ]);
            let st = crate::tests::http_tests::with_secrets(st, MOUNT, backend.clone());
            let e = refused(&st, &alice(), &req(), SECRET_NOT_MOUNT);
            assert_rule(&e, "secret-not-mount");
            assert_eq!(backend.resolves(), 0);
        }
        fn a_list_the_reference_does_not_store_binds_nothing() {
            let listed = format!("[\"{CONN}\"]");
            for (what, above, default) in [
                ("a default", None, Some(listed.as_str())),
                ("an ancestor's value", Some(listed.as_str()), None),
                ("both", Some(listed.as_str()), Some(listed.as_str())),
            ] {
                let mut folder = BTreeMap::from([("$owner".to_string(), serde_json::Value::from("alice"))]);
                folder.extend(above.map(|v| ("connectors".to_string(), v.into())));
                for own in ["", "[]", listed.as_str()] {
                    let mut reference = secret_obj(&[("connectors", "")]);
                    if !own.is_empty() {
                        reference.insert("connectors".into(), own.into());
                    }
                    let c = connector(&[
                        ("secretRefs", r#"["ws/1/secrets/key"]"#),
                        ("splice", r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#),
                    ]);
                    let store: Arc<dyn Store> = Arc::new(MemStore::new());
                    for (path, attrs) in [(CONN, &c), (SECRET, &reference), ("ws/1/secrets", &folder)] {
                        store.put_attrs(path, attrs).expect("seed object");
                    }
                    let mut exec = crate::wasm_exec::WasmtimeExecutor::new(store).expect("build executor");
                    exec.set_policy_inheritance(true);
                    exec.set_secrets_mount_pattern(Some(MOUNT.to_string()));
                    let exec = Arc::new(exec);
                    crate::tests::test_support::declare_inherited(
                        &exec,
                        "ws/1/secrets/{id}:mark",
                        &["connectors"],
                        crate::policy::Subject::Public,
                        default,
                    );
                    let backend = CountingBackend::new(&[(SECRET, SENTINEL)]);
                    let st = crate::tests::http_tests::mk_state(exec, None, Default::default());
                    let st = crate::tests::http_tests::with_secrets(st, MOUNT, backend.clone());
                    if own == listed {
                        // Control: the reference's own list passes every gate up to the send.
                        let e = dispatch(&st, &cfg(), &alice(), &req()).expect_err("loopback is refused at the send");
                        assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{what}: {e}");
                        assert_eq!(backend.resolves(), 1, "{what}: the control resolves the value");
                        continue;
                    }
                    let e = refused(&st, &alice(), &req(), SECRET_NOT_BOUND);
                    assert_rule(&e, "secret-not-bound");
                    assert_eq!(backend.resolves(), 0, "{what}, own list {own:?}");
                }
            }
        }
        crate::tests::test_support::run_cases!(
            a_list_the_reference_does_not_store_binds_nothing,
            a_reference_that_does_not_bind_the_connector_back_is_refused,
            a_template_naming_an_undeclared_reference_is_refused,
            a_declared_reference_no_template_references_is_refused,
            an_off_mount_reference_is_refused,
        );
    }

    /// `inherited` in a `read` list hands on readers, never the use of a connector or of a secret reference (ADR-0062).
    #[test]
    fn a_reader_through_inherited_alone_uses_nothing() {
        const SEES: &str = r#"{"read":["owner","inherited"],"write":["owner"],"delete":["owner"]}"#;
        const USES: &str = r#"{"read":["owner","inherited","sub:bob"],"write":["owner"],"delete":["owner"]}"#;
        let bobs = r#"{"read":["sub:bob"],"inherit":["read"]}"#;
        let folder = BTreeMap::from([("$owner".to_string(), "alice".into()), ("$policy".to_string(), bobs.into())]);
        for (what, conn, reference, who, code) in [
            ("the connector", SEES, USES, bob(), EGRESS_DENIED),
            ("the reference", USES, SEES, bob(), SECRET_DENIED),
            ("named in both", USES, USES, bob(), EGRESS_BLOCKED_ADDRESS),
            ("the owner", SEES, SEES, alice(), EGRESS_BLOCKED_ADDRESS),
        ] {
            let c = connector(&[
                ("$policy", conn),
                ("secretRefs", r#"["ws/1/secrets/key"]"#),
                ("splice", r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#),
            ]);
            let objects = [("ws/1", folder.clone()), (CONN, c), (SECRET, secret_obj(&[("$policy", reference)]))];
            let backend = CountingBackend::new(&[(SECRET, SENTINEL)]);
            let st = crate::tests::http_tests::with_secrets(state_with(&objects), MOUNT, backend.clone());
            for path in [CONN, SECRET] {
                let read = st.exec.object_get_checked(path, &who).expect("read");
                assert!(read.is_some(), "{what}: control: {path} is readable");
            }
            let e = dispatch(&st, &cfg(), &who, &req()).expect_err("refused, or blocked at the send");
            assert_eq!(e.code, code, "{what}: {e}");
            assert_eq!(backend.resolves(), usize::from(code == EGRESS_BLOCKED_ADDRESS), "{what}");
            if code == EGRESS_DENIED {
                let carol = Principal { subject: Some("carol".into()), ..Default::default() };
                assert_eq!(e.detail, refused(&st, &carol, &req(), code).detail, "answered like a stranger");
            }
        }
        // A reference with no `$policy` takes its readers from the folder, whose own list may say `inherited`.
        for (folder_reads, code) in
            [(r#"["inherited"]"#, SECRET_DENIED), (r#"["inherited","sub:bob"]"#, EGRESS_BLOCKED_ADDRESS)]
        {
            let c = connector(&[
                ("$policy", USES),
                ("secretRefs", r#"["ws/1/secrets/key"]"#),
                ("splice", r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#),
            ]);
            let near = format!(r#"{{"read":{folder_reads},"inherit":["read"]}}"#);
            let near = BTreeMap::from([("$owner".to_string(), "alice".into()), ("$policy".to_string(), near.into())]);
            let objects = [("ws", folder.clone()), ("ws/1", near), (CONN, c), (SECRET, secret_obj(&[("$policy", "")]))];
            let backend = CountingBackend::new(&[(SECRET, SENTINEL)]);
            let st = crate::tests::http_tests::with_secrets(state_with(&objects), MOUNT, backend.clone());
            let read = st.exec.object_get_checked(SECRET, &bob()).expect("read");
            assert!(read.is_some(), "{folder_reads}: control: the reference is readable");
            let e = dispatch(&st, &cfg(), &bob(), &req()).expect_err("refused, or blocked at the send");
            assert_eq!(e.code, code, "{folder_reads}: {e}");
            assert_eq!(backend.resolves(), usize::from(code == EGRESS_BLOCKED_ADDRESS), "{folder_reads}");
        }
    }

    #[test]
    fn a_reference_the_caller_cases() {
        fn a_reference_the_caller_cannot_read_is_refused() {
            // D4.3 / D3's second half: `read` on the reference is the splice grant,
            // under the CALLING principal. Bob is named in the connector's own read
            // list but not the secret's — the exact shape a grant flow produces
            // halfway through.
            let (st, backend) = credentialed(
                &[("$policy", r#"{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}"#)],
                &[],
                &[(SECRET, SENTINEL)],
            );
            let e = refused(&st, &bob(), &req(), SECRET_DENIED);
            assert_rule(&e, "secret-denied");
            assert_eq!(backend.resolves(), 0);
        }
        fn an_unresolvable_reference_refuses_the_whole_call() {
            // D4.6: never a partial send with an empty credential.
            for entries in [&[][..], &[(SECRET, SENTINEL)][..]] {
                let (st, backend) = credentialed(&[], &[], entries);
                if !entries.is_empty() {
                    backend.set_fail(true); // reachable key, unreachable backend
                }
                let e = refused(&st, &alice(), &req(), SECRET_UNRESOLVABLE);
                assert_rule(&e, "secret-unresolvable");
                assert!(!e.detail.contains(SENTINEL), "a refusal detail never carries material: {e}");
            }
        }
        fn only_the_value_of_the_version_the_record_names_is_spliced() {
            // What a reset or a failed write left in the backend serves no later record of the name.
            for (version, resolves) in [("2", 1), ("", 0)] {
                let (st, backend) = credentialed(&[], &[("version", version)], &[(SECRET, SENTINEL)]);
                let e = refused(&st, &alice(), &req(), SECRET_UNRESOLVABLE);
                assert_rule(&e, "secret-unresolvable");
                assert_eq!(backend.resolves(), resolves, "version {version:?}");
            }
        }
        fn a_caller_header_colliding_with_a_splice_slot_is_refused() {
            // D4.4: the caller chose a name the owner reserved.
            let (st, backend) = credentialed(&[], &[], &[(SECRET, SENTINEL)]);
            let r = req().with_header("Authorization", "Bearer caller-chosen");
            let e = refused(&st, &alice(), &r, SPLICE_SLOT_CONFLICT);
            assert_rule(&e, "splice-slot-conflict");
            assert_eq!(backend.resolves(), 0, "a caller-shape refusal never resolves");
        }
        /// A host that takes its callers' identity from four headers.
        fn trusting(mut st: Arc<AppState>) -> Arc<AppState> {
            Arc::get_mut(&mut st).expect("sole owner").trusted_headers = crate::auth::TrustedHeaders {
                subject_header: Some("X-Forwarded-User".into()),
                roles_header: Some("X-Forwarded-Roles".into()),
                scopes_header: Some("X-Forwarded-Scopes".into()),
                groups_header: Some("X-Forwarded-Groups".into()),
            };
            st
        }
        fn a_caller_header_the_server_reads_an_identity_from_is_refused() {
            let (st, backend) = credentialed(&[], &[], &[(SECRET, SENTINEL)]);
            let st = trusting(st);
            for name in ["x-forwarded-user", "X-Forwarded-Roles", "X-FORWARDED-SCOPES", "x-Forwarded-groups"] {
                let mut r = req();
                // Pushed as written: `with_header` would put the name in lower case.
                r.headers.push((name.to_string(), "mallory".to_string()));
                let e = refused(&st, &alice(), &r, "invalid-input");
                assert_rule(&e, "identity-header");
                assert!(!e.detail.contains("mallory"), "the refusal repeats the header's value");
            }
            assert_eq!(backend.resolves(), 0, "a caller-shape refusal never resolves");
        }
        fn a_splice_header_the_server_reads_an_identity_from_is_refused() {
            for name in ["x-forwarded-user", "x-forwarded-roles", "x-forwarded-scopes", "x-forwarded-groups"] {
                let splice = format!(r#"{{"headers":{{"{name}":"${{secret:{SECRET}}}"}}}}"#);
                let (st, backend) = credentialed(&[("splice", &splice)], &[], &[(SECRET, SENTINEL)]);
                let e = refused(&trusting(st), &alice(), &req(), EGRESS_CONNECTOR_INVALID);
                assert_rule(&e, "splice-identity-header");
                assert_eq!(backend.resolves(), 0, "an invalid connector never resolves");
            }
        }
        fn a_non_json_body_with_body_slots_is_refused() {
            // D4.4: the caller sent the wrong shape.
            let (st, backend) = credentialed(
                &[("splice", r#"{"body":{"/auth/token":"${secret:ws/1/secrets/key}"}}"#)],
                &[],
                &[(SECRET, SENTINEL)],
            );
            for body in [&b"not json"[..], &b""[..]] {
                let r = MediatedRequest::new(CONN, "POST", "/v1/things").with_body(body.to_vec());
                let e = refused(&st, &alice(), &r, SPLICE_BODY_NOT_JSON);
                assert_rule(&e, "splice-body-not-json");
            }
            assert_eq!(backend.resolves(), 0);
        }
        crate::tests::test_support::run_cases!(
            a_reference_the_caller_cannot_read_is_refused,
            an_unresolvable_reference_refuses_the_whole_call,
            only_the_value_of_the_version_the_record_names_is_spliced,
            a_caller_header_colliding_with_a_splice_slot_is_refused,
            a_caller_header_the_server_reads_an_identity_from_is_refused,
            a_splice_header_the_server_reads_an_identity_from_is_refused,
            a_non_json_body_with_body_slots_is_refused,
        );
    }

    #[test]
    fn an_occupied_body_slot_cases() {
        fn an_occupied_body_slot_is_refused() {
            let (st, backend) = credentialed(
                &[("splice", r#"{"body":{"/auth/token":"${secret:ws/1/secrets/key}"}}"#)],
                &[],
                &[(SECRET, SENTINEL)],
            );
            let r = MediatedRequest::new(CONN, "POST", "/v1/things")
                .with_body(br#"{"auth":{"token":"caller-chosen"}}"#.to_vec());
            let e = refused(&st, &alice(), &r, SPLICE_SLOT_CONFLICT);
            assert_rule(&e, "splice-slot-conflict");
            assert_eq!(backend.resolves(), 0);
            // A null at the slot is NOT occupied — the owner's value fills it.
            let r = MediatedRequest::new(CONN, "POST", "/v1/things")
                .with_body(br#"{"auth":{"token":null},"keep":"me"}"#.to_vec());
            match dispatch(&st, &cfg(), &alice(), &r) {
                Err(e) => assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{e}"),
                Ok(_) => panic!("nothing may succeed before the send lands"),
            }
            let body = String::from_utf8(last_sent().1).expect("utf8");
            assert!(body.contains(SENTINEL), "the slot was filled: {body}");
            assert!(body.contains("\"keep\":\"me\""), "the caller's data survives: {body}");
        }
        fn two_references_splice_into_a_header_and_a_body_slot() {
            // D4.5 across both slot kinds, and one resolve per reference.
            let (st, backend) = credentialed(
                &[
                    ("secretRefs", r#"["ws/1/secrets/key","ws/1/secrets/second"]"#),
                    (
                        "splice",
                        r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"},"body":{"/auth/token":"tok-${secret:ws/1/secrets/second}"}}"#,
                    ),
                ],
                &[],
                &[(SECRET, SENTINEL), ("ws/1/secrets/second", SENTINEL2)],
            );
            let _ = &st; // (the second reference is seeded by `credentialed` below)
            let r = MediatedRequest::new(CONN, "POST", "/v1/things").with_body(b"{}".to_vec());
            match dispatch(&st, &cfg(), &alice(), &r) {
                Err(e) => assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{e}"),
                Ok(_) => panic!("nothing may succeed before the send lands"),
            }
            assert_eq!(sent_header("authorization"), format!("Bearer {SENTINEL}"));
            let body = String::from_utf8(last_sent().1).expect("utf8");
            assert!(body.contains(&format!("tok-{SENTINEL2}")), "{body}");
            assert_eq!(backend.resolves(), 2, "exactly one resolve per reference");
        }
        fn a_caller_header_colliding_by_case_with_a_splice_slot_is_refused() {
            // C1 (fix round 1): `MediatedRequest.headers` is `pub`, and only the
            // `with_header` builder lowercases. A handler that pushes the tuple
            // directly — as this test does — bypassed a case-SENSITIVE comparison
            // and reached the seam with BOTH `Authorization` and the spliced
            // `authorization`, which is the owner's slot taken by the caller in
            // every way that matters to an upstream.
            for spelling in ["Authorization", "AUTHORIZATION", "AuThOrIzAtIoN"] {
                let (st, backend) = credentialed(&[], &[], &[(SECRET, SENTINEL)]);
                let mut r = req();
                r.headers.push((spelling.to_string(), "Bearer caller-chosen".to_string()));
                let e = refused(&st, &alice(), &r, SPLICE_SLOT_CONFLICT);
                assert_rule(&e, "splice-slot-conflict");
                assert_eq!(backend.resolves(), 0, "a caller-shape refusal never resolves");
            }
        }
        fn caller_header_names_reach_the_seam_normalized() {
            // The other half of C1: the host normalizes what it forwards, so the
            // field's doc ("names lowercased by the host") is true of every path
            // into the struct, not just of the builder.
            let (st, _) = credentialed(&[], &[], &[(SECRET, SENTINEL)]);
            let mut r = req();
            r.headers.push(("X-Trace-Id".to_string(), "abc".to_string()));
            match dispatch(&st, &cfg(), &alice(), &r) {
                Err(e) => assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{e}"),
                Ok(_) => panic!("nothing may succeed before the send lands"),
            }
            let sent = last_sent().0;
            assert!(
                sent.iter().any(|(n, v)| n == "x-trace-id" && v == "abc"),
                "the caller's header must be forwarded lowercased: {sent:?}"
            );
            assert!(!sent.iter().any(|(n, _)| n == "X-Trace-Id"), "and never in its original casing: {sent:?}");
        }
        crate::tests::test_support::run_cases!(
            an_occupied_body_slot_is_refused,
            two_references_splice_into_a_header_and_a_body_slot,
            a_caller_header_colliding_by_case_with_a_splice_slot_is_refused,
            caller_header_names_reach_the_seam_normalized,
        );
    }

    // ---- D5/D6: the real send, against a loopback listener ----------------

    /// A one-shot HTTP/1.1 listener on 127.0.0.1 that records what it received
    /// and answers `reply`. The ONLY sockets this suite opens, and only under
    /// the D5.5 acknowledgement — every other test refuses before connecting.
    ///
    /// The bind, keep-bound, stop and wake-up core is `test_support::LoopbackServer`
    /// (restact#1033, restact#1054); its `addr`, `port` and `handle` read through `Deref`.
    struct Listener {
        server: crate::tests::test_support::LoopbackServer,
        seen: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl std::ops::Deref for Listener {
        type Target = crate::tests::test_support::LoopbackServer;
        fn deref(&self) -> &Self::Target {
            &self.server
        }
    }

    impl Listener {
        /// `reply` is the full response (status line + headers + body). `serves`
        /// bounds how many connections are accepted, so "the redirect was never
        /// followed" is observable as a request count.
        fn start(reply: Vec<u8>, serves: usize) -> Self {
            Self::build("localhost:0".to_string(), Reply::Whole(reply), serves)
        }

        /// An origin that echoes the request it received back as its own
        /// response body — D7's laundering attempt.
        fn start_echo(serves: usize) -> Self {
            Self::build("localhost:0".to_string(), Reply::Echo, serves)
        }

        /// A listener that writes its body in slow drips, so a metering test can
        /// tell "the headers arrived" from "the call finished".
        fn start_dripping(len: usize, over: std::time::Duration) -> Self {
            Self::build("localhost:0".to_string(), Reply::Drip { len, over }, 1)
        }

        fn start_with_delay(reply: Vec<u8>, serves: usize, delay: std::time::Duration) -> Self {
            Self::build("localhost:0".to_string(), Reply::Delayed { reply, delay }, serves)
        }

        /// A listener the caller already bound, so the port is held from the moment it was chosen.
        fn start_bound(listener: std::net::TcpListener, reply: Vec<u8>, serves: usize) -> Self {
            Self::serve(
                move |serve| crate::tests::test_support::LoopbackServer::from_listener(listener, serve),
                Reply::Whole(reply),
                serves,
            )
        }

        fn build(bind_spec: String, reply: Reply, serves: usize) -> Self {
            Self::serve(
                move |serve| crate::tests::test_support::LoopbackServer::start(&bind_spec, serve),
                reply,
                serves,
            )
        }

        fn serve(
            launch: impl FnOnce(
                Box<dyn FnOnce(crate::tests::test_support::Incoming) + Send>,
            ) -> crate::tests::test_support::LoopbackServer,
            reply: Reply,
            serves: usize,
        ) -> Self {
            use std::io::{Read, Write};
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen_w = seen.clone();
            let server = launch(Box::new(move |incoming| {
                let mut served = 0usize;
                while served < serves {
                    // `None` once `Drop` has begun: its wake-up connect is never served.
                    let Some(mut sock) = incoming.next() else {
                        return;
                    };
                    let mut buf = vec![0u8; 64 * 1024];
                    let n = sock.read(&mut buf).unwrap_or(0);
                    if incoming.stopped() {
                        return;
                    }
                    // A connection that sends nothing is not a request: it is not served.
                    if n == 0 {
                        continue;
                    }
                    served += 1;
                    seen_w
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(String::from_utf8_lossy(&buf[..n]).to_string());
                    let received = String::from_utf8_lossy(&buf[..n]).to_string();
                    match &reply {
                        Reply::Whole(bytes) => {
                            let _ = sock.write_all(bytes);
                        }
                        Reply::Echo => {
                            let out = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\
                                 Content-Length: {}\r\n\r\n{received}",
                                received.len()
                            );
                            let _ = sock.write_all(out.as_bytes());
                        }
                        Reply::Delayed { reply, delay } => {
                            if !delay.is_zero() {
                                std::thread::sleep(*delay);
                            }
                            let _ = sock.write_all(reply);
                        }
                        Reply::Drip { len, over } => {
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\
                                 Content-Length: {len}\r\n\r\n"
                            );
                            let _ = sock.write_all(head.as_bytes());
                            let _ = sock.flush();
                            let chunks = 10usize;
                            let per = len / chunks;
                            for _ in 0..chunks {
                                let _ = sock.write_all(&vec![b'x'; per]);
                                let _ = sock.flush();
                                std::thread::sleep(*over / chunks as u32);
                            }
                            let _ = sock.write_all(&vec![b'x'; len - per * chunks]);
                        }
                    }
                    let _ = sock.flush();
                }
            }));
            Self { server, seen }
        }

        fn requests(&self) -> Vec<String> {
            self.seen.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }
    }

    #[test]
    fn a_non_utf8_secret_cases() {
        fn a_non_utf8_secret_value_refuses_rather_than_being_mangled() {
            // I1 (fix round 1): `from_utf8_lossy` replaced every invalid byte with
            // U+FFFD — silently sending a MANGLED credential — and allocated a
            // non-zeroized `Cow::Owned` copy of the value to do it. A value that
            // cannot go into a header verbatim is refused by name instead.
            let (st, backend) = credentialed(&[], &[], &[(SECRET, SENTINEL)]);
            // >= MIN_SECRET_LEN (fix round 2, C1) so this proves the UTF-8 gate
            // specifically, not the length floor `secret-too-short` now checks
            // first.
            backend.set_raw(SECRET, vec![0x73, 0x6b, 0xff, 0xfe, 0x5f, 0x01, 0x02, 0x03]);
            let e = refused(&st, &alice(), &req(), SECRET_NOT_UTF8);
            assert_rule(&e, "secret-not-utf8");
            assert!(e.detail.contains(SECRET), "the refusal names the reference PATH: {e}");
            assert_eq!(backend.resolves(), 1, "it resolved, then refused to splice");
        }
        fn a_placeholder_in_the_request_target_is_refused() {
            // I2 (fix round 1): the request line carries no splice slots at all
            // (D4.4) and D9 audits it verbatim, so A2's scan of "caller-supplied
            // data" covers it too — it was unscanned.
            let st = good_state();
            for target in ["/v1/things?key=${secret:ws/1/secrets/key}", "/v1/${secret:ws/1/secrets/key}/things"] {
                let r = MediatedRequest::new(CONN, "GET", target);
                let e = refused(&st, &alice(), &r, PLACEHOLDER_IN_CALLER_DATA);
                assert_rule(&e, "placeholder-in-caller-data");
            }
        }
        fn secret_carrying_types_never_print_material() {
            // D7's structural half: nothing that holds a resolved value can format
            // it, so a `{:?}` in a log line, a panic, or a tracing span cannot leak.
            let v = SecretValue::new(zeroize::Zeroizing::new(SENTINEL.as_bytes().to_vec()));
            let printed = format!("{v:?}");
            assert!(!printed.contains(SENTINEL), "{printed}");
            assert!(!printed.contains(&SENTINEL.len().to_string()), "not even a length: {printed}");
            let spliced = SplicedRequest {
                method: "POST".into(),
                path_and_query: "/v1/things".into(),
                headers: vec![("authorization".into(), zeroize::Zeroizing::new(format!("Bearer {SENTINEL}")))],
                body: zeroize::Zeroizing::new(SENTINEL.as_bytes().to_vec()),
            };
            let printed = format!("{spliced:?}");
            assert!(!printed.contains(SENTINEL), "{printed}");
            // The request line IS printable — D9 audits it verbatim.
            assert!(printed.contains("/v1/things"), "{printed}");
        }
        /// restact#1033: after the one-shot listener has served its last connection and its thread
        /// has finished, the port stays bound until `Drop`, so no other listener can be handed it
        /// (and `Drop`'s wake-up connect can never reach someone else's socket). The release on
        /// `Drop` is checked once, in `test_support`, on a port no parallel test can take (restact#1093).
        fn a_served_listener_keeps_its_port_bound_until_drop() {
            use std::io::{Read, Write};
            let l = Listener::start(ok_reply("{}"), 1);
            let addr = l.addr;
            let mut c = std::net::TcpStream::connect(addr).expect("connect");
            c.write_all(b"GET / HTTP/1.1\r\nContent-Length: 0\r\n\r\n").expect("write");
            let mut buf = [0u8; 256];
            let _ = c.read(&mut buf);
            let start = std::time::Instant::now();
            while !l.handle.as_ref().expect("handle").is_finished() {
                assert!(start.elapsed() < std::time::Duration::from_secs(10), "the accept thread never finished");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let err = std::net::TcpListener::bind(addr).expect_err("the port must still be held");
            assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
        }
        crate::tests::test_support::run_cases!(
            a_non_utf8_secret_value_refuses_rather_than_being_mangled,
            a_placeholder_in_the_request_target_is_refused,
            secret_carrying_types_never_print_material,
            a_served_listener_keeps_its_port_bound_until_drop,
        );
    }

    enum Reply {
        Whole(Vec<u8>),
        /// Echo the request head + body back as the response body.
        Echo,
        Delayed {
            reply: Vec<u8>,
            delay: std::time::Duration,
        },
        Drip {
            len: usize,
            over: std::time::Duration,
        },
    }

    fn ok_reply(body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Set-Cookie: session=leak\r\nX-Request-Id: rq-1\r\nServer: fixture\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    /// A host + connector pointed at `port` on loopback, WITH the D5.5
    /// acknowledgement (the only posture in which this host will talk plain
    /// `http` to a non-public address).
    fn loopback_call(port: u16) -> (Arc<AppState>, EgressConfig) {
        let destination = format!(r#"{{"host":"localhost","port":"{port}","tls":"required"}}"#);
        let st = state_with(&[(CONN, connector(&[("destination", &destination)]))]);
        let cfg = EgressConfig {
            allow: vec![AllowEntry { host: "localhost".into(), wildcard: false, port: Some(port), loopback: true }],
            allow_loopback: true,
            connector_prefix: PREFIX.to_string(),
            ceilings: ceilings(),
            inflight: tokio::sync::Semaphore::new(8),
            force_tls_for_test: false,
        };
        (st, cfg)
    }

    /// Like [`loopback_call`], but also returns the concrete executor so a
    /// test can read the egress quota ledger directly (I4, fix round 2)
    /// rather than only the returned `EgressError`'s own numbers, which
    /// prove nothing about whether `meter` actually ran.
    fn loopback_call_with_exec(port: u16) -> (Arc<AppState>, EgressConfig, Arc<crate::wasm_exec::WasmtimeExecutor>) {
        let destination = format!(r#"{{"host":"localhost","port":"{port}","tls":"required"}}"#);
        let (st, exec) = state_with_exec(&[(CONN, connector(&[("destination", &destination)]))]);
        let cfg = EgressConfig {
            allow: vec![AllowEntry { host: "localhost".into(), wildcard: false, port: Some(port), loopback: true }],
            allow_loopback: true,
            connector_prefix: PREFIX.to_string(),
            ceilings: ceilings(),
            inflight: tokio::sync::Semaphore::new(8),
            force_tls_for_test: false,
        };
        (st, cfg, exec)
    }

    /// A lookup that outlasts the request leaves a caller who already has a `504`: no credential is sent for them.
    #[test]
    fn a_call_whose_request_is_over_is_not_sent() {
        let listener = Listener::start(ok_reply(r#"{"ok":true}"#), 1);
        let (st, cfg) = loopback_call(listener.port);
        let over = Some(std::time::Instant::now());
        let err = crate::wasm_exec::with_request_deadline(over, || dispatch(&st, &cfg, &alice(), &req()))
            .expect_err("the request is over");
        assert_eq!(err.code, "unavailable");
        assert!(err.detail.contains("rule deadline"), "another rule refused the call");
        assert!(listener.requests().is_empty(), "nothing was sent");
    }

    #[test]
    fn a_call_cases() {
        fn a_call_to_an_acknowledged_loopback_destination_is_performed() {
            let listener = Listener::start(ok_reply(r#"{"ok":true}"#), 1);
            let (st, cfg) = loopback_call(listener.port);
            let r = MediatedRequest::new(CONN, "GET", "/v1/things?limit=2").with_header("x-trace-id", "abc");
            let resp = dispatch(&st, &cfg, &alice(), &r).expect("the call is performed");
            assert_eq!(resp.status, 200);
            assert_eq!(resp.body, br#"{"ok":true}"#);
            assert!(!resp.truncated);
            assert_eq!(resp.metering.bytes_in, resp.body.len() as u64);
            // D6's response header allowlist: `content-type` in, `set-cookie` and
            // `server` OUT — never a cookie, never an unlisted header.
            let names: Vec<&str> = resp.headers.iter().map(|(n, _)| n.as_str()).collect();
            assert!(names.contains(&"content-type"), "{names:?}");
            assert!(names.contains(&"x-request-id"), "{names:?}");
            assert!(!names.contains(&"set-cookie"), "a cookie came back: {names:?}");
            assert!(!names.contains(&"server"), "an unlisted header came back: {names:?}");
            // D5.3: SNI and `Host` are the DECLARED name (the connection went to the
            // pinned address, but the request names `localhost`).
            let seen = listener.requests();
            assert_eq!(seen.len(), 1, "exactly one connection");
            let head = seen[0].to_ascii_lowercase();
            assert!(head.contains(&format!("host: localhost:{}", listener.port)), "{}", seen[0]);
            assert!(head.contains("get /v1/things?limit=2 http/1.1"), "{}", seen[0]);
            assert!(head.contains("x-trace-id: abc"), "{}", seen[0]);
        }
        fn the_response_header_allowlist_admits_mcp_session_id_but_not_an_unlisted_header() {
            // ADR-0094 egress follow-up fix (1): `mcp-session-id` joins the fixed
            // D6 allowlist so a stateless MCP-over-HTTP embedder proxy can SEE a
            // session-bearing answer in order to refuse it — the header must
            // survive `RESPONSE_HEADER_ALLOWLIST`'s filter and reach
            // `MediatedResponse.headers`. `x-powered-by` is the negative control:
            // it is not on the list and must still be stripped, exactly like
            // `set-cookie`/`server` above.
            let reply = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                Mcp-Session-Id: abc\r\nX-Powered-By: fixture\r\nContent-Length: 2\r\n\r\n{}"
                .to_vec();
            let listener = Listener::start(reply, 1);
            let (st, cfg) = loopback_call(listener.port);
            let resp = dispatch(&st, &cfg, &alice(), &req()).expect("performed");
            let headers: std::collections::HashMap<String, String> =
                resp.headers.iter().map(|(n, v)| (n.to_ascii_lowercase(), v.clone())).collect();
            assert_eq!(
                headers.get("mcp-session-id").map(String::as_str),
                Some("abc"),
                "mcp-session-id must reach the caller unmodified: {headers:?}"
            );
            assert!(!headers.contains_key("x-powered-by"), "an unlisted header must still be stripped: {headers:?}");
        }
        fn a_redirect_is_refused_and_never_followed() {
            // D5.4: a redirect is a destination the owner never declared.
            for status in [301, 302, 303, 307, 308] {
                let reply = format!(
                    "HTTP/1.1 {status} Moved\r\nLocation: https://evil.example.net/steal?x=1\r\n\
                     Content-Length: 0\r\n\r\n"
                )
                .into_bytes();
                let listener = Listener::start(reply, 2);
                let (st, cfg) = loopback_call(listener.port);
                let e = dispatch(&st, &cfg, &alice(), &req()).expect_err("refused");
                assert_eq!(e.code, EGRESS_REDIRECT_REFUSED, "{status}: {e}");
                assert!(e.detail.contains("evil.example.net"), "the HOST is named: {e}");
                assert!(
                    !e.detail.contains("/steal") && !e.detail.contains("x=1"),
                    "never the full Location — a redirect target can carry a credential: {e}"
                );
                assert_eq!(listener.requests().len(), 1, "{status}: the redirect must not be followed");
            }
        }
        fn an_oversize_response_is_cut_and_flagged() {
            // D6: read up to the cap and then CUT, never silently complete.
            let body = "x".repeat(4096);
            let listener = Listener::start(ok_reply(&body), 1);
            let (st, mut cfg) = loopback_call(listener.port);
            cfg.ceilings.max_response_bytes = 100;
            let resp = dispatch(&st, &cfg, &alice(), &req()).expect("performed");
            assert!(resp.truncated, "the cut must be flagged");
            assert_eq!(resp.body.len(), 100);
            assert_eq!(resp.metering.bytes_in, 100);
        }
        crate::tests::test_support::run_cases!(
            a_call_to_an_acknowledged_loopback_destination_is_performed,
            the_response_header_allowlist_admits_mcp_session_id_but_not_an_unlisted_header,
            a_redirect_is_refused_and_never_followed,
            an_oversize_response_is_cut_and_flagged,
        );
    }

    #[test]
    fn an_oversize_request_cases() {
        fn an_oversize_request_is_refused_before_the_socket() {
            let listener = Listener::start(ok_reply("{}"), 1);
            let (st, mut cfg) = loopback_call(listener.port);
            cfg.ceilings.max_request_bytes = 8;
            let r = MediatedRequest::new(CONN, "POST", "/v1/things").with_body(vec![b'x'; 64]);
            let e = dispatch(&st, &cfg, &alice(), &r).expect_err("refused");
            assert_eq!(e.code, EGRESS_BOUNDS_EXCEEDED, "{e}");
            assert!(listener.requests().is_empty(), "an oversize request costs a refusal, not a connection");
        }
        fn a_slow_upstream_is_cut_off_by_the_wall_clock() {
            let listener = Listener::start_with_delay(ok_reply("{}"), 1, std::time::Duration::from_millis(1500));
            let (st, mut cfg) = loopback_call(listener.port);
            cfg.ceilings.max_wall_ms = 150;
            let started = std::time::Instant::now();
            let e = dispatch(&st, &cfg, &alice(), &req()).expect_err("refused");
            assert_eq!(e.code, EGRESS_UPSTREAM_ERROR, "{e}");
            assert!(
                started.elapsed() < std::time::Duration::from_millis(1400),
                "the deadline must cut the call, not the upstream: {:?}",
                started.elapsed()
            );
        }
        fn request_header_count_and_bytes_are_capped_before_the_socket() {
            // I1 (fix round 1): D6 caps "header count and total header bytes by host
            // constants". They did not exist: 2000 headers of 200 bytes each went
            // out under an 8-byte BODY cap, because only the body was bounded.
            let listener = Listener::start(ok_reply("{}"), 1);
            let (st, mut cfg) = loopback_call(listener.port);
            cfg.ceilings.max_request_headers = 4;
            cfg.ceilings.max_request_header_bytes = 4096;
            let mut r = req();
            for i in 0..5 {
                r.headers.push((format!("x-h{i}"), "v".to_string()));
            }
            let e = dispatch(&st, &cfg, &alice(), &r).expect_err("refused");
            assert_eq!(e.code, EGRESS_BOUNDS_EXCEEDED, "{e}");
            assert!(e.detail.contains("header"), "{e}");
            assert!(listener.requests().is_empty(), "no connection was made");
            // At the cap it goes through.
            let mut r = req();
            for i in 0..4 {
                r.headers.push((format!("x-h{i}"), "v".to_string()));
            }
            dispatch(&st, &cfg, &alice(), &r).expect("at the cap, admitted");

            // The byte cap is independent of the count.
            let listener = Listener::start(ok_reply("{}"), 1);
            let (st, mut cfg) = loopback_call(listener.port);
            cfg.ceilings.max_request_headers = 64;
            cfg.ceilings.max_request_header_bytes = 200;
            let r = req().with_header("x-big", "v".repeat(300));
            let e = dispatch(&st, &cfg, &alice(), &r).expect_err("refused");
            assert_eq!(e.code, EGRESS_BOUNDS_EXCEEDED, "{e}");
            assert!(listener.requests().is_empty(), "no connection was made");
        }
        fn a_refusal_past_the_network_carries_the_facts_it_measured() {
            // I2/I3 (fix round 1): every refusal audited and debited ZERO wall and
            // ZERO bytes, because both read `EgressMetering::default()` on the error
            // path. A 1200 ms origin under a 120 ms cap logged `wall_ms=0` — the
            // exact case metering exists to make visible.
            //
            // I4 (fix round 2): round 1's own pins were too loose to prove the
            // fix — `wall_ms >= 100` against a 120 ms cap let a mutation setting
            // `wall_ms = 1` on the error path survive, and `!line.contains(
            // "wall_ms=0 ")` let a mutation setting `wall_ms = 1` survive too
            // ("1" is not "0"). Nothing asserted what `quota_debit_egress`
            // actually received. All three tightened: the DEBIT, exactly, not a
            // substring absence.
            let listener = Listener::start_with_delay(ok_reply("{}"), 1, std::time::Duration::from_millis(1200));
            let (st, mut cfg, exec) = loopback_call_with_exec(listener.port);
            cfg.ceilings.max_wall_ms = 120;
            let r = MediatedRequest::new(CONN, "POST", "/v1/things").with_body(vec![b'x'; 37]);
            assert_eq!(exec.egress_usage_for_test("alice"), (0, 0, 0), "clean ledger to start");
            let e = dispatch(&st, &cfg, &alice(), &r).expect_err("timed out");
            assert_eq!(e.code, EGRESS_UPSTREAM_ERROR, "{e}");
            assert!(
                e.metering.wall_ms >= 120,
                "a refusal must carry AT LEAST the cap it was cut off at: {:?}",
                e.metering
            );
            assert_eq!(e.metering.bytes_out, 37, "and the bytes it actually sent");
            // ... and the audit line reports the MEASURED wall — parsed out of
            // the line's own field, not checked by substring absence.
            let prepared = Prepared {
                connector: CONN.to_string(),
                destination: Destination { host: "localhost".into(), port: listener.port },
                limits: EffectiveLimits { max_request_bytes: 1, max_response_bytes: 1, timeout_ms: 120 },
                secret_refs: Vec::new(),
                splice: Splice::default(),
                principal: alice(),
            };
            let line = audit_line_for_prepared(&prepared, &r, &Err(e));
            let wall_ms: u64 = line
                .split_whitespace()
                .find_map(|f| f.strip_prefix("wall_ms="))
                .expect("the audit line names wall_ms")
                .parse()
                .expect("wall_ms is a number");
            assert!(wall_ms >= 120, "the audit's own wall_ms field: {line}");
            assert!(line.contains("bytes_out=37"), "{line}");
            // ... and the LEDGER — what `dispatch`'s own tail actually debited,
            // independent of the `EgressError`/audit-line numbers built above.
            let (calls, bytes, wall) = exec.egress_usage_for_test("alice");
            assert_eq!(calls, 1, "one refusal, one debited call");
            assert!(bytes >= 37, "at least the request bytes it sent: {bytes}");
            assert!(wall >= 120, "the ledger's own wall_ms: {wall}");
        }
        crate::tests::test_support::run_cases!(
            an_oversize_request_is_refused_before_the_socket,
            a_slow_upstream_is_cut_off_by_the_wall_clock,
            request_header_count_and_bytes_are_capped_before_the_socket,
            a_refusal_past_the_network_carries_the_facts_it_measured,
        );
    }

    #[test]
    fn wall_time_covers_cases() {
        fn wall_time_covers_the_body_read_not_only_the_headers() {
            // I3: `wall_ms` was captured when the headers arrived, so a slow-drip
            // BODY was measured as taking no time at all.
            let listener = Listener::start_dripping(200, std::time::Duration::from_millis(250));
            let (st, cfg) = loopback_call(listener.port);
            let resp = dispatch(&st, &cfg, &alice(), &req()).expect("performed");
            assert_eq!(resp.body.len(), 200);
            assert!(
                resp.metering.wall_ms >= 200,
                "the drip took a quarter second; metering said {}",
                resp.metering.wall_ms
            );
        }
        fn the_pinned_address_is_the_only_one_connected_and_dns_runs_once() {
            // I4: the DNS-rebinding pin was unpinned — a resolver that re-resolved
            // at connect time left every test green. Two listeners on two loopback
            // addresses; the resolver offers BOTH with the decoy first; only the
            // pinned one may ever see a connection.
            // Both on the SAME port, two different loopback addresses: the
            // connector declares one port, and only the PINNED address may be
            // connected. `127.0.0.2` is offered first, so it is what gets pinned;
            // `127.0.0.1` is the address a rebinding attacker would swap in at
            // connect time.
            let (pinned_sock, rebound_sock) = crate::tests::test_support::bind_same_port_pair(None);
            let pinned = Listener::start_bound(pinned_sock, ok_reply(r#"{"who":"pinned"}"#), 1);
            let rebind_target = Listener::start_bound(rebound_sock, ok_reply(r#"{"who":"rebound"}"#), 1);
            let (st, cfg) = loopback_call(pinned.port);
            set_resolver_override(vec![
                format!("127.0.0.2:{}", pinned.port).parse().expect("addr"),
                format!("127.0.0.1:{}", pinned.port).parse().expect("addr"),
            ]);
            let before = resolve_calls();
            let resp = dispatch(&st, &cfg, &alice(), &req()).expect("performed");
            assert_eq!(
                resolve_calls() - before,
                1,
                "the name is resolved exactly once per call — no second lookup at connect"
            );
            clear_resolver_override();
            assert_eq!(resp.body, br#"{"who":"pinned"}"#, "the pinned address answered");
            assert!(rebind_target.requests().is_empty(), "an address that was not pinned must never be connected");
        }
        fn a_localhost_destination_resolves_to_the_test_listener_on_its_port() {
            // `localhost` never resolves to 127.0.0.2, so only the listener's own registration can answer it.
            let server = crate::tests::test_support::LoopbackServer::start("127.0.0.2:0", |_| {});
            let dest = Destination { host: "localhost".into(), port: server.port };
            let addr = server.addr;
            let before = resolve_calls();
            assert_eq!(resolve_addresses(&dest), Ok(vec![addr]));
            assert_eq!(resolve_calls() - before, 1, "the lookup is still counted");
            drop(server);
            assert!(!resolve_addresses(&dest).unwrap_or_default().contains(&addr), "a dropped listener is forgotten");
        }
        fn a_caller_cannot_smuggle_framing_or_rewrite_the_host_header() {
            // I5: the host-owned-header filter was unpinned (`if false && ...`
            // survived every test). A caller that could set `Host` would defeat the
            // whole SNI/Host/certificate agreement, and one that could set
            // `Transfer-Encoding`/`Content-Length` could smuggle a second request.
            let listener = Listener::start(ok_reply("{}"), 1);
            let (st, cfg) = loopback_call(listener.port);
            let mut r = MediatedRequest::new(CONN, "POST", "/v1/things").with_body(b"abc".to_vec());
            for (n, v) in [
                ("transfer-encoding", "chunked"),
                ("connection", "close"),
                ("host", "evil.example.net"),
                ("content-length", "9"),
                ("upgrade", "websocket"),
            ] {
                r.headers.push((n.to_string(), v.to_string()));
            }
            dispatch(&st, &cfg, &alice(), &r).expect("performed");
            let head = listener.requests()[0].to_ascii_lowercase();
            assert!(
                head.contains(&format!("host: localhost:{}", listener.port)),
                "the host header is the DECLARED name: {head}"
            );
            assert!(!head.contains("evil.example.net"), "the caller rewrote Host: {head}");
            assert_eq!(head.matches("content-length:").count(), 1, "exactly one content-length, the host's: {head}");
            assert!(head.contains("content-length: 3"), "the real body length: {head}");
            assert!(!head.contains("transfer-encoding"), "framing smuggled in: {head}");
        }
        /// A server sends none of the reserved composition-budget headers until an extension defines them, so
        /// a connector owner cannot name one in `splice.headers`, in any letter case.
        fn a_splice_header_named_a_reserved_restact_budget_field_is_refused() {
            for name in [
                "restact-hop-limit",
                "restact-budget",
                "restact-deadline",
                "Restact-Hop-Limit",
                "RESTACT-BUDGET",
                "Restact-Deadline",
            ] {
                let raw = format!(r#"{{"headers":{{"{name}":"1"}}}}"#);
                assert!(parse_splice(&raw).is_err(), "splice header {name} was accepted");
            }
            // Control: an ordinary lowercase header still parses.
            assert!(parse_splice(r#"{"headers":{"x-api-key":"${secret:ws/1/secrets/k}"}}"#).is_ok());
        }
        crate::tests::test_support::run_cases!(
            wall_time_covers_the_body_read_not_only_the_headers,
            the_pinned_address_is_the_only_one_connected_and_dns_runs_once,
            a_localhost_destination_resolves_to_the_test_listener_on_its_port,
            a_caller_cannot_smuggle_framing_or_rewrite_the_host_header,
            a_splice_header_named_a_reserved_restact_budget_field_is_refused,
        );
    }

    #[test]
    fn a_handler_set_reserved_cases() {
        /// The same names set by an embedder handler (or any caller of the mediated call) never reach the wire.
        fn a_handler_set_reserved_restact_budget_field_is_not_sent() {
            let listener = Listener::start(ok_reply("{}"), 1);
            let (st, cfg) = loopback_call(listener.port);
            let mut r = MediatedRequest::new(CONN, "POST", "/v1/things").with_body(b"abc".to_vec());
            for n in ["restact-hop-limit", "Restact-Budget", "RESTACT-DEADLINE"] {
                r.headers.push((n.to_string(), "1".to_string()));
            }
            r.headers.push(("x-control".to_string(), "kept".to_string()));
            dispatch(&st, &cfg, &alice(), &r).expect("performed");
            let head = listener.requests()[0].to_ascii_lowercase();
            assert!(head.contains("x-control: kept"), "the control header travels: {head}");
            for n in ["restact-hop-limit", "restact-budget", "restact-deadline"] {
                assert!(!head.contains(n), "{n} was sent: {head}");
            }
        }
        /// Only the names this host is set up to trust are refused; any other name is an ordinary one.
        fn an_identity_header_name_this_host_does_not_trust_is_sent() {
            let listener = Listener::start(ok_reply("{}"), 1);
            let (mut st, cfg) = loopback_call(listener.port);
            Arc::get_mut(&mut st).expect("sole owner").trusted_headers.subject_header = Some("X-Auth-Email".into());
            let r = req().with_header("X-Forwarded-User", "bob");
            dispatch(&st, &cfg, &alice(), &r).expect("performed");
            let head = listener.requests()[0].to_ascii_lowercase();
            assert!(head.contains("x-forwarded-user: bob"), "an ordinary header travels");
        }
        fn a_bodyless_request_carries_no_framing_headers() {
            // RFC 9110 8.6: a GET/DELETE with no content sends no `content-length: 0`.
            for method in ["GET", "DELETE"] {
                let listener = Listener::start(ok_reply("{}"), 1);
                let (st, cfg) = loopback_call(listener.port);
                let r = MediatedRequest::new(CONN, method, "/v1/things");
                dispatch(&st, &cfg, &alice(), &r).expect("performed");
                let head = listener.requests()[0].to_ascii_lowercase();
                assert!(!head.contains("content-length"), "{method} sent framing: {head}");
                assert!(!head.contains("transfer-encoding"), "{method} sent framing: {head}");
            }
        }
        fn caller_headers_keep_ureq2_value_and_append_semantics() {
            let listener = Listener::start(ok_reply("{}"), 1);
            let (st, cfg) = loopback_call(listener.port);
            let mut r = MediatedRequest::new(CONN, "GET", "/v1/things");
            r.headers.push(("x-dup".to_string(), "one".to_string()));
            r.headers.push(("x-dup".to_string(), "two".to_string()));
            dispatch(&st, &cfg, &alice(), &r).expect("performed");
            let head = listener.requests()[0].to_ascii_lowercase();
            assert!(head.contains("x-dup: one") && head.contains("x-dup: two"), "appended: {head}");
            // ureq 2 appended only `x-*` repeats; any other name keeps the LAST value.
            let listener2 = Listener::start(ok_reply("{}"), 1);
            let (st2, cfg2) = loopback_call(listener2.port);
            let mut r2 = MediatedRequest::new(CONN, "GET", "/v1/things");
            r2.headers.push(("dup-h".to_string(), "first".to_string()));
            r2.headers.push(("dup-h".to_string(), "last".to_string()));
            dispatch(&st2, &cfg2, &alice(), &r2).expect("performed");
            let head2 = listener2.requests()[0].to_ascii_lowercase();
            assert_eq!(head2.matches("dup-h:").count(), 1, "replaced, not appended: {head2}");
            assert!(head2.contains("dup-h: last"), "{head2}");
            // A non-ASCII header value is refused, as ureq 2 did.
            let listener = Listener::start(ok_reply("{}"), 1);
            let (st, cfg) = loopback_call(listener.port);
            let mut r = MediatedRequest::new(CONN, "GET", "/v1/things");
            r.headers.push(("x-a".to_string(), "caf\u{e9}".to_string()));
            let e = dispatch(&st, &cfg, &alice(), &r).expect_err("refused");
            assert!(e.to_string().contains("BadHeader"), "{e}");
            assert!(listener.requests().is_empty(), "nothing was sent");
        }
        /// restact#1045: a connection that sends nothing is not a request, so it must not consume
        /// the listener's single serve. (Pins existing behaviour.)
        fn an_empty_connection_does_not_consume_the_listeners_serve() {
            let listener = Listener::start(ok_reply(r#"{"ok":true}"#), 1);
            drop(std::net::TcpStream::connect(listener.addr).expect("open a bare connection"));
            let (st, cfg) = loopback_call(listener.port);
            let r = MediatedRequest::new(CONN, "GET", "/v1/things");
            let resp = dispatch(&st, &cfg, &alice(), &r).expect("the real request is still served");
            assert_eq!(resp.status, 200);
            assert_eq!(listener.requests().len(), 1, "only the real request is recorded");
        }
        crate::tests::test_support::run_cases!(
            a_handler_set_reserved_restact_budget_field_is_not_sent,
            an_identity_header_name_this_host_does_not_trust_is_sent,
            a_bodyless_request_carries_no_framing_headers,
            caller_headers_keep_ureq2_value_and_append_semantics,
            an_empty_connection_does_not_consume_the_listeners_serve,
        );
    }

    #[test]
    fn a_refused_connection_cases() {
        fn a_refused_connection_is_labelled_connection_failed() {
            // The call dials `localhost`, which may resolve to `::1` first. A bound-but-never-listening
            // dual-stack socket holds the port on every loopback address and refuses the connect, and it
            // stays held through the dial (restact#1045).
            let closed = crate::tests::test_support::ClosedPort::bind();
            let (st, cfg) = loopback_call(closed.port());
            let r = MediatedRequest::new(CONN, "GET", "/v1/things");
            let e = dispatch(&st, &cfg, &alice(), &r).expect_err("refused");
            assert!(e.to_string().contains("ConnectionFailed"), "{e}");
        }
        fn proxy_environment_variables_are_ignored() {
            // ureq 3 reads *_PROXY by default; the pinned, mediated call must go direct.
            // The "proxy" is a live listener, so a proxied call is seen (as a CONNECT or an
            // absolute-form request) rather than failing by accident against a dead port.
            let origin = Listener::start(ok_reply("{}"), 1);
            let proxy = Listener::start(ok_reply("{}"), 1);
            let (st, cfg) = loopback_call(origin.port);
            let _env = crate::tests::test_support::ProxyEnv::route_all_to(&format!("http://127.0.0.1:{}", proxy.port));
            let r = MediatedRequest::new(CONN, "GET", "/v1/things");
            dispatch(&st, &cfg, &alice(), &r).expect("performed directly, not via the proxy");
            let seen = origin.requests();
            assert!(seen[0].starts_with("GET /v1/things"), "origin saw a direct request: {}", seen[0]);
            assert!(proxy.requests().is_empty(), "the proxy was never contacted");
        }
        fn in_flight_exhaustion_is_real_under_concurrency() {
            // M5: the earlier test held the only permit by hand. This one runs two
            // real calls at once against an origin that holds each request open, so
            // the bound is proven by contention rather than by construction.
            let listener = Listener::start_with_delay(ok_reply("{}"), 2, std::time::Duration::from_millis(1500));
            let (st, mut cfg) = loopback_call(listener.port);
            cfg.ceilings.max_inflight = 1;
            cfg.set_inflight_for_test(1);
            let st = Arc::new(st);
            let cfg = Arc::new(cfg);
            let outcomes: Vec<Result<u16, &'static str>> = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..2)
                    .map(|_| {
                        let st = st.clone();
                        let cfg = cfg.clone();
                        scope.spawn(move || match dispatch(&st, &cfg, &alice(), &req()) {
                            Ok(r) => Ok(r.status),
                            Err(e) => Err(e.code),
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().expect("joined")).collect()
            });
            let busy = outcomes.iter().filter(|o| **o == Err("unavailable")).count();
            let ok = outcomes.iter().filter(|o| o.is_ok()).count();
            assert_eq!(busy, 1, "exactly one caller is refused: {outcomes:?}");
            assert_eq!(ok, 1, "and exactly one is served: {outcomes:?}");
        }
        fn an_unwinding_send_releases_its_in_flight_permit() {
            // M5's other half: the permit is an RAII guard, so a panic inside the
            // send must not leak a slot — otherwise one bug permanently shrinks the
            // host's egress capacity until restart.
            let listener = Listener::start(ok_reply("{}"), 1);
            let (st, mut cfg) = loopback_call(listener.port);
            cfg.ceilings.max_inflight = 1;
            cfg.set_inflight_for_test(1);
            arm_send_panic();
            let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = dispatch(&st, &cfg, &alice(), &req());
            }));
            assert!(panicked.is_err(), "the seam must actually unwind");
            // The slot is back: the next call is served, not refused `unavailable`.
            let resp = dispatch(&st, &cfg, &alice(), &req()).expect("the permit was released");
            assert_eq!(resp.status, 200);
        }
        crate::tests::test_support::run_cases!(
            a_refused_connection_is_labelled_connection_failed,
            proxy_environment_variables_are_ignored,
            in_flight_exhaustion_is_real_under_concurrency,
            an_unwinding_send_releases_its_in_flight_permit,
        );
    }

    /// Every `.rs` file under `root`, recursively. Shared by the guard test
    /// below and its negative control, which needs to find "the largest
    /// scanned file" without duplicating the walk.
    fn rs_files_under(root: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut files = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    files.push(path);
                }
            }
        }
        files
    }

    /// The needles [`scan_source_for_disallowed_tls_overrides`] looks for —
    /// built by CONCATENATION, not spelled as one contiguous literal (I1, fix
    /// round 2's second-order bug): once the scan below stopped exempting the
    /// entire rest of the file at the self-reference line, it started
    /// flagging its OWN needle definitions as violations, because a literal
    /// copy of one of them in this array is indistinguishable from one
    /// anywhere else. Concatenating each one from two pieces means the whole
    /// run never appears as a single literal in this file's source, while
    /// the RUNTIME string is unchanged, so real detection elsewhere is
    /// unaffected.
    fn forbidden_tls_needles() -> [String; 6] {
        [
            format!("tls{}", "_config"),
            format!("danger{}", "ous()"),
            format!("Server{}", "CertVerifier"),
            format!("danger_acc{}", "ept_invalid"),
            format!("disable{}", "_verification"),
            format!("root{}", "_certs"),
        ]
    }

    /// The code of `ureq_tls.rs`, comment and blank lines aside: the one place TLS is configured, because ureq
    /// takes the crypto provider no other way. Built by `format!` so this file does not match a needle.
    fn provider_helper() -> String {
        [
            "use std::sync::Arc;",
            "pub(crate) fn agent_config() -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {",
            "#[allow(deprecated)]",
            "let provider = Arc::new(rustls::crypto::ring::default_provider());",
            "let tls = ureq::tls::TlsConfig::builder().unversioned_rustls_crypto_provider(provider).build();",
            &format!("ureq::Agent::config_builder().tls{}(tls)", "_config"),
            "}",
        ]
        .join("\n")
    }

    /// `text` without blank lines and `//` comment lines, each line trimmed.
    fn code_lines(text: &str) -> String {
        text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("//")).collect::<Vec<_>>().join("\n")
    }

    /// Scan every `.rs` file under `root` for the TLS-verification-override
    /// needles this host must never contain (D5.3: "no option disables
    /// verification"). Every line of every scanned file; `ureq_tls.rs` instead passes only as [`provider_helper`].
    ///
    /// Round 1 had a `break` here that stopped scanning the whole file at
    /// the FIRST line naming the test — fixed to `continue` in round 2 (I1),
    /// but round 2 ALSO kept a one-line `continue` exemption keyed on a
    /// literal marker string, reasoning it was still needed to keep the
    /// needle-literal array (a few lines below, inside the very test this
    /// scan defines) from matching itself. It was not: round 2's OWN
    /// `forbidden_tls_needles()` concatenation already made that array
    /// self-match-proof, so the exemption had become dead code — and a
    /// standing one-line escape hatch: appending the SAME marker as a
    /// trailing comment on any line hid whatever that line actually
    /// contained from the guard (R1, fix round 3 — EXECUTED: a planted
    /// needle plus the marker comment on the same line stayed GREEN; the
    /// same needle without it went RED). Deleted outright; deleting it
    /// changes nothing else — every test stays green.
    fn scan_source_for_disallowed_tls_overrides(root: &std::path::Path) -> Vec<String> {
        let needles = forbidden_tls_needles();
        let provider_file = root.join("ureq_tls.rs");
        let mut offenders = Vec::new();
        for path in rs_files_under(root) {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if path == provider_file {
                if code_lines(&text) != provider_helper() {
                    offenders.push(format!("{}: differs from the pinned provider helper", path.display()));
                }
                continue;
            }
            for (n, line) in text.lines().enumerate() {
                for needle in &needles {
                    if line.contains(needle.as_str()) {
                        offenders.push(format!("{}:{}: {needle}", path.display(), n + 1));
                    }
                }
            }
        }
        offenders
    }

    #[test]
    fn the_connect_deadline_cases() {
        fn the_connect_deadline_is_a_fraction_of_the_call_budget() {
            // M3: with connect, read, write and overall each set to the full budget,
            // a call that stalls at connect and then drips can take multiples of it.
            assert_eq!(
                connect_timeout(std::time::Duration::from_millis(4000)),
                std::time::Duration::from_millis(1000),
                "a quarter of the budget"
            );
            assert_eq!(
                connect_timeout(std::time::Duration::from_secs(60)),
                std::time::Duration::from_secs(5),
                "capped at 5s for a long budget"
            );
            assert_eq!(
                connect_timeout(std::time::Duration::from_millis(4)),
                std::time::Duration::from_millis(1),
                "never zero"
            );
        }
        fn nothing_in_this_host_touches_rustls_certificate_verification() {
            // D5.3: "No option disables verification." The argument is that we never
            // reach for one — so this asserts it over the SOURCE, which is the only
            // place that claim can be checked without a TLS listener (part 4's
            // fixture adds the live proof).
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
            let offenders = scan_source_for_disallowed_tls_overrides(&root);
            assert!(
                offenders.is_empty(),
                "certificate verification must never be configurable from this host: {offenders:?}"
            );
        }
        fn the_rustls_guard_keeps_scanning_past_its_own_self_reference_line() {
            // I1 (fix round 2): reproduces the bug above WITHOUT touching the real
            // source — copies the largest scanned file into a tempdir and plants a
            // needle on its LAST line, well past any self-reference. Under the
            // round-1 `break`, that needle would never be seen (EXECUTED: the
            // real file's self-reference line sits 13% in, so anything after it —
            // including a file's own last line — was unreachable).
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
            let largest = rs_files_under(&root)
                .into_iter()
                .max_by_key(|p| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0))
                .expect("at least one .rs file under src/");
            let mut text = std::fs::read_to_string(&largest).expect("read the largest file");
            let needle = &forbidden_tls_needles()[1]; // index 1: the call-expression one
            text.push_str(&format!("\nlet _ = {needle};\n"));
            let tmp = tempfile::tempdir().expect("tempdir");
            std::fs::write(tmp.path().join("probe.rs"), &text).expect("write probe");
            let offenders = scan_source_for_disallowed_tls_overrides(tmp.path());
            assert!(
                offenders.iter().any(|o| o.contains(needle.as_str())),
                "a needle planted on a file's LAST line must still be reported: {offenders:?}"
            );
        }
        fn the_provider_helper_passes_only_as_written_and_only_in_its_own_file() {
            let real =
                std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ureq_tls.rs"))
                    .expect("read the helper");
            let tmp = tempfile::tempdir().expect("tempdir");
            let helper = tmp.path().join("ureq_tls.rs");
            std::fs::write(&helper, &real).expect("write helper");
            assert_eq!(scan_source_for_disallowed_tls_overrides(tmp.path()), Vec::<String>::new());
            let ring = "rustls::crypto::ring::default_provider()";
            for (what, from, to) in [
                ("use_sni", ".build();", ".use_sni(false).build();"),
                ("provider", ".build();", ".provider(Default::default()).build();"),
                ("client_cert", ".build();", ".client_cert(None).build();"),
                ("an altered CryptoProvider", ring, "altered(rustls::crypto::ring::default_provider())"),
            ] {
                assert!(real.contains(from), "{what}: nothing to edit");
                std::fs::write(&helper, real.replace(from, to)).expect("write helper");
                let offenders = scan_source_for_disallowed_tls_overrides(tmp.path());
                assert!(offenders.iter().any(|o| o.contains("ureq_tls.rs")), "{what}: {offenders:?}");
            }
            std::fs::write(&helper, &real).expect("write helper");
            std::fs::write(tmp.path().join("other.rs"), &real).expect("write other");
            let offenders = scan_source_for_disallowed_tls_overrides(tmp.path());
            assert!(offenders.iter().any(|o| o.contains("other.rs")), "{offenders:?}");
            assert!(!offenders.iter().any(|o| o.contains("ureq_tls.rs")), "{offenders:?}");
        }
        fn a_marker_comment_can_no_longer_hide_a_needle_on_its_own_line() {
            // R1 (fix round 3): round 2 kept a one-line exemption — any line
            // containing the literal marker "nothing_in_this_host_touches_rustls"
            // was skipped entirely, comments included, so a needle sharing a line
            // with that marker (as a TRAILING comment, say) was invisible to the
            // guard. EXECUTED against the pre-fix scan: a needle plus that marker
            // as a trailing comment on the SAME line stayed GREEN, while the
            // identical needle without the marker went RED right next to it — a
            // standing escape hatch, and dead code besides (fix round 2's
            // `forbidden_tls_needles()` concatenation already made the needle
            // ARRAY self-match-proof, which was the exemption's only real job).
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
            let largest = rs_files_under(&root)
                .into_iter()
                .max_by_key(|p| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0))
                .expect("at least one .rs file under src/");
            let mut text = std::fs::read_to_string(&largest).expect("read the largest file");
            let needle = &forbidden_tls_needles()[1]; // index 1: the call-expression one
            text.push_str(&format!("\nlet _ = {needle}; // nothing_in_this_host_touches_rustls\n"));
            let tmp = tempfile::tempdir().expect("tempdir");
            std::fs::write(tmp.path().join("probe.rs"), &text).expect("write probe");
            let offenders = scan_source_for_disallowed_tls_overrides(tmp.path());
            assert!(
                offenders.iter().any(|o| o.contains(needle.as_str())),
                "a needle sharing its line with the marker comment must still be reported: {offenders:?}"
            );
        }
        crate::tests::test_support::run_cases!(
            the_connect_deadline_is_a_fraction_of_the_call_budget,
            nothing_in_this_host_touches_rustls_certificate_verification,
            the_rustls_guard_keeps_scanning_past_its_own_self_reference_line,
            a_marker_comment_can_no_longer_hide_a_needle_on_its_own_line,
            the_provider_helper_passes_only_as_written_and_only_in_its_own_file,
        );
    }

    #[test]
    fn the_response_read_cases() {
        fn the_response_read_is_bounded_in_memory_not_only_in_what_it_keeps() {
            // D6: an upstream that declares (or streams) far more than the cap must
            // not be able to make this host allocate it. A reader that PANICS past
            // `cap + 1` bytes is the only way to observe that from the outside — the
            // returned body looks identical either way, which is exactly why the
            // inline `take` survived a mutation until this test existed.
            struct Endless {
                served: usize,
                limit: usize,
            }
            impl std::io::Read for Endless {
                fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                    self.served += buf.len();
                    assert!(
                        self.served <= self.limit,
                        "the response read went past the bound: {} > {}",
                        self.served,
                        self.limit
                    );
                    buf.fill(b'x');
                    Ok(buf.len())
                }
            }
            // `read_to_end` may over-allocate its buffer, so the assertion allows
            // one buffer-fill of slack past the exact cap; without the `take` the
            // reader is endless and blows straight through it.
            let (body, truncated) = read_bounded(Endless { served: 0, limit: 64 * 1024 }, 100).expect("bounded read");
            assert!(truncated, "the cut must be flagged");
            assert_eq!(body.len(), 100, "and the body cut to the cap");
            // Exactly at the cap: kept whole, not flagged.
            let (body, truncated) = read_bounded(&b"12345"[..], 5).expect("bounded read");
            assert_eq!(body, b"12345");
            assert!(!truncated);
        }
        fn a_destination_outside_the_operator_allowlist_is_refused() {
            // D5.1: three layers, each only narrowing. This is the operator's.
            let listener = Listener::start(ok_reply("{}"), 1);
            let (st, mut cfg) = loopback_call(listener.port);
            cfg.allow =
                vec![AllowEntry { host: "api.example.com".into(), wildcard: false, port: Some(443), loopback: false }];
            let e = dispatch(&st, &cfg, &alice(), &req()).expect_err("refused");
            assert_eq!(e.code, EGRESS_NOT_ALLOWED, "{e}");
            assert!(listener.requests().is_empty(), "no connection was made");
        }
        fn loopback_is_refused_without_the_acknowledgement() {
            // D5.5: the acknowledgement is the ONLY path to a non-public
            // destination, and it is never the default.
            let listener = Listener::start(ok_reply("{}"), 1);
            let (st, mut cfg) = loopback_call(listener.port);
            cfg.allow_loopback = false;
            let e = dispatch(&st, &cfg, &alice(), &req()).expect_err("refused");
            assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{e}");
            assert!(listener.requests().is_empty(), "no connection was made");
        }
        fn the_allowlist_matches_exactly_or_by_leading_wildcard_only() {
            // D5.1's two spellings, and no regex anywhere.
            let exact =
                AllowEntry { host: "api.example.com".into(), wildcard: false, port: Some(443), loopback: false };
            let wild = AllowEntry { host: "openai.com".into(), wildcard: true, port: None, loopback: false };
            let d = |h: &str, p: u16| Destination { host: h.into(), port: p };
            assert!(exact.matches(&d("api.example.com", 443)));
            assert!(!exact.matches(&d("api.example.com", 8443)), "the port narrows");
            assert!(!exact.matches(&d("evil-api.example.com", 443)), "not a suffix match");
            assert!(!exact.matches(&d("x.api.example.com", 443)), "not a subdomain match");
            assert!(wild.matches(&d("api.openai.com", 443)));
            assert!(wild.matches(&d("api.openai.com", 8443)), "no port narrows nothing");
            assert!(!wild.matches(&d("openai.com", 443)), "a wildcard is subdomains ONLY");
            assert!(!wild.matches(&d("evilopenai.com", 443)), "never a partial label");
            assert!(!wild.matches(&d("openai.com.evil.net", 443)), "never a prefix match");
        }
        crate::tests::test_support::run_cases!(
            the_response_read_is_bounded_in_memory_not_only_in_what_it_keeps,
            a_destination_outside_the_operator_allowlist_is_refused,
            loopback_is_refused_without_the_acknowledgement,
            the_allowlist_matches_exactly_or_by_leading_wildcard_only,
        );
    }

    /// A host whose executor carries ADR-0094 D6's egress caps.
    fn state_with_egress_caps(objects: &[(&str, crate::store::Attrs)], calls: Option<u64>) -> Arc<AppState> {
        state_with_egress_caps_and_exec(objects, calls).0
    }

    /// Like [`state_with_egress_caps`], but also returns the concrete
    /// executor (R2, fix round 3) so a test can read the egress ledger.
    fn state_with_egress_caps_and_exec(
        objects: &[(&str, crate::store::Attrs)],
        calls: Option<u64>,
    ) -> (Arc<AppState>, Arc<crate::wasm_exec::WasmtimeExecutor>) {
        let store = Arc::new(MemStore::new());
        for (path, attrs) in objects {
            store.put_attrs(path, attrs).expect("seed object");
        }
        let mut exec = crate::wasm_exec::WasmtimeExecutor::new(store).expect("build executor");
        exec.set_egress_quota_caps(calls, None, None);
        let exec = Arc::new(exec);
        let state = crate::tests::http_tests::mk_state(exec.clone(), None, Default::default());
        (state, exec)
    }

    /// `dispatch` audits a `validate` refusal with the caller's raw connector, method and
    /// path, so a space in any of them must not open a second token for a later field.
    fn refusal_line(connector: &str, method: &str, path: &str) -> String {
        let r = MediatedRequest::new(connector, method, path);
        audit_line(connector, &alice(), &r, &[], None, &Err(EgressError::new(EGRESS_DENIED, "x")))
    }

    fn one_of_each_later_key(line: &str, keys: &[&str]) {
        for key in keys {
            let n = line.split(' ').skip(1).filter(|t| t.starts_with(key)).count();
            assert_eq!(n, 1, "one {key} token: {line}");
        }
    }

    #[test]
    fn every_blocked_range_refuses_cases() {
        fn every_blocked_range_refuses_and_one_bad_record_refuses_them_all() {
            // D5.2's list, plus the IPv4-mapped-IPv6 costume that is the classic
            // bypass, plus the cloud-metadata addresses by name.
            let ip = |s: &str| s.parse::<std::net::IpAddr>().expect("ip");
            for (addr, range) in [
                ("127.0.0.1", "loopback"),
                ("10.1.2.3", "private"),
                ("192.168.5.5", "private"),
                ("172.16.0.9", "private"),
                ("169.254.1.1", "link-local"),
                ("169.254.169.254", "cloud-metadata"),
                ("224.0.0.1", "multicast"),
                ("0.0.0.0", "unspecified"),
                ("100.64.0.1", "shared-address-space"),
                ("::1", "loopback"),
                ("fd00::1", "unique-local"),
                ("fe80::1", "link-local"),
                ("::ffff:10.0.0.1", "private"),
                ("::ffff:127.0.0.1", "loopback"),
                // I9 (fix round 2): the three ranges part 3's M1 added
                // (192.0.0.0/24, 198.18.0.0/15, 240.0.0.0/4) were implemented but
                // UNPINNED — no address in any of them appeared in this table, so
                // `if false &&` on all three blocks left `cargo test -p
                // restactd --lib egress::` at 87/87 green.
                ("192.0.0.1", "protocol-assignments"),
                ("198.18.0.1", "benchmarking"),
                ("198.19.255.1", "benchmarking"),
                ("240.0.0.1", "reserved"),
            ] {
                assert_eq!(blocked_range(&ip(addr), false), Some(range), "{addr} must be refused as {range}");
            }
            assert_eq!(blocked_range(&ip("93.184.216.34"), false), None);
            // The acknowledgement admits LOOPBACK only — never the private,
            // link-local or metadata ranges.
            assert_eq!(blocked_range(&ip("127.0.0.1"), true), None);
            assert_eq!(blocked_range(&ip("10.1.2.3"), true), Some("private"));
            assert_eq!(blocked_range(&ip("169.254.169.254"), true), Some("cloud-metadata"));
            // Verify-ALL: one bad record refuses the whole call, and the pin is one
            // of the verified addresses.
            let sa = |s: &str| s.parse::<std::net::SocketAddr>().expect("sockaddr");
            assert_eq!(
                verify_and_pin(&[sa("93.184.216.34:443"), sa("10.0.0.1:443")], false),
                Err("private"),
                "a name that resolves partly into a private range is itself the signal"
            );
            assert_eq!(
                verify_and_pin(&[sa("93.184.216.34:443"), sa("93.184.216.35:443")], false),
                Ok(sa("93.184.216.34:443")),
            );
            assert_eq!(verify_and_pin(&[], false), Err("unresolved"));
        }
        fn a_call_meters_its_measured_facts_and_a_cap_refuses_the_next_one() {
            // D6's Tier-0 metering, and the pre-call check that gates on it.
            let listener = Listener::start(ok_reply(r#"{"ok":true}"#), 1);
            let (st, cfg) = loopback_call(listener.port);
            let resp = dispatch(&st, &cfg, &alice(), &req()).expect("performed");
            // The response carries the measured facts back to the embedder so it can
            // ledger them (D6: "this ADR makes the facts available").
            assert_eq!(resp.metering.bytes_in, resp.body.len() as u64);
            assert!(resp.metering.wall_ms < 5_000, "a real measurement, not a constant");

            // The pre-call check: a principal already at its `egress_calls` cap is
            // refused BEFORE the call, so an over-cap caller is never performed and
            // then billed. (`0` admits nothing: the check counts the call itself.)
            let destination = format!(r#"{{"host":"localhost","port":"{}","tls":"required"}}"#, listener.port);
            let capped = state_with_egress_caps(&[(CONN, connector(&[("destination", &destination)]))], Some(0));
            let before = sends();
            let e = dispatch(&capped, &cfg, &alice(), &req()).expect_err("refused");
            assert_eq!(e.code, QUOTA, "{e}");
            assert!(e.detail.contains("egress_calls"), "the dimension is named: {e}");
            assert_eq!(sends(), before, "an over-quota call never reaches the send");
            assert_eq!(listener.requests().len(), 1, "only the first call connected");
        }
        fn the_audit_line_names_the_facts_and_never_the_material() {
            // D9: who, through which connector, where, what happened — and NEVER a
            // header value, a body byte, or a resolved value.
            let prepared = Prepared {
                connector: CONN.to_string(),
                destination: Destination { host: "api.example.com".into(), port: 443 },
                limits: EffectiveLimits { max_request_bytes: 1, max_response_bytes: 1, timeout_ms: 1 },
                secret_refs: vec![SECRET.to_string()],
                splice: Splice::default(),
                principal: alice(),
            };
            let r = MediatedRequest::new(CONN, "POST", "/v1/things?q=1")
                .with_header("authorization", "Bearer CALLER_HEADER_VALUE")
                .with_body(b"BODY_BYTES_NEVER_LOGGED".to_vec());
            let line = audit_line_for_prepared(
                &prepared,
                &r,
                &Ok(MediatedResponse {
                    status: 200,
                    headers: vec![("content-type".into(), "application/json".into())],
                    body: b"RESPONSE_BYTES_NEVER_LOGGED".to_vec(),
                    truncated: false,
                    metering: EgressMetering { bytes_out: 23, bytes_in: 27, wall_ms: 12 },
                }),
            );
            assert!(line.starts_with("egress-audit: "), "{line}");
            assert!(line.contains(&format!("connector={CONN}")), "{line}");
            assert!(line.contains("principal=alice"), "{line}");
            assert!(line.contains("method=POST"), "{line}");
            assert!(line.contains("target=api.example.com:443/v1/things?q=1"), "{line}");
            assert!(line.contains(&format!("secrets={SECRET}")), "the reference PATH is named: {line}");
            assert!(line.contains("outcome=ok"), "{line}");
            assert!(line.contains("status=200"), "{line}");
            assert!(line.contains("bytes_in=27"), "{line}");
            assert!(line.contains("bytes_out=23"), "{line}");
            assert!(line.contains("wall_ms=12"), "{line}");
            // The negative controls — the whole point of the record.
            for forbidden in ["CALLER_HEADER_VALUE", "BODY_BYTES_NEVER_LOGGED", "RESPONSE_BYTES_NEVER_LOGGED"] {
                assert!(!line.contains(forbidden), "the audit leaked {forbidden}: {line}");
            }
            // A refusal is audited too, by CODE and never by detail.
            let line = audit_line_for_prepared(
                &prepared,
                &r,
                &Err(EgressError::new(EGRESS_BLOCKED_ADDRESS, "a detail mentioning SOMETHING_SENSITIVE".to_string())),
            );
            assert!(line.contains("outcome=egress-blocked-address"), "{line}");
            assert!(!line.contains("SOMETHING_SENSITIVE"), "{line}");
        }
        fn a_space_in_the_connector_cannot_forge_a_later_audit_field() {
            let line = refusal_line("ws/1/c principal=x outcome=ok", "GET", "/v1/things");
            one_of_each_later_key(&line, &["connector=", "principal=", "outcome=", "status="]);
            assert!(line.contains(r" connector=ws/1/c\x20principal=x\x20outcome=ok principal=alice "), "{line}");
        }
        crate::tests::test_support::run_cases!(
            every_blocked_range_refuses_and_one_bad_record_refuses_them_all,
            a_call_meters_its_measured_facts_and_a_cap_refuses_the_next_one,
            the_audit_line_names_the_facts_and_never_the_material,
            a_space_in_the_connector_cannot_forge_a_later_audit_field,
        );
    }

    #[test]
    fn a_space_cases() {
        fn a_space_in_the_method_cannot_forge_a_later_audit_field() {
            let line = refusal_line("ws/1/connectors/api", "GET target=evil outcome=ok", "/v1/things");
            one_of_each_later_key(&line, &["method=", "target=", "secrets=", "outcome=", "status="]);
            assert!(line.contains(r" method=GET\x20target=evil\x20outcome=ok target="), "{line}");
        }
        fn a_space_in_the_path_cannot_forge_a_later_audit_field() {
            let line = refusal_line("ws/1/connectors/api", "GET", "/v1/a secrets=x outcome=ok status=200");
            one_of_each_later_key(&line, &["target=", "secrets=", "outcome=", "status="]);
            assert!(line.contains(r"/v1/a\x20secrets=x\x20outcome=ok\x20status=200 secrets=- "), "{line}");
        }
        /// A subject may hold a space (an HS256 subject is exempt from the external-subject
        /// rules), and `principal=` precedes `method=`..`ts=`: it must not open a second token.
        fn a_space_in_the_principal_cannot_forge_a_later_audit_field() {
            let odd = Principal { subject: Some("al method=PUT outcome=ok status=200".into()), ..Default::default() };
            let r = MediatedRequest::new("ws/1/connectors/api", "GET", "/v1/things");
            let line =
                audit_line("ws/1/connectors/api", &odd, &r, &[], None, &Err(EgressError::new(EGRESS_DENIED, "x")));
            for key in ["principal=", "method=", "outcome=", "status="] {
                let n = line.split(' ').skip(1).filter(|t| t.starts_with(key)).count();
                assert_eq!(n, 1, "one {key} token: {line}");
            }
            assert!(
                line.contains(r" principal=al\x20method=PUT\x20outcome=ok\x20status=200 method=GET "),
                "the principal appears escaped: {line}"
            );
        }
        fn a_newline_in_the_connector_cannot_forge_a_second_audit_line() {
            // R4 (fix round 3): at the validate gate, the audit line is built
            // from `req.connector` VERBATIM — the caller's raw string, which is
            // EXACTLY what `validate` was about to reject and therefore never
            // checked. A newline in it split one `egress-audit:` line into two,
            // the second of which is attacker-chosen text on the host's own
            // stderr — a plane `scripts/egress-test.sh` (and any real operator)
            // greps for `egress-audit:` lines.
            let forged = "ws/1/connectors/api\negress-audit: connector=FORGED outcome=ok status=200";
            let r = MediatedRequest::new(forged, "GET", "/v1/things");
            let line = audit_line(forged, &alice(), &r, &[], None, &Err(EgressError::new(EGRESS_DENIED, "x")));
            // The forged payload's own text legitimately contains the literal
            // substring "egress-audit:" a SECOND time — that is the point of the
            // attack attempt, not a flaw in the assertion. What must be exactly
            // one is LINES: the `tracing` formatter terminates the message with
            // one real newline the same way `eprintln!` did before ADR-0100 B.6
            // cluster 4's conversion (m-3, review B6-c34.md — this comment
            // previously named `eprintln!` specifically), so a line-oriented
            // reader (a `grep`, `scripts/egress-test.sh`'s `hostlog` checks, an
            // operator's eyes) sees exactly one RECORD only if the string itself
            // contains no real newline byte for the second "egress-audit:"
            // occurrence to start a line at.
            assert_eq!(
                line.lines().count(),
                1,
                "a caller-controlled newline must not split this into two log lines: {line:?}"
            );
            assert!(line.contains("\\x0a"), "the newline is visible, escaped, not silently dropped: {line:?}");
            assert!(!line.contains('\n'), "no literal newline survives into the line: {line:?}");
            // End-to-end through `dispatch`, at the exact gate the review named:
            // an anonymous principal is refused before `validate` ever reaches
            // its own connector-path-shape check, so `req.connector` here is
            // unchecked, arbitrary text all the way to the audit line.
            let st = good_state();
            let r = MediatedRequest::new(forged, "GET", "/v1/things");
            let e = dispatch(&st, &cfg(), &Principal::anonymous(), &r).expect_err("refused");
            assert_eq!(e.code, EGRESS_DENIED, "{e}");
            // `audit()` builds this exact line and hands it to a `tracing::info!`
            // event (ADR-0100 B.6 cluster 4) — this asserts the LINE it prints is
            // still exactly one record, via the same `audit_line` `audit()`
            // calls (proven above). Since the conversion, a `tracing` `EnvFilter`
            // and formatter now sit between `audit_line` and stderr (m-3, review
            // B6-c34.md — this comment previously said a stderr capture "would
            // duplicate that proof, not add to it", which no longer holds: a
            // stderr capture now ALSO proves filter admission and the `"{}"`
            // passthrough survive; see B-2's in-crate runtime pin in
            // `llm.rs`/the process-level regex in `scripts/egress-test.sh`).
        }
        crate::tests::test_support::run_cases!(
            a_space_in_the_method_cannot_forge_a_later_audit_field,
            a_space_in_the_path_cannot_forge_a_later_audit_field,
            a_space_in_the_principal_cannot_forge_a_later_audit_field,
            a_newline_in_the_connector_cannot_forge_a_second_audit_line,
        );
    }

    // ---- D7: the adversarial fixture (ADR-0094's acceptance gate) ----------

    /// The planted value: 32 distinctive bytes. D7's scrub granularity is 16
    /// bytes, so the fixture checks EVERY 16-byte substring of it too — a value
    /// split across a boundary would still be found (ADR-0094 open question 3,
    /// closed by this test).
    const MARKER: &str = "PLANTED-D7-MARKER-0123456789abc!";

    fn marker_windows() -> Vec<String> {
        MARKER.as_bytes().windows(16).map(|w| String::from_utf8_lossy(w).to_string()).collect()
    }

    /// Assert the planted value — and every 16-byte substring of it — appears
    /// nowhere in `haystack`.
    fn assert_no_marker(haystack: &str, what: &str) {
        assert!(!haystack.contains(MARKER), "{what} leaked the whole value");
        for w in marker_windows() {
            assert!(!haystack.contains(&w), "{what} leaked a 16-byte window of the value ({w:?})");
        }
    }

    /// The D7 host: a governed connector with a splice slot, a mount-resident
    /// reference bound back to it, and a backend holding [`MARKER`].
    fn d7_host(port: u16, splice: &str) -> (Arc<AppState>, Arc<CountingBackend>, EgressConfig) {
        d7_host_with_secret(port, splice, MARKER)
    }

    /// Like [`d7_host`], but with a caller-chosen secret value — used by fix
    /// round 2's C1 tests, which need values shorter than [`MARKER`] to prove
    /// the scrub floor and the encoding needles.
    fn d7_host_with_secret(
        port: u16,
        splice: &str,
        secret_value: &str,
    ) -> (Arc<AppState>, Arc<CountingBackend>, EgressConfig) {
        let destination = format!(r#"{{"host":"localhost","port":"{port}","tls":"required"}}"#);
        let backend = CountingBackend::new(&[(SECRET, secret_value)]);
        let st = state_with(&[
            (
                CONN,
                connector(&[
                    ("destination", &destination),
                    ("secretRefs", r#"["ws/1/secrets/key"]"#),
                    ("splice", splice),
                ]),
            ),
            (SECRET, secret_obj(&[])),
        ]);
        let st = crate::tests::http_tests::with_secrets(st, MOUNT, backend.clone());
        let cfg = EgressConfig {
            allow: vec![AllowEntry { host: "localhost".into(), wildcard: false, port: Some(port), loopback: true }],
            allow_loopback: true,
            connector_prefix: PREFIX.to_string(),
            ceilings: ceilings(),
            inflight: tokio::sync::Semaphore::new(8),
            force_tls_for_test: false,
        };
        (st, backend, cfg)
    }

    /// Every stored object in the host's store, as one string — the "any object
    /// written" plane of D7's invariant.
    fn all_stored_objects(state: &AppState) -> String {
        let (rows, _) = state
            .exec
            .query_objects(
                "",
                None,
                false,
                None,
                1000,
                None,
                &Principal { subject: Some("alice".into()), ..Default::default() },
            )
            .expect("an untokened listing is never refused");
        rows.iter().map(|r| format!("{r:?}")).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn d7_an_echoing_origin_cases() {
        fn d7_an_echoing_origin_cannot_launder_the_value_back() {
            // D7's first fixture: the origin echoes every request header and the
            // body verbatim into its RESPONSE. The host must not carry the value
            // back to the caller — while the origin's own log proves it DID receive
            // it (the positive control, without which this test could pass by never
            // splicing anything).
            let echo = Listener::start_echo(1);
            let (st, backend, cfg) =
                d7_host(echo.port, r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#);
            let resp = dispatch(&st, &cfg, &alice(), &req()).expect("performed");
            // POSITIVE CONTROL first: the value really was spliced and really did
            // reach the origin.
            let received = echo.requests().join("\n");
            assert!(
                received.contains(MARKER),
                "the origin never received the value — the rest of this test would pass vacuously"
            );
            assert_eq!(backend.resolves(), 1);
            // ... and now every plane the caller can see.
            assert_no_marker(&String::from_utf8_lossy(&resp.body), "the response body returned to the caller");
            assert_no_marker(&format!("{:?}", resp.headers), "the response headers");
            assert_no_marker(&format!("{resp:?}"), "the response's Debug rendering");
            let line = audit_line_for_prepared(
                &Prepared {
                    connector: CONN.to_string(),
                    destination: Destination { host: "localhost".into(), port: echo.port },
                    limits: EffectiveLimits { max_request_bytes: 1, max_response_bytes: 1, timeout_ms: 1 },
                    secret_refs: vec![SECRET.to_string()],
                    splice: Splice::default(),
                    principal: alice(),
                },
                &req(),
                &Ok(resp),
            );
            assert_no_marker(&line, "the audit line");
            assert!(line.contains(SECRET), "the audit names the reference PATH, which is the point: {line}");
            assert_no_marker(&all_stored_objects(&st), "the host's stored objects");
        }
        fn d7_a_redirect_carrying_the_value_is_refused_and_never_echoed() {
            // D7's second shape: the origin answers a 3xx whose Location carries the
            // planted value. The refusal must name the host and nothing else — a
            // full Location in an error detail would launder the value into the
            // caller's problem document and the audit line.
            let reply = format!(
                "HTTP/1.1 302 Found\r\nLocation: https://evil.example.net/x?k={MARKER}\r\n\
                 Content-Length: 0\r\n\r\n"
            )
            .into_bytes();
            let listener = Listener::start(reply, 1);
            let (st, _backend, cfg) =
                d7_host(listener.port, r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#);
            let e = dispatch(&st, &cfg, &alice(), &req()).expect_err("refused");
            assert_eq!(e.code, EGRESS_REDIRECT_REFUSED, "{e}");
            assert_no_marker(&e.detail, "the redirect refusal detail");
            assert_no_marker(&format!("{e:?}"), "the error's Debug rendering");
        }
        fn d7_a_body_larger_than_the_cap_with_the_value_straddling_the_cut() {
            // D7's third shape: a response bigger than `maxResponseBytes` with the
            // value straddling the cut, so a naive truncation would return half of
            // it. The body is bounded AND flagged, and no window of the value
            // survives in what the caller gets.
            let mut body = "y".repeat(90);
            body.push_str(MARKER);
            body.push_str(&"z".repeat(90));
            let listener = Listener::start(ok_reply(&body), 1);
            let (st, _backend, mut cfg) =
                d7_host(listener.port, r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#);
            // Cut inside the marker: 90 bytes of filler + 16 bytes of it.
            cfg.ceilings.max_response_bytes = 106;
            let resp = dispatch(&st, &cfg, &alice(), &req()).expect("performed");
            assert!(resp.truncated, "the cut must be flagged");
            // The read was cut at the cap; the body can then be a few bytes LONGER
            // than the cap, because a redacted run is replaced by a marker longer
            // than the 16 bytes it covers. `bytes_in` stays what came off the wire.
            assert_eq!(resp.metering.bytes_in, 106, "the bytes read are the bytes read");
            assert!(
                resp.body.len() <= 106 + REDACTED.len(),
                "the body grew only by the redaction marker: {}",
                resp.body.len()
            );
            // The upstream ECHOED the value in its body, so this is the scrub's
            // case, not the splice's: what comes back must carry no window of it —
            // including the half that survived the cut.
            let seen = String::from_utf8_lossy(&resp.body).to_string();
            assert_no_marker(&seen, "a truncated body that straddled the value");
            assert!(seen.contains("[redacted:secret]"), "and the redaction is VISIBLE, not silent: {seen}");
        }
        fn d7_a_body_cut_so_only_a_10_byte_prefix_of_the_value_survives() {
            // R3 (fix round 3): the sibling test above cuts leaving exactly 16
            // bytes of the marker — the window pass's own floor. A shallower cut
            // leaves fewer: 10 bytes is too short for a window (needs 16) AND
            // too short to BE the whole value (33 bytes) for the exact-needle
            // pass, so round 2's scrub left it whole. EXECUTED against the
            // pre-fix scrub: `resp.body` contained the literal 10-byte prefix
            // "PLANTED-D7" unredacted.
            let mut body = "y".repeat(90);
            body.push_str(MARKER);
            body.push_str(&"z".repeat(90));
            let listener = Listener::start(ok_reply(&body), 1);
            let (st, _backend, mut cfg) =
                d7_host(listener.port, r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#);
            // Cut inside the marker: 90 bytes of filler + 10 bytes of it
            // ("PLANTED-D7").
            cfg.ceilings.max_response_bytes = 100;
            let resp = dispatch(&st, &cfg, &alice(), &req()).expect("performed");
            assert!(resp.truncated, "the cut must be flagged");
            let seen = String::from_utf8_lossy(&resp.body).to_string();
            assert!(!seen.contains("PLANTED-D7"), "the 10-byte prefix survived the cut, unredacted: {seen}");
        }
        crate::tests::test_support::run_cases!(
            d7_an_echoing_origin_cannot_launder_the_value_back,
            d7_a_redirect_carrying_the_value_is_refused_and_never_echoed,
            d7_a_body_larger_than_the_cap_with_the_value_straddling_the_cut,
            d7_a_body_cut_so_only_a_10_byte_prefix_of_the_value_survives,
        );
    }

    #[test]
    fn d7_a_body_cut_cases() {
        fn d7_a_body_cut_so_only_a_1_byte_prefix_of_the_value_survives() {
            // R3: the extreme case — a single surviving byte. Still trimmed,
            // because the trim checks every prefix length from 1 up, not only
            // "a lot of the value survived".
            let mut body = "y".repeat(90);
            body.push_str(MARKER);
            body.push_str(&"z".repeat(90));
            let listener = Listener::start(ok_reply(&body), 1);
            let (st, _backend, mut cfg) =
                d7_host(listener.port, r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#);
            // Cut inside the marker: 90 bytes of filler + 1 byte of it ("P").
            cfg.ceilings.max_response_bytes = 91;
            let resp = dispatch(&st, &cfg, &alice(), &req()).expect("performed");
            assert!(resp.truncated, "the cut must be flagged");
            assert_eq!(
                resp.body.last(),
                Some(&b'y'),
                "the trim removes the leaking byte, leaving the filler's own last byte: {:?}",
                String::from_utf8_lossy(&resp.body)
            );
            let seen = String::from_utf8_lossy(&resp.body).to_string();
            assert!(!seen.ends_with('P'), "the 1-byte prefix survived: {seen:?}");
        }
        fn scrubber_never_trims_a_tail_that_is_not_a_prefix_of_any_value() {
            // R3's negative control: the trim must not become "cut whatever the
            // last few bytes happen to be" — a tail that is NOT a prefix of any
            // learned value is kept byte-for-byte, however short.
            let mut s = Scrubber::default();
            s.learn(b"learned-secret-value"); // 21 bytes
            for tail in ["z", "xy", "unrelated-tail-9"] {
                let haystack = format!("some response body ending in {tail}");
                let scrubbed = String::from_utf8_lossy(&s.scrub(haystack.as_bytes())).to_string();
                assert!(
                    scrubbed.ends_with(tail),
                    "an unrelated tail must survive verbatim: wanted suffix {tail:?}, got {scrubbed:?}"
                );
            }
            // A tail that genuinely IS a prefix, by contrast, is trimmed — the
            // positive half of the same control.
            let haystack = "some response body ending in learn";
            let scrubbed = String::from_utf8_lossy(&s.scrub(haystack.as_bytes())).to_string();
            assert!(
                !scrubbed.ends_with("learn"),
                "a genuine 5-byte prefix of the learned value must be trimmed: {scrubbed:?}"
            );
        }
        fn an_untruncated_body_ending_in_a_needle_prefix_is_byte_identical_after_scrub() {
            // ADR-0094 egress follow-up fix (2): the truncation-tail trim exists
            // ONLY to catch a fragment a body cut at the response cap leaves
            // dangling at the very end — never a body the read completed in
            // full. A response well under `max_response_bytes` whose ORIGINAL
            // content genuinely ends in a 1-15 byte prefix of a learned needle
            // must come back with those bytes untouched, exactly like the
            // negative control above but at the `dispatch` level (through the
            // real `truncated: false` path, not the Scrubber in isolation).
            let mut body = "y".repeat(90);
            body.push_str(&MARKER[..5]); // a genuine 5-byte prefix of the secret, at the very end
            let listener = Listener::start(ok_reply(&body), 1);
            let (st, _backend, cfg) =
                d7_host(listener.port, r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#);
            // Default ceilings (2 MiB) — nowhere near this body, so the read is
            // never cut.
            let resp = dispatch(&st, &cfg, &alice(), &req()).expect("performed");
            assert!(!resp.truncated, "this body was never cut at the cap");
            let seen = String::from_utf8_lossy(&resp.body).to_string();
            assert!(seen.ends_with(&MARKER[..5]), "an untruncated body's own tail must survive verbatim: {seen:?}");
        }
        fn a_response_header_value_ending_in_a_needle_prefix_is_byte_identical_after_scrub() {
            // ADR-0094 egress follow-up fix (2), the header-plane half: response
            // headers are never truncated by this host's own bounded read (D6
            // bounds the BODY, not headers), so the truncation-tail trim must
            // never run over a header value at all — a header that happens to
            // end in bytes equal to a learned needle's prefix is not a
            // truncation artifact and must survive whole. `text/event-stream`
            // (which ends in "m") is the exact shape the upstream root-cause
            // report found corrupted when the secret-derived needle also
            // started with "m".
            let reply = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                Content-Length: 2\r\n\r\n{}"
                .to_vec();
            let listener = Listener::start(reply, 1);
            // Learn a needle that starts with 'm', the exact collision shape.
            let (st, _backend, cfg) = d7_host_with_secret(
                listener.port,
                r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#,
                "much-longer-secret-value-mmmmmmmm", // >= MIN_SECRET_LEN, starts with 'm'
            );
            let resp = dispatch(&st, &cfg, &alice(), &req()).expect("performed");
            let headers: std::collections::HashMap<String, String> =
                resp.headers.iter().map(|(n, v)| (n.to_ascii_lowercase(), v.clone())).collect();
            assert_eq!(
                headers.get("content-type").map(String::as_str),
                Some("text/event-stream"),
                "a header value must never lose bytes to the truncation trim: {headers:?}"
            );
        }
        crate::tests::test_support::run_cases!(
            d7_a_body_cut_so_only_a_1_byte_prefix_of_the_value_survives,
            scrubber_never_trims_a_tail_that_is_not_a_prefix_of_any_value,
            an_untruncated_body_ending_in_a_needle_prefix_is_byte_identical_after_scrub,
            a_response_header_value_ending_in_a_needle_prefix_is_byte_identical_after_scrub,
        );
    }

    #[test]
    fn d7_an_event_stream_cases() {
        fn d7_an_event_stream_answer_is_a_bounded_body_not_a_stream() {
            // ADR-0094 D2.4: a `text/event-stream` answer
            // is NOT a stream to this surface, it is one
            // bounded, truncation-flagged body like any other.
            let sse = "data: one\n\ndata: two\n\n".repeat(50);
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                 Mcp-Session-Id: sess-42\r\nContent-Length: {}\r\n\r\n{sse}",
                sse.len()
            )
            .into_bytes();
            let listener = Listener::start(reply, 1);
            let (st, _backend, mut cfg) =
                d7_host(listener.port, r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#);
            cfg.ceilings.max_response_bytes = 64;
            let resp = dispatch(&st, &cfg, &alice(), &req()).expect("performed");
            assert_eq!(resp.body.len(), 64, "bounded like any other body");
            assert!(resp.truncated, "and flagged");
            // `mcp-session-id` IS in D6's allowlist (egress follow-up fix (1)), so
            // an embedder's own MCP-over-HTTP proxy CAN observe the session an
            // MCP server tried to establish, and refuse the answer by name — the
            // route-level refusal this enables, not something this low-level
            // `dispatch` test itself performs.
            let names: Vec<&str> = resp.headers.iter().map(|(n, _)| n.as_str()).collect();
            assert!(names.contains(&"mcp-session-id"), "{names:?}");
        }
        fn d7_a_caller_planted_placeholder_is_refused_before_the_origin_hears_anything() {
            // D7's third fixture, verbatim: the REAL, declared, readable reference
            // planted in the caller's own body and header. The injected-placeholder
            // path must be proven closed, not assumed.
            let listener = Listener::start(ok_reply("{}"), 1);
            let (st, backend, cfg) =
                d7_host(listener.port, r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#);
            for r in [
                req().with_body(format!(r#"{{"k":"${{secret:{SECRET}}}"}}"#).into_bytes()),
                req().with_header("x-inject", format!("${{secret:{SECRET}}}")),
                MediatedRequest::new(CONN, "GET", format!("/v1/things?k=${{secret:{SECRET}}}")),
            ] {
                let e = dispatch(&st, &cfg, &alice(), &r).expect_err("refused");
                assert_eq!(e.code, PLACEHOLDER_IN_CALLER_DATA, "{e}");
                assert_rule(&e, "placeholder-in-caller-data");
            }
            assert!(listener.requests().is_empty(), "the origin received NOTHING on the injected-placeholder path");
            assert_eq!(backend.resolves(), 0, "and the backend was never asked");
        }
        fn a_secret_value_under_the_scrub_floor_is_refused_before_it_is_ever_spliced() {
            // C1 fix (1): a value D7.1's scrub could never protect (too short to
            // window, and an exact match would false-positive on ordinary text of
            // the same length) is refused at resolve time — the call never
            // reaches the seam at all, exactly like every other D4.6 resolve
            // refusal.
            let (st, backend) = credentialed(&[], &[], &[(SECRET, "1234567")]); // 7 bytes
            let before = sends();
            let e = refused(&st, &alice(), &req(), SECRET_TOO_SHORT);
            assert_rule(&e, "secret-too-short");
            assert_eq!(sends(), before, "never reaches the outbound seam");
            assert_eq!(backend.resolves(), 1, "it resolved, then refused to splice");
            // At exactly the floor, it is admitted (proven by reaching the next
            // gate, D5.2's address block on the fixture's unreachable port 9).
            let (st, _backend) = credentialed(&[], &[], &[(SECRET, "12345678")]); // 8 bytes
            let e = dispatch(&st, &cfg(), &alice(), &req()).expect_err("performed past the floor");
            assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{e}");
        }
        fn d7_a_value_under_the_16_byte_window_still_cannot_survive_the_scrub() {
            // C1: round 1's scrub was WINDOW-only (16 contiguous raw bytes) — a
            // value under that length had no window at all and came back to the
            // caller whole. EXECUTED against the pre-fix scrub: this 12-byte
            // value, echoed verbatim by the origin, appeared unredacted in
            // `resp.body`.
            const SHORT: &str = "hunter2-abcd"; // 12 bytes
            let echo = Listener::start_echo(1);
            let (st, backend, cfg) = d7_host_with_secret(
                echo.port,
                r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#,
                SHORT,
            );
            let resp = dispatch(&st, &cfg, &alice(), &req()).expect("performed");
            // POSITIVE CONTROL: the value really was spliced and really reached
            // the origin — otherwise the assertion below would pass vacuously.
            assert!(echo.requests().join("\n").contains(SHORT), "the origin never received the value");
            assert_eq!(backend.resolves(), 1);
            let seen = String::from_utf8_lossy(&resp.body).to_string();
            assert!(!seen.contains(SHORT), "a sub-16-byte value leaked whole: {seen}");
            assert!(seen.contains("[redacted:secret]"), "and the redaction is VISIBLE: {seen}");
        }
        crate::tests::test_support::run_cases!(
            d7_an_event_stream_answer_is_a_bounded_body_not_a_stream,
            d7_a_caller_planted_placeholder_is_refused_before_the_origin_hears_anything,
            a_secret_value_under_the_scrub_floor_is_refused_before_it_is_ever_spliced,
            d7_a_value_under_the_16_byte_window_still_cannot_survive_the_scrub,
        );
    }

    #[test]
    fn scrubber_catches_a_json_cases() {
        fn scrubber_catches_a_json_string_escaped_form_of_the_value() {
            // C1: an origin that echoes a spliced value back INSIDE a JSON string
            // hands back the ESCAPED bytes, not the raw ones — a `"` inside the
            // value becomes `\"`, so the raw value is no longer a contiguous
            // substring of what came back. EXECUTED against the pre-fix scrub
            // (window-only, over the RAW value): a 20-byte value with a `"` at
            // offset 8 survived whole (longest contiguous run either side of the
            // escape is 11 bytes, under the 16-byte window).
            let raw = "abcdefgh\"ijklmnopqrs"; // 20 bytes, quote at offset 8
            let escaped = "abcdefgh\\\"ijklmnopqrs"; // what JSON-escaping produces
            let mut s = Scrubber::default();
            s.learn(raw.as_bytes());
            let scrubbed = String::from_utf8_lossy(&s.scrub(escaped.as_bytes())).to_string();
            assert!(!scrubbed.contains("ijklmnopqrs"), "the tail past the escape point survived: {scrubbed}");
            assert!(!scrubbed.contains("abcdefgh"), "{scrubbed}");
            assert!(scrubbed.contains("[redacted:secret]"), "{scrubbed}");
        }
        fn scrubber_catches_percent_encoded_forms_of_the_value() {
            // C1: an origin that percent-encodes a header/query value before
            // echoing it back (upper OR lower hex) must not launder it through
            // the encoding.
            let raw = "sk_9f!weird"; // has bytes percent-encoding actually changes
            let mut s = Scrubber::default();
            s.learn(raw.as_bytes());
            for (encoded, which) in
                [(percent_encode(raw.as_bytes(), true), "upper"), (percent_encode(raw.as_bytes(), false), "lower")]
            {
                assert_ne!(encoded, raw, "the fixture value must actually change when encoded");
                let scrubbed = String::from_utf8_lossy(&s.scrub(encoded.as_bytes())).to_string();
                assert!(!scrubbed.contains("weird"), "{which}-hex percent-encoding survived: {scrubbed}");
                assert!(scrubbed.contains("[redacted:secret]"), "{which}: {scrubbed}");
            }
        }
        fn scrubber_catches_base64_forms_of_the_value() {
            // C1: standard + URL-safe, padded + unpadded — four encodings a
            // caller (or an echoing origin) might apply before the bytes come
            // back.
            let raw = b"base64-fixture-value!!";
            let mut s = Scrubber::default();
            s.learn(raw);
            for (encoded, which) in [
                (base64::engine::general_purpose::STANDARD.encode(raw), "standard"),
                (base64::engine::general_purpose::STANDARD_NO_PAD.encode(raw), "standard-no-pad"),
                (base64::engine::general_purpose::URL_SAFE.encode(raw), "url-safe"),
                (base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw), "url-safe-no-pad"),
            ] {
                let scrubbed = String::from_utf8_lossy(&s.scrub(encoded.as_bytes())).to_string();
                assert!(!scrubbed.contains(&encoded), "{which} base64 survived whole: {scrubbed}");
                assert!(scrubbed.contains("[redacted:secret]"), "{which}: {scrubbed}");
            }
        }
        fn scrubber_redacts_a_value_inside_an_error_detail_string() {
            // C1: the exact mechanism `dispatch`'s tail applies to `EgressError`'s
            // own `detail` field (`e.detail = scrubber.scrub_str(&e.detail)`), so
            // this is what closes the four post-resolution error paths inside
            // `splice_request` — the scrub travels with an `Err` now, not only an
            // `Ok` (see `splice_request`'s doc comment).
            let mut s = Scrubber::default();
            s.learn(b"short-8b"); // exactly MIN_SECRET_LEN
            let detail = "connector ws/1/connectors/api: value short-8b could not be spliced";
            let scrubbed = s.scrub_str(detail);
            assert!(!scrubbed.contains("short-8b"), "{scrubbed}");
            assert!(scrubbed.contains("[redacted:secret]"), "{scrubbed}");
        }
        crate::tests::test_support::run_cases!(
            scrubber_catches_a_json_string_escaped_form_of_the_value,
            scrubber_catches_percent_encoded_forms_of_the_value,
            scrubber_catches_base64_forms_of_the_value,
            scrubber_redacts_a_value_inside_an_error_detail_string,
        );
    }

    // ---- D5.3: TLS, with a listener whose certificate we control -----------

    /// A host + connector pointed at a TLS origin on loopback. `allow_loopback`
    /// is FALSE here on purpose: the D5.5 downgrade is what makes a destination
    /// plain `http`, so leaving it off is how a test gets `https` to a loopback
    /// address at all.
    ///
    /// M2 (fix round 2): round 1's `trust: Option<&[u8]>` parameter READ as "a
    /// trust root this test can supply", but its only use was `trust.is_some()`
    /// — the bytes it carried (`TlsListener`'s self-signed PEM) were never
    /// actually installed anywhere as a root; there is no mechanism in this
    /// host to accept one (that is the whole point of D5.3). Replaced with the
    /// boolean it was always actually testing.
    fn tls_call(port: u16, force_tls: bool) -> (Arc<AppState>, EgressConfig) {
        let destination = format!(r#"{{"host":"localhost","port":"{port}","tls":"required"}}"#);
        let st = state_with(&[(CONN, connector(&[("destination", &destination)]))]);
        let cfg = EgressConfig {
            allow: vec![AllowEntry { host: "localhost".into(), wildcard: false, port: Some(port), loopback: true }],
            // The ADDRESS is acknowledged (D5.2 admits loopback); the
            // TRANSPORT is not downgraded when `force_tls` is set, so this is
            // real TLS to an origin the test owns.
            allow_loopback: true,
            connector_prefix: PREFIX.to_string(),
            ceilings: ceilings(),
            inflight: tokio::sync::Semaphore::new(8),
            force_tls_for_test: force_tls,
        };
        (st, cfg)
    }

    #[test]
    fn scrubber_never_redacts_cases() {
        fn scrubber_never_redacts_an_unrelated_value_of_the_same_length() {
            // Negative control (fix round 2): the floor and the exact-needle
            // mechanism must not turn into "redact anything >= 8 bytes" — an
            // 8-byte string that was never learned survives untouched, right next
            // to one that was.
            let mut s = Scrubber::default();
            s.learn(b"learned!"); // 8 bytes, learned
            let haystack = b"prefix unrelated bytes8 and learned! suffix";
            let scrubbed = String::from_utf8_lossy(&s.scrub(haystack)).to_string();
            assert!(scrubbed.contains("unrelated bytes8"), "an unrelated 8+-byte string must survive: {scrubbed}");
            assert!(!scrubbed.contains("learned!"), "{scrubbed}");
            assert!(scrubbed.contains("[redacted:secret]"), "{scrubbed}");
        }
        fn d7_a_marker_used_as_a_response_header_name_never_reaches_the_caller() {
            // The header-NAME plane: D6's `RESPONSE_HEADER_ALLOWLIST` is a FIXED
            // 5-name list applied before any value ever reaches header
            // construction, so a value can never appear in a header NAME — proven
            // here by an origin that names a header after the marker itself.
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{MARKER}: x\r\n\
                 Content-Length: 2\r\n\r\n{{}}"
            )
            .into_bytes();
            let listener = Listener::start(reply, 1);
            let (st, _backend, cfg) =
                d7_host(listener.port, r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#);
            let resp = dispatch(&st, &cfg, &alice(), &req()).expect("performed");
            assert!(
                !resp.headers.iter().any(|(n, _)| n.to_ascii_lowercase().contains(&MARKER.to_lowercase())),
                "a marker-named header reached the caller: {:?}",
                resp.headers
            );
        }
        fn a_bare_connect_is_not_a_client_hello() {
            // Pins the assertion the two verification tests rely on: a connect-then-close is not a
            // handshake, so it must record no ClientHello.
            let origin = TlsListener::start("localhost");
            drop(std::net::TcpStream::connect(origin.addr).expect("bare connect"));
            let saw = origin.server_saw();
            assert!(!saw.client_hello && saw.sni.is_none() && !saw.completed, "{saw:?}");
        }
        fn a_certificate_for_another_name_is_rejected() {
            // D5.3: the certificate is verified against the DECLARED host. A
            // self-signed certificate for `evil.example.net` presented by the origin
            // the connector points at must fail the handshake — the call is an
            // upstream error, never a response.
            //
            // M2 (fix round 2): `upstream_reason` collapses every TLS handshake
            // failure — wrong name, untrusted root, alike — to the same generic
            // `ErrorKind::Io` text, so `e.detail` cannot distinguish this test's
            // case from the sibling below. Both assert the same code for the same
            // underlying reason (a handshake this host refuses to complete); the
            // NAME argument is that `TlsListener` presents a certificate for the
            // wrong name at all, proven by construction, not by parsing `e.detail`.
            let origin = TlsListener::start("evil.example.net");
            let (st, cfg) = tls_call(origin.port, true);
            let e = dispatch(&st, &cfg, &alice(), &req()).expect_err("the handshake must fail");
            assert_eq!(e.code, EGRESS_UPSTREAM_ERROR, "{e}");
            // A refused connect gives the same code: the server must have parsed a ClientHello for
            // `localhost` and seen the handshake not complete.
            let saw = origin.server_saw();
            assert_eq!(
                saw.sni.as_deref(),
                Some("localhost"),
                "no TLS ClientHello for localhost reached the listener: {saw:?}"
            );
            assert!(!saw.completed, "the handshake must not complete");
        }
        crate::tests::test_support::run_cases!(
            scrubber_never_redacts_an_unrelated_value_of_the_same_length,
            d7_a_marker_used_as_a_response_header_name_never_reaches_the_caller,
            a_bare_connect_is_not_a_client_hello,
            a_certificate_for_another_name_is_rejected,
        );
    }

    #[test]
    fn a_self_signed_certificate_cases() {
        fn a_self_signed_certificate_is_rejected_even_for_the_right_name() {
            // The other half of "verification is on and nothing disables it": a
            // certificate for the RIGHT name still fails, because it chains to no
            // trusted root. There is no option in this host to accept it — the grep
            // guard test asserts that over the source, and this asserts it over the
            // wire.
            let origin = TlsListener::start("localhost");
            let (st, cfg) = tls_call(origin.port, true);
            let e = dispatch(&st, &cfg, &alice(), &req()).expect_err("untrusted root");
            assert_eq!(e.code, EGRESS_UPSTREAM_ERROR, "{e}");
            assert!(e.to_string().contains("ConnectionFailed"), "a certificate failure keeps ureq 2's label: {e}");
            // ConnectionFailed alone is also what a refused connect gives; the server must have
            // parsed a ClientHello for `localhost` and seen the handshake not complete.
            let saw = origin.server_saw();
            assert_eq!(
                saw.sni.as_deref(),
                Some("localhost"),
                "no TLS ClientHello for localhost reached the listener: {saw:?}"
            );
            assert!(!saw.completed, "the handshake must not complete");
        }
        fn a_loopback_destination_without_the_acknowledgement_is_refused_by_address() {
            // M8 (fix round 2): this test's ORIGINAL name and comment claimed to
            // observe the TRANSPORT rule ("admit the ADDRESS so the transport rule
            // is what this test observes") but then set `cfg.allow[0].loopback =
            // false`, which refuses at D5.2's ADDRESS gate — no TLS handshake ever
            // happens. Renamed to say what it actually proves; the transport rule
            // itself is proven by the sibling test right below.
            let plain = Listener::start(ok_reply("{}"), 1);
            let (st, mut cfg) = loopback_call(plain.port);
            cfg.allow_loopback = false;
            cfg.allow[0].loopback = false;
            let e = dispatch(&st, &cfg, &alice(), &req()).expect_err("refused");
            assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{e}");
        }
        fn a_plain_http_origin_is_refused_when_the_transport_is_not_downgraded() {
            // A connector's `destination.tls` is always the literal "required"
            // (D1), so the ONLY way a call speaks plain `http` is the operator's
            // D5.5 acknowledgement. Without it, a plain-HTTP origin gets a TLS
            // handshake it cannot answer — never a silent downgrade.
            //
            // M8 (fix round 2): THIS is now the test that actually observes the
            // TRANSPORT rule — the ADDRESS is admitted (`allow_loopback: true`,
            // `allow[0].loopback: true`, via `tls_call`), and `force_tls: true`
            // is what makes the call speak `https` to an origin that only ever
            // answers plain HTTP, so the handshake — not the address gate — is
            // what fails.
            let plain = Listener::start(ok_reply("{}"), 1);
            let (st, cfg) = tls_call(plain.port, true);
            let e = dispatch(&st, &cfg, &alice(), &req()).expect_err("no downgrade");
            assert_eq!(e.code, EGRESS_UPSTREAM_ERROR, "{e}");
        }
        fn mediated_call_takes_no_principal_parameter() {
            // A1, pinned at COMPILE time: this ascription stops compiling the moment
            // `mediated_call` grows a principal — or any second — parameter.
            let _pin: fn(&crate::RouteContext, MediatedRequest) -> Option<Result<MediatedResponse, EgressError>> =
                crate::RouteContext::mediated_call;
        }
        crate::tests::test_support::run_cases!(
            a_self_signed_certificate_is_rejected_even_for_the_right_name,
            a_loopback_destination_without_the_acknowledgement_is_refused_by_address,
            a_plain_http_origin_is_refused_when_the_transport_is_not_downgraded,
            mediated_call_takes_no_principal_parameter,
        );
    }

    #[test]
    fn escape_field_escapes_cases() {
        fn escape_field_escapes_backslash_tab_space_and_del_and_preserves_utf8() {
            // Minor B3 (review-A2A3-r3): `escape_field` had no DIRECT unit test —
            // only the four B4 process tests exercised space/tab indirectly, so
            // two of its three loudly-claimed properties (the backslash is
            // self-escaping, per `:1554-1555`; multibyte UTF-8 survives via the
            // `chars()` loop, per `:1556-1559`) were unpinned.
            assert_eq!(escape_field("\\").as_ref(), "\\x5c", "backslash is self-escaping");
            assert_eq!(escape_field("\t").as_ref(), "\\x09", "tab is escaped, unlike escape_for_audit");
            assert_eq!(escape_field(" ").as_ref(), "\\x20", "the space-shadowing vector B4 closed");
            assert_eq!(escape_field("\x7f").as_ref(), "\\x7f", "DEL (0x7f) is an ASCII control byte");
            assert_eq!(
                escape_field("héllo wörld").as_ref(),
                "héllo\\x20wörld",
                "multibyte UTF-8 (é, ö) survives intact — only the ASCII space is escaped"
            );
            assert_eq!(escape_field("").as_ref(), "", "an empty value stays empty");
        }
        /// `escape_field`'s `needs_escape` gates every check on `c.is_ascii()`,
        /// so U+0085 NEL, U+2028 LINE SEPARATOR and U+2029 PARAGRAPH SEPARATOR
        /// -- each a line break to a Unicode-aware line-oriented reader, even
        /// though none of them is `\n`/`\r` -- must not pass through raw.
        /// They are escaped the same way as `escape_for_audit` does:
        /// `\xNN` for U+0085 (fits a byte), `\u{XXXX}` for U+2028/U+2029
        /// (above `u8::MAX`). Ordinary non-ASCII (café's é) stays untouched.
        fn escape_field_escapes_nel_and_line_and_paragraph_separators() {
            assert_eq!(escape_field("a\u{0085}b").as_ref(), "a\\x85b", "U+0085 NEL is escaped");
            assert_eq!(
                escape_field("a\u{2028}b\u{2029}c").as_ref(),
                "a\\u{2028}b\\u{2029}c",
                "U+2028 and U+2029 are escaped"
            );
            assert_eq!(escape_field("caf\u{00e9}").as_ref(), "caf\u{00e9}", "ordinary non-ASCII stays byte-identical");
        }
        /// `escape_field` must escape the whole C1 range (U+0080-U+009F), as
        /// `escape_for_audit` does, not only U+0085 NEL. CSI (U+009B) and OSC
        /// (U+009D) are both live terminal-control-injection vectors (not merely
        /// line-forgery, since a terminal, unlike a line-oriented reader, acts on
        /// them directly) and must not pass through raw.
        fn escape_field_escapes_the_full_c1_range_matching_escape_for_audit() {
            for cp in 0x80u32..=0x9f {
                let c = char::from_u32(cp).expect("valid C1 code point");
                let input = format!("a{c}b");
                let escaped = escape_field(&input);
                assert_eq!(escaped.as_ref(), format!("a\\x{cp:02x}b"), "C1 control U+{cp:04X} must be escaped");
            }
            // CSI (U+009B) and OSC (U+009D) named explicitly, per the ruling.
            assert_eq!(escape_field("\u{009b}").as_ref(), "\\x9b", "CSI (U+009B) is escaped");
            assert_eq!(escape_field("\u{009d}").as_ref(), "\\x9d", "OSC (U+009D) is escaped");
            // Ordinary non-ASCII (outside C0/C1/DEL/line-separators) stays
            // byte-identical.
            assert_eq!(escape_field("caf\u{00e9}").as_ref(), "caf\u{00e9}", "ordinary non-ASCII stays byte-identical");
        }
        /// restact#674: bidi and other format (Unicode Cf) characters render invisibly or reorder
        /// the text around them in an operator's log viewer, so a field carrying one is escaped like
        /// a control character: `\xNN` when it fits a byte, `\u{XXXX}` above.
        fn escape_field_escapes_bidi_and_format_characters() {
            for c in [
                '\u{00ad}', '\u{061c}', '\u{200b}', '\u{200c}', '\u{200d}', '\u{200e}', '\u{200f}', '\u{202a}',
                '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2060}', '\u{2066}', '\u{2067}', '\u{2068}',
                '\u{2069}', '\u{feff}',
            ] {
                let input = format!("a{c}b");
                let escaped = escape_field(&input);
                assert!(
                    !escaped.contains(c),
                    "format character U+{:04X} must not pass through raw: {escaped:?}",
                    c as u32
                );
                assert!(escaped.starts_with('a') && escaped.ends_with('b'), "{escaped:?}");
                assert!(escaped.contains('\\'), "U+{:04X} is escaped, not dropped: {escaped:?}", c as u32);
            }
            assert_eq!(escape_field("a\u{00ad}b").as_ref(), "a\\xadb", "a soft hyphen fits a byte");
            assert_eq!(escape_field("a\u{202e}b").as_ref(), "a\\u{202e}b", "RLO escapes like U+2028");
            // Ordinary non-ASCII, including a combining mark and an emoji, stays byte-identical.
            assert_eq!(escape_field("caf\u{e9} \u{1f600}\u{301}").as_ref(), "caf\u{e9}\\x20\u{1f600}\u{301}");
        }
        /// Both escapers: a character drawn as nothing or as a blank is shown, so two values that look alike differ.
        fn both_escapers_show_characters_that_are_drawn_as_nothing() {
            for c in [
                '\u{34f}',
                '\u{115f}',
                '\u{1160}',
                '\u{17b4}',
                '\u{2065}',
                '\u{2800}',
                '\u{3164}',
                '\u{ffa0}',
                '\u{fff0}',
                '\u{e0000}',
                '\u{e0080}',
                '\u{e01f0}',
            ] {
                let want = format!("\u{e9}\\u{{{:04x}}}b", c as u32);
                assert_eq!(escape_field(&format!("\u{e9}{c}b")), want);
                assert_eq!(escape_for_audit(&format!("\u{e9}{c}b")), want);
            }
        }
        /// Unicode 17.0: 170 format characters, 3776 other undrawn ones, the Braille blank and 260 variation selectors.
        fn the_table_of_unseen_characters_is_pinned() {
            let unseen_after = |before: char| {
                let missed =
                    |c: &char| crate::invisible::with_unseen(&format!("{before}{c}")).nth(1).is_some_and(|x| x.1);
                (0..=0x10FFFFu32).filter_map(char::from_u32).filter(missed).count()
            };
            assert_eq!(unseen_after('\u{e9}'), 170 + 3776 + 1);
            assert_eq!(unseen_after('a'), 170 + 3776 + 1 + 260);
        }
        /// A variation selector stays where text is written with one, and is shown everywhere else.
        fn both_escapers_keep_a_variation_selector_only_where_it_selects() {
            // An emoji, an ideograph, a Mongolian letter and a keycap.
            for s in [
                "\u{2764}\u{fe0f}!",
                "\u{845b}\u{e0100}x",
                "\u{1820}\u{180b}",
                "1\u{fe0f}\u{20e3}",
                "#\u{fe0f}\u{20e3}",
            ] {
                assert!(matches!(escape_field(s), std::borrow::Cow::Borrowed(_)), "{s:?}");
                assert!(matches!(escape_for_audit(s), std::borrow::Cow::Borrowed(_)), "{s:?}");
            }
            for (s, want) in [
                ("doc\u{fe0f}", "doc\\u{fe0f}"),
                ("\u{fe0f}doc", "\\u{fe0f}doc"),
                ("doc\u{e0100}", "doc\\u{e0100}"),
                ("1\u{fe0f}", "1\\u{fe0f}"),
                ("1\u{fe0e}\u{20e3}", "1\\u{fe0e}\u{20e3}"),
                ("a\u{fe0f}\u{20e3}", "a\\u{fe0f}\u{20e3}"),
                // A second selector selects nothing, nor does one after a blank or an escaped character.
                ("\u{2764}\u{fe0f}\u{fe0f}", "\u{2764}\u{fe0f}\\u{fe0f}"),
                ("\u{2764}\u{fe0f}\u{e0101}\u{e0102}", "\u{2764}\u{fe0f}\\u{e0101}\\u{e0102}"),
                ("\u{3000}\u{fe0f}", "\u{3000}\\u{fe0f}"),
                ("\u{3164}\u{fe0f}", "\\u{3164}\\u{fe0f}"),
                ("\u{85}\u{fe0f}", "\\x85\\u{fe0f}"),
            ] {
                assert_eq!(escape_field(s), want, "{s:?}");
                assert_eq!(escape_for_audit(s), want, "{s:?}");
            }
        }
        crate::tests::test_support::run_cases!(
            the_table_of_unseen_characters_is_pinned,
            both_escapers_show_characters_that_are_drawn_as_nothing,
            both_escapers_keep_a_variation_selector_only_where_it_selects,
            escape_field_escapes_backslash_tab_space_and_del_and_preserves_utf8,
            escape_field_escapes_nel_and_line_and_paragraph_separators,
            escape_field_escapes_the_full_c1_range_matching_escape_for_audit,
            escape_field_escapes_bidi_and_format_characters,
        );
    }

    #[test]
    fn escape_for_audit_cases() {
        /// restact#674: `escape_for_audit` escapes format (Cf) characters like `escape_field` does.
        fn escape_for_audit_escapes_bidi_and_format_characters() {
            assert_eq!(escape_for_audit("a\u{202e}b").as_ref(), "a\\u{202e}b", "RLO escapes like U+2028");
            assert_eq!(escape_for_audit("a\u{00ad}b").as_ref(), "a\\xadb", "a soft hyphen fits a byte");
            assert_eq!(escape_for_audit("a\u{200b}b").as_ref(), "a\\u{200b}b");
            // A single-code-point emoji, an accented letter and a combining mark are unchanged.
            let plain = "caf\u{e9} \u{1f600}\u{301}";
            assert!(matches!(escape_for_audit(plain), std::borrow::Cow::Borrowed(_)));
            assert_eq!(escape_for_audit(plain).as_ref(), plain);
        }
        fn escape_for_audit_is_a_byte_identical_no_op_with_no_control_bytes() {
            // ADR-0100 D10:
            // the CONTROL for `wasm_exec.rs::fire_hook` and
            // `registrations.rs::fire` routing a guest invocation error's `{e}`
            // through `escape_for_audit` — this must be a true no-op (and,
            // implementation detail, the `Cow::Borrowed` fast path, never an
            // allocation) on text with no control byte to escape, so the fix
            // does not mangle the ordinary single-line guest-error case. A space
            // is deliberately included (unlike `escape_field`, this function
            // leaves it alone — it is always the LAST field on its line).
            let single_line = "script-error: Error: ordinary failure, nothing to escape here";
            let escaped = escape_for_audit(single_line);
            assert_eq!(
                escaped.as_ref(),
                single_line,
                "escape_for_audit must be byte-identical when there is no control byte"
            );
            assert!(
                matches!(escaped, std::borrow::Cow::Borrowed(_)),
                "the no-op path must borrow, not allocate a copy"
            );
        }
        fn escape_for_audit_escapes_a_guests_embedded_newline_but_leaves_the_space() {
            // The positive half of the same control: a guest's own thrown Error
            // text CAN carry a raw newline (`throw new Error("x\nfatal ...")`,
            // not merely a multi-line stack trace) — closed to one line, with
            // the space this function deliberately leaves alone (it is always
            // the last, free-form field on its line, so nothing follows it to
            // shadow).
            assert_eq!(
                escape_for_audit("x\nfatal c7sforged").as_ref(),
                "x\\x0afatal c7sforged",
                "the embedded raw newline is escaped; the space is not"
            );
        }
        /// An Owned path that pushed `b as char` per
        /// BYTE would treat every non-control BYTE of a multi-byte UTF-8 sequence
        /// as its own standalone codepoint once ANY control byte forces that
        /// path -- corrupting every guest error that legitimately mixes a raw
        /// newline (routine: a JS stack trace) with non-ASCII text (a thrown
        /// message in any language other than English). The Owned path iterates
        /// `chars()` instead, as `escape_field` does: non-ASCII passes through
        /// bit-for-bit, whole.
        fn escape_for_audit_leaves_multibyte_utf8_intact_once_a_control_byte_forces_the_owned_path() {
            let input = "\u{9519}\u{8bef}: échec\nnaïve \u{2713}";
            let escaped = escape_for_audit(input);
            assert_eq!(
                escaped, "\u{9519}\u{8bef}: échec\\x0anaïve \u{2713}",
                "every non-ASCII character must survive whole, byte for byte; only the \\n is escaped"
            );
        }
        crate::tests::test_support::run_cases!(
            escape_for_audit_escapes_bidi_and_format_characters,
            escape_for_audit_is_a_byte_identical_no_op_with_no_control_bytes,
            escape_for_audit_escapes_a_guests_embedded_newline_but_leaves_the_space,
            escape_for_audit_leaves_multibyte_utf8_intact_once_a_control_byte_forces_the_owned_path,
        );
    }

    #[test]
    fn escape_for_audit_escapes_cases() {
        /// C0 (e.g. `\n`) and DEL are escaped
        /// (via `u8::is_ascii_control`), but a C1 control (U+0080-U+009F,
        /// e.g. U+0085 NEL) is invisible to that ASCII-only byte check -- a
        /// string containing ONLY a C1 control and otherwise plain ASCII must not take
        /// the no-op fast path and return the raw control byte
        /// unescaped, which a Unicode-aware line-oriented reader treats as a
        /// line terminator (the same forging class C0's `\n` exists to close).
        /// C0, DEL AND C1 must all be escaped by this function specifically, not by a narrower ASCII-only field
        /// escaper; see `escape_field_escapes_the_full_c1_range_matching_escape_for_audit` below.
        fn escape_for_audit_escapes_a_c1_control_not_just_c0_and_del() {
            let input = "a\u{0085}b caf\u{00e9}\u{007f}c";
            let escaped = escape_for_audit(input);
            assert_eq!(
                escaped, "a\\x85b caf\u{00e9}\\x7fc",
                "the C1 control (\\x85) and DEL (\\x7f) are both escaped; café's é is untouched"
            );
        }
        /// U+2028 LINE SEPARATOR and U+2029 PARAGRAPH SEPARATOR are treated as
        /// line breaks by a Unicode-aware line splitter (unlike a byte-oriented
        /// reader, which only stops at `\n`/`\r`) -- a value carrying one of
        /// these can still forge a line for such a reader even after `\n`
        /// itself is closed. Both are above `u8::MAX`, so they need a WIDER
        /// escape than this function's existing `\xNN` (byte) form; escaped as
        /// `\u{XXXX}`, the four-hex-digit Rust-char-literal spelling, distinct
        /// from `\x` so the two forms can never be confused.
        fn escape_for_audit_escapes_line_and_paragraph_separators() {
            let input = "a\u{2028}b\u{2029}caf\u{00e9}c";
            let escaped = escape_for_audit(input);
            assert_eq!(
                escaped, "a\\u{2028}b\\u{2029}caf\u{00e9}c",
                "U+2028 and U+2029 are escaped; café's é is untouched"
            );
        }
        crate::tests::test_support::run_cases!(
            escape_for_audit_escapes_a_c1_control_not_just_c0_and_del,
            escape_for_audit_escapes_line_and_paragraph_separators,
        );
    }

    // ---- a stored member the caller may not read ---------------------------

    const READ_BY_BOB: &str = r#"{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}"#;
    const CONN_VERB: &str = "ws/{ws}/connectors/{c}:edit";

    /// A connector bob may use that stores every member the host reads, plus `note`, which it does not.
    fn full_connector() -> crate::store::Attrs {
        connector(&[
            ("$policy", READ_BY_BOB),
            ("kind", "http"),
            ("secretRefs", r#"["ws/1/secrets/key"]"#),
            ("splice", r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#),
            ("pathPrefixes", r#"["/v1"]"#),
            ("limits", r#"{"maxResponseBytes":"64"}"#),
            ("note", "n"),
        ])
    }

    /// Runs bob's call over `record`, whose `members` only the owner may read.
    fn call_with_owner_only(
        record: crate::store::Attrs,
        members: &[&str],
        who: &Principal,
    ) -> (Result<MediatedResponse, EgressError>, usize, Vec<(String, String)>) {
        let (state, exec) = state_with_exec(&[(CONN, record)]);
        crate::tests::test_support::declare_members(&exec, CONN_VERB, members, vec![crate::policy::Subject::Owner]);
        let before = sends();
        let (r, events) = crate::tests::test_support::logged(|| dispatch(&state, &cfg(), who, &req()));
        (r, sends() - before, events)
    }

    #[test]
    fn a_stored_connector_member_the_caller_may_not_read_cases() {
        fn each_host_read_member_refuses_the_call_without_being_named() {
            let mut details = std::collections::BTreeSet::new();
            for members in [
                &["kind"][..],
                &["destination"],
                &["secretRefs"],
                &["splice"],
                &["secretRefs", "splice"],
                &["pathPrefixes"],
                &["limits"],
            ] {
                let (r, sent, events) = call_with_owner_only(full_connector(), members, &bob());
                let e = r.expect_err("a member the host needs is not readable");
                assert_eq!(e.code, EGRESS_CONNECTOR_INVALID, "{members:?}: {e}");
                assert_eq!(sent, 0, "{members:?}: nothing is sent");
                assert_rule(&e, "member-readable");
                for m in members {
                    assert!(!e.detail.contains(m), "{members:?}: the answer names the member: {e}");
                }
                details.insert(e.detail);
                let line = events
                    .iter()
                    .find(|(t, m)| t == crate::telemetry::facade::TARGET_EGRESS && m.contains(CONN))
                    .unwrap_or_else(|| panic!("{members:?}: no log line names the connector: {events:?}"));
                assert!(line.1.contains(&format!("members={}", members.join(","))), "{members:?}: {}", line.1);
            }
            assert_eq!(details.len(), 1, "one answer for every member: {details:?}");
        }
        fn a_connector_of_another_kind_the_caller_may_not_see_is_refused_the_same_way() {
            let mut record = full_connector();
            record.insert("kind".into(), serde_json::Value::from("llm"));
            let (r, sent, _) = call_with_owner_only(record, &["kind"], &bob());
            assert_eq!((r.expect_err("refused").code, sent), (EGRESS_CONNECTOR_INVALID, 0));
        }
        /// No secrets mount is configured, so `secret-not-mount` says the record itself was accepted.
        fn a_readable_record_is_accepted_as_before() {
            // The owner reads every member; bob is refused only what the host does not need.
            for (members, who) in [(&["kind", "pathPrefixes", "limits"][..], alice()), (&["note"], bob())] {
                let (r, _, _) = call_with_owner_only(full_connector(), members, &who);
                assert_eq!(r.expect_err("no mount").code, SECRET_NOT_MOUNT, "{members:?}");
            }
        }
        fn a_member_the_record_does_not_store_keeps_its_default() {
            let all = ["kind", "secretRefs", "splice", "pathPrefixes", "limits"];
            let (r, sent, _) = call_with_owner_only(connector(&[("$policy", READ_BY_BOB)]), &all, &bob());
            assert_eq!((r.expect_err("loopback").code, sent), (EGRESS_BLOCKED_ADDRESS, 1));
        }
        fn a_caller_who_may_not_read_the_connector_learns_nothing_more() {
            let mut record = full_connector();
            record.insert("$policy".into(), serde_json::Value::from(OWNER_ONLY));
            let (r, _, _) = call_with_owner_only(record, &["pathPrefixes"], &bob());
            assert_eq!(r.expect_err("denied").code, EGRESS_DENIED);
        }
        fn the_record_is_read_no_more_often_than_before() {
            use crate::tests::fault_store_tests::FaultStore;
            // The record and its own policy: a fault armed on a third read never fires.
            let store = FaultStore::new(Arc::new(MemStore::new()));
            let (state, _) = state_over(store.clone(), &[(CONN, connector(&[]))]);
            store.fail_get_attrs_nth(CONN, 3);
            let _ = dispatch(&state, &cfg(), &alice(), &req());
            assert_eq!(store.injected(), 0);
        }
        crate::tests::test_support::run_cases!(
            each_host_read_member_refuses_the_call_without_being_named,
            a_connector_of_another_kind_the_caller_may_not_see_is_refused_the_same_way,
            a_readable_record_is_accepted_as_before,
            a_member_the_record_does_not_store_keeps_its_default,
            a_caller_who_may_not_read_the_connector_learns_nothing_more,
            the_record_is_read_no_more_often_than_before,
        );
    }

    // ---- an inherited value or a default the caller may not read -----------

    const ABOVE: &str = "ws/1/connectors";
    const OPEN: &str = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;
    const CLOSED_BELOW: &str = r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
    /// Prefixes that refuse [`req`], and prefixes that let it through.
    const LIMIT: &str = r#"["/only"]"#;
    const WIDE: &str = r#"["/v1"]"#;

    /// Where a member the connector does not store takes its value from.
    #[derive(Clone)]
    struct Placed {
        what: &'static str,
        /// Ancestor records: path, `$policy` and `pathPrefixes`.
        above: Vec<(&'static str, Option<&'static str>, Option<&'static str>)>,
        default: Option<&'static str>,
        read: crate::policy::Subject,
        /// How the log names the member bob may not read.
        logged: &'static str,
    }

    /// `LIMIT` where bob may not read it, alone and in front of a wider value he may.
    fn hidden_limits() -> Vec<Placed> {
        use crate::policy::Subject::{Owner, Public};
        let near = "pathPrefixes(inherited:ws/1/connectors)";
        let cell = |what, above, default, read, logged| Placed { what, above, default, read, logged };
        vec![
            cell("default", vec![], Some(LIMIT), Owner, "pathPrefixes(default)"),
            cell("closed ancestor", vec![(ABOVE, Some(OWNER_ONLY), Some(LIMIT))], None, Public, near),
            cell(
                "ancestor closed by the anchor above it",
                vec![("ws/1", Some(CLOSED_BELOW), None), (ABOVE, None, Some(LIMIT))],
                None,
                Public,
                near,
            ),
            cell("read list", vec![(ABOVE, Some(OPEN), Some(LIMIT))], None, Owner, near),
            cell(
                "wider value farther up",
                vec![("ws/1", Some(OPEN), Some(WIDE)), (ABOVE, Some(OWNER_ONLY), Some(LIMIT))],
                None,
                Public,
                near,
            ),
            cell("wider default", vec![(ABOVE, Some(OWNER_ONLY), Some(LIMIT))], Some(WIDE), Public, near),
        ]
    }

    fn placed_state(store: Arc<dyn Store>, p: &Placed) -> (Arc<AppState>, Arc<crate::wasm_exec::WasmtimeExecutor>) {
        let mut objects = vec![(CONN, connector(&[("$policy", READ_BY_BOB)]))];
        for (path, policy, value) in &p.above {
            let mut attrs = BTreeMap::from([("$owner".to_string(), serde_json::Value::from("alice"))]);
            attrs.extend(policy.map(|v| ("$policy".to_string(), v.into())));
            attrs.extend(value.map(|v| ("pathPrefixes".to_string(), v.into())));
            objects.push((path, attrs));
        }
        for (path, attrs) in &objects {
            store.put_attrs(path, attrs).expect("seed object");
        }
        let mut exec = crate::wasm_exec::WasmtimeExecutor::new(store).expect("build executor");
        exec.set_policy_inheritance(true);
        let exec = Arc::new(exec);
        let state = crate::tests::http_tests::mk_state(exec.clone(), None, Default::default());
        crate::tests::test_support::declare_inherited(&exec, CONN_VERB, &["pathPrefixes"], p.read.clone(), p.default);
        (state, exec)
    }

    #[test]
    fn a_connector_value_from_elsewhere_the_caller_may_not_read_cases() {
        fn it_refuses_the_call_with_the_answer_for_a_stored_member() {
            let (stored, _, _) = call_with_owner_only(full_connector(), &["limits"], &bob());
            let answer = stored.expect_err("stored and hidden").detail;
            for p in hidden_limits() {
                let (state, _) = placed_state(Arc::new(MemStore::new()), &p);
                let before = sends();
                let (r, events) = crate::tests::test_support::logged(|| dispatch(&state, &cfg(), &bob(), &req()));
                let e = r.expect_err(p.what);
                assert_eq!((e.code, sends() - before), (EGRESS_CONNECTOR_INVALID, 0), "{}: {e}", p.what);
                assert_eq!(e.detail, answer, "{}", p.what);
                let named = format!("members={}", p.logged);
                assert!(
                    events.iter().any(|(t, m)| t == crate::telemetry::facade::TARGET_EGRESS
                        && m.contains(CONN)
                        && m.ends_with(&named)),
                    "{}: {events:?}",
                    p.what
                );
                // The owner reads the nearest value, so it limits the owner's call.
                let e = dispatch(&state, &cfg(), &alice(), &req()).expect_err(p.what);
                assert_rule(&e, "path-prefixes");
            }
        }
        fn a_value_the_caller_may_read_applies_as_before() {
            use crate::policy::Subject::{Owner, Public};
            let cell = |what, above, default, read| Placed { what, above, default, read, logged: "" };
            for p in [
                cell("default", vec![], Some(LIMIT), Public),
                cell("ancestor", vec![(ABOVE, Some(OPEN), Some(LIMIT))], None, Public),
                cell("nearest", vec![("ws/1", Some(OPEN), Some(WIDE)), (ABOVE, Some(OPEN), Some(LIMIT))], None, Public),
            ] {
                let (state, _) = placed_state(Arc::new(MemStore::new()), &p);
                let e = dispatch(&state, &cfg(), &bob(), &req()).expect_err(p.what);
                assert_rule(&e, "path-prefixes");
            }
            // What lies behind a readable value, or has no value at all, is no reason to refuse.
            for p in [
                cell(
                    "hidden farther up",
                    vec![("ws/1", Some(OWNER_ONLY), Some(LIMIT)), (ABOVE, Some(OPEN), Some(WIDE))],
                    None,
                    Public,
                ),
                cell("no value", vec![(ABOVE, Some(OWNER_ONLY), None)], None, Owner),
            ] {
                let (state, _) = placed_state(Arc::new(MemStore::new()), &p);
                let e = dispatch(&state, &cfg(), &bob(), &req()).expect_err("loopback");
                assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{}: {e}", p.what);
            }
        }
        fn each_host_read_member_is_covered_and_no_other() {
            for member in ["kind", "destination", "secretRefs", "splice", "pathPrefixes", "limits", "note"] {
                let mut record = connector(&[("$policy", READ_BY_BOB)]);
                if member == "destination" {
                    record.remove(member);
                }
                let (state, exec) = state_with_exec(&[(CONN, record)]);
                let read = crate::policy::Subject::Owner;
                crate::tests::test_support::declare_inherited(&exec, CONN_VERB, &[member], read, Some("x"));
                let e = dispatch(&state, &cfg(), &bob(), &req()).expect_err(member);
                if member == "note" {
                    assert_eq!(e.code, EGRESS_BLOCKED_ADDRESS, "{e}");
                } else {
                    assert_eq!(e.code, EGRESS_CONNECTOR_INVALID, "{member}: {e}");
                    assert_rule(&e, "member-readable");
                }
            }
        }
        /// The refused call reads each record no more often than the same call did while the value was readable.
        fn it_costs_no_extra_store_read() {
            use crate::tests::fault_store_tests::FaultStore;
            for hidden in hidden_limits() {
                let mut readable = hidden.clone();
                readable.read = crate::policy::Subject::Public;
                for (_, policy, _) in &mut readable.above {
                    *policy = Some(OPEN);
                }
                let [refused, control] = [&hidden, &readable].map(|p| {
                    let store = FaultStore::new(Arc::new(MemStore::new()));
                    let (state, _) = placed_state(store.clone(), p);
                    let from = store.get_attrs_log().len();
                    dispatch(&state, &cfg(), &bob(), &req()).expect_err("limited");
                    let mut log = store.get_attrs_log().split_off(from);
                    log.sort();
                    log
                });
                for path in [CONN, ABOVE, "ws/1"] {
                    let reads = |log: &[String]| log.iter().filter(|p| *p == path).count();
                    let most = reads(&control).max(usize::from(path != CONN));
                    assert!(reads(&refused) <= most, "{}: {path}: {refused:?} against {control:?}", hidden.what);
                }
            }
        }
        crate::tests::test_support::run_cases!(
            it_refuses_the_call_with_the_answer_for_a_stored_member,
            a_value_the_caller_may_read_applies_as_before,
            each_host_read_member_is_covered_and_no_other,
            it_costs_no_extra_store_read,
        );
    }
}
