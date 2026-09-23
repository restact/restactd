//! ADR-0104 — verb-tier outbound calls: `rest-act:plugin/outbound`, the
//! connector's `verbAccess` opt-in, and the D5 admission floor (feature
//! `outbound-connector`).
//!
//! ## What this module implements today (U-1: the admission core, pure)
//!
//! - **D1**: `verbAccess` parse/validate as one pure function
//!   ([`parse_verb_access`]) covering every sub-member's rules — the method
//!   table and its segment-wise prefix containment, `authors`, `contentTypes`,
//!   `sinks`, `callsPerTree`, the refused header names, and the cross-checks
//!   against the connector's own (ADR-0094 D1/D4) `pathPrefixes` and `splice`.
//! - **D2.1**: the method/path/body/content-type admission checks
//!   ([`check_request_shape`]).
//! - **D3**: the 16-step precedence predicate ([`check_admission`]), pure —
//!   every step that needs real store/tree-execution state (isolation,
//!   capability, tree-root, principal, connector-`read`, origin) is a fact the
//!   caller resolves and hands in via [`AdmissionRequest`]; every step whose
//!   logic is itself pure data (`verbAccess`, method/path/body/content-type,
//!   the D5 rate rules, scope ownership) is evaluated here.
//! - **D4**: dual admission — steps 8/9 of [`check_admission`] refuse an
//!   anonymous/sub-token frame or invoker, and refuse when the real caller
//!   (invoker), not just the switched frame, lacks the connector's own `read`
//!   (`rule real-caller`).
//! - **D1's scope-root rule**: [`derive_scope_root`] (connector path + prefix
//!   pattern → scope-root path, pure) and [`scope_owner_ok`] (the owner
//!   comparison, given the scope root's resolved owner as an external fact).
//! - **D5**: the per-connector rate limiter ([`LimiterState`]) — the
//!   admission floor, the upstream's own `Retry-After` (delta-seconds or
//!   HTTP-date, capped at 24h), and the connector's own `callsPerTree` — every
//!   function taking `now_ms` as an explicit, injected parameter (never
//!   reading the wall clock itself), so the whole limiter is deterministic and
//!   unit-testable.
//!
//! ## What is deliberately NOT here yet
//!
//! No WIT, no `wasm_exec` wiring, no `origin` threading (U-2), no interface
//! binding (U-3), no sink-write confinement (U-4). Every function here is
//! pure/standalone and reachable only through this crate's own unit tests
//! until a later task wires it to real execution.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::egress::{self, EgressError};
use crate::policy::{self, Subject};

// ---------------------------------------------------------------------------
// D9-style stable `restact_code`s this module owns. `egress::EGRESS_DENIED`
// and `egress::EGRESS_CONNECTOR_INVALID` are REUSED verbatim (ADR-0094's own
// codes), never re-spelled here.
// ---------------------------------------------------------------------------

/// D7 / D3 step 1: refused inside an isolation worker, before any policy read.
pub(crate) const OUTBOUND_ISOLATION: &str = "typed-call-unavailable-under-isolation";
/// D2.2 / D3 step 2: a `function` frame — every method is effectful by
/// construction, so there is no purity split to except.
pub(crate) const OUTBOUND_FORBIDDEN_SIDE_EFFECT: &str = "forbidden-side-effect";
/// D3 step 3: the frame's effective capability set lacks `outbound`.
pub(crate) const OUTBOUND_FORBIDDEN: &str = "forbidden";
/// D8 / D3 step 4: the `outbound-connector` feature does not exist on this
/// host.
pub(crate) const OUTBOUND_UNAVAILABLE: &str = "outbound-unavailable";
/// D3's core admission code, steps 5, 7, 10–14: the `detail` always names the
/// rule (`not-root`, `second-connector`, `verb-access-off`, `scope-owner`,
/// `verb-not-listed`, `verb-author`, `trigger`, `method`, `path`).
pub(crate) const OUTBOUND_NOT_ADMITTED: &str = "outbound-not-admitted";
/// D3 step 6 (the host ceiling) and step 15 (the connector's own
/// `callsPerTree`) — same code, two different thresholds.
pub(crate) const OUTBOUND_CALLS_EXCEEDED: &str = "outbound-calls-exceeded";
/// D5: the admission floor or the upstream's own `Retry-After` block.
pub(crate) const OUTBOUND_TOO_SOON: &str = "outbound-too-soon";
/// D2.1: a body on `GET`/`HEAD`/`DELETE`.
pub(crate) const OUTBOUND_BODY_NOT_ALLOWED: &str = "outbound-body-not-allowed";
/// D2.1: a body content type not in `contentTypes`, or none at all.
pub(crate) const OUTBOUND_CONTENT_TYPE_REFUSED: &str = "outbound-content-type-refused";

/// D3 step 6: the tree ceiling checked BEFORE the connector record is even
/// read — the connector's own `callsPerTree` (step 15) can only be lower,
/// never higher (D1: "default and ceiling 8").
const HOST_CALL_CEILING: u32 = 8;
/// D1: `minIntervalSeconds` floor — the ADR-0045 schedule floor's default.
const MIN_INTERVAL_FLOOR_SECONDS: u64 = 10;
/// D5: an upstream `Retry-After` is capped at 24h regardless of what it asks.
const MAX_RETRY_AFTER_SECONDS: u64 = 24 * 60 * 60;

fn outbound_not_admitted(rule: &str, why: impl Into<String>) -> EgressError {
    EgressError::new(
        OUTBOUND_NOT_ADMITTED,
        format!("{}; rule {rule}", why.into()),
    )
}

// ---------------------------------------------------------------------------
// D2 — the method vocabulary.
// ---------------------------------------------------------------------------

/// The ADR-0094 D2 method vocabulary this interface admits (D1's `methods`
/// keys, D2's `enum method`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Method {
    Get,
    Head,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "GET" => Some(Method::Get),
            "HEAD" => Some(Method::Head),
            "POST" => Some(Method::Post),
            "PUT" => Some(Method::Put),
            "PATCH" => Some(Method::Patch),
            "DELETE" => Some(Method::Delete),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Head => "HEAD",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
        }
    }

    /// D2.1: only these three may carry a request body.
    pub(crate) fn allows_body(self) -> bool {
        matches!(self, Method::Post | Method::Put | Method::Patch)
    }
}

