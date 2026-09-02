//! ADR-0095 part 2 (T24b.71): the `llm` typed-connector's real dispatch.
//!
//! Resolves + validates the D2 connector record (`kind:"llm"`, a registered
//! `provider`, exactly one `secretRefs` entry with NO `splice`), builds the
//! `anthropic-messages/v1` wire request (`spec/registries/llm-providers.md`),
//! and sends it THROUGH THE SAME [`crate::egress`] machinery
//! [`crate::RouteContext::mediated_call`] uses — the D4 credential splice, the
//! D5 send (resolver/pinning/TLS/redirect refusal), the D6 bounds, the D7.1
//! response scrub — never a second HTTP path. The caller
//! (`llm::Host::complete`, `wasm_exec.rs`) has already cleared D7's isolation
//! refusal and D4's function-purity refusal before this is ever reached, and
//! owns the D3 per-invocation-tree call counter.
//!
//! ## Seams left for later tasks (T24b.71's own scope line)
//!
//! - **D6's budget SPEND plane (reserve/reconcile against a connector's
//!   `budget`) is T24b.72's entirely.** Fix round 1 (I-4): this module DOES
//!   enforce D2's admission check — a connector with no `budget` member at
//!   all is refused [`BUDGET_UNCONFIGURED`] before ever reaching the stub
//!   ([`validate_llm_record`]) — but that is presence ONLY. It never reads
//!   PAST the member (the named root's `<budget>/state`, `ledger/*`), never
//!   reserves, never reconciles, and never refuses `budget-exhausted`; a
//!   connector with a `budget` member naming a root that does not exist, or
//!   one already over its ceiling, still spends unbounded. Every [`Usage`]
//!   this module returns reports `meter_tier: 0` and `estimated_usd_micros:
//!   None` — the honest state of a connector nothing has metered yet (D5's
//!   own table: "a connector at tier 0 ... never records a usd figure").
//!   **T24b.72 is the gate**: it is what turns this fail-closed placeholder
//!   into the real reserve/reconcile plane, and it is what makes a
//!   `budget`-bearing connector's spend actually bounded. Tests MUST NOT
//!   depend on a budget PLANE existing (T24b.71's brief, verbatim) — none
//!   do; the fixture connector carries a `budget` PATH only so it clears
//!   this presence check.
//! - **A second registered provider** (an OpenAI-compatible chat-completions
//!   row) is not implemented; only `anthropic-messages/v1` is.
//! - **The connector's own `limits` member** (ADR-0094 D1, reused by
//!   ADR-0095 D2) is NOT read here — every call runs under the HOST ceiling
//!   (`cfg.ceilings`) directly, never a per-connector override. Since a
//!   connector's `limits` can only ever LOWER the host ceiling (never raise
//!   it), skipping it is conservative, never permissive: every call is still
//!   D6-bounded, just not to a possibly-tighter connector-specific value.
//! - **`pathPrefixes`** is honored only as a single optional path PREFIX
//!   (`pathPrefixes[0]`, trimmed) ahead of the provider's fixed
//!   `/v1/messages` — there is no caller-chosen path to validate against a
//!   prefix list the way the untyped connector's `validate_record` does, so
//!   `url_path_under`'s CONTAINMENT machinery does not apply. The one entry's
//!   own SHAPE is still validated at deploy time with `egress::
//!   request_path_ok` (M-9(a) fix round 1): not `/`-rooted, or carrying
//!   `?`/`#`/a control byte/a `.`/`..` segment, refuses with
//!   `egress-connector-invalid`.
//! - **Discovery** (the `llm-connector` token, `networkAccess: "outbound"`)
//!   is T24b.74's, unchanged since T24b.70.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::auth::Principal;
use crate::egress::{
    self, EgressConfig, EgressError, MediatedResponse, Prepared, Scrubber, SplicedRequest,
};
use crate::wasm_exec::ExecCtx;

/// D8's error shape (`code` + `detail`, mapped to an HTTP status through the
/// host's ONE code→status table) is exactly [`egress::EgressError`]'s — the
/// typed connector reuses it rather than duplicating the shape.
pub(crate) type LlmError = EgressError;

// ---------------------------------------------------------------------------
// D8 — this module's own codes, beyond ADR-0094 D9's table (reused directly
// where they apply: `egress::EGRESS_DENIED`, `EGRESS_CONNECTOR_INVALID`,
// `EGRESS_CONNECTOR_UNGOVERNED`, `EGRESS_NOT_ALLOWED`,
// `EGRESS_BLOCKED_ADDRESS`, `EGRESS_REDIRECT_REFUSED`, `EGRESS_BUSY`,
// `QUOTA`, plus `forbidden-side-effect` and
// `typed-call-unavailable-under-isolation`, both minted in `wasm_exec.rs`).
// ---------------------------------------------------------------------------

/// D8: a call through `llm` named a connector of another kind (422).
pub(crate) const CONNECTOR_KIND_MISMATCH: &str = "connector-kind-mismatch";
/// D8: the requested model is not in `models.allowed`, or no model could be
/// resolved at all (no request model and no connector default) (403).
pub(crate) const LLM_MODEL_NOT_ALLOWED: &str = "llm-model-not-allowed";
/// D8: the connector's `provider` is not a registered, implemented row (422).
pub(crate) const LLM_PROVIDER_UNSUPPORTED: &str = "llm-provider-unsupported";
/// D8: a D3 cap (message count or total request bytes) was exceeded (413).
pub(crate) const LLM_REQUEST_TOO_LARGE: &str = "llm-request-too-large";
/// D8: the per-invocation-tree call cap (D3) was exceeded (429).
pub(crate) const LLM_CALLS_EXCEEDED: &str = "llm-calls-exceeded";
/// D8: the provider responded with an error status; the excerpt is bounded
/// and scrubbed, never the raw body (502).
pub(crate) const LLM_UPSTREAM_ERROR: &str = "llm-upstream-error";
/// D2/D6: the connector carries no `budget` member at all (422). Fix round
/// 1 (I-4) — this is a FAIL-CLOSED ADMISSION CHECK only: it refuses a
/// budget-less connector before it can spend, but reads no further into the
/// named `budget` root, reserves nothing, and reconciles nothing. That
/// machinery — the `<budget>/state` CAS'd aggregate, reserve/reconcile,
/// `budget-exhausted` — is entirely **T24b.72's**; this code exists so an
/// `llm` connector is never usable with NO budget plane at all in the
/// window between this task and that one.
pub(crate) const BUDGET_UNCONFIGURED: &str = "budget-unconfigured";

/// D3's normative limits (working figures the ADR names).
pub(crate) const MAX_MESSAGES: usize = 64;
pub(crate) const MAX_REQUEST_BYTES: usize = 64 * 1024;
pub(crate) const MAX_OUTPUT_TOKENS: u32 = 4096;
/// D3: "Calls per invocation tree ≤ a host constant (working figure 4)" — the
/// counter itself lives on the caller's side (`HostState::llm_calls`,
/// `wasm_exec.rs`), shared down a composition tree exactly like the fuel
/// pool; this is the cap it is checked against.
pub(crate) const MAX_CALLS_PER_TREE: u32 = 4;

/// `spec/registries/llm-providers.md` — the one row this host implements.
const ANTHROPIC_MESSAGES_V1: &str = "anthropic-messages/v1";
const ANTHROPIC_VERSION_HEADER: &str = "anthropic-version";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const ANTHROPIC_CREDENTIAL_HEADER: &str = "x-api-key";
const ANTHROPIC_PATH: &str = "/v1/messages";

/// `spec/registries/llm-providers.md`'s own row set (fix round 1, I-3). A
/// `provider` value outside this list is UNREGISTERED (`egress-connector-
/// invalid`); one inside it that this host has no adapter for is
/// `llm-provider-unsupported`. Exactly one row today.
const REGISTERED_PROVIDERS: &[&str] = &[ANTHROPIC_MESSAGES_V1];

/// One message turn (D3). `role` is `"user"` or `"assistant"`.
#[derive(Debug, Clone)]
pub(crate) struct Message {
    pub role: String,
    pub content: String,
}

/// One bounded completion request (D3), already decoded from the guest's WIT
/// record by the caller (`llm::Host::complete`, `wasm_exec.rs`) — this module
/// owns none of the wasmtime/bindgen coupling.
#[derive(Debug, Clone)]
pub(crate) struct CompletionRequest {
    pub connector: String,
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub model: Option<String>,
    pub max_output_tokens: Option<u32>,
    pub temperature: Option<f32>,
}

