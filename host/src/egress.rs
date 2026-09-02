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
//! ## What this module implements today (T24b.20, part 1 of four)
//!
//! - The surface + its types, the D9 `restact_code` taxonomy, and the D8 boot
//!   interlock/config ([`decide_egress_boot`]).
//! - A1 (the 2026-09-02 amendment): `mediated_call` **resolves the principal
//!   itself** from the [`crate::RouteContext`]'s own request headers through the
//!   host's one identity chain (`authenticate_request`). It takes no `Principal`
//!   parameter and there is no way to supply one — otherwise any
//!   embedder-registered native route could spend any principal's credential.
//! - D1 connector-record validation, A3's literal owner-only governance check,
//!   D3's use-grant (the connector's own `read`, evaluated by the host's one
//!   policy engine through its ordinary object read path), OQ5's declared
//!   connector prefix, and A2's `${secret:` scan of caller data.
//!
//! ## What is deliberately NOT here yet — every seam is a REFUSAL
//!
//! [`send`] is the single outbound seam and it refuses unconditionally
//! (`egress-not-implemented`). Nothing in this module opens a socket.
//!
//! - **T24b.21** — D4 secret affinity: two-sided binding, mount residency, the
//!   `read` gate on each reference, `SecretsBackend::resolve()` (its first
//!   caller), whole-value substitution into the connector's `splice` slots, and
//!   the `splice-slot-conflict`/`splice-body-not-json` caller-shape refusals.
//! - **T24b.22** — D5 SSRF (the `RESTACT_EGRESS_ALLOW` destination match, resolve
//!   once/verify every address/pin one, TLS + hostname verification, redirect
//!   refusal, the loopback transport downgrade) and D6 bounds + the three quota
//!   dimensions.
//! - **T24b.23** — D7's adversarial fixture, D9's audit record, the black-box
//!   suite, and the ADR's move to `accepted`.

use std::sync::Arc;

use crate::app_state::AppState;
use crate::auth::Principal;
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
// reaching this untyped surface before ADR-0095 lands, for the unimplemented
// send seam, or for the worker-role refusal D2.2 requires.
// ---------------------------------------------------------------------------

/// The principal lacks `read` in the connector's own policy, or is anonymous /
/// a path-scoped sub-token (D9, 403). The detail always names the rule.
pub(crate) const EGRESS_DENIED: &str = "egress-denied";
/// Required connector members absent/malformed, `tls` not `"required"`, an
/// IP-literal host, `secretRefs` without `splice` (or `splice` without
/// `secretRefs`), or a connector outside the declared prefix (D9, 422).
pub(crate) const EGRESS_CONNECTOR_INVALID: &str = "egress-connector-invalid";
/// The connector carries no `$policy` of its own, or its policy admits any
/// other writer/deleter than `owner` (D1 rules 1 and 3 / A3; D9, 403).
pub(crate) const EGRESS_CONNECTOR_UNGOVERNED: &str = "egress-connector-ungoverned";
/// The destination is not in `RESTACT_EGRESS_ALLOW`, or the request path is not
/// under the connector's `pathPrefixes` (D9, 403).
pub(crate) const EGRESS_NOT_ALLOWED: &str = "egress-not-allowed";
/// The literal `${secret:` appeared in caller-supplied headers or body — A2's
/// scan-only examination, which can refuse but can never splice (D9, 403).
pub(crate) const PLACEHOLDER_IN_CALLER_DATA: &str = "placeholder-in-caller-data";
/// `RESTACT_EGRESS_MAX_INFLIGHT` exhausted; refuses rather than queues
/// (D6/D9, 429).
pub(crate) const EGRESS_BUSY: &str = "egress-busy";
/// (+) The request method is not one of the six D2 admits (422).
pub(crate) const EGRESS_METHOD_REFUSED: &str = "egress-method-refused";
/// (+) The connector declares a typed `kind` (ADR-0095). Typed connectors are
/// reached through their own typed interface, never this untyped surface (422).
pub(crate) const CONNECTOR_TYPED_NOT_HTTP: &str = "connector-typed-not-http";
/// (+) The outbound seam is not implemented yet (T24b.21/.22). Every call that
/// survives validation ends here today — never a fabricated success (501).
pub(crate) const EGRESS_NOT_IMPLEMENTED: &str = "egress-not-implemented";
/// (+) D2.2: a credentialed outbound call has exactly ONE execution locus, the
/// server process. An isolation worker never resolves a secret value, so the
/// surface refuses there rather than offering a weaker locus (503).
pub(crate) const EGRESS_UNAVAILABLE_IN_WORKER: &str = "egress-unavailable-in-worker";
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
    /// refused (`egress-method-refused`).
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
    pub fn new(
        connector: impl Into<String>,
        method: impl Into<String>,
        path_and_query: impl Into<String>,
    ) -> Self {
        Self {
            connector: connector.into(),
            method: method.into(),
            path_and_query: path_and_query.into(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }
    /// Add a caller-supplied request header (builder style).
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers
            .push((name.into().to_ascii_lowercase(), value.into()));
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
    pub status: u16,
    /// The D6 allowlisted subset, never `set-cookie` and never auth echoes.
    pub headers: Vec<(String, String)>,
    /// The response body, bounded (D6) and scrubbed (D7).
    pub body: Vec<u8>,
    /// True when the body was cut at the response ceiling — never silently
    /// complete.
    pub truncated: bool,
    pub metering: EgressMetering,
}

/// A mediated call's refusal (D9). `code` is a stable `restact_code`; `detail`
/// names the rule that refused, the connector path, and — never a resolved value
/// and never its length — the secret reference path when one is implicated.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct EgressError {
    pub code: &'static str,
    pub detail: String,
}

impl EgressError {
    /// (+) The `restact_code` an embedder's own route answers with when
    /// [`crate::RouteContext::mediated_call`] returns `None` — the feature does
    /// not exist on this host (D8). The host never produces this itself; it is
    /// registered in the code→status table so every embedder's 404 reads the
    /// same. (Beyond D9's table, like the three `egress-*` codes `egress.rs`
    /// marks (+).)
    pub const UNAVAILABLE: &'static str = "mediated-egress-unavailable";

    pub(crate) fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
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
// D8 — configuration and the asymmetric boot interlock.
// ---------------------------------------------------------------------------

/// One `RESTACT_EGRESS_ALLOW` entry: `host[:port]`, where `host` is a DNS name
/// or a `*.`-prefixed suffix (D5.1). The operator's reach ceiling — parsed and
/// validated at boot here; **matched** against a connector's destination in
/// T24b.22, which owns D5.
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
/// configuration table is complete; ENFORCED in T24b.22.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EgressCeilings {
    pub(crate) max_request_bytes: u64,
    pub(crate) max_response_bytes: u64,
    pub(crate) max_wall_ms: u64,
    pub(crate) max_inflight: usize,
}

