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
    let invalid = |rule: &str, why: String| {
        EgressError::new(
            egress::EGRESS_CONNECTOR_INVALID,
            format!("connector {connector:?}: {why}; rule {rule}"),
        )
    };
    // Fix round 1 (SHOULD, D1 parse refusals): "a connector whose `kind` is
    // absent or `\"http\"` MAY carry `verbAccess`" — a typed connector (e.g.
    // `kind:"llm"`, ADR-0095) must not, reusing the exact "http" literal the
    // base ADR-0094 surface checks.
    if let Some(kind) = record.get("kind") {
        if kind != "http" {
            return Err(invalid(
                "kind",
                format!(
                    "a connector of kind {kind:?} may not carry `verbAccess` — only an absent \
                     `kind` or \"http\" may (D1)"
                ),
            ));
        }
    }
    let v: Value = serde_json::from_str(raw)
        .map_err(|_| invalid("verb-access", "`verbAccess` is not JSON".into()))?;
    let obj = v
        .as_object()
        .ok_or_else(|| invalid("verb-access", "`verbAccess` is not a JSON object".into()))?;
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "verbs"
                | "authors"
                | "triggers"
                | "methods"
                | "contentTypes"
                | "sinks"
                | "minIntervalSeconds"
                | "callsPerTree"
                | "headers"
        ) {
            return Err(invalid(
                "verb-access-member",
                format!("unknown `verbAccess` member {key:?}"),
            ));
        }
    }

    // D1: "A connector carrying `verbAccess` MUST also carry `pathPrefixes`."
    let path_prefixes = parse_path_prefixes(record, &invalid)?;
    if path_prefixes.is_empty() {
        return Err(invalid(
            "path-prefixes",
            "a connector carrying `verbAccess` must also carry a non-empty `pathPrefixes`".into(),
        ));
    }

    // `verbs`
    let verbs = json_string_array(obj, "verbs", &invalid)?;
    if verbs.is_empty() {
        return Err(invalid(
            "verbs",
            "`verbAccess.verbs` must be non-empty".into(),
        ));
    }

    // `authors`
    let author_tokens = json_string_array(obj, "authors", &invalid)?;
    if author_tokens.is_empty() {
        return Err(invalid(
            "authors",
            "`verbAccess.authors` must be non-empty".into(),
        ));
    }
    let authors = policy::parse_subjects(&author_tokens);
    if authors.iter().any(|s| matches!(s, Subject::Never)) {
        return Err(invalid(
            "authors",
            "`verbAccess.authors` contains an unparseable matcher".into(),
        ));
    }
    if authors.iter().any(|s| matches!(s, Subject::Public)) {
        return Err(invalid(
            "authors",
            "`verbAccess.authors` admits every principal (`public`); authorship must be named"
                .into(),
        ));
    }

    // `triggers`
    let triggers = json_string_array(obj, "triggers", &invalid)?;
    if triggers.is_empty() {
        return Err(invalid(
            "triggers",
            "`verbAccess.triggers` must be non-empty".into(),
        ));
    }
    for t in &triggers {
        if t != "schedule" && t != "request" {
            return Err(invalid(
                "triggers",
                format!("`verbAccess.triggers` entry {t:?} is not \"schedule\" or \"request\""),
            ));
        }
    }

    // `methods`
    let methods_obj = obj
        .get("methods")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            invalid(
                "methods",
                "`verbAccess.methods` is missing or not a JSON object".into(),
            )
        })?;
    if methods_obj.is_empty() {
        return Err(invalid(
            "methods",
            "`verbAccess.methods` must be non-empty".into(),
        ));
    }
    let mut methods = BTreeMap::new();
    for (name, prefixes_v) in methods_obj {
        let method = Method::parse(name).ok_or_else(|| {
            invalid(
                "methods",
                format!("{name:?} is not one of GET/HEAD/POST/PUT/PATCH/DELETE"),
            )
        })?;
        let arr = prefixes_v.as_array().ok_or_else(|| {
            invalid(
                "methods",
                format!("`verbAccess.methods.{name}` is not a JSON array"),
            )
        })?;
        if arr.is_empty() {
            return Err(invalid(
                "methods",
                format!("`verbAccess.methods.{name}` must be non-empty"),
            ));
        }
        let mut prefixes = Vec::new();
        for item in arr {
            let p = item.as_str().ok_or_else(|| {
                invalid(
                    "methods",
                    format!("a `verbAccess.methods.{name}` entry is not a string"),
                )
            })?;
            if egress::request_path_ok(p).is_err() {
                return Err(invalid(
                    "methods",
                    format!("`verbAccess.methods.{name}` entry {p:?} is not a usable path"),
                ));
            }
            if !path_prefixes.iter().any(|pp| egress::url_path_under(p, pp)) {
                return Err(invalid(
                    "methods",
                    format!(
                        "`verbAccess.methods.{name}` entry {p:?} is not under any `pathPrefixes` entry"
                    ),
                ));
            }
            prefixes.push(p.to_string());
        }
        methods.insert(method, prefixes);
    }
    let has_body_method = methods.keys().any(|m| m.allows_body());

    // `contentTypes`
    let content_types = match obj.get("contentTypes") {
        None => Vec::new(),
        Some(v) => {
            let arr = v.as_array().ok_or_else(|| {
                invalid(
                    "content-types",
                    "`verbAccess.contentTypes` is not a JSON array".into(),
                )
            })?;
            let mut out = Vec::new();
            for item in arr {
                let ct = item.as_str().ok_or_else(|| {
                    invalid(
                        "content-types",
                        "a `contentTypes` entry is not a string".into(),
                    )
                })?;
                if !content_type_ok(ct) {
                    return Err(invalid(
                        "content-types",
                        format!("`contentTypes` entry {ct:?} is not a bare lowercase type/subtype"),
                    ));
                }
                out.push(ct.to_string());
            }
            out
        }
    };
    // Fix round 1 (SHOULD, D1 parse refusals): a body-carrying method with
    // `contentTypes` PRESENT but empty (`[]`) is just as unusable as an
    // absent one — a record that can never admit a single request should
    // refuse at parse time, not at every subsequent call.
    if has_body_method && content_types.is_empty() {
        return Err(invalid(
            "content-types",
            "`verbAccess.methods` lists a body-carrying method (POST/PUT/PATCH) so \
             `contentTypes` must be present and non-empty"
                .into(),
        ));
    }

    // `sinks`
    let sinks_v = obj.get("sinks").and_then(Value::as_array).ok_or_else(|| {
        invalid(
            "sinks",
            "`verbAccess.sinks` is missing or not a JSON array".into(),
        )
    })?;
    let mut sinks = Vec::new();
    for item in sinks_v {
        let s = item
            .as_str()
            .ok_or_else(|| invalid("sinks", "a `sinks` entry is not a string".into()))?;
        if !egress::valid_object_path(s) || !path_on_or_under_prefix_pattern(sink_prefix_pattern, s)
        {
            return Err(invalid(
                "sinks",
                format!("sink {s:?} is not on or under an instance of the configured sink prefix"),
            ));
        }
        sinks.push(s.to_string());
    }

    // `minIntervalSeconds`
    // Fix round 1 (SHOULD): `.parse::<uNN>()` alone accepts a leading `+`
    // (std's unsigned-integer `FromStr` allows one) — "a decimal string" means
    // `1*DIGIT`, never a sign, so both numeral members below go through
    // `parse_strict_decimal_*` instead of a bare `.parse().ok()`.
    let min_interval_seconds = obj
        .get("minIntervalSeconds")
        .and_then(Value::as_str)
        .and_then(parse_strict_decimal_u64)
        .filter(|n| *n >= MIN_INTERVAL_FLOOR_SECONDS)
        .ok_or_else(|| {
            invalid(
                "min-interval-seconds",
                format!("`minIntervalSeconds` must be a decimal string >= \"{MIN_INTERVAL_FLOOR_SECONDS}\""),
            )
        })?;

    // `callsPerTree`
    let calls_per_tree = match obj.get("callsPerTree") {
        None => HOST_CALL_CEILING,
        Some(v) => v
            .as_str()
            .and_then(parse_strict_decimal_u32)
            .filter(|n| (1..=HOST_CALL_CEILING).contains(n))
            .ok_or_else(|| {
                invalid(
                    "calls-per-tree",
                    format!("`callsPerTree` must be a decimal string from \"1\" to \"{HOST_CALL_CEILING}\""),
                )
            })?,
    };

    // The connector's own `splice` (ADR-0094 D1/D4), cross-checked against
    // this interface's extra rules — reusing `egress::parse_splice` rather
    // than a second, divergent parser.
    let splice = match record.get("splice") {
        None => egress::Splice::default(),
        Some(raw) => egress::parse_splice(raw).map_err(|why| invalid("splice", why))?,
    };
    if !splice.body.is_empty() && !has_body_method {
        return Err(invalid(
            "splice-body",
            "`splice.body` slots exist but `verbAccess.methods` lists no body-carrying method"
                .into(),
        ));
    }
    for (name, _) in &splice.headers {
        if matches!(
            name.as_str(),
            "content-type"
                | "if-none-match"
                | "if-modified-since"
                | "if-match"
                | "if-unmodified-since"
                | "idempotency-key"
        ) {
            return Err(invalid(
                "splice-headers",
                format!(
                    "`splice.headers` must not name {name:?}, a typed field this interface sends \
                     under a fixed name"
                ),
            ));
        }
    }

    // `headers` (identification only — D1).
    let headers_obj = match obj.get("headers") {
        None => serde_json::Map::new(),
        Some(v) => v.as_object().cloned().ok_or_else(|| {
            invalid(
                "headers",
                "`verbAccess.headers` is not a JSON object".into(),
            )
        })?,
    };
    let mut headers = Vec::new();
    for (name, value_v) in &headers_obj {
        // Fix round 1 (SHOULD, D1 parse refusals): reuse `splice.headers`'
        // OWN name charset (`egress::is_lowercase_header_name`) rather than
        // this member's own narrower "already lowercase" check, which let a
        // name carry CR/LF, be empty, or contain `${secret:` — none of those
        // are in the shared alphanumeric/hyphen/underscore allowlist.
        if !egress::is_lowercase_header_name(name) {
            return Err(invalid(
                "headers",
                format!(
                    "`verbAccess.headers` name {name:?} is not a lowercase, non-empty, \
                     alphanumeric/hyphen/underscore header name"
                ),
            ));
        }
        let lname = name.clone();
        if is_refused_header_name(&lname) {
            return Err(invalid(
                "headers",
                format!("`verbAccess.headers` must not name {lname:?}"),
            ));
        }
        if splice.headers.iter().any(|(n, _)| n == &lname) {
            return Err(invalid(
                "headers",
                format!(
                    "`verbAccess.headers` name {lname:?} collides with a `splice.headers` slot"
                ),
            ));
        }
        let value = value_v.as_str().ok_or_else(|| {
            invalid(
                "headers",
                format!("`verbAccess.headers.{lname}` is not a string"),
            )
        })?;
        if !is_printable_ascii_le(value, 1024) {
            return Err(invalid(
                "headers",
                format!(
                    "`verbAccess.headers.{lname}` is not printable ASCII of at most 1024 bytes"
                ),
            ));
        }
        if value.contains("${secret:") {
            return Err(invalid(
                "headers",
                format!(
                    "`verbAccess.headers.{lname}` carries a `${{secret:` placeholder — credentials \
                     ride `secretRefs`/`splice`"
                ),
            ));
        }
        headers.push((lname, value.to_string()));
    }

    Ok(VerbAccess {
        verbs,
        authors,
        triggers,
        methods,
        content_types,
        sinks,
        min_interval_seconds,
        calls_per_tree,
        headers,
    })
}