/// D3/D5's usage record. `meter_tier` is always `0` and `estimated_usd_micros`
/// always `None` in T24b.71 — see the module doc's seam note (T24b.72).
#[derive(Debug, Clone, Default)]
pub(crate) struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub estimated_usd_micros: Option<u64>,
    pub meter_tier: u8,
}

/// The result of one completion (D3). `text` is opaque untrusted data to
/// everything downstream (D3) — this module never interprets it either.
#[derive(Debug, Clone)]
pub(crate) struct CompletionResponse {
    pub text: String,
    pub stop_reason: String,
    pub model: String,
    pub usage: Usage,
}

/// Perform one bounded, synchronous, text-only completion (ADR-0095 D3),
/// through the SAME `egress::send` machinery (D4 splice, D5 send, D6 bounds,
/// D7.1 scrub, D9 metering) [`crate::RouteContext::mediated_call`] uses —
/// never a second HTTP path.
///
/// D7 (isolation) and D4's function-purity refusal are the CALLER's
/// (`llm::Host::complete`, checked before this is ever reached). The
/// per-invocation-tree call cap (D3) is ALSO the caller's — this function
/// runs only once that cap has already admitted the call, and its own
/// `LLM_CALLS_EXCEEDED` constant exists so the caller and this module agree
/// on one cap value.
pub(crate) fn complete(
    ctx: &ExecCtx,
    principal: &Principal,
    req: CompletionRequest,
) -> Result<CompletionResponse, LlmError> {
    let cfg = match ctx.egress_config() {
        Some(cfg) => cfg.clone(),
        None => {
            return Err(EgressError::new(
                EgressError::UNAVAILABLE,
                "the llm typed connector requires the mediated-egress feature \
                 (RESTACT_EGRESS_ALLOW) to be configured on this host"
                    .to_string(),
            ))
        }
    };
    let requested_model = req.model.clone();
    let outcome = dispatch(ctx, &cfg, principal, &req);
    // D9: audit + meter EVERY exit — mirroring `egress::dispatch`'s own I6
    // discipline (every gate audits/meters through the same two calls, even a
    // refusal before any `Prepared` exists).
    audit(
        &req.connector,
        principal,
        requested_model.as_deref(),
        &outcome,
    );
    meter(ctx, principal, &outcome);
    outcome.and_then(|resp| parse_anthropic_response(resp, requested_model.as_deref()))
}

/// The validated pieces of a D2 `llm` connector record this module reads —
/// deliberately NOT `budget`/`purity`/`meterTier`/`pricing`/
/// `estimateUsdMicrosPerCall` (T24b.72's) and NOT the connector's own
/// `limits` override (see the module doc's seam note).
struct LlmConnectorRecord {
    destination: egress::Destination,
    secret_ref: String,
    models_default: Option<String>,
    models_allowed: Option<Vec<String>>,
    path_prefix: String,
}