// ---------------------------------------------------------------------------
// D1 — the connector's `verbAccess` opt-in.
// ---------------------------------------------------------------------------

/// A connector's parsed, valid `verbAccess` record (D1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct VerbAccess {
    /// Deployed route patterns a calling frame's own route pattern is matched
    /// against byte-for-byte (D1: "no normalization").
    pub(crate) verbs: Vec<String>,
    /// The `$policy` list grammar (ADR-0031), naming whose deployed code may
    /// call. Never contains [`Subject::Public`] — [`parse_verb_access`]
    /// refuses a record that does (D1: "authorship is named").
    pub(crate) authors: Vec<Subject>,
    /// A validated, non-empty subset of `{"schedule", "request"}` (D3).
    pub(crate) triggers: Vec<String>,
    pub(crate) methods: BTreeMap<Method, Vec<String>>,
    pub(crate) content_types: Vec<String>,
    pub(crate) sinks: Vec<String>,
    pub(crate) min_interval_seconds: u64,
    pub(crate) calls_per_tree: u32,
    /// Lowercase name → literal value, identification-only (D1).
    pub(crate) headers: Vec<(String, String)>,
}

/// The three-way outcome D3 step 10 dispatches on: no `verbAccess` at all
/// (rule `verb-access-off`), a malformed one (`egress-connector-invalid`,
/// propagated verbatim), or a valid one.
#[derive(Clone, Debug)]
pub(crate) enum VerbAccessOutcome {
    Absent,
    Invalid(EgressError),
    Valid(VerbAccess),
}

/// D1: parse and fully validate a connector's `verbAccess` member. Never
/// partially honored — any violation refuses the WHOLE record
/// (`egress-connector-invalid`), with the rule named in the detail.
///
/// `sink_prefix_pattern` is `RESTACT_EGRESS_SINK_PREFIX` in the
/// `RESTACT_EGRESS_CONNECTOR_PREFIX` placeholder grammar (D6) — injected
/// rather than read from the environment, so this stays a pure function of
/// its arguments.
pub(crate) fn parse_verb_access(
    connector: &str,
    record: &BTreeMap<String, String>,
    sink_prefix_pattern: &str,
) -> VerbAccessOutcome {
    let Some(raw) = record.get("verbAccess") else {
        return VerbAccessOutcome::Absent;
    };
    match parse_verb_access_inner(connector, raw, record, sink_prefix_pattern) {
        Ok(va) => VerbAccessOutcome::Valid(va),
        Err(e) => VerbAccessOutcome::Invalid(e),
    }
}

fn parse_verb_access_inner(
    connector: &str,
    raw: &str,
    record: &BTreeMap<String, String>,
    sink_prefix_pattern: &str,
) -> Result<VerbAccess, EgressError> {
    let _ = (connector, raw, record, sink_prefix_pattern);
    // STUB (U-1 RED phase): always report "no verbAccess", which is wrong for
    // every test that supplies one. Replaced with the real D1 validation in
    // the GREEN pass.
    Err(EgressError::new(egress::EGRESS_CONNECTOR_INVALID, "stub".to_string()))
}

// ---------------------------------------------------------------------------
// D1's scope-root rule.
// ---------------------------------------------------------------------------

/// The result of deriving a connector's scope root from its own path and
/// `RESTACT_EGRESS_CONNECTOR_PREFIX` (D1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ScopeRoot {
    /// The prefix pattern carries no placeholder segment — D1: "the rule is
    /// vacuous" (always admitted).
    Vacuous,
    /// The derived scope-root object path.
    Path(String),
}

/// D1: "the object at the connector's path truncated after the last segment
/// that matched a placeholder of `RESTACT_EGRESS_CONNECTOR_PREFIX`" — e.g.
/// pattern `ws/{ws}/connectors`, connector `ws/a/connectors/nws` → `ws/a`.
/// Pure: a placeholder-pattern match against two strings, nothing else.
pub(crate) fn derive_scope_root(_prefix_pattern: &str, _connector_path: &str) -> ScopeRoot {
    // STUB (U-1 RED phase).
    ScopeRoot::Vacuous
}

/// D3 step 11: does the scope root's owner equal the connector's own owner?
/// `scope_root_owner` is `None` when the scope root object does not exist —
/// D1: "an absent scope root refuses."
pub(crate) fn scope_owner_ok(
    _scope_root: &ScopeRoot,
    _scope_root_owner: Option<&str>,
    _connector_owner: &str,
) -> Result<(), EgressError> {
    // STUB (U-1 RED phase).
    Ok(())
}

// ---------------------------------------------------------------------------
// D2.1 — method / path / body / content-type.
// ---------------------------------------------------------------------------

/// D2.1: is this call's shape admitted by the connector's own `verbAccess`?
/// Covers matrix rows 32–35. `target_path` is the bare path (no query) —
/// query handling is U-3's job, once a real request target is threaded here.
pub(crate) fn check_request_shape(
    _va: &VerbAccess,
    _method: Method,
    _target_path: &str,
    _body_present: bool,
    _content_type: Option<&str>,
) -> Result<(), EgressError> {
    // STUB (U-1 RED phase).
    Ok(())
}

// ---------------------------------------------------------------------------
// D3 — the 16-step admission precedence predicate.
// ---------------------------------------------------------------------------