// ---------------------------------------------------------------------------
// D1's scope-root rule.
// ---------------------------------------------------------------------------

/// The result of deriving a connector's scope root from its own path and
/// `RESTACT_EGRESS_CONNECTOR_PREFIX` (D1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ScopeRoot {
    /// The prefix pattern carries no placeholder segment and the connector's
    /// own path literally matches it — D1: "the rule is vacuous" (always
    /// admitted).
    Vacuous,
    /// The derived scope-root object path.
    Path(String),
    /// The connector's own path does not literally match
    /// `RESTACT_EGRESS_CONNECTOR_PREFIX`'s non-placeholder segments at their
    /// positions (too few segments, a literal segment differs, or the path
    /// itself is not a well-formed object path) — so no scope root can be
    /// derived at all. Refused the same way an absent scope root is
    /// (`outbound-not-admitted`, rule `scope-owner`). Chris approved this
    /// clarifying sentence for ADR-0104's scope-root definition, applying
    /// equally whether or not the pattern carries a placeholder (fix round
    /// 3, S-C.2 — see `state-U1.md`'s orchestrator ruling).
    NotUnderPrefix,
}

/// D1: "the object at the connector's path truncated after the last segment
/// that matched a placeholder of `RESTACT_EGRESS_CONNECTOR_PREFIX`" — e.g.
/// pattern `ws/{ws}/connectors`, connector `ws/a/connectors/nws` → `ws/a`.
/// Pure: a placeholder-pattern match against two strings, nothing else.
///
/// Fix round 1 (SHOULD): a placeholder segment matches anything, but a
/// LITERAL pattern segment must match the connector path's own segment at
/// that same position — the original version only checked segment COUNT via
/// `.min(seg.len())`, so a connector with no relation at all to the pattern's
/// literal segments (e.g. `apps/evil` against `ws/{ws}/connectors`) still
/// produced a `Path`, silently treating the whole connector path as its own
/// scope root.
///
/// Fix round 2 (S1): fix round 1 still only checked literal segments up to
/// and including the LAST placeholder, so a literal segment AFTER it (e.g.
/// the trailing `connectors` in `ws/{ws}/connectors`) was never checked —
/// `ws/a/pages/x` still derived a scope root. Every non-placeholder segment
/// of the FULL pattern is now checked.
///
/// Fix round 3 (S-B, S-C — the orchestrator's ruling on both, no ADR edit
/// beyond the round-2 sentence already applied): three corrections to round
/// 2's version.
/// - **S-B**: round 2 checked SEGMENTS, never whether `connector_path` was a
///   well-formed object path at all — `ws/../connectors/x`, `ws//a/…`,
///   `ws/a%2Fb/…`, a leading/trailing `/`, and a trailing `:verb` suffix
///   (`ws/a/connectors/nws:refresh`) all still derived a `Path`, the same
///   hole ADR-0094's own mediated-call surface closes with
///   [`egress::valid_object_path`] before any read. Reused here rather than
///   re-derived, refusing anything that function refuses.
/// - **S-C.1**: round 2 required `seg.len() > pat.len()` (strictly longer
///   than the WHOLE pattern), reasoning that a connector at exactly the
///   pattern's own length has no identity segment of its own. Chris ruled
///   this reasoning does not survive contact with the approved ADR-0104
///   text: `ws/a/connectors` (exactly `ws/{ws}/connectors`'s length) matches
///   every non-placeholder segment, so its scope root IS `ws/a`, full stop —
///   relaxed to `seg.len() >= pat.len()`.
/// - **S-C.2**: round 2 always returned `Vacuous` for a no-placeholder
///   pattern, regardless of whether `connector_path` matched it at all —
///   `derive_scope_root("connectors", "apps/x/nws")` was `Vacuous`. Chris
///   ruled the approved sentence governs a no-placeholder pattern too: a
///   non-matching connector refuses (`NotUnderPrefix`); only a MATCHING one
///   stays `Vacuous`.
///
/// Fix round 4 (N-6): `derive_scope_root("", connector_path)` and
/// `derive_scope_root("/", connector_path)` both return `Vacuous` for EVERY
/// `connector_path` — an empty or `/`-only pattern has no placeholder AND no
/// non-placeholder segment to mismatch, so `literal_match` is vacuously
/// true. This function does not, and should not, refuse an empty
/// `prefix_pattern` itself — that is `RESTACT_EGRESS_CONNECTOR_PREFIX`'s own
/// boot-time validation to do (`egress.rs`'s startup config check already
/// refuses both empty and bare-`/` prefixes, so this is unreachable today).
/// **U-3 MUST**: pass the boot-validated `RESTACT_EGRESS_CONNECTOR_PREFIX`
/// pattern here — never a `""` (or unvalidated) default, which would make
/// every connector's scope root vacuously admitted.
pub(crate) fn derive_scope_root(prefix_pattern: &str, connector_path: &str) -> ScopeRoot {
    if !egress::valid_object_path(connector_path) {
        return ScopeRoot::NotUnderPrefix;
    }
    let pat: Vec<&str> = prefix_pattern
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let seg: Vec<&str> = connector_path
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if seg.len() < pat.len() {
        return ScopeRoot::NotUnderPrefix;
    }
    let literal_match = pat
        .iter()
        .zip(seg.iter())
        .all(|(p, s)| is_placeholder_seg(p) || p == s);
    let Some(idx) = pat.iter().rposition(|p| is_placeholder_seg(p)) else {
        return if literal_match {
            ScopeRoot::Vacuous
        } else {
            ScopeRoot::NotUnderPrefix
        };
    };
    if !literal_match {
        return ScopeRoot::NotUnderPrefix;
    }
    ScopeRoot::Path(seg[..=idx].join("/"))
}

/// D3 step 11: does the scope root's owner equal the connector's own owner?
/// `scope_root_owner` is `None` when the scope root object does not exist —
/// D1: "an absent scope root refuses."
pub(crate) fn scope_owner_ok(
    scope_root: &ScopeRoot,
    scope_root_owner: Option<&str>,
    connector_owner: &str,
) -> Result<(), EgressError> {
    match scope_root {
        ScopeRoot::Vacuous => Ok(()),
        ScopeRoot::NotUnderPrefix => Err(outbound_not_admitted(
            "scope-owner",
            "the connector's own path does not match `RESTACT_EGRESS_CONNECTOR_PREFIX`'s \
             literal segments, so no scope root can be derived",
        )),
        ScopeRoot::Path(p) => match scope_root_owner {
            None => Err(outbound_not_admitted(
                "scope-owner",
                format!("the scope root {p:?} does not exist"),
            )),
            Some(owner) if owner == connector_owner => Ok(()),
            Some(owner) => Err(outbound_not_admitted(
                "scope-owner",
                format!(
                    "the scope root {p:?} is owned by {owner:?}, not this connector's owner \
                     {connector_owner:?}"
                ),
            )),
        },
    }
}

// ---------------------------------------------------------------------------
// D2.1 — method / path / body / content-type.
// ---------------------------------------------------------------------------

/// D2.1: is this call's shape admitted by the connector's own `verbAccess`?
/// Covers matrix rows 32–35. `target_path` is the bare path (no query) —
/// query handling is U-3's job, once a real request target is threaded here.
pub(crate) fn check_request_shape(
    va: &VerbAccess,
    method: Method,
    target_path: &str,
    body_present: bool,
    content_type: Option<&str>,
) -> Result<(), EgressError> {
    let Some(prefixes) = va.methods.get(&method) else {
        return Err(outbound_not_admitted(
            "method",
            format!(
                "{:?} is not a key of this connector's `verbAccess.methods`",
                method.as_str()
            ),
        ));
    };
    if egress::request_path_ok(target_path).is_err()
        || !prefixes
            .iter()
            .any(|p| egress::url_path_under(target_path, p))
    {
        return Err(outbound_not_admitted(
            "path",
            format!(
                "{target_path:?} is not under any of this connector's `methods.{}` prefixes",
                method.as_str()
            ),
        ));
    }
    if body_present {
        if !method.allows_body() {
            return Err(EgressError::new(
                OUTBOUND_BODY_NOT_ALLOWED,
                format!(
                    "{} may not carry a request body; rule body-method",
                    method.as_str()
                ),
            ));
        }
        match content_type {
            Some(ct) if va.content_types.iter().any(|c| c == ct) => {}
            _ => {
                return Err(EgressError::new(
                    OUTBOUND_CONTENT_TYPE_REFUSED,
                    format!(
                        "content type {content_type:?} is not in this connector's `contentTypes`; \
                         rule content-type"
                    ),
                ))
            }
        }
    }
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
    /// Step 9 (fix round 1, B2): ADR-0094's own D1/D3 connector-policy checks
    /// — governedness (D1 rule 1/3, `egress-connector-ungoverned`) and the
    /// `read` use-grant being explicit (`egress-denied` rule
    /// `read-not-explicit`) — pre-resolved by the caller via
    /// `egress::connector_own_policy_checks`, the SAME predicate ADR-0094's
    /// own mediated-call surface runs, never re-derived here. `Ok(())` when
    /// governed and explicit.
    pub(crate) connector_own_policy: Result<(), EgressError>,
    /// Step 10.
    pub(crate) verb_access: VerbAccessOutcome,
    /// This connector's own object path — e.g. `ws/a/connectors/nws`. Fix
    /// round 3 (S-A): the identity a [`FloorClaim`] is bound to, so a claim
    /// genuinely won for one connector can never be mistaken for one held
    /// against a different connector (even if the caller's own step-7 "only
    /// one connector per tree" bookkeeping is itself wrong).
    pub(crate) connector: String,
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
    /// Step 16: ADR-0094's remaining refusals (allowlist, blocked addresses,
    /// bounds, quota, in-flight, splice, send), pre-resolved by the caller —
    /// `None` when that surface already admitted the call.
    pub(crate) adr0094_refusal: Option<EgressError>,
}