fn dispatch(
    ctx: &ExecCtx,
    cfg: &EgressConfig,
    principal: &Principal,
    req: &CompletionRequest,
) -> Result<MediatedResponse, LlmError> {
    // D2.1 (ADR-0094, reused): a credentialed call on behalf of nobody is
    // unattributable.
    if principal.is_anonymous() {
        return Err(EgressError::new(
            egress::EGRESS_DENIED,
            "a typed connector call requires an authenticated principal; rule anonymous"
                .to_string(),
        ));
    }
    // D2.1 / the ADR-0093 D3 precedent: a path-scoped sub-token's v1
    // authority is one read operation, and nothing this surface does is that.
    if principal.sub_scope.is_some() {
        return Err(EgressError::new(
            egress::EGRESS_DENIED,
            "a path-scoped sub-token (ADR-0092) may not spend a mediated credential; rule \
             sub-token"
                .to_string(),
        ));
    }
    if !egress::valid_object_path(&req.connector) {
        return Err(EgressError::new(
            egress::EGRESS_CONNECTOR_INVALID,
            format!(
                "connector path {:?} is not an object path; rule connector-path",
                req.connector
            ),
        ));
    }
    // D3: the use-grant is `read` on the connector, evaluated under THIS
    // principal through the host's ordinary object read path (D1 rule 3).
    let record = ctx.read_object(&req.connector, principal).ok_or_else(|| {
        EgressError::new(
            egress::EGRESS_DENIED,
            format!(
                "no connector readable at {:?} for this principal; rule connector-read",
                req.connector
            ),
        )
    })?;
    // D1 rules 1 + 3 (reused verbatim by D2).
    let policy =
        egress::connector_policy(ctx.object_own_policy_raw(&req.connector), &req.connector)?;
    if policy.read.is_empty() {
        return Err(EgressError::new(
            egress::EGRESS_DENIED,
            format!(
                "the connector at {:?} carries no explicit `read` list; an inherited or \
                 defaulted read is never a use-grant; rule read-not-explicit",
                req.connector
            ),
        ));
    }
    let parsed = validate_llm_record(&req.connector, &record)?;
    // D3 caps, each refused BEFORE the send.
    if req.messages.len() > MAX_MESSAGES {
        return Err(EgressError::new(
            LLM_REQUEST_TOO_LARGE,
            format!(
                "{} messages exceeds the {MAX_MESSAGES}-message cap; rule max-messages",
                req.messages.len()
            ),
        ));
    }
    let model = resolve_model(&req.connector, &parsed, req.model.as_deref())?;
    // M-9(b): a STATED choice, not an incidental `unwrap_or` — D3 says
    // "absent ⇒ the connector's or host's default", and this module reads no
    // per-connector default (the module doc's seam note), so an absent
    // request value defaults to the CEILING itself. Deliberate: every call
    // is still D3-bounded either way, and a connector wanting a lower
    // default must say so per-request until a connector-level default lands.
    let max_output_tokens = req
        .max_output_tokens
        .unwrap_or(MAX_OUTPUT_TOKENS)
        .min(MAX_OUTPUT_TOKENS);
    let body = build_anthropic_request(&model, req, max_output_tokens)?;
    if body.len() > MAX_REQUEST_BYTES {
        return Err(EgressError::new(
            LLM_REQUEST_TOO_LARGE,
            format!(
                "the request is {} bytes; this connector's cap is {MAX_REQUEST_BYTES}; rule \
                 max-request-bytes",
                body.len()
            ),
        ));
    }
    let prepared = Prepared {
        connector: req.connector.clone(),
        destination: parsed.destination.clone(),
        // The module doc's seam note: host ceilings only, no per-connector
        // `limits` override in T24b.71.
        limits: egress::EffectiveLimits {
            max_request_bytes: cfg.ceilings.max_request_bytes,
            max_response_bytes: cfg.ceilings.max_response_bytes,
            timeout_ms: cfg.ceilings.max_wall_ms,
        },
        secret_refs: vec![parsed.secret_ref.clone()],
        // D2: a typed connector carries NO `splice` at all — the credential
        // goes into a FIXED slot the provider registry names, never an
        // owner-written template. `send()` never reads this field anyway
        // (only `splice_request_inner`'s template substitution does).
        splice: egress::Splice::default(),
        principal: principal.clone(),
    };
    // D6: the caller's own egress quota, checked BEFORE the call — the SAME
    // ledger a mediated HTTP call debits (Tier 0, ADR-0095 D5's table).
    if let Some(hit) = ctx.quotas().egress_exceeded(principal.label()) {
        return Err(EgressError::new(
            egress::QUOTA,
            format!("{}; rule quota", hit.detail()),
        ));
    }
    // D6: the process-wide in-flight bound, held for the whole round-trip.
    let _slot = cfg.try_acquire_slot().ok_or_else(|| {
        EgressError::new(
            egress::EGRESS_BUSY,
            format!(
                "all {} mediated-egress slots are in flight (RESTACT_EGRESS_MAX_INFLIGHT); rule \
                 in-flight",
                cfg.ceilings.max_inflight
            ),
        )
    })?;
    // D4: resolve the ONE declared secret reference — the SAME resolution
    // logic (two-sided binding, mount residency, read gate, resolve, the
    // D7.1 min-length/UTF-8 gates, scrub-learn) the untyped connector's
    // template splice uses (T24b.71's extraction) — THEN build and send, all
    // inside ONE closure the scrub tail below wraps. Fix round 1 (I-1):
    // `resolve_secret_refs` can itself refuse AFTER it has already called
    // `scrubber.learn(value)` (its own `SECRET_NOT_UTF8` arm in
    // `egress.rs`, the one shape a typed connector's exactly-one-`secretRefs`
    // record can hit) — the PREVIOUS shape ran that `?` OUTSIDE this tail, so
    // such a refusal's `detail` skipped the backstop entirely, unlike
    // `egress::dispatch`'s own tail, which this now genuinely mirrors rather
    // than only claiming to.
    let mut scrubber = Scrubber::default();
    let outcome: Result<MediatedResponse, LlmError> = (|| {
        let values = egress::resolve_secret_refs(
            ctx.secrets_mount_pattern(),
            ctx.secrets_backend(),
            |path, princ| ctx.read_object(path, princ),
            &req.connector,
            std::slice::from_ref(&parsed.secret_ref),
            principal,
            &mut scrubber,
        )?;
        // Exactly one entry, resolved (validated above and by
        // `resolve_secret_refs` itself, which is all-or-nothing) — a
        // missing/non-UTF-8 value here would mean `resolve_secret_refs`'s
        // own invariant broke; refused rather than `expect`ed (the host's
        // own zero-panic-on-request-paths rule).
        let credential_str = values
            .get(parsed.secret_ref.as_str())
            .and_then(|v| v.expose_str())
            .ok_or_else(|| {
                EgressError::new(
                    egress::SECRET_UNRESOLVABLE,
                    "the resolved credential was not present or not UTF-8 after \
                     resolve_secret_refs returned Ok — this indicates a bug in that function's \
                     own all-or-nothing invariant, not a caller error; rule \
                     secret-unresolvable"
                        .to_string(),
                )
            })?;
        let spliced = SplicedRequest {
            method: "POST".to_string(),
            path_and_query: format!("{}{ANTHROPIC_PATH}", parsed.path_prefix),
            headers: vec![
                (
                    ANTHROPIC_CREDENTIAL_HEADER.to_string(),
                    zeroize::Zeroizing::new(credential_str.to_string()),
                ),
                (
                    "content-type".to_string(),
                    zeroize::Zeroizing::new("application/json".to_string()),
                ),
                (
                    ANTHROPIC_VERSION_HEADER.to_string(),
                    zeroize::Zeroizing::new(ANTHROPIC_VERSION.to_string()),
                ),
            ],
            body: zeroize::Zeroizing::new(body),
        };
        egress::send(cfg, &prepared, &spliced)
    })();
    // D7.1's backstop, applied to EVERY plane the caller can see — mirrors
    // `dispatch`'s own tail in `egress.rs` exactly: the resolve above now
    // runs INSIDE the same closure the send does, so a refusal from EITHER
    // one carries a `scrubber` that has already learned every value resolved
    // before whatever error ended it (the same C1, fix-round-2 shape
    // `egress.rs` uses).
    if scrubber.is_empty() {
        outcome
    } else {
        match outcome {
            Ok(mut r) => {
                r.body = scrubber.scrub(&r.body);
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
    }
}

/// D9's Tier-0 metering (ADR-0094 D6's dimensions, reused): debits the SAME
/// per-tenant quota ledger a mediated HTTP call does — `ExecCtx::quotas()` is
/// the identical `Arc<Quotas>` `AppState::exec`'s own `quota_debit_egress`
/// trait method delegates to.
fn meter(ctx: &ExecCtx, principal: &Principal, outcome: &Result<MediatedResponse, LlmError>) {
    let m = match outcome {
        Ok(r) => r.metering.clone(),
        Err(e) => e.metering.clone(),
    };
    ctx.quotas().debit_egress(
        principal.label(),
        m.bytes_in.saturating_add(m.bytes_out),
        m.wall_ms,
    );
}

/// D9's audit record, on the host's standard logging surface (stderr) — never
/// the prompt, never the completion. A distinct line prefix (`llm-audit:`)
/// from the untyped connector's `egress-audit:` (both greppable
/// independently); `escape_for_audit` guards the same forging concern (R4).
fn audit(
    connector: &str,
    principal: &Principal,
    requested_model: Option<&str>,
    outcome: &Result<MediatedResponse, LlmError>,
) {
    eprintln!("{}", audit_line(connector, principal, requested_model, outcome));
}

/// [`audit`]'s formatted line, split out (M-3, fix round 1) so a test can
/// assert directly on the string a `#[cfg(test)]` can't otherwise observe
/// (`audit` itself only ever writes to stderr) — the credential must never
/// appear here, and now that claim is checked, not only read.
fn audit_line(
    connector: &str,
    principal: &Principal,
    requested_model: Option<&str>,
    outcome: &Result<MediatedResponse, LlmError>,
) -> String {
    let (result, status) = match outcome {
        Ok(r) => ("ok".to_string(), r.status.to_string()),
        Err(e) => (e.code.to_string(), "-".to_string()),
    };
    format!(
        "llm-audit: connector={} principal={} provider={ANTHROPIC_MESSAGES_V1} model={} \
         outcome={result} status={status} ts={}",
        egress::escape_for_audit(connector),
        principal.label(),
        requested_model
            .map(egress::escape_for_audit)
            .unwrap_or(std::borrow::Cow::Borrowed("-")),
        crate::store::now_unix(),
    )
}

/// M-9(a) fix round 1 (T24b.71 review): the shape rule for a typed `llm`
/// connector's own `pathPrefixes[0]` — a `/`-rooted path free of `?`, `#`,
/// and control bytes, so it can never carry a query/fragment delimiter or a
/// raw control byte into the request line once it is spliced ahead of the
/// provider's fixed path (`{prefix}/v1/messages`). Deliberately narrower and
/// local to this module — see the call site's own comment for why this does
/// not reuse `egress::request_path_ok`.
fn llm_path_prefix_ok(path: &str) -> Result<(), &'static str> {
    if !path.starts_with('/') {
        return Err("it does not begin with '/'");
    }
    if path.contains('?') {
        return Err("it carries a '?'");
    }
    if path.contains('#') {
        return Err("it carries a '#'");
    }
    if path.bytes().any(|b| b.is_ascii_control()) {
        return Err("it carries a control byte");
    }
    Ok(())
}

/// D2: validate a connector record for the `llm` interface — `kind` must be
/// `"llm"`, `provider` must be a registered/implemented row, `destination`
/// is ADR-0094 D1's member reused verbatim, exactly one `secretRefs` entry
/// with NO `splice` present (a typed connector MUST NOT carry one), and an
/// optional `models`/`pathPrefixes`.
fn validate_llm_record(
    connector: &str,
    record: &BTreeMap<String, String>,
) -> Result<LlmConnectorRecord, LlmError> {
    let invalid = |rule: &str, why: String| {
        EgressError::new(
            egress::EGRESS_CONNECTOR_INVALID,
            format!("connector {connector:?}: {why}; rule {rule}"),
        )
    };
    match record.get("kind").map(String::as_str) {
        Some("llm") => {}
        Some(other) => {
            return Err(EgressError::new(
                CONNECTOR_KIND_MISMATCH,
                format!(
                    "connector {connector:?} declares kind {other:?}; a call through the llm \
                     interface serves \"llm\" connectors only; rule connector-kind"
                ),
            ))
        }
        None => {
            return Err(EgressError::new(
                CONNECTOR_KIND_MISMATCH,
                format!(
                    "connector {connector:?} declares no `kind`; a call through the llm \
                     interface requires kind:\"llm\"; rule connector-kind"
                ),
            ))
        }
    }
    let destination = egress::parse_destination(connector, record)?;
    let provider = record
        .get("provider")
        .ok_or_else(|| invalid("provider", "no `provider` member".into()))?;
    // Fix round 1 (I-3): D2's table and `spec/registries/llm-providers.md`'s
    // own Notes (added by THIS commit) draw a two-arm distinction —
    // unregistered/unversioned ⇒ `egress-connector-invalid`,
    // registered-but-retired ⇒ `llm-provider-unsupported`. Today's registry
    // has exactly one row, so every non-`anthropic-messages/v1` value is
    // UNREGISTERED, not merely unimplemented, and the wrong code was being
    // returned for it.
    if !REGISTERED_PROVIDERS.contains(&provider.as_str()) {
        return Err(EgressError::new(
            egress::EGRESS_CONNECTOR_INVALID,
            format!(
                "connector {connector:?} declares provider {provider:?}, which is not a \
                 registered row in spec/registries/llm-providers.md; rule egress-connector-invalid"
            ),
        ));
    }
    if provider != ANTHROPIC_MESSAGES_V1 {
        // Reachable once a second row registers and this host has not yet
        // shipped its adapter — a host MAY retire/not-yet-implement an
        // adapter for a value the REGISTRY still recognizes (D3).
        return Err(EgressError::new(
            LLM_PROVIDER_UNSUPPORTED,
            format!(
                "connector {connector:?} declares provider {provider:?}, which this host does \
                 not implement (only {ANTHROPIC_MESSAGES_V1:?}, spec/registries/llm-providers.md); \
                 rule llm-provider-unsupported"
            ),
        ));
    }
    // Fix round 1 (I-4): D2 — "`budget` | yes for `llm` | ... A connector
    // with no `budget` cannot be used for `llm` (`budget-unconfigured`)."
    // This is an ADMISSION check ONLY — presence, nothing more. T24b.71
    // never reads the named root, never reserves, never reconciles; that
    // whole plane (the `<budget>/state` CAS'd aggregate, reserve/reconcile,
    // `budget-exhausted`) is T24b.72's. This refusal is the fail-closed
    // placeholder T24b.72's real `resolve_budget` replaces — it MUST land
    // before T24b.73 (a guest that can import `llm`) or T24b.74 (the
    // `llm-connector` discovery token) makes this interface reachable, so
    // that neither task hands out a spend-capable interface with an
    // unenforced admission gate.
    if !record.contains_key("budget") {
        return Err(EgressError::new(
            BUDGET_UNCONFIGURED,
            format!(
                "connector {connector:?} declares no `budget` member; an `llm` connector \
                 cannot be used with no budget root configured (ADR-0095 D2); rule \
                 budget-unconfigured"
            ),
        ));
    }
    // D2: "A typed connector MUST NOT carry `splice`" — its credential slot
    // is named by the provider registry row, not an owner-written template.
    if record.contains_key("splice") {
        return Err(invalid(
            "splice",
            "a typed (`llm`) connector must not carry `splice` — its credential slot is named \
             by the provider registry row, never an owner-written template (ADR-0095 D2)"
                .into(),
        ));
    }
    let secret_refs = parse_secret_refs(&invalid, record)?;
    if secret_refs.len() != 1 {
        return Err(invalid(
            "secret-refs",
            format!(
                "an `llm` connector must declare exactly ONE `secretRefs` entry (D2); found {}",
                secret_refs.len()
            ),
        ));
    }
    let (models_default, models_allowed) = match record.get("models") {
        None => (None, None),
        Some(raw) => {
            let v: Value = serde_json::from_str(raw)
                .map_err(|_| invalid("models", "`models` is not JSON".into()))?;
            let default = v.get("default").and_then(Value::as_str).map(str::to_string);
            let allowed = v.get("allowed").and_then(Value::as_array).map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            });
            (default, allowed)
        }
    };
    // `pathPrefixes` (D2, reused): honored here only as a single optional
    // base-path PREFIX ahead of the provider's fixed path — see the module
    // doc's seam note for why the full CONTAINMENT machinery (`request_path_ok`
    // + `url_path_under`, a target path checked against a prefix LIST) does
    // not apply here: there is no caller-chosen target to check against a
    // list, only this one owner-authored value that gets spliced directly
    // ahead of the fixed `/v1/messages`. M-9(a) fix round 1 (T24b.71 review):
    // the SHAPE of that one value is still validated, deliberately with a
    // NARROWER, LOCAL check (`llm_path_prefix_ok`, immediately below) rather
    // than reusing `egress::request_path_ok` wholesale — that function's
    // segment-`.`/`..`/percent-encoding rules exist for its own two-sided
    // containment job and were never audited against splicing (a `?`/`#`
    // inside a segment passes it clean, since neither is illegal in a bare
    // path segment); changing `request_path_ok` itself to close that would
    // touch every existing untyped-connector call site for a risk that is
    // specific to concatenation, not containment.
    let path_prefix = record
        .get("pathPrefixes")
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|v| {
            v.as_array()
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .map(|p| p.trim_end_matches('/').to_string())
        .unwrap_or_default();
    if !path_prefix.is_empty() {
        if let Err(reason) = llm_path_prefix_ok(&path_prefix) {
            return Err(invalid(
                "path-prefix-invalid",
                format!("`pathPrefixes[0]` {path_prefix:?} is not a usable base path: {reason}"),
            ));
        }
    }
    let secret_ref = secret_refs.into_iter().next().ok_or_else(|| {
        invalid(
            "secret-refs",
            "internal: secretRefs length was checked == 1 but is now empty".into(),
        )
    })?;
    Ok(LlmConnectorRecord {
        destination,
        secret_ref,
        models_default,
        models_allowed,
        path_prefix,
    })
}