/// Every fact [`check_admission`] needs, at U-1's level of resolution: steps
/// that require real store/tree-execution state are pre-resolved by the
/// caller (a later task's job to actually resolve); steps whose logic is pure
/// data are evaluated inside `check_admission` itself from the fields below
/// that carry the raw material (`verb_access`, `method`, `target_path`, …).
#[derive(Clone, Debug)]
pub(crate) struct AdmissionRequest {
    /// Step 1 (D7).
    pub(crate) in_isolation_worker: bool,
    /// Step 2 (D2.2): the frame is an `action`.
    pub(crate) is_action: bool,
    /// Step 3: the frame's effective capability set includes `outbound`.
    pub(crate) has_outbound_capability: bool,
    /// Step 4 (D8): the feature exists on this host.
    pub(crate) feature_enabled: bool,
    /// Step 5: the frame is the tree root.
    pub(crate) is_tree_root: bool,
    /// Step 6 / 15: the tree's total outbound-attempt count, already
    /// incremented for THIS attempt.
    pub(crate) tree_attempt_count: u32,
    /// Step 7: the tree has already called through a DIFFERENT connector.
    pub(crate) other_connector_already_used: bool,
    /// Step 8 (D4 ¶1): the frame principal is anonymous or a sub-token.
    pub(crate) frame_is_anonymous_or_subtoken: bool,
    /// Whether the invoker differs from the frame principal (`runs_as=owner`).
    pub(crate) invoker_differs_from_frame: bool,
    /// Step 8: the invoker is anonymous or a sub-token.
    pub(crate) invoker_is_anonymous_or_subtoken: bool,
    /// Step 9 (D4 ¶2): the frame principal is admitted by the connector's own
    /// explicit `read`.
    pub(crate) frame_admitted_by_connector_read: bool,
    /// Step 9: the invoker (when it differs) is admitted by the connector's
    /// own explicit `read` — the "real caller" half of dual admission.
    pub(crate) invoker_admitted_by_connector_read: bool,
    /// Step 10.
    pub(crate) verb_access: VerbAccessOutcome,
    /// Step 11: this connector's own derived scope root.
    pub(crate) scope_root: ScopeRoot,
    /// Step 11: the scope root object's `$owner`, `None` if it does not exist.
    pub(crate) scope_root_owner: Option<String>,
    /// Step 11 / 12: the connector's own `$owner`.
    pub(crate) connector_owner: String,
    /// Step 12: the calling frame's own deployed route pattern.
    pub(crate) calling_route: String,
    /// Step 12: the calling verb's deployed owner (`authors` is evaluated
    /// against this as a subject-only principal, ADR-0045).
    pub(crate) deployed_owner: String,
    /// Step 13: is this tree's origin a member of the connector's `triggers`?
    pub(crate) origin_in_triggers: bool,
    /// Step 14 (D2.1).
    pub(crate) method: Method,
    pub(crate) target_path: String,
    pub(crate) body_present: bool,
    pub(crate) content_type: Option<String>,
    /// Step 15: is this the FIRST admitted call of the tree through THIS
    /// connector? (D5: only the first call of a tree claims/checks the floor;
    /// later calls in the same tree proceed.)
    pub(crate) is_first_call_in_tree: bool,
    /// Step 16: ADR-0094's remaining refusals (allowlist, blocked addresses,
    /// bounds, quota, in-flight, splice, send), pre-resolved by the caller —
    /// `None` when that surface already admitted the call.
    pub(crate) adr0094_refusal: Option<EgressError>,
}

/// D3: the 16-step admission precedence predicate, pure. Returns the FIRST
/// step's refusal in order — never a later one, even when several steps would
/// independently refuse (the ordering itself is part of the spec: D3's own
/// closing note — "steps 9 → 10–15 are ordered so that a principal who cannot
/// read the connector learns nothing about its `verbAccess`").
pub(crate) fn check_admission(
    _req: &AdmissionRequest,
    _limiter: &mut LimiterState,
    _now_ms: u64,
) -> Result<(), EgressError> {
    // STUB (U-1 RED phase): admits everything, which is wrong for every
    // negative-case test below.
    Ok(())
}

// ---------------------------------------------------------------------------
// D5 — the rate limiter (per connector, per node, process memory only).
// ---------------------------------------------------------------------------

/// D5's per-connector state: the admission floor's last-claimed instant, and
/// any upstream-`Retry-After` block. Every method below takes `now_ms`
/// explicitly (an injected clock) rather than reading the wall clock, so the
/// whole limiter is deterministic and replayable in a test.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LimiterState {
    last_admission_ms: Option<u64>,
    blocked_until_ms: Option<u64>,
}

impl LimiterState {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// D5: checked (and, on success, CLAIMED) only for the first call of a
    /// tree through this connector — `is_first_call_in_tree == false` always
    /// proceeds (D5: "later calls in the same tree proceed").
    pub(crate) fn admit(
        &mut self,
        _is_first_call_in_tree: bool,
        _min_interval_seconds: u64,
        _now_ms: u64,
    ) -> Result<(), EgressError> {
        // STUB (U-1 RED phase): never blocks.
        Ok(())
    }

    /// D5: record an upstream `429`/`503`'s `Retry-After`, already resolved to
    /// a (capped) second count by [`parse_retry_after_seconds`].
    pub(crate) fn record_retry_after_seconds(&mut self, _seconds: u64, _now_ms: u64) {
        // STUB (U-1 RED phase): no-op.
    }
}

#[allow(dead_code)]
fn too_soon(wait_seconds: u64) -> EgressError {
    EgressError::new(
        OUTBOUND_TOO_SOON,
        format!("wait {wait_seconds}s; rule floor"),
    )
}

/// D5: parse a `Retry-After` header value — a delta-seconds decimal string, or
/// an IMF-fixdate HTTP-date (`"Wed, 21 Oct 2015 07:28:00 GMT"`) — into a
/// second count relative to `now_ms`, capped at 24h. `None` on anything else.
/// No date-parsing crate: this is the one format this host ever needs to read
/// from this one header, so a small dependency-free parser stays a smaller
/// surface than a new dependency for it.
pub(crate) fn parse_retry_after_seconds(_value: &str, _now_ms: u64) -> Option<u64> {
    // STUB (U-1 RED phase).
    None
}

// ---------------------------------------------------------------------------
// Small pure helpers.
// ---------------------------------------------------------------------------

fn is_placeholder_seg(seg: &str) -> bool {
    seg == "*" || (seg.len() > 2 && seg.starts_with('{') && seg.ends_with('}'))
}

/// D6: is `path` on or under an INSTANCE of `pattern`? Unlike
/// [`egress::url_path_under`]'s OQ5 sibling (which requires at least one
/// segment past the pattern, since a connector may never itself sit at the
/// bare prefix), a sink MAY equal the instance itself — `ws/a/feeds` is a real
/// object a sink may legitimately name.
pub(crate) fn path_on_or_under_prefix_pattern(pattern: &str, path: &str) -> bool {
    let pat: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let seg: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if pat.is_empty() || seg.len() < pat.len() {
        return false;
    }
    pat.iter()
        .zip(seg.iter())
        .all(|(p, s)| is_placeholder_seg(p) || p == s)
}