impl Default for EgressCeilings {
    fn default() -> Self {
        Self {
            max_request_bytes: 1024 * 1024,
            max_response_bytes: 2 * 1024 * 1024,
            max_wall_ms: 30_000,
            max_inflight: 8,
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
    /// OQ5 (taken): connectors live under this operator-declared prefix. A
    /// POSITIONAL declaration only — the host learns one prefix and nothing
    /// about any individual connector, and there is no creation-time
    /// "connector-shaped object" predicate anywhere.
    pub(crate) connector_prefix: String,
    pub(crate) ceilings: EgressCeilings,
    /// D6's process-wide in-flight bound. Acquired before the send seam;
    /// exhaustion refuses (`egress-busy`) rather than queueing.
    inflight: tokio::sync::Semaphore,
}

impl EgressConfig {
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
    /// A misconfiguration that must not boot: the message is printed to stderr
    /// as one `error:` line and the process exits.
    Fatal(String),
    /// The feature exists. `warnings` are printed to stderr as `warning:` lines
    /// (today: the D5.5 loopback acknowledgement).
    On {
        config: Arc<EgressConfig>,
        warnings: Vec<String>,
    },
}

/// D8's interlock, as a PURE function over already-read configuration so the
/// rows can be unit-tested without spawning a process:
///
/// - `allow` unset/empty → [`EgressBoot::Absent`], whatever else is set.
/// - `allow` set without the secrets mount in service → FATAL (an allowlist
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
    mount_in_service: bool,
    ceilings: EgressCeilings,
) -> EgressBoot {
    // Unset (or whitespace) → the feature does not exist, whatever else is
    // configured. Checked FIRST so no other misconfiguration can turn a host
    // that never asked for egress into one that refuses to boot.
    let Some(raw) = allow.map(str::trim).filter(|s| !s.is_empty()) else {
        return EgressBoot::Absent;
    };
    if !mount_in_service {
        return EgressBoot::Fatal(
            "error: RESTACT_EGRESS_ALLOW is set but no secrets mount is in service — a \
             destination allowlist with nothing to splice is a misconfiguration (ADR-0094 D8). \
             Configure RESTACT_SECRETS_URL + RESTACT_SECRETS_MOUNT (ADR-0087 D3), or unset \
             RESTACT_EGRESS_ALLOW."
                .to_string(),
        );
    }
    let Some(prefix) = connector_prefix.map(str::trim).filter(|s| !s.is_empty()) else {
        return EgressBoot::Fatal(
            "error: RESTACT_EGRESS_ALLOW is set but RESTACT_EGRESS_CONNECTOR_PREFIX is not — \
             the host must know where connectors live before it will call through one \
             (ADR-0094 open question 5, taken by the 2026-09-02 amendment). Set it to the \
             positional prefix connectors are created under, e.g. 'ws/{ws}/connectors'."
                .to_string(),
        );
    };
    let prefix = prefix.trim_end_matches('/');
    if prefix.is_empty()
        || prefix
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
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
                     host[:port] destination — {why} (ADR-0094 D5.1: a DNS name, a \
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
    let loopbacks: Vec<&str> = entries
        .iter()
        .filter(|e| e.loopback)
        .map(|e| e.host.as_str())
        .collect();
    let mut warnings = Vec::new();
    if !loopbacks.is_empty() {
        if !allow_loopback {
            return EgressBoot::Fatal(format!(
                "error: RESTACT_EGRESS_ALLOW names the loopback destination(s) [{}] — the only \
                 path by which a non-public destination is ever reachable, and never the \
                 default. Set RESTACT_EGRESS_ALLOW_LOOPBACK to acknowledge it (deterministic \
                 test harnesses only, ADR-0094 D5.5), or remove the entry.",
                loopbacks.join(", ")
            ));
        }
        warnings.push(format!(
            "warning: RESTACT_EGRESS_ALLOW_LOOPBACK is set — the host will reach the loopback \
             destination(s) [{}] in plain http, with the blocked-range exemption covering \
             exactly those addresses (ADR-0094 D5.5). Deterministic test harnesses only.",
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
        let (h, tail) = rest
            .split_once(']')
            .ok_or_else(|| "an unclosed '[' bracket".to_string())?;
        let port = match tail {
            "" => None,
            t => Some(
                t.strip_prefix(':')
                    .ok_or_else(|| "trailing junk after ']'".to_string())?,
            ),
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
        Some(p) => Some(
            p.parse::<u16>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| format!("'{p}' is not a port in 1-65535"))?,
        ),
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
        && (bare == "localhost"
            || bare
                .parse::<std::net::IpAddr>()
                .map(|a| a.is_loopback())
                .unwrap_or(false));
    Ok(AllowEntry {
        host: bare,
        wildcard,
        port,
        loopback,
    })
}

/// Is `h` a syntactically valid DNS name — one or more labels of
/// `[a-z0-9-]`, each non-empty, neither starting nor ending with `-`, and no
/// empty label (so no `..`, no leading/trailing dot)?
fn is_dns_name(h: &str) -> bool {
    if h.is_empty() || h.len() > 253 {
        return false;
    }
    h.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

/// Read the egress configuration from the environment and apply D8's interlock,
/// exactly once, at boot. `mount_in_service` is whether the ADR-0087 secrets
/// mount was actually opened (`open_secrets_backend_from_env` returned a
/// boot-verified backend) — the SAME source discovery's `secrets-management`
/// token reads, so the two halves of this interlock can't disagree.
///
/// FATAL outcomes print one `error:` line to **stderr** and exit, matching the
/// `open_backends` / governed-creation / secrets-backend precedents. Called from
/// `serve()` only — never on the `RESTACT_WORKER` re-exec path, which returns
/// through `run_worker` before `serve` is ever reached.
pub(crate) fn egress_from_env(mount_in_service: bool) -> Option<Arc<EgressConfig>> {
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
        max_wall_ms: crate::env_u64(
            "RESTACT_EGRESS_MAX_WALL_MS",
            EgressCeilings::default().max_wall_ms,
        ),
        max_inflight: crate::env_u64(
            "RESTACT_EGRESS_MAX_INFLIGHT",
            EgressCeilings::default().max_inflight as u64,
        ) as usize,
    };
    match decide_egress_boot(
        allow.as_deref(),
        prefix.as_deref(),
        std::env::var("RESTACT_EGRESS_ALLOW_LOOPBACK").is_ok(),
        mount_in_service,
        ceilings,
    ) {
        EgressBoot::Absent => {
            // D8: no token, no warning, no quota dimension, `mediated_call` →
            // `None`. A host with the mount in service and no allowlist boots
            // exactly as it did before this ADR.
            None
        }
        EgressBoot::Fatal(msg) => {
            eprintln!("{msg}");
            std::process::exit(1);
        }
        EgressBoot::On { config, warnings } => {
            for w in warnings {
                eprintln!("{w}");
            }
            println!(
                "mediated egress: on for {} destination(s), connectors under '{}'{} (ADR-0094)",
                config.allow.len(),
                config.connector_prefix,
                if config.allow_loopback {
                    ", loopback acknowledged"
                } else {
                    ""
                }
            );
            Some(config)
        }
    }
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
    /// `404 mediated-egress-unavailable`. Otherwise every `Err` carries a stable
    /// `restact_code` (D9) and names the rule that refused.
    ///
    /// **The principal is not a parameter, and cannot be made one** (A1): it is
    /// resolved inside, from this context's own request headers, through the
    /// host's one identity chain. The surrounding [`crate::RouteExecutor`] idiom
    /// — every method taking an explicit `&Principal` because "auth resolution
    /// is the handler's own concern" — is exactly what must NOT happen here: a
    /// handler that could name a principal could spend any principal's
    /// credential. An anonymous caller (or one whose credential does not
    /// authenticate) is refused `egress-denied`, rule `anonymous`; a path-scoped
    /// sub-token (ADR-0092) is refused, rule `sub-token`.
    ///
    /// Blocking: the call holds the calling thread for the round-trip, which is
    /// why the surface is offered on the route context (handlers run on the
    /// blocking pool) and not on `NativeCtx` (D2.2 — a native verb also runs in
    /// an isolation worker, where a secret value must never exist).
    pub fn mediated_call(
        &self,
        req: MediatedRequest,
    ) -> Option<Result<MediatedResponse, EgressError>> {
        mediated_call_inner(
            &self.state,
            &self.headers,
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
    headers: &[(String, String)],
    in_worker: bool,
    req: MediatedRequest,
) -> Option<Result<MediatedResponse, EgressError>> {
    if in_worker {
        // D2.2: ONE execution locus for every credentialed call. A worker is
        // re-exec'd per invocation with stdout as its response channel, and a
        // resolved secret value must never exist in that process — so the answer
        // here is refusal, never a weaker locus. Unreachable in practice (custom
        // routes are mounted only in the parent's router), which is exactly why
        // it is stated structurally rather than assumed.
        return Some(Err(EgressError::new(
            EGRESS_UNAVAILABLE_IN_WORKER,
            "a mediated outbound call runs only in the server process \
             (ADR-0094 D2.2); an isolation worker never resolves a secret value",
        )));
    }
    // D8: no allowlist, no feature — the embedder's route answers 404
    // `mediated-egress-unavailable` (`EgressError::UNAVAILABLE`).
    let cfg = state.egress.clone()?;
    // A1: the principal is resolved HERE, from this request's own headers,
    // through the host's one identity chain — never named by the handler.
    let principal = resolve_principal(state, headers);
    Some(dispatch(state, &cfg, &principal, &req))
}

/// A1's mechanism: run the host's identity chain (`authenticate_request`, the
/// same one `/v1` dispatch uses) over the route context's own request headers.
///
/// A failure to authenticate — an invalid, expired, or wrong-secret credential —
/// yields the ANONYMOUS principal, which this surface refuses: a bad credential
/// must never spend anyone's secret. There is no second path and no
/// embedder-supplied shortcut.
///
/// The chain is `async` (its OIDC step may fetch a JWKS); this surface is
/// synchronous and blocking by design (D2.4), so the future is driven to
/// completion on a dedicated thread with its own current-thread runtime. That
/// works from every context a route handler can be in — the blocking pool, an
/// isolation-free plain thread, a test — and, unlike `Handle::block_on`, can
/// never panic by being called from inside an async task.
fn resolve_principal(state: &AppState, headers: &[(String, String)]) -> Principal {
    use axum::http::header::{HeaderMap, HeaderName, HeaderValue};
    let mut hm = HeaderMap::new();
    for (name, value) in headers {
        if let (Ok(n), Ok(v)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            hm.append(n, v);
        }
    }
    let resolved = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok()?;
                rt.block_on(crate::authenticate_request(state, &hm)).ok()
            })
            .join()
    });
    match resolved {
        Ok(Some(p)) => p,
        // A join failure (the auth thread panicked) or an authentication error
        // both fail CLOSED to anonymous, which the very next check refuses.
        _ => Principal::anonymous(),
    }
}

/// Validate + authorize one mediated call and hand it to the outbound seam.
/// Split out of [`mediated_call_inner`] so the whole refusal matrix is
/// unit-testable against a synthesized principal; the `&Principal` here is
/// crate-private and unreachable from any embedder (A1).
fn dispatch(
    state: &AppState,
    cfg: &EgressConfig,
    principal: &Principal,
    req: &MediatedRequest,
) -> Result<MediatedResponse, EgressError> {
    let prepared = validate(state, cfg, principal, req)?;
    // D6: the process-wide in-flight bound, taken BEFORE the send and held for
    // its whole round-trip. Exhaustion REFUSES rather than queueing — a queue
    // would convert an outbound stall into an inbound one.
    let _slot = cfg.try_acquire_slot().ok_or_else(|| {
        EgressError::new(
            EGRESS_BUSY,
            format!(
                "all {} mediated-egress slots are in flight (RESTACT_EGRESS_MAX_INFLIGHT); \
                 rule in-flight",
                cfg.ceilings.max_inflight
            ),
        )
    })?;
    send(&prepared, req)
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
    let denied = |rule: &str, why: &str| {
        EgressError::new(EGRESS_DENIED, format!("{why}; rule {rule}"))
    };
    // D2.1: a credentialed outbound call on behalf of nobody is unattributable.
    if principal.is_anonymous() {
        return Err(denied(
            "anonymous",
            "a mediated outbound call requires an authenticated principal",
        ));
    }
    // D2.1 / the ADR-0093 D3 precedent: a path-scoped sub-token's v1 authority
    // is ONE read operation, and nothing this surface does is that. (The custom
    // route wrapper already refuses a sub-token centrally before any handler
    // runs; this is the same rule stated where the authority would be spent.)
    if principal.sub_scope.is_some() {
        return Err(denied(
            "sub-token",
            "a path-scoped sub-token (ADR-0092) may not spend a mediated credential",
        ));
    }
    // D2: six methods, exactly. Matched case-SENSITIVELY: HTTP method names are
    // case-sensitive tokens, so `get` is not `GET`.
    if !ALLOWED_METHODS.contains(&req.method.as_str()) {
        return Err(EgressError::new(
            EGRESS_METHOD_REFUSED,
            format!(
                "method {:?} is not one of {}; rule method",
                req.method,
                ALLOWED_METHODS.join("/")
            ),
        ));
    }
    // OQ5 (taken): connectors live under the operator-declared prefix. This is a
    // POSITIONAL declaration — the host learns one prefix and nothing about any
    // individual connector.
    if !valid_object_path(&req.connector) {
        return Err(EgressError::new(
            EGRESS_CONNECTOR_INVALID,
            format!(
                "connector path {:?} is not an object path; rule connector-path",
                req.connector
            ),
        ));
    }
    if !path_under_prefix_pattern(&cfg.connector_prefix, &req.connector) {
        return Err(EgressError::new(
            EGRESS_CONNECTOR_INVALID,
            format!(
                "connector path {:?} is not under the declared connector prefix {:?} \
                 (RESTACT_EGRESS_CONNECTOR_PREFIX); rule connector-prefix",
                req.connector, cfg.connector_prefix
            ),
        ));
    }
    // The request target. It carries no splice slots at all (D4.4) and is
    // audited verbatim, so it must be unambiguous before anything else reads it.
    let path = request_path(&req.path_and_query).map_err(|why| {
        EgressError::new(
            EGRESS_NOT_ALLOWED,
            format!(
                "request target {:?} is refused — {why}; rule request-target",
                req.path_and_query
            ),
        )
    })?;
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
                 the connector's own splice templates (ADR-0094 D4.4); rule \
                 placeholder-in-caller-data"
            ),
        ));
    }
    // D3: the use-grant is `read` on the connector, evaluated by the host's ONE
    // policy engine through its ordinary object read path under THIS principal.
    // A principal that cannot read the connector gets exactly the refusal an
    // absent connector gets — absent-indistinguishable, no existence oracle.
    let record = state
        .exec
        .object_get(&req.connector, principal)
        .ok_or_else(|| {
            denied(
                "connector-read",
                &format!(
                    "no connector readable at {:?} for this principal",
                    req.connector
                ),
            )
        })?;
    // D1 rules 1 + 3, as amended by A3.
    let policy = connector_policy(state, &req.connector)?;
    // D3 again: the use-grant is the connector's own EXPLICIT `read` list. An
    // omitted dimension resolves to the host default (public read) — not a list
    // anyone wrote — and a capability is never granted by a default.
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
    validate_record(cfg, &req.connector, &record, path)?;
    Ok(Prepared {
        connector: req.connector.clone(),
    })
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
/// whole record's parse and the stored policy degrades to the public-read
/// default. Accepting it would admit an ungoverned connector.
fn connector_policy(state: &AppState, connector: &str) -> Result<ObjectPolicyRecord, EgressError> {
    let ungoverned = |rule: &str, why: String| {
        EgressError::new(
            EGRESS_CONNECTOR_UNGOVERNED,
            format!("{why}; rule {rule}"),
        )
    };
    let raw = state
        .exec
        .object_own_policy_raw(connector)
        .ok_or_else(|| {
            ungoverned(
                "own-policy",
                format!(
                    "the connector at {connector:?} carries no `$policy` of its own — a \
                     capability is never inherited by accident (ADR-0094 D1 rule 1)"
                ),
            )
        })?;
    let rec: ObjectPolicyRecord = serde_json::from_str(&raw).map_err(|_| {
        ungoverned(
            "own-policy",
            format!("the connector at {connector:?} carries an unparseable `$policy`"),
        )
    })?;
    let owner_only = |list: &[String]| list.len() == 1 && list[0] == "owner";
    if !owner_only(&rec.write) || !owner_only(&rec.delete) {
        return Err(ungoverned(
            "owner-only",
            format!(
                "the connector at {connector:?} must carry `write` and `delete` lists that are \
                 each exactly [\"owner\"] — its host-read members ARE the capability, so a \
                 second writer could move the owner's credential (ADR-0094 D1 rule 3, amended \
                 2026-09-02)"
            ),
        ));
    }
    Ok(rec)
}