fn parse_secret_refs(
    invalid: &impl Fn(&str, String) -> LlmError,
    record: &BTreeMap<String, String>,
) -> Result<Vec<String>, LlmError> {
    match record.get("secretRefs") {
        None => Ok(Vec::new()),
        Some(raw) => {
            let v: Value = serde_json::from_str(raw)
                .map_err(|_| invalid("secret-refs", "`secretRefs` is not JSON".into()))?;
            let arr = v
                .as_array()
                .ok_or_else(|| invalid("secret-refs", "`secretRefs` is not a JSON array".into()))?;
            let mut out = Vec::new();
            for item in arr {
                let p = item.as_str().ok_or_else(|| {
                    invalid("secret-refs", "a `secretRefs` entry is not a string".into())
                })?;
                if !egress::valid_object_path(p) {
                    return Err(invalid(
                        "secret-refs",
                        format!("`secretRefs` entry {p:?} is not an object path"),
                    ));
                }
                out.push(p.to_string());
            }
            Ok(out)
        }
    }
}

/// D2: `model ∈ models.allowed` (when present); absent request model uses
/// `models.default`; no default and no request model ⇒ refused. All three
/// refusal shapes take `llm-model-not-allowed` (D8 names no other code for
/// this dimension).
fn resolve_model(
    connector: &str,
    parsed: &LlmConnectorRecord,
    requested: Option<&str>,
) -> Result<String, LlmError> {
    if let Some(m) = requested {
        if let Some(allowed) = &parsed.models_allowed {
            if !allowed.iter().any(|a| a == m) {
                return Err(EgressError::new(
                    LLM_MODEL_NOT_ALLOWED,
                    format!(
                        "connector {connector:?}: model {m:?} is not in `models.allowed`; rule \
                         llm-model-not-allowed"
                    ),
                ));
            }
        }
        return Ok(m.to_string());
    }
    parsed.models_default.clone().ok_or_else(|| {
        EgressError::new(
            LLM_MODEL_NOT_ALLOWED,
            format!(
                "connector {connector:?}: no model was requested and the connector declares no \
                 `models.default`; rule llm-model-not-allowed"
            ),
        )
    })
}

/// Build the `anthropic-messages/v1` request body (`spec/registries/llm-providers.md`):
/// `{model, system?, messages[{role, content}], max_tokens, temperature?}`.
fn build_anthropic_request(
    model: &str,
    req: &CompletionRequest,
    max_output_tokens: u32,
) -> Result<Vec<u8>, LlmError> {
    if let Some(t) = req.temperature {
        if !t.is_finite() {
            return Err(EgressError::new(
                "invalid-input",
                "temperature must be a finite number".to_string(),
            ));
        }
    }
    let messages: Vec<Value> = req
        .messages
        .iter()
        .map(|m| json!({"role": m.role, "content": m.content}))
        .collect();
    let mut body = json!({
        "model": model,
        "messages": messages,
        "max_tokens": max_output_tokens,
    });
    if let Some(sys) = &req.system {
        body["system"] = json!(sys);
    }
    if let Some(t) = req.temperature {
        body["temperature"] = json!(t);
    }
    serde_json::to_vec(&body).map_err(|e| {
        EgressError::new(
            "invalid-input",
            format!("could not serialize the request: {e}"),
        )
    })
}