/// A proof that THIS connector's D5 admission floor has already been claimed
/// by a genuinely ADMITTED call earlier in this tree.
///
/// Fix round 2, B1 (BLOCKING): the deleted `is_first_call_in_tree: bool`
/// field let a caller assert "not the tree's first call" independently of
/// whether an EARLIER call in that tree ever actually succeeded. The
/// reviewer's own two probes: (1) a tree refused as too-soon, retried with
/// `is_first` reported `false` because it wasn't attempt #1, was wrongly
/// ADMITTED inside the 600s floor; (2) after a step-16 rollback (the limiter
/// itself reverted, so no floor was ever truly claimed), a caller who still
/// marked its next attempt `is_first=false` let TWO trees land inside the
/// floor with no claim ever held by either. Both trace to the same root
/// cause: "first call" was a caller-supplied bool, not a fact this module
/// tracked. Each tree now holds its own `&mut Option<FloorClaim>` across
/// calls: the floor is checked only while it holds no claim FOR THIS
/// CONNECTOR, and a claim is set only once, on the call that is genuinely
/// admitted end-to-end — so a refused attempt (whether refused by the floor
/// itself or by a later step) can never be mistaken for a claim, and a retry
/// is floor-checked exactly like a first attempt, because as far as this
/// module can tell, it is one.
///
/// Fix round 3 (S-A) + fix round 4 correction (S-A′): what this actually
/// enforces, precisely — no more, no less. `check_admission` is the only
/// function IN THIS FILE that constructs one, on the final `Ok`; every other
/// function in this module only reads `floor_claim`'s `Option`, never
/// constructs a `FloorClaim` itself. It stores the connector's own path, so
/// a claim genuinely won for one connector is never mistaken for one held
/// against a DIFFERENT connector (see the connector match below) — an
/// independent backstop to step 7's "only one connector per tree" check, for
/// a caller whose own step-7 bookkeeping is itself wrong.
///
/// It carries no `Clone`/`PartialEq`/`Eq` — this closes exactly one hole:
/// DUPLICATING a claim, so it exists in two slots at once (the original
/// reviewer probe: cloning tree A's claim into tree C's slot admitted tree
/// C). **Fix round 4 correction: it does NOT, by itself, prevent reusing the
/// SAME slot across two different (logical) trees on the SAME connector, nor
/// moving a claim with `Option::take()` into a fresh slot with no clone at
/// all** — the reviewer's round-4 probes did both and admitted the second
/// tree inside the 600s floor either way; binding the claim to the connector
/// does not help here, because it IS the same connector. Rust's type system
/// has no notion of "this call belongs to tree X" to check against — from
/// this module's point of view, whoever holds the `&mut Option<FloorClaim>`
/// reference for a given `check_admission` call simply IS that call's tree.
/// The ONLY defense against slot reuse across trees is the U-3 MUST below;
/// there is no code-level enforcement of it, and none is possible from
/// inside this module. It also does **not** prevent something being
/// constructed as `FloorClaim(some_string)` by other code inside this same
/// source file (Rust's module privacy, not a stronger guarantee) — the
/// actual backstop against a bad U-3 caller driving the limiter directly is
/// that `check_admission` is the only real caller, and `LimiterState::admit`
/// is private to this module.
///
/// **U-3 MUST**: the `Option<FloorClaim>` slot's lifetime is exactly one
/// tree's — never persisted across trees (e.g. never kept inside
/// `LimiterState` or anywhere per-connector), and never reused for a
/// different tree by cloning, copying, or moving (`.take()`) a saved value
/// into a later tree's slot. This is the ONLY defense S-A has; nothing in
/// this module can detect a violation of it.
#[derive(Debug)]
pub(crate) struct FloorClaim(String);

/// D3: the 16-step admission precedence predicate, pure. Returns the FIRST
/// step's refusal in order — never a later one, even when several steps would
/// independently refuse (the ordering itself is part of the spec: D3's own
/// closing note — "steps 9 → 10–15 are ordered so that a principal who cannot
/// read the connector learns nothing about its `verbAccess`").
///
/// `floor_claim` is the caller's own per-tree slot (`None` until this
/// connector genuinely admits a call in this tree) — see [`FloorClaim`].
pub(crate) fn check_admission(
    req: &AdmissionRequest,
    limiter: &mut LimiterState,
    floor_claim: &mut Option<FloorClaim>,
    now_ms: u64,
) -> Result<(), EgressError> {
    // Fix round 4 (N-2): `req.connector` is not one of D3's numbered steps —
    // it is the identity `FloorClaim` binds to (S-A) and, per the U-3 MUST
    // below, must be the SAME canonical string used for the store read and
    // the limiter key. A "confidently wrong" string here (an interior `..`,
    // an empty string, a stray `/`) was previously trusted as a claim
    // identity with no check at all. Refused fail-closed, before anything
    // else, reusing ADR-0094's own `valid_object_path` rather than
    // re-deriving it. This round does NOT restructure the scope-root
    // derivation to run inside `check_admission` — `req.connector` and
    // `req.scope_root` stay two separately-supplied facts.
    //
    // U-3 MUST: `req.connector` is the ONE canonical `valid_object_path`
    // string used for (a) the store read that resolves the connector
    // record, (b) this `FloorClaim` binding, and (c) the `derive_scope_root`
    // call that produces `req.scope_root` — and each connector has its OWN
    // `LimiterState`, keyed by that same canonical string. A caller that
    // reads the connector under one spelling (e.g. with a trailing slash)
    // but keys its limiter map under a different spelling of the same
    // object reintroduces exactly the near-miss/case-fold hazard `FloorClaim`
    // binding (S-A, N-1) closes only for an EXACT match.
    if !egress::valid_object_path(&req.connector) {
        return Err(EgressError::new(
            egress::EGRESS_CONNECTOR_INVALID,
            format!(
                "{:?} is not a well-formed connector object path",
                req.connector
            ),
        ));
    }
    // 1 (D7)
    if req.in_isolation_worker {
        return Err(EgressError::new(
            OUTBOUND_ISOLATION,
            "a typed outbound call is refused inside an isolation worker, before any policy \
             read (D7)"
                .to_string(),
        ));
    }
    // 2 (D2.2)
    if !req.is_action {
        return Err(EgressError::new(
            OUTBOUND_FORBIDDEN_SIDE_EFFECT,
            "a `function` frame may not call `outbound.request` — every method is effectful by \
             construction (D2.2)"
                .to_string(),
        ));
    }
    // 3
    if !req.has_outbound_capability {
        return Err(EgressError::new(
            OUTBOUND_FORBIDDEN,
            "the frame's effective capability set does not include `outbound`".to_string(),
        ));
    }
    // 4 (D8)
    if !req.feature_enabled {
        return Err(EgressError::new(
            OUTBOUND_UNAVAILABLE,
            "the `outbound-connector` feature is not configured on this host (D8)".to_string(),
        ));
    }
    // 5
    if !req.is_tree_root {
        return Err(outbound_not_admitted(
            "not-root",
            "a listed verb invoked as a composed callee is never the tree root",
        ));
    }
    // 6: the HOST ceiling, checked before the connector record is even read.
    if req.tree_attempt_count > HOST_CALL_CEILING {
        return Err(EgressError::new(
            OUTBOUND_CALLS_EXCEEDED,
            format!(
                "the tree has attempted {} outbound calls; the host ceiling is {HOST_CALL_CEILING}",
                req.tree_attempt_count
            ),
        ));
    }
    // 7
    if req.other_connector_already_used {
        return Err(outbound_not_admitted(
            "second-connector",
            "the tree has already called through a different connector; only one connector per \
             tree",
        ));
    }
    // 8 (D4 ¶1): "refuse an anonymous or sub-token FRAME PRINCIPAL OR
    // INVOKER" — unconditional (fix round 1, SHOULD): the frame-vs-invoker
    // DIFFERENCE gates D4 ¶2's dual READ-admission check below, never this
    // anonymous/sub-token gate, which D4's own text never conditions on it.
    if req.frame_is_anonymous_or_subtoken || req.invoker_is_anonymous_or_subtoken {
        return Err(EgressError::new(
            egress::EGRESS_DENIED,
            "an anonymous or path-scoped sub-token principal may not cause a typed outbound \
             call; rule anonymous-or-subtoken"
                .to_string(),
        ));
    }
    // 9 (D4 ¶2's dual `read` admission, PLUS ADR-0094's own D1/D3 connector-
    // policy checks, folded into this SAME step, ahead of `verbAccess`,
    // rather than leaking it out through step 16 — fix round 1, B2).
    //
    // Fix round 3 correction (N-b) + fix round 4 correction (N-4): the frame
    // principal's OWN read check, immediately below
    // (`frame_admitted_by_connector_read`), is the existence oracle — a
    // principal who lacks read must learn nothing, so its detail stays
    // generic and path-free, indistinguishable from "no connector at this
    // path at all". The INVOKER'S check (`invoker_admitted_by_connector_
    // read`, right after) is intentionally DIFFERENT from that, not a
    // second copy of it: ADR-0104 D4 itself names this case `rule
    // real-caller` ("both must be admitted (`egress-denied`, rule
    // `real-caller`...)"), so the detail below saying so is the spec's own
    // required tag, not a leak — and it discloses nothing new anyway, since
    // reaching this check already means the FRAME passed the read check
    // above (the frame already knows the connector exists and is readable).
    // `connector_own_policy`'s checks are reached only AFTER both read
    // checks pass, for the same reason: its detail (`egress.rs`'s
    // `connector_own_policy_checks`, rule `read-not-explicit`) DOES name the
    // connector path, and that is not an oracle leak either. The DISTINCT
    // error code between an ungoverned connector (`egress-connector-
    // ungoverned`) and a plain read failure (`egress-denied`) is a separate,
    // narrower fact fix round 2 already established and is unaffected by
    // this correction.
    if !req.frame_admitted_by_connector_read {
        return Err(EgressError::new(
            egress::EGRESS_DENIED,
            "no connector readable at this route for this principal".to_string(),
        ));
    }
    if req.invoker_differs_from_frame && !req.invoker_admitted_by_connector_read {
        return Err(EgressError::new(
            egress::EGRESS_DENIED,
            "the real caller (invoker) is not admitted by the connector's own `read`; rule \
             real-caller"
                .to_string(),
        ));
    }
    if let Err(e) = &req.connector_own_policy {
        return Err(e.clone());
    }
    // 10
    let va = match &req.verb_access {
        VerbAccessOutcome::Absent => {
            return Err(outbound_not_admitted(
                "verb-access-off",
                "the connector carries no `verbAccess`",
            ))
        }
        VerbAccessOutcome::Invalid(e) => return Err(e.clone()),
        VerbAccessOutcome::Valid(va) => va,
    };
    // 11
    scope_owner_ok(
        &req.scope_root,
        req.scope_root_owner.as_deref(),
        &req.connector_owner,
    )?;
    // 12
    if !va.verbs.iter().any(|v| v == &req.calling_route) {
        return Err(outbound_not_admitted(
            "verb-not-listed",
            format!(
                "{:?} is not in this connector's `verbAccess.verbs`",
                req.calling_route
            ),
        ));
    }
    let registrant = crate::wasm_exec::registrant_principal(&req.deployed_owner);
    if !va
        .authors
        .iter()
        .any(|s| s.matches(&registrant, &req.connector_owner))
    {
        return Err(outbound_not_admitted(
            "verb-author",
            format!(
                "the deployed owner {:?} is not admitted by this connector's `verbAccess.authors`",
                req.deployed_owner
            ),
        ));
    }
    // 13
    if !req.origin_in_triggers {
        return Err(outbound_not_admitted(
            "trigger",
            "this tree's origin is not a member of this connector's `verbAccess.triggers`",
        ));
    }
    // 14 (D2.1)
    check_request_shape(
        va,
        req.method,
        &req.target_path,
        req.body_present,
        req.content_type.as_deref(),
    )?;
    // 15 (D5): the connector's OWN `callsPerTree`, then the admission floor /
    // upstream block.
    if req.tree_attempt_count > va.calls_per_tree {
        return Err(EgressError::new(
            OUTBOUND_CALLS_EXCEEDED,
            format!(
                "the tree has attempted {} calls through this connector; its own `callsPerTree` \
                 is {}",
                req.tree_attempt_count, va.calls_per_tree
            ),
        ));
    }
    // Fix round 1 (SHOULD, slot metering) + fix round 2 (B1, BLOCKING) + fix
    // round 3 (S-A, connector binding): snapshot the limiter before
    // tentatively claiming the floor, so a LATER refusal (step 16) can roll
    // it back — D5's floor is claimed by a call that is truly admitted; a
    // call this function goes on to refuse never was, and a refused tree
    // must not block the NEXT tree's otherwise-legitimate first call.
    // `is_first_call_in_tree` is derived from `floor_claim`, never from a
    // caller-supplied bool (see [`FloorClaim`]) — AND a claim held for a
    // DIFFERENT connector than this one is treated exactly like no claim at
    // all, never as "later call in tree, skip the floor": tentative here at
    // step 15, committed (bound to `req.connector`) only after step 16 also
    // passes.
    let pre_admit = limiter.clone();
    let claim_is_for_this_connector = matches!(
        floor_claim.as_ref(),
        Some(FloorClaim(claimed)) if *claimed == req.connector
    );
    let is_first_call_in_tree = !claim_is_for_this_connector;
    limiter.admit(is_first_call_in_tree, va.min_interval_seconds, now_ms)?;
    // 16: ADR-0094's remaining refusals, pre-resolved by the caller.
    if let Some(e) = &req.adr0094_refusal {
        *limiter = pre_admit;
        return Err(e.clone());
    }
    if is_first_call_in_tree {
        *floor_claim = Some(FloorClaim(req.connector.clone()));
    }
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

    /// D5: the upstream `Retry-After` block applies to EVERY call while it is
    /// active — "blocks `C` until then, by the same refusal", no exception for
    /// a tree's later calls (fix round 1, B3) — checked unconditionally,
    /// before the first-call-only floor below. The floor itself is checked
    /// (and, on success, CLAIMED) only for the first call of a tree through
    /// this connector — `is_first_call_in_tree == false` always proceeds past
    /// the floor (D5: "later calls in the same tree proceed").
    ///
    /// This is a pure, low-level primitive: it trusts `is_first_call_in_tree`
    /// at face value, by design — a caller who lies about it gets exactly
    /// what it asked for. [`check_admission`]'s [`FloorClaim`] is what makes
    /// the overall admission path safe against that (fix round 2, B1); this
    /// method never re-derives the claim itself.
    ///
    /// Fix round 3 (S-A): private, not `pub(crate)` — nothing outside this
    /// module ever called it directly, so nothing outside this module can
    /// bypass `check_admission`'s `FloorClaim` gate by driving the limiter
    /// on its own.
    fn admit(
        &mut self,
        is_first_call_in_tree: bool,
        min_interval_seconds: u64,
        now_ms: u64,
    ) -> Result<(), EgressError> {
        if let Some(until) = self.blocked_until_ms {
            if now_ms < until {
                let wait = (until - now_ms).div_ceil(1000).max(1);
                return Err(too_soon(wait));
            }
        }
        if !is_first_call_in_tree {
            return Ok(());
        }
        if let Some(last) = self.last_admission_ms {
            // Fix round 2 (nit): compute the ABSOLUTE target instant
            // (`last + floor`) and subtract `now_ms` from THAT, rather than
            // computing `elapsed = now_ms - last` (saturating at 0 on a
            // rolled-back clock) and subtracting elapsed from the floor. The
            // two are equal whenever `now_ms >= last`, but diverge exactly
            // when the clock has rolled back before `last`: the old formula
            // reported "wait `minIntervalSeconds`" — understating the true
            // remaining wait, which is until the clock catches back up to
            // `last` PLUS the floor, not just one floor's worth from now.
            let floor_ms = min_interval_seconds.saturating_mul(1000);
            let target_ms = last.saturating_add(floor_ms);
            if now_ms < target_ms {
                let wait = (target_ms - now_ms).div_ceil(1000).max(1);
                return Err(too_soon(wait));
            }
        }
        self.last_admission_ms = Some(now_ms);
        Ok(())
    }

    /// D5: record an upstream `429`/`503`'s `Retry-After`, already resolved to
    /// a (capped) second count by [`parse_retry_after_seconds`].
    ///
    /// Fix round 3 (N-d): takes the MAX of the new block end and any block
    /// already in effect, rather than unconditionally overwriting — two
    /// in-flight `429`s (e.g. one with a long `Retry-After`, a second racing
    /// in shortly after with a short one) must not let the shorter one
    /// shorten a block the first one already extended. The conservative
    /// choice is the LONGER wait.
    pub(crate) fn record_retry_after_seconds(&mut self, seconds: u64, now_ms: u64) {
        let capped = seconds.min(MAX_RETRY_AFTER_SECONDS);
        let candidate = now_ms.saturating_add(capped.saturating_mul(1000));
        self.blocked_until_ms = Some(match self.blocked_until_ms {
            Some(existing) => existing.max(candidate),
            None => candidate,
        });
    }
}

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
pub(crate) fn parse_retry_after_seconds(value: &str, now_ms: u64) -> Option<u64> {
    let value = value.trim();
    // `delta-seconds = 1*DIGIT` (RFC 9110 §10.2.3) — no sign, so this is
    // decided on the BYTES first, never handed to `.parse::<u64>()` alone
    // (fix round 1, SHOULD): that would accept a leading `+`, and would
    // reject (rather than cap) a numeral too large to fit `u64`, silently
    // falling through to date-parsing instead of the 24h cap it should get.
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return Some(
            value
                .parse::<u64>()
                .map_or(MAX_RETRY_AFTER_SECONDS, |secs| {
                    secs.min(MAX_RETRY_AFTER_SECONDS)
                }),
        );
    }
    // i128 throughout: an upstream-supplied year of absurd length (but still
    // fitting `i64`, since that's what `parts.next()?.parse().ok()?` accepts)
    // must never PANIC on overflow (fix round 1, SHOULD) — i128's range holds
    // every product this arithmetic can produce for any `i64` year with room
    // to spare, so this is "checked" by construction rather than by
    // `checked_mul`/`checked_add` calls.
    let when = parse_http_date_seconds_since_epoch(value)?;
    let now_secs = i128::from(now_ms / 1000);
    let delta = when - now_secs;
    if delta <= 0 {
        return Some(0);
    }
    let delta_u64 = u64::try_from(delta).unwrap_or(u64::MAX);
    Some(delta_u64.min(MAX_RETRY_AFTER_SECONDS))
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