/// D1: the connector record's host-read members. Every other member is the
/// embedder's; the host ignores what it does not read and never validates it.
fn validate_record(
    cfg: &EgressConfig,
    connector: &str,
    record: &std::collections::BTreeMap<String, String>,
    request_path: &str,
) -> Result<(), EgressError> {
    let invalid = |rule: &str, why: String| {
        EgressError::new(
            EGRESS_CONNECTOR_INVALID,
            format!("connector {connector:?}: {why}; rule {rule}"),
        )
    };
    // ADR-0095's typed connectors are reached through their own typed
    // interface, never this untyped surface. Until it lands, a `kind` other than
    // the explicit `"http"` is refused here rather than half-honored.
    if let Some(kind) = record.get("kind") {
        if kind != "http" {
            return Err(EgressError::new(
                CONNECTOR_TYPED_NOT_HTTP,
                format!(
                    "connector {connector:?} declares kind {kind:?}; the mediated outbound \
                     call serves untyped (`http`) connectors only — a typed connector is \
                     reached through its own interface (ADR-0095); rule connector-kind"
                ),
            ));
        }
    }
    // `destination`: a DNS name, a port, and `tls: "required"` — everywhere,
    // with no connector-side exception.
    let raw = record
        .get("destination")
        .ok_or_else(|| invalid("destination", "no `destination` member".into()))?;
    let dest: serde_json::Value = serde_json::from_str(raw)
        .map_err(|_| invalid("destination", "`destination` is not JSON".into()))?;
    let member = |name: &str| dest.get(name).and_then(|v| v.as_str()).map(str::to_string);
    let host = member("host")
        .ok_or_else(|| invalid("destination", "`destination.host` is absent or not a string".into()))?;
    let port_s = member("port")
        .ok_or_else(|| invalid("destination", "`destination.port` is absent or not a string".into()))?;
    let tls = member("tls")
        .ok_or_else(|| invalid("destination", "`destination.tls` is absent or not a string".into()))?;
    if tls != "required" {
        return Err(invalid(
            "destination-tls",
            format!("`destination.tls` is {tls:?}, and MUST be \"required\" — everywhere, with \
                     no connector-side exception"),
        ));
    }
    if port_s.parse::<u16>().ok().filter(|p| *p > 0).is_none() {
        return Err(invalid(
            "destination-port",
            format!("`destination.port` {port_s:?} is not a decimal string in 1-65535"),
        ));
    }
    let host_l = host.to_ascii_lowercase();
    if host_l.parse::<std::net::IpAddr>().is_ok()
        || host_l.starts_with('[')
        || host_l.contains(':')
    {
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
            format!("`destination.host` {host:?} is not a DNS name (a scheme, path, port, or \
                     empty label is refused)"),
        ));
    }
    // `secretRefs` + `splice`: present iff the other is, on an untyped
    // connector. The splice templates are the ONLY places a placeholder is
    // honored; the substitution itself is T24b.21's.
    let secret_refs: Vec<String> = match record.get("secretRefs") {
        None => Vec::new(),
        Some(raw) => {
            let v: serde_json::Value = serde_json::from_str(raw)
                .map_err(|_| invalid("secret-refs", "`secretRefs` is not JSON".into()))?;
            let arr = v
                .as_array()
                .ok_or_else(|| invalid("secret-refs", "`secretRefs` is not a JSON array".into()))?;
            let mut out = Vec::new();
            for item in arr {
                let p = item.as_str().ok_or_else(|| {
                    invalid("secret-refs", "a `secretRefs` entry is not a string".into())
                })?;
                if !valid_object_path(p) {
                    return Err(invalid(
                        "secret-refs",
                        format!("`secretRefs` entry {p:?} is not an object path"),
                    ));
                }
                out.push(p.to_string());
            }
            out
        }
    };
    let splice = record.get("splice");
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
    if let Some(raw) = splice {
        validate_splice(raw).map_err(|why| invalid("splice", why))?;
    }
    // `pathPrefixes`: absent = any path on the destination.
    if let Some(raw) = record.get("pathPrefixes") {
        let v: serde_json::Value = serde_json::from_str(raw)
            .map_err(|_| invalid("path-prefixes", "`pathPrefixes` is not JSON".into()))?;
        let arr = v
            .as_array()
            .ok_or_else(|| invalid("path-prefixes", "`pathPrefixes` is not a JSON array".into()))?;
        let mut prefixes: Vec<&str> = Vec::new();
        for item in arr {
            let p = item.as_str().ok_or_else(|| {
                invalid("path-prefixes", "a `pathPrefixes` entry is not a string".into())
            })?;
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
    // gate as every other member; ENFORCED in T24b.22 (D6).
    if let Some(raw) = record.get("limits") {
        let v: serde_json::Value = serde_json::from_str(raw)
            .map_err(|_| invalid("limits", "`limits` is not JSON".into()))?;
        let obj = v
            .as_object()
            .ok_or_else(|| invalid("limits", "`limits` is not a JSON object".into()))?;
        for (name, ceiling) in [
            ("maxRequestBytes", cfg.ceilings.max_request_bytes),
            ("maxResponseBytes", cfg.ceilings.max_response_bytes),
            ("timeoutMs", cfg.ceilings.max_wall_ms),
        ] {
            if let Some(raw) = obj.get(name) {
                let n = raw
                    .as_str()
                    .and_then(|s| s.parse::<u64>().ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(|| {
                        invalid(
                            "limits",
                            format!("`limits.{name}` is not a positive decimal STRING"),
                        )
                    })?;
                // The ADR-0071 clamp posture: min(), never max().
                let _clamped = n.min(ceiling);
            }
        }
        for name in obj.keys() {
            if !matches!(
                name.as_str(),
                "maxRequestBytes" | "maxResponseBytes" | "timeoutMs"
            ) {
                return Err(invalid("limits", format!("`limits.{name}` is not a limit")));
            }
        }
    }
    Ok(())
}

/// D1: `splice` is `{"headers": {"<lowercase-name>": "<template>"}, "body":
/// {"<json-pointer>": "<template>"}}`. Shape only — the substitution itself, and
/// the `splice-slot-conflict` / `splice-body-not-json` caller-shape refusals,
/// are T24b.21's.
fn validate_splice(raw: &str) -> Result<(), String> {
    let v: serde_json::Value =
        serde_json::from_str(raw).map_err(|_| "`splice` is not JSON".to_string())?;
    let obj = v
        .as_object()
        .ok_or_else(|| "`splice` is not a JSON object".to_string())?;
    for key in obj.keys() {
        if !matches!(key.as_str(), "headers" | "body") {
            return Err(format!("`splice.{key}` is neither `headers` nor `body`"));
        }
    }
    if let Some(headers) = obj.get("headers") {
        let map = headers
            .as_object()
            .ok_or_else(|| "`splice.headers` is not a JSON object".to_string())?;
        for (name, template) in map {
            if name.is_empty()
                || name != &name.to_ascii_lowercase()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Err(format!(
                    "`splice.headers` name {name:?} is not a lowercase header name"
                ));
            }
            if !template.is_string() {
                return Err(format!("`splice.headers.{name}` is not a string template"));
            }
        }
    }
    if let Some(body) = obj.get("body") {
        let map = body
            .as_object()
            .ok_or_else(|| "`splice.body` is not a JSON object".to_string())?;
        for (pointer, template) in map {
            if !pointer.starts_with('/') {
                return Err(format!(
                    "`splice.body` key {pointer:?} is not an RFC 6901 JSON pointer"
                ));
            }
            if !template.is_string() {
                return Err(format!("`splice.body.{pointer}` is not a string template"));
            }
        }
    }
    Ok(())
}

/// A2's examination of caller-supplied data. Returns WHERE the marker was found
/// (for the refusal detail), never what surrounded it.
fn caller_data_placeholder(req: &MediatedRequest) -> Option<&'static str> {
    let has = |b: &[u8]| b.windows(PLACEHOLDER_MARKER.len()).any(|w| w == PLACEHOLDER_MARKER);
    if req
        .headers
        .iter()
        .any(|(n, v)| has(n.as_bytes()) || has(v.as_bytes()))
    {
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
fn valid_object_path(p: &str) -> bool {
    if p.is_empty() || p.starts_with('/') || p.ends_with('/') {
        return false;
    }
    if p.bytes()
        .any(|b| !(0x21..=0x7e).contains(&b) || matches!(b, b':' | b'?' | b'#' | b'%' | b'\\'))
    {
        return false;
    }
    p.split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// OQ5's positional prefix match: `path` lies under `pattern` when every one of
/// `pattern`'s segments matches the corresponding leading segment of `path` —
/// a segment of `*` or `{...}` matching any single non-empty segment, every
/// other matching literally — AND `path` has at least one segment more, so the
/// prefix itself is never a connector.
fn path_under_prefix_pattern(pattern: &str, path: &str) -> bool {
    let pat: Vec<&str> = pattern
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let seg: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if pat.is_empty() || seg.len() <= pat.len() {
        return false;
    }
    pat.iter().zip(seg.iter()).all(|(p, s)| {
        *p == "*" || (p.len() > 2 && p.starts_with('{') && p.ends_with('}')) || p == s
    })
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
        if q.bytes().any(|b| !(0x21..=0x7e).contains(&b) || b == b'#') {
            return Err("the query carries a control character, whitespace, or '#'".into());
        }
    }
    Ok(path)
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
    // Percent-encoded `.` and `/` are refused OUTRIGHT rather than decoded: a
    // decoder here would be a second, divergent implementation of the segment
    // rules below, and every traversal these could express is expressible
    // literally by an honest caller.
    let lower = path.to_ascii_lowercase();
    if lower.contains("%2e") || lower.contains("%2f") {
        return Err("it carries a percent-encoded '.' or '/'".into());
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

/// The single outbound seam. **T24b.21/.22 own everything past this line** —
/// the D4 splice, D5's resolve/verify/pin/TLS/redirect rules, and D6's bounds.
/// Until they land this refuses, and nothing in this crate opens a socket.
fn send(prepared: &Prepared, _req: &MediatedRequest) -> Result<MediatedResponse, EgressError> {
    #[cfg(test)]
    tests::note_send_attempt();
    Err(EgressError::new(
        EGRESS_NOT_IMPLEMENTED,
        format!(
            "the mediated outbound call through {:?} is validated and authorized but not yet \
             implemented at this rev (T24b.21 splices the connector's declared secrets; \
             T24b.22 performs the allowlisted, address-verified, bounded send) — no request \
             was made and no socket was opened",
            prepared.connector
        ),
    ))
}

/// A validated, authorized call, ready for the outbound seam.
#[derive(Debug)]
struct Prepared {
    /// The connector's object path, for the audit record (T24b.23).
    connector: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::SubScope;
    use crate::store::{MemStore, Store};
    use std::collections::BTreeMap;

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
    }
    pub(super) fn note_send_attempt() {
        SEND_ATTEMPTS.with(|c| c.set(c.get() + 1));
    }
    fn sends() -> usize {
        SEND_ATTEMPTS.with(|c| c.get())
    }

    const PREFIX: &str = "ws/{ws}/connectors";
    const CONN: &str = "ws/1/connectors/api";

    fn ceilings() -> EgressCeilings {
        EgressCeilings::default()
    }

    // ---- D8: the boot interlock -------------------------------------------

    #[test]
    fn allow_unset_is_feature_absent_whatever_else_is_configured() {
        // The mount in service and a prefix declared, but no allowlist: the
        // feature does not exist and the host is byte-identical to before.
        let d = decide_egress_boot(None, Some(PREFIX), false, true, ceilings());
        assert!(matches!(d, EgressBoot::Absent), "{d:?}");
        let d = decide_egress_boot(Some("   "), Some(PREFIX), false, true, ceilings());
        assert!(matches!(d, EgressBoot::Absent), "empty is unset: {d:?}");
    }

    #[test]
    fn allow_without_the_secrets_mount_is_fatal_and_names_both_vars() {
        let d = decide_egress_boot(
            Some("api.example.com:443"),
            Some(PREFIX),
            false,
            false,
            ceilings(),
        );
        let EgressBoot::Fatal(msg) = d else {
            panic!("expected fatal, got {d:?}")
        };
        assert!(msg.contains("RESTACT_EGRESS_ALLOW"), "{msg}");
        assert!(msg.contains("RESTACT_SECRETS_MOUNT"), "{msg}");
    }

    #[test]
    fn allow_without_a_connector_prefix_is_fatal() {
        let d = decide_egress_boot(Some("api.example.com:443"), None, false, true, ceilings());
        let EgressBoot::Fatal(msg) = d else {
            panic!("expected fatal, got {d:?}")
        };
        assert!(msg.contains("RESTACT_EGRESS_CONNECTOR_PREFIX"), "{msg}");
    }

    #[test]
    fn allow_with_mount_and_prefix_configures_the_feature() {
        let d = decide_egress_boot(
            Some("api.example.com:443, *.openai.com"),
            Some("ws/{ws}/connectors/"),
            false,
            true,
            ceilings(),
        );
        let EgressBoot::On { config, warnings } = d else {
            panic!("expected On, got {d:?}")
        };
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            config.allow,
            vec![
                AllowEntry {
                    host: "api.example.com".into(),
                    wildcard: false,
                    port: Some(443),
                    loopback: false
                },
                AllowEntry {
                    host: "openai.com".into(),
                    wildcard: true,
                    port: None,
                    loopback: false
                },
            ]
        );
        assert_eq!(config.connector_prefix, "ws/{ws}/connectors");
    }

    #[test]
    fn a_loopback_allow_entry_without_the_acknowledgement_is_fatal() {
        for host in ["127.0.0.1:9099", "localhost:9099", "[::1]:9099"] {
            let d = decide_egress_boot(Some(host), Some(PREFIX), false, true, ceilings());
            let EgressBoot::Fatal(msg) = d else {
                panic!("expected fatal for {host}, got {d:?}")
            };
            assert!(msg.contains("RESTACT_EGRESS_ALLOW_LOOPBACK"), "{msg}");
        }
    }

    #[test]
    fn a_loopback_allow_entry_with_the_acknowledgement_warns_once() {
        let d = decide_egress_boot(Some("127.0.0.1:9099"), Some(PREFIX), true, true, ceilings());
        let EgressBoot::On { config, warnings } = d else {
            panic!("expected On, got {d:?}")
        };
        assert!(config.allow_loopback);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("warning: RESTACT_EGRESS_ALLOW_LOOPBACK"),
            "{}",
            warnings[0]
        );
    }

    #[test]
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
            assert!(
                matches!(d, EgressBoot::Fatal(_)),
                "{bad} should be fatal, got {d:?}"
            );
        }
    }

    // ---- fixtures for the refusal matrix -----------------------------------

    fn alice() -> Principal {
        Principal {
            subject: Some("alice".into()),
            ..Default::default()
        }
    }
    fn bob() -> Principal {
        Principal {
            subject: Some("bob".into()),
            ..Default::default()
        }
    }
    fn alice_sub_token() -> Principal {
        Principal {
            sub_scope: Some(SubScope {
                prefix: "ws/1".into(),
                read_only: true,
            }),
            ..alice()
        }
    }

    const DESTINATION: &str = r#"{"host":"api.example.com","port":"443","tls":"required"}"#;
    const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;

    /// A connector object's stored attribute map: the born-governed baseline
    /// (owner alice, own owner-only `$policy`, one valid destination) with
    /// `extra` merged over it. A `""` value REMOVES a member.
    fn connector(extra: &[(&str, &str)]) -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        m.insert("$owner".to_string(), "alice".to_string());
        m.insert("$policy".to_string(), OWNER_ONLY.to_string());
        m.insert("destination".to_string(), DESTINATION.to_string());
        for (k, v) in extra {
            if v.is_empty() {
                m.remove(*k);
            } else {
                m.insert((*k).to_string(), (*v).to_string());
            }
        }
        m
    }

    fn state_with(objects: &[(&str, BTreeMap<String, String>)]) -> Arc<AppState> {
        let store = Arc::new(MemStore::new());
        for (path, attrs) in objects {
            store.put_attrs(path, attrs).expect("seed object");
        }
        let exec = crate::wasm_exec::WasmtimeExecutor::new(store).expect("build executor");
        crate::http_tests::mk_state(Arc::new(exec), None, Default::default())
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
            allow: vec![AllowEntry {
                host: "api.example.com".into(),
                wildcard: false,
                port: Some(443),
                loopback: false,
            }],
            allow_loopback: false,
            connector_prefix: PREFIX.to_string(),
            ceilings: ceilings(),
            inflight: tokio::sync::Semaphore::new(ceilings().max_inflight),
        }
    }

    fn req() -> MediatedRequest {
        MediatedRequest::new(CONN, "GET", "/v1/things?limit=2")
    }

    /// Run one call and require a refusal with `code`, asserting the outbound
    /// seam was never reached.
    fn refused(state: &AppState, principal: &Principal, req: &MediatedRequest, code: &str) {
        refused_with(state, &cfg(), principal, req, code)
    }

    fn refused_with(
        state: &AppState,
        cfg: &EgressConfig,
        principal: &Principal,
        req: &MediatedRequest,
        code: &str,
    ) {
        let before = sends();
        match dispatch(state, cfg, principal, req) {
            Err(e) => assert_eq!(e.code, code, "wrong refusal: {e}"),
            Ok(r) => panic!("expected {code}, got a response: {r:?}"),
        }
        assert_eq!(
            sends(),
            before,
            "a refused call must never reach the outbound seam"
        );
    }

    // ---- D2.1 / A1: who may call ------------------------------------------

    #[test]
    fn an_anonymous_principal_is_denied() {
        let st = good_state();
        refused(&st, &Principal::anonymous(), &req(), EGRESS_DENIED);
    }

    #[test]
    fn a_sub_token_principal_is_denied() {
        // ADR-0092's v1 authority is one read operation; nothing this surface
        // does is that. Refused centrally, like every other sub-token gate.
        let st = good_state();
        refused(&st, &alice_sub_token(), &req(), EGRESS_DENIED);
    }

    #[test]
    fn the_worker_role_refuses_the_whole_surface() {
        // D2.2: ONE execution locus. A worker never resolves a secret value.
        let st = good_state();
        let out = mediated_call_inner(&st, &[], true, req());
        match out {
            Some(Err(e)) => assert_eq!(e.code, EGRESS_UNAVAILABLE_IN_WORKER, "{e}"),
            other => panic!("expected the worker refusal, got {other:?}"),
        }
    }

    // ---- D2 / D1: the request shape ---------------------------------------

    #[test]
    fn a_method_outside_the_six_is_refused() {
        let st = good_state();
        for m in ["OPTIONS", "TRACE", "CONNECT", "get\r\nX", ""] {
            let r = MediatedRequest::new(CONN, m, "/v1/things");
            refused(&st, &alice(), &r, EGRESS_METHOD_REFUSED);
        }
    }

    #[test]
    fn every_admitted_method_survives_to_the_send_seam() {
        let st = good_state();
        for m in ALLOWED_METHODS {
            let r = MediatedRequest::new(CONN, m, "/v1/things");
            match dispatch(&st, &cfg(), &alice(), &r) {
                Err(e) => assert_eq!(e.code, EGRESS_NOT_IMPLEMENTED, "{m}: {e}"),
                Ok(_) => panic!("{m}: nothing may succeed before the send lands"),
            }
        }
    }

    #[test]
    fn a_connector_outside_the_declared_prefix_is_refused() {
        // OQ5, taken: connectors live under the operator-declared prefix.
        let st = state_with(&[("ws/1/rogue/api", connector(&[]))]);
        let r = MediatedRequest::new("ws/1/rogue/api", "GET", "/v1/things");
        refused(&st, &alice(), &r, EGRESS_CONNECTOR_INVALID);
    }

    #[test]
    fn the_declared_prefix_itself_is_never_a_connector() {
        // A positional prefix admits objects UNDER it, never the prefix node
        // itself and nothing shorter — otherwise `ws/{ws}/connectors` would make
        // the folder object a callable capability. (Found by mutating
        // `path_under_prefix_pattern`'s length guard: nothing else caught it.)
        for path in ["ws/1/connectors", "ws/1", "ws"] {
            let st = state_with(&[(path, connector(&[]))]);
            let r = MediatedRequest::new(path, "GET", "/v1/things");
            refused(&st, &alice(), &r, EGRESS_CONNECTOR_INVALID);
        }
    }

    #[test]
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

    #[test]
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

    #[test]
    fn a_request_path_outside_the_connectors_path_prefixes_is_refused() {
        let st = state_with_connector(&[("pathPrefixes", r#"["/v1/things","/v2"]"#)]);
        let ok = MediatedRequest::new(CONN, "GET", "/v1/things/42?x=1");
        match dispatch(&st, &cfg(), &alice(), &ok) {
            Err(e) => assert_eq!(e.code, EGRESS_NOT_IMPLEMENTED, "{e}"),
            Ok(_) => panic!("nothing may succeed before the send lands"),
        }
        for p in ["/v1/thingsX", "/v3/other", "/"] {
            let r = MediatedRequest::new(CONN, "GET", p);
            refused(&st, &alice(), &r, EGRESS_NOT_ALLOWED);
        }
    }

    // ---- A2: caller data is examined once, and can only refuse -------------

    #[test]
    fn a_placeholder_in_a_caller_header_is_refused() {
        let st = good_state();
        let r = req().with_header("x-forward", "${secret:ws/1/secrets/key}");
        refused(&st, &alice(), &r, PLACEHOLDER_IN_CALLER_DATA);
        let r = req().with_header("${secret:ws/1/secrets/key}", "v");
        refused(&st, &alice(), &r, PLACEHOLDER_IN_CALLER_DATA);
    }

    #[test]
    fn a_placeholder_in_a_caller_body_is_refused() {
        let st = good_state();
        let r = req().with_body(br#"{"k":"${secret:ws/1/secrets/key}"}"#.to_vec());
        refused(&st, &alice(), &r, PLACEHOLDER_IN_CALLER_DATA);
        // Split across a JSON escape is NOT the marker: only the literal byte
        // sequence refuses, so this one passes the scan (and dies at the seam).
        let r = req().with_body(br#"{"k":"$ {secret:ws/1/secrets/key}"}"#.to_vec());
        match dispatch(&st, &cfg(), &alice(), &r) {
            Err(e) => assert_eq!(e.code, EGRESS_NOT_IMPLEMENTED, "{e}"),
            Ok(_) => panic!("nothing may succeed before the send lands"),
        }
    }

    // ---- D3 / D1 rules 1+3 (A3): governance and the use-grant --------------

    #[test]
    fn an_absent_connector_is_denied() {
        let st = good_state();
        let r = MediatedRequest::new("ws/1/connectors/nope", "GET", "/v1/things");
        refused(&st, &alice(), &r, EGRESS_DENIED);
    }

    #[test]
    fn a_connector_the_caller_cannot_read_is_denied_indistinguishably() {
        // D3: the same refusal an absent connector gets — no existence oracle.
        let st = good_state();
        refused(&st, &bob(), &req(), EGRESS_DENIED);
    }

    #[test]
    fn a_connector_with_no_policy_of_its_own_is_ungoverned() {
        let st = state_with_connector(&[("$policy", "")]);
        refused(&st, &alice(), &req(), EGRESS_CONNECTOR_UNGOVERNED);
    }

    #[test]
    fn a_connector_governed_only_by_an_inherited_anchor_is_ungoverned() {
        // A marked governing anchor above it makes the object readable, but an
        // inherited `read` is never a use-grant (D1 rule 2 / D3).
        let anchor: BTreeMap<String, String> = [
            ("$owner".to_string(), "alice".to_string()),
            (
                "$policy".to_string(),
                r#"{"read":["public"],"write":["owner"],"delete":["owner"],"inherit":true}"#
                    .to_string(),
            ),
        ]
        .into_iter()
        .collect();
        let st = state_with(&[("ws/1", anchor), (CONN, connector(&[("$policy", "")]))]);
        refused(&st, &alice(), &req(), EGRESS_CONNECTOR_UNGOVERNED);
    }

    #[test]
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

    #[test]
    fn a_connector_policy_with_a_bare_string_owner_is_ungoverned() {
        // A3: `write` MUST be a JSON array of exactly one element, the string
        // "owner". `ObjectPolicyRecord` has no string-or-vec shim — a bare
        // string does not parse and the record falls back to read:[public], so
        // accepting it would admit an ungoverned connector.
        let st = state_with_connector(&[(
            "$policy",
            r#"{"read":["owner"],"write":"owner","delete":"owner"}"#,
        )]);
        refused(&st, &alice(), &req(), EGRESS_CONNECTOR_UNGOVERNED);
    }

    #[test]
    fn a_connector_policy_omitting_write_and_delete_is_ungoverned() {
        // Deliberate: the host default is already owner-only, but D1 rule 3
        // requires the lists to be WRITTEN — a capability's governance must be
        // a list someone wrote, not a default someone inherited.
        let st = state_with_connector(&[("$policy", r#"{"read":["owner"]}"#)]);
        refused(&st, &alice(), &req(), EGRESS_CONNECTOR_UNGOVERNED);
    }

    #[test]
    fn a_connector_policy_with_no_explicit_read_list_is_denied() {
        // D3: the use-grant is the connector's own EXPLICIT `read` list. An
        // omitted dimension resolves to the host default (public) — which is
        // not a list anyone wrote, so it grants nobody this capability.
        let st = state_with_connector(&[(
            "$policy",
            r#"{"read":[],"write":["owner"],"delete":["owner"]}"#,
        )]);
        refused(&st, &alice(), &req(), EGRESS_DENIED);
    }

    #[test]
    fn an_explicitly_granted_reader_may_call_through_the_connector() {
        // The other half of the inheritance rule: named in the connector's OWN
        // read list, bob is admitted and reaches the send seam.
        let st = state_with_connector(&[(
            "$policy",
            r#"{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}"#,
        )]);
        match dispatch(&st, &cfg(), &bob(), &req()) {
            Err(e) => assert_eq!(e.code, EGRESS_NOT_IMPLEMENTED, "{e}"),
            Ok(_) => panic!("nothing may succeed before the send lands"),
        }
    }

    // ---- D1: the connector record -----------------------------------------

    #[test]
    fn a_malformed_destination_is_refused() {
        for destination in [
            "",                                                              // absent
            "not json",                                                      // unparseable
            r#"{"port":"443","tls":"required"}"#,                            // no host
            r#"{"host":"api.example.com","tls":"required"}"#,                // no port
            r#"{"host":"api.example.com","port":"443"}"#,                    // no tls
            r#"{"host":"api.example.com","port":"443","tls":"optional"}"#,   // tls not required
            r#"{"host":"api.example.com","port":"0","tls":"required"}"#,     // port range
            r#"{"host":"api.example.com","port":"70000","tls":"required"}"#, // port range
            r#"{"host":"api.example.com","port":"https","tls":"required"}"#, // port not decimal
            r#"{"host":"https://api.example.com","port":"443","tls":"required"}"#, // a scheme
            r#"{"host":"api.example.com:443","port":"443","tls":"required"}"#, // host carries a port
            r#"{"host":"","port":"443","tls":"required"}"#,                  // empty host
            r#"{"host":"api..example.com","port":"443","tls":"required"}"#,  // empty label
            r#"{"host":"-api.example.com","port":"443","tls":"required"}"#,  // leading hyphen
        ] {
            let st = state_with_connector(&[("destination", destination)]);
            refused(&st, &alice(), &req(), EGRESS_CONNECTOR_INVALID);
        }
    }

    #[test]
    fn an_ip_literal_destination_is_refused() {
        // v1: the operator allowlist is the ONLY place an address is spelled.
        for host in ["203.0.113.7", "::1", "[2001:db8::1]", "169.254.169.254"] {
            let d = format!(r#"{{"host":"{host}","port":"443","tls":"required"}}"#);
            let st = state_with_connector(&[("destination", &d)]);
            refused(&st, &alice(), &req(), EGRESS_CONNECTOR_INVALID);
        }
    }

    #[test]
    fn a_typed_connector_is_refused_until_adr_0095_lands() {
        for kind in ["llm", "Http", "smtp"] {
            let st = state_with_connector(&[("kind", kind)]);
            refused(&st, &alice(), &req(), CONNECTOR_TYPED_NOT_HTTP);
        }
        // `kind: "http"` is the untyped connector spelled explicitly.
        let st = state_with_connector(&[("kind", "http")]);
        match dispatch(&st, &cfg(), &alice(), &req()) {
            Err(e) => assert_eq!(e.code, EGRESS_NOT_IMPLEMENTED, "{e}"),
            Ok(_) => panic!("nothing may succeed before the send lands"),
        }
    }

    #[test]
    fn secret_refs_without_splice_is_refused() {
        let st = state_with_connector(&[("secretRefs", r#"["ws/1/secrets/key"]"#)]);
        refused(&st, &alice(), &req(), EGRESS_CONNECTOR_INVALID);
    }

    #[test]
    fn splice_without_secret_refs_is_refused() {
        let st = state_with_connector(&[(
            "splice",
            r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#,
        )]);
        refused(&st, &alice(), &req(), EGRESS_CONNECTOR_INVALID);
    }

    #[test]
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

    #[test]
    fn a_well_formed_credentialed_connector_reaches_the_send_seam() {
        let st = state_with_connector(&[
            ("secretRefs", r#"["ws/1/secrets/key"]"#),
            (
                "splice",
                r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"},"body":{"/auth/token":"${secret:ws/1/secrets/key}"}}"#,
            ),
            ("pathPrefixes", r#"["/v1"]"#),
            (
                "limits",
                r#"{"maxRequestBytes":"512","maxResponseBytes":"4096","timeoutMs":"2500"}"#,
            ),
        ]);
        match dispatch(&st, &cfg(), &alice(), &req()) {
            Err(e) => assert_eq!(e.code, EGRESS_NOT_IMPLEMENTED, "{e}"),
            Ok(_) => panic!("nothing may succeed before the send lands"),
        }
    }

    // ---- D6: the in-flight bound ------------------------------------------

    #[test]
    fn in_flight_exhaustion_refuses_rather_than_queueing() {
        let st = good_state();
        let mut cfg = cfg();
        cfg.inflight = tokio::sync::Semaphore::new(1);
        let held = cfg.try_acquire_slot().expect("the only slot");
        refused_with(&st, &cfg, &alice(), &req(), EGRESS_BUSY);
        drop(held);
        // Released: the next call gets through to the seam again.
        match dispatch(&st, &cfg, &alice(), &req()) {
            Err(e) => assert_eq!(e.code, EGRESS_NOT_IMPLEMENTED, "{e}"),
            Ok(_) => panic!("nothing may succeed before the send lands"),
        }
    }

    // ---- the taxonomy and the surface's shape ------------------------------

    #[test]
    fn every_code_maps_to_the_status_the_adr_gives_it() {
        for (code, status) in [
            (EGRESS_DENIED, 403),
            (EGRESS_CONNECTOR_INVALID, 422),
            (EGRESS_CONNECTOR_UNGOVERNED, 403),
            (EGRESS_NOT_ALLOWED, 403),
            (PLACEHOLDER_IN_CALLER_DATA, 403),
            (EGRESS_BUSY, 429),
            (EGRESS_METHOD_REFUSED, 422),
            (CONNECTOR_TYPED_NOT_HTTP, 422),
            (EGRESS_NOT_IMPLEMENTED, 501),
            (EGRESS_UNAVAILABLE_IN_WORKER, 503),
            (EgressError::UNAVAILABLE, 404),
        ] {
            assert_eq!(
                EgressError::new(code, "x").status(),
                status,
                "{code} maps to the wrong status"
            );
        }
    }

    #[test]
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

    #[test]
    fn mediated_call_takes_no_principal_parameter() {
        // A1, pinned at COMPILE time: this ascription stops compiling the moment
        // `mediated_call` grows a principal — or any second — parameter.
        let _pin: fn(
            &crate::RouteContext,
            MediatedRequest,
        ) -> Option<Result<MediatedResponse, EgressError>> = crate::RouteContext::mediated_call;
    }
}