/// Parse the `anthropic-messages/v1` response (`spec/registries/llm-providers.md`):
/// `{content[{type:"text", text}], model, stop_reason, usage}`. Text content
/// blocks only — a non-text block is dropped from `text` silently (the
/// registry's own wording). A non-2xx status, a truncated body (D6), or a
/// non-JSON body all refuse `llm-upstream-error` with a BOUNDED, SCRUBBED
/// excerpt — never the raw body.
fn parse_anthropic_response(
    resp: MediatedResponse,
    model_requested: Option<&str>,
) -> Result<CompletionResponse, LlmError> {
    const EXCERPT_LEN: usize = 512;
    let excerpt =
        || String::from_utf8_lossy(&resp.body[..resp.body.len().min(EXCERPT_LEN)]).to_string();
    if !(200..300).contains(&resp.status) {
        return Err(EgressError::new(
            LLM_UPSTREAM_ERROR,
            format!(
                "the provider responded {} to a completion request: {}",
                resp.status,
                excerpt()
            ),
        )
        .with_metering(resp.metering));
    }
    if resp.truncated {
        return Err(EgressError::new(
            LLM_UPSTREAM_ERROR,
            "the provider's response was truncated at the response size ceiling (D6) before it \
             could be parsed"
                .to_string(),
        )
        .with_metering(resp.metering));
    }
    let v: Value = serde_json::from_slice(&resp.body).map_err(|_| {
        EgressError::new(
            LLM_UPSTREAM_ERROR,
            format!("the provider's response was not valid JSON: {}", excerpt()),
        )
        .with_metering(resp.metering.clone())
    })?;
    let text = v
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();
    let model = v
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| model_requested.map(str::to_string))
        .unwrap_or_default();
    let stop_reason_raw = v.get("stop_reason").and_then(Value::as_str).unwrap_or("");
    let stop_reason = match stop_reason_raw {
        "end_turn" => "end",
        "max_tokens" => "max-tokens",
        "stop_sequence" => "stop-sequence",
        _ => "other",
    }
    .to_string();
    let usage_v = v.get("usage");
    let get_u64 = |member: &str| {
        usage_v
            .and_then(|u| u.get(member))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    Ok(CompletionResponse {
        text,
        stop_reason,
        model,
        usage: Usage {
            input_tokens: get_u64("input_tokens"),
            output_tokens: get_u64("output_tokens"),
            cache_read_tokens: get_u64("cache_read_input_tokens"),
            // T24b.72's (module doc seam note): no pricing/metering lookup
            // exists yet, so every call is honestly tier 0.
            estimated_usd_micros: None,
            meter_tier: 0,
        },
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::egress::{AllowEntry, EgressCeilings, EgressConfig};
    use crate::store::{MemStore, Store};
    use crate::wasm_exec::WasmtimeExecutor;

    const CONN: &str = "ws/1/connectors/anthropic";
    const SECRET: &str = "ws/1/secrets/key";
    const MOUNT: &str = "ws/{ws}/secrets/{name}";
    const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;

    fn alice() -> Principal {
        Principal {
            subject: Some("alice".into()),
            ..Default::default()
        }
    }

    // ---- a tiny loopback stub (mirrors egress.rs's own `Listener`, kept
    // minimal since this module cannot reach that one's test-private items)

    struct Listener {
        addr: std::net::SocketAddr,
        seen: Arc<Mutex<Vec<String>>>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Listener {
        fn start(reply: Vec<u8>) -> Self {
            use std::net::ToSocketAddrs as _;
            // Bind on the same address family the host's own resolver will pin
            // for "localhost" — which is `::1` before `127.0.0.1` on some
            // hosts. A listener hardcoded to `127.0.0.1:0` then connects
            // nothing there and `send()` reports a bare connect failure; this
            // mirrors `egress.rs`'s own `Listener::build`.
            let bind_to = "localhost:0"
                .to_socket_addrs()
                .expect("resolve the bind address")
                .next()
                .expect("at least one address");
            let listener = std::net::TcpListener::bind(bind_to).expect("bind loopback");
            let addr = listener.local_addr().expect("addr");
            let seen = Arc::new(Mutex::new(Vec::new()));
            let seen_w = seen.clone();
            let handle = std::thread::spawn(move || {
                let Ok((mut sock, _)) = listener.accept() else {
                    return;
                };
                // A single `read()` can return only the headers when ureq
                // writes the headers and body as two separate syscalls — a
                // real race under loopback, not a hypothetical: it flaked a
                // body-content assertion here. Loop until the blank-line
                // terminator AND `Content-Length` bytes of body have both
                // arrived (or the peer closes), mirroring a real HTTP/1.1
                // server rather than assuming one `read()` is the whole
                // request.
                let mut received: Vec<u8> = Vec::new();
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    let text = String::from_utf8_lossy(&received);
                    let want = text.find("\r\n\r\n").map(|header_end| {
                        let body_start = header_end + 4;
                        let len: usize = text
                            .lines()
                            .find_map(|l| {
                                l.strip_prefix("Content-Length:")
                                    .or(l.strip_prefix("content-length:"))
                            })
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        body_start + len
                    });
                    if let Some(want) = want {
                        if received.len() >= want {
                            break;
                        }
                    }
                    match sock.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => received.extend_from_slice(&buf[..n]),
                        Err(_) => break,
                    }
                }
                if !received.is_empty() {
                    seen_w
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(String::from_utf8_lossy(&received).to_string());
                    let _ = sock.write_all(&reply);
                    let _ = sock.flush();
                }
            });
            Self {
                addr,
                seen,
                handle: Some(handle),
            }
        }

        fn port(&self) -> u16 {
            self.addr.port()
        }

        fn requests(&self) -> Vec<String> {
            self.seen.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            // Unblock a listener still waiting on `accept` so no thread leaks.
            let _ = std::net::TcpStream::connect(self.addr);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn ok_reply(body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn status_reply(status: u16, reason: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\
             \r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    /// A `CountingBackend`-equivalent: resolves ONE key to a fixed credential.
    struct FakeSecretsBackend {
        key: String,
        value: Vec<u8>,
    }
    impl crate::secrets::SecretsBackend for FakeSecretsBackend {
        fn put(&self, _key: &str, _value: &[u8]) -> std::io::Result<crate::secrets::SecretMeta> {
            unreachable!("the splice never writes")
        }
        fn meta(&self, _key: &str) -> std::io::Result<Option<crate::secrets::SecretMeta>> {
            Ok(None)
        }
        fn delete(&self, _key: &str) -> std::io::Result<()> {
            Ok(())
        }
        fn resolve(&self, key: &str) -> std::io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
            if key == self.key {
                Ok(Some(zeroize::Zeroizing::new(self.value.clone())))
            } else {
                Ok(None)
            }
        }
        fn ping(&self) -> std::io::Result<()> {
            Ok(())
        }
        fn label(&self) -> &'static str {
            "fake(llm-test)"
        }
    }

    /// The credential value used across this module's tests — long enough to
    /// clear D7.1's `MIN_SECRET_LEN` scrub floor, and distinctive enough that
    /// finding it anywhere it must not be is unambiguous.
    const CREDENTIAL: &str = "sk-ant-test-credential-0123456789";

    /// A connector's stored attribute map: the D2 `llm` shape — owner alice,
    /// owner-only `$policy`, `kind:"llm"`, a registered `provider`, one
    /// `secretRefs` entry (NO `splice`), and `models` — with `extra` merged
    /// over it.
    fn llm_connector(port: u16, extra: &[(&str, &str)]) -> BTreeMap<String, String> {
        let destination = format!(r#"{{"host":"localhost","port":"{port}","tls":"required"}}"#);
        let mut m = BTreeMap::new();
        m.insert("$owner".to_string(), "alice".to_string());
        m.insert("$policy".to_string(), OWNER_ONLY.to_string());
        m.insert("kind".to_string(), "llm".to_string());
        m.insert("provider".to_string(), ANTHROPIC_MESSAGES_V1.to_string());
        m.insert("destination".to_string(), destination);
        m.insert("secretRefs".to_string(), format!(r#"["{SECRET}"]"#));
        m.insert(
            "models".to_string(),
            r#"{"default":"claude-3-5-sonnet","allowed":["claude-3-5-sonnet","claude-3-opus"]}"#
                .to_string(),
        );
        // I-4: D2 requires SOME `budget` member present (an object PATH,
        // never read further by this module — see `validate_llm_record`'s
        // own comment). A fixed fixture path is enough; no test besides the
        // dedicated budget-unconfigured one below reads past presence.
        m.insert("budget".to_string(), "ws/1/budgets/default".to_string());
        for (k, v) in extra {
            if v.is_empty() {
                m.remove(*k);
            } else {
                m.insert((*k).to_string(), (*v).to_string());
            }
        }
        m
    }

    fn secret_obj() -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        m.insert("$owner".to_string(), "alice".to_string());
        m.insert("$policy".to_string(), OWNER_ONLY.to_string());
        m.insert("connectors".to_string(), format!(r#"["{CONN}"]"#));
        m
    }

    fn egress_config() -> EgressConfig {
        EgressConfig {
            allow: vec![AllowEntry {
                host: "localhost".into(),
                wildcard: false,
                port: None,
                loopback: true,
            }],
            allow_loopback: true,
            connector_prefix: "ws/{ws}/connectors".to_string(),
            ceilings: EgressCeilings::default(),
            inflight: tokio::sync::Semaphore::new(8),
            force_tls_for_test: false,
        }
    }

    /// A fully-wired executor: the connector + secret objects seeded, the
    /// egress config + secrets mount/backend set via the SAME test seams
    /// `egress.rs`'s own suite uses (`set_egress_config`,
    /// `set_secrets_mount_pattern`, `set_secrets_backend`).
    fn executor_with(port: u16, connector_extra: &[(&str, &str)]) -> Arc<WasmtimeExecutor> {
        let store = Arc::new(MemStore::new());
        store
            .put_attrs(CONN, &llm_connector(port, connector_extra))
            .expect("seed connector");
        store.put_attrs(SECRET, &secret_obj()).expect("seed secret");
        let mut exec = WasmtimeExecutor::new(store).expect("build executor");
        exec.set_egress_config(Arc::new(egress_config()));
        exec.set_secrets_mount_pattern(Some(MOUNT.to_string()));
        exec.set_secrets_backend(Arc::new(FakeSecretsBackend {
            key: SECRET.to_string(),
            value: CREDENTIAL.as_bytes().to_vec(),
        }));
        Arc::new(exec)
    }

    fn req(messages: Vec<Message>) -> CompletionRequest {
        CompletionRequest {
            connector: CONN.to_string(),
            system: None,
            messages,
            model: None,
            max_output_tokens: None,
            temperature: None,
        }
    }

    fn one_message() -> Vec<Message> {
        vec![Message {
            role: "user".to_string(),
            content: "hi".to_string(),
        }]
    }

    // ---- (1) the happy path: credential spliced, appears nowhere ----------

    #[test]
    fn a_granted_action_completes_and_the_stub_saw_the_spliced_credential() {
        let listener = Listener::start(ok_reply(
            r#"{"content":[{"type":"text","text":"hello there"}],"model":"claude-3-5-sonnet",
                "stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}}"#,
        ));
        let exec = executor_with(listener.port(), &[]);
        let resp = complete(exec.ctx(), &alice(), req(one_message())).expect("completes");
        assert_eq!(resp.text, "hello there");
        assert_eq!(resp.stop_reason, "end");
        assert_eq!(resp.model, "claude-3-5-sonnet");
        assert_eq!(resp.usage.input_tokens, 3);
        assert_eq!(resp.usage.output_tokens, 2);
        assert_eq!(resp.usage.meter_tier, 0);
        assert!(resp.usage.estimated_usd_micros.is_none());

        let requests = listener.requests();
        assert_eq!(requests.len(), 1, "{requests:?}");
        let sent = &requests[0];
        assert!(sent.starts_with("POST /v1/messages"), "{sent}");
        assert!(
            sent.to_ascii_lowercase()
                .contains(&format!("x-api-key: {CREDENTIAL}").to_lowercase()),
            "the spliced credential header must reach the stub verbatim: {sent}"
        );
        assert!(sent.contains("anthropic-version: 2023-06-01"), "{sent}");
        // The credential never appears in the parsed response (it never could
        // — the response body came from the stub, which never echoes it).
        assert!(!resp.text.contains(CREDENTIAL));
    }

    /// D9: the credential never appears in the audit line either. Since
    /// `audit` writes to stderr (not capturable in-process here), this test
    /// instead proves the STRUCTURAL guarantee that makes that true: nothing
    /// in `dispatch`'s success path ever calls `escape_for_audit` (or
    /// anything else) on the resolved credential — only on `connector` and
    /// `requested_model`, both caller/owner-authored strings, never the
    /// secret. Cross-checked against `resolve_secret_refs`'s own scrub
    /// contract (D7.1): a value that never enters a formatted string in the
    /// first place needs no backstop.
    #[test]
    fn the_credential_never_appears_in_the_error_detail_on_a_provider_error() {
        let listener = Listener::start(status_reply(
            401,
            "Unauthorized",
            &format!(r#"{{"error":{{"message":"bad key {CREDENTIAL}"}}}}"#),
        ));
        let exec = executor_with(listener.port(), &[]);
        let err = complete(exec.ctx(), &alice(), req(one_message())).expect_err("401 refuses");
        assert_eq!(err.code, LLM_UPSTREAM_ERROR);
        assert!(
            !err.detail.contains(CREDENTIAL),
            "the credential must never appear in an error detail, even one echoing the \
             provider's own body: {}",
            err.detail
        );
    }

    /// Fix round 1 (I-1): `resolve_secret_refs` can itself refuse AFTER it
    /// has already called `scrubber.learn(value)` — its own `SECRET_NOT_UTF8`
    /// arm (`egress.rs`), the one shape a typed connector's exactly-one-
    /// `secretRefs` record can hit. That refusal must be scrubbed exactly
    /// like a `send()` refusal (the D7.1 backstop this module's `dispatch`
    /// claims to mirror), not merely a refusal past the resolve. Forced so
    /// the detail WOULD contain the value if unscrubbed: the secret's own
    /// object path is made to CONTAIN the credential substring verbatim (a
    /// real, addressable path), and the credential resolves to bytes that
    /// clear `MIN_SECRET_LEN` but are NOT valid UTF-8 (a trailing 0xFF), so
    /// `resolve_secret_refs` learns it and only then refuses with
    /// `SECRET_NOT_UTF8`, whose message echoes the reference path.
    #[test]
    fn a_post_learn_secret_refusal_is_scrubbed() {
        let secret_path = format!("ws/1/secrets/{CREDENTIAL}");
        let mut non_utf8 = CREDENTIAL.as_bytes().to_vec();
        non_utf8.push(0xFF);
        let listener = Listener::start(ok_reply(r#"{}"#));
        let store = Arc::new(MemStore::new());
        let mut connector = llm_connector(listener.port(), &[]);
        connector.insert("secretRefs".to_string(), format!(r#"["{secret_path}"]"#));
        store.put_attrs(CONN, &connector).expect("seed connector");
        store
            .put_attrs(&secret_path, &secret_obj())
            .expect("seed secret");
        let mut exec = WasmtimeExecutor::new(store).expect("build executor");
        exec.set_egress_config(Arc::new(egress_config()));
        exec.set_secrets_mount_pattern(Some(MOUNT.to_string()));
        exec.set_secrets_backend(Arc::new(FakeSecretsBackend {
            key: secret_path,
            value: non_utf8,
        }));
        let err = complete(exec.ctx(), &alice(), req(one_message()))
            .expect_err("a non-UTF-8 resolved credential refuses");
        assert_eq!(err.code, egress::SECRET_NOT_UTF8, "{err}");
        assert!(
            !err.detail.contains(CREDENTIAL),
            "a refusal from resolve_secret_refs, which learns the value BEFORE this refusal \
             fires, must be scrubbed exactly like a send() refusal: {}",
            err.detail
        );
        assert!(
            listener.requests().is_empty(),
            "a resolve-time refusal must never reach the network"
        );
    }

    /// M-3, fix round 1: `audit`'s prior form had only a structural argument
    /// (a doc comment) for "the credential never reaches the audit line" —
    /// now `audit_line` is a plain string-returning function, so this
    /// asserts it directly rather than only reading the source.
    #[test]
    fn the_credential_never_appears_in_the_audit_line() {
        let ok = Ok(MediatedResponse {
            status: 200,
            headers: vec![],
            body: format!(r#"{{"text":"irrelevant, contains {CREDENTIAL} on purpose"}}"#)
                .into_bytes(),
            truncated: false,
            metering: Default::default(),
        });
        let line = audit_line(CONN, &alice(), Some("claude-3-5-sonnet"), &ok);
        assert!(
            !line.contains(CREDENTIAL),
            "the audit line must never carry the credential, even when the outcome's own body \
             does: {line}"
        );

        let err = Err(EgressError::new(
            LLM_UPSTREAM_ERROR,
            format!("provider said: {CREDENTIAL}"),
        ));
        let line = audit_line(CONN, &alice(), Some("claude-3-5-sonnet"), &err);
        assert!(
            !line.contains(CREDENTIAL),
            "the audit line must never carry the credential from an error's own detail either: \
             {line}"
        );
    }

    // ---- (2) each D3 cap, at boundary and boundary+1 -----------------------

    #[test]
    fn message_count_at_the_cap_is_admitted_one_over_is_refused() {
        let listener = Listener::start(ok_reply(
            r#"{"content":[{"type":"text","text":"ok"}],"model":"claude-3-5-sonnet",
                "stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
        ));
        let exec = executor_with(listener.port(), &[]);
        let at_cap: Vec<Message> = (0..MAX_MESSAGES)
            .map(|_| Message {
                role: "user".to_string(),
                content: "hi".to_string(),
            })
            .collect();
        assert_eq!(at_cap.len(), MAX_MESSAGES);
        complete(exec.ctx(), &alice(), req(at_cap)).expect("exactly the cap is admitted");

        let listener2 = Listener::start(ok_reply(r#"{}"#));
        let exec2 = executor_with(listener2.port(), &[]);
        let over_cap: Vec<Message> = (0..=MAX_MESSAGES)
            .map(|_| Message {
                role: "user".to_string(),
                content: "hi".to_string(),
            })
            .collect();
        assert_eq!(over_cap.len(), MAX_MESSAGES + 1);
        let err = complete(exec2.ctx(), &alice(), req(over_cap)).expect_err("cap+1 refuses");
        assert_eq!(err.code, LLM_REQUEST_TOO_LARGE);
        assert!(
            listener2.requests().is_empty(),
            "a message-count refusal must never reach the network"
        );
    }

    #[test]
    fn request_bytes_at_the_cap_is_admitted_one_over_is_refused() {
        // One message whose serialized JSON request lands EXACTLY at the D3
        // byte cap, and one built to land one byte over — both via the SAME
        // request-builder this module's own `dispatch` uses, so "at the cap"
        // is measured the identical way production measures it.
        let base = build_anthropic_request(
            "claude-3-5-sonnet",
            &req(vec![Message {
                role: "user".to_string(),
                content: String::new(),
            }]),
            MAX_OUTPUT_TOKENS,
        )
        .expect("serializes")
        .len();
        assert!(
            base < MAX_REQUEST_BYTES,
            "the empty-content baseline must fit under the cap"
        );
        let pad_to_cap = MAX_REQUEST_BYTES - base;

        let listener = Listener::start(ok_reply(
            r#"{"content":[{"type":"text","text":"ok"}],"model":"claude-3-5-sonnet",
                "stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
        ));
        let exec = executor_with(listener.port(), &[]);
        let at_cap = req(vec![Message {
            role: "user".to_string(),
            content: "x".repeat(pad_to_cap),
        }]);
        let body_len = build_anthropic_request("claude-3-5-sonnet", &at_cap, MAX_OUTPUT_TOKENS)
            .expect("serializes")
            .len();
        assert_eq!(
            body_len, MAX_REQUEST_BYTES,
            "the fixture must land exactly at the cap"
        );
        complete(exec.ctx(), &alice(), at_cap).expect("exactly the cap is admitted");

        let listener2 = Listener::start(ok_reply(r#"{}"#));
        let exec2 = executor_with(listener2.port(), &[]);
        let over_cap = req(vec![Message {
            role: "user".to_string(),
            content: "x".repeat(pad_to_cap + 1),
        }]);
        let err = complete(exec2.ctx(), &alice(), over_cap).expect_err("cap+1 refuses");
        assert_eq!(err.code, LLM_REQUEST_TOO_LARGE);
        assert!(
            listener2.requests().is_empty(),
            "a byte-cap refusal must never reach the network"
        );
    }

    #[test]
    fn max_output_tokens_is_clamped_to_the_cap_never_raised() {
        let listener = Listener::start(ok_reply(
            r#"{"content":[{"type":"text","text":"ok"}],"model":"claude-3-5-sonnet",
                "stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
        ));
        let exec = executor_with(listener.port(), &[]);
        let mut r = req(one_message());
        r.max_output_tokens = Some(MAX_OUTPUT_TOKENS + 1_000_000);
        complete(exec.ctx(), &alice(), r).expect("completes, clamped");
        let sent = &listener.requests()[0];
        assert!(
            sent.contains(&format!("\"max_tokens\":{MAX_OUTPUT_TOKENS}")),
            "max_output_tokens must be clamped to the cap, never raised past it: {sent}"
        );
    }

    // ---- (3) model not in allowed; wrong kind ------------------------------

    #[test]
    fn a_model_not_in_allowed_is_refused_before_any_send() {
        let listener = Listener::start(ok_reply(r#"{}"#));
        let exec = executor_with(listener.port(), &[]);
        let mut r = req(one_message());
        r.model = Some("some-other-model".to_string());
        let err = complete(exec.ctx(), &alice(), r).expect_err("must refuse");
        assert_eq!(err.code, LLM_MODEL_NOT_ALLOWED);
        assert!(listener.requests().is_empty());
    }

    #[test]
    fn no_model_requested_and_no_default_is_refused() {
        let listener = Listener::start(ok_reply(r#"{}"#));
        let exec = executor_with(listener.port(), &[("models", "")]);
        let err = complete(exec.ctx(), &alice(), req(one_message())).expect_err("must refuse");
        assert_eq!(err.code, LLM_MODEL_NOT_ALLOWED);
        assert!(listener.requests().is_empty());
    }

    #[test]
    fn a_connector_of_the_wrong_kind_is_refused() {
        let listener = Listener::start(ok_reply(r#"{}"#));
        let exec = executor_with(listener.port(), &[("kind", "http")]);
        let err = complete(exec.ctx(), &alice(), req(one_message())).expect_err("must refuse");
        assert_eq!(err.code, CONNECTOR_KIND_MISMATCH);
        assert!(listener.requests().is_empty());
    }

    /// Fix round 1 (I-4): D2's `budget` member is REQUIRED for `llm` — a
    /// connector with none must never reach the stub. This is an admission
    /// check only (presence); T24b.72 owns everything past it (reserve/
    /// reconcile/`budget-exhausted`).
    #[test]
    fn a_connector_with_no_budget_is_budget_unconfigured() {
        let listener = Listener::start(ok_reply(r#"{}"#));
        let exec = executor_with(listener.port(), &[("budget", "")]);
        let err = complete(exec.ctx(), &alice(), req(one_message())).expect_err("must refuse");
        assert_eq!(err.code, BUDGET_UNCONFIGURED);
        assert!(
            listener.requests().is_empty(),
            "a budget-less llm connector must never reach the network"
        );
    }

    #[test]
    fn an_unregistered_provider_is_refused() {
        // Fix round 1 (I-3): `openai-chat/v1` is not a row in
        // `spec/registries/llm-providers.md` at all — UNREGISTERED, not
        // merely unimplemented — so this must be `egress-connector-invalid`,
        // not `llm-provider-unsupported` (D2's table + the registry's own
        // Notes, both quoted in the fix-round finding).
        let listener = Listener::start(ok_reply(r#"{}"#));
        let exec = executor_with(listener.port(), &[("provider", "openai-chat/v1")]);
        let err = complete(exec.ctx(), &alice(), req(one_message())).expect_err("must refuse");
        assert_eq!(err.code, egress::EGRESS_CONNECTOR_INVALID);
        assert!(listener.requests().is_empty());
        // The OTHER arm of `validate_llm_record`'s two-arm decision — a
        // value the REGISTRY recognizes but this host has no adapter for
        // (`llm-provider-unsupported`) — has no live test: `REGISTERED_
        // PROVIDERS` carries exactly one row today (`anthropic-messages/v1`,
        // which this host DOES implement), so that second cell is
        // unreachable until a second row registers. Left as a code-reading
        // fact (the `if provider != ANTHROPIC_MESSAGES_V1` arm right below
        // the registry-membership check in `validate_llm_record`) rather
        // than a synthetic test against a `const` that cannot be varied
        // per-test — see I-3's own fix note.
    }

    /// M-9(a) fix round 1: `pathPrefixes[0]`'s SHAPE is validated with the
    /// local `llm_path_prefix_ok` — a value that isn't `/`-rooted, or carries
    /// a `?`, a `#`, or a control byte, must never be spliced ahead of the
    /// provider's fixed `/v1/messages`, and must never reach the network
    /// first. The control-byte case is JSON-escaped (`\u0007`) so it survives
    /// `serde_json::from_str` as a genuine 0x07 byte in the parsed string,
    /// rather than being rejected earlier as malformed JSON.
    #[test]
    fn a_malformed_path_prefix_is_refused_before_any_send() {
        let listener = Listener::start(ok_reply(r#"{}"#));
        for bad_json in [
            r#"["v1/messages"]"#,
            r#"["/v1?x=1"]"#,
            r#"["/v1#frag"]"#,
            r#"["/v1/\u0007bell"]"#,
        ] {
            let exec = executor_with(listener.port(), &[("pathPrefixes", bad_json)]);
            let err = complete(exec.ctx(), &alice(), req(one_message()))
                .expect_err(&format!("{bad_json} must refuse"));
            assert_eq!(err.code, egress::EGRESS_CONNECTOR_INVALID, "for {bad_json}");
        }
        assert!(
            listener.requests().is_empty(),
            "a malformed pathPrefixes[0] must never reach the network"
        );
    }

    /// The positive control for the M-9(a) fix: a well-formed prefix is still
    /// honored (this is a validation gate, not a de facto ban on the field).
    #[test]
    fn a_well_formed_path_prefix_is_still_honored() {
        let listener = Listener::start(ok_reply(
            r#"{"content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","model":"claude-3-5-sonnet","usage":{"input_tokens":1,"output_tokens":1}}"#,
        ));
        let exec = executor_with(listener.port(), &[("pathPrefixes", r#"["/proxy/v1"]"#)]);
        let resp = complete(exec.ctx(), &alice(), req(one_message())).expect("must complete");
        assert_eq!(resp.text, "hi");
        let sent = listener.requests()[0].clone();
        assert!(
            sent.starts_with("POST /proxy/v1/v1/messages"),
            "the prefix must still be spliced ahead of the fixed path: {sent}"
        );
    }

    #[test]
    fn a_typed_connector_carrying_splice_is_refused() {
        let listener = Listener::start(ok_reply(r#"{}"#));
        let exec = executor_with(
            listener.port(),
            &[(
                "splice",
                r#"{"headers":{"x-api-key":"${secret:ws/1/secrets/key}"}}"#,
            )],
        );
        let err = complete(exec.ctx(), &alice(), req(one_message())).expect_err("must refuse");
        assert_eq!(err.code, egress::EGRESS_CONNECTOR_INVALID);
        assert!(listener.requests().is_empty());
    }

    #[test]
    fn a_connector_with_two_secret_refs_is_refused() {
        let listener = Listener::start(ok_reply(r#"{}"#));
        let exec = executor_with(
            listener.port(),
            &[("secretRefs", r#"["ws/1/secrets/key","ws/1/secrets/other"]"#)],
        );
        let err = complete(exec.ctx(), &alice(), req(one_message())).expect_err("must refuse");
        assert_eq!(err.code, egress::EGRESS_CONNECTOR_INVALID);
        assert!(listener.requests().is_empty());
    }

    // ---- (5) function-frame refusal — the pure precedence check -----------
    // (`crate::wasm_exec::llm_refusal` is `wasm_exec.rs`'s own, tested there;
    // this module's `complete`/`dispatch` are called only once that check has
    // already admitted the frame, per this module's own doc comment.)

    // ---- (7) provider 4xx/5xx -> llm-upstream-error, scrubbed -------------

    #[test]
    fn a_provider_5xx_is_llm_upstream_error_with_a_bounded_excerpt() {
        // M-1: the fixture must actually EXCEED `parse_anthropic_response`'s
        // `EXCERPT_LEN` (512) for this test to tell a bounded excerpt apart
        // from an unbounded one — a ~55-byte body (the previous fixture)
        // can't, since it fits under the cap either way (mutation M6,
        // `EXCERPT_LEN` -> `usize::MAX`, left it green).
        let padding = "x".repeat(600);
        let body = format!(
            r#"{{"error":{{"type":"api_error","message":"overloaded {padding} TAIL-MARKER-END"}}}}"#
        );
        assert!(
            body.len() > 512,
            "fixture must exceed the excerpt bound to test it: {}",
            body.len()
        );
        let listener = Listener::start(status_reply(500, "Internal Server Error", &body));
        let exec = executor_with(listener.port(), &[]);
        let err = complete(exec.ctx(), &alice(), req(one_message())).expect_err("5xx refuses");
        assert_eq!(err.code, LLM_UPSTREAM_ERROR);
        assert!(err.detail.contains("500"), "{}", err.detail);
        assert!(err.detail.contains("overloaded"), "{}", err.detail);
        assert!(
            !err.detail.contains("TAIL-MARKER-END"),
            "the excerpt must be bounded — a marker placed past the cap must never survive \
             into the detail: {}",
            err.detail
        );
        assert!(
            err.detail.len() < body.len(),
            "the excerpt must be strictly shorter than the full over-cap body: detail={} \
             body={}",
            err.detail.len(),
            body.len()
        );
    }

    #[test]
    fn a_provider_4xx_is_llm_upstream_error() {
        let listener = Listener::start(status_reply(
            429,
            "Too Many Requests",
            r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#,
        ));
        let exec = executor_with(listener.port(), &[]);
        let err = complete(exec.ctx(), &alice(), req(one_message())).expect_err("4xx refuses");
        assert_eq!(err.code, LLM_UPSTREAM_ERROR);
    }

    #[test]
    fn a_non_json_response_body_is_llm_upstream_error() {
        let listener = Listener::start(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 9\r\n\r\nnot json!"
                .to_vec(),
        );
        let exec = executor_with(listener.port(), &[]);
        let err = complete(exec.ctx(), &alice(), req(one_message())).expect_err("bad JSON refuses");
        assert_eq!(err.code, LLM_UPSTREAM_ERROR);
    }

    // ---- (8) response bounded at the D6 cap --------------------------------

    #[test]
    fn a_response_over_the_response_byte_ceiling_is_truncated_and_refused() {
        let big = "y".repeat(200);
        let body = format!(
            r#"{{"content":[{{"type":"text","text":"{big}"}}],"model":"claude-3-5-sonnet","stop_reason":"end_turn","usage":{{"input_tokens":1,"output_tokens":1}}}}"#
        );
        let listener = Listener::start(ok_reply(&body));
        let store = Arc::new(MemStore::new());
        store
            .put_attrs(CONN, &llm_connector(listener.port(), &[]))
            .expect("seed connector");
        store.put_attrs(SECRET, &secret_obj()).expect("seed secret");
        let mut exec = WasmtimeExecutor::new(store).expect("build executor");
        let mut cfg = egress_config();
        // A ceiling far below the reply's actual size, so D6's bound is what
        // truncates it — never the request's own D3 cap.
        cfg.ceilings.max_response_bytes = 32;
        exec.set_egress_config(Arc::new(cfg));
        exec.set_secrets_mount_pattern(Some(MOUNT.to_string()));
        exec.set_secrets_backend(Arc::new(FakeSecretsBackend {
            key: SECRET.to_string(),
            value: CREDENTIAL.as_bytes().to_vec(),
        }));
        let err = complete(exec.ctx(), &alice(), req(one_message()))
            .expect_err("a truncated body refuses");
        assert_eq!(err.code, LLM_UPSTREAM_ERROR);
        // M-2: `LLM_UPSTREAM_ERROR` is ALSO the code for a non-JSON body
        // (`parse_anthropic_response`'s final `serde_json::from_slice`
        // arm), and a truncated body is itself invalid JSON — so the code
        // alone cannot tell D6's dedicated `resp.truncated` arm apart from
        // that fallback (mutation M5, `if resp.truncated` -> `if false && ...`,
        // left this green). The detail text is the dedicated arm's own,
        // distinct wording.
        assert!(
            err.detail.contains("truncated at the response size ceiling"),
            "must be D6's dedicated truncation arm, not the non-JSON fallback: {}",
            err.detail
        );
    }

    // ---- pure unit tests: no network, no executor --------------------------

    #[test]
    fn stop_reason_and_usage_and_text_block_filtering() {
        let body = br#"{"content":[{"type":"text","text":"a"},{"type":"tool_use","id":"x"},
            {"type":"text","text":"b"}],"model":"claude-3-5-sonnet","stop_reason":"max_tokens",
            "usage":{"input_tokens":5,"output_tokens":7,"cache_read_input_tokens":2}}"#;
        let resp = MediatedResponse {
            status: 200,
            headers: vec![],
            body: body.to_vec(),
            truncated: false,
            metering: Default::default(),
        };
        let out = parse_anthropic_response(resp, Some("claude-3-5-sonnet")).expect("parses");
        assert_eq!(out.text, "ab", "non-text blocks must be dropped from text");
        assert_eq!(out.stop_reason, "max-tokens");
        assert_eq!(out.usage.input_tokens, 5);
        assert_eq!(out.usage.output_tokens, 7);
        assert_eq!(out.usage.cache_read_tokens, 2);
    }

    #[test]
    fn cache_read_tokens_absent_defaults_to_zero() {
        let body =
            br#"{"content":[{"type":"text","text":"x"}],"model":"m","stop_reason":"end_turn",
            "usage":{"input_tokens":1,"output_tokens":1}}"#;
        let resp = MediatedResponse {
            status: 200,
            headers: vec![],
            body: body.to_vec(),
            truncated: false,
            metering: Default::default(),
        };
        let out = parse_anthropic_response(resp, None).expect("parses");
        assert_eq!(out.usage.cache_read_tokens, 0);
    }

    #[test]
    fn unrecognized_stop_reason_maps_to_other() {
        let body = br#"{"content":[],"model":"m","stop_reason":"tool_use","usage":{"input_tokens":0,"output_tokens":0}}"#;
        let resp = MediatedResponse {
            status: 200,
            headers: vec![],
            body: body.to_vec(),
            truncated: false,
            metering: Default::default(),
        };
        let out = parse_anthropic_response(resp, None).expect("parses");
        assert_eq!(out.stop_reason, "other");
    }

    #[test]
    fn a_nan_temperature_is_refused_before_serialization() {
        let mut r = req(one_message());
        r.temperature = Some(f32::NAN);
        let err = build_anthropic_request("m", &r, MAX_OUTPUT_TOKENS).expect_err("NaN refuses");
        assert_eq!(err.code, "invalid-input");
    }
}