/// Fix round 1 (SHOULD): a "decimal string" is `1*DIGIT` — never a sign, so
/// `.parse::<u64>()` alone is too permissive (std accepts a leading `+`).
/// Shared by `minIntervalSeconds` and `callsPerTree`.
fn parse_strict_decimal_u64(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn parse_strict_decimal_u32(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Days since 1970-01-01 for a Gregorian civil date, in `i128` throughout
/// (fix round 1, SHOULD: no overflow panic or wrap — an `i64`-fitting but
/// absurd year, e.g. `999999999999`, must never panic this arithmetic, and
/// i128's range holds every product a valid `i64` year can produce here with
/// enormous room to spare). Howard Hinnant's `days_from_civil` (public-domain
/// algorithm) — the one piece of date arithmetic this host needs, for one
/// header, kept dependency-free.
fn days_from_civil(y: i64, m: u32, d: u32) -> i128 {
    let y = i128::from(y);
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = (i128::from(m) + 9) % 12; // [0, 11]: Mar = 0 .. Feb = 11
    let doy = (153 * mp + 2) / 5 + i128::from(d) - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// Parse an IMF-fixdate HTTP-date (`"Wed, 21 Oct 2015 07:28:00 GMT"`) into
/// seconds since the Unix epoch, as `i128`. `None` on anything else — this
/// host reads no other HTTP-date variant, and a day outside `1..=31` (fix
/// round 1, SHOULD: "day 99 is not a date") is refused rather than fed to the
/// arithmetic below.
/// Fix round 3 (N-a): the IMF-fixdate grammar (RFC 9110 §5.6.7) is exact
/// digit counts, never a sign — `day`/`hour`/`minute`/`second` are `2DIGIT`,
/// `year` is `4DIGIT`. Fix round 2 only closed the year's SIGN half
/// (`+2099`); every other field still parsed via a bare, sign-and-length-
/// permissive `.parse()`, so `Wed, +1 Oct 2099 …` (a signed day),
/// `Wed, 21 Oct 2099 -0:+0:+0 GMT` (signed time fields), and
/// `Wed, 21 Oct 20990 …` (a 5-digit year) all still parsed as if valid. One
/// exact-count, no-sign check, shared by every field.
fn parse_exact_digit_field(s: &str, digits: usize) -> Option<i128> {
    if s.len() != digits || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn parse_http_date_seconds_since_epoch(s: &str) -> Option<i128> {
    let (_, rest) = s.trim().split_once(", ")?;
    let mut parts = rest.split_whitespace();
    let day = parse_exact_digit_field(parts.next()?, 2)?;
    if !(1..=31).contains(&day) {
        return None;
    }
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
    let year = parse_exact_digit_field(parts.next()?, 4)?;
    let year = i64::try_from(year).ok()?;
    let time = parts.next()?;
    if parts.next()? != "GMT" || parts.next().is_some() {
        return None;
    }
    let mut t = time.split(':');
    let hh = parse_exact_digit_field(t.next()?, 2)?;
    let mm = parse_exact_digit_field(t.next()?, 2)?;
    let ss = parse_exact_digit_field(t.next()?, 2)?;
    if t.next().is_some()
        || !(0..24).contains(&hh)
        || !(0..60).contains(&mm)
        || !(0..60).contains(&ss)
    {
        return None;
    }
    let day = u32::try_from(day).ok()?;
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
            connector_own_policy: Ok(()),
            connector: CONNECTOR.to_string(),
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
            adr0094_refusal: None,
        }
    }

    fn admits(req: &AdmissionRequest) -> Result<(), EgressError> {
        let mut limiter = LimiterState::new();
        let mut floor_claim: Option<FloorClaim> = None;
        check_admission(req, &mut limiter, &mut floor_claim, 1_000_000)
    }

    #[test]
    fn baseline_admission_is_admitted() {
        assert!(admits(&passing_admission()).is_ok());
    }

    #[test]
    fn n_2_check_admission_refuses_a_malformed_req_connector() {
        // N-2: `check_admission` never validated `req.connector` itself —
        // `""` and an interior `..` were both admitted as a claim identity,
        // "confidently wrong" strings a `FloorClaim`/limiter binding would
        // then trust. Fail-closed, before anything else.
        for bad in ["", "ws/a/connectors/../../b/x"] {
            let req = AdmissionRequest {
                connector: bad.to_string(),
                ..passing_admission()
            };
            let err = admits(&req).unwrap_err();
            assert_eq!(
                err.code,
                egress::EGRESS_CONNECTOR_INVALID,
                "malformed req.connector {bad:?} should be refused fail-closed, got {err:?}"
            );
        }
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
    fn nit_step9_read_refusal_detail_does_not_name_the_connector_path() {
        // Fix round 2 correction: round 1's state file claimed this was
        // already fixed; it was not — the detail still interpolated
        // `req.calling_route`. Pinning it now.
        //
        // Fix round 3 (N-b): the reviewer's narrow-pin probe found that ONLY
        // `calling_route` was checked — a mutation naming `req.scope_root`
        // instead survived, 90/90. Both are pinned now, over a scope root
        // distinctive enough that a Debug-formatted leak is unmistakable.
        let req = AdmissionRequest {
            frame_admitted_by_connector_read: false,
            calling_route: "ws/a/feeds/nws:refresh".to_string(),
            scope_root: ScopeRoot::Path("ws/distinctive-scope-root-marker".to_string()),
            ..passing_admission()
        };
        let err = admits(&req).unwrap_err();
        assert!(
            !err.detail.contains("ws/a/feeds/nws:refresh"),
            "step 9's read refusal must not leak the connector's own route: {}",
            err.detail
        );
        assert!(
            !err.detail.contains("distinctive-scope-root-marker"),
            "step 9's read refusal must not leak the scope root: {}",
            err.detail
        );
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
        let mut claim1: Option<FloorClaim> = None;
        // 17a: tree 1's first call claims the floor; the refusal is not
        // metered (there is nothing more to assert about metering at this
        // pure layer — U-3's job — beyond the code).
        assert!(
            check_admission(&passing_admission(), &mut limiter, &mut claim1, 1_000_000).is_ok()
        );
        assert!(claim1.is_some());

        // A second, DIFFERENT tree's first call, inside `minIntervalSeconds`
        // (600s), is refused — and its own claim stays `None` (never
        // granted).
        let mut claim2: Option<FloorClaim> = None;
        let err = check_admission(
            &passing_admission(),
            &mut limiter,
            &mut claim2,
            1_000_000 + 10_000,
        )
        .unwrap_err();
        assert_eq!(err.code, OUTBOUND_TOO_SOON);
        assert!(claim2.is_none());

        // Fix round 2 (B1, the reviewer's own probe): RETRYING that same
        // tree a moment later — still no claim held — is floor-checked
        // AGAIN, never silently admitted just because it is not literally
        // attempt #1. The old `is_first_call_in_tree: false` field would
        // have admitted this. (`tree_attempt_count` stays `1` throughout —
        // this test is exercising the floor/claim, not `callsPerTree`,
        // which the baseline fixture caps at 3.)
        let err = check_admission(
            &passing_admission(),
            &mut limiter,
            &mut claim2,
            1_000_000 + 10_000,
        )
        .unwrap_err();
        assert_eq!(err.code, OUTBOUND_TOO_SOON);
        assert!(claim2.is_none());

        // Once real time has passed, tree 2's retry is genuinely admitted —
        // and NOW commits its own claim.
        assert!(check_admission(
            &passing_admission(),
            &mut limiter,
            &mut claim2,
            1_000_000 + 600_000
        )
        .is_ok());
        assert!(claim2.is_some());

        // 17b: THAT tree's later call proceeds — floor already genuinely
        // claimed — even a moment later, still inside the floor.
        assert!(check_admission(
            &passing_admission(),
            &mut limiter,
            &mut claim2,
            1_000_000 + 600_001
        )
        .is_ok());
    }

    #[test]
    fn row18_upstream_retry_after_blocks_until_it_elapses() {
        let mut limiter = LimiterState::new();
        limiter.record_retry_after_seconds(120, 1_000_000);
        let mut claim: Option<FloorClaim> = None;
        let req = passing_admission();
        let err = check_admission(&req, &mut limiter, &mut claim, 1_000_000 + 60_000).unwrap_err();
        assert_eq!(err.code, OUTBOUND_TOO_SOON);
        assert!(
            check_admission(&req, &mut limiter, &mut claim, 1_000_000 + 121_000).is_ok(),
            "should be admitted once the 120s block has elapsed"
        );
    }

    // -- B1 (BLOCKING): the reviewer's own two probes, as tests. -------------

    #[test]
    fn b1_reviewer_probe_retry_after_too_soon_is_floor_checked_again_not_skipped() {
        // Probe 1: "a tree refused as too-soon retried with is_first=false
        // was admitted inside the 600s floor."
        let mut limiter = LimiterState::new();
        let mut priming_claim: Option<FloorClaim> = None;
        assert!(check_admission(&passing_admission(), &mut limiter, &mut priming_claim, 0).is_ok());

        let mut claim: Option<FloorClaim> = None;
        let first = passing_admission();
        assert_eq!(
            check_admission(&first, &mut limiter, &mut claim, 10_000)
                .unwrap_err()
                .code,
            OUTBOUND_TOO_SOON
        );
        assert!(claim.is_none());

        // The SAME tree "retries" a moment later, still inside the floor: it
        // must be refused AGAIN — nothing a caller passes in (there is no
        // bool to pass anymore) can mark it "not first" ahead of a real
        // claim.
        let retry = AdmissionRequest {
            tree_attempt_count: 2,
            ..passing_admission()
        };
        assert_eq!(
            check_admission(&retry, &mut limiter, &mut claim, 20_000)
                .unwrap_err()
                .code,
            OUTBOUND_TOO_SOON
        );
        assert!(claim.is_none());
    }

    #[test]
    fn b1_reviewer_probe_step16_rollback_leaves_no_floor_claim_to_bypass_with() {
        // Probe 2: "after the step-16 rollback, two trees landed inside the
        // floor with no claim held."
        let mut limiter = LimiterState::new();
        let mut claim_a: Option<FloorClaim> = None;
        let refused = AdmissionRequest {
            adr0094_refusal: Some(EgressError::new("some-adr0094-code", "over quota")),
            ..passing_admission()
        };
        assert!(check_admission(&refused, &mut limiter, &mut claim_a, 1_000_000).is_err());
        assert!(
            claim_a.is_none(),
            "a step-16-refused call must never leave a floor claim behind"
        );

        // Tree A retries, this time genuinely admitted: THIS call claims the
        // floor (the limiter was rolled back, so nothing blocks it yet).
        let retry = passing_admission();
        assert!(check_admission(&retry, &mut limiter, &mut claim_a, 1_000_000 + 1).is_ok());
        assert!(claim_a.is_some());

        // A second, genuinely DIFFERENT tree's first call, shortly after, is
        // bound by that REAL claim and refused — not silently admitted
        // because no claim was "on paper" for either tree at the outset.
        let mut claim_b: Option<FloorClaim> = None;
        let other_tree = passing_admission();
        let err =
            check_admission(&other_tree, &mut limiter, &mut claim_b, 1_000_000 + 2).unwrap_err();
        assert_eq!(err.code, OUTBOUND_TOO_SOON);
        assert!(claim_b.is_none());
    }

    #[test]
    fn b1_floor_claim_is_immune_to_a_dishonest_is_first_that_would_fool_raw_admit() {
        // Demonstrates WHY B1's fix lives in `check_admission`/`FloorClaim`,
        // not in `LimiterState::admit` itself: `admit()` trusts its
        // `is_first_call_in_tree` argument at face value, by design — a
        // dishonest caller passing `false` right after a refused "first"
        // attempt sails straight through the floor at that raw layer.
        let mut raw = LimiterState::new();
        assert!(raw.admit(true, 600, 0).is_ok());
        assert!(raw.admit(true, 600, 1_000).is_err());
        assert!(
            raw.admit(false, 600, 1_001).is_ok(),
            "a dishonest is_first=false bypasses the floor at the raw LimiterState layer"
        );

        // The SAME shape, driven through the real admission path: prime the
        // limiter with an UNRELATED tree's genuine admission, then THIS
        // tree's own first attempt is refused by the floor and stays
        // unclaimed — a retry is floor-checked again, never bypassed, no
        // matter how many times it's tried.
        let mut limiter = LimiterState::new();
        let mut priming: Option<FloorClaim> = None;
        assert!(check_admission(&passing_admission(), &mut limiter, &mut priming, 0).is_ok());

        let mut claim: Option<FloorClaim> = None;
        assert!(check_admission(&passing_admission(), &mut limiter, &mut claim, 1_000).is_err());
        assert!(claim.is_none());
        assert!(check_admission(&passing_admission(), &mut limiter, &mut claim, 2_000).is_err());
        assert!(claim.is_none());
    }

    #[test]
    fn s_a_floor_claim_for_one_connector_is_ignored_for_a_different_connector() {
        // Fix round 3, S-A — the reviewer's cross-connector probe: a claim
        // slot handed, by caller bug, to a SECOND connector's
        // `check_admission` call must never be trusted as "later call in
        // tree, skip the floor" for that second connector — it is bound to
        // the FIRST connector's identity and is ignored here, so the second
        // connector's OWN floor (already genuinely claimed by an unrelated
        // tree) still refuses.
        let mut c1 = LimiterState::new();
        let mut c2 = LimiterState::new();
        const OTHER_CONNECTOR: &str = "ws/b/connectors/other";

        // An unrelated tree genuinely claims c2's floor at t=0.
        let req_c2 = AdmissionRequest {
            connector: OTHER_CONNECTOR.to_string(),
            ..passing_admission()
        };
        let mut other_claim: Option<FloorClaim> = None;
        assert!(check_admission(&req_c2, &mut c2, &mut other_claim, 0).is_ok());

        // Tree X genuinely claims c1's floor at t=0 (a DIFFERENT connector —
        // `passing_admission()`'s default `connector`, `CONNECTOR`).
        let mut x_claim: Option<FloorClaim> = None;
        assert!(check_admission(&passing_admission(), &mut c1, &mut x_claim, 0).is_ok());

        // Tree X's own claim, bound to c1, is then (by caller bug) handed to
        // a call against c2 at 1s — step 7's "only one connector per tree"
        // is the FIRST line of defense against this and is not modeled here;
        // this is the independent backstop for when it fails.
        let r = check_admission(&req_c2, &mut c2, &mut x_claim, 1_000);
        assert_eq!(r.unwrap_err().code, OUTBOUND_TOO_SOON);
    }

    #[test]
    fn n_1_floor_claim_binding_is_exact_not_a_prefix_match() {
        // N-1 — the reviewer's two starts-with near-misses (98/98 survived
        // without this): a claim genuinely won for one connector must be
        // ignored for a DIFFERENT connector that merely shares a PREFIX with
        // it, in either direction (`nws2` extends `nws`'s bytes; `nws/x` is a
        // deeper path under `nws`).
        for other in ["ws/a/connectors/nws2", "ws/a/connectors/nws/x"] {
            let mut c1 = LimiterState::new();
            let mut c2 = LimiterState::new();
            let req1 = AdmissionRequest {
                connector: "ws/a/connectors/nws".to_string(),
                ..passing_admission()
            };
            let req2 = AdmissionRequest {
                connector: other.to_string(),
                ..passing_admission()
            };
            // An unrelated tree genuinely claims c2's floor at t=0.
            let mut other_claim: Option<FloorClaim> = None;
            assert!(check_admission(&req2, &mut c2, &mut other_claim, 0).is_ok());
            // Tree X claims c1 (the "nws" connector) at t=0.
            let mut x_claim: Option<FloorClaim> = None;
            assert!(check_admission(&req1, &mut c1, &mut x_claim, 0).is_ok());
            // Tree X's claim, bound to "nws", must be ignored for `other` — a
            // starts-with comparison (either direction) would wrongly treat
            // them as the same connector.
            let r = check_admission(&req2, &mut c2, &mut x_claim, 1_000);
            assert_eq!(
                r.unwrap_err().code,
                OUTBOUND_TOO_SOON,
                "near-miss {other:?} was wrongly admitted by \"ws/a/connectors/nws\"'s claim"
            );
        }
    }

    #[test]
    fn n_1_floor_claim_binding_is_case_sensitive() {
        // N-1 — the reviewer's case-folded near-miss: `nws` and `NWS` are
        // different connectors.
        let mut c1 = LimiterState::new();
        let mut c2 = LimiterState::new();
        let req_lower = AdmissionRequest {
            connector: "ws/a/connectors/nws".to_string(),
            ..passing_admission()
        };
        let req_upper = AdmissionRequest {
            connector: "ws/a/connectors/NWS".to_string(),
            ..passing_admission()
        };
        let mut other_claim: Option<FloorClaim> = None;
        assert!(check_admission(&req_upper, &mut c2, &mut other_claim, 0).is_ok());
        let mut x_claim: Option<FloorClaim> = None;
        assert!(check_admission(&req_lower, &mut c1, &mut x_claim, 0).is_ok());
        let r = check_admission(&req_upper, &mut c2, &mut x_claim, 1_000);
        assert_eq!(
            r.unwrap_err().code,
            OUTBOUND_TOO_SOON,
            "a case-folded comparison wrongly bound \"NWS\" to \"nws\"'s claim"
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

    // =========================================================================
    // Fix round 1 (opus review, u1rev-*): B1-B4 blocking, SHOULD, NITS.
    // =========================================================================

    // -- B1: D3 order is pinned by two-steps-fail-at-once, asserting the
    //    FIRST step's code. --------------------------------------------------

    #[test]
    fn d3_order_step9_read_wins_over_step10_verb_access_absent() {
        // 9 vs 10 (D3's closing-note leak): an unreadable connector AND an
        // absent `verbAccess` both fail. The read-admission refusal (step 9)
        // must win — a principal who cannot read the connector must learn
        // nothing about whether `verbAccess` exists.
        let req = AdmissionRequest {
            frame_admitted_by_connector_read: false,
            verb_access: VerbAccessOutcome::Absent,
            ..passing_admission()
        };
        let err = admits(&req).unwrap_err();
        assert_eq!(err.code, egress::EGRESS_DENIED, "{}", err.detail);
    }

    #[test]
    fn d3_order_step9_governance_wins_over_step10_verb_access_absent() {
        // The SAME closing-note leak, through B2's new governance sub-check:
        // an ungoverned connector AND an absent `verbAccess` both fail —
        // governance wins.
        let req = AdmissionRequest {
            connector_own_policy: Err(EgressError::new(
                egress::EGRESS_CONNECTOR_UNGOVERNED,
                "the connector carries no `$policy` of its own; rule own-policy".to_string(),
            )),
            verb_access: VerbAccessOutcome::Absent,
            ..passing_admission()
        };
        let err = admits(&req).unwrap_err();
        assert_eq!(
            err.code,
            egress::EGRESS_CONNECTOR_UNGOVERNED,
            "{}",
            err.detail
        );
    }

    #[test]
    fn d3_order_step6_host_ceiling_wins_over_step10_verb_access_absent() {
        // The step-6 host ceiling is checked BEFORE the connector record is
        // even read: over-ceiling AND an absent `verbAccess` both fail — the
        // ceiling wins.
        let req = AdmissionRequest {
            tree_attempt_count: HOST_CALL_CEILING + 1,
            verb_access: VerbAccessOutcome::Absent,
            ..passing_admission()
        };
        let err = admits(&req).unwrap_err();
        assert_eq!(err.code, OUTBOUND_CALLS_EXCEEDED, "{}", err.detail);
    }

    #[test]
    fn d3_order_step11_scope_owner_wins_over_step13_trigger() {
        // 11 vs 13: a scope-owner mismatch AND an origin not in `triggers`
        // both fail — scope-owner (11) must win over trigger (13).
        let req = AdmissionRequest {
            scope_root_owner: Some("nathan".to_string()),
            origin_in_triggers: false,
            ..passing_admission()
        };
        let err = admits(&req).unwrap_err();
        assert!(err.detail.contains("scope-owner"), "{}", err.detail);
        assert!(!err.detail.contains("rule trigger"), "{}", err.detail);
    }

    // -- B2: the governance check fires at step 9, not step 16. -------------

    #[test]
    fn b2_governed_connector_refusal_fires_at_step9_not_step16() {
        // A record that is otherwise fully admissible EXCEPT for governance
        // (via `connector_own_policy`) must refuse with governance's own
        // code, never reach `verbAccess`/scope/trigger/method checks, and
        // never consult `adr0094_refusal` (step 16) at all.
        let req = AdmissionRequest {
            connector_own_policy: Err(EgressError::new(
                egress::EGRESS_DENIED,
                "the connector at \"ws/a/connectors/nws\" carries no explicit `read` list; rule \
                 read-not-explicit"
                    .to_string(),
            )),
            adr0094_refusal: Some(EgressError::new("should-never-be-reached", "boom")),
            ..passing_admission()
        };
        let err = admits(&req).unwrap_err();
        assert_eq!(err.code, egress::EGRESS_DENIED);
        assert!(err.detail.contains("read-not-explicit"), "{}", err.detail);
        assert!(err.detail.contains("ws/a/connectors/nws"), "{}", err.detail);
    }

    #[test]
    fn b2_governed_connector_positive_control_still_admits() {
        assert!(admits(&passing_admission()).is_ok());
    }

    // -- B3: an upstream Retry-After block applies to EVERY call in the tree,
    //    including later (non-first) calls. -------------------------------

    #[test]
    fn b3_retry_after_block_binds_later_calls_in_the_same_tree() {
        let mut l = LimiterState::new();
        assert!(l.admit(true, 10, 0).is_ok());
        l.record_retry_after_seconds(3600, 1_000);
        // A LATER call in the SAME tree (`is_first_call_in_tree == false`)
        // must still be blocked — the early return that skipped the block
        // check for non-first calls is the exact bug fix round 1 removes.
        assert!(
            l.admit(false, 10, 2_000).is_err(),
            "a same-tree later call proceeded through an active Retry-After block"
        );
    }

    // -- B4: an INDEPENDENT D5 oracle, written from the spec TEXT, not from
    //    `LimiterState`'s own code. -----------------------------------------

    /// A from-scratch model of D5, written directly from the ADR-0104 D5 text
    /// ("the first admitted request of a tree ... is refused if fewer than
    /// `minIntervalSeconds` have elapsed ... otherwise it claims the slot,
    /// and later calls in the same tree proceed" / "a 429 or 503 carrying
    /// `Retry-After` ... blocks C until then, by the same refusal") —
    /// deliberately NOT sharing any code with [`LimiterState`], so a mutation
    /// to `LimiterState`'s internals cannot silently defeat both sides of a
    /// comparison at once (the self-referential-oracle finding).
    struct D5OracleFromText {
        last_admit_ms: Option<u64>,
        blocked_until_ms: Option<u64>,
    }

    impl D5OracleFromText {
        fn new() -> Self {
            Self {
                last_admit_ms: None,
                blocked_until_ms: None,
            }
        }

        /// Returns `true` iff the text's own rules admit this call.
        fn admit(&mut self, is_first: bool, min_interval_s: u64, now_ms: u64) -> bool {
            // "blocks C until then" — every call, first or not.
            if let Some(block) = self.blocked_until_ms {
                if now_ms < block {
                    return false;
                }
            }
            // "later calls in the same tree proceed" — no floor check at all.
            if !is_first {
                return true;
            }
            let floor_ms = min_interval_s * 1000;
            let admitted = match self.last_admit_ms {
                Some(last) => now_ms.saturating_sub(last) >= floor_ms,
                None => true,
            };
            if admitted {
                self.last_admit_ms = Some(now_ms);
            }
            admitted
        }

        fn retry_after(&mut self, seconds: u64, now_ms: u64) {
            // Fix round 3 (N-d): a shorter, later Retry-After must not
            // shorten a longer block already in effect — the conservative
            // choice is the MAX of the two candidate block ends.
            let capped = seconds.min(24 * 60 * 60);
            let candidate = now_ms + capped * 1000;
            self.blocked_until_ms = Some(match self.blocked_until_ms {
                Some(existing) => existing.max(candidate),
                None => candidate,
            });
        }
    }

    #[test]
    fn b4_limiter_matches_an_independent_oracle_written_from_d5_text() {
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

        let mut rng = Lcg(0xFACADE);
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

        let mut real = LimiterState::new();
        let mut oracle = D5OracleFromText::new();
        for (i, ev) in events.iter().enumerate() {
            match *ev {
                Event::Retry { now_ms, retry_s } => {
                    real.record_retry_after_seconds(retry_s, now_ms);
                    oracle.retry_after(retry_s, now_ms);
                }
                Event::Attempt {
                    now_ms,
                    is_first,
                    min_interval_s,
                } => {
                    let real_result = real.admit(is_first, min_interval_s, now_ms).is_ok();
                    let oracle_result = oracle.admit(is_first, min_interval_s, now_ms);
                    assert_eq!(
                        real_result, oracle_result,
                        "event {i} at {now_ms}ms diverged from the independent D5 oracle: \
                         real={real_result} oracle={oracle_result}"
                    );
                }
            }
        }
    }

    #[test]
    fn b4_oracle_catches_admit_always_ok() {
        // A mutant that always admits diverges from the oracle on the very
        // first over-floor attempt.
        let mut oracle = D5OracleFromText::new();
        assert!(oracle.admit(true, 10, 0));
        assert!(!oracle.admit(true, 10, 1_000)); // 1s < 10s floor: refused.
    }

    #[test]
    fn b4_oracle_catches_floor_never_refreshed() {
        let mut oracle = D5OracleFromText::new();
        assert!(oracle.admit(true, 10, 0));
        assert!(oracle.admit(true, 10, 20_000)); // 20s >= 10s: admitted, refreshes.
        assert!(!oracle.admit(true, 10, 21_000)); // 1s since the LATEST: refused.
    }

    // -- SHOULD: D4's anonymous/sub-token gate is unconditional. -------------

    #[test]
    fn should_subtoken_invoker_refused_even_when_it_equals_the_frame() {
        // D4 ¶1: "refuse an anonymous or sub-token FRAME PRINCIPAL OR
        // INVOKER" — no "only when it differs" clause.
        let req = AdmissionRequest {
            invoker_differs_from_frame: false,
            invoker_is_anonymous_or_subtoken: true,
            ..passing_admission()
        };
        let err = admits(&req).unwrap_err();
        assert_eq!(err.code, egress::EGRESS_DENIED, "{}", err.detail);
    }

    // -- SHOULD: Retry-After parsing hardening. ------------------------------

    #[test]
    fn should_retry_after_huge_delta_is_capped_not_ignored() {
        assert_eq!(
            parse_retry_after_seconds("99999999999999999999999", 0),
            Some(MAX_RETRY_AFTER_SECONDS)
        );
    }

    #[test]
    fn should_retry_after_plus_sign_delta_is_refused() {
        assert_eq!(parse_retry_after_seconds("+5", 0), None);
    }

    #[test]
    fn should_retry_after_huge_year_http_date_does_not_panic() {
        let r = std::panic::catch_unwind(|| {
            parse_retry_after_seconds("Wed, 21 Oct 999999999999 07:28:00 GMT", 0)
        });
        assert!(
            r.is_ok(),
            "parse_retry_after_seconds PANICKED on an upstream-supplied date"
        );
    }

    #[test]
    fn should_retry_after_day_99_is_not_a_date() {
        assert_eq!(
            parse_retry_after_seconds("Wed, 99 Oct 2030 07:28:00 GMT", 0),
            None
        );
    }

    #[test]
    fn n12_retry_after_day_0_is_not_a_date() {
        // N12 (nit, mutation-runner survivor): a mutation widening the day
        // range to `0..=31` survives without a case at the OTHER end from
        // day 99.
        assert_eq!(
            parse_retry_after_seconds("Wed, 00 Oct 2030 07:28:00 GMT", 0),
            None
        );
    }

    #[test]
    fn should_retry_after_http_date_year_plus_sign_is_refused() {
        // The IMF-fixdate year is `4DIGIT`, never signed — same class of bug
        // as delta-seconds' `+5`.
        assert_eq!(
            parse_retry_after_seconds("Wed, 21 Oct +2099 07:28:00 GMT", 0),
            None
        );
    }

    #[test]
    fn n_a_http_date_day_is_refused_when_signed() {
        // Fix round 3, N-a — the reviewer's first input: a signed day.
        assert_eq!(
            parse_retry_after_seconds("Wed, +1 Oct 2099 07:28:00 GMT", 0),
            None
        );
    }

    #[test]
    fn n_a_http_date_time_fields_are_refused_when_signed() {
        // Fix round 3, N-a — the reviewer's second input: signed
        // hour/minute/second, all at once.
        assert_eq!(
            parse_retry_after_seconds("Wed, 21 Oct 2099 -0:+0:+0 GMT", 0),
            None
        );
    }

    #[test]
    fn n_3_http_date_hour_alone_is_refused_when_signed_or_short() {
        // N-3 (nit, mutation-runner survivor): the combined test above signs
        // all three time fields at once — reverting any ONE field alone to
        // a bare `.parse()` survived, 98/98. Each field now gets its own
        // pin, with minute/second held valid two-digit so only the target
        // field's defect can be exercised.
        assert_eq!(
            parse_retry_after_seconds("Wed, 21 Oct 2099 +7:28:00 GMT", 0),
            None,
            "a signed hour must be refused"
        );
        assert_eq!(
            parse_retry_after_seconds("Wed, 21 Oct 2099 7:28:00 GMT", 0),
            None,
            "a one-digit hour must be refused"
        );
    }

    #[test]
    fn n_3_http_date_minute_alone_is_refused_when_signed_or_short() {
        assert_eq!(
            parse_retry_after_seconds("Wed, 21 Oct 2099 07:+8:00 GMT", 0),
            None,
            "a signed minute must be refused"
        );
        assert_eq!(
            parse_retry_after_seconds("Wed, 21 Oct 2099 07:8:00 GMT", 0),
            None,
            "a one-digit minute must be refused"
        );
    }

    #[test]
    fn n_3_http_date_second_alone_is_refused_when_signed_or_short() {
        assert_eq!(
            parse_retry_after_seconds("Wed, 21 Oct 2099 07:28:+0 GMT", 0),
            None,
            "a signed second must be refused"
        );
        assert_eq!(
            parse_retry_after_seconds("Wed, 21 Oct 2099 07:28:0 GMT", 0),
            None,
            "a one-digit second must be refused"
        );
    }

    #[test]
    fn n_a_http_date_year_wrong_digit_count_is_refused() {
        // Fix round 3, N-a — the reviewer's third input: a 5-digit year, all
        // digits, no sign — the length half of `4DIGIT`, distinct from the
        // sign half `should_retry_after_http_date_year_plus_sign_is_refused`
        // already pins.
        assert_eq!(
            parse_retry_after_seconds("Wed, 21 Oct 20990 07:28:00 GMT", 0),
            None
        );
    }

    #[test]
    fn n_a_http_date_day_wrong_digit_count_is_refused() {
        // A single-digit day (`2DIGIT` requires exactly two) is refused —
        // the same length requirement as the year, for the day field.
        assert_eq!(
            parse_retry_after_seconds("Wed, 1 Oct 2099 07:28:00 GMT", 0),
            None
        );
    }

    #[test]
    fn should_retry_after_record_uncapped_input_is_still_capped() {
        // M5: `record_retry_after_seconds` itself must cap, not just the
        // header-value PARSER above it.
        let mut l = LimiterState::new();
        l.record_retry_after_seconds(u64::MAX, 0);
        // At exactly 24h + 1s, the cap must already have lapsed.
        assert!(l
            .admit(true, 10, (MAX_RETRY_AFTER_SECONDS + 1) * 1000)
            .is_ok());
    }

    #[test]
    fn n_d_record_retry_after_seconds_keeps_the_longer_of_two_in_flight_blocks() {
        // A long block recorded first (e.g. from one in-flight 429), then a
        // SHORTER one races in (a second in-flight 429/503) — the shorter
        // one must never shorten the block a longer one already set.
        let mut l = LimiterState::new();
        l.record_retry_after_seconds(3600, 0); // blocked until 3_600_000ms
        l.record_retry_after_seconds(60, 1_000); // would only block until 61_000ms
        assert!(
            l.admit(true, 10, 61_000).is_err(),
            "a shorter, later Retry-After must not shorten an existing longer block"
        );
        assert!(l.admit(true, 10, 3_600_000).is_ok());
    }

    // -- SHOULD: `derive_scope_root` refuses a connector off the pattern. ----

    #[test]
    fn should_scope_root_off_pattern_connector_is_not_under_prefix() {
        assert_eq!(
            derive_scope_root("ws/{ws}/connectors", "apps/evil"),
            ScopeRoot::NotUnderPrefix
        );
        assert_eq!(
            derive_scope_root("ws/{ws}/connectors", "other/x/connectors/nws"),
            ScopeRoot::NotUnderPrefix
        );
        assert_eq!(
            derive_scope_root("ws/{ws}/connectors", "nws"),
            ScopeRoot::NotUnderPrefix
        );
    }

    #[test]
    fn s1_scope_root_checks_literal_segments_after_the_last_placeholder_too() {
        // Fix round 2, S1 — the reviewer's three cases, against
        // `ws/{ws}/connectors`:
        // - `ws/a/pages/x`: the literal segment AFTER the placeholder
        //   ("connectors") doesn't match "pages" — fix round 1 never
        //   checked past the placeholder at all.
        assert_eq!(
            derive_scope_root("ws/{ws}/connectors", "ws/a/pages/x"),
            ScopeRoot::NotUnderPrefix
        );
        // - `ws/a`: too few segments even to complete a literal check across
        //   the WHOLE pattern (already refused before this fix too, but for
        //   the wrong reason — `seg.len() <= idx`, not `< pat.len()`).
        assert_eq!(
            derive_scope_root("ws/{ws}/connectors", "ws/a"),
            ScopeRoot::NotUnderPrefix
        );
        // - `ws/a/connectors`: fix round 3, S-C.1 (Chris's ruling) — a
        //   connector at EXACTLY the pattern's own length, matching every
        //   literal position, DOES derive `ws/a` per the approved ADR text.
        //   Fix round 2 wrongly required a segment beyond the whole pattern;
        //   relaxed here to `seg.len() >= pat.len()`.
        assert_eq!(
            derive_scope_root("ws/{ws}/connectors", "ws/a/connectors"),
            ScopeRoot::Path("ws/a".to_string())
        );
        // The one-segment-longer case still derives the same scope root.
        assert_eq!(
            derive_scope_root("ws/{ws}/connectors", "ws/a/connectors/nws"),
            ScopeRoot::Path("ws/a".to_string())
        );
    }

    #[test]
    fn should_scope_owner_ok_refuses_not_under_prefix() {
        assert!(scope_owner_ok(&ScopeRoot::NotUnderPrefix, Some("alice"), "alice").is_err());
    }

    #[test]
    fn s_b_derive_scope_root_refuses_a_connector_path_that_is_not_a_valid_object_path() {
        // Fix round 3, S-B — the reviewer's table: every one of these still
        // derived a `Path` under fix round 2's SEGMENT-only check, none of
        // them is a well-formed object path `egress::valid_object_path`
        // would ever admit.
        const PAT: &str = "ws/{ws}/connectors";
        for bad in [
            "ws/m/connectors/../../a/connectors/evil", // interior `..`
            "ws/../connectors/x",                      // interior `..`
            "ws/./connectors/x",                       // interior `.`
            "ws//a/connectors/nws",                    // `//` (empty segment)
            "/ws/a/connectors/nws/",                   // leading AND trailing `/`
            "ws/%2e%2e/connectors/x",                  // `%2e%2e` (percent-escape)
            "ws/a%2Fb/connectors/x",                   // `%2F` (percent-escape)
            "ws/a/connectors/nws:refresh",             // `:` (verb separator)
        ] {
            assert_eq!(
                derive_scope_root(PAT, bad),
                ScopeRoot::NotUnderPrefix,
                "input {bad:?} should refuse, not derive a scope root"
            );
        }
    }

    #[test]
    fn s_c2_no_placeholder_pattern_refuses_a_non_matching_connector_stays_vacuous_for_a_matching_one(
    ) {
        // Fix round 3, S-C.2 (Chris's ruling, no ADR edit): the approved
        // sentence governs a no-placeholder pattern too.
        assert_eq!(
            derive_scope_root("connectors", "apps/x/nws"),
            ScopeRoot::NotUnderPrefix
        );
        assert_eq!(
            derive_scope_root("connectors", "connectors/nws"),
            ScopeRoot::Vacuous
        );
        assert_eq!(
            derive_scope_root("connectors", "connectors"),
            ScopeRoot::Vacuous
        );
    }

    #[test]
    fn should_scope_root_first_placeholder_is_not_used_last_is() {
        // M17: the scope root must use the LAST placeholder segment, not the
        // first, when the pattern carries more than one.
        assert_eq!(
            derive_scope_root("ws/{a}/x/{b}/connectors", "ws/1/x/2/connectors/nws"),
            ScopeRoot::Path("ws/1/x/2".to_string())
        );
    }

    // -- SHOULD: D1 parse refusals reusing egress.rs's own checks. -----------

    #[test]
    fn should_body_method_with_empty_content_types_array_is_refused() {
        assert_invalid(
            parse(&record(&[(
                "verbAccess",
                &va_json(&[
                    ("methods", r#"{"POST":["/points"]}"#),
                    ("contentTypes", "[]"),
                ]),
            )])),
            "content-types",
        );
    }

    #[test]
    fn should_kind_llm_with_verb_access_is_refused() {
        assert_invalid(parse(&record(&[("kind", "llm")])), "kind");
    }

    #[test]
    fn n7_kind_other_than_llm_or_http_is_also_refused() {
        // N7 (nit, mutation-runner survivor): a mutation that narrows the
        // check to "refuse only kind == \"llm\"" (instead of "refuse
        // anything that isn't absent or \"http\"") survives unless some
        // OTHER non-http kind is pinned refused too.
        assert_invalid(parse(&record(&[("kind", "database")])), "kind");
    }

    #[test]
    fn should_kind_http_with_verb_access_still_parses() {
        assert!(matches!(
            parse(&record(&[("kind", "http")])),
            VerbAccessOutcome::Valid(_)
        ));
    }

    #[test]
    fn should_verb_access_header_name_crlf_secret_or_empty_is_refused() {
        assert_invalid(
            parse(&record_va(&[("headers", "{\"x-a\\r\\nevil\":\"v\"}")])),
            "headers",
        );
        assert_invalid(
            parse(&record_va(&[(
                "headers",
                r#"{"${secret:ws/a/secrets/k}":"v"}"#,
            )])),
            "headers",
        );
        assert_invalid(parse(&record_va(&[("headers", r#"{"":"v"}"#)])), "headers");
    }

    #[test]
    fn should_min_interval_seconds_plus_sign_is_refused() {
        assert_invalid(
            parse(&record_va(&[("minIntervalSeconds", r#""+10""#)])),
            "min-interval-seconds",
        );
    }

    #[test]
    fn n9_calls_per_tree_plus_sign_is_refused() {
        // N9 (nit, mutation-runner survivor): `parse_strict_decimal_u32`
        // (shared by `callsPerTree`) has its OWN pin, distinct from
        // `minIntervalSeconds`'s `parse_strict_decimal_u64` one above — a
        // mutation that drops just the u32 helper's digit check survives
        // without this.
        assert_invalid(
            parse(&record_va(&[("callsPerTree", r#""+3""#)])),
            "calls-per-tree",
        );
    }

    // -- SHOULD / pin-the-unpinned-edges: every refused header name, --------
    // -- individually, plus positive controls. -------------------------------

    #[test]
    fn every_refused_verb_access_header_name_individually() {
        for bad in [
            "host",
            "content-length",
            "transfer-encoding",
            "connection",
            "upgrade",
            "authorization",
            "proxy-authorization",
            "cookie",
            "content-type",
            "if-none-match",
            "if-modified-since",
            "if-match",
            "if-unmodified-since",
            "idempotency-key",
        ] {
            assert!(is_refused_header_name(bad), "{bad} should be refused");
        }
        for ok in ["user-agent", "x-api-key", "accept"] {
            assert!(!is_refused_header_name(ok), "{ok} should NOT be refused");
        }
    }

    #[test]
    fn every_typed_field_name_is_refused_in_splice_headers() {
        for name in [
            "content-type",
            "if-none-match",
            "if-modified-since",
            "if-match",
            "if-unmodified-since",
            "idempotency-key",
        ] {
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
    fn sink_matches_segment_wise_not_by_byte_prefix() {
        // M8: a byte-`starts_with` would wrongly admit `ws/a/feedsx` under
        // the sink prefix pattern `ws/{ws}/feeds`.
        for bad in ["ws/a/feedsx", "ws/a", "ws/a/feeds/../x", "ws//a/feeds"] {
            assert_invalid(
                parse(&record_va(&[("sinks", &format!("[{bad:?}]"))])),
                "sinks",
            );
        }
        // Positive control: the sink MAY equal the instance itself.
        assert!(matches!(
            parse(&record_va(&[("sinks", r#"["ws/a/feeds"]"#)])),
            VerbAccessOutcome::Valid(_)
        ));
    }

    // -- boundaries: callsPerTree, the host ceiling, the block end, and -----
    // -- minIntervalSeconds. --------------------------------------------------

    #[test]
    fn calls_per_tree_boundary_exact_is_admitted_one_more_is_refused() {
        let va = assert_valid(parse(&record_va(&[("callsPerTree", r#""3""#)])));
        let req_ok = AdmissionRequest {
            tree_attempt_count: 3,
            verb_access: VerbAccessOutcome::Valid(va.clone()),
            ..passing_admission()
        };
        assert!(admits(&req_ok).is_ok());
        let req_over = AdmissionRequest {
            tree_attempt_count: 4,
            verb_access: VerbAccessOutcome::Valid(va),
            ..passing_admission()
        };
        assert_eq!(admits(&req_over).unwrap_err().code, OUTBOUND_CALLS_EXCEEDED);
    }

    #[test]
    fn host_ceiling_boundary_exact_is_admitted_one_more_is_refused() {
        let va = assert_valid(parse(&record_va(&[("callsPerTree", r#""8""#)])));
        let req_ok = AdmissionRequest {
            tree_attempt_count: HOST_CALL_CEILING,
            verb_access: VerbAccessOutcome::Valid(va.clone()),
            ..passing_admission()
        };
        assert!(admits(&req_ok).is_ok());
        let req_over = AdmissionRequest {
            tree_attempt_count: HOST_CALL_CEILING + 1,
            verb_access: VerbAccessOutcome::Valid(va),
            ..passing_admission()
        };
        assert_eq!(admits(&req_over).unwrap_err().code, OUTBOUND_CALLS_EXCEEDED);
    }

    #[test]
    fn retry_after_block_end_is_exclusive_admitted_exactly_at_boundary() {
        // M16: `now_ms == blocked_until_ms` must be ADMITTED (the block is
        // `now_ms < until`, not `<=`).
        let mut l = LimiterState::new();
        l.record_retry_after_seconds(120, 1_000_000);
        assert!(l.admit(true, 10, 1_000_000 + 120_000).is_ok());
        assert!(l.admit(true, 10, 1_000_000 + 119_999).is_err());
    }

    #[test]
    fn min_interval_seconds_boundary_exactly_the_floor_is_valid() {
        // M19: exactly the floor (`"10"`) must parse VALID; one below must not
        // (already pinned by `row7_min_interval_seconds_below_floor_is_refused`).
        let va = assert_valid(parse(&record_va(&[("minIntervalSeconds", r#""10""#)])));
        assert_eq!(va.min_interval_seconds, MIN_INTERVAL_FLOOR_SECONDS);
    }

    #[test]
    fn calls_per_tree_boundary_of_one_is_valid() {
        // M20: `"1"` (the low end of `1..=HOST_CALL_CEILING`) must be VALID.
        let va = assert_valid(parse(&record_va(&[("callsPerTree", r#""1""#)])));
        assert_eq!(va.calls_per_tree, 1);
    }

    // -- Slot metering: a step-16 refusal does not consume the floor. -------

    #[test]
    fn a_step16_refusal_does_not_block_the_next_trees_first_call() {
        let mut l = LimiterState::new();
        let mut claim_a: Option<FloorClaim> = None;
        let refused = AdmissionRequest {
            adr0094_refusal: Some(EgressError::new("some-adr0094-code", "over quota")),
            ..passing_admission()
        };
        assert!(check_admission(&refused, &mut l, &mut claim_a, 1_000_000).is_err());
        // The NEXT tree's first call, shortly after, must not be blocked by
        // the refused tree's tentative floor claim.
        let mut claim_next: Option<FloorClaim> = None;
        let next = passing_admission();
        assert!(
            check_admission(&next, &mut l, &mut claim_next, 1_000_000 + 1_000).is_ok(),
            "a step-16-refused tree blocked the next tree's first call"
        );
    }

    // -- NIT: a clock rollback reports a conservative (not shorter) wait. ---

    #[test]
    fn nit_clock_rollback_reports_the_full_conservative_floor_wait() {
        // Fix round 2 correction: the PREVIOUS version of this test pinned
        // "wait 10s" — the floor's own duration, not the true conservative
        // wait. A clock rolled back to 0 after a genuine admission at
        // 3,600,000ms must report the wait until the clock catches back up
        // to `last + floor` (3,610,000ms), i.e. 3610s — reporting only the
        // floor (10s) would understate how long a caller actually needs to
        // wait, since `now_ms` staying near 0 keeps failing the check every
        // 10s for the next hour.
        let mut l = LimiterState::new();
        assert!(l.admit(true, 10, 3_600_000).is_ok());
        let e = l.admit(true, 10, 0).unwrap_err();
        assert!(e.detail.contains("wait 3610s"), "{}", e.detail);
    }

    #[test]
    fn nit_floor_wait_rounds_up_to_the_next_whole_second() {
        // N16: a mutation that changes the floor-wait's `div_ceil` to plain
        // integer division survives unless a non-exact-multiple-of-1000
        // remainder is pinned — 1500ms remaining must round UP to 2s, not
        // down to 1s.
        let mut l = LimiterState::new();
        assert!(l.admit(true, 10, 0).is_ok());
        let e = l.admit(true, 10, 8_500).unwrap_err();
        assert!(e.detail.contains("wait 2s"), "{}", e.detail);
    }

    #[test]
    fn nit_block_wait_rounds_up_to_the_next_whole_second() {
        let mut l = LimiterState::new();
        l.record_retry_after_seconds(2, 0);
        let e = l.admit(true, 10, 500).unwrap_err();
        assert!(e.detail.contains("wait 2s"), "{}", e.detail);
    }
}