fn json_string_array(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    invalid: &impl Fn(&str, String) -> EgressError,
) -> Result<Vec<String>, EgressError> {
    match obj.get(key) {
        None => Ok(Vec::new()),
        Some(v) => {
            let arr = v
                .as_array()
                .ok_or_else(|| invalid(key, format!("`verbAccess.{key}` is not a JSON array")))?;
            arr.iter()
                .map(|item| {
                    item.as_str().map(str::to_string).ok_or_else(|| {
                        invalid(key, format!("a `verbAccess.{key}` entry is not a string"))
                    })
                })
                .collect()
        }
    }
}

fn parse_path_prefixes(
    record: &BTreeMap<String, String>,
    invalid: &impl Fn(&str, String) -> EgressError,
) -> Result<Vec<String>, EgressError> {
    let raw = match record.get("pathPrefixes") {
        Some(r) => r,
        None => return Ok(Vec::new()),
    };
    let v: Value = serde_json::from_str(raw)
        .map_err(|_| invalid("path-prefixes", "`pathPrefixes` is not JSON".into()))?;
    let arr = v
        .as_array()
        .ok_or_else(|| invalid("path-prefixes", "`pathPrefixes` is not a JSON array".into()))?;
    let mut out = Vec::new();
    for item in arr {
        let p = item.as_str().ok_or_else(|| {
            invalid(
                "path-prefixes",
                "a `pathPrefixes` entry is not a string".into(),
            )
        })?;
        if egress::request_path_ok(p).is_err() {
            return Err(invalid(
                "path-prefixes",
                format!("`pathPrefixes` entry {p:?} is not a usable path"),
            ));
        }
        out.push(p.to_string());
    }
    Ok(out)
}

/// D1's `contentTypes` shape: `type/subtype`, lowercase, no parameters, no
/// wildcard.
fn content_type_ok(ct: &str) -> bool {
    if ct != ct.to_ascii_lowercase() || ct.contains(';') || ct.contains('*') {
        return false;
    }
    match ct.split_once('/') {
        Some((t, s)) => {
            !t.is_empty()
                && !s.is_empty()
                && t.bytes().all(is_token_byte)
                && s.bytes().all(is_token_byte)
        }
        None => false,
    }
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'+' || b == b'.'
}

/// D1's `headers` refusal list: host-owned framing names, the credential
/// names that must ride `secretRefs`/`splice` instead, and every typed-field
/// name this interface sends under its own fixed name.
fn is_refused_header_name(name: &str) -> bool {
    matches!(
        name,
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "upgrade"
            | "authorization"
            | "proxy-authorization"
            | "cookie"
            | "content-type"
            | "if-none-match"
            | "if-modified-since"
            | "if-match"
            | "if-unmodified-since"
            | "idempotency-key"
    )
}

fn is_printable_ascii_le(s: &str, max_bytes: usize) -> bool {
    s.len() <= max_bytes && s.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// Days since 1970-01-01 for a Gregorian civil date. Howard Hinnant's
/// `days_from_civil` (public-domain algorithm) — the one piece of date
/// arithmetic this host needs, for one header, kept dependency-free.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = (i64::from(m) + 9) % 12; // [0, 11]: Mar = 0 .. Feb = 11
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// Parse an IMF-fixdate HTTP-date (`"Wed, 21 Oct 2015 07:28:00 GMT"`) into
/// seconds since the Unix epoch. `None` on anything else — this host reads no
/// other HTTP-date variant.
fn parse_http_date_seconds_since_epoch(s: &str) -> Option<i64> {
    let (_, rest) = s.trim().split_once(", ")?;
    let mut parts = rest.split_whitespace();
    let day: u32 = parts.next()?.parse().ok()?;
    let month = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts.next()?.parse().ok()?;
    let time = parts.next()?;
    if parts.next()? != "GMT" || parts.next().is_some() {
        return None;
    }
    let mut t = time.split(':');
    let hh: i64 = t.next()?.parse().ok()?;
    let mm: i64 = t.next()?.parse().ok()?;
    let ss: i64 = t.next()?.parse().ok()?;
    if t.next().is_some()
        || !(0..24).contains(&hh)
        || !(0..60).contains(&mm)
        || !(0..60).contains(&ss)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Principal;

    // -- fixtures -----------------------------------------------------------

    const CONNECTOR: &str = "ws/a/connectors/nws";
    const SINK_PREFIX: &str = "ws/{ws}/feeds";

    fn base_va_members() -> BTreeMap<&'static str, String> {
        [
            ("verbs", r#"["ws/a/feeds/nws:refresh"]"#.to_string()),
            ("authors", r#"["sub:agent-1"]"#.to_string()),
            ("triggers", r#"["schedule","request"]"#.to_string()),
            ("methods", r#"{"GET":["/points"]}"#.to_string()),
            ("sinks", r#"["ws/a/feeds/nws"]"#.to_string()),
            ("minIntervalSeconds", r#""600""#.to_string()),
            ("callsPerTree", r#""3""#.to_string()),
        ]
        .into_iter()
        .collect()
    }

    /// `""` as a value removes the member (the `state_with_connector` idiom in
    /// `egress.rs`'s own test module).
    fn va_json(extra: &[(&str, &str)]) -> String {
        let mut m = base_va_members();
        for (k, v) in extra {
            if v.is_empty() {
                m.remove(k);
            } else {
                m.insert(k, (*v).to_string());
            }
        }
        let body = m
            .iter()
            .map(|(k, v)| format!("{k:?}:{v}"))
            .collect::<Vec<_>>()
            .join(",");
        format!("{{{body}}}")
    }

    fn record(extra: &[(&str, &str)]) -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        m.insert("$owner".to_string(), "alice".to_string());
        m.insert("pathPrefixes".to_string(), r#"["/points"]"#.to_string());
        m.insert("verbAccess".to_string(), va_json(&[]));
        for (k, v) in extra {
            if v.is_empty() {
                m.remove(*k);
            } else {
                m.insert((*k).to_string(), (*v).to_string());
            }
        }
        m
    }

    fn record_va(extra: &[(&str, &str)]) -> BTreeMap<String, String> {
        record(&[("verbAccess", &va_json(extra))])
    }

    fn parse(record: &BTreeMap<String, String>) -> VerbAccessOutcome {
        parse_verb_access(CONNECTOR, record, SINK_PREFIX)
    }

    fn assert_valid(outcome: VerbAccessOutcome) -> VerbAccess {
        match outcome {
            VerbAccessOutcome::Valid(va) => va,
            other => panic!("expected Valid, got {other:?}"),
        }
    }

    fn assert_invalid(outcome: VerbAccessOutcome, rule_substr: &str) {
        match outcome {
            VerbAccessOutcome::Invalid(e) => {
                assert_eq!(e.code, egress::EGRESS_CONNECTOR_INVALID, "{}", e.detail);
                assert!(
                    e.detail.contains(rule_substr),
                    "expected detail to mention {rule_substr:?}, got {:?}",
                    e.detail
                );
            }
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    // (`VerbAccessOutcome` derives `Debug` at its definition.)

    // -- row 6: no `verbAccess` at all --------------------------------------

    #[test]
    fn row6_no_verb_access_is_absent_not_invalid() {
        let rec = record(&[("verbAccess", "")]);
        match parse(&rec) {
            VerbAccessOutcome::Absent => {}
            other => panic!("expected Absent, got {other:?}"),
        }
    }

    // -- row 7: every malformed sub-member, individually --------------------

    #[test]
    fn row7_path_prefixes_absent() {
        let rec = record(&[("pathPrefixes", "")]);
        assert_invalid(parse(&rec), "path-prefixes");
    }

    #[test]
    fn row7_verbs_missing_or_empty() {
        assert_invalid(parse(&record_va(&[("verbs", "")])), "verbs");
        assert_invalid(parse(&record_va(&[("verbs", "[]")])), "verbs");
    }

    #[test]
    fn row7_authors_missing_or_empty() {
        assert_invalid(parse(&record_va(&[("authors", "")])), "authors");
        assert_invalid(parse(&record_va(&[("authors", "[]")])), "authors");
    }

    #[test]
    fn row7_authors_admitting_everyone_is_refused() {
        assert_invalid(
            parse(&record_va(&[("authors", r#"["public"]"#)])),
            "authors",
        );
    }

    #[test]
    fn row7_authors_unparseable_matcher_is_refused() {
        assert_invalid(
            parse(&record_va(&[("authors", r#"["not-a-matcher"]"#)])),
            "authors",
        );
    }

    #[test]
    fn row7_triggers_missing_empty_or_unknown() {
        assert_invalid(parse(&record_va(&[("triggers", "")])), "triggers");
        assert_invalid(parse(&record_va(&[("triggers", "[]")])), "triggers");
        assert_invalid(
            parse(&record_va(&[("triggers", r#"["hook"]"#)])),
            "triggers",
        );
    }

    #[test]
    fn row7_methods_missing_or_empty() {
        assert_invalid(parse(&record_va(&[("methods", "")])), "methods");
        assert_invalid(parse(&record_va(&[("methods", "{}")])), "methods");
    }

    #[test]
    fn row7_method_outside_the_six_is_refused() {
        assert_invalid(
            parse(&record_va(&[("methods", r#"{"TRACE":["/points"]}"#)])),
            "methods",
        );
    }

    #[test]
    fn row7_method_prefix_outside_path_prefixes_segment_wise() {
        // `/pointsx` is NOT `/points` at a segment boundary.
        assert_invalid(
            parse(&record_va(&[("methods", r#"{"GET":["/pointsx"]}"#)])),
            "methods",
        );
        // An interior `..` is refused by the reused `request_path_ok`.
        assert_invalid(
            parse(&record_va(&[(
                "methods",
                r#"{"GET":["/points/../secret"]}"#,
            )])),
            "methods",
        );
    }

    #[test]
    fn row7_body_method_with_no_content_types_is_refused() {
        assert_invalid(
            parse(&record(&[
                ("pathPrefixes", r#"["/points"]"#),
                (
                    "verbAccess",
                    &va_json(&[("methods", r#"{"POST":["/points"]}"#)]),
                ),
            ])),
            "content-types",
        );
    }

    #[test]
    fn row7_wildcard_content_type_is_refused() {
        assert_invalid(
            parse(&record(&[(
                "verbAccess",
                &va_json(&[
                    ("methods", r#"{"POST":["/points"]}"#),
                    ("contentTypes", r#"["application/*"]"#),
                ]),
            )])),
            "content-types",
        );
    }

    #[test]
    fn row7_splice_body_with_no_body_method_is_refused() {
        let rec = record(&[("splice", r#"{"body":{"/x":"${secret:ws/a/secrets/k}"}}"#)]);
        let mut rec = rec;
        rec.insert(
            "secretRefs".to_string(),
            r#"["ws/a/secrets/k"]"#.to_string(),
        );
        assert_invalid(parse(&rec), "splice-body");
    }

    #[test]
    fn row7_headers_refusals() {
        for bad in [
            r#"{"authorization":"x"}"#,
            r#"{"user-agent":"has ${secret: in it"}"#,
            r#"{"host":"x"}"#,
            r#"{"content-type":"x"}"#,
            r#"{"if-none-match":"x"}"#,
        ] {
            assert_invalid(parse(&record_va(&[("headers", bad)])), "headers");
        }
    }

    #[test]
    fn row7_headers_splice_collision_is_refused() {
        let mut rec = record(&[(
            "verbAccess",
            &va_json(&[("headers", r#"{"x-api-key":"v"}"#)]),
        )]);
        rec.insert(
            "splice".to_string(),
            r#"{"headers":{"x-api-key":"${secret:ws/a/secrets/k}"}}"#.to_string(),
        );
        rec.insert(
            "secretRefs".to_string(),
            r#"["ws/a/secrets/k"]"#.to_string(),
        );
        assert_invalid(parse(&rec), "headers");
    }

    #[test]
    fn row7_splice_headers_naming_content_type_or_typed_field_is_refused() {
        for name in ["content-type", "if-modified-since", "idempotency-key"] {
            let mut rec = record(&[]);
            rec.insert(
                "splice".to_string(),
                format!(r#"{{"headers":{{"{name}":"${{secret:ws/a/secrets/k}}"}}}}"#),
            );
            rec.insert(
                "secretRefs".to_string(),
                r#"["ws/a/secrets/k"]"#.to_string(),
            );
            assert_invalid(parse(&rec), "splice-headers");
        }
    }

    #[test]
    fn row7_sink_outside_the_prefix_is_refused() {
        assert_invalid(
            parse(&record_va(&[("sinks", r#"["elsewhere/a/feeds/nws"]"#)])),
            "sinks",
        );
    }

    #[test]
    fn row7_min_interval_seconds_below_floor_is_refused() {
        assert_invalid(
            parse(&record_va(&[("minIntervalSeconds", r#""9""#)])),
            "min-interval-seconds",
        );
    }

    #[test]
    fn row7_calls_per_tree_out_of_range_is_refused() {
        assert_invalid(
            parse(&record_va(&[("callsPerTree", r#""0""#)])),
            "calls-per-tree",
        );
        assert_invalid(
            parse(&record_va(&[("callsPerTree", r#""9""#)])),
            "calls-per-tree",
        );
    }

    #[test]
    fn row7_unknown_sub_member_is_refused() {
        let va = "{\"bogus\":\"x\",".to_string() + &va_json(&[])[1..];
        assert_invalid(parse(&record(&[("verbAccess", &va)])), "verb-access-member");
    }

    #[test]
    fn a_fully_valid_record_parses() {
        let va = assert_valid(parse(&record(&[])));
        assert_eq!(va.min_interval_seconds, 600);
        assert_eq!(va.calls_per_tree, 3);
        assert_eq!(va.verbs, vec!["ws/a/feeds/nws:refresh".to_string()]);
    }

    #[test]
    fn calls_per_tree_defaults_to_the_host_ceiling_when_absent() {
        let va = assert_valid(parse(&record_va(&[("callsPerTree", "")])));
        assert_eq!(va.calls_per_tree, HOST_CALL_CEILING);
    }

    // -- row 8 / 9 / 9b: verb-not-listed, verb-author, scope-owner ----------

    fn baseline_va() -> VerbAccess {
        assert_valid(parse(&record(&[])))
    }

    #[test]
    fn row9_deployed_owner_not_admitted_by_authors_vs_positive_control() {
        let va = baseline_va();
        let stranger = crate::wasm_exec::registrant_principal("mallory");
        assert!(!va.authors.iter().any(|s| s.matches(&stranger, "alice")));
        let agent = crate::wasm_exec::registrant_principal("agent-1");
        assert!(va.authors.iter().any(|s| s.matches(&agent, "alice")));
    }

    #[test]
    fn row9b_scope_owner_editor_agent_and_absent_all_refuse_positive_admits() {
        let scope_root = ScopeRoot::Path("ws/a".to_string());
        // Editor-owned connector: scope root owner (workspace owner) differs.
        assert!(scope_owner_ok(&scope_root, Some("alice"), "nathan").is_err());
        // Agent-subject-owned connector.
        assert!(scope_owner_ok(&scope_root, Some("alice"), "agent-1").is_err());
        // Scope root absent.
        assert!(scope_owner_ok(&scope_root, None, "alice").is_err());
        // Positive control: the workspace owner's own connector.
        assert!(scope_owner_ok(&scope_root, Some("alice"), "alice").is_ok());
        // Vacuous pattern: always admitted regardless of owner facts.
        assert!(scope_owner_ok(&ScopeRoot::Vacuous, None, "anyone").is_ok());
    }

    #[test]
    fn derive_scope_root_matches_the_d1_worked_example() {
        assert_eq!(
            derive_scope_root("ws/{ws}/connectors", "ws/a/connectors/nws"),
            ScopeRoot::Path("ws/a".to_string())
        );
        assert_eq!(
            derive_scope_root("connectors", "connectors/nws"),
            ScopeRoot::Vacuous
        );
    }

    // -- rows 32-35: D2.1 method / path / body / content-type ---------------

    fn shape_va() -> VerbAccess {
        assert_valid(parse(&record(&[(
            "verbAccess",
            &va_json(&[
                (
                    "methods",
                    r#"{"GET":["/points/current"],"POST":["/points/refresh"]}"#,
                ),
                ("contentTypes", r#"["application/json"]"#),
            ]),
        )])))
    }

    #[test]
    fn row32_method_not_in_methods() {
        let va = shape_va();
        let err = check_request_shape(&va, Method::Delete, "/points", false, None).unwrap_err();
        assert_eq!(err.code, OUTBOUND_NOT_ADMITTED);
        assert!(err.detail.contains("rule method"), "{}", err.detail);
    }

    #[test]
    fn row33_path_outside_the_methods_own_prefixes_segment_wise() {
        let va = shape_va();
        // GET's own prefix is `/points/current`: a byte-`starts_with` would
        // wrongly admit `/points/currentx` (the ADR-0092 M4 lesson), and every
        // interior-traversal spelling must still be refused segment-wise.
        for bad in [
            "/points/currentx",
            "/points/current/../../secret",
            "/points/current//x",
            "/points/current\\x",
            "/points/current%2e%2e",
        ] {
            let err = check_request_shape(&va, Method::Get, bad, false, None).unwrap_err();
            assert_eq!(err.code, OUTBOUND_NOT_ADMITTED, "{bad}: {}", err.detail);
            assert!(err.detail.contains("rule path"), "{bad}: {}", err.detail);
        }
        // A path only POST lists is refused for GET (row 33's other half).
        let err =
            check_request_shape(&va, Method::Get, "/points/refresh", false, None).unwrap_err();
        assert!(err.detail.contains("rule path"), "{}", err.detail);
        // Positive control: GET's own prefix, and a path properly under it.
        assert!(check_request_shape(&va, Method::Get, "/points/current", false, None).is_ok());
        assert!(
            check_request_shape(&va, Method::Get, "/points/current/detail", false, None).is_ok()
        );
    }

    #[test]
    fn row34_body_on_get_head_delete_is_refused() {
        for m in [Method::Get, Method::Head, Method::Delete] {
            // Only GET is actually admitted by `shape_va()`'s method table, so
            // use a table that admits every method to isolate the body rule.
            let va = assert_valid(parse(&record(&[(
                "verbAccess",
                &va_json(&[(
                    "methods",
                    r#"{"GET":["/points"],"HEAD":["/points"],"DELETE":["/points"]}"#,
                )]),
            )])));
            let err =
                check_request_shape(&va, m, "/points", true, Some("application/json")).unwrap_err();
            assert_eq!(err.code, OUTBOUND_BODY_NOT_ALLOWED, "{m:?}: {}", err.detail);
        }
    }

    #[test]
    fn row35_body_with_unlisted_or_absent_content_type() {
        let va = shape_va();
        let err = check_request_shape(
            &va,
            Method::Post,
            "/points/refresh",
            true,
            Some("text/plain"),
        )
        .unwrap_err();
        assert_eq!(err.code, OUTBOUND_CONTENT_TYPE_REFUSED, "{}", err.detail);
        let err =
            check_request_shape(&va, Method::Post, "/points/refresh", true, None).unwrap_err();
        assert_eq!(err.code, OUTBOUND_CONTENT_TYPE_REFUSED, "{}", err.detail);
        // Positive control.
        assert!(check_request_shape(
            &va,
            Method::Post,
            "/points/refresh",
            true,
            Some("application/json")
        )
        .is_ok());
    }

    // -- the D3 precedence predicate: baseline + one-field-flip per row -----

    fn passing_admission() -> AdmissionRequest {
        AdmissionRequest {
            in_isolation_worker: false,
            is_action: true,
            has_outbound_capability: true,
            feature_enabled: true,
            is_tree_root: true,
            tree_attempt_count: 1,
            other_connector_already_used: false,
            frame_is_anonymous_or_subtoken: false,
            invoker_differs_from_frame: false,
            invoker_is_anonymous_or_subtoken: false,
            frame_admitted_by_connector_read: true,
            invoker_admitted_by_connector_read: true,
            verb_access: VerbAccessOutcome::Valid(baseline_va()),
            scope_root: ScopeRoot::Path("ws/a".to_string()),
            scope_root_owner: Some("alice".to_string()),
            connector_owner: "alice".to_string(),
            calling_route: "ws/a/feeds/nws:refresh".to_string(),
            deployed_owner: "agent-1".to_string(),
            origin_in_triggers: true,
            method: Method::Get,
            target_path: "/points".to_string(),
            body_present: false,
            content_type: None,
            is_first_call_in_tree: true,
            adr0094_refusal: None,
        }
    }

    fn admits(req: &AdmissionRequest) -> Result<(), EgressError> {
        let mut limiter = LimiterState::new();
        check_admission(req, &mut limiter, 1_000_000)
    }

    #[test]
    fn baseline_admission_is_admitted() {
        assert!(admits(&passing_admission()).is_ok());
    }

    #[test]
    fn row6_verb_access_off() {
        let req = AdmissionRequest {
            verb_access: VerbAccessOutcome::Absent,
            ..passing_admission()
        };
        let err = admits(&req).unwrap_err();
        assert_eq!(err.code, OUTBOUND_NOT_ADMITTED);
        assert!(err.detail.contains("verb-access-off"), "{}", err.detail);
    }

    #[test]
    fn row7_malformed_verb_access_propagates_verbatim() {
        let inner = EgressError::new(
            egress::EGRESS_CONNECTOR_INVALID,
            "boom; rule verbs".to_string(),
        );
        let req = AdmissionRequest {
            verb_access: VerbAccessOutcome::Invalid(inner.clone()),
            ..passing_admission()
        };
        assert_eq!(admits(&req).unwrap_err(), inner);
    }

    #[test]
    fn row8_calling_route_not_listed() {
        let req = AdmissionRequest {
            calling_route: "ws/a/feeds/nws:otherVerb".to_string(),
            ..passing_admission()
        };
        let err = admits(&req).unwrap_err();
        assert_eq!(err.code, OUTBOUND_NOT_ADMITTED);
        assert!(err.detail.contains("verb-not-listed"), "{}", err.detail);
    }

    #[test]
    fn row9_verb_author_refused_then_positive_control() {
        let req = AdmissionRequest {
            deployed_owner: "mallory".to_string(),
            ..passing_admission()
        };
        let err = admits(&req).unwrap_err();
        assert_eq!(err.code, OUTBOUND_NOT_ADMITTED);
        assert!(err.detail.contains("verb-author"), "{}", err.detail);

        // Positive control: an author other than the connector's OWNER (an
        // agent subject) whom `authors` names is admitted.
        assert!(admits(&passing_admission()).is_ok());
    }

    #[test]
    fn row9b_scope_owner_mismatch_and_absent_refuse() {
        let req = AdmissionRequest {
            scope_root_owner: Some("nathan".to_string()),
            ..passing_admission()
        };
        let err = admits(&req).unwrap_err();
        assert_eq!(err.code, OUTBOUND_NOT_ADMITTED);
        assert!(err.detail.contains("scope-owner"), "{}", err.detail);

        let req = AdmissionRequest {
            scope_root_owner: None,
            ..passing_admission()
        };
        let err = admits(&req).unwrap_err();
        assert!(err.detail.contains("scope-owner"), "{}", err.detail);
    }

    #[test]
    fn row12_second_connector_in_one_tree() {
        let req = AdmissionRequest {
            other_connector_already_used: true,
            ..passing_admission()
        };
        let err = admits(&req).unwrap_err();
        assert_eq!(err.code, OUTBOUND_NOT_ADMITTED);
        assert!(err.detail.contains("second-connector"), "{}", err.detail);
    }

    #[test]
    fn row13_principal_lacks_read_indistinguishable() {
        let req = AdmissionRequest {
            frame_admitted_by_connector_read: false,
            ..passing_admission()
        };
        let err = admits(&req).unwrap_err();
        assert_eq!(err.code, egress::EGRESS_DENIED);
    }

    #[test]
    fn row14a_real_caller_not_admitted_then_row14b_positive_control() {
        let req = AdmissionRequest {
            invoker_differs_from_frame: true,
            invoker_admitted_by_connector_read: false,
            ..passing_admission()
        };
        let err = admits(&req).unwrap_err();
        assert_eq!(err.code, egress::EGRESS_DENIED);
        assert!(err.detail.contains("real-caller"), "{}", err.detail);

        let req = AdmissionRequest {
            invoker_differs_from_frame: true,
            invoker_admitted_by_connector_read: true,
            ..passing_admission()
        };
        assert!(admits(&req).is_ok());
    }

    #[test]
    fn row15_anonymous_or_subtoken_invoker() {
        let req = AdmissionRequest {
            invoker_differs_from_frame: true,
            invoker_is_anonymous_or_subtoken: true,
            ..passing_admission()
        };
        assert_eq!(admits(&req).unwrap_err().code, egress::EGRESS_DENIED);

        let req = AdmissionRequest {
            frame_is_anonymous_or_subtoken: true,
            ..passing_admission()
        };
        assert_eq!(admits(&req).unwrap_err().code, egress::EGRESS_DENIED);
    }

    #[test]
    fn row16_calls_exceeded_host_ceiling_and_connector_value() {
        // The connector's own `callsPerTree` is 3 (the fixture): the 4th
        // attempt is refused even though the host ceiling (8) is not reached.
        let req = AdmissionRequest {
            tree_attempt_count: 4,
            ..passing_admission()
        };
        assert_eq!(admits(&req).unwrap_err().code, OUTBOUND_CALLS_EXCEEDED);

        // The 9th attempt trips the HOST ceiling even with `callsPerTree`
        // absent (defaulting to 8).
        let va = assert_valid(parse(&record_va(&[("callsPerTree", "")])));
        let req = AdmissionRequest {
            tree_attempt_count: 9,
            verb_access: VerbAccessOutcome::Valid(va),
            ..passing_admission()
        };
        assert_eq!(admits(&req).unwrap_err().code, OUTBOUND_CALLS_EXCEEDED);
    }

    #[test]
    fn row17_and_row18_rate_limiting_through_check_admission() {
        let mut limiter = LimiterState::new();
        let req = passing_admission();
        // 17a: a second TREE inside `minIntervalSeconds` (600s) is refused,
        // and the refusal is not metered (there is nothing more to assert
        // about metering at this pure layer — U-3's job — beyond the code).
        assert!(check_admission(&req, &mut limiter, 1_000_000).is_ok());
        let req2 = AdmissionRequest {
            is_first_call_in_tree: true,
            ..passing_admission()
        };
        let err = check_admission(&req2, &mut limiter, 1_000_000 + 10_000).unwrap_err();
        assert_eq!(err.code, OUTBOUND_TOO_SOON);

        // 17b: the SAME tree's later calls proceed (is_first_call_in_tree =
        // false), even inside the floor.
        let req3 = AdmissionRequest {
            is_first_call_in_tree: false,
            tree_attempt_count: 2,
            ..passing_admission()
        };
        assert!(check_admission(&req3, &mut limiter, 1_000_000 + 10_000).is_ok());

        // 17c: after the interval, a new tree is admitted (controllable
        // clock).
        let req4 = AdmissionRequest {
            is_first_call_in_tree: true,
            ..passing_admission()
        };
        assert!(check_admission(&req4, &mut limiter, 1_000_000 + 600_000).is_ok());
    }

    #[test]
    fn row18_upstream_retry_after_blocks_until_it_elapses() {
        let mut limiter = LimiterState::new();
        limiter.record_retry_after_seconds(120, 1_000_000);
        let req = AdmissionRequest {
            is_first_call_in_tree: true,
            ..passing_admission()
        };
        let err = check_admission(&req, &mut limiter, 1_000_000 + 60_000).unwrap_err();
        assert_eq!(err.code, OUTBOUND_TOO_SOON);
        assert!(
            check_admission(&req, &mut limiter, 1_000_000 + 121_000).is_ok(),
            "should be admitted once the 120s block has elapsed"
        );
    }

    // -- D5 limiter: hand cases + a small oracle model -----------------------

    #[test]
    fn retry_after_parses_delta_seconds_and_http_date_capped_at_24h() {
        assert_eq!(parse_retry_after_seconds("120", 0), Some(120));
        assert_eq!(
            parse_retry_after_seconds(&(100 * 3600).to_string(), 0),
            Some(MAX_RETRY_AFTER_SECONDS)
        );
        // 1970-01-01T00:02:00Z is 120s after the epoch.
        let secs = parse_retry_after_seconds("Thu, 01 Jan 1970 00:02:00 GMT", 0).unwrap();
        assert_eq!(secs, 120);
        assert_eq!(parse_retry_after_seconds("not a date", 0), None);
    }

    #[test]
    fn d5_limiter_incremental_matches_fresh_replay_over_a_pseudo_random_schedule() {
        // Deterministic xorshift32 PRNG — no new dev-dependency for one test
        // (memory: state machines need an oracle, not hand cases).
        struct Lcg(u32);
        impl Lcg {
            fn next_u32(&mut self) -> u32 {
                let mut x = self.0;
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                self.0 = x;
                x
            }
            fn range(&mut self, n: u32) -> u32 {
                self.next_u32() % n
            }
        }

        #[derive(Clone, Copy)]
        enum Event {
            Attempt {
                now_ms: u64,
                is_first: bool,
                min_interval_s: u64,
            },
            Retry {
                now_ms: u64,
                retry_s: u64,
            },
        }

        let mut rng = Lcg(0xC0FFEE);
        let mut events = Vec::new();
        let mut t: u64 = 0;
        for _ in 0..300 {
            t += u64::from(rng.range(2000));
            if rng.range(4) == 0 {
                events.push(Event::Retry {
                    now_ms: t,
                    retry_s: u64::from(rng.range(30)),
                });
            } else {
                events.push(Event::Attempt {
                    now_ms: t,
                    is_first: rng.range(3) != 0,
                    min_interval_s: 10 + u64::from(rng.range(5)),
                });
            }
        }

        let mut incremental = LimiterState::new();
        for (i, ev) in events.iter().enumerate() {
            match *ev {
                Event::Retry { now_ms, retry_s } => {
                    incremental.record_retry_after_seconds(retry_s, now_ms);
                }
                Event::Attempt {
                    now_ms,
                    is_first,
                    min_interval_s,
                } => {
                    let incremental_result =
                        incremental.admit(is_first, min_interval_s, now_ms).is_ok();

                    // Fresh replay from a blank slate over every STRICTLY
                    // EARLIER event, independent of the incremental struct's
                    // running state.
                    let mut fresh = LimiterState::new();
                    for earlier in &events[..i] {
                        match *earlier {
                            Event::Retry { now_ms, retry_s } => {
                                fresh.record_retry_after_seconds(retry_s, now_ms);
                            }
                            Event::Attempt {
                                now_ms,
                                is_first,
                                min_interval_s,
                            } => {
                                let _ = fresh.admit(is_first, min_interval_s, now_ms);
                            }
                        }
                    }
                    let fresh_result = fresh.admit(is_first, min_interval_s, now_ms).is_ok();
                    assert_eq!(
                        incremental_result, fresh_result,
                        "event {i} at {now_ms}ms diverged: incremental={incremental_result} \
                         fresh={fresh_result}"
                    );
                }
            }
        }
    }

    // -- sanity: the imports above are exercised even if a stub short-circuits
    #[test]
    fn principal_helper_is_reachable() {
        let p: Principal = crate::wasm_exec::registrant_principal("anonymous");
        assert!(p.is_anonymous());
    }
}
